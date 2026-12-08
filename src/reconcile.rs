//! Reconcile — the `*/15` cron's second half + the `0 10` review invites.
//!
//! `run` walks the orders-table safety net (`reconcile_pick` — paid orders
//! with a CJ number but no tracking), reconciles CJ track history
//! (shipped → customer email + CAPI second shot; delivered → `delivered_at`
//! via the forward-only `webhook_mutate` machine), verifies makeup bills and
//! the wallet floor.
//! `review_invites` picks recently-delivered customers (`review_invite_pick`),
//! mints the review token (`review_invite_mark`) and sends the tokened invite
//! via the frontend (`email_review_invite`).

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
    if let Err(e) = wallet_check(&env, &bridge).await {
        crate::events::warn(&env, ev::RECONCILE_PICK_FAILED, &e.to_string(), json!({ "phase": "wallet" })).await;
    }
}

/// CJ wallet probe (docs 2.1 getBalance) — wired 2026-12-09.
/// Until now: the floor alert (`wallet::maybe_min_alert`) had NO caller (dead
/// code — an empty wallet surfaced only as a generic cj_create_failed defer
/// with a 24h retry) and money arriving did NOT resume paused bookings.
/// Now: (1) the floor alert fires, (2) when balance > 0, orders paused on
/// `cj_insufficient_balance` are re-fired in the same tick (JIT resume).
async fn wallet_check(env: &Env, bridge: &bridge::Bridge) -> Result<()> {
    // 🩹 CJ-QPS (2026-12-09): كاش مشترك 5 دقايق (cj_fetch::balance_cached) —
    //    sweep funding gate + هاد المرحلة كيتقاسمو probe واحد (QPS 1/s).
    let Some(amount) = crate::cj_fetch::balance_cached(env).await else {
        // probe فاشل — إنذار مقيّد (مرة فالساعة) باش ما يبقاش صامت
        const FAIL_FLAG: &str = "CJ_WALLET_PROBE_FAIL";
        let at = bridge
            .get(FAIL_FLAG)
            .await
            .ok()
            .flatten()
            .and_then(|v| v.get("at").and_then(Value::as_f64))
            .unwrap_or(0.0);
        if crate::config::now_secs() - at > 3600.0 {
            let _ = bridge
                .put(FAIL_FLAG, &json!({ "at": crate::config::now_secs() }))
                .await;
            crate::events::warn(env, ev::CJ_CONTEXT, "getBalance probe failed", json!({})).await;
        }
        return Ok(());
    };

    // 1) حد الرصيد الأدنى — الكود القديم كان ميت، مربوط دابا (floor من env)
    let min = crate::config::var(env, "CJ_WALLET_MIN")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(50.0);
    crate::wallet::maybe_min_alert(env, bridge, amount, min).await;

    // 2) استئناف JIT — إلا كاين فلوس، عاود الأوردرات الموقوفة على التمويل
    if amount > 0.0 {
        let rows = bridge.funding_pick().await?;
        for (i, row) in rows.iter().enumerate() {
            if i > 0 {
                crate::config::sleep_ms(1200).await; // QPS 1/s
            }
            let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
            if id <= 0 {
                continue;
            }
            match crate::fulfill::fulfill_order(env, bridge, id).await {
                crate::fulfill::Outcome::Booked(number) => {
                    crate::events::info(env, ev::REGULAR_BOOKED, "funding arrived — JIT resume booked", json!({ "orderId": id, "cjOrder": number })).await;
                }
                crate::fulfill::Outcome::AlreadyBooked => {}
                crate::fulfill::Outcome::Deferred(reason) => {
                    crate::events::warn(env, ev::CJ_FUNDING_NEEDED, "resume attempt deferred again", json!({ "orderId": id, "reason": reason })).await;
                }
            }
        }
    }
    Ok(())
}

/// Walk the `reconcile_pick` pool (orders with cj_order_number, no tracking,
/// status processing/shipped/paid) — the cron safety net for orders whose
/// webhooks never arrived.
async fn reconcile_shipped(env: &Env, bridge: &bridge::Bridge) -> Result<()> {
    let rows = bridge.reconcile_pick().await?;
    for row in rows {
        let order_id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
        let status = row
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let cj_order = row
            .get("cj_order_number")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if order_id <= 0 || cj_order.is_empty() {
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
            let r = bridge
                .mutate_order(order_id, "advance", &track, &cj_order, "delivered")
                .await
                .unwrap_or(Value::Null);
            crate::events::info(
                env,
                ev::CJ_ORDER_SHIPPED,
                "delivered",
                json!({ "orderId": order_id, "changed": r.get("changed"), "via": "reconcile" }),
            )
            .await;
            continue;
        }
        if crate::cj_logistics::status_is_shipped(&status_raw) && status != "shipped" {
            advance_shipped(env, bridge, order_id, &cj_order, &track, &carrier).await;
        }
    }
    Ok(())
}

