//! Email delivery via Brevo (`https://api.brevo.com/v3/smtp/email`) and the
//! customer templates.
//!
//! Palette note (issue #2): the production module still carried the old PDC
//! purple palette (`#8B78C6` / `#F9F8FC` / `#E5E7EB` / `#1D1E3C`). This source
//! ships with the **Serene v2 palette already applied** — no binary patching:
//!   headings `#5B7EA6` · info-box bg `#F4F8FB` · info-box border `#E2EBF3`
//!   tracking-number ink `#2E4057`
//! The old tokens must never reappear: CI greps the built wasm for them.

use serde_json::{json, Value};
use worker::*;

pub const SERENE_PRIMARY: &str = "#5B7EA6"; // <h2> headings
pub const SERENE_BG: &str = "#F4F8FB"; // info box background
pub const SERENE_LINE: &str = "#E2EBF3"; // info box border
pub const SERENE_INK: &str = "#2E4057"; // tracking number text

pub const SENDER_NAME: &str = "Laclarc Support";
pub const DEFAULT_FROM: &str = "orders@laclarc.com";

/// HTML-escape — entity set of the production module: `&amp; &lt; &gt; &quot; &#39;`.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn info_box(inner: &str) -> String {
    format!(
        "<p style=\"background:{SERENE_BG};border:1px solid {SERENE_LINE};border-radius:8px;padding:12px;\">{inner}</p>"
    )
}

fn track_span(track: &str) -> String {
    format!(
        "<span style=\"font-size:16px;color:{SERENE_INK};\">{}</span>",
        escape(track)
    )
}

// ── Template 1 — replacement confirmed ──────────────────────────────────────
// subject: "Your Laclarc replacement is booked … order {LC-YYYY-NNNNN | id}"
// order_ref كيجي بلا # — LC-2026-00091 ولا STORE-n ولا رقمي (من المعيد)
pub fn replacement_confirmed(name: &str, order_ref: &str, item_title: &str) -> (String, String) {
    let subject = format!("Your Laclarc replacement is booked — order {}", order_ref);
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2 style=\"color:{SERENE_PRIMARY};\">Your replacement is confirmed</h2>\
<p>Good news {}, your replacement<strong> {} </strong>for order <strong>{}</strong> has been booked \
with our supplier and is being prepared.</p>\
<p>We will email you the tracking number as soon as it ships.</p>\
<p>Thank you for shopping with Laclarc!</p></div>",
        escape(name),
        escape(item_title),
        escape(order_ref)
    );
    (subject, html)
}

// ── Template 2 — shipped ────────────────────────────────────────────────────
// subject: "Your Laclarc order {LC-YYYY-NNNNN} has shipped! Tracking: {track}"
// order_ref كيجي بلا # — LC-YYYY-NNNNN (preferred) ولا STORE-n (fallback)
pub fn shipped(first_name: &str, order_ref: &str, track: &str) -> (String, String) {
    let subject = format!("Your Laclarc order {} has shipped! Tracking: {}", order_ref, track);
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2 style=\"color:{SERENE_PRIMARY};\">Great news {}, your order is on its way!</h2>\
<p>Order <strong>{}</strong> has been shipped.</p>\
{}<strong>Tracking number:</strong> {}</p>\
<p>You can follow your parcel anytime with this number.</p>\
<p>Thank you for shopping with Laclarc!</p></div>",
        escape(first_name),
        escape(order_ref),
        info_box(""),
        track_span(track)
    );
    (subject, html)
}

