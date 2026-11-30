//! Stripe checkout-session verification + the payment gate.
//!
//! Flow (constant pool): bridge record `/r/{stripe_session_id}` (marker
//! `cs_stripe` = the `cs_…` session id) → `payment_gate_db` (bridge state:
//! `PREVIOUSLY_HALTED`, `halted_7d`) → `payment_gate_api` (live Stripe check
//! of `payment_status`). A session that is not `paid` never books with CJ.

use serde_json::{json, Value};
use worker::*;

pub const STRIPE_BASE: &str = "https://api.stripe.com/v1";

/// Retrieve a checkout session — `bad session id` / `STRIPE_SECRET_KEY empty`
/// / `no payment_status` / `unpaid` taxonomy preserved.
pub async fn retrieve_session(env: &Env, session_id: &str) -> Result<Value> {
    let key = crate::config::secret(env, "STRIPE_SECRET_KEY")
        .ok_or_else(|| Error::RustError("STRIPE_SECRET_KEY empty".into()))?;
    if !session_id.starts_with("cs_") {
        return Err(Error::RustError("bad session id".into()));
    }
    let url = format!("{STRIPE_BASE}/checkout/sessions/{session_id}");
    let mut init = RequestInit::new();
    init.with_method(Method::Get);
    let mut headers = Headers::new();
    let _ = headers.set("Authorization", &format!("Bearer {key}"));
    init.with_headers(headers);
    let req = Request::new_with_init(&url, &init)?;
    let mut resp = worker::Fetch::Request(req).send().await?;
    let status = resp.status_code();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if status >= 400 {
        let message = body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("stripe http error");
        return Err(Error::RustError(format!("stripe http {status}: {message}")));
    }
    Ok(body)
}

#[derive(Debug)]
pub enum Gate {
    Paid { amount: Option<f64>, currency: String },
    Unpaid { reason: String },
    ProbeFailed(String),
}

/// The financial gate — is this session actually paid?
pub async fn gate(env: &Env, session_id: &str) -> Gate {
    match retrieve_session(env, session_id).await {
        Ok(session) => {
            let payment_status = session.get("payment_status").and_then(Value::as_str);
            match payment_status {
                None => Gate::Unpaid { reason: "no payment_status".into() },
                Some("paid") => Gate::Paid {
                    amount: session.get("amount_total").and_then(Value::as_i64).map(|c| c as f64 / 100.0),
                    currency: session
                        .get("currency")
                        .and_then(Value::as_str)
                        .unwrap_or("usd")
                        .to_uppercase(),
                },
                Some(other) => Gate::Unpaid { reason: other.to_string() }, // e.g. "unpaid"
            }
        }
        Err(e) => Gate::ProbeFailed(e.to_string()),
    }
}

/// Bridge-side gate memory: was this order already halted recently?
/// Returns `(previously_halted, halted_at)`; `halted_7d` records expire after
/// seven days (the constant-pool marker).
pub async fn previously_halted(bridge: &crate::bridge::Bridge, order_ref: &str) -> bool {
    bridge
        .get(&format!("halted_7d/{order_ref}"))
        .await
        .ok()
        .flatten()
        .and_then(|v| v.get("at").and_then(Value::as_f64))
        .map(|at| crate::config::now_secs() - at < 7.0 * 24.0 * 3600.0)
        .unwrap_or(false)
}

pub async fn mark_halted(bridge: &crate::bridge::Bridge, order_ref: &str) {
    let _ = bridge
        .put(
            &format!("halted_7d/{order_ref}"),
            &json!({ "at": crate::config::now_secs() }),
        )
        .await;
}

pub async fn clear_halted(bridge: &crate::bridge::Bridge, order_ref: &str) {
    let _ = bridge.delete(&format!("halted_7d/{order_ref}")).await;
}
