//! CJ Dropshipping HTTP client core.
//!
//! Base URLs (constant pool): `https://developers.cjdropshipping.com/api2.0/v1`
//! and the `/api2.0/v154` variant used by some endpoints. Authenticated calls
//! carry `CJ-Access-Token`; the token itself is minted by `cj_access_token`
//! from `CJ_API_KEY` (apiKey mode — CJ-AUTH 2026-12-09).
//!
//! 🩹 CJ-QPS (2026-12-09): CJ limits the account to **1 request/second** and
//! the shared Workers egress IP to 10/s — every authenticated call retries
//! once after 1.3s on `1600200`. Wallet reads go through `balance_cached`
//! (5-min shared cache) so concurrent phases don't double-probe.

use serde_json::{json, Value};
use worker::*;

pub const CJ_BASE: &str = "https://developers.cjdropshipping.com/api2.0/v1";
pub const CJ_BASE_154: &str = "https://developers.cjdropshipping.com/api2.0/v154";

pub fn require_api_key(env: &Env) -> Result<String> {
    crate::config::secret(env, "CJ_API_KEY")
        .ok_or_else(|| Error::RustError("CJ_API_KEY missing".into()))
        .and_then(|k| {
            if k.is_empty() {
                Err(Error::RustError("CJ_API_KEY empty".into()))
            } else {
                Ok(k)
            }
        })
}

/// GET `{base}{path}?{query}` with the CJ access token attached.
pub async fn cj_get(env: &Env, base: &str, path: &str, query: &str) -> Result<Value> {
    let token = crate::cj_access_token::token(env).await?;
    let url = if query.is_empty() {
        format!("{base}{path}")
    } else {
        format!("{base}{path}?{query}")
    };
    let mut attempt = 0u8;
    loop {
        attempt += 1;
        let mut init = RequestInit::new();
        init.with_method(Method::Get);
        let mut headers = Headers::new();
        let _ = headers.set("CJ-Access-Token", &token);
        let _ = headers.set("Content-Type", "application/json");
        init.with_headers(headers);
        let req = Request::new_with_init(&url, &init)?;
        match send_and_parse(env, req).await {
            Err(e) if e.to_string().contains("1600200") && attempt < 2 => {
                crate::config::sleep_ms(1300).await; // QPS — محاولة وحدة زايدة
            }
            other => break other,
        }
    }
}

/// POST `{base}{path}` with a JSON body.
pub async fn cj_post(env: &Env, base: &str, path: &str, body: &Value) -> Result<Value> {
    let token = crate::cj_access_token::token(env).await?;
    let url = format!("{base}{path}");
    let mut attempt = 0u8;
    loop {
        attempt += 1;
        let mut init = RequestInit::new();
        init.with_method(Method::Post)
            .with_body(Some(wasm_bindgen::JsValue::from_str(&body.to_string())));
        let mut headers = Headers::new();
        let _ = headers.set("CJ-Access-Token", &token);
        let _ = headers.set("Content-Type", "application/json");
        init.with_headers(headers);
        let req = Request::new_with_init(&url, &init)?;
        match send_and_parse(env, req).await {
            Err(e) if e.to_string().contains("1600200") && attempt < 2 => {
                crate::config::sleep_ms(1300).await; // QPS — محاولة وحدة زايدة
            }
            other => break other,
        }
    }
}

/// POST `{base}{path}` without an access token (auth endpoints only).
pub async fn cj_post_open(env: &Env, base: &str, path: &str, body: &Value) -> Result<Value> {
    let url = format!("{base}{path}");
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(wasm_bindgen::JsValue::from_str(&body.to_string())));
    let mut headers = Headers::new();
    let _ = headers.set("Content-Type", "application/json");
    init.with_headers(headers);
    let req = Request::new_with_init(&url, &init)?;
    send_and_parse(env, req).await
}

