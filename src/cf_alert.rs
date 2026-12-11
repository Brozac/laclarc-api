//! Cloudflare Notifications webhook receiver — `POST /webhooks/cloudflare`.
//!
//! Destination for the account's alerting-v3 policies (Worker real-time
//! issues, Universal SSL notices, HTTP DDoS alerts). Guard rails, in order:
//! rate limit (30/min per ip+ua) → secret configured (`CF_ALERT_WEBHOOK_SECRET`
//! worker secret) → shared key from query `?key=` or header `x-cf-alert-key`,
//! constant-time compared → CF_ALERT event in `system_events` + raw copy in
//! phasec_kv → health probes (frontend `laclarc.com/` + backend self
//! `/api/heartbeat`, with timings) → admin email (Brevo) → 200 JSON so
//! Cloudflare marks the delivery healthy.
//!
//! `GET /api/heartbeat` (same module) is the public liveness ping — it backs
//! the backend self-probe and doubles as an external monitor target.
//!
//! The alert envelope is parsed best-effort — Cloudflare has tweaked field
//! names across the notifications API generations (`alertType`/`alert_type`,
//! `policyName`/`policy_name`, …). Unknown shapes (dashboard test pings) are
//! still accepted, logged and emailed so the delivery chain stays verifiable.

use serde_json::{json, Value};
use worker::*;

use crate::bridge::{self, keys};
use crate::config;
use crate::events::types as ev;

const SITE: &str = "https://laclarc.com";
const SELF_URL: &str = "https://rpc.laclarc.com/api/heartbeat";

// ── in-memory rate limiter (per isolate) — alerts are rare, abuse must bounce ──
const RATE_WINDOW_MS: u64 = 60_000;
const RATE_LIMIT: u64 = 30;

thread_local! {
    static RATE_MAP: std::cell::RefCell<std::collections::HashMap<String, (u64, u64)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn rate_limit_hit(key: &str) -> bool {
    let now = config::now_secs() as u64 * 1000;
    RATE_MAP.with(|m| {
        let mut map = m.borrow_mut();
        let entry = map.entry(key.to_string()).or_insert((0, now));
        if now - entry.1 > RATE_WINDOW_MS {
            *entry = (0, now);
        }
        entry.0 += 1;
        entry.0 > RATE_LIMIT
    })
}

/// First non-empty string among the candidate keys of the envelope.
fn first_str(v: &Value, keys_list: &[&str]) -> String {
    for k in keys_list {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    String::new()
}

/// Minimal HTML escaping for the admin email body.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `dos_attack_l7` / `workers_observability_real_time_issue` → critical;
/// everything else (SSL notices, unknown test pings) → warning.
fn severity_for(alert_type: &str) -> &'static str {
    if alert_type.contains("dos") || alert_type.contains("real_time") {
        crate::events::SEV_CRITICAL
    } else {
        crate::events::SEV_WARNING
    }
}

/// Coarse family bucket for the event log: worker / dos / ssl / other.
fn family(alert_type: &str) -> &'static str {
    if alert_type.contains("real_time") || alert_type.contains("workers") {
        "worker"
    } else if alert_type.contains("dos") || alert_type.contains("ddos") {
        "dos"
    } else if alert_type.contains("ssl") {
        "ssl"
    } else {
        "other"
    }
}

/// Generic GET probe with timing — returns `(code, elapsed_ms, note)`;
/// code `-1` = transport failure. Both targets are CF-routed and return
/// fast in practice (same trade-off as `meta_send` — no AbortSignal).
async fn probe_url(target: &str) -> (i32, u64, String) {
    let t0 = config::now_secs();
    let mut init = RequestInit::new();
    init.with_method(Method::Get);
    let mut headers = Headers::new();
    let _ = headers.set("User-Agent", "laclarc-api-cf-alert-probe");
    init.with_headers(headers);
    let (code, note) = match Request::new_with_init(target, &init) {
        Ok(req) => match worker::Fetch::Request(req).send().await {
            Ok(mut resp) => {
                let code = resp.status_code() as i32;
                let body = resp.text().await.unwrap_or_default();
                if code == 200 {
                    (code, "ok".to_string())
                } else {
                    (code, body.chars().take(80).collect::<String>())
                }
            }
            Err(e) => (-1, format!("fetch failed: {e}")),
        },
        Err(e) => (-1, format!("request build failed: {e}")),
    };
    let ms = ((config::now_secs() - t0) * 1000.0) as u64;
    (code, ms, note)
}

/// Public liveness ping — `GET /api/heartbeat`. Backs the backend self-probe
/// and doubles as an external monitor target.
pub async fn heartbeat_ping() -> Result<Response> {
    Response::from_json(&json!({
        "ok": true,
        "service": "laclarc-api",
        "ts": config::now_secs() as u64,
    }))
}