async fn advance_shipped(
    env: &Env,
    bridge: &bridge::Bridge,
    order_id: i64,
    cj_order: &str,
    track: &str,
    carrier: &str,
) {
    // tracking first (idempotent — the validator only fills an empty slot)
    let _ = bridge.mutate_order(order_id, "tracking", track, cj_order, "").await;

    let ctx = bridge.capi_ctx(order_id).await.ok().flatten();
    let (customer_email, first_name) = customer_identity(&ctx);
    let order_ref = crate::extract_cj_number::parent_order_number(order_id);
    // LC-YYYY-NNNNN الموحد (طلب المالك 2026-12-08) — fallback: STORE-ref
    let order_no = ctx
        .as_ref()
        .and_then(|c| c.get("order_number"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| order_ref.clone());

    let (subject, html) = crate::email::shipped(&first_name, &order_no, track);
    match crate::email::send(env, &customer_email, &subject, &html).await {
        Ok(()) => crate::events::info(env, ev::EMAIL_CONFIRM, "reconcile shipped email", json!({ "orderId": order_id, "carrier": carrier, "via": "reconcile" })).await,
        Err(e) => crate::events::warn(env, ev::EMAIL_FAILED, &e.to_string(), json!({ "orderId": order_id })).await,
    }

    let r = bridge
        .mutate_order(order_id, "advance", track, cj_order, "shipped")
        .await
        .unwrap_or(Value::Null);
    crate::events::info(
        env,
        ev::CJ_ORDER_SHIPPED,
        &format!("{order_ref} shipped via {carrier}"),
        json!({ "orderId": order_id, "tracking": track, "changed": r.get("changed"), "probeMatched": true }),
    )
    .await;

    // CAPI second shot — re-fire the purchase event id for dedup
    second_shot(env, order_id, &order_ref, &ctx).await;
}

/// Server CAPI second shot — `event_id` = local order id (string), the exact
/// dedup key the browser pixel uses on the success page.
async fn second_shot(env: &Env, order_id: i64, order_ref: &str, ctx: &Option<Value>) {
    let Some(ctx) = ctx else {
        crate::events::warn(env, ev::CAPI_SECOND_SHOT_FAIL, "no capi_context for second shot", json!({ "orderId": order_id })).await;
        return;
    };
    let content_id = content_id_of(ctx);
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
    if ok_meta || ok_tiktok {
        crate::events::info(env, ev::CAPI_SECOND_SHOT, "second shot accepted", json!({ "meta": ok_meta, "tiktok": ok_tiktok, "orderId": order_id, "event_id": order_ref })).await;
    } else {
        crate::events::warn(env, ev::CAPI_SECOND_SHOT_FAIL, "second shot rejected", json!({ "orderId": order_id })).await;
    }
}

/// `(customer_email, first_name)` — capi_context fields with the production
/// fallbacks (`DEFAULT_FROM` / "Valued Customer").
fn customer_identity(ctx: &Option<Value>) -> (String, String) {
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

/// Product identity for CAPI `content_ids`: `vid` first, numeric `id` next.
fn content_id_of(ctx: &Value) -> String {
    ctx.get("items")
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

/// Makeup-bill verification (P0-27): list CJ makeup bills, compare with the
/// bridge ledger (`CJ_MAKEUP_EVENT`), surface VERIFIED / PAID / CANCELED.
/// 🩹 CJ-AUTH (2026-12-09): كان cj_get (GET) → 16900202 "Request method 'GET'
/// not supported" (كيتكّاش غير دابا حيت الـ auth كانت ميتة قبله) — docs 9.2: POST.
async fn verify_makeup_bills(env: &Env, bridge: &bridge::Bridge) -> Result<()> {
    let data = crate::cj_fetch::cj_post(env, crate::cj_fetch::CJ_BASE, "/shopping/makeup/list", &json!({ "pageNum": 1, "pageSize": 50 })).await?;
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

    // pick: delivered orders that were never invited (orders table query)
    let rows = match bridge.review_pick().await {
        Ok(r) => r,
        Err(e) => {
            crate::events::warn(&env, ev::REVIEW_INVITE_PICK_FAILED, &e.to_string(), json!({})).await;
            return;
        }
    };
    for row in rows {
        let order_id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
        if order_id <= 0 {
            continue;
        }
        // 1) mint review_token (idempotent — WHERE review_token IS NULL)
        if let Err(e) = bridge.review_mark(order_id).await {
            crate::events::warn(&env, ev::REVIEW_INVITE_PICK_FAILED, &e.to_string(), json!({ "orderId": order_id, "phase": "mark" })).await;
            continue;
        }
        // 2) the frontend sends the tokened invite email (email_review_invite)
        match bridge.email_review(order_id).await {
            Ok((true, _)) => {
                crate::events::info(&env, ev::EMAIL_REVIEW_INVITE, "invite sent", json!({ "orderId": order_id })).await;
            }
            Ok((false, reason)) => {
                crate::events::warn(&env, ev::REVIEW_INVITE_PICK_FAILED, &format!("invite not sent: {reason}"), json!({ "orderId": order_id, "reason": reason })).await;
            }
            Err(e) => {
                crate::events::warn(&env, ev::REVIEW_INVITE_PICK_FAILED, &e.to_string(), json!({ "orderId": order_id })).await;
            }
        }
    }
}