/// CJ envelope: `{code, result, message, data}` — `code == 200` (or `result == true`).
/// 🩹 shop/* endpoints (getShops …) reply `code: 0` + `success: true` — the
/// success flag is accepted as a third success shape (2026-12-25, eBay publish).
async fn send_and_parse(env: &Env, req: Request) -> Result<Value> {
    let mut resp = worker::Fetch::Request(req).send().await.map_err(|e| {
        Error::RustError(format!(" CJ API request failed: {e}"))
    })?;
    let status = resp.status_code();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    let code = body.get("code").and_then(Value::as_i64).unwrap_or(status as i64);
    let ok = code == 200
        || body.get("success").and_then(Value::as_bool) == Some(true)
        || body.get("result").and_then(Value::as_bool) == Some(true);
    if !ok || status >= 400 {
        let message = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        // 🆕 [F116] تصنيف الأكواد الحساسة (أوديت البورطال 12-24 — P0-4): بدل
        // "CJ API error" العام، الحساسين كيتسجلو بأحداث خاصة + severity أعلى
        // + إرشاد الإصلاح المباشر فالملخص.
        let (event_type, severity, hint): (&str, &str, &str) = match code {
            // 1600014 — API suspended (30 يوم بلا معاملات): self-service، بلا تيكيه
            1600014 => (
                crate::events::types::CJ_API_SUSPENDED,
                crate::events::SEV_CRITICAL,
                "reactivate: My CJ -> API page -> reactivation (فوري — لا التوكن ولا re-auth كيصلحوها)",
            ),
            // 16900500 — نقاط اليوم سالو: التعويض كل دقيقة Total/1440
            16900500 => (
                crate::events::types::CJ_POINTS_EXHAUSTED,
                crate::events::SEV_WARNING,
                "points depleted — replenished every minute (Total/1440)؛ قلل الاستدعاءات ولا زيد المعاملات",
            ),
            // 1600201 — quota المستوى
            1600201 => (
                crate::events::types::CJ_QUOTA_LIMIT,
                crate::events::SEV_WARNING,
                "quota limit للوصول هادا — خفف الـ QPS ولا ترقى المستوى",
            ),
            _ => (crate::events::types::CJ_CONTEXT, crate::events::SEV_WARNING, ""),
        };
        crate::events::log(
            env,
            event_type,
            severity,
            &if hint.is_empty() {
                format!(" CJ API error (status: {code}) {message}")
            } else {
                format!(" CJ API error (status: {code}) {message} — {hint}")
            },
            serde_json::json!({ "status": status, "code": code, "message": message }),
        )
        .await;
        return Err(Error::RustError(format!(" CJ API error (status: {code}) {message}")));
    }
    Ok(body.get("data").cloned().unwrap_or(body))
}

/// CJ wallet balance — 5-min shared cache (phasec_kv `CJ_BALANCE_CACHE`).
/// QPS 1/s forbids parallel probes: wallet_check + the fulfill funding gate
/// share ONE read per 5 minutes. Probe failure = None (callers fail open).
pub async fn balance_cached(env: &Env) -> Option<f64> {
    const KEY: &str = "CJ_BALANCE_CACHE";
    const TTL: f64 = 300.0;
    let bridge = crate::bridge::Bridge::from_env(env).ok();
    if let Some(b) = &bridge {
        if let Ok(Some(v)) = b.get(KEY).await {
            let amt = v.get("amount").and_then(Value::as_f64);
            let at = v.get("at").and_then(Value::as_f64).unwrap_or(0.0);
            if let Some(a) = amt {
                if crate::config::now_secs() - at < TTL {
                    return Some(a);
                }
            }
        }
    }
    let amt = cj_get(env, CJ_BASE, "/shopping/pay/getBalance", "")
        .await
        .ok()
        .and_then(|d| d.get("amount").and_then(Value::as_f64))?;
    if let Some(b) = &bridge {
        let _ = b
            .put(KEY, &json!({ "amount": amt, "at": crate::config::now_secs() }))
            .await;
    }
    Some(amt)
}

/// Recursive scan for the first non-empty `logisticName` — freightCalculate's
/// response shape varies (list vs nested)؛ هاد الباحث ما كيعتمدش على الشكل.
pub fn find_logistic_name(v: &Value) -> Option<String> {
    match v {
        Value::Object(m) => {
            if let Some(Value::String(s)) = m.get("logisticName") {
                if !s.trim().is_empty() {
                    return Some(s.clone());
                }
            }
            for val in m.values() {
                if let Some(f) = find_logistic_name(val) {
                    return Some(f);
                }
            }
            None
        }
        Value::Array(a) => a.iter().find_map(find_logistic_name),
        _ => None,
    }
}
