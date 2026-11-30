//! CJ access token — minted from `CJ_API_KEY` + `CJ_OPEN_ID`
//! (`POST /data/accessToken`), cached in-process until near expiry.

use serde_json::{json, Value};
use worker::*;

const TOKEN_PATH: &str = "/data/accessToken";
/// Refresh one minute before the advertised expiry.
const SAFETY_MARGIN_SECS: f64 = 60.0;

struct Cached {
    token: String,
    expires_at: f64,
}

thread_local! {
    static CACHE: std::cell::RefCell<Option<Cached>> = const { std::cell::RefCell::new(None) };
}

/// Valid access token — `cj_auth: …` / `cj_auth_failed` error taxonomy.
pub async fn token(env: &Env) -> Result<String> {
    if let Some(hit) = CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|c| c.expires_at > crate::config::now_secs() + SAFETY_MARGIN_SECS)
            .map(|c| c.token.clone())
    }) {
        return Ok(hit);
    }

    let api_key = crate::cj_fetch::require_api_key(env)?;
    let open_id = crate::config::secret(env, "CJ_OPEN_ID")
        .ok_or_else(|| Error::RustError("CJ_OPEN_ID missing".into()))?;

    let body = json!({ "apiKey": api_key, "openId": open_id });
    let data = crate::cj_fetch::cj_post_open(env, crate::cj_fetch::CJ_BASE, TOKEN_PATH, &body)
        .await
        .map_err(|e| Error::RustError(format!("cj_auth_failed: {e}")))?;

    let access = data
        .get("accessToken")
        .or_else(|| data.get("access_token"))
        .and_then(Value::as_str)
        .ok_or_else(|| Error::RustError("cj_auth_failed: unknown accessToken response".into()))?
        .to_string();
    let ttl = data
        .get("expiresIn")
        .or_else(|| data.get("expires_in"))
        .and_then(Value::as_f64)
        .unwrap_or(7200.0);

    CACHE.with(|c| {
        *c.borrow_mut() = Some(Cached { token: access.clone(), expires_at: crate::config::now_secs() + ttl });
    });
    Ok(access)
}
