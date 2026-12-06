//! Shared config helpers: env access, CORS, JSON responses.

use serde_json::Value;
use worker::*;

/// Default CORS origins (constant pool of the production module).
pub const DEFAULT_ORIGINS: &[&str] = &[
    "https://laclarc.com",
    "https://www.laclarc.com",
    "http://localhost:3000",
];

pub const ALLOWED_SETTING_KEYS: &[&str] = &["show_reels", "hidden_routes", "hidden_sections"];

pub fn var(env: &Env, name: &str) -> Option<String> {
    env.var(name).ok().map(|v| v.to_string())
}

pub fn secret(env: &Env, name: &str) -> Option<String> {
    env.secret(name).ok().map(|s| s.to_string()).filter(|s| !s.is_empty())
}

pub fn header(req: &Request, name: &str) -> Option<String> {
    req.headers().get(name).ok().flatten()
}

/// Combined origin allow-list: defaults + `CORS_ORIGINS` (comma separated).
pub fn allowed_origins(env: &Env) -> Vec<String> {
    let mut out: Vec<String> = DEFAULT_ORIGINS.iter().map(|s| s.to_string()).collect();
    if let Some(raw) = var(env, "CORS_ORIGINS") {
        for o in raw.split(',') {
            let o = o.trim();
            if !o.is_empty() && !out.iter().any(|x| x == o) {
                out.push(o.to_string());
            }
        }
    }
    out
}

/// Echo the request origin when it is allowed, else `None`.
pub fn allow_origin(env: &Env, origin: Option<&str>) -> Option<String> {
    origin.filter(|o| allowed_origins(env).iter().any(|x| x == *o)).map(|s| s.to_string())
}

pub fn apply_cors(resp: &mut Response, origin: Option<&str>) {
    let h = resp.headers_mut();
    let _ = h.set("Access-Control-Allow-Credentials", "true");
    let _ = h.set("Cache-Control", "no-store");
    let _ = h.set("Vary", "Origin");
    if let Some(o) = origin {
        let _ = h.set("Access-Control-Allow-Origin", o);
    }
}

/// OPTIONS preflight — exact header set of the production module.
pub fn preflight_response(env: &Env, origin: Option<&str>) -> Result<Response> {
    let mut resp = Response::empty()?.with_status(204);
    apply_cors(&mut resp, allow_origin(env, origin).as_deref());
    let h = resp.headers_mut();
    let _ = h.set(
        "Access-Control-Allow-Methods",
        "GET, POST, PUT, DELETE, OPTIONS",
    );
    let _ = h.set(
        "Access-Control-Allow-Headers",
        "Content-Type, Authorization, X-PhaseC-Key",
    );
    let _ = h.set("Access-Control-Max-Age", "86400");
    Ok(resp)
}

/// `{"error": "..."}` — the error shape every 4xx/5xx carries.
pub fn json_error(status: u16, msg: &str) -> Result<Response> {
    Ok(Response::from_json(&serde_json::json!({ "error": msg }))?.with_status(status))
}

pub fn json_ok(value: &Value) -> Result<Response> {
    Response::from_json(value)
}

pub fn now_secs() -> f64 {
    js_sys::Date::now() / 1000.0
}

/// Constant-time equality for secret comparisons.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
