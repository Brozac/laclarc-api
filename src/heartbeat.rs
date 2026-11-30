//! Heartbeat — the `*/15` cron's first half.
//!
//! Pings the bridge and records the health outcome (`webhook_heartbeat_get` /
//! `webhook_heartbeat`, `Failed to fetch heartbeat`). "ok" is the healthy
//! marker; anything else (or a transport error) raises a warning event.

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

    match bridge.get(crate::bridge::keys::HEARTBEAT).await {
        Ok(value) => {
            let state = value
                .as_ref()
                .and_then(|v| v.get("state"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("ok")
                .to_string();
            if state == "ok" {
                crate::events::info(&env, crate::events::types::WEBHOOK_HEARTBEAT_GET, "ok", json!({ "cron": "*/15" })).await;
            } else {
                crate::events::warn(&env, crate::events::types::WEBHOOK_HEARTBEAT, &format!("Failed to fetch heartbeat: {state}"), json!({ "state": state })).await;
            }
        }
        Err(e) => {
            crate::events::warn(&env, crate::events::types::WEBHOOK_HEARTBEAT, &format!("Failed to fetch heartbeat: {e}"), json!({})).await;
        }
    }
}
