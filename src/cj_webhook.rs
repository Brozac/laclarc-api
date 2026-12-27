//! CJ webhook receiver — `POST /api/cj-webhook`.
//!
//! Guard rails in production order: rate limit (`user-agent` +
//! `cf-connecting-ip`) → secret configured → signature → heartbeat pulse →
//! spoof probe → topic dispatch (ORDER / logistics / makeup / stock). Every
//! rejection label is a verbatim constant (`WEBHOOK_SIGN_REJECTED`,
//! `WEBHOOK_SPOOF_REJECTED`, `WEBHOOK_RATE_DROPPED`, `WEBHOOK_UNHANDLED`, …).
//!
//! Order state lives in the `orders` table now: lookups go through
//! `webhook_find_order` (STORE-n id / cj id / tracking) and mutations through
//! the forward-only `webhook_mutate` machine — the old `purch_*` KV records
//! were a phantom pool nobody wrote since the Supabase death (2026-12-07
//! repair; the phasec-db validator implements exactly these actions).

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
/// Accepted schemes (constant-time compared):
///   0. 🆕 [F116] الرسمي CJ (2026-12 docs Webhook): `sign = Base64(HMAC-SHA256(rawBody, openId))`
///      — مقارنة case-sensitive على البايتات (Base64 حساس للحالة، ماشي hex).
///   1. `hex(HMAC-SHA256(body, CJ_WEBHOOK_SECRET))`
///   2. `hex(MD5(body + secret))`
///   3. `hex(MD5(secret + body))`
/// Headers checked: `sign`, `x-cj-signature` (الرسمي = `sign`).
fn signature_valid(env: &Env, secret: &str, body: &str, req: &Request) -> bool {
    // المرفوضات الحية (WEBHOOK_SIGN_REJECTED ×162 يوم 12-24) كانت payloads CJ
    // حقيقية — CJ ولّى كيصيفطو بالـ scheme الرسمي `sign` (Base64) وكلنا
    // كنقبلو غير hex/MD5. هاد الـ scheme الجديد هو التصحيح.
    let provided_raw = crate::config::header(req, "sign")
        .or_else(|| crate::config::header(req, "x-cj-signature"))
        .unwrap_or_default()
        .trim()
        .to_string();
    if provided_raw.is_empty() {
        return false;
    }

    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    // 0) 🆕 الرسمي: Base64(HMAC-SHA256(rawBody, openId)) — case-sensitive ct compare
    if let Some(open_id) = crate::config::secret(env, "CJ_OPEN_ID") {
        use base64::Engine as _;
        if let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(open_id.as_bytes()) {
            mac.update(body.as_bytes());
            let out = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
            if out.len() == provided_raw.len()
                && crate::config::ct_eq(out.as_bytes(), provided_raw.as_bytes())
            {
                return true;
            }
        }
    }

    // hex schemes — مقارنة lowercase (hex ماشي حساس للحالة)
    let provided = provided_raw.to_ascii_lowercase();

    // 1) HMAC-SHA256(body, secret)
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
/// 🆕 [F116] عقد CJ الصارم: 200 داخل **3 ثواني** وإلا الرسالة ضاعت للأبد
/// (بلا retry + auto-close تحت 80% نجاح ساعتين) — المعالجة الثقيلة (probe،
/// track_history، إيميلات) ولّت فـ `ctx.wait_until` بعد الـ ack الفوري.
/// الفحصات الأمنية (rate-limit + signature) بقاو متزامنين قبل الـ ack —
/// ما كنردوش 200 على اللي ما تفحصش.
pub async fn entry(mut req: Request, env: &Env, ctx: &Context) -> Result<Response> {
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
        crate::events::critical(env, ev::WEBHOOK_SIGN_REJECTED, "CJ webhook rejected (signature missing/invalid)", json!({ "raw": raw.chars().take(120).collect::<String>() })).await;
        return config::json_error(403, "Forbidden");
    }

    let payload: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);

    // 3) 🆕 ack فوري — المعالجة كاملة فالخلفية (wait_until كيبقى حي بعد الرد)
    let env2 = env.clone();
    ctx.wait_until(async move {
        process_webhook(env2, payload).await;
    });
    Ok(Response::ok("OK")?)
}

