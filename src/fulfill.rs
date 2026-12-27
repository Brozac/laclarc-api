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
//!   5. CJ create with the shared number-walk — payType chosen by funding mode
//!      (4.5): balance > 0 → 2 = wallet-pay at creation, riding createOrderV2
//!      (CJ 2026-12-13: V3 ignores payType — official fix "use Create Order V2
//!      with payType=2 instead") · balance ≤ 0 → 3 on createOrderV3 (create
//!      UNPAID — owner settles with card)
//!   6. success → `regular_booked` (D1: cj_order_number + paid→processing)
//!      + customer confirmation email (+ owner settlement email when UNPAID)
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
    for (i, row) in rows.iter().enumerate() {
        let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
        if id <= 0 {
            continue;
        }
        if i > 0 {
            crate::config::sleep_ms(1200).await; // CJ QPS 1/s — التباعد إجباري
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

/// pub(crate): the reconcile wallet-check resume (JIT funding) re-fires it.
pub(crate) async fn fulfill_order(env: &Env, bridge: &Bridge, order_id: i64) -> Outcome {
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

    // 4.5) funding mode (2026-12-09 — قرار المالك): الرصيد ما بقاش كيحدد «واش
    //      كنحجزو» — كيحدد «كيفاش كنحجزو». wallet خاوي = الطلب كيتسجل فـ CJ
    //      غير مسدد (payType=3 — docs 1.2 «仅创建订单») كيتجمع فـ My CJ →
    //      Orders → Awaiting payment والمالك كيسويه بالبطاقة. رصيد > 0 =
    //      payType=2 (أداء من المحفظة فالإنشاء — JIT كامل). فشل القراءة =
    //      payType=2 — CJ كيرفض الرصيد الناقص بوضوح والـ payType=3 fallback
    //      تحت (cj_adopt/create) كيغطيها بلا فقدان الطلب.
    //      ⚠️ CJ 2026-12-13: createOrderV3 ولا create-only رسمياً — كيتجاهل
    //      payType كامل ("it does not read payType (the value is ignored;
    //      payType=2 does not deduct your balance)") والأداء من المحفظة
    //      فالإنشاء تنقل رسمياً لـ createOrderV2: "To pay with balance while
    //      creating the order, use 1.1 Create Order V2 with payType=2
    //      instead". علاش payType=2 كيمشي عبر V2 تحت، وpayType=3 بقى على V3.
    let balance_known = cj_balance(env).await;
    let pay_type = match balance_known {
        Some(b) if b <= 0.0 => 3,
        _ => 2,
    };

    let name = order.get("customer_name").and_then(Value::as_str).unwrap_or("customer");
    // ✋ audit 2026-12-11 — التيليفون إجباري لـ CJ: الكاريير كيعيّط للزبون للتسليم.
    // بلا تيليفون = defer مرئي + إيميل للأدمن (ما كنفبركوش رقم وهمي — فشل
    // تيليصين مضمون والزبون ما كيتوصلش بطلبو). Stripe phone_number_collection
    // مفعّل + فورم crypto v2 كيجمعو — الغياب اليوم استثناء نادر يستاهل تدخل يدوي.
    let phone = order
        .get("customer_phone")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if phone.is_none() {
        defer(env, bridge, order_id, "phone_missing").await;
        notify_admin_hard(
            env,
            order_id,
            "customer phone missing — cannot book at CJ",
            "orders.customer_phone is empty. CJ carriers need a reachable phone. Fix it in the admin panel, then re-run fulfillment.",
        ).await;
        return Outcome::Deferred("phone_missing".into());
    }
    let phone = phone.unwrap();

    let base = order
        .get("order_number")
        .and_then(Value::as_str)
        .and_then(crate::extract_cj_number::extract_store_number)
        .unwrap_or(order_id);

    let mut booked: Option<String> = None;
    let mut booked_unpaid = pay_type == 3;
    let mut cj_amount: Option<f64> = None;
    let mut last_error = String::new();

    // 4.6) freight — `logisticName` إجباري فـ createOrderV3 (docs 1.2/1.3):
    //      freightCalculate → أول خيار متاح. فشل = defer مرئي (ما كنخمّنوش).
    let ship_country = ship.get("country").and_then(Value::as_str).unwrap_or("US");
    let freight_body = json!({
        "startCountryCode": "CN",
        "endCountryCode": ship_country,
        "products": items.iter().map(|it| json!({
            "vid": it.get("vid"), "quantity": it.get("quantity"),
        })).collect::<Vec<_>>(),
    });
    let logistic = match crate::cj_fetch::cj_post(env, crate::cj_fetch::CJ_BASE, "/logistic/freightCalculate", &freight_body).await {
        Ok(d) => crate::cj_fetch::find_logistic_name(&d).unwrap_or_default(),
        Err(e) => {
            last_error = e.to_string();
            String::new()
        }
    };
    if logistic.is_empty() {
        last_error = if last_error.is_empty() { "freightCalculate returned no logistics option".into() } else { last_error };
        crate::events::critical(env, ev::CJ_CONTEXT, "freight/logistics unavailable", json!({ "orderId": order_id, "lastError": last_error })).await;
        defer(env, bridge, order_id, "logistics_unavailable").await;
        notify_admin_hard(env, order_id, "no CJ logistics option for this destination", &last_error).await;
        return Outcome::Deferred("logistics_unavailable".into());
    }

    for (attempt, n) in crate::extract_cj_number::walk(base).enumerate() {
        if attempt as u32 > crate::extract_cj_number::NUMBER_WALK_CAP {
            break;
        }
        let payload = build_cj_order(env, &ship, name, &phone, &items, n, &logistic, pay_type);
        // CJ 2026-12-13: payType=2 → createOrderV2 (V3 ما بقاش كيقرا payType)
        // payType=3 → createOrderV3 (create-only — العقد الرسمي الحالي)
        let create_url = if pay_type == 2 { "/shopping/order/createOrderV2" } else { "/shopping/order/createOrderV3" };
        match crate::cj_fetch::cj_post(env, crate::cj_fetch::CJ_BASE, create_url, &payload).await {
            Ok(data) => {
                let cj = extract_cj_id(&data);
                crate::extract_cj_number::record_bump(bridge, base, attempt as u32, "").await;
                if cj.is_empty() {
                    last_error = "cj response had no orderId".into();
                    break;
                }
                cj_amount = cj_amount_of(&data);
                booked = Some(cj);
                break;
            }
            Err(e) => {
                last_error = e.to_string();
                if last_error.contains("exist") || last_error.contains("duplicate") || last_error.contains("already") {
                    crate::extract_cj_number::record_bump(bridge, base, attempt as u32 + 1, &last_error).await;
                    continue; // duplicate orderNumber → next candidate
                }
                // funding fallback (2026-12-09): payType=2 ترفض الرصيد الناقص —
                // CJ ممكن يكون خلق الطلب قبل ما يفشل الأداء → تبناه (cj_adopt)،
                // وإلا ما كانش → عاود أنشئو غير مسدد (payType=3) بنفس الرقم.
                // عمرو ما نقفزو لرقم آخر قبل التبنّي — خطر طلب مزدوج.
                if is_funding_error(&last_error) && pay_type != 3 {
                    match cj_adopt(env, &crate::extract_cj_number::parent_order_number(n)).await {
                        Some((cj, amount)) => {
                            cj_amount = amount;
                            booked = Some(cj);
                            booked_unpaid = true;
                            break;
                        }
                        None => {
                            let payload3 = build_cj_order(env, &ship, name, &phone, &items, n, &logistic, 3);
                            match crate::cj_fetch::cj_post(env, crate::cj_fetch::CJ_BASE, "/shopping/order/createOrderV3", &payload3).await {
                                Ok(data3) => {
                                    let cj3 = extract_cj_id(&data3);
                                    if !cj3.is_empty() {
                                        crate::extract_cj_number::record_bump(bridge, base, attempt as u32, "").await;
                                        cj_amount = cj_amount_of(&data3);
                                        booked = Some(cj3);
                                        booked_unpaid = true;
                                        break;
                                    }
                                    last_error = "payType=3 retry: cj response had no orderId".into();
                                }
                                Err(e3) => {
                                    last_error = e3.to_string();
                                    if last_error.contains("exist") || last_error.contains("duplicate") || last_error.contains("already") {
                                        if let Some((cj, amount)) = cj_adopt(env, &crate::extract_cj_number::parent_order_number(n)).await {
                                            cj_amount = amount;
                                            booked = Some(cj);
                                            booked_unpaid = true;
                                            break;
                                        }
                                        crate::extract_cj_number::record_bump(bridge, base, attempt as u32 + 1, &last_error).await;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                }
                // shape-rejection fallback: غير فمسار UNPAID (payType=3) —
                // الجوج endpoints هنا = إنشاء بلا أداء. فمسار payType=2 ممنوع
                // النقاش الصامت: V3 كيتجاهل payType (2026-12-13) → كيخلق غير
                // مسدد بلا ما يبان → defer مرئي أحسن (fail-visible).
                if pay_type != 2
                    && (last_error.contains("logisticsMiss") || last_error.contains("interceptOrderReasons"))
                {
                    if let Ok(data2) = crate::cj_fetch::cj_post(env, crate::cj_fetch::CJ_BASE, "/shopping/order/createOrderV2", &payload).await {
                        let cj = extract_cj_id(&data2);
                        if !cj.is_empty() {
                            cj_amount = cj_amount_of(&data2);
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
            crate::events::info(env, ev::REGULAR_BOOKED, &format!("CJ order booked (payType={pay_type})",), json!({ "orderId": order_id, "cj_order": cj, "amount": cj_amount, "unpaid": booked_unpaid })).await;
            if booked_unpaid {
                // غير مسدد فـ CJ — المالك كيسويه بالبطاقة (نموذج 2026-12-09)
                let order_ref = order.get("order_number").and_then(Value::as_str).unwrap_or("#");
                let store_total = order.get("total").and_then(Value::as_f64).unwrap_or(0.0);
                crate::events::warn(env, ev::CJ_FUNDING_NEEDED, "CJ order created UNPAID (payType=3) — owner settles with card", json!({ "orderId": order_id, "cj_order": cj, "amount": cj_amount, "balance": balance_known })).await;
                settlement_email(env, bridge, order_id, order_ref, store_total, &cj, cj_amount, balance_known).await;
            }
            confirm_email(env, &order, order_id, &cj).await;
            Outcome::Booked(cj)
        }
        None => {
            if is_funding_error(&last_error) {
                // آخر سطر دفاع: حتى payType=3 (غير إنشاء) ترفض بمشكل تمويل —
                // وقفة سريعة (20د) مع إيميل؛ ما خلقنا والو فـ CJ.
                crate::events::critical(env, ev::CJ_FUNDING_NEEDED, "CJ wallet insufficient — even UNPAID create refused — booking paused", json!({ "orderId": order_id, "balance": balance_known, "cjError": last_error })).await;
                funding_email(env, bridge, order_id, &order, balance_known, &last_error).await;
                defer(env, bridge, order_id, "cj_insufficient_balance").await;
                Outcome::Deferred("cj_insufficient_balance".into())
            } else {
                crate::events::critical(env, ev::CJ_CONTEXT, "cj_create_failed", json!({ "orderId": order_id, "lastError": last_error })).await;
                defer(env, bridge, order_id, "cj_create_failed").await;
                notify_admin_hard(env, order_id, "CJ create failed", &last_error).await;
                Outcome::Deferred("cj_create_failed".into())
            }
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

// ── funding gate (2026-12-09 — نقطة عمياء NP/CJ مكتشفة حي) ────────────────────

/// CJ wallet balance — shared 5-min cache (cj_fetch::balance_cached):
/// wallet_check + هاد البوابة كيتقاسمو probe واحد (QPS 1/s).
async fn cj_balance(env: &Env) -> Option<f64> {
    crate::cj_fetch::balance_cached(env).await
}

/// Classification of a CJ create failure — funding problems get a fast retry
/// loop (20 min) instead of the generic 24h defer, so a top-up resumes
/// booking automatically (JIT).
pub fn is_funding_error(last_error: &str) -> bool {
    let s = last_error.to_lowercase();
    s.contains("insufficient") || s.contains("balance")
}

/// CJ response helpers (shared with exchange.rs) ─────────────────────────────

/// CJ create/adopt response → the CJ order reference (orderId | cjOrderId).
pub fn extract_cj_id(data: &Value) -> String {
    data.get("orderId")
        .or_else(|| data.get("cjOrderId"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// BigDecimal-as-string-tolerant float (CJ returns "89.99" or 89.99).
fn as_f64_flex(v: &Value) -> Option<f64> {
    match v {
        Value::Number(num) => num.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// CJ create/detail response → payable amount (actualPayment → orderAmount).
pub fn cj_amount_of(data: &Value) -> Option<f64> {
    ["actualPayment", "orderAmount"]
        .iter()
        .find_map(|k| data.get(*k).and_then(as_f64_flex).filter(|a| *a > 0.0))
}

/// Adopt an already-created CJ order after a payType=2 balance refusal — CJ
/// runs create-then-balance-pay inside payType=2, so the refusal can leave an
/// UNPAID order behind under OUR orderNumber. getOrderDetail accepts the client
/// order id (docs 1.7) — find it and reuse; never duplicate it.
pub async fn cj_adopt(env: &Env, order_number: &str) -> Option<(String, Option<f64>)> {
    let order = crate::cj_fetch::cj_get(
        env,
        crate::cj_fetch::CJ_BASE,
        "/shopping/order/getOrderDetail",
        &format!("orderId={order_number}"),
    )
    .await
    .ok()?;
    let id = extract_cj_id(&order);
    if id.trim().is_empty() {
        return None;
    }
    Some((id, cj_amount_of(&order)))
}

/// Owner email — the NORMAL funding mode since 2026-12-09 (قرار المالك): the
/// CJ wallet is empty, so paid orders are created at CJ WITHOUT payment
/// (payType=3) and pile up in his settlement list; he settles them with his
/// card. Fired ONCE per order (shared FUNDING_ALERT flag with funding_email).
pub async fn settlement_email(
    env: &Env,
    bridge: &Bridge,
    order_id: i64,
    order_ref: &str,
    store_total: f64,
    cj: &str,
    amount: Option<f64>,
    balance: Option<f64>,
) {
    let flag = format!("{}/{}", crate::bridge::keys::FUNDING_ALERT, order_id);
    if bridge.get(&flag).await.ok().flatten().is_some() {
        return; // سبق نبضن لنفس الطلب — الحدث فالـ KV كافي
    }
    let _ = bridge.put(&flag, &json!({ "at": crate::config::now_secs() as u64 })).await;
    let bal = match balance {
        Some(b) => format!("${:.2}", b),
        None => "unknown".to_string(),
    };
    let cj_amt = amount
        .map(|a| format!("${:.2}", a))
        .unwrap_or_else(|| "see CJ".to_string());
    let subject = format!("[Laclarc] CJ order UNPAID — settle {order_ref} ({cj_amt} at CJ)");
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2>CJ order booked UNPAID — needs settlement</h2>\
<p>Paid order <strong>{}</strong> (#{} · ${:.2} collected) is now <strong>booked at CJ</strong> \
(reference <strong>{}</strong> · CJ amount <strong>{}</strong>). The CJ wallet was <strong>{}</strong>, \
so the order was created WITHOUT payment (payType=3) and is waiting in your settlement list.</p>\
<p><strong>Settle it (≈1 minute):</strong> My CJ → \
<a href=\"https://www.cjdropshipping.com/mine/dropshipping/orderList?orderType=3&childType=1\">Orders → Awaiting payment</a> → \
select the order → <strong>Pay</strong> with your <strong>card</strong>. The card pays ORDERS fine — \
it is the Wallet <em>top-up</em> page that rejects cards (it only offers WorldFirst / Payoneer / Wire from $2,000).</p>\
<p><strong>Optional — full auto-pay:</strong> top up the CJ wallet via Payoneer / WorldFirst / Wire \
(≥$2,000 earns a 2–3% bonus). Once the balance lands, the system books <em>and pays</em> new orders \
automatically (payType=2) and resumes anything paused within 15 minutes.</p>\
<p>The customer was already confirmed — nothing else is pending on the store side.</p>\
<p style=\"color:#888;\">Visible in Admin → events as CJ_FUNDING_NEEDED (warning) · CJ_UNPAID_BOOKING_V1</p></div>",
        crate::email::escape(order_ref),
        order_id,
        store_total,
        crate::email::escape(cj),
        crate::email::escape(&cj_amt),
        bal
    );
    let _ = crate::email::notify_admin(env, &subject, &html).await;
}

/// Owner email — LAST-RESORT funding pause (rare since settlement mode): even
/// the UNPAID create (payType=3) was refused. Wallet top-up reality (owner
/// screenshot 2026-12-09): the CJ Wallet top-up page accepts ONLY WorldFirst /
/// Payoneer / Wire (min $2,000, 2–3% bonus) — NOT cards, NOT crypto. Sent ONCE
/// per order (shared FUNDING_ALERT flag with settlement_email).
async fn funding_email(
    env: &Env,
    bridge: &Bridge,
    order_id: i64,
    order: &Value,
    balance: Option<f64>,
    cj_error: &str,
) {
    let flag = format!("{}/{}", crate::bridge::keys::FUNDING_ALERT, order_id);
    if bridge.get(&flag).await.ok().flatten().is_some() {
        return; // سبق نبضن لنفس الطلب — الحدث فالـ KV كافي
    }
    let _ = bridge.put(&flag, &json!({ "at": crate::config::now_secs() as u64 })).await;
    let order_ref = order.get("order_number").and_then(Value::as_str).unwrap_or("#");
    let bal = match balance {
        Some(b) => format!("${:.2}", b),
        None => "unknown".to_string(),
    };
    let subject = format!("[Laclarc] CJ booking paused — {order_ref} (wallet {bal}, UNPAID create refused)");
    let err_block = if cj_error.trim().is_empty() {
        String::new()
    } else {
        format!(
            "<p><strong>CJ response:</strong></p><pre>{}</pre>",
            crate::email::escape(cj_error)
        )
    };
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2>CJ booking paused — even the UNPAID create was refused</h2>\
<p>Paid order <strong>{}</strong> (#{} · ${:.2}) could NOT be booked at CJ — the CJ wallet balance is \
<strong>{}</strong> and CJ refused even the create-without-payment attempt (payType=3). \
The money is safe on the store side; nothing reached CJ.</p>\
<p><strong>Fix (≈1 minute):</strong> top up the CJ wallet — the top-up page accepts \
<strong>WorldFirst / Payoneer / Wire</strong> (min $2,000; 2–3% bonus from $2,000). Cards and crypto are \
NOT accepted on that page (the card pays ORDERS, not the wallet).</p>\
<p>After the top-up <strong>nothing else is needed</strong>: the system sees the balance within ≤15 minutes \
and books the order automatically (JIT resume).</p>\
{}<p style=\"color:#888;\">Visible in Admin → events as CJ_FUNDING_NEEDED / REGULAR_DEFERRED.</p></div>",
        crate::email::escape(order_ref),
        order_id,
        order.get("total").and_then(Value::as_f64).unwrap_or(0.0),
        bal,
        err_block
    );
    let _ = crate::email::notify_admin(env, &subject, &html).await;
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

        // crypto-v2 2026-12-11 — full CJ Appendix B coverage (generated from the
        // same registry the frontend dropdown serves). A paid order must never
        // defer on a country CJ can ship to — fail-visible stays for codes
        // outside this registry.
        "AD" => Some("Andorra"),
        "AF" => Some("Afghanistan"),
        "AG" => Some("Antigua and Barbuda"),
        "AI" => Some("Anguilla"),
        "AL" => Some("Albania"),
        "AM" => Some("Armenia"),
        "AO" => Some("Angola"),
        "AW" => Some("Aruba"),
        "AX" => Some("Åland Islands"),
        "AZ" => Some("Azerbaijan"),
        "BA" => Some("Bosnia and Herzegovina"),
        "BB" => Some("Barbados"),
        "BD" => Some("Bangladesh"),
        "BF" => Some("Burkina Faso"),
        "BI" => Some("Burundi"),
        "BJ" => Some("Benin"),
        "BL" => Some("Saint Barthélemy"),
        "BM" => Some("Bermuda"),
        "BN" => Some("Brunei Darussalam"),
        "BO" => Some("Bolivia (Plurinational State of)"),
        "BQ" => Some("Bonaire, Sint Eustatius and Saba"),
        "BS" => Some("Bahamas"),
        "BT" => Some("Bhutan"),
        "BW" => Some("Botswana"),
        "BY" => Some("Belarus"),
        "BZ" => Some("Belize"),
        "CD" => Some("Congo (the Democratic Republic of the)"),
        "CF" => Some("Central African Republic"),
        "CG" => Some("Congo"),
        "CI" => Some("Côte d'Ivoire"),
        "CK" => Some("Cook Islands"),
        "CM" => Some("Cameroon"),
        "CN" => Some("China"),
        "CV" => Some("Cabo Verde"),
        "CW" => Some("Curaçao"),
        "DJ" => Some("Djibouti"),
        "DM" => Some("Dominica"),
        "EC" => Some("Ecuador"),
        "EH" => Some("Western Sahara"),
        "ER" => Some("Eritrea"),
        "ET" => Some("Ethiopia"),
        "FJ" => Some("Fiji"),
        "FK" => Some("Falkland Islands (the) [Malvinas]"),
        "FO" => Some("Faroe Islands"),
        "GA" => Some("Gabon"),
        "GD" => Some("Grenada"),
        "GE" => Some("Georgia"),
        "GF" => Some("French Guiana"),
        "GG" => Some("Guernsey"),
        "GH" => Some("Ghana"),
        "GI" => Some("Gibraltar"),
        "GL" => Some("Greenland"),
        "GM" => Some("Gambia"),
        "GN" => Some("Guinea"),
        "GP" => Some("Guadeloupe"),
        "GQ" => Some("Equatorial Guinea"),
        "GT" => Some("Guatemala"),
        "GU" => Some("Guam"),
        "GW" => Some("Guinea-Bissau"),
        "GY" => Some("Guyana"),
        "HN" => Some("Honduras"),
        "HT" => Some("Haiti"),
        "IM" => Some("Isle of Man"),
        "IO" => Some("British Indian Ocean Territory"),
        "IQ" => Some("Iraq"),
        "JE" => Some("Jersey"),
        "JM" => Some("Jamaica"),
        "KE" => Some("Kenya"),
        "KG" => Some("Kyrgyzstan"),
        "KH" => Some("Cambodia"),
        "KI" => Some("Kiribati"),
        "KM" => Some("Comoros"),
        "KN" => Some("Saint Kitts and Nevis"),
        "KY" => Some("Cayman Islands"),
        "KZ" => Some("Kazakhstan"),
        "LA" => Some("Lao People's Democratic Republic"),
        "LC" => Some("Saint Lucia"),
        "LI" => Some("Liechtenstein"),
        "LK" => Some("Sri Lanka"),
        "LR" => Some("Liberia"),
        "LS" => Some("Lesotho"),
        "LY" => Some("Libya"),
        "MC" => Some("Monaco"),
        "MD" => Some("Moldova (the Republic of)"),
        "ME" => Some("Montenegro"),
        "MF" => Some("Saint Martin (French part)"),
        "MG" => Some("Madagascar"),
        "MK" => Some("Macedonia (the former Yugoslav Republic of)"),
        "ML" => Some("Mali"),
        "MM" => Some("Myanmar"),
        "MN" => Some("Mongolia"),
        "MO" => Some("Macao"),
        "MQ" => Some("Martinique"),
        "MR" => Some("Mauritania"),
        "MS" => Some("Montserrat"),
        "MU" => Some("Mauritius"),
        "MV" => Some("Maldives"),
        "MW" => Some("Malawi"),
        "MZ" => Some("Mozambique"),
        "NA" => Some("Namibia"),
        "NC" => Some("New Caledonia"),
        "NE" => Some("Niger"),
        "NG" => Some("Nigeria"),
        "NI" => Some("Nicaragua"),
        "NP" => Some("Nepal"),
        "NR" => Some("Nauru"),
        "NU" => Some("Niue"),
        "PF" => Some("French Polynesia"),
        "PG" => Some("Papua New Guinea"),
        "PK" => Some("Pakistan"),
        "PM" => Some("Saint Pierre and Miquelon"),
        "PN" => Some("Pitcairn"),
        "PS" => Some("Palestine, State of"),
        "PY" => Some("Paraguay"),
        "RE" => Some("Réunion"),
        "RS" => Some("Serbia"),
        "RU" => Some("Russian Federation"),
        "RW" => Some("Rwanda"),
        "SB" => Some("Solomon Islands"),
        "SC" => Some("Seychelles"),
        "SD" => Some("Sudan"),
        "SH" => Some("Saint Helena, Ascension and Tristan da Cunha"),
        "SJ" => Some("Svalbard and Jan Mayen"),
        "SL" => Some("Sierra Leone"),
        "SM" => Some("San Marino"),
        "SN" => Some("Senegal"),
        "SO" => Some("Somalia"),
        "SR" => Some("Suriname"),
        "SS" => Some("South Sudan"),
        "ST" => Some("Sao Tome and Principe"),
        "SV" => Some("El Salvador"),
        "SX" => Some("Sint Maarten (Dutch part)"),
        "SZ" => Some("Swaziland"),
        "TC" => Some("Turks and Caicos Islands"),
        "TD" => Some("Chad"),
        "TG" => Some("Togo"),
        "TJ" => Some("Tajikistan"),
        "TK" => Some("Tokelau"),
        "TL" => Some("Timor-Leste"),
        "TM" => Some("Turkmenistan"),
        "TO" => Some("Tonga"),
        "TT" => Some("Trinidad and Tobago"),
        "TV" => Some("Tuvalu"),
        "TW" => Some("Taiwan (Province of China)"),
        "TZ" => Some("Tanzania, United Republic of"),
        "UA" => Some("Ukraine"),
        "UG" => Some("Uganda"),
        "UY" => Some("Uruguay"),
        "UZ" => Some("Uzbekistan"),
        "VA" => Some("Holy See"),
        "VC" => Some("Saint Vincent and the Grenadines"),
        "VE" => Some("Venezuela (Bolivarian Republic of)"),
        "VG" => Some("Virgin Islands (British)"),
        "VN" => Some("Viet Nam"),
        "VU" => Some("Vanuatu"),
        "WF" => Some("Wallis and Futuna"),
        "WS" => Some("Samoa"),
        "YE" => Some("Yemen"),
        "YK" => Some("Kosovo"),
        "YT" => Some("Mayotte"),
        "ZM" => Some("Zambia"),
        "ZW" => Some("Zimbabwe"),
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

/// CJ create-order payload — **contract (2026-12-09 rewrite)**: the old
/// shape (shippingAddress object · `productQuantity` · top-level
/// storeLineItemId · `platforms`) was the legacy v1 form — CJ answered
/// 1600300 "body required / correctly typed fields". Per current docs:
/// string address · `products[]` (vid+quantity+storeLineItemId per line) ·
/// required `logisticName` · `payType` 2=wallet-pay — MUST ride
/// createOrderV2 (CJ 2026-12-13: V3 ignores payType; official fix "use
/// Create Order V2 with payType=2 instead") · 3=create-only/UNPAID on V3
/// («仅创建订单» — owner settles with card) ·
/// `platform: "Api"` · shopLogisticsType 2 (API orders can't use 1/3).
fn build_cj_order(env: &Env, ship: &Value, name: &str, phone: &str, items: &[Value], n: i64, logistic: &str, pay_type: i64) -> Value {
    let get = |k: &str| ship.get(k).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let country = get("country");
    let country_name_str = country_name(&country).unwrap_or("United States").to_string();
    let line1 = get("line1");
    let line2 = get("line2");
    let addr = if line2.is_empty() { line1.clone() } else { format!("{line1} {line2}") };
    json!({
        "orderNumber": crate::extract_cj_number::parent_order_number(n),
        "fromCountryCode": "CN",
        "shippingCountryCode": country,
        "shippingCountry": country_name_str,
        "shippingProvince": get("state"),
        "shippingCity": get("city"),
        "shippingCounty": "",
        "shippingAddress": addr,
        "shippingAddress2": line2,
        "shippingZip": if get("postal_code").is_empty() { "00000".to_string() } else { get("postal_code") },
        "shippingPhone": phone,
        "shippingCustomerName": name,
        "logisticName": logistic,
        "payType": pay_type,
        "shopLogisticsType": 2,
        "orderFlow": 1,
        "platform": "Api",
        "isSandbox": crate::sandbox_flag::is_sandbox(env),
        "products": items.iter().map(|it| json!({
            "vid": it.get("vid"),
            "quantity": it.get("quantity"),
            "storeLineItemId": crate::extract_cj_number::line_item_id(n),
        })).collect::<Vec<_>>(),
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
    // LC-YYYY-NNNNN الموحد (طلب المالك 2026-12-08) — نفس الرقم اللي فالموقع/track-order،
    // fallback: #id (طلبات قديمة بلا order_number)
    let order_no = order
        .get("order_number")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("#{}", order_id));
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2 style=\"color:{};\">Your order is confirmed</h2>\
<p>Good news {}, your order <strong>{}</strong> has been paid and booked with our supplier \
(reference <strong>{}</strong>) and is being prepared.</p>\
<p>We will email you the tracking number as soon as it ships.</p>\
<p>Thank you for shopping with Laclarc!</p></div>",
        crate::email::SERENE_PRIMARY,
        crate::email::escape(name),
        crate::email::escape(&order_no),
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
