//! Minimal HS256 JWT (sign + verify) for the admin surface.
//! Claims seen in the production module: `admin`, `role`, `exp`; alg `HS256`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s).ok()
}

fn sign(secret: &str, payload_b64: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .expect("hmac accepts any key length");
    mac.update(payload_b64.as_bytes());
    b64(&mac.finalize().into_bytes())
}

/// Issue an admin token valid for `ttl_secs` (production: 14400 = 4h).
pub fn issue_admin(secret: &str, ttl_secs: f64) -> String {
    let header = b64(serde_json::to_string(&json!({"alg": "HS256", "typ": "JWT"}))
        .unwrap_or_default()
        .as_bytes());
    let claims = json!({
        "admin": true,
        "role": "admin",
        "exp": crate::config::now_secs() + ttl_secs,
    });
    let payload = b64(serde_json::to_string(&claims).unwrap_or_default().as_bytes());
    let signing_input = format!("{header}.{payload}");
    format!("{signing_input}.{}", sign(secret, &signing_input))
}

pub enum VerifyOutcome {
    Valid,
    Expired,
    BadToken,
    BadRole,
}

/// Verify an admin token: signature + exp, then require `role == "admin"`.
pub fn verify_admin(secret: &str, token: &str) -> VerifyOutcome {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return VerifyOutcome::BadToken;
    }
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    let expected = sign(secret, &signing_input);
    if !crate::config::ct_eq(expected.as_bytes(), parts[2].as_bytes()) {
        return VerifyOutcome::BadToken;
    }
    let claims: Value = match b64_decode(parts[1])
        .and_then(|raw| serde_json::from_slice(&raw).ok())
    {
        Some(v) => v,
        None => return VerifyOutcome::BadToken,
    };
    let exp = claims.get("exp").and_then(Value::as_f64).unwrap_or(0.0);
    if exp <= crate::config::now_secs() {
        return VerifyOutcome::Expired;
    }
    match claims.get("role").and_then(Value::as_str) {
        Some("admin") => VerifyOutcome::Valid,
        _ => VerifyOutcome::BadRole,
    }
}
