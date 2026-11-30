//! CJ Dropshipping HTTP client core.
//!
//! Base URLs (constant pool): `https://developers.cjdropshipping.com/api2.0/v1`
//! and the `/api2.0/v154` variant used by some endpoints. Authenticated calls
//! carry `CJ-Access-Token`; the token itself is minted by `cj_access_token`
//! from `CJ_API_KEY` / `CJ_OPEN_ID`.

use serde_json::Value;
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
    let mut init = RequestInit::new();
    init.with_method(Method::Get);
    let mut headers = Headers::new();
    let _ = headers.set("CJ-Access-Token", &token);
    let _ = headers.set("Content-Type", "application/json");
    init.with_headers(headers);
    let req = Request::new_with_init(&url, &init)?;
    send_and_parse(env, req).await
}

/// POST `{base}{path}` with a JSON body.
pub async fn cj_post(env: &Env, base: &str, path: &str, body: &Value) -> Result<Value> {
    let token = crate::cj_access_token::token(env).await?;
    let url = format!("{base}{path}");
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(wasm_bindgen::JsValue::from_str(&body.to_string())));
    let mut headers = Headers::new();
    let _ = headers.set("CJ-Access-Token", &token);
    let _ = headers.set("Content-Type", "application/json");
    init.with_headers(headers);
    let req = Request::new_with_init(&url, &init)?;
    send_and_parse(env, req).await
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
async fn send_and_parse(env: &Env, req: Request) -> Result<Value> {
    let mut resp = worker::Fetch::Request(req).send().await.map_err(|e| {
        Error::RustError(format!(" CJ API request failed: {e}"))
    })?;
    let status = resp.status_code();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    let code = body.get("code").and_then(Value::as_i64).unwrap_or(status as i64);
    let ok = code == 200 || body.get("result").and_then(Value::as_bool) == Some(true);
    if !ok || status >= 400 {
        let message = body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        crate::events::warn(
            env,
            crate::events::types::CJ_CONTEXT,
            &format!(" CJ API error (status: {code}) {message}"),
            serde_json::json!({ "status": status, "code": code }),
        )
        .await;
        return Err(Error::RustError(format!(" CJ API error (status: {code}) {message}")));
    }
    Ok(body.get("data").cloned().unwrap_or(body))
}
