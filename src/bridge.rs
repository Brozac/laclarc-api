//! PhaseC bridge client — the worker's only storage transport.
//!
//! `BRIDGE_URL` points at the app's data endpoint (production:
//! `https://laclarc.com/api/phasec-db`, a 33-char plain_text var) and every
//! call is authenticated with header `X-PhaseC-Key: PHASEC_BRIDGE_KEY`.
//!
//! Transport shape (documented reconstruction): one JSON POST per op —
//! `{op, key?, value?, limit?, type?}` → `{ok, value?|rows?|events?|error}`.
//! Record keys mirror the production constant pool exactly
//! (`/data/r/{orderId}`, `/data/r/{orderId}/chosen_id`, `/r/{stripe_session_id}`,
//! `stock_keys`, `purch_{id}`, `probe_dead_{id}`, `webhook_heartbeat`, ...).

use serde_json::{json, Value};
use worker::*;

pub const OP_GET: &str = "get";
pub const OP_PUT: &str = "put";
pub const OP_DELETE: &str = "delete";
pub const OP_LIST: &str = "list";
pub const OP_LOG: &str = "log";

/// Record keys (prefixes) exactly as embedded in the production wasm.
pub mod keys {
    pub const EXCHANGE_PREFIX: &str = "/data/r/";
    pub const CHOSEN_ID: &str = "chosen_id";
    pub const CHOSEN_TITLE: &str = "chosen_title";
    pub const STRIPE_SESSION_PREFIX: &str = "/r/";
    pub const STRIPE_SESSION_ID: &str = "stripe_session_id";
    pub const STOCK_KEYS: &str = "stock_keys";
    pub const PURCH_PREFIX: &str = "purch_";
    pub const PROBE_DEAD_PREFIX: &str = "probe_dead_";
    pub const HEARTBEAT: &str = "webhook_heartbeat";
    pub const WALLET_TX: &str = "CJ_WALLET_TX";
    pub const MAKEUP_EVENT: &str = "CJ_MAKEUP_EVENT";
    pub const WALLET_MIN_ALERT: &str = "CJ_WALLET_MIN_ALERT";
    pub const REVIEW_MARK: &str = "review_invite_mark";
    pub const CAPI_SECOND_SHOT: &str = "CAPI_SECOND_SHOT";
    pub const CATALOG: &str = "WEBHOOK_CATALOG";
}

pub struct Bridge {
    url: String,
    key: String,
}

impl Bridge {
    /// `BRIDGE_URL missing` / `PHASEC_BRIDGE_KEY missing` — exact error labels.
    pub fn from_env(env: &Env) -> Result<Bridge> {
        let url = crate::config::var(env, "BRIDGE_URL")
            .ok_or_else(|| Error::RustError("BRIDGE_URL missing".into()))?;
        let key = crate::config::secret(env, "PHASEC_BRIDGE_KEY")
            .ok_or_else(|| Error::RustError("PHASEC_BRIDGE_KEY missing".into()))?;
        Ok(Bridge { url, key })
    }

    async fn call(&self, body: Value) -> Result<Value> {
        let mut init = RequestInit::new();
        init.with_method(worker::Method::Post)
            .with_body(Some(wasm_bindgen::JsValue::from_str(&body.to_string())));
        let mut headers = Headers::new();
        let _ = headers.set("Content-Type", "application/json");
        let _ = headers.set("X-PhaseC-Key", &self.key);
        init.with_headers(headers);

        let req = Request::new_with_init(&self.url, &init)?;
        let mut resp = match worker::Fetch::Request(req).send().await {
            Ok(r) => r,
            Err(e) => return Err(Error::RustError(format!("bridge request failed: {e}"))),
        };
        match resp.json::<Value>().await {
            Ok(v) => Ok(v),
            Err(_) => Err(Error::RustError("bridge bad-json".into())),
        }
    }

    pub async fn get(&self, key: &str) -> Result<Option<Value>> {
        let v = self
            .call(json!({"op": OP_GET, "key": key}))
            .await
            .map_err(|e| Error::RustError(format!("bridge_context_failed: {e}")))?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(Error::RustError("bridge_context_failed".into()));
        }
        Ok(v.get("value").cloned().filter(|x| !x.is_null()))
    }

    pub async fn put(&self, key: &str, value: &Value) -> Result<()> {
        let v = self
            .call(json!({"op": OP_PUT, "key": key, "value": value}))
            .await
            .map_err(|e| Error::RustError(format!("bridge put failed: {e}")))?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(Error::RustError("bridge put rejected".into()));
        }
        Ok(())
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        let _ = self.call(json!({"op": OP_DELETE, "key": key})).await?;
        Ok(())
    }

    pub async fn list(&self, prefix: &str, limit: u32) -> Result<Vec<Value>> {
        let v = self
            .call(json!({"op": OP_LIST, "key": prefix, "limit": limit}))
            .await
            .map_err(|e| Error::RustError(format!("bridge list failed: {e}")))?;
        Ok(v.get("rows").and_then(Value::as_array).cloned().unwrap_or_default())
    }

    /// System event append — the `system_events` stream the admin UI reads.
    pub async fn log_event(
        &self,
        r#type: &str,
        severity: &str,
        summary: &str,
        detail: Value,
    ) -> Result<()> {
        let _ = self
            .call(json!({
                "op": OP_LOG,
                "key": "system_events",
                "value": {
                    "type": r#type,
                    "severity": severity,
                    "summary": summary,
                    "detail": detail,
                }
            }))
            .await?;
        Ok(())
    }

    pub async fn fetch_events(&self, limit: u32, r#type: Option<&str>) -> Result<Vec<Value>> {
        let v = self
            .call(json!({"op": OP_LIST, "key": "system_events", "limit": limit, "type": r#type}))
            .await
            .map_err(|e| Error::RustError(format!("Failed to fetch system events: {e}")))?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(Error::RustError("Failed to fetch system events".into()));
        }
        Ok(v.get("events").and_then(Value::as_array).cloned().unwrap_or_default())
    }

    /// Generic settings access — bridge returns `rows` of `{key, value}`.
    pub async fn settings_rows(&self) -> Result<Vec<Value>> {
        let v = self
            .call(json!({"op": OP_LIST, "key": "settings"}))
            .await
            .map_err(|_| Error::RustError("Failed to load settings".into()))?;
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(Error::RustError("Failed to load settings".into()));
        }
        Ok(v.get("rows").and_then(Value::as_array).cloned().unwrap_or_default())
    }
}

/// Exchange record helpers — `/data/r/{orderId}` + chosen_* sub-records.
pub fn exchange_record_key(order_id: i64) -> String {
    format!("{}{}", keys::EXCHANGE_PREFIX, order_id)
}

pub fn exchange_chosen_key(order_id: i64, field: &str) -> String {
    format!("{}{}/{}", keys::EXCHANGE_PREFIX, order_id, field)
}

/// Stripe session marker — `/r/{stripe_session_id}`.
pub fn stripe_session_key(session_id: &str) -> String {
    format!("{}{}", keys::STRIPE_SESSION_PREFIX, session_id)
}
