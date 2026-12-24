//! PhaseC bridge client — the worker's only storage transport.
//!
//! Contract (2026-12-07 repair — aligned with the LIVE validator at
//! `https://laclarc.com/api/phasec-db`, `app/api/phasec-db/route.ts`):
//! every call is one JSON POST `{action, params}` authenticated with header
//! `X-PhaseC-Key: PHASEC_BRIDGE_KEY`. Generic record storage lives in the
//! `phasec_kv` D1 table (`kv_get/kv_put/kv_delete/kv_list`); semantic order
//! flows (heartbeat / reconcile / review / webhook_mutate / …) use the
//! dedicated actions the validator already implements.
//!
//! ⚠️ History: the previous `{op, key, value}` shape was a "documented
//! reconstruction" the real validator never implemented — every call died
//! with 400 `action required` (491/24h). This module is the single repair
//! point: all callers keep their signatures, only the wire format changed.
//!
//! Response contracts (validator-verbatim):
//!   kv_get            → {ok, value}                 value JSON-parsed | null
//!   kv_put            → {ok}                        value ≤ 32KB, key regex-guarded
//!   kv_delete         → {ok}
//!   kv_list           → {ok, rows:[{key, value}]}
//!   webhook_event     → {ok}                        type ^[A-Z0-9_]{1,64}$ (uppercased here)
//!   system_events     → {ok, rows:[…]}              admin panel contract (id/event_type/details/…)
//!   settings_get      → {ok, rows:[{key, value}]}   store_settings (show_reels · hidden_routes · hidden_sections)
//!   settings_put      → {ok, data:{r:{ok}}}         value ≤ 10KB, key [a-z0-9_]{1,64}
//!   webhook_heartbeat(_get) → {ok, r:{ok, last_at, last_type}}   (cj_webhook_heartbeat row id=1)
//!   webhook_find_order → {ok, r:{code:'ok', orderId, status, …}|{code:'not_found'}}
//!   webhook_mutate    → {ok, r:{ok, changed, code}} forward-only state machine
//!   capi_context      → {ok, r:{total_amount, customer_*, utm_*, click_id, items, …}|null}
//!   regular_cj_context → {ok, ctx:{code, order?}}   code 'ok' | 'bad_order' | 'order_not_found'
//!   reconcile_pick    → {ok, r:[{id, status, cj_order_number}]}
//!   review_invite_pick → {ok, r:[{id, order_number, customer_*, delivered_at, invited_at}]}
//!   review_invite_mark → {ok}                       (generates review_token, idempotent WHERE NULL)
//!   email_review_invite → {ok, sent, reason?}       (frontend sends the tokened invite email)
//!   booked            → {ok}                        orders.cj_order_number + EXCHANGE_SUCCESS
//!   exchange_defer    → {ok}                        EXCHANGE_DEFERRED audit

use serde_json::{json, Value};
use worker::*;

/// Record keys (prefixes) — KV namespace only; semantic order state lives in
/// the `orders` table now (heartbeat/review marks moved to dedicated actions).
pub mod keys {
    pub const EXCHANGE_PREFIX: &str = "/data/r/";
    pub const CHOSEN_ID: &str = "chosen_id";
    pub const CHOSEN_TITLE: &str = "chosen_title";
    pub const STRIPE_SESSION_PREFIX: &str = "/r/";
    pub const STRIPE_SESSION_ID: &str = "stripe_session_id";
    pub const STOCK_KEYS: &str = "stock_keys";
    pub const PURCH_PREFIX: &str = "purch_";
    pub const PROBE_DEAD_PREFIX: &str = "probe_dead_";
    pub const WALLET_TX: &str = "CJ_WALLET_TX";
    pub const MAKEUP_EVENT: &str = "CJ_MAKEUP_EVENT";
    pub const WALLET_MIN_ALERT: &str = "CJ_WALLET_MIN_ALERT";
    /// إيميل التمويل مرة وحدة لكل طلب (prefix + order_id)
    pub const FUNDING_ALERT: &str = "CJ_FUNDING_ALERT";
    pub const CAPI_SECOND_SHOT: &str = "CAPI_SECOND_SHOT";
    pub const CATALOG: &str = "WEBHOOK_CATALOG";
    pub const CF_ALERT: &str = "CF_ALERT";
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