/// المعالجة الكاملة بعد الـ ack — فشلوها ما كيأثرش على الرد (الرد خرج من زمان).
async fn process_webhook(env: Env, payload: Value) {
    let raw = serde_json::to_string(&payload).unwrap_or_default();
    crate::events::info(&env, ev::WEBHOOK_EVENT, "webhook accepted", json!({
        "messageType": payload.get("messageType").cloned().unwrap_or(json!(null)),
        "messageId": payload.get("messageId").cloned().unwrap_or(json!(null)),
        "raw": raw.chars().take(400).collect::<String>(),
    })).await;

    // bridge: pulse the heartbeat row + keep a raw copy (forensics)
    let bridge = match bridge::Bridge::from_env(&env) {
        Ok(b) => b,
        Err(e) => {
            crate::events::critical(&env, ev::WEBHOOK_BRIDGE_FAILED, &format!("bridge init failed: {e}"), json!({})).await;
            return;
        }
    };
    let topic_hint = payload
        .get("messageType")
        .or_else(|| payload.get("topic"))
        .and_then(Value::as_str)
        .unwrap_or("WEBHOOK")
        .to_string();
    let _ = bridge.heartbeat_put(&topic_hint).await;
    let _ = bridge.put(&format!("{}/{}", keys::CATALOG, crate::config::now_secs() as u64), &json!({ "raw": payload })).await;

    // topic dispatch — params carry the CJ payload, messageType the topic
    let topic = payload
        .get("messageType")
        .or_else(|| payload.get("topic"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_uppercase();
    let params = payload.get("params").cloned().unwrap_or(payload.clone());
    let message_id = payload.get("messageId").and_then(Value::as_str).unwrap_or("").to_string();

    let outcome = match topic.as_str() {
        "ORDER" | "ORDERCHANGE" => handle_order(&env, &bridge, &params, &message_id).await,
        "LOGISTIC" | "TRACKING" => handle_logistics(&env, &bridge, &params).await,
        "MAKEUP" | "MAKEUPBILL" => handle_makeup(&env, &bridge, &params).await,
        "STOCK" => handle_stock(&env, &params).await,
        _ => {
            crate::events::warn(&env, ev::WEBHOOK_UNHANDLED, &format!("topic {topic}"), json!({ "params": params })).await;
            Ok(false)
        }
    };
    let _ = outcome; // كل دروب/فشل كيتسجل من داخل الـ handlers بوحدهم
}

// ── shared lookups ───────────────────────────────────────────────────────────
/// Resolve the local order for a webhook payload: `STORE-n` order numbers map
/// to the numeric order id; anything else is tried as a CJ order number.
/// Returns the `webhook_find_order` row (`code:'ok'`) or drops with a warn.
async fn find_order_or_drop(
    env: &Env,
    bridge: &bridge::Bridge,
    order_ref: &str,
    cj_order: &str,
    topic: &str,
) -> Option<Value> {
    let store_id = crate::extract_cj_number::extract_store_number(order_ref);
    let found = match bridge.find_order(store_id, cj_order, "").await {
        Ok(r) => r,
        Err(e) => {
            crate::events::warn(env, ev::WEBHOOK_BRIDGE_FAILED, &format!("find_order failed: {e}"), json!({ "orderNumber": order_ref, "topic": topic })).await;
            return None;
        }
    };
    let ok = found.get("code").and_then(Value::as_str) == Some("ok");
    let order_id = found.get("orderId").and_then(Value::as_i64).unwrap_or(0);
    if !ok || order_id <= 0 {
        crate::events::warn(env, ev::WEBHOOK_ORDER_DROPPED, "no local order for webhook", json!({ "orderNumber": order_ref, "cjOrderId": cj_order, "topic": topic, "via": "webhook" })).await;
        return None;
    }
    Some(found)
}

/// `(customer_email, first_name)` from capi_context with production fallbacks.
fn identity_from_ctx(ctx: &Option<Value>) -> (String, String) {
    let email = ctx
        .as_ref()
        .and_then(|c| c.get("customer_email"))
        .and_then(Value::as_str)
        .unwrap_or(crate::email::DEFAULT_FROM)
        .to_string();
    let name = ctx
        .as_ref()
        .and_then(|c| c.get("customer_name"))
        .and_then(Value::as_str)
        .and_then(|n| n.split_whitespace().next())
        .unwrap_or("Valued Customer")
        .to_string();
    (email, name)
}

/// CAPI `content_ids` identity: `vid` first, numeric `id` next, from items[0].
fn content_id_from_ctx(ctx: &Option<Value>) -> String {
    ctx.as_ref()
        .and_then(|c| c.get("items"))
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|first| {
            first
                .get("vid")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| first.get("id").map(|v| v.to_string()))
        })
        .unwrap_or_default()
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

    // find the local order (webhook_find_order — orders table)
    let Some(found) = find_order_or_drop(env, bridge, &order_num, &cj_order, "order").await else {
        return Ok(false);
    };
    let order_id = found.get("orderId").and_then(Value::as_i64).unwrap_or(0);

    // anti-spoof: the claimed CJ order must exist and be alive
    if !cj_order.is_empty() {
        match crate::cj_probe::probe_target(env, bridge, &cj_order).await {
            Ok(true) => {}
            Ok(false) => {
                crate::events::critical(env, ev::WEBHOOK_SPOOF_REJECTED, &format!("probeTarget mismatch for {cj_order}"), json!({ "orderId": order_id, "dup": "dup-alive" })).await;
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
        // purchase CAPI shot (event_id = order id for Meta/TikTok dedup)
        fire_capi(env, bridge, order_id).await;
        let r = bridge
            .mutate_order(order_id, "paid", "", &cj_order, "")
            .await
            .unwrap_or(Value::Null);
        crate::events::info(env, ev::WEBHOOK_MUTATE, "order marked paid", json!({ "orderId": order_id, "changed": r.get("changed"), "code": r.get("code"), "messageId": message_id, "advance": true, "claimed": false })).await;
        return Ok(true);
    }
    if crate::cj_logistics::status_is_shipped(&status) {
        return advance_shipped(env, bridge, order_id, &cj_order, &status).await;
    }
    crate::events::warn(env, ev::WEBHOOK_ORDER_UNKNOWN_STATUS, &status, json!({ "orderId": order_id, "statusRaw": status })).await;
    Ok(false)
}

async fn advance_shipped(
    env: &Env,
    bridge: &bridge::Bridge,
    order_id: i64,
    cj_order: &str,
    status: &str,
) -> Result<bool> {
    let track = cj_logistics_track(env, cj_order).await;
    let Some((track_number, carrier)) = track else {
        crate::events::warn(env, ev::WEBHOOK_LOGISTIC_DROPPED, "shipped without tracking", json!({ "orderId": order_id })).await;
        return Ok(false);
    };

    let ctx = bridge.capi_ctx(order_id).await.ok().flatten();
    let (customer_email, first_name) = identity_from_ctx(&ctx);
    let order_ref = crate::extract_cj_number::parent_order_number(order_id);
    // LC-YYYY-NNNNN الموحد (طلب المالك 2026-12-08) — نفس الرقم اللي كيشوفو الزبون
    // فالموقع، fallback: STORE-ref القديم
    let order_no = ctx
        .as_ref()
        .and_then(|c| c.get("order_number"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| order_ref.clone());

    let (subject, html) = crate::email::shipped(&first_name, &order_no, &track_number);
    match crate::email::send(env, &customer_email, &subject, &html).await {
        Ok(()) => crate::events::info(env, ev::EMAIL_CONFIRM, "shipped email sent", json!({ "orderId": order_id, "carrier": carrier })).await,
        Err(e) => crate::events::warn(env, ev::EMAIL_FAILED, &e.to_string(), json!({ "orderId": order_id })).await,
    }

    let _ = bridge.mutate_order(order_id, "tracking", &track_number, cj_order, "").await;
    let r = bridge
        .mutate_order(order_id, "advance", &track_number, cj_order, "shipped")
        .await
        .unwrap_or(Value::Null);
    crate::events::info(env, ev::CJ_ORDER_SHIPPED, &format!("{order_ref} shipped via {carrier}"), json!({ "orderId": order_id, "tracking": track_number, "changed": r.get("changed"), "statusRaw": status, "via": "webhook" })).await;
    Ok(true)
}

async fn cj_logistics_track(env: &Env, cj_order: &str) -> Option<(String, String)> {
    if cj_order.is_empty() {
        return None;
    }
    let history = crate::cj_logistics::track_history(env, cj_order).await.ok()?;
    crate::cj_logistics::latest_track(&history)
}

async fn fire_capi(env: &Env, bridge: &bridge::Bridge, order_id: i64) {
    let ctx = match bridge.capi_ctx(order_id).await {
        Ok(Some(v)) => v,
        _ => {
            crate::events::warn(env, ev::CAPI_CONTEXT, "no capi context — skipped", json!({ "orderId": order_id })).await;
            return;
        }
    };
    let content_id = content_id_from_ctx(&Some(ctx.clone()));
    let p = crate::capi::Purchase {
        event_id: &order_id.to_string(),
        value: ctx.get("total_amount").and_then(Value::as_f64).unwrap_or(0.0),
        currency: "USD",
        content_id: &content_id,
        source_url: "https://laclarc.com",
        client_ip: None,
        user_agent: None,
        fbp: None,
        fbc: None,
        phone: ctx.get("customer_phone").and_then(Value::as_str),
    };
    let ok_meta = crate::capi::meta_purchase(env, &p).await.unwrap_or(false);
    let ok_tiktok = crate::capi::tiktok_purchase(env, &p).await.unwrap_or(false);
    if !(ok_meta && ok_tiktok) {
        crate::events::warn(env, ev::CAPI_FAILED, "CAPI purchase shot incomplete", json!({ "meta": ok_meta, "tiktok": ok_tiktok, "orderId": order_id })).await;
    }
}

// ── LOGISTIC topic ───────────────────────────────────────────────────────────
async fn handle_logistics(env: &Env, bridge: &bridge::Bridge, params: &Value) -> Result<bool> {
    let order_num = params.get("orderNumber").or_else(|| params.get("cjOrderCode")).and_then(Value::as_str).unwrap_or_default().to_string();
    let current = params.get("currentTrackNumber").or_else(|| params.get("trackNumber")).and_then(Value::as_str).unwrap_or_default().to_string();
    let olds = params.get("trackNumbers").cloned().unwrap_or(json!([]));

    let Some(found) = find_order_or_drop(env, bridge, &order_num, &order_num, "logistics").await else {
        return Ok(false);
    };
    let order_id = found.get("orderId").and_then(Value::as_i64).unwrap_or(0);
    let old_track = found.get("tracking_number").and_then(Value::as_str).unwrap_or_default().to_string();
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
        crate::events::critical(env, ev::WEBHOOK_TRACK_REPLACE_REJECTED, "track mismatch vs CJ history", json!({ "old": old_track, "new": current, "cjCurrent": verified_new, "orderId": order_id })).await;
        return Ok(false);
    }
    if verified.is_none() {
        crate::events::warn(env, ev::WEBHOOK_TRACK_REPLACE_UNVERIFIED, "track replace unverified", json!({ "old": old_track, "new": current, "source": "webhook", "orderId": order_id })).await;
    }

    let ctx = bridge.capi_ctx(order_id).await.ok().flatten();
    let (customer_email, name) = identity_from_ctx(&ctx);
    let order_ref = crate::extract_cj_number::parent_order_number(order_id);
    // LC-YYYY-NNNNN الموحد — fallback: STORE-ref
    let order_no_track = ctx
        .as_ref()
        .and_then(|c| c.get("order_number"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| order_ref.clone());
    let (subject, html) = crate::email::tracking_changed(&name, &order_no_track, &old_track, &current);
    match crate::email::send(env, &customer_email, &subject, &html).await {
        Ok(()) => crate::events::info(env, ev::EMAIL_CONFIRM, "tracking change email sent", json!({ "orderId": order_id })).await,
        Err(e) => crate::events::warn(env, ev::EMAIL_FAILED, &e.to_string(), json!({ "orderId": order_id })).await,
    }
    // track_replace: `force` — the replacement was verified against CJ history
    // above (or explicitly unverified-warned); the validator defaults to
    // fill-empty-only without it.
    let r = bridge
        .mutate_order_force(order_id, "tracking", &current, "", "")
        .await
        .unwrap_or(Value::Null);
    crate::events::info(env, ev::CJ_TRACK_REPLACED, &format!("old {old_track} → new {current}"), json!({ "orderId": order_id, "changed": r.get("changed"), "trackNumbers": olds, "track_replace": true })).await;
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
    // Wallet floor — the makeup webhook is the only event that carries a real
    // `balanceAfter` from CJ, so it is the alert's one honest call site
    // (reconcile's ledger row carries a 0.0 placeholder and must not alert).
    crate::wallet::maybe_min_alert(env, bridge, balance_after, crate::wallet::min_floor(env)).await;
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
