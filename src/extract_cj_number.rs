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

#[cfg(test)]
mod tests {
    use super::*;

    // identity: the parent number and its line item always name the same order n —
    // a mismatch here books CJ orders that the bridge can never match back.
    #[test]
    fn parent_and_line_item_share_the_same_n() {
        for n in [1i64, 7, 100, 97016, i64::MAX] {
            let parent = parent_order_number(n);
            assert!(parent.starts_with(STORE_PREFIX));
            assert_eq!(extract_store_number(&parent), Some(n), "round-trip broke for {n}");
            assert_eq!(line_item_id(n), format!("item-{n}-0"));
            assert!(line_item_id(n).contains(&parent[STORE_PREFIX.len()..]));
        }
    }

    // extract_store_number — the prefix is required; the first numeric segment wins.
    #[test]
    fn extract_accepts_known_reference_shapes() {
        assert_eq!(extract_store_number("STORE-42"), Some(42));
        assert_eq!(extract_store_number("STORE-42-0"), Some(42));
        assert_eq!(extract_store_number("STORE-42/7"), Some(42));
        assert_eq!(extract_store_number("STORE-0"), Some(0));
        // not a STORE reference or not a number → None, never panic
        assert_eq!(extract_store_number(""), None);
        assert_eq!(extract_store_number("ORDER-42"), None);
        assert_eq!(extract_store_number("STORE-abc"), None);
        assert_eq!(extract_store_number("STORE--5"), None);
        assert_eq!(extract_store_number("store-42"), None); // prefix is case-sensitive
    }

    // walk — the candidate sequence is n..=n+CAP inclusive, so a walk always
    // terminates after at most CAP+1 CJ attempts (model: walk-always-terminates).
    #[test]
    fn walk_is_bounded_and_ordered() {
        let seq: Vec<i64> = walk(100).collect();
        assert_eq!(seq.len(), (NUMBER_WALK_CAP as usize) + 1);
        assert_eq!(seq[0], 100);
        assert_eq!(seq[NUMBER_WALK_CAP as usize], 100 + NUMBER_WALK_CAP as i64);
        assert!(seq.windows(2).all(|w| w[1] == w[0] + 1));
        // negative bases are not produced by callers (order ids are positive) but the
        // sequence shape must still hold — same bounded contract
        let neg: Vec<i64> = walk(-3).collect();
        assert_eq!(neg[0], -3);
        assert_eq!(neg.len(), (NUMBER_WALK_CAP as usize) + 1);
    }

    // burned_bumps caps at NUMBER_WALK_CAP — a corrupted bridge record cannot
    // extend the walk past the hard cap. (async + bridge; shape pinned here.)
    #[test]
    fn walk_cap_is_fifty() {
        assert_eq!(NUMBER_WALK_CAP, 50);
    }
}
