//! CJ order probe — is a claimed order really alive at the supplier?
//! States from the constant pool: `alive` / `dead` / `ambiguous`,
//! duplicate marker `dup-alive`, disposal marker `burn`.

use serde_json::{json, Value};
use worker::*;

/// Probe result for one CJ order number.
pub enum Probe {
    Alive,
    Dead,
    Ambiguous { detail: Value },
    ProbeFailed(String),
}

/// `GET /shopping/order/getOrderDetail?orderId=…` — the probe target.
pub async fn order_detail(env: &Env, cj_order: &str) -> Result<Value> {
    crate::cj_fetch::cj_get(
        env,
        crate::cj_fetch::CJ_BASE,
        "/shopping/order/getOrderDetail",
        &format!("orderId={}", crate::cj_variant_stock::urlencoding_lite(cj_order)),
    )
    .await
}

/// Probe an order: alive when CJ knows it and it is not in a terminal trash
/// state (`TRASH` / `CANCELLED` / `CLOSED`).
pub async fn probe(env: &Env, cj_order: &str) -> Probe {
    match order_detail(env, cj_order).await {
        Ok(data) => {
            let status = data
                .get("orderStatus")
                .or_else(|| data.get("status"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_uppercase();
            if status.contains("TRASH") || status.contains("CANCEL") || status.contains("CLOSED") {
                Probe::Dead
            } else if status.is_empty() {
                Probe::Ambiguous { detail: json!({ "cj_order": cj_order, "payload": data }) }
            } else {
                Probe::Alive
            }
        }
        Err(e) => Probe::ProbeFailed(e.to_string()),
    }
}

/// Anti-spoof probe for webhook payloads: the claimed order must exist at CJ
/// and must not collide with an already-claimed duplicate (`dup-alive`).
pub async fn probe_target(env: &Env, bridge: &crate::bridge::Bridge, cj_order: &str) -> Result<bool> {
    match probe(env, cj_order).await {
        Probe::Alive => {
            let dead_key = format!("{}{}", crate::bridge::keys::PROBE_DEAD_PREFIX, cj_order);
            if bridge.get(&dead_key).await.ok().flatten().is_some() {
                // Previously declared dead — a live answer now is a duplicate resurrection.
                return Ok(false);
            }
            Ok(true)
        }
        Probe::Dead => {
            let _ = bridge
                .put(
                    &format!("{}{}", crate::bridge::keys::PROBE_DEAD_PREFIX, cj_order),
                    &json!({ "at": crate::config::now_secs() as u64 }),
                )
                .await;
            Ok(false)
        }
        Probe::Ambiguous { detail } => {
            crate::events::warn(
                env,
                crate::events::types::CONTEXT_INVALID,
                "duplicate_unverifiable",
                detail,
            )
            .await;
            Ok(false)
        }
        Probe::ProbeFailed(e) => Err(Error::RustError(e)),
    }
}

/// Dispose of a burned/duplicate record.
pub async fn burn(bridge: &crate::bridge::Bridge, cj_order: &str) {
    let _ = bridge
        .put(
            &format!("{}{}", crate::bridge::keys::PROBE_DEAD_PREFIX, cj_order),
            &serde_json::json!({ "burn": true, "at": crate::config::now_secs() as u64 }),
        )
        .await;
}
