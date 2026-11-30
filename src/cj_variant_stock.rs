//! CJ variant stock gate — `CJ_STOCK_GATE`: does the supplier actually have
//! the item? Endpoints: `/product/stock/getInventoryByPid?pid=…` and
//! `/data/variantInventories?countryCode=…&vids=…`.

use serde_json::{json, Value};
use worker::*;

pub enum StockState {
    /// Supplier has everything requested.
    Alive { total: u32 },
    /// Supplier definitively lacks stock.
    OutOfStock,
    /// Mixed answers across warehouses — treat as unavailable but flagged.
    Ambiguous { detail: Value },
    /// The probe itself failed (network / auth) — caller decides.
    ProbeFailed(String),
}

/// Inventory snapshot for one product — `inventory`, `cjInventory`,
/// `factoryInventory`, `totalInventory` fields per variant.
pub async fn variant_inventories(env: &Env, vids: &[String], country: &str) -> Result<Value> {
    if vids.is_empty() {
        return Ok(Value::Null);
    }
    let query = format!(
        "vids={}&countryCode={}",
        vids.join(","),
        urlencoding_lite(country)
    );
    crate::cj_fetch::cj_get(env, crate::cj_fetch::CJ_BASE, "/data/variantInventories", &query).await
}

/// Whole-product stock by pid.
pub async fn inventory_by_pid(env: &Env, pid: &str) -> Result<Value> {
    crate::cj_fetch::cj_get(
        env,
        crate::cj_fetch::CJ_BASE,
        "/product/stock/getInventoryByPid",
        &format!("pid={}", urlencoding_lite(pid)),
    )
    .await
}

/// Sum CJ + factory inventory for one vid (`need` units are required).
pub async fn gate(env: &Env, vid: &str, need: u32, country: &str) -> StockState {
    match variant_inventories(env, &[vid.to_string()], country).await {
        Ok(data) => {
            let rows: Vec<Value> = if data.is_array() {
                data.as_array().cloned().unwrap_or_default()
            } else {
                data.get("data")
                    .or_else(|| data.get("list"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            };
            let row = rows
                .iter()
                .find(|r| r.get("vid").and_then(Value::as_str) == Some(vid));
            let Some(row) = row else {
                return StockState::Ambiguous { detail: json!({ "vid": vid, "rows": rows.len() }) };
            };
            let cj = row.get("cjInventory").and_then(Value::as_u64).unwrap_or(0) as u32;
            let factory = row.get("factoryInventory").and_then(Value::as_u64).unwrap_or(0) as u32;
            let total = row
                .get("totalInventory")
                .and_then(Value::as_u64)
                .map(|t| t as u32)
                .unwrap_or(cj.saturating_add(factory));
            if total >= need {
                StockState::Alive { total }
            } else {
                StockState::OutOfStock
            }
        }
        Err(e) => StockState::ProbeFailed(e.to_string()),
    }
}

/// Minimal percent-encoding for query values (percent-encoding-2.3.2 parity).
pub fn urlencoding_lite(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Variant catalogue page — `/data/pageData/content` (`pageNum`, fields:
/// kpid / vid / variantSellPrice / productName / productImage).
pub async fn product_variants_page(env: &Env, kpid: &str, page: u32) -> Result<Vec<Value>> {
    let query = format!("kpid={}&pageNum={page}", urlencoding_lite(kpid));
    let data = crate::cj_fetch::cj_get(env, crate::cj_fetch::CJ_BASE, "/data/pageData/content", &query).await?;
    Ok(data
        .get("data")
        .or_else(|| data.get("content"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}
