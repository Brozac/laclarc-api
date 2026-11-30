//! Admin surface: login/logout (JWT cookie + bearer), settings, cj-balance,
//! system-events. Every guard message is verbatim from the production module.

use serde_json::{json, Value};
use worker::*;

use crate::config;
use crate::bridge::{self, keys};

pub const COOKIE_MAX_AGE: u64 = 14400; // 4h

fn set_cookie_header(resp: &mut Response, value_jwt: &str, max_age: u64) {
    let cookie = format!(
        "admin_token={value_jwt}; Path=/; HttpOnly; Secure; SameSite=None; Domain=laclarc.com; Max-Age={max_age}"
    );
    let _ = resp.headers_mut().append("Set-Cookie", cookie.as_str());
}

fn bearer_or_cookie(req: &Request) -> Option<String> {
    if let Some(auth) = config::header(req, "Authorization") {
        if let Some(token) = auth.strip_prefix("Bearer ") {
            return Some(token.trim().to_string());
        }
        return Some(auth.trim().to_string());
    }
    config::header(req, "Cookie").and_then(|cookies| {
        for part in cookies.split(';') {
            let part = part.trim();
            if let Some(v) = part.strip_prefix("admin_token=") {
                return Some(v.to_string());
            }
        }
        None
    })
}

/// The admin guard chain — origin check then JWT check.
/// Responses (exact production strings):
///   403 `Access Denied: Forbidden origin`
///   401 `Access Denied: Administrative authentication required`
///   403 `Access Denied: Invalid administrative token`
///   403 `Access Denied: Administrative privileges required`
async fn guard(req: &Request, env: &Env, path: &str, method: &Method) -> Option<Response> {
    let is_login = path == "/api/admin/login" && *method == Method::Post;
    let origin = config::header(req, "origin");
    if let Some(o) = origin.as_deref() {
        if config::allow_origin(env, Some(o)).is_none() {
            return config::json_error(403, "Access Denied: Forbidden origin").ok();
        }
    }
    let secret = match config::secret(env, "JWT_SECRET") {
        Some(s) => s,
        None => return config::json_error(500, "JWT_SECRET missing").ok(),
    };
    let token = bearer_or_cookie(req);
    if is_login {
        return None;
    }
    let Some(token) = token else {
        return config::json_error(401, "Access Denied: Administrative authentication required").ok();
    };
    match crate::jwt::verify_admin(&secret, &token) {
        crate::jwt::VerifyOutcome::Valid => None,
        crate::jwt::VerifyOutcome::Expired | crate::jwt::VerifyOutcome::BadToken => {
            config::json_error(403, "Access Denied: Invalid administrative token").ok()
        }
        crate::jwt::VerifyOutcome::BadRole => {
            config::json_error(403, "Access Denied: Administrative privileges required").ok()
        }
    }
}

pub async fn handle(mut req: Request, env: &Env, path: &str, method: Method) -> Result<Response> {
    if let Some(resp) = guard(&req, env, path, &method).await {
        return Ok(resp);
    }

    if path == "/api/admin/login" && method == Method::Post {
        return login(req, env).await;
    }
    if path == "/api/admin/logout" {
        return logout(env).await;
    }
    if let Some(rest) = path.strip_prefix("/api/admin/settings") {
        return settings(req, env, rest, method).await;
    }
    if path == "/api/admin/cj-balance" && method == Method::Get {
        return cj_balance(env).await;
    }
    if path == "/api/admin/system-events" && method == Method::Get {
        return system_events(&req, env).await;
    }
    config::json_error(404, "Not found")
}

async fn login(mut req: Request, env: &Env) -> Result<Response> {
    let body: Value = req.json().await.unwrap_or(Value::Null);
    let email = body.get("email").and_then(Value::as_str).unwrap_or_default();
    let password = body.get("password").and_then(Value::as_str).unwrap_or_default();

    let want_email = config::secret(env, "ADMIN_EMAIL").unwrap_or_default();
    let want_password = config::secret(env, "ADMIN_PASSWORD").unwrap_or_default();
    if want_email.is_empty()
        || want_password.is_empty()
        || !config::ct_eq(email.as_bytes(), want_email.as_bytes())
        || !config::ct_eq(password.as_bytes(), want_password.as_bytes())
    {
        crate::events::warn(env, crate::events::types::WEBHOOK_EVENT, "Invalid admin credentials", json!({ "surface": "admin" })).await;
        return config::json_error(401, "Invalid admin credentials");
    }

    let secret = config::secret(env, "JWT_SECRET")
        .ok_or_else(|| Error::RustError("JWT_SECRET missing".into()))?;
    let token = crate::jwt::issue_admin(&secret, COOKIE_MAX_AGE as f64);

    let mut resp = config::json_ok(&json!({
        "success": true,
        "message": "Logged in successfully",
        "token": token,
    }))?;
    set_cookie_header(&mut resp, &token, COOKIE_MAX_AGE);
    Ok(resp)
}