    /// One JSON POST `{action, params}` → parsed JSON body (any status).
    async fn call_action(&self, action: &str, params: Value) -> Result<Value> {
        let body = json!({ "action": action, "params": params });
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

    fn ok_flag(v: &Value) -> bool {
        v.get("ok").and_then(Value::as_bool) == Some(true)
    }

    fn rows_of(v: &Value, field: &str) -> Vec<Value> {
        v.get(field).and_then(Value::as_array).cloned().unwrap_or_default()
    }

    // ── generic record storage (phasec_kv) ──────────────────────────────────

    pub async fn get(&self, key: &str) -> Result<Option<Value>> {
        let v = self
            .call_action("kv_get", json!({ "key": key }))
            .await
            .map_err(|e| Error::RustError(format!("bridge_context_failed: {e}")))?;
        if !Self::ok_flag(&v) {
            return Err(Error::RustError("bridge_context_failed".into()));
        }
        Ok(v.get("value").cloned().filter(|x| !x.is_null()))
    }

    pub async fn put(&self, key: &str, value: &Value) -> Result<()> {
        // Admin settings writes land in store_settings (the D1 table the
        // frontend admin panel reads) — never in the KV namespace.
        if let Some(setting_key) = key.strip_prefix("settings/") {
            let inner = value.get("value").cloned().unwrap_or(Value::Null).to_string();
            let v = self
                .call_action("settings_put", json!({ "key": setting_key, "value": inner }))
                .await
                .map_err(|e| Error::RustError(format!("bridge put failed: {e}")))?;
            if !Self::ok_flag(&v) {
                return Err(Error::RustError("bridge put rejected".into()));
            }
            return Ok(());
        }
        let v = self
            .call_action("kv_put", json!({ "key": key, "value": value }))
            .await
            .map_err(|e| Error::RustError(format!("bridge put failed: {e}")))?;
        if !Self::ok_flag(&v) {
            return Err(Error::RustError("bridge put rejected".into()));
        }
        Ok(())
    }

    pub async fn delete(&self, key: &str) -> Result<()> {
        let _ = self.call_action("kv_delete", json!({ "key": key })).await?;
        Ok(())
    }

    pub async fn list(&self, prefix: &str, limit: u32) -> Result<Vec<Value>> {
        let v = self
            .call_action("kv_list", json!({ "key": prefix, "limit": limit }))
            .await
            .map_err(|e| Error::RustError(format!("bridge list failed: {e}")))?;
        Ok(Self::rows_of(&v, "rows"))
    }

    // ── system event stream ─────────────────────────────────────────────────

    /// Fire-and-forget event append → `system_events` (the admin panel reads
    /// the same table). Types are uppercased to satisfy the validator's
    /// `^[A-Z0-9_]{1,64}$` guard (e.g. `track_replace` → `TRACK_REPLACE`).
    pub async fn log_event(
        &self,
        r#type: &str,
        severity: &str,
        summary: &str,
        detail: Value,
    ) -> Result<()> {
        let mut details = match detail {
            Value::Object(map) => map,
            other => serde_json::Map::from_iter([("detail".to_string(), other)]),
        };
        details.insert("summary".to_string(), json!(summary));
        let _ = self
            .call_action(
                "webhook_event",
                json!({
                    "type": r#type.to_ascii_uppercase(),
                    "severity": severity,
                    "details": Value::Object(details),
                }),
            )
            .await?;
        Ok(())
    }

    /// Admin event feed — same row shape the frontend admin panel uses
    /// (`{id, event_type, order_id, details, severity, created_at}`).
    pub async fn fetch_events(&self, limit: u32, r#type: Option<&str>) -> Result<Vec<Value>> {
        let v = self
            .call_action("system_events", json!({ "limit": limit, "type": r#type }))
            .await
            .map_err(|e| Error::RustError(format!("Failed to fetch system events: {e}")))?;
        if !Self::ok_flag(&v) {
            return Err(Error::RustError("Failed to fetch system events".into()));
        }
        Ok(Self::rows_of(&v, "rows"))
    }

    // ── settings (store_settings) ───────────────────────────────────────────

    pub async fn settings_rows(&self) -> Result<Vec<Value>> {
        let v = self
            .call_action("settings_get", json!({}))
            .await
            .map_err(|_| Error::RustError("Failed to load settings".into()))?;
        if !Self::ok_flag(&v) {
            return Err(Error::RustError("Failed to load settings".into()));
        }
        Ok(Self::rows_of(&v, "rows"))
    }

    // ── Phase E semantic machine (orders table) ─────────────────────────────

    /// cj_webhook_heartbeat row health — `true` when a heartbeat exists.
    pub async fn heartbeat_get(&self) -> Result<bool> {
        let v = self.call_action("webhook_heartbeat_get", json!({})).await?;
        Ok(v.get("r").and_then(|r| r.get("ok")).and_then(Value::as_bool).unwrap_or(false))
    }

    /// Pulse the heartbeat row (id=1 upsert) — called by the webhook entry.
    pub async fn heartbeat_put(&self, last_type: &str) -> Result<()> {
        let _ = self
            .call_action("webhook_heartbeat", json!({ "type": last_type }))
            .await?;
        Ok(())
    }

    /// Find the local order for a webhook: by STORE-n id, cj id, or tracking.
    /// Returns the validator's `r` object (`code:'ok'` + order fields).
    pub async fn find_order(&self, order_id: Option<i64>, cj_id: &str, track: &str) -> Result<Value> {
        let v = self
            .call_action(
                "webhook_find_order",
                json!({ "orderId": order_id, "cjId": cj_id, "track": track }),
            )
            .await?;
        Ok(v.get("r").cloned().unwrap_or(Value::Null))
    }

    /// Forward-only order mutation — `paid` | `tracking` | `advance`.
    /// Returns the validator's `r` object (`{ok, changed, code}`).
    pub async fn mutate_order(
        &self,
        order_id: i64,
        action: &str,
        track: &str,
        cj_id: &str,
        status: &str,
    ) -> Result<Value> {
        let v = self
            .call_action(
                "webhook_mutate",
                json!({
                    "orderId": order_id,
                    "action": action,
                    "track": track,
                    "cjId": cj_id,
                    "status": status,
                }),
            )
            .await?;
        Ok(v.get("r").cloned().unwrap_or(Value::Null))
    }

    /// Track-replacement mutation — passes `force: true` so the validator may
    /// overwrite an existing tracking number. The caller MUST have verified
    /// the new track against CJ history (or explicitly warned UNVERIFIED)
    /// before calling — same contract the old `track_replace` flow enforced.
    pub async fn mutate_order_force(
        &self,
        order_id: i64,
        action: &str,
        track: &str,
        cj_id: &str,
        status: &str,
    ) -> Result<Value> {
        let v = self
            .call_action(
                "webhook_mutate",
                json!({
                    "orderId": order_id,
                    "action": action,
                    "track": track,
                    "cjId": cj_id,
                    "status": status,
                    "force": true,
                }),
            )
            .await?;
        Ok(v.get("r").cloned().unwrap_or(Value::Null))
    }

    /// CAPI/PII context (no secrets) — `None` when the order is missing.
    pub async fn capi_ctx(&self, order_id: i64) -> Result<Option<Value>> {
        let v = self.call_action("capi_context", json!({ "orderId": order_id })).await?;
        Ok(v.get("r").cloned().filter(|x| !x.is_null()))
    }

    /// Full order context for booking — `None` on bad/missing order.
    pub async fn regular_ctx(&self, order_id: i64) -> Result<Option<Value>> {
        let v = self.call_action("regular_cj_context", json!({ "orderId": order_id })).await?;
        let ctx = v.get("ctx").cloned().unwrap_or(Value::Null);
        if ctx.get("code").and_then(Value::as_str) == Some("ok") {
            Ok(ctx.get("order").cloned().filter(|x| !x.is_null()))
        } else {
            Ok(None)
        }
    }

    /// Cron safety net — paid orders with a CJ number but no tracking.
    pub async fn reconcile_pick(&self) -> Result<Vec<Value>> {
        let v = self.call_action("reconcile_pick", json!({})).await?;
        Ok(Self::rows_of(&v, "r"))
    }

    /// Review invite candidates (delivered, never invited).
    pub async fn review_pick(&self) -> Result<Vec<Value>> {
        let v = self.call_action("review_invite_pick", json!({})).await?;
        Ok(Self::rows_of(&v, "r"))
    }

    /// Mark the order invited + mint review_token (idempotent).
    pub async fn review_mark(&self, order_id: i64) -> Result<()> {
        let _ = self
            .call_action("review_invite_mark", json!({ "orderId": order_id }))
            .await?;
        Ok(())
    }

    /// Frontend-sent invite email (tokened `/review/{id}?t=` URL).
    /// Returns `(sent, reason)`.
    pub async fn email_review(&self, order_id: i64) -> Result<(bool, String)> {
        let v = self
            .call_action("email_review_invite", json!({ "orderId": order_id }))
            .await?;
        let sent = v.get("sent").and_then(Value::as_bool).unwrap_or(false);
        let reason = v.get("reason").and_then(Value::as_str).unwrap_or("").to_string();
        Ok((sent, reason))
    }

    /// Record a booked REGULAR order (cj_order_number + paid→processing) —
    /// the counterpart of `booked` (exchange) for the /api/orders/fulfill path.
    pub async fn regular_booked(&self, order_id: i64, number: &str) -> Result<()> {
        let _ = self
            .call_action("regular_booked", json!({ "orderId": order_id, "number": number }))
            .await?;
        Ok(())
    }

    /// REGULAR_DEFERRED audit row for a booking that hit a gate (24h retry
    /// cooldown is enforced by the frontend `fulfill_pick` action).
    pub async fn regular_defer(&self, order_id: i64, reason: &str) -> Result<()> {
        let _ = self
            .call_action("regular_defer", json!({ "orderId": order_id, "reason": reason }))
            .await?;
        Ok(())
    }

    /// Cron safety net pick — paid orders with no CJ number, no exchange
    /// token, older than 10 minutes, no REGULAR_DEFERRED in the last 24h.
    pub async fn fulfill_pick(&self) -> Result<Vec<Value>> {
        let v = self.call_action("fulfill_pick", json!({})).await?;
        Ok(Self::rows_of(&v, "r"))
    }

    /// JIT funding resume pick — paid orders paused on cj_insufficient_balance
    /// (defer older than 2 min, within the 72h window). Called only when the
    /// wallet balance probe says money arrived.
    pub async fn funding_pick(&self) -> Result<Vec<Value>> {
        let v = self.call_action("funding_pick", json!({})).await?;
        Ok(Self::rows_of(&v, "r"))
    }

    /// Record a booked CJ order on the orders row (cj_order_number +
    /// EXCHANGE_SUCCESS) — used by the exchange booking path.
    pub async fn booked(&self, order_id: i64, cj_number: &str, chosen_id: &str, chosen_title: &str) -> Result<()> {
        let _ = self
            .call_action(
                "booked",
                json!({
                    "orderId": order_id,
                    "cjNumber": cj_number,
                    "chosenId": chosen_id,
                    "chosenTitle": chosen_title,
                }),
            )
            .await?;
        Ok(())
    }

    /// EXCHANGE_DEFERRED audit row for a booking that hit a gate.
    pub async fn exchange_defer(
        &self,
        order_id: i64,
        chosen_id: &str,
        chosen_title: &str,
        reason: &str,
        detail: Value,
    ) -> Result<()> {
        let _ = self
            .call_action(
                "exchange_defer",
                json!({
                    "orderId": order_id,
                    "chosenId": chosen_id,
                    "chosenTitle": chosen_title,
                    "reason": reason,
                    "detail": detail,
                }),
            )
            .await?;
        Ok(())
    }

    // ── eBay publishing (2026-12-25) — catalog → CJ publishSync pipeline ─────

    /// Top-seller catalog rows still unpublishable-to-eBay (published or
    /// attempted-within-7-days excluded on the validator side). Rows carry
    /// truncated `description/images/variants` JSON — enough to build one
    /// publishSync call, small enough for the bridge payload.
    pub async fn ebay_candidates(&self, limit: u32, min_price: f64, max_price: f64) -> Result<Vec<Value>> {
        let v = self
            .call_action(
                "ebay_candidates",
                json!({
                    "limit": limit,
                    "minPrice": min_price,
                    "maxPrice": max_price,
                }),
            )
            .await
            .map_err(|e| Error::RustError(format!("ebay_candidates failed: {e}")))?;
        if !Self::ok_flag(&v) {
            return Err(Error::RustError("ebay_candidates rejected".into()));
        }
        Ok(Self::rows_of(&v, "rows"))
    }

    /// Record one publish attempt (`published` requires the platform URL,
    /// `failed` carries the CJ error text — truncated by the validator).
    pub async fn ebay_result(
        &self,
        product_id: i64,
        cj_pid: &str,
        title: &str,
        price: f64,
        url: &str,
        status: &str,
        error: &str,
    ) -> Result<()> {
        let v = self
            .call_action(
                "ebay_result",
                json!({
                    "productId": product_id,
                    "cjProductId": cj_pid,
                    "title": title,
                    "price": price,
                    "url": url,
                    "status": status,
                    "error": error,
                }),
            )
            .await
            .map_err(|e| Error::RustError(format!("ebay_result failed: {e}")))?;
        if !Self::ok_flag(&v) {
            return Err(Error::RustError("ebay_result rejected".into()));
        }
        Ok(())
    }
}

/// Exchange record keys — `/data/r/{orderId}` + chosen_* sub-records (KV).
pub fn exchange_record_key(order_id: i64) -> String {
    format!("{}{}", keys::EXCHANGE_PREFIX, order_id)
}

pub fn exchange_chosen_key(order_id: i64, field: &str) -> String {
    format!("{}{}/{}", keys::EXCHANGE_PREFIX, order_id, field)
}
