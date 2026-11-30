//! CJ order-number walking.
//!
//! Parent orders are minted as `STORE-{n}` with line items `item-{n}-{k}`
//! (constant pool: `STORE-`, `item-`, `-0`). When CJ rejects a create because
//! the number already exists, the walker bumps `n` a bounded number of times
//! (`bumps` / `number_walk_cap`) before giving up.

pub const STORE_PREFIX: &str = "STORE-";
pub const ITEM_PREFIX: &str = "item-";
pub const ITEM_SUFFIX: &str = "-0";

/// Hard cap — never walk more than this many bumps.
pub const NUMBER_WALK_CAP: u32 = 50;

pub fn parent_order_number(n: i64) -> String {
    format!("{STORE_PREFIX}{n}")
}

pub fn line_item_id(n: i64) -> String {
    format!("{ITEM_PREFIX}{n}{ITEM_SUFFIX}")
}

/// Candidate number sequence: `n, n+1, …` capped at `NUMBER_WALK_CAP` bumps.
pub fn walk(n: i64) -> impl Iterator<Item = i64> {
    (0..=NUMBER_WALK_CAP).map(move |bump| n + bump as i64)
}

/// How many bumps were already burned for this base number (bridge-recorded).
pub async fn burned_bumps(bridge: &crate::bridge::Bridge, n: i64) -> u32 {
    bridge
        .get(&format!("purch_{n}"))
        .await
        .ok()
        .flatten()
        .and_then(|v| v.get("bumps").and_then(serde_json::Value::as_u64))
        .map(|b| b.min(NUMBER_WALK_CAP as u64) as u32)
        .unwrap_or(0)
}

/// Record a bump after a failed create.
pub async fn record_bump(bridge: &crate::bridge::Bridge, n: i64, bumps: u32, last_error: &str) {
    let _ = bridge
        .put(
            &format!("purch_{n}"),
            &serde_json::json!({ "bumps": bumps, "lastError": last_error, "at": crate::config::now_secs() as u64 }),
        )
        .await;
}

/// Extract the numeric part from a `STORE-…` reference.
pub fn extract_store_number(reference: &str) -> Option<i64> {
    reference
        .strip_prefix(STORE_PREFIX)
        .and_then(|rest| rest.split(['-', '/']).next())
        .and_then(|num| num.parse::<i64>().ok())
}
