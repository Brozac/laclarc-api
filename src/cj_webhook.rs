//! CJ webhook receiver — `POST /api/cj-webhook`.
//!
//! Guard rails in production order: rate limit (`user-agent` +
//! `cf-connecting-ip`) → secret configured → signature → spoof probe →
//! topic dispatch (ORDER / logistics / makeup / stock). Every rejection label
//! is a verbatim constant (`WEBHOOK_SIGN_REJECTED`, `WEBHOOK_SPOOF_REJECTED`,
//! `WEBHOOK_RATE_DROPPED`, `WEBHOOK_UNHANDLED`, …).

use serde_json::{json, Value};
use worker::*;

use crate::bridge::{self, keys};
use crate::config;
use crate::events::types as ev;

// ── in-memory rate limiter (thread-local, per isolate) ──────────────────────
const RATE_WINDOW_MS: u64 = 60_000;
const RATE_LIMIT: u64 = 120;

thread_local! {
    static RATE_MAP: std::cell::RefCell<std::collections::HashMap<String, (u64, u64)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn rate_limit_hit(key: &str) -> bool {
    let now = crate::config::now_secs() as u64 * 1000;
    RATE_MAP.with(|m| {
        let mut map = m.borrow_mut();
        let entry = map.entry(key.to_string()).or_insert((0, now));
        if now - entry.1 > RATE_WINDOW_MS {
            *entry = (0, now);
        }
        entry.0 += 1;
        entry.0 > RATE_LIMIT
    })
}

// ── signature ────────────────────────────────────────────────────────────────
/// Accepted schemes (constant-time compared, hex):
///   1. `hex(HMAC-SHA256(body, CJ_WEBHOOK_SECRET))`
///   2. `hex(MD5(body + secret))`
///   3. `hex(MD5(secret + body))`
/// Headers checked: `x-cj-signature`, `sign`, `x-cj-secret`.
fn signature_valid(_env: &Env, secret: &str, body: &str, req: &Request) -> bool {
    let provided = crate::config::header(req, "x-cj-signature")
        .or_else(|| crate::config::header(req, "sign"))
        .unwrap_or_default();
    let provided = provided.trim().to_ascii_lowercase();
    if provided.is_empty() {
        return false;
    }

    // 1) HMAC-SHA256(body, secret)
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    if let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) {
        mac.update(body.as_bytes());
        let out = hex_lower(&mac.finalize().into_bytes());
        if crate::config::ct_eq(out.as_bytes(), provided.as_bytes()) {
            return true;
        }
    }

    // 2/3) MD5 digests (md-5 crate — present in the production deps)
    use md5::{Digest, Md5};
    let mut h = Md5::new();
    h.update(body.as_bytes());
    h.update(secret.as_bytes());
    let a = hex_lower(&h.finalize());
    if crate::config::ct_eq(a.as_bytes(), provided.as_bytes()) {
        return true;
    }
    let mut h = Md5::new();
    h.update(secret.as_bytes());
    h.update(body.as_bytes());
    let b = hex_lower(&h.finalize());
    crate::config::ct_eq(b.as_bytes(), provided.as_bytes())
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ── entry ────────────────────────────────────────────────────────────────────
pub async fn entry(mut req: Request, env: &Env) -> Result<Response> {
    // 1) rate limit
    let ua = crate::config::header(&req, "user-agent").unwrap_or_default();
    let ip = crate::config::header(&req, "cf-connecting-ip").unwrap_or_default();
    if rate_limit_hit(&format!("{ua}|{ip}")) {
        crate::events::warn(env, ev::WEBHOOK_RATE_DROPPED, "Too many requests", json!({ "ip": ip })).await;
        return config::json_error(429, "Too many requests");
    }

    // 2) webhook secret configured
    let secret = match crate::config::secret(env, "CJ_WEBHOOK_SECRET") {
        Some(s) => s,
        None => {
            return config::json_error(503, "Webhook secret not configured");
        }
    };

    let raw = req.text().await.unwrap_or_default();
    if !signature_valid(env, &secret, &raw, &req) {
        crate::events::critical(env, ev::WEBHOOK_SIGN_REJECTED, "CJ MAKEUP rejected (signature missing/invalid)", json!({ "raw": raw.chars().take(120).collect::<String>() })).await;
        return config::json_error(403, "Forbidden");
    }

    let payload: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    crate::events::info(env, ev::WEBHOOK_EVENT, "webhook accepted", json!({
        "messageType": payload.get("messageType").cloned().unwrap_or(json!(null)),
        "messageId": payload.get("messageId").cloned().unwrap_or(json!(null)),
        "raw": raw.chars().take(400).collect::<String>(),
    })).await;

    // 3) keep a raw copy on the bridge (forensics)
    let bridge = match bridge::Bridge::from_env(env) {
        Ok(b) => b,
        Err(e) => return config::json_error(502, &e.to_string()),
    };
    let _ = bridge.put(&format!("{}/{}", keys::CATALOG, crate::config::now_secs() as u64), &json!({ "raw": payload })).await;

    // 4) topic dispatch — params carry the CJ payload, messageType the topic
    let topic = payload
        .get("messageType")
        .or_else(|| payload.get("topic"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_uppercase();
    let params = payload.get("params").cloned().unwrap_or(payload.clone());
    let message_id = payload.get("messageId").and_then(Value::as_str).unwrap_or("").to_string();

    let outcome = match topic.as_str() {
        "ORDER" | "ORDERCHANGE" => handle_order(env, &bridge, &params, &message_id).await,
        "LOGISTIC" | "TRACKING" => handle_logistics(env, &bridge, &params).await,
        "MAKEUP" | "MAKEUPBILL" => handle_makeup(env, &bridge, &params).await,
        "STOCK" => handle_stock(env, &params).await,
        _ => {
            crate::events::warn(env, ev::WEBHOOK_UNHANDLED, &format!("topic {topic}"), json!({ "params": params })).await;
            Ok(false)
        }
    };

    // CJ expects a plain 200 (body "OK") so it stops retrying.
    Ok(Response::ok("OK")?)
}

// ── ORDER topic ──────────────────────────────────────────────────────────────
async fn handle_order(env: &Env, bridge: &bridge::Bridge, params: &Value, message_id: &str) -> Result<bool> {
    let order_num = params
        .get("orderNumber")
        .or_else(|| params.get("orderNum"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let cj_order = params
        .get("cjOrderId")
        .or_else(|| params.get("orderId"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let status = params
        .get("orderStatus")
        .or_else(|| params.get("status"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    // find the local order record (webhook_find_order)
    let record = match bridge.get(&format!("{}/{}", keys::PURCH_PREFIX, order_num)).await {
        Ok(Some(v)) => Some(v),
        _ => None,
    };
    let Some(record) = record else {
        crate::events::warn(env, ev::WEBHOOK_ORDER_DROPPED, "no local order for webhook", json!({ "orderNumber": order_num, "cjOrderId": cj_order, "via": "webhook" })).await;
        return Ok(false);
    };

    // anti-spoof: the claimed CJ order must exist and be alive
    if !cj_order.is_empty() {
        match crate::cj_probe::probe_target(env, bridge, &cj_order).await {
            Ok(true) => {}
            Ok(false) => {
                crate::events::critical(env, ev::WEBHOOK_SPOOF_REJECTED, &format!("probeTarget mismatch for {cj_order}"), json!({ "orderNumber": order_num, "dup": "dup-alive" })).await;
                return Ok(false);
            }
            Err(e) => {
                crate::events::warn(env, ev::WEBHOOK_BRIDGE_FAILED, &format!("probe failed: {e}"), json!({ "cjOrderId": cj_order })).await;
                return Ok(false);
            }
        }
    }

    let status_lower = status.to_ascii_lowercase();
    if status_lower.contains("paid") || status_lower.contains("completed") {
        // purchase CAPI shot (event_id = order ref for Meta/TikTok dedup)
        fire_capi(env, bridge, &record, &order_num).await;
        let mut updated = record.clone();
        updated["payment_status"] = json!("paid");
        updated["messageId"] = json!(message_id);
        let _ = bridge.put(&format!("{}/{}", keys::PURCH_PREFIX, order_num), &updated).await;
        crate::events::info(env, ev::WEBHOOK_MUTATE, "order marked paid", json!({ "orderNumber": order_num, "advance": true, "claimed": false })).await;
        return Ok(true);
    }
    if crate::cj_logistics::status_is_shipped(&status) {
        return advance_shipped(env, bridge, &record, &order_num, &cj_order, &status).await;
    }
    crate::events::warn(env, ev::WEBHOOK_ORDER_UNKNOWN_STATUS, &status, json!({ "orderNumber": order_num, "statusRaw": status })).await;
    Ok(false)
}

async fn advance_shipped(
    env: &Env,
    bridge: &bridge::Bridge,
    record: &Value,
    order_num: &str,
    cj_order: &str,
    status: &str,
) -> Result<bool> {
    let track = params_track(record, cj_order, env).await;
    let Some((track_number, carrier)) = track else {
        crate::events::warn(env, ev::WEBHOOK_LOGISTIC_DROPPED, "shipped without tracking", json!({ "orderNumber": order_num })).await;
        return Ok(false);
    };

    let _order_id = record.get("order_id").and_then(Value::as_i64).unwrap_or(0);
    let customer_email = record.get("customer_email").and_then(Value::as_str).unwrap_or(crate::email::DEFAULT_FROM);
    let first_name = record
        .get("customer_name")
        .and_then(Value::as_str)
        .and_then(|n| n.split_whitespace().next())
        .unwrap_or("Valued Customer");

    let (subject, html) = crate::email::shipped(first_name, order_num, &track_number);
    match crate::email::send(env, customer_email, &subject, &html).await {
        Ok(()) => crate::events::info(env, ev::EMAIL_CONFIRM, "shipped email sent", json!({ "orderNumber": order_num, "carrier": carrier })).await,
        Err(e) => crate::events::warn(env, ev::EMAIL_FAILED, &e.to_string(), json!({ "orderNumber": order_num })).await,
    }

    let mut updated = record.clone();
    updated["status"] = json!("shipped");
    updated["tracking_number"] = json!(track_number);
    updated["carrier"] = json!(carrier);
    updated["via"] = json!("webhook");
    let _ = bridge.put(&format!("{}/{}", keys::PURCH_PREFIX, order_num), &updated).await;
    crate::events::info(env, ev::CJ_ORDER_SHIPPED, &format!("{order_num} shipped via {carrier}"), json!({ "tracking": track_number, "statusRaw": status })).await;
    Ok(true)
}

async fn params_track(record: &Value, cj_order: &str, env: &Env) -> Option<(String, String)> {
    let inline = record.get("trackNumber").and_then(Value::as_str).unwrap_or_default();
    if !inline.is_empty() {
        let carrier = record.get("logisticName").and_then(Value::as_str).unwrap_or("CJPacket Ordinary");
        return Some((inline.to_string(), carrier.to_string()));
    }
    if cj_order.is_empty() {
        return None;
    }
    let history = crate::cj_logistics::track_history(env, cj_order).await.ok()?;
    crate::cj_logistics::latest_track(&history)
}

async fn fire_capi(env: &Env, bridge: &bridge::Bridge, record: &Value, order_num: &str) {
    let ctx = match bridge.get(&format!("{}/{}", keys::CATALOG, "capi_context")).await.ok().flatten() {
        Some(v) => v,
        None => {
            crate::events::warn(env, ev::CAPI_CONTEXT, "Meta env missing context — skipped", json!({ "orderNumber": order_num })).await;
            return;
        }
    };
    let p = crate::capi::Purchase {
        event_id: order_num,
        value: record.get("price_at_purchase").and_then(Value::as_f64).unwrap_or(ctx.get("total_amount").and_then(Value::as_f64).unwrap_or(0.0)),
        currency: "USD",
        content_id: record.get("product_id").and_then(Value::as_str).unwrap_or(""),
        source_url: ctx.get("event_source_url").and_then(Value::as_str).unwrap_or("https://laclarc.com"),
        client_ip: ctx.get("client_ip_address").and_then(Value::as_str),
        user_agent: ctx.get("client_user_agent").and_then(Value::as_str),
        fbp: ctx.get("fbp").and_then(Value::as_str),
        fbc: ctx.get("fbc").and_then(Value::as_str),
        phone: record.get("customer_phone").and_then(Value::as_str),
    };
    let ok_meta = crate::capi::meta_purchase(env, &p).await.unwrap_or(false);
    let ok_tiktok = crate::capi::tiktok_purchase(env, &p).await.unwrap_or(false);
    if !(ok_meta && ok_tiktok) {
        crate::events::warn(env, ev::CAPI_FAILED, "CAPI purchase shot incomplete", json!({ "meta": ok_meta, "tiktok": ok_tiktok })).await;
    }
}

// ── LOGISTIC topic ───────────────────────────────────────────────────────────
async fn handle_logistics(env: &Env, bridge: &bridge::Bridge, params: &Value) -> Result<bool> {
    let order_num = params.get("orderNumber").or_else(|| params.get("cjOrderCode")).and_then(Value::as_str).unwrap_or_default().to_string();
    let current = params.get("currentTrackNumber").or_else(|| params.get("trackNumber")).and_then(Value::as_str).unwrap_or_default().to_string();
    let olds = params.get("trackNumbers").cloned().unwrap_or(json!([]));

    let record = match bridge.get(&format!("{}/{}", keys::PURCH_PREFIX, order_num)).await {
        Ok(Some(v)) => v,
        _ => {
            crate::events::warn(env, ev::WEBHOOK_ORDER_DROPPED, "logistic drop — no local order", json!({ "orderNumber": order_num, "topic": "logistics" })).await;
            return Ok(false);
        }
    };
    let old_track = record.get("tracking_number").and_then(Value::as_str).unwrap_or_default().to_string();
    if old_track == current {
        return Ok(true);
    }
    // verify against CJ history before re-writing (track_replace)
    let verified = if order_num.is_empty() {
        None
    } else {
        crate::cj_logistics::track_history(env, &order_num).await.ok().and_then(|h| crate::cj_logistics::latest_track(&h))
    };
    let verified_new = verified.as_ref().map(|(t, _)| t.clone()).unwrap_or_default();
    if !verified_new.is_empty() && verified_new != current {
        crate::events::critical(env, ev::WEBHOOK_TRACK_REPLACE_REJECTED, "track mismatch vs CJ history", json!({ "old": old_track, "new": current, "cjCurrent": verified_new })).await;
        return Ok(false);
    }
    if verified.is_none() {
        crate::events::warn(env, ev::WEBHOOK_TRACK_REPLACE_UNVERIFIED, "track replace unverified", json!({ "old": old_track, "new": current, "source": "webhook" })).await;
    }

    let _order_id = record.get("order_id").and_then(Value::as_i64).unwrap_or(0);
    let customer_email = record.get("customer_email").and_then(Value::as_str).unwrap_or(crate::email::DEFAULT_FROM);
    let name = record.get("customer_name").and_then(Value::as_str).unwrap_or("Valued Customer");
    let (subject, html) = crate::email::tracking_changed(name, &order_num, &old_track, &current);
    match crate::email::send(env, customer_email, &subject, &html).await {
        Ok(()) => crate::events::info(env, ev::EMAIL_CONFIRM, "tracking change email sent", json!({ "orderNumber": order_num })).await,
        Err(e) => crate::events::warn(env, ev::EMAIL_FAILED, &e.to_string(), json!({ "orderNumber": order_num })).await,
    }
    let mut updated = record.clone();
    updated["tracking_number"] = json!(current);
    let _ = bridge.put(&format!("{}/{}", keys::PURCH_PREFIX, order_num), &updated).await;
    crate::events::info(env, ev::CJ_TRACK_REPLACED, &format!("old {old_track} → new {current}"), json!({ "orderNumber": order_num, "trackNumbers": olds, "track_replace": true })).await;
    Ok(true)
}

// ── MAKEUP topic ─────────────────────────────────────────────────────────────
async fn handle_makeup(env: &Env, bridge: &bridge::Bridge, params: &Value) -> Result<bool> {
    let bill_id = params.get("id").or_else(|| params.get("billId")).and_then(Value::as_str).unwrap_or_default().to_string();
    let amount = params.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
    let balance_after = params.get("balanceAfter").and_then(Value::as_f64).unwrap_or(0.0);
    let state = params.get("state").and_then(Value::as_str).unwrap_or("PAID").to_string();
    let reason = params.get("reason").and_then(Value::as_str).unwrap_or("").to_string();
    let original = params.get("originalOrderId").and_then(Value::as_str).unwrap_or("").to_string();

    // verify the bill against the CJ list before trusting it
    let verified = match crate::cj_fetch::cj_get(env, crate::cj_fetch::CJ_BASE, "/shopping/makeup/list", "pageNum=1&pageSize=20").await {
        Ok(data) => data
            .get("data")
            .or_else(|| data.get("list"))
            .and_then(Value::as_array)
            .map(|rows| rows.iter().any(|r| r.get("id").map(Value::to_string).unwrap_or_default().trim_matches('"') == bill_id))
            .unwrap_or(false),
        Err(_) => false,
    };
    if bill_id.is_empty() || !verified {
        crate::events::critical(env, ev::WEBHOOK_MAKEUP_FORGED, "makeup bill unverifiable at CJ", json!({ "id": bill_id, "amount": amount, "critical": true })).await;
        return Ok(false);
    }

    crate::wallet::record_tx(env, bridge, 33, amount, balance_after, &bill_id, &reason).await; // 33 = Freight payment
    let html = crate::wallet::makeup_html(&state, &original, &bill_id, amount, &reason, &bill_id);
    let subject = crate::wallet::makeup_subject(&state, amount, &reason);
    let _ = crate::email::notify_admin(env, &subject, &html).await;
    crate::events::info(env, ev::CJ_MAKEUP_EVENT, &format!("MAKEUP ({state}) ${amount:.2} — CJ API handled"), json!({ "id": bill_id, "amount": amount, "info": true })).await;
    Ok(true)
}

// ── STOCK topic ──────────────────────────────────────────────────────────────
async fn handle_stock(env: &Env, params: &Value) -> Result<bool> {
    let pid = params.get("pid").and_then(Value::as_str).unwrap_or_default();
    crate::events::info(env, ev::CJ_STOCK_GATE, "stock webhook", json!({ "pid": pid, "stock_keys": true })).await;
    Ok(true)
}
