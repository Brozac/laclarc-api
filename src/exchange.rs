//! Exchange links — the customer replacement flow.
//!
//! Contract (from the laclarc.com frontend, `app/actions/commerce.ts`):
//!   GET  `/api/exchange/{orderId}/options?t={uuid}` →
//!        `{status, options: [{id, title, price, image_url?}], detail?}`
//!   POST `/api/exchange/{orderId}` `{ pick, token }` →
//!        `{success, message, code?}` with codes
//!        `invalid_link | already_picked | stale_option | internal`
//! States: `awaiting_exchange | exchanged | refunded | processing | invalid`.
//! The pick answers instantly ("Replacement confirmed — we are booking it
//! with our supplier now.") and the CJ booking runs via `ctx.wait_until`
//! (`booking_deferred_phasec`).

use serde_json::{json, Value};
use worker::*;

use crate::bridge::{self, keys};
use crate::config;

fn uuid_ok(token: &str) -> bool {
    // ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$
    let parts: Vec<&str> = token.split('-').collect();
    parts.len() == 5
        && [8usize, 4, 4, 4, 12]
            .iter()
            .zip(parts.iter())
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

pub async fn handle(req: Request, env: &Env, rest: &str, method: Method) -> Result<Response> {
    let (order_part, sub, _query) = match rest.split_once('/') {
        Some((a, b)) => (a, Some(b), ()),
        None => (rest, None, ()),
    };
    let order_id: i64 = match order_part.parse() {
        Ok(n) if n > 0 => n,
        _ => return config::json_error(404, "Not found"),
    };

    match (sub, method) {
        (Some("options"), Method::Get) => options(req, env, order_id).await,
        (None, Method::Post) => pick(req, env, order_id).await,
        _ => config::json_error(404, "Not found"),
    }
}

fn fail_payload(message: &str, code: &str) -> Value {
    json!({ "success": false, "message": message, "code": code })
}

/// GET …/options?t=… — resolve the current exchange state + offer list.
async fn options(req: Request, env: &Env, order_id: i64) -> Result<Response> {
    let url = req.url()?;
    let token = url
        .query_pairs()
        .find(|(k, _)| k == "t")
        .map(|(_, v)| v.to_string())
        .unwrap_or_default();
    if !uuid_ok(&token) {
        return config::json_ok(&json!({ "status": "invalid", "options": [], "detail": "invalid_link" }));
    }

    let bridge = match bridge::Bridge::from_env(env) {
        Ok(b) => b,
        Err(_) => {
            return config::json_ok(&json!({ "status": "net", "options": [], "detail": "internal" }))
        }
    };
    let record = match bridge.get(&bridge::exchange_record_key(order_id)).await {
        Ok(Some(v)) => v,
        _ => {
            return config::json_ok(&json!({ "status": "invalid", "options": [], "detail": "invalid_link" }))
        }
    };
    if record.get("token").and_then(Value::as_str) != Some(token.as_str()) {
        return config::json_ok(&json!({ "status": "invalid", "options": [], "detail": "invalid_link" }));
    }
    let status = record.get("status").and_then(Value::as_str).unwrap_or("invalid").to_string();

    // Terminal states answer directly.
    if matches!(status.as_str(), "exchanged" | "refunded" | "invalid") {
        return config::json_ok(&json!({ "status": status, "options": [] }));
    }
    // A pick already recorded — the booking is running; the UI polls.
    let chosen = bridge
        .get(&bridge::exchange_chosen_key(order_id, keys::CHOSEN_ID))
        .await
        .ok()
        .flatten();
    if chosen.is_some() || status == "processing" {
        return config::json_ok(&json!({ "status": "processing", "options": [] }));
    }
    if status != "awaiting_exchange" {
        return config::json_ok(&json!({ "status": status, "options": [] }));
    }

    // Live offer list: CJ variants of the recorded product, minus burned vids,
    // gated by supplier stock.
    let offers = match build_options(env, &bridge, &record, order_id).await {
        Ok(list) => list,
        Err(e) => {
            crate::events::warn(
                env,
                crate::events::types::STOCK_GATE_PROBE_FAILED,
                &format!("exchange options probe failed: {e}"),
                json!({ "orderId": order_id }),
            )
            .await;
            Vec::new()
        }
    };
    crate::events::info(
        env,
        crate::events::types::EXCHANGE_OPTIONS,
        "options served",
        json!({ "orderId": order_id, "count": offers.len() }),
    )
    .await;
    config::json_ok(&json!({ "status": "awaiting_exchange", "options": offers }))
}

async fn build_options(
    env: &Env,
    bridge: &bridge::Bridge,
    record: &Value,
    order_id: i64,
) -> Result<Vec<Value>> {
    let kpid = record
        .get("cj_product_id")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::RustError("NO_CJ_VARIANTS".into()))?;
    let variants = crate::cj_variant_stock::product_variants_page(env, kpid, 1).await?;
    let burned: Vec<String> = record
        .get("burned")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
        .unwrap_or_default();

    let mut offers = Vec::new();
    for v in variants.iter().take(24) {
        let vid = v.get("vid").and_then(Value::as_str).unwrap_or_default();
        if vid.is_empty() || burned.iter().any(|b| b == vid) {
            continue;
        }
        let title = v
            .get("productName")
            .and_then(Value::as_str)
            .unwrap_or("Product option");
        let price = v
            .get("variantSellPrice")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        match crate::cj_variant_stock::gate(env, vid, 1, "US").await {
            crate::cj_variant_stock::StockState::Alive { .. } => offers.push(json!({
                "id": vid,
                "title": title,
                "price": price,
                "image_url": v.get("productImage").and_then(Value::as_str),
            })),
            crate::cj_variant_stock::StockState::OutOfStock => continue,
            crate::cj_variant_stock::StockState::Ambiguous { .. } => continue,
            crate::cj_variant_stock::StockState::ProbeFailed(_) => continue,
        }
    }
    if offers.is_empty() {
        let _ = bridge
            .put(
                &keys::STOCK_KEYS.to_string(),
                &json!({ "order": order_id, "state": "OUT_OF_STOCK", "have": 0, "need": 1, "warehouses": [], "at": crate::config::now_secs() as u64 }),
            )
            .await;
    }
    Ok(offers)
}

