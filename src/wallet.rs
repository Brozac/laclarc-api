//! CJ wallet / makeup-bill notifications — owner-facing emails plus the
//! transaction-type map and the minimum-balance alert.

use serde_json::{json, Value};
use worker::Env;

/// CJ wallet transaction types — verbatim map of the production module.
pub fn tx_label(kind: u64) -> &'static str {
    match kind {
        1 => "Top-up",
        2 => "Order payment",
        3 => "Withdrawal",
        4 => "Order refund",
        5 => "Sold-out refund",
        7 => "Benefit",
        8 => "Balance deduction",
        9 => "Order payment/affiliate",
        17 => "Gift card top-up",
        21 => "Deposit payment",
        22 => "Deposit refund",
        23 => "System refund",
        26 => "CJ membership",
        30 => "Shipping cost payment",
        31 => "Paid sourcing",
        32 => "Customization payment",
        33 => "Freight payment",
        34 => "Paid services",
        35 => "AI credits top-up",
        36 => "Credit loan",
        37 => "Store sale",
        _ => "CJ wallet transaction",
    }
}

pub fn money(v: f64) -> String {
    if (v - v.round()).abs() < 0.005 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.2}")
    }
}

/// subject: `[Laclarc] CJ Wallet {label}: ${amount} ({note})`
pub fn wallet_subject(label: &str, amount: f64, note: &str) -> String {
    format!("[Laclarc] CJ Wallet {label}: ${} ({note})", money(amount))
}

pub fn wallet_html(label: &str, amount: f64, note: &str, tx_id: &str, balance_after: f64) -> String {
    format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2>{label}</h2>\
<p><strong>Amount:</strong> ${} &nbsp; <strong>Balance after:</strong> ${}</p>\
<p><strong>Reference:</strong> <b>{}</b></p>\
<p><strong>Note:</strong> {}</p>\
<p>MyCJ Finance.</p></div>",
        money(amount),
        money(balance_after),
        crate::email::escape(tx_id),
        crate::email::escape(note)
    )
}

/// subject: `CJ Makeup Bill VERIFIED ${amount} for {desc}` (also PAID / CANCELED)
pub fn makeup_subject(state: &str, amount: f64, desc: &str) -> String {
    format!("CJ Makeup Bill {state} ${} for {desc}", money(amount))
}

/// `CJ Postage Makeup Bill` — owner email for a supplier postage bill.
pub fn makeup_html(
    state: &str,
    original_order: &str,
    cj_order: &str,
    amount: f64,
    reason: &str,
    supplier_ref: &str,
) -> String {
    format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2>CJ Postage Makeup Bill</h2>\
<p><strong>State:</strong> {state} — flagged by the CJ API (P0-27).</p>\
<p><strong>Original Order:</strong> {}</p>\
<p><strong>CJ Order:</strong> {}</p>\
<p><strong>Amount:</strong> ${}</p>\
<p><strong>Reason:</strong> {}</p>\
{}Your supplier reference: <strong>{}</strong></p>\
<p>Handle it from the CJ Dashboard.</p></div>",
        crate::email::escape(original_order),
        crate::email::escape(cj_order),
        money(amount),
        crate::email::escape(reason),
        crate::email::info_box(""),
        crate::email::escape(supplier_ref)
    )
}

/// Wallet minimum-balance alert — `[Laclarc] CJ Wallet low: ${balance}`.
pub async fn maybe_min_alert(env: &Env, bridge: &crate::bridge::Bridge, balance: f64, min: f64) {
    if balance >= min {
        return;
    }
    // Only alert once until the balance recovers (record cleared on recovery).
    if bridge.get(crate::bridge::keys::WALLET_MIN_ALERT).await.ok().flatten().is_some() {
        return;
    }
    let _ = bridge
        .put(crate::bridge::keys::WALLET_MIN_ALERT, &json!({ "at": crate::config::now_secs() as u64, "balance": balance }))
        .await;
    crate::events::critical(
        env,
        crate::events::types::CJ_WALLET_MIN_ALERT,
        &format!("CJ wallet balance ${} is under the ${} floor", money(balance), money(min)),
        json!({ "balance": balance, "min": min }),
    )
    .await;
    let subject = format!("[Laclarc] CJ Wallet low: ${}", money(balance));
    let html = format!(
        "<div style=\"font-family:Arial,sans-serif;max-width:520px;margin:0 auto;padding:20px;\">\
<h2>CJ wallet is under its floor</h2>\
<p><strong>Balance:</strong> ${}</p>\
<p>Top up your MyCJ Finance wallet to keep fulfilment running.</p></div>",
        money(balance)
    );
    let _ = crate::email::notify_admin(env, &subject, &html).await;
}

/// Record a wallet transaction on the bridge (`CJ_WALLET_TX`) and email the owner.
pub async fn record_tx(
    env: &Env,
    bridge: &crate::bridge::Bridge,
    kind: u64,
    amount: f64,
    balance_after: f64,
    tx_id: &str,
    note: &str,
) {
    let label = tx_label(kind);
    let payload = json!({
        "type": kind,
        "typeLabel": label,
        "amount": amount,
        "balanceAfter": balance_after,
        "id": tx_id,
        "note": note,
        "at": crate::config::now_secs() as u64,
    });
    let _ = bridge
        .put(&format!("{}/{}", crate::bridge::keys::WALLET_TX, tx_id), &payload)
        .await;
    crate::events::info(
        env,
        crate::events::types::CJ_WALLET_TX,
        &format!("{label}: ${} ({note})", money(amount)),
        payload,
    )
    .await;
    let subject = wallet_subject(label, amount, note);
    let html = wallet_html(label, amount, note, tx_id, balance_after);
    let _ = crate::email::notify_admin(env, &subject, &html).await;
}
