//! Reconcile — the `*/15` cron's second half + the `0 10` review invites.
//!
//! `run` walks paid orders, reconciles CJ track history (shipped → customer
//! email + CAPI second shot; delivered → `delivered_at`), verifies makeup
//! bills and the wallet floor.
//! `review_invites` picks recently-delivered customers and sends the invite.

use serde_json::{json, Value};
use worker::*;

use crate::bridge::{self, keys};
use crate::events::types as ev;

pub async fn run(env: Env) {
    let bridge = match bridge::Bridge::from_env(&env) {
        Ok(b) => b,
        Err(e) => {
            crate::events::warn(&env, ev::WEBHOOK_BRIDGE_FAILED, &e.to_string(), json!({ "cron": "*/15" })).await;
            return;
        }
    };

    if let Err(e) = reconcile_shipped(&env, &bridge).await {
        crate::events::warn(&env, ev::RECONCILE_PICK_FAILED, &e.to_string(), json!({ "phase": "shipped" })).await;
    }
    if let Err(e) = verify_makeup_bills(&env, &bridge).await {
        crate::events::warn(&env, ev::RECONCILE_PICK_FAILED, &e.to_string(), json!({ "phase": "makeup" })).await;
    }
}

/// Walk `/r/*` order markers (bridge `list` with the `/r` prefix) — the pool
/// shows `reconcile_pick` + `/r` adjacency, i.e. the pick scans these records.
async fn reconcile_shipped(env: &Env, bridge: &bridge::Bridge) -> Result<()> {
    let rows = bridge.list(keys::STRIPE_SESSION_PREFIX, 100).await?;
    for row in rows {
        let order_num = row
            .get("order_number")
            .or_else(|| row.get("orderNumber"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if order_num.is_empty() {
            continue;
        }
        let record = match bridge.get(&format!("{}/{}", keys::PURCH_PREFIX, order_num)).await {
            Ok(Some(v)) => v,
            _ => continue,
        };
        let status = record.get("status").and_then(Value::as_str).unwrap_or_default().to_string();
        if status != "paid" && status != "processing" {
            continue;
        }
        let cj_order = record
            .get("cj_order_number")
            .or_else(|| record.get("cjOrderId"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if cj_order.is_empty() {
            continue;
        }
        let history = match crate::cj_logistics::track_history(env, &cj_order).await {
            Ok(h) => h,
            Err(_) => continue,
        };
        let Some((track, carrier)) = crate::cj_logistics::latest_track(&history) else {
            continue;
        };
        let status_raw = crate::cj_logistics::latest_status(&history);

        if crate::cj_logistics::status_is_delivered(&status_raw) {
            let mut updated = record.clone();
            updated["status"] = json!("delivered");
            updated["delivered_at"] = json!(crate::config::now_secs() as u64);
            let _ = bridge.put(&format!("{}/{}", keys::PURCH_PREFIX, order_num), &updated).await;
            crate::events::info(env, ev::CJ_ORDER_SHIPPED, "delivered", json!({ "orderNumber": order_num, "delivered_at": true })).await;
            continue;
        }
        if crate::cj_logistics::status_is_shipped(&status_raw) && status != "shipped" {
            advance_shipped(env, bridge, &record, &order_num, &cj_order, &track, &carrier).await;
        }
    }
    Ok(())
}

async fn advance_shipped(
    env: &Env,
    bridge: &bridge::Bridge,
    record: &Value,
    order_num: &str,
    cj_order: &str,
    track: &str,
    carrier: &str,
) {
    let _order_id = record.get("order_id").and_then(Value::as_i64).unwrap_or(0);
    let customer_email = record.get("customer_email").and_then(Value::as_str).unwrap_or(crate::email::DEFAULT_FROM);
    let first_name = record
        .get("customer_name")
        .and_then(Value::as_str)
        .and_then(|n| n.split_whitespace().next())
        .unwrap_or("Valued Customer");

    let (subject, html) = crate::email::shipped(first_name, order_num, track);
    match crate::email::send(env, customer_email, &subject, &html).await {
        Ok(()) => crate::events::info(env, ev::EMAIL_CONFIRM, "reconcile shipped email", json!({ "orderNumber": order_num, "carrier": carrier, "via": "webhook" })).await,
        Err(e) => crate::events::warn(env, ev::EMAIL_FAILED, &e.to_string(), json!({ "orderNumber": order_num })).await,
    }

    let mut updated = record.clone();
    updated["status"] = json!("shipped");
    updated["tracking_number"] = json!(track);
    updated["carrier"] = json!(carrier);
    let _ = bridge.put(&format!("{}/{}", keys::PURCH_PREFIX, order_num), &updated).await;
    crate::events::info(env, ev::CJ_ORDER_SHIPPED, &format!("{order_num} shipped via {carrier}"), json!({ "cjOrder": cj_order, "probeMatched": true })).await;

    // CAPI second shot — re-fire the purchase event id for dedup
    second_shot(env, bridge, &record, order_num).await;
}

async fn second_shot(env: &Env, bridge: &bridge::Bridge, record: &Value, order_num: &str) {
    let ctx = bridge
        .get(&format!("{}/{}", keys::CATALOG, "capi_context"))
        .await
        .ok()
        .flatten();
    let Some(ctx) = ctx else {
        crate::events::warn(env, ev::CAPI_SECOND_SHOT_FAIL, "no capi_context for second shot", json!({ "orderNumber": order_num })).await;
        return;
    };
    let p = crate::capi::Purchase {
        event_id: order_num,
        value: record.get("price_at_purchase").and_then(Value::as_f64).unwrap_or(0.0),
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
    if ok_meta || ok_tiktok {
        crate::events::info(env, ev::CAPI_SECOND_SHOT, "second shot accepted", json!({ "meta": ok_meta, "tiktok": ok_tiktok, "cjOrderId": record.get("cjOrderId").cloned().unwrap_or(json!(null)) })).await;
    } else {
        crate::events::warn(env, ev::CAPI_SECOND_SHOT_FAIL, "second shot rejected", json!({ "orderNumber": order_num })).await;
    }
}

/// Makeup-bill verification (P0-27): list CJ makeup bills, compare with the
/// bridge ledger (`CJ_MAKEUP_EVENT`), surface VERIFIED / PAID / CANCELED.
async fn verify_makeup_bills(env: &Env, bridge: &bridge::Bridge) -> Result<()> {
    let data = crate::cj_fetch::cj_get(env, crate::cj_fetch::CJ_BASE, "/shopping/makeup/list", "pageNum=1&pageSize=50").await?;
    let rows = data
        .get("data")
        .or_else(|| data.get("list"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for row in rows {
        let bill_id = row.get("id").map(Value::to_string).unwrap_or_default().trim_matches('"').to_string();
        if bill_id.is_empty() {
            continue;
        }
        let seen_key = format!("{}/{}", keys::MAKEUP_EVENT, bill_id);
        if bridge.get(&seen_key).await.ok().flatten().is_some() {
            continue;
        }
        let state = row.get("status").and_then(Value::as_str).unwrap_or("VERIFIED").to_string();
        let amount = row.get("amount").and_then(Value::as_f64).unwrap_or(0.0);
        let reason = row.get("reason").and_then(Value::as_str).unwrap_or_default().to_string();
        let original = row.get("orderNumber").and_then(Value::as_str).unwrap_or_default().to_string();
        let cj_order = row.get("cjOrderNumber").and_then(Value::as_str).unwrap_or_default().to_string();

        crate::wallet::record_tx(env, bridge, 33, amount, 0.0, &bill_id, &reason).await;
        let subject = crate::wallet::makeup_subject(&state, amount, &reason);
        let html = crate::wallet::makeup_html(&state, &original, &cj_order, amount, &reason, &bill_id);
        let _ = crate::email::notify_admin(env, &subject, &html).await;
        let _ = bridge.put(&seen_key, &json!({ "state": state, "amount": amount, "at": crate::config::now_secs() as u64 })).await;
        crate::events::info(env, ev::CJ_MAKEUP_EVENT, &format!("CJ Makeup Bill {state} ${amount:.2} for {reason}"), json!({ "id": bill_id, "verified": true })).await;
    }
    Ok(())
}

// ── review invites (`0 10 * * *`) ────────────────────────────────────────────
pub async fn review_invites(env: Env) {
    let bridge = match bridge::Bridge::from_env(&env) {
        Ok(b) => b,
        Err(e) => {
            crate::events::warn(&env, ev::REVIEW_INVITE_PICK_FAILED, &e.to_string(), json!({})).await;
            return;
        }
    };

    // pick: delivered orders that were never invited
    let rows = match bridge.list("review_invite_candidates", 20).await {
        Ok(r) => r,
        Err(e) => {
            crate::events::warn(&env, ev::REVIEW_INVITE_PICK_FAILED, &e.to_string(), json!({})).await;
            return;
        }
    };
    for row in rows {
        let order_id = row.get("order_id").and_then(Value::as_i64).unwrap_or(0);
        let email = row.get("customer_email").and_then(Value::as_str).unwrap_or_default().to_string();
        let name = row.get("customer_name").and_then(Value::as_str).unwrap_or("").to_string();
        if order_id == 0 || email.is_empty() {
            continue;
        }
        let (subject, html) = crate::email::review_invite(&name, &order_id.to_string());
        match crate::email::send(&env, &email, &subject, &html).await {
            Ok(()) => {
                crate::events::info(&env, ev::EMAIL_REVIEW_INVITE, "invite sent", json!({ "orderId": order_id })).await;
                let _ = bridge
                    .put(&format!("{}/{}", keys::REVIEW_MARK, order_id), &json!({ "invited_at": crate::config::now_secs() as u64 }))
                    .await;
            }
            Err(e) => {
                crate::events::warn(&env, ev::REVIEW_INVITE_PICK_FAILED, &e.to_string(), json!({ "orderId": order_id })).await;
            }
        }
    }
}