// ── Template 3 — tracking number changed ────────────────────────────────────
// subject: "Tracking update for your Laclarc order {LC-YYYY-NNNNN} … new tracking number"
pub fn tracking_changed(name: &str, order_ref: &str, old_track: &str, new_track: &str) -> (String, String) {
    let subject = format!("Tracking update for your Laclarc order {}: new tracking number", order_ref);
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2 style=\"color:{SERENE_PRIMARY};\">Heads up {}, your tracking number changed</h2>\
<p>Your order <strong>{}</strong> was re-shipped by our supplier, so the tracking number has been updated.</p>\
<p style=\"background:{SERENE_BG};border:1px solid {SERENE_LINE};border-radius:8px;padding:12px;\">\
<strong>Old number (no longer moving):</strong> {}\
<br><strong>New tracking number:</strong> {}</p>\
<p>Please use the new number above to follow your parcel. Sorry for any confusion {}, your order is on its way!</p>\
<p>Thank you for shopping with Laclarc!</p></div>",
        escape(name),
        escape(order_ref),
        escape(old_track),
        track_span(new_track),
        escape(name)
    );
    (subject, html)
}

// ── Review invite (no palette tokens in the production module either) ───────
pub fn review_invite(name: &str, order_ref: &str) -> (String, String) {
    let display = if name.trim().is_empty() { "Valued Customer" } else { name };
    let subject = format!("How was your Laclarc order {}?", order_ref);
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2 style=\"color:{SERENE_PRIMARY};\">Hi {}, how did we do?</h2>\
<p>Your Laclarc order <strong>{}</strong> has been delivered. We would love to hear about it.</p>\
<p>Your review helps other shoppers and helps us keep the service sharp.</p>\
<p>Thank you for shopping with Laclarc!</p></div>",
        escape(display),
        escape(order_ref)
    );
    (subject, html)
}

// ── Brevo transport ─────────────────────────────────────────────────────────
/// `EMAIL_FAILED` (warning) on transport errors; Ok(()) on 2xx.
pub async fn send(env: &Env, to_email: &str, subject: &str, html: &str) -> Result<()> {
    let api_key = match crate::config::secret(env, "BREVO_API_KEY") {
        Some(k) => k,
        None => {
            crate::events::warn(
                env,
                crate::events::types::EMAIL_FAILED,
                "BREVO_API_KEY missing",
                json!({ "to": to_email, "subject": subject }),
            )
            .await;
            return Err(Error::RustError("BREVO_API_KEY missing".into()));
        }
    };
    let sender_email = crate::config::secret(env, "BREVO_USER")
        .unwrap_or_else(|| DEFAULT_FROM.to_string());

    let body = json!({
        "sender": { "name": SENDER_NAME, "email": sender_email },
        "to": [{ "email": to_email }],
        "subject": subject,
        "htmlContent": html,
    });

    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(wasm_bindgen::JsValue::from_str(&body.to_string())));
    let mut headers = Headers::new();
    let _ = headers.set("Content-Type", "application/json");
    let _ = headers.set("api-key", &api_key);
    init.with_headers(headers);

    let req = Request::new_with_init("https://api.brevo.com/v3/smtp/email", &init)?;
    let mut resp = worker::Fetch::Request(req).send().await.map_err(|e| {
        Error::RustError(format!("brevo request failed: {e}"))
    })?;
    if resp.status_code() >= 400 {
        let text = resp.text().await.unwrap_or_default();
        crate::events::warn(
            env,
            crate::events::types::EMAIL_FAILED,
            &format!("brevo http {}", resp.status_code()),
            json!({ "to": to_email, "subject": subject, "raw": text.chars().take(180).collect::<String>() }),
        )
        .await;
        return Err(Error::RustError(format!("brevo http {}", resp.status_code())));
    }
    Ok(())
}

/// Notify the shop owner (ADMIN_EMAIL) — internal alerts use the same transport.
pub async fn notify_admin(env: &Env, subject: &str, html: &str) -> Result<()> {
    let to = crate::config::secret(env, "ADMIN_EMAIL")
        .unwrap_or_else(|| DEFAULT_FROM.to_string());
    send(env, &to, subject, html).await
}

/// Body type for webhook JSON payloads (kept close to the prod taxonomy).
pub type Json = Value;