/// POST …/{orderId} { pick, token } — record the choice, book in background.
async fn pick(mut req: Request, env: &Env, order_id: i64) -> Result<Response> {
    let body: Value = req.json().await.unwrap_or(Value::Null);
    let token = body.get("token").and_then(Value::as_str).unwrap_or_default();
    let pick_id = body
        .get("pick")
        .map(|p| match p {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    if !uuid_ok(token) || pick_id.is_empty() {
        return config::json_ok(&fail_payload("Invalid link", "invalid_link"));
    }

    let bridge = match bridge::Bridge::from_env(env) {
        Ok(b) => b,
        Err(_) => return config::json_ok(&fail_payload("Internal error — please try again.", "internal")),
    };
    let record = match bridge.get(&bridge::exchange_record_key(order_id)).await {
        Ok(Some(v)) => v,
        _ => return config::json_ok(&fail_payload("Invalid link", "invalid_link")),
    };
    if record.get("token").and_then(Value::as_str) != Some(token) {
        return config::json_ok(&fail_payload("Invalid link", "invalid_link"));
    }
    let chosen_key = bridge::exchange_chosen_key(order_id, keys::CHOSEN_ID);
    if bridge.get(&chosen_key).await.ok().flatten().is_some() {
        return config::json_ok(&fail_payload(
            "This exchange was already submitted or the link is no longer valid.",
            "already_picked",
        ));
    }

    // The pick must exist in the live offer list (stale-option guard).
    let offers = build_options(env, &bridge, &record, order_id)
        .await
        .unwrap_or_default();
    let Some(chosen) = offers.iter().find(|o| {
        o.get("id").map(Value::to_string).unwrap_or_default().trim_matches('"') == pick_id
    }) else {
        return config::json_ok(&fail_payload(
            "That option is no longer available — please choose from the updated list.",
            "stale_option",
        ));
    };
    let chosen_title = chosen.get("title").and_then(Value::as_str).unwrap_or_default().to_string();

    bridge
        .put(&chosen_key, &json!(pick_id))
        .await?;
    bridge
        .put(&bridge::exchange_chosen_key(order_id, keys::CHOSEN_TITLE), &json!(chosen_title))
        .await?;
    let mut updated = record.clone();
    updated["status"] = json!("processing");
    let _ = bridge.put(&bridge::exchange_record_key(order_id), &updated).await;

    crate::events::info(
        env,
        crate::events::types::EXCHANGE_PICK,
        "Replacement confirmed — booking deferred (phase C)",
        json!({ "orderId": order_id, "chosen": pick_id, "via": "x-phasec-key" }),
    )
    .await;

    Ok(config::json_ok(&json!({
        "success": true,
        "message": "Replacement confirmed — we are booking it with our supplier now."
    }))?)
}

/// Background booking — runs under `ctx.wait_until` right after the pick.
pub async fn booking_deferred_phasec(env: Env, order_id: i64) {
    let bridge = match bridge::Bridge::from_env(&env) {
        Ok(b) => b,
        Err(e) => {
            crate::events::warn(&env, crate::events::types::BRIDGE_CONTEXT_FAILED, &e.to_string(), json!({ "orderId": order_id })).await;
            return;
        }
    };
    let record = match bridge.get(&bridge::exchange_record_key(order_id)).await {
        Ok(Some(v)) => v,
        _ => {
            crate::events::warn(&env, crate::events::types::CONTEXT_INVALID, "exchange record vanished", json!({ "orderId": order_id })).await;
            return;
        }
    };
    let chosen_id = bridge
        .get(&bridge::exchange_chosen_key(order_id, keys::CHOSEN_ID))
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default();

    // ── 1) Financial gate ──
    let session_id = record
        .get("stripe_session_id")
        .or_else(|| record.get(keys::STRIPE_SESSION_ID))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let order_ref = crate::extract_cj_number::parent_order_number(order_id);
    if crate::stripe::previously_halted(&bridge, &order_ref).await {
        crate::events::warn(&env, crate::events::types::PAYMENT_GATE_DB, "PREVIOUSLY_HALTED", json!({ "orderId": order_id })).await;
        let _ = bridge.exchange_defer(order_id, &chosen_id, "", "previously_halted", json!({ "phase": "payment_gate" })).await;
        return;
    }
    if !session_id.is_empty() {
        match crate::stripe::gate(&env, &session_id).await {
            crate::stripe::Gate::Paid { amount, currency } => {
                crate::events::info(&env, crate::events::types::PAYMENT_GATE_API, "session paid", json!({ "orderId": order_id, "amount": amount, "currency": currency })).await;
            }
            crate::stripe::Gate::Unpaid { reason } => {
                crate::stripe::mark_halted(&bridge, &order_ref).await;
                crate::events::critical(&env, crate::events::types::PAYMENT_GATE_API, "INTERCEPTED", json!({ "orderId": order_id, "reason": reason, "session": "cs_stripe" })).await;
                let _ = bridge.exchange_defer(order_id, &chosen_id, "", "payment_gate_intercepted", json!({ "reason": reason })).await;
                let html = format!(
                    "<h2>Exchange booking deferred — payment gate</h2><p>Order <b>#{order_id}</b> was held: session <code>{}</code> ({reason}).</p>",
                    crate::email::escape(&session_id)
                );
                let _ = crate::email::notify_admin(&env, "[Laclarc] Exchange booking deferred", &html).await;
                return;
            }
            crate::stripe::Gate::ProbeFailed(e) => {
                crate::events::critical(&env, crate::events::types::FINANCIAL_GATE_PROBE_FAILED, &e, json!({ "orderId": order_id })).await;
                let _ = bridge.exchange_defer(order_id, &chosen_id, "", "payment_probe_failed", json!({ "error": e })).await;
                return;
            }
        }
    }

    // ── 2) Stock gate ──
    let vid = chosen_id.clone();
    match crate::cj_variant_stock::gate(&env, &vid, 1, "US").await {
        crate::cj_variant_stock::StockState::Alive { total } => {
            crate::events::info(&env, crate::events::types::CJ_STOCK_GATE, "stock alive", json!({ "vid": vid, "total": total })).await;
        }
        crate::cj_variant_stock::StockState::OutOfStock | crate::cj_variant_stock::StockState::Ambiguous { .. } => {
            crate::events::critical(&env, crate::events::types::CJ_STOCK_GATE, "OUT_OF_STOCK", json!({ "vid": vid, "have": 0, "need": 1, "warehouses": [] })).await;
            let _ = bridge.exchange_defer(order_id, &chosen_id, "", "stock_out", json!({ "vid": vid })).await;
            let html = format!(
                "<h2>Exchange booking deferred — stock gate</h2><p>Order <b>#{order_id}</b>: vid <code>{}</code> is OUT_OF_STOCK.</p>",
                crate::email::escape(&vid)
            );
            let _ = crate::email::notify_admin(&env, "[Laclarc] Exchange booking deferred", &html).await;
            return;
        }
        crate::cj_variant_stock::StockState::ProbeFailed(e) => {
            crate::events::critical(&env, crate::events::types::STOCK_GATE_PROBE_FAILED, &e, json!({ "vid": vid })).await;
            let _ = bridge.exchange_defer(order_id, &chosen_id, "", "stock_probe_failed", json!({ "vid": vid, "error": e })).await;
            return;
        }
    }

    // ── 3) CJ booking (V3 with V2 fallback) ──
    // 🩹 CJ-QPS/V3 (2026-12-09): logisticName إجباري — freightCalculate قبل.
    let freight_body = json!({
        "startCountryCode": "CN",
        "endCountryCode": "US",
        "products": [{ "vid": vid, "quantity": 1 }],
    });
    let logistic = match crate::cj_fetch::cj_post(&env, crate::cj_fetch::CJ_BASE, "/logistic/freightCalculate", &freight_body).await {
        Ok(d) => crate::cj_fetch::find_logistic_name(&d).unwrap_or_default(),
        Err(e) => {
            let _ = bridge.exchange_defer(order_id, &chosen_id, "", "logistics_unavailable", json!({ "vid": vid, "error": e.to_string() })).await;
            return;
        }
    };
    if logistic.is_empty() {
        let _ = bridge.exchange_defer(order_id, &chosen_id, "", "logistics_unavailable", json!({ "vid": vid, "error": "no logistics option" })).await;
        return;
    }
    let base = record.get("base_number").and_then(Value::as_i64).unwrap_or(order_id);
    // funding mode (2026-12-09 — قرار المالك، نفس منطق fulfill.rs):
    // رصيد خاوي = payType 3 (غير مسدد — كيتجمع فليستة التسوية والمالك كيسويه
    // بالبطاقة) · رصيد > 0 = payType 2 (أداء من المحفظة فالإنشاء — JIT كامل).
    // ⚠️ CJ 2026-12-13: payType=2 ولّى عبر createOrderV2 — V3 كيتجاهل payType
    // رسمياً ("the value is ignored") ونفس السبب ديال fulfill.rs.
    let balance_known = crate::cj_fetch::balance_cached(&env).await;
    let pay_type = match balance_known {
        Some(b) if b <= 0.0 => 3,
        _ => 2,
    };
    // ✋ audit 2026-12-11 — نفس بوابة fulfill.rs: التيليفون إجباري لـ CJ.
    // بلا تيليفون = defer مرئي (ما كنفبركوش رقم وهمي) — المالك كيتصلح من
    // الأدمن والـ sweep/الدخول اليدوي كيعاودو المحاولة.
    let phone_raw = record
        .get("customer_phone")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if phone_raw.is_empty() {
        let _ = bridge.exchange_defer(order_id, &chosen_id, "", "phone_missing", json!({ "phase": "customer_data" })).await;
        crate::events::warn(&env, crate::events::types::CJ_CONTEXT, "exchange phone missing", json!({ "orderId": order_id })).await;
        return;
    }
    let mut booked: Option<Value> = None;
    let mut booked_unpaid = pay_type == 3;
    let mut cj_amount: Option<f64> = None;
    let mut last_error = String::new();
    for (attempt, n) in crate::extract_cj_number::walk(base).enumerate() {
        if attempt as u32 > crate::extract_cj_number::NUMBER_WALK_CAP {
            break;
        }
        let payload = build_cj_order(&env, &record, &vid, n, &logistic, pay_type);
        // CJ 2026-12-13: payType=2 → createOrderV2 · payType=3 → createOrderV3
        let create_url = if pay_type == 2 { "/shopping/order/createOrderV2" } else { "/shopping/order/createOrderV3" };
        match crate::cj_fetch::cj_post(&env, crate::cj_fetch::CJ_BASE, create_url, &payload).await {
            Ok(data) => {
                cj_amount = crate::fulfill::cj_amount_of(&data);
                booked = Some(data);
                crate::extract_cj_number::record_bump(&bridge, base, attempt as u32, "").await;
                break;
            }
            Err(e) => {
                last_error = e.to_string();
                // duplicate-number rejection → walk to the next candidate
                if last_error.contains("exist") || last_error.contains("duplicate") || last_error.contains("already") {
                    crate::extract_cj_number::record_bump(&bridge, base, attempt as u32 + 1, &last_error).await;
                    continue;
                }
                // funding fallback (2026-12-09): payType=2 ترفض الرصيد — تبنّي
                // الطلب إلا CJ خلقو، وإلا إنشاء غير مسدد بنفس الرقم (بلا قفز).
                if crate::fulfill::is_funding_error(&last_error) && pay_type != 3 {
                    match crate::fulfill::cj_adopt(&env, &crate::extract_cj_number::parent_order_number(n)).await {
                        Some((cj, amount)) => {
                            cj_amount = amount;
                            booked = Some(json!({ "orderId": cj, "adopted": true }));
                            booked_unpaid = true;
                            break;
                        }
                        None => {
                            let payload3 = build_cj_order(&env, &record, &vid, n, &logistic, 3);
                            if let Ok(data3) = crate::cj_fetch::cj_post(&env, crate::cj_fetch::CJ_BASE, "/shopping/order/createOrderV3", &payload3).await {
                                let cj3 = crate::fulfill::extract_cj_id(&data3);
                                if !cj3.is_empty() {
                                    cj_amount = crate::fulfill::cj_amount_of(&data3);
                                    booked = Some(data3);
                                    booked_unpaid = true;
                                    break;
                                }
                                last_error = "payType=3 retry: cj response had no orderId".into();
                            }
                        }
                    }
                }
                // shape-rejection fallback: غير فمسار UNPAID (payType=3) —
                // فمسار payType=2 ممنوع النقاش الصامت لغير مسدد (V3 كيتجاهل
                // payType) → defer مرئي (fail-visible) — نفس منطق fulfill.rs.
                if pay_type != 2
                    && (last_error.contains("logisticsMiss") || last_error.contains("interceptOrderReasons"))
                {
                    if let Ok(data2) = crate::cj_fetch::cj_post(&env, crate::cj_fetch::CJ_BASE, "/shopping/order/createOrderV2", &payload).await {
                        cj_amount = crate::fulfill::cj_amount_of(&data2);
                        booked = Some(data2);
                        break;
                    }
                }
                break;
            }
        }
    }

    match booked {
        Some(data) => {
            let cj_order = crate::fulfill::extract_cj_id(&data);
            let mut updated = record.clone();
            updated["status"] = json!("processing");
            updated["cj_order_number"] = json!(cj_order);
            let _ = bridge.put(&bridge::exchange_record_key(order_id), &updated).await;
            // orders row: cj_order_number + EXCHANGE_SUCCESS (forward-only) —
            // keeps tracking reconcile + admin panel in the same source of truth
            let chosen_title = chosen_title_of(&record, &bridge).await;
            let _ = bridge.booked(order_id, &cj_order, &chosen_id, &chosen_title).await;
            crate::events::info(&env, crate::events::types::REGULAR_BOOKED, &format!("CJ replacement booked (payType={pay_type})"), json!({ "orderId": order_id, "cj_order": cj_order, "amount": cj_amount, "unpaid": booked_unpaid })).await;
            // order_no first (LC-YYYY-NNNNN الموحد) — settlement email + customer
            // confirmation both use it
            let order_no = bridge
                .capi_ctx(order_id)
                .await
                .ok()
                .flatten()
                .and_then(|c| {
                    c.get("order_number")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| order_id.to_string());
            if booked_unpaid {
                // غير مسدد فـ CJ — المالك كيسويه بالبطاقة (نموذج 2026-12-09)
                crate::events::warn(&env, crate::events::types::CJ_FUNDING_NEEDED, "CJ replacement created UNPAID (payType=3) — owner settles with card", json!({ "orderId": order_id, "cj_order": cj_order, "amount": cj_amount, "balance": balance_known })).await;
                crate::fulfill::settlement_email(&env, &bridge, order_id, &order_no, 0.0, &cj_order, cj_amount, balance_known).await;
            }

            // customer confirmation (Serene template) — LC-YYYY-NNNNN الموحد
            // (طلب المالك 2026-12-08) — fallback: id رقمي
            let name = record.get("customer_name").and_then(Value::as_str).unwrap_or("Valued Customer");
            let (subject, html) = crate::email::replacement_confirmed(name, &order_no, &chosen_title);
            let to = record.get("customer_email").and_then(Value::as_str).unwrap_or(crate::email::DEFAULT_FROM);
            match crate::email::send(&env, to, &subject, &html).await {
                Ok(()) => crate::events::info(&env, crate::events::types::EMAIL_CONFIRM, "replacement confirmation sent", json!({ "orderId": order_id })).await,
                Err(e) => crate::events::warn(&env, crate::events::types::EMAIL_FAILED, &e.to_string(), json!({ "orderId": order_id })).await,
            }
        }
        None => {
            let reason = if crate::fulfill::is_funding_error(&last_error) {
                "cj_insufficient_balance" // حتى إنشاء غير مسدد ترفض — آخر سطر دفاع
            } else {
                "cj_create_failed"
            };
            crate::events::critical(&env, crate::events::types::CJ_CONTEXT, "cj_create_failed", json!({ "orderId": order_id, "lastError": last_error })).await;
            let _ = bridge
                .exchange_defer(order_id, &chosen_id, "", reason, json!({ "lastError": last_error }))
                .await;
            let html = format!(
                "<h2>Exchange booking deferred</h2><p>Order <b>#{order_id}</b>: CJ create failed.</p><pre>{}</pre>",
                crate::email::escape(&last_error)
            );
            let _ = crate::email::notify_admin(&env, "[Laclarc] Exchange booking deferred", &html).await;
        }
    }
}

async fn chosen_title_of(record: &Value, bridge: &bridge::Bridge) -> String {
    if let Some(t) = record.get("chosen_title").and_then(Value::as_str) {
        return t.to_string();
    }
    let _ = bridge;
    "your replacement".to_string()
}

/// CJ create-order payload — audit 2026-12-11: بلا قيم مفبركة. التيليفون
/// مضمون ببوابة phone_raw فوق (defer phone_missing) · zip ناقص = '00000'
/// (placeholder محايد) · البلد ديال الطلب الأصلي (التبادل داخل نفس البلد).
/// payType=2 كيمشي عبر createOrderV2 (CJ 2026-12-13 — V3 كيتجاهل payType) ·
/// payType=3 عبر createOrderV3 (create-only).
fn build_cj_order(env: &Env, record: &Value, vid: &str, n: i64, logistic: &str, pay_type: i64) -> Value {
    let phone = record.get("customer_phone").and_then(Value::as_str).unwrap_or("");
    let name = record.get("customer_name").and_then(Value::as_str).unwrap_or("customer");
    let city = record.get("customer_city").and_then(Value::as_str).unwrap_or("");
    let state = record.get("state").and_then(Value::as_str).unwrap_or("");
    let line1 = record.get("address1").and_then(Value::as_str).unwrap_or("");
    let line2 = record.get("address2").and_then(Value::as_str).unwrap_or("");
    let zip = record.get("postal_code").and_then(Value::as_str).unwrap_or("00000");
    let sandbox = crate::sandbox_flag::is_sandbox(env);
    // contract (2026-12-09): عنوان string · products[] · logisticName · payType 2=أداء فالإنشاء عبر V2 (CJ 2026-12-13) · 3=غير مسدد عبر V3
    let addr = if line2.trim().is_empty() { line1.trim().to_string() } else { format!("{} {}", line1.trim(), line2.trim()) };
    json!({
        "orderNumber": crate::extract_cj_number::parent_order_number(n),
        "fromCountryCode": "CN",
        "shippingCountryCode": "US",
        "shippingCountry": "United States",
        "shippingProvince": state,
        "shippingCity": city,
        "shippingCounty": "",
        "shippingAddress": addr,
        "shippingAddress2": line2,
        "shippingZip": zip,
        "shippingPhone": phone,
        "shippingCustomerName": name,
        "logisticName": logistic,
        "payType": pay_type,
        "shopLogisticsType": record.get("shopLogisticsType").cloned().unwrap_or(json!(2)),
        "orderFlow": record.get("orderFlow").cloned().unwrap_or(json!(1)),
        "platform": "Api",
        "isSandbox": sandbox,
        "products": [{ "vid": vid, "quantity": 1, "storeLineItemId": crate::extract_cj_number::line_item_id(n) }],
    })
}
