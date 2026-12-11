//! Cloudflare Notifications webhook receiver — `POST /webhooks/cloudflare`.
//!
//! Destination for the account's alerting-v3 policies (Worker real-time
//! issues, Universal SSL notices, HTTP DDoS alerts). Guard rails, in order:
//! secret configured (`CF_ALERT_WEBHOOK_SECRET` worker secret) → shared key
//! from query `?key=` or header `x-cf-alert-key`, constant-time compared →
//! CF_ALERT event in `system_events` + raw copy in phasec_kv → laclarc.com
//! health probe (the "is it actually broken?" check) → admin email (Brevo)
//! → 200 JSON so Cloudflare marks the delivery healthy.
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

/// laclarc.com home probe — GET / and report the HTTP status.
/// Returns `(code, note)`: `200/ok`, other code/body excerpt, or `-1/fetch failed`.
async fn probe_site() -> (i32, String) {
    let mut init = RequestInit::new();
    init.with_method(Method::Get);
    let mut headers = Headers::new();
    let _ = headers.set("User-Agent", "laclarc-api-cf-alert-probe");
    init.with_headers(headers);
    let req = match Request::new_with_init(SITE, &init) {
        Ok(r) => r,
        Err(e) => return (-1, format!("request build failed: {e}")),
    };
    match worker::Fetch::Request(req).send().await {
        Ok(mut resp) => {
            let code = resp.status_code() as i32;
            let body = resp.text().await.unwrap_or_default();
            let note = if code == 200 {
                "ok".to_string()
            } else {
                body.chars().take(80).collect::<String>()
            };
            (code, note)
        }
        Err(e) => (-1, format!("fetch failed: {e}")),
    }
}

pub async fn entry(mut req: Request, env: &Env) -> Result<Response> {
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

    // 5) health probe — did the site actually break?
    let (code, note) = probe_site().await;
    let probe_bad = code != 200;

    // 6) admin email — the formatted push notification with probe context
    let subject = format!(
        "[laclarc] CF alert{} — {type_label}",
        if probe_bad { " / SITE PROBE FAILED" } else { "" }
    );
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:640px\">\
         <h2 style=\"color:#b91c1c\">Cloudflare alert — laclarc.com</h2>\
         <table style=\"border-collapse:collapse;width:100%\" cellpadding=\"8\">\
         <tr><td style=\"background:#f3f4f6\"><b>Type</b></td><td>{}</td></tr>\
         <tr><td style=\"background:#f3f4f6\"><b>Policy</b></td><td>{}</td></tr>\
         <tr><td style=\"background:#f3f4f6\"><b>When</b></td><td>{}</td></tr>\
         <tr><td style=\"background:#f3f4f6\"><b>Site probe</b></td><td>HTTP {} — {}</td></tr>\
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
        esc(&desc),
        esc(&raw_excerpt),
    );
    let _ = crate::email::notify_admin(env, &subject, &html).await;

    // 7) 200 so Cloudflare marks the destination healthy
    Response::from_json(&json!({
        "ok": true,
        "alertType": alert_type,
        "policy": policy,
        "siteProbe": { "code": code, "note": note },
    }))
}
