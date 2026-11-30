//! CJ logistics: freight calculation, track history, provider labels.
//! Provider names from the constant pool: `CJPacket Ordinary`,
//! `CJPacket Sensitive`, `YunExpress`, `4PX`.

use serde_json::{json, Value};
use worker::*;

/// Freight options — sorted by (price, delivery-days) like the production
/// `(f64, String)` sort. Endpoint: `/logistic/freightCalculate`.
pub async fn freight_calculate(env: &Env, vid: &str, quantity: u32, end_country: &str) -> Result<Vec<Value>> {
    let body = json!({
        "startCountryCode": "CN",
        "endCountryCode": end_country,
        "vids": [vid],
        "quantity": quantity,
    });
    let data = crate::cj_fetch::cj_post(env, crate::cj_fetch::CJ_BASE, "/logistic/freightCalculate", &body).await?;
    let mut options: Vec<Value> = data
        .get("data")
        .or_else(|| data.get("list"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    options.sort_by(|a, b| {
        let pa = a.get("logisticPrice").and_then(Value::as_f64).unwrap_or(f64::MAX);
        let pb = b.get("logisticPrice").and_then(Value::as_f64).unwrap_or(f64::MAX);
        pa.partial_cmp(&pb).unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(options)
}

/// Track history — `/logistic/getOrderTrackHistory?orderId=…`.
/// Returns the latest status + tracking numbers (`trackNumber(s)`).
pub async fn track_history(env: &Env, cj_order_id: &str) -> Result<Value> {
    crate::cj_fetch::cj_get(
        env,
        crate::cj_fetch::CJ_BASE,
        "/logistic/getOrderTrackHistory",
        &format!("orderId={cj_order_id}"),
    )
    .await
}

/// Latest carrier/tracking snapshot out of a track-history payload.
pub fn latest_track(history: &Value) -> Option<(String, String)> {
    let list = history
        .get("data")
        .or_else(|| history.get("list"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    list.iter().rev().find_map(|entry| {
        let track = entry
            .get("trackNumber")
            .or_else(|| entry.get("trackingNumber"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let carrier = entry
            .get("logisticName")
            .or_else(|| entry.get("carrier"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if track.is_empty() {
            None
        } else {
            Some((track, carrier))
        }
    })
}

/// Latest status string out of a track-history payload.
pub fn latest_status(history: &Value) -> String {
    let list = history
        .get("data")
        .or_else(|| history.get("list"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    list.last()
        .map(|entry| {
            entry
                .get("status")
                .or_else(|| entry.get("orderStatus"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        })
        .unwrap_or_default()
}

/// True when the CJ status string means the parcel is moving.
pub fn status_is_shipped(status: &str) -> bool {
    let s = status.to_ascii_lowercase();
    s.contains("shipped") || s.contains("in transit") || s.contains("tracking")
}

/// True when the parcel reached the customer.
pub fn status_is_delivered(status: &str) -> bool {
    let s = status.to_ascii_lowercase();
    s.contains("delivered") || s.contains("signed")
}