pub async fn entry(mut req: Request, env: &Env) -> Result<Response> {
    // 0) rate limit (per ip+ua, per isolate)
    let ua = config::header(&req, "user-agent").unwrap_or_default();
    let ip = config::header(&req, "cf-connecting-ip").unwrap_or_default();
    if rate_limit_hit(&format!("{ua}|{ip}")) {
        crate::events::warn(
            env,
            ev::CF_ALERT_REJECTED,
            "cf alert webhook: rate limited",
            json!({ "ip": ip, "ua": ua.chars().take(60).collect::<String>() }),
        )
        .await;
        return config::json_error(429, "Too many requests");
    }

    // 1) webhook secret configured
    let secret = match config::secret(env, "CF_ALERT_WEBHOOK_SECRET") {
        Some(s) => s,
        None => return config::json_error(503, "CF alert webhook secret not configured"),
    };

    // 2) shared key from query (?key=) or header (x-cf-alert-key) — constant-time
    let url = req.url()?;
    let provided = url
        .query_pairs()
        .find(|(k, _)| k == "key")
        .map(|(_, v)| v.to_string())
        .or_else(|| config::header(&req, "x-cf-alert-key"))
        .unwrap_or_default();
    if provided.is_empty() || !config::ct_eq(provided.as_bytes(), secret.as_bytes()) {
        crate::events::warn(
            env,
            ev::CF_ALERT_REJECTED,
            "cf alert webhook: bad/missing key",
            json!({
                "ip": config::header(&req, "cf-connecting-ip").unwrap_or_default(),
            }),
        )
        .await;
        return config::json_error(403, "Forbidden");
    }

    // 3) body — envelope parse is best-effort (test pings may be minimal)
    let raw = req.text().await.unwrap_or_default();
    let payload: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);

    let alert_type = first_str(&payload, &["alertType", "alert_type", "type"]);
    let policy = first_str(&payload, &["policyName", "policy_name", "name"]);
    let desc = first_str(&payload, &["description"]);
    let when = first_str(&payload, &["datetime", "timestamp", "time"]);
    let raw_excerpt: String = raw.chars().take(600).collect();

    let type_label = if alert_type.is_empty() {
        "untyped/test".to_string()
    } else {
        alert_type.clone()
    };

    // 4) system event + raw forensic copy in phasec_kv
    crate::events::log(
        env,
        ev::CF_ALERT,
        severity_for(&alert_type),
        &format!("{type_label} — {}", if policy.is_empty() { &desc } else { &policy }),
        json!({
            "alertType": alert_type.clone(),
            "policyName": policy.clone(),
            "description": desc.clone(),
            "datetime": when.clone(),
            "family": family(&alert_type),
            "raw": raw_excerpt.clone(),
        }),
    )
    .await;
    let bridge = bridge::Bridge::from_env(env).ok();
    if let Some(b) = &bridge {
        let _ = b
            .put(
                &format!("{}/{}", keys::CF_ALERT, config::now_secs() as u64),
                &json!({ "raw": payload }),
            )
            .await;
    }

    // 5) health probes — did the site actually break? (frontend + backend self)
    let (code, fe_ms, note) = probe_url(SITE).await;
    let (be_code, be_ms, _be_note) = probe_url(SELF_URL).await;
    let probe_bad = code != 200 || !(200..300).contains(&be_code);

    // 6) admin email — the formatted push notification with probe context
    let subject = format!(
        "[laclarc] CF alert{} — {type_label}",
        if probe_bad { " / PROBE FAILED" } else { "" }
    );
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:640px\">\
         <h2 style=\"color:#b91c1c\">Cloudflare alert — laclarc.com</h2>\
         <table style=\"border-collapse:collapse;width:100%\" cellpadding=\"8\">\
         <tr><td style=\"background:#f3f4f6\"><b>Type</b></td><td>{}</td></tr>\
         <tr><td style=\"background:#f3f4f6\"><b>Policy</b></td><td>{}</td></tr>\
         <tr><td style=\"background:#f3f4f6\"><b>When</b></td><td>{}</td></tr>\
         <tr><td style=\"background:#f3f4f6\"><b>Site probe</b></td><td>HTTP {} — {} ({} ms)</td></tr>\
         <tr><td style=\"background:#f3f4f6\"><b>Backend self-probe</b></td><td>HTTP {} ({} ms)</td></tr>\
         </table>\
         <p><b>Description:</b> {}</p>\
         <p style=\"color:#6b7280;font-size:12px\">Raw payload (excerpt): <code>{}</code></p>\
         <p style=\"color:#6b7280;font-size:12px\">Auto message from laclarc-api /webhooks/cloudflare</p>\
         </div>",
        esc(&alert_type),
        esc(&policy),
        esc(&when),
        code,
        esc(&note),
        fe_ms,
        be_code,
        be_ms,
        esc(&desc),
        esc(&raw_excerpt),
    );
    let _ = crate::email::notify_admin(env, &subject, &html).await;

    // 7) 200 so Cloudflare marks the destination healthy
    Response::from_json(&json!({
        "ok": true,
        "alertType": alert_type,
        "policy": policy,
        "siteProbe": { "code": code, "note": note, "ms": fe_ms },
        "backendProbe": { "code": be_code, "ms": be_ms },
    }))
}
