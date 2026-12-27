//! Regular-order fulfillment — books PAID orders at CJ automatically.
//!
//! Fulfills the contract of `pbFulfillRegularOrder` (frontend `lib/pb/pb-fulfill.ts`):
//! POST /api/orders/fulfill { orderId } with header `X-PhaseC-Key: PHASEC_BRIDGE_KEY`.
//!
//! Why this module exists (audit 2026-12-08, CRITICAL #1): the frontend fires
//! `/api/orders/fulfill` after every atomic pending→paid flip (Stripe webhook,
//! Stripe JIT verify, crypto IPN/JIT verify) and after every BaridiMob admin
//! approve — but the endpoint itself was never re-authored here, so paid
//! orders sat in the failed-orders queue with money collected and no CJ
//! booking (`reconcile.rs` only advances orders that ALREADY have a
//! `cj_order_number`).
//!
//! Flow (mirrors `exchange::booking_deferred_phasec` gates exactly):
//!   1. `regular_cj_context` — order row from D1 via the phasec validator
//!   2. idempotency — `cj_order_number` present → AlreadyBooked, no re-book
//!   3. status gate — paid/processing/completed/fulfilled only
//!   4. payment gate — Stripe session re-probe when `stripe_session_id`
//!      exists (crypto/manual are verified by their own flows before the flip)
//!   5. CJ createOrderV3 (V2 fallback) with the shared number-walk
//!   6. success → `regular_booked` (D1: cj_order_number + paid→processing)
//!      + customer confirmation email
//!      failure → `regular_defer` (D1 audit row) + admin email on hard failures
//!
//! Cron safety net: `sweep()` runs on the */15 tick — picks paid orders older
//! than 10 minutes with no CJ number, no exchange token and no recent
//! REGULAR_DEFERRED audit (24h cooldown) — so a fire-and-forget rpc failure or
//! a BaridiMob approve can never strand money permanently.

use serde_json::{json, Value};
use worker::*;

use crate::bridge::Bridge;
use crate::events::types as ev;

/// Outcome of one fulfillment attempt.
pub enum Outcome {
    Booked(String),
    AlreadyBooked,
    Deferred(String),
}

// ── endpoint ────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────

pub async fn entry(mut req: Request, env: &Env) -> Result<Response> {
    let key = crate::config::secret(env, "PHASEC_BRIDGE_KEY").unwrap_or_default();
    let provided = crate::config::header(&req, "x-phasec-key").unwrap_or_default();
    if key.is_empty() || !crate::config::ct_eq(provided.as_bytes(), key.as_bytes()) {
        return crate::config::json_error(401, "Unauthorized");
    }
    let raw = req.text().await.unwrap_or_default();
    let body: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let order_id = body.get("orderId").and_then(Value::as_i64).unwrap_or(0);
    if order_id <= 0 || order_id > 2_000_000_000 {
        return crate::config::json_ok(&json!({ "ok": false, "reason": "bad_order" }));
    }
    let bridge = match Bridge::from_env(env) {
        Ok(b) => b,
        Err(e) => {
            crate::events::critical(env, ev::BRIDGE_CONTEXT_FAILED, &e.to_string(), json!({ "orderId": order_id })).await;
            return crate::config::json_error(500, "Bridge unavailable");
        }
    };
    match fulfill_order(env, &bridge, order_id).await {
        Outcome::Booked(number) => crate::config::json_ok(&json!({ "ok": true, "booked": true, "cjOrder": number })),
        Outcome::AlreadyBooked => crate::config::json_ok(&json!({ "ok": true, "booked": true, "already": true })),
        Outcome::Deferred(reason) => crate::config::json_ok(&json!({ "ok": false, "booked": false, "reason": reason })),
    }
}

// ── cron safety net (*/15 tick, right after reconcile) ──────────────────────

pub async fn sweep(env: Env) {
    let bridge = match Bridge::from_env(&env) {
        Ok(b) => b,
        Err(_) => return, // bridge down — reconcile logs it already
    };
    let rows = match bridge.fulfill_pick().await {
        Ok(r) => r,
        Err(e) => {
            crate::events::warn(&env, ev::BRIDGE_CONTEXT_FAILED, &format!("fulfill_pick: {e}"), json!({})).await;
            return;
        }
    };
    for row in rows {
        let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
        if id <= 0 {
            continue;
        }
        match fulfill_order(&env, &bridge, id).await {
            Outcome::Booked(number) => {
                crate::events::info(&env, ev::REGULAR_BOOKED, "sweep booked straggler", json!({ "orderId": id, "cjOrder": number })).await;
            }
            Outcome::AlreadyBooked => {}
            Outcome::Deferred(reason) => {
                crate::events::warn(&env, ev::REGULAR_CJ_CONTEXT, "sweep deferred", json!({ "orderId": id, "reason": reason })).await;
            }
        }
    }
}

