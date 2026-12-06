//! Heartbeat — the `*/15` cron's first half.
//!
//! Reads the `cj_webhook_heartbeat` row (id=1) via the semantic
//! `webhook_heartbeat_get` action and records the health outcome.
//! "ok" is the healthy marker; anything else (or a transport error) raises
//! a warning event. The row is pulsed by both webhook receivers
//! (rpc `/api/cj-webhook` entry + frontend `/api/webhooks/cj` heartbeat).

use serde_json::json;
use worker::*;

pub async fn run(env: Env) {
    let bridge = match crate::bridge::Bridge::from_env(&env) {
        Ok(b) => b,
        Err(e) => {
            crate::events::warn(&env, crate::events::types::WEBHOOK_HEARTBEAT, &e.to_string(), json!({ "phase": "bridge" })).await;
            return;
        }
    };

    match bridge.heartbeat_get().await {
        Ok(true) => {
            crate::events::info(&env, crate::events::types::WEBHOOK_HEARTBEAT_GET, "ok", json!({ "cron": "*/15" })).await;
        }
        Ok(false) => {
            crate::events::warn(&env, crate::events::types::WEBHOOK_HEARTBEAT, "Failed to fetch heartbeat: missing", json!({ "cron": "*/15" })).await;
        }
        Err(e) => {
            crate::events::warn(&env, crate::events::types::WEBHOOK_HEARTBEAT, &format!("Failed to fetch heartbeat: {e}"), json!({})).await;
        }
    }
}