async fn logout(_env: &Env) -> Result<Response> {
    let mut resp = config::json_ok(&json!({
        "success": true,
        "message": "Logged out successfully",
    }))?;
    set_cookie_header(&mut resp, "", 0);
    Ok(resp)
}

async fn settings(mut req: Request, env: &Env, rest: &str, method: Method) -> Result<Response> {
    let bridge = match bridge::Bridge::from_env(env) {
        Ok(b) => b,
        Err(e) => return config::json_error(502, &e.to_string()),
    };

    // GET /api/admin/settings            → all rows as { data: {key: value} }
    // GET /api/admin/settings/{key}      → { data: {key: value} }
    if method == Method::Get {
        let key = rest.trim_start_matches('/');
        let rows = bridge.settings_rows().await?;
        let mut map = serde_json::Map::new();
        for row in &rows {
            let k = row.get("key").and_then(Value::as_str).unwrap_or_default();
            let v = row.get("value").cloned().unwrap_or(Value::Null);
            map.insert(k.to_string(), v);
        }
        crate::events::info(env, crate::events::types::SETTINGS_GET, "settings read", json!({ "key": key })).await;
        if key.is_empty() {
            return config::json_ok(&json!({ "success": true, "data": Value::Object(map) }));
        }
        if !config::ALLOWED_SETTING_KEYS.contains(&key) {
            return config::json_error(400, "Invalid setting key");
        }
        let value = map.get(key).cloned().unwrap_or(Value::Null);
        return config::json_ok(&json!({ "success": true, "data": { key: value } }));
    }

    // PUT /api/admin/settings/{key}  { value } — allowed keys only, bounded size
    if method == Method::Put {
        let key = rest.trim_start_matches('/');
        if !config::ALLOWED_SETTING_KEYS.contains(&key) {
            return config::json_error(400, "Invalid setting key");
        }
        let body: Value = req.json().await.unwrap_or(Value::Null);
        let value = body.get("value").cloned().unwrap_or(Value::Null);
        if value.to_string().len() > 32_000 {
            return config::json_error(400, "Setting value too large");
        }
        bridge
            .put(&format!("settings/{key}"), &json!({ "key": key, "value": value }))
            .await?;
        crate::events::info(env, crate::events::types::SETTINGS_PUT, "Setting updated successfully", json!({ "key": key })).await;
        return config::json_ok(&json!({ "success": true, "message": "Setting updated successfully" }));
    }

    config::json_error(404, "Not found")
}

/// GET /api/admin/cj-balance — CJ wallet position.
/// Uses the last known `balanceAfter` from the wallet ledger (no CJ endpoint
/// guessing); probes CJ auth so a dead key is reported honestly.
async fn cj_balance(env: &Env) -> Result<Response> {
    let bridge = match bridge::Bridge::from_env(env) {
        Ok(b) => b,
        Err(e) => return config::json_error(502, &e.to_string()),
    };
    if crate::config::secret(env, "CJ_API_KEY").is_none() {
        return config::json_error(503, "CJ_API_KEY not configured");
    }
    if let Err(e) = crate::cj_access_token::token(env).await {
        return config::json_error(502, &format!("cj_auth: {e}"));
    }
    let latest = bridge.list(keys::WALLET_TX, 1).await.unwrap_or_default();
    let balance = latest
        .first()
        .and_then(|row| row.get("balanceAfter").and_then(Value::as_f64));
    match balance {
        Some(b) => config::json_ok(&json!({ "success": true, "balance": b, "currency": "USD" })),
        None => config::json_ok(&json!({ "success": true, "balance": Value::Null, "currency": "USD" })),
    }
}

/// GET /api/admin/system-events?limit=N&type=T (limit clamped to 200)
async fn system_events(req: &Request, env: &Env) -> Result<Response> {
    let bridge = match bridge::Bridge::from_env(env) {
        Ok(b) => b,
        Err(e) => return config::json_error(502, &e.to_string()),
    };
    let url = req.url()?;
    let mut limit = url
        .query_pairs()
        .find(|(k, _)| k == "limit")
        .and_then(|(_, v)| v.parse::<u32>().ok())
        .unwrap_or(50);
    limit = limit.min(200);
    let r#type = url
        .query_pairs()
        .find(|(k, _)| k == "type")
        .map(|(_, v)| v.to_string());

    let events = bridge
        .fetch_events(limit, r#type.as_deref())
        .await?;
    config::json_ok(&json!({ "events": events }))
}