// ── one order — gates + booking + marking ────────────────────────────────────

async fn fulfill_order(env: &Env, bridge: &Bridge, order_id: i64) -> Outcome {
    // 1) context from D1 (via the phasec validator)
    let order = match bridge.regular_ctx(order_id).await {
        Ok(Some(o)) => o,
        Ok(None) => {
            crate::events::warn(env, ev::REGULAR_CJ_CONTEXT, "order_not_found/bad_order", json!({ "orderId": order_id })).await;
            return Outcome::Deferred("order_not_found".into());
        }
        Err(e) => {
            crate::events::critical(env, ev::BRIDGE_CONTEXT_FAILED, &e.to_string(), json!({ "orderId": order_id })).await;
            return Outcome::Deferred("context_failed".into());
        }
    };

    // 2) idempotency — already booked at CJ
    let cj_existing = order.get("cj_order_number").and_then(Value::as_str).unwrap_or_default();
    if !cj_existing.trim().is_empty() {
        return Outcome::AlreadyBooked;
    }

    // 3) status gate — only confirmed-paid statuses may book
    let status = order.get("status").and_then(Value::as_str).unwrap_or_default().to_string();
    if !matches!(status.as_str(), "paid" | "processing" | "completed" | "fulfilled") {
        // not a hard failure — the caller raced ahead of the flip; cron retries
        crate::events::warn(env, ev::REGULAR_CJ_CONTEXT, "bad_status", json!({ "orderId": order_id, "status": status })).await;
        return Outcome::Deferred("bad_status".into());
    }

    // 4) payment gate — Stripe session re-probe (defense in depth, same as
    //    the exchange path). Crypto/BaridiMob orders have no stripe_session_id.
    let order_ref = crate::extract_cj_number::parent_order_number(order_id);
    if crate::stripe::previously_halted(bridge, &order_ref).await {
        crate::events::critical(env, ev::PAYMENT_GATE_DB, "PREVIOUSLY_HALTED", json!({ "orderId": order_id })).await;
        defer(env, bridge, order_id, "previously_halted").await;
        return Outcome::Deferred("previously_halted".into());
    }
    let session_id = order
        .get("stripe_session_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if !session_id.is_empty() {
        match crate::stripe::gate(env, &session_id).await {
            crate::stripe::Gate::Paid { .. } => {}
            crate::stripe::Gate::Unpaid { reason } => {
                crate::stripe::mark_halted(bridge, &order_ref).await;
                crate::events::critical(env, ev::PAYMENT_GATE_API, "INTERCEPTED", json!({ "orderId": order_id, "reason": reason })).await;
                defer(env, bridge, order_id, "payment_gate_intercepted").await;
                notify_admin_hard(env, order_id, "payment gate intercepted", &reason).await;
                return Outcome::Deferred("payment_gate_intercepted".into());
            }
            crate::stripe::Gate::ProbeFailed(e) => {
                crate::events::critical(env, ev::FINANCIAL_GATE_PROBE_FAILED, &e, json!({ "orderId": order_id })).await;
                defer(env, bridge, order_id, "payment_probe_failed").await;
                return Outcome::Deferred("payment_probe_failed".into());
            }
        }
    }

    // 5) CJ payload — shipping + items from the D1 row
    let (ship, ship_err) = parse_shipping(order.get("shipping_address"));
    if let Some(err) = ship_err {
        defer(env, bridge, order_id, &err).await;
        notify_admin_hard(env, order_id, "shipping address unusable", &err).await;
        return Outcome::Deferred(err);
    }
    let items = parse_items(order.get("items"));
    if items.is_empty() {
        defer(env, bridge, order_id, "items_missing").await;
        notify_admin_hard(env, order_id, "no bookable items", "items JSON had no {vid, quantity} entries").await;
        return Outcome::Deferred("items_missing".into());
    }

    let name = order.get("customer_name").and_then(Value::as_str).unwrap_or("customer");
    let phone = order.get("customer_phone").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or("1234567890");

    let base = order
        .get("order_number")
        .and_then(Value::as_str)
        .and_then(crate::extract_cj_number::extract_store_number)
        .unwrap_or(order_id);

    let mut booked: Option<String> = None;
    let mut last_error = String::new();
    for (attempt, n) in crate::extract_cj_number::walk(base).enumerate() {
        if attempt as u32 > crate::extract_cj_number::NUMBER_WALK_CAP {
            break;
        }
        let payload = build_cj_order(env, &ship, name, phone, &items, n);
        match crate::cj_fetch::cj_post(env, crate::cj_fetch::CJ_BASE, "/shopping/order/createOrderV3", &payload).await {
            Ok(data) => {
                let cj = data
                    .get("orderId")
                    .or_else(|| data.get("cjOrderId"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                crate::extract_cj_number::record_bump(bridge, base, attempt as u32, "").await;
                if cj.is_empty() {
                    last_error = "cj response had no orderId".into();
                    break;
                }
                booked = Some(cj);
                break;
            }
            Err(e) => {
                last_error = e.to_string();
                if last_error.contains("exist") || last_error.contains("duplicate") || last_error.contains("already") {
                    crate::extract_cj_number::record_bump(bridge, base, attempt as u32 + 1, &last_error).await;
                    continue; // duplicate orderNumber → next candidate
                }
                if last_error.contains("logisticsMiss") || last_error.contains("interceptOrderReasons") {
                    if let Ok(data2) = crate::cj_fetch::cj_post(env, crate::cj_fetch::CJ_BASE, "/shopping/order/createOrderV2", &payload).await {
                        let cj = data2
                            .get("orderId")
                            .or_else(|| data2.get("cjOrderId"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if !cj.is_empty() {
                            booked = Some(cj);
                            break;
                        }
                    }
                }
                break; // hard CJ error — defer, do not hammer
            }
        }
    }

    // 6) mark + email
    match booked {
        Some(cj) => {
            if let Err(e) = bridge.regular_booked(order_id, &cj).await {
                crate::events::critical(env, ev::REGULAR_BOOK_FAILED, &format!("regular_booked failed: {e}"), json!({ "orderId": order_id, "cjOrder": cj })).await;
                // CJ order EXISTS but D1 mark failed — re-running is safe
                // (idempotency step will not re-book because …cj number is only
                // in D1). Admin must paste the number — notify loudly.
                notify_admin_hard(env, order_id, "CJ booked but D1 mark failed", &format!("cj={cj}: {e}")).await;
                return Outcome::Deferred("book_mark_failed".into());
            }
            crate::events::info(env, ev::REGULAR_BOOKED, "CJ order booked", json!({ "orderId": order_id, "cj_order": cj })).await;
            confirm_email(env, &order, order_id, &cj).await;
            Outcome::Booked(cj)
        }
        None => {
            crate::events::critical(env, ev::CJ_CONTEXT, "cj_create_failed", json!({ "orderId": order_id, "lastError": last_error })).await;
            defer(env, bridge, order_id, "cj_create_failed").await;
            notify_admin_hard(env, order_id, "CJ create failed", &last_error).await;
            Outcome::Deferred("cj_create_failed".into())
        }
    }
}

// ── defer + admin email helpers ──────────────────────────────────────────────

async fn defer(env: &Env, bridge: &Bridge, order_id: i64, reason: &str) {
    let _ = bridge.regular_defer(order_id, reason).await;
}

async fn notify_admin_hard(env: &Env, order_id: i64, title: &str, detail: &str) {
    let html = format!(
        "<h2>Regular fulfillment deferred</h2><p>Order <b>#{order_id}</b>: {}</p><pre>{}</pre>",
        crate::email::escape(title),
        crate::email::escape(detail)
    );
    let _ = crate::email::notify_admin(env, "[Laclarc] Regular fulfillment deferred", &html).await;
}

// ── payload builders ─────────────────────────────────────────────────────────

/// ISO-2 → CJ country name. Unknown/unsupported codes defer the booking
/// instead of shipping to the wrong country (fail-visible).
fn country_name(code: &str) -> Option<&'static str> {
    match code.to_ascii_uppercase().as_str() {
        "US" => Some("United States"),
        "CA" => Some("Canada"),
        "MX" => Some("Mexico"),
        "BR" => Some("Brazil"),
        "AR" => Some("Argentina"),
        "CL" => Some("Chile"),
        "CO" => Some("Colombia"),
        "PE" => Some("Peru"),
        "DZ" => Some("Algeria"),
        "MA" => Some("Morocco"),
        "TN" => Some("Tunisia"),
        "EG" => Some("Egypt"),
        "SA" => Some("Saudi Arabia"),
        "AE" => Some("United Arab Emirates"),
        "QA" => Some("Qatar"),
        "KW" => Some("Kuwait"),
        "BH" => Some("Bahrain"),
        "OM" => Some("Oman"),
        "JO" => Some("Jordan"),
        "LB" => Some("Lebanon"),
        "IL" => Some("Israel"),
        "TR" => Some("Turkey"),
        "GB" => Some("United Kingdom"),
        "IE" => Some("Ireland"),
        "FR" => Some("France"),
        "ES" => Some("Spain"),
        "PT" => Some("Portugal"),
        "IT" => Some("Italy"),
        "DE" => Some("Germany"),
        "NL" => Some("Netherlands"),
        "BE" => Some("Belgium"),
        "LU" => Some("Luxembourg"),
        "CH" => Some("Switzerland"),
        "AT" => Some("Austria"),
        "SE" => Some("Sweden"),
        "NO" => Some("Norway"),
        "DK" => Some("Denmark"),
        "FI" => Some("Finland"),
        "IS" => Some("Iceland"),
        "PL" => Some("Poland"),
        "CZ" => Some("Czech Republic"),
        "SK" => Some("Slovakia"),
        "HU" => Some("Hungary"),
        "RO" => Some("Romania"),
        "BG" => Some("Bulgaria"),
        "GR" => Some("Greece"),
        "HR" => Some("Croatia"),
        "SI" => Some("Slovenia"),
        "EE" => Some("Estonia"),
        "LV" => Some("Latvia"),
        "LT" => Some("Lithuania"),
        "CY" => Some("Cyprus"),
        "MT" => Some("Malta"),
        "AU" => Some("Australia"),
        "NZ" => Some("New Zealand"),
        "JP" => Some("Japan"),
        "KR" => Some("South Korea"),
        "SG" => Some("Singapore"),
        "HK" => Some("Hong Kong"),
        "MY" => Some("Malaysia"),
        "TH" => Some("Thailand"),
        "PH" => Some("Philippines"),
        "ID" => Some("Indonesia"),
        "IN" => Some("India"),
        "ZA" => Some("South Africa"),
        "PR" => Some("Puerto Rico"),
        "DO" => Some("Dominican Republic"),
        "CR" => Some("Costa Rica"),
        "PA" => Some("Panama"),
        _ => None,
    }
}

/// Parse `orders.shipping_address` (JSON string with Stripe/manual/crypto
/// shape, or the literal 'Pending'/'Online Store Purchase' placeholders).
/// Returns `(parsed, Some(defer_reason))` when unusable.
fn parse_shipping(v: Option<&Value>) -> (Value, Option<String>) {
    let raw = match v {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    if parsed.is_object() {
        let obj = parsed.clone();
        let line1 = obj.get("line1").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        let country = obj.get("country").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        let is_placeholder = line1.eq_ignore_ascii_case("pending")
            || line1.eq_ignore_ascii_case("online store purchase");
        if is_placeholder || country.is_empty() {
            return (Value::Null, Some("shipping_incomplete".into()));
        }
        if country_name(&country).is_none() {
            return (Value::Null, Some(format!("country_unsupported:{country}")));
        }
        return (obj, None);
    }
    (Value::Null, Some("shipping_incomplete".into()))
}

/// `orders.items` (JSON array | JSON string) → `[{vid, quantity}]` with
/// positive quantities and non-empty vids only.
fn parse_items(v: Option<&Value>) -> Vec<Value> {
    let raw = match v {
        Some(Value::String(s)) if !s.trim().is_empty() => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        Some(other) => other.clone(),
        None => Value::Null,
    };
    let arr = raw.as_array().cloned().unwrap_or_default();
    arr.into_iter()
        .filter_map(|it| {
            let vid = it.get("vid").and_then(Value::as_str)?.trim().to_string();
            if vid.is_empty() {
                return None;
            }
            let qty = it.get("quantity").and_then(Value::as_i64).unwrap_or(0);
            if qty <= 0 || qty > 999 {
                return None;
            }
            Some(json!({ "vid": vid, "quantity": qty }))
        })
        .collect()
}

/// CJ createOrderV3 payload — same shape the exchange path books with
/// (`build_cj_order` in exchange.rs), sourced from the orders row instead of
/// the exchange record.
fn build_cj_order(env: &Env, ship: &Value, name: &str, phone: &str, items: &[Value], n: i64) -> Value {
    let get = |k: &str| ship.get(k).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let country = get("country");
    // borrow قبل move — country كيتستهلك فالاسم ثم يتحرك للكود
    let country_name_str = country_name(&country).unwrap_or("United States").to_string();
    json!({
        "orderNumber": crate::extract_cj_number::parent_order_number(n),
        "fromCountryCode": "CN",
        "shippingCountryCode": country,
        "shippingCountry": country_name_str,
        "shippingProvince": get("state"),
        "shippingCity": get("city"),
        "shippingAddress": { "line1": get("line1"), "line2": get("line2") },
        "shippingZip": if get("postal_code").is_empty() { "10001".to_string() } else { get("postal_code") },
        "shippingPhone": phone,
        "shippingCustomerName": name,
        "payType": "BALANCE",
        "productQuantity": items,
        "storeLineItemId": crate::extract_cj_number::line_item_id(n),
        "logisticsMiss": false,
        "interceptOrderReasons": [],
        "shopLogisticsType": "",
        "isSandbox": crate::sandbox_flag::is_sandbox(env),
        "platforms": "LACLARC_ORDER",
    })
}

// ── customer confirmation email ──────────────────────────────────────────────

/// Order confirmation — rpc is the sole confirmation sender for paid orders
/// (the frontend webhook comment: "rpc هو المرسل الوحيد لإيميل التأكيد").
async fn confirm_email(env: &Env, order: &Value, order_id: i64, cj: &str) {
    let to = order.get("customer_email").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    if to.is_empty() || !to.contains('@') {
        return; // crypto pre-payment orders may have empty email — silent skip
    }
    let name = order.get("customer_name").and_then(Value::as_str).unwrap_or("Valued Customer");
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2 style=\"color:{};\">Your order is confirmed</h2>\
<p>Good news {}, your order <strong>#{}</strong> has been paid and booked with our supplier \
(reference <strong>{}</strong>) and is being prepared.</p>\
<p>We will email you the tracking number as soon as it ships.</p>\
<p>Thank you for shopping with Laclarc!</p></div>",
        crate::email::SERENE_PRIMARY,
        crate::email::escape(name),
        order_id,
        crate::email::escape(cj)
    );
    match crate::email::send(env, &to, "Your Laclarc order is confirmed", &html).await {
        Ok(()) => {
            crate::events::info(env, ev::EMAIL_CONFIRM, "order confirmation sent", json!({ "orderId": order_id })).await;
        }
        Err(e) => {
            crate::events::warn(env, ev::EMAIL_FAILED, &e.to_string(), json!({ "orderId": order_id })).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // parse_items — the preconditions of the CJ booking: non-empty vid, 1..=999 qty.
    // Everything else is dropped, never panics, and never sends a bad item to CJ.
    #[test]
    fn parses_a_plain_json_string() {
        let items = parse_items(Some(&json!("[{\"vid\":\"v1\",\"quantity\":2},{\"vid\":\"v2\",\"quantity\":1}]")));
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["vid"], "v1");
        assert_eq!(items[0]["quantity"], 2);
    }

    #[test]
    fn accepts_a_direct_array_value() {
        let items = parse_items(Some(&json!([{"vid":"a","quantity":1}])));
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn drops_empty_vids_and_bad_quantities() {
        let raw = json!([
            {"vid":"","quantity":1},        // empty vid → dropped
            {"vid":"ok","quantity":0},      // zero → dropped
            {"vid":"ok","quantity":-3},     // negative → dropped
            {"vid":"ok","quantity":1000},   // past the limit → dropped
            {"vid":"ok","quantity":999},    // boundary → kept
            {"vid":"ok"},                   // missing qty → dropped
            {"quantity":1},                 // missing vid → dropped
            {"vid":"ok","quantity":1.5}     // non-integer → dropped (as_i64 fails → 0)
        ]);
        let items = parse_items(Some(&raw));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["vid"], "ok");
        assert_eq!(items[0]["quantity"], 999);
    }

    #[test]
    fn junk_inputs_yield_an_empty_booking_never_a_panic() {
        assert!(parse_items(None).is_empty());
        assert!(parse_items(Some(&Value::Null)).is_empty());
        assert!(parse_items(Some(&json!("not json"))).is_empty()); // malformed string → Null → empty
        assert!(parse_items(Some(&json!(42))).is_empty());
        assert!(parse_items(Some(&json!(""))).is_empty());
        assert!(parse_items(Some(&json!("[{\"vid\":\"v\"}]"))).is_empty()); // qty missing → dropped
    }
}
