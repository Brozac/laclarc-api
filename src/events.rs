//! System-events taxonomy — every label is a verbatim string from the
//! production constant pool. Severities: info / warning / low / critical.

use serde_json::{json, Value};
use worker::Env;

pub const SEV_INFO: &str = "info";
pub const SEV_WARNING: &str = "warning";
pub const SEV_LOW: &str = "low";
pub const SEV_CRITICAL: &str = "critical";

pub mod types {
    // exchange flow
    pub const EXCHANGE_OPTIONS: &str = "exchange_options";
    pub const EXCHANGE_PICK: &str = "exchange_pick";
    pub const EXCHANGE_DEFER: &str = "exchange_defer";
    pub const EXCHANGE_FAIL: &str = "EXCHANGE_FAIL";
    // booking / CJ
    pub const REGULAR_CJ_CONTEXT: &str = "regular_cj_context";
    pub const REGULAR_DEFER: &str = "regular_defer";
    pub const REGULAR_BOOKED: &str = "regular_booked";
    pub const REGULAR_BOOK_FAILED: &str = "REGULAR_BOOK_FAILED";
    pub const BOOKING_DEFERRED_PHASEC: &str = "booking_deferred_phasec";
    pub const CJ_CONTEXT: &str = "cj_context";
    pub const CJ_ORDER_SHIPPED: &str = "CJ_ORDER_SHIPPED";
    pub const CJ_ORDER_MANUAL: &str = "CJ_ORDER_MANUAL";
    pub const CJ_ORDER_RESCUED: &str = "CJ_ORDER_RESCUED";
    pub const CJ_TRACK_REPLACED: &str = "CJ_TRACK_REPLACED";
    pub const CJ_MAKEUP_EVENT: &str = "CJ_MAKEUP_EVENT";
    pub const CJ_WALLET_TX: &str = "CJ_WALLET_TX";
    pub const CJ_WALLET_MIN_ALERT: &str = "CJ_WALLET_MIN_ALERT";
    /// CJ wallet فارغ/ما كافيش — الحجز موقف على التمويل (JIT) · resume أوتوماتيكي
    pub const CJ_FUNDING_NEEDED: &str = "CJ_FUNDING_NEEDED";
    pub const CJ_STOCK_GATE: &str = "CJ_STOCK_GATE";
    // gates & probes
    pub const PAYMENT_GATE_DB: &str = "payment_gate_db";
    pub const PAYMENT_GATE_API: &str = "payment_gate_api";
    pub const FINANCIAL_GATE_PROBE_FAILED: &str = "FINANCIAL_GATE_PROBE_FAILED";
    pub const STOCK_GATE_PROBE_FAILED: &str = "STOCK_GATE_PROBE_FAILED";
    pub const RECONCILE_PICK_FAILED: &str = "RECONCILE_PICK_FAILED";
    pub const REVIEW_INVITE_PICK_FAILED: &str = "REVIEW_INVITE_PICK_FAILED";
    pub const BRIDGE_CONTEXT_FAILED: &str = "bridge_context_failed";
    pub const CONTEXT_INVALID: &str = "context_invalid";
    // emails / CAPI
    pub const EMAIL_CONFIRM: &str = "email_confirm";
    pub const EMAIL_REVIEW_INVITE: &str = "email_review_invite";
    pub const EMAIL_FAILED: &str = "EMAIL_FAILED";
    pub const CAPI_CONTEXT: &str = "capi_context";
    pub const CAPI_PURCHASE: &str = "CAPI_PURCHASE";
    pub const CAPI_FAILED: &str = "CAPI_FAILED";
    pub const CAPI_SECOND_SHOT: &str = "CAPI_SECOND_SHOT";
    pub const CAPI_SECOND_SHOT_FAIL: &str = "CAPI_SECOND_SHOT_FAIL";
    // admin
    pub const SETTINGS_GET: &str = "settings_get";
    pub const SETTINGS_PUT: &str = "settings_put";
    pub const WEBHOOK_EVENT: &str = "webhook_event";
    pub const WEBHOOK_MUTATE: &str = "webhook_mutate";
    pub const WEBHOOK_FIND_ORDER: &str = "webhook_find_order";
    pub const WEBHOOK_HEARTBEAT: &str = "webhook_heartbeat";
    pub const WEBHOOK_HEARTBEAT_GET: &str = "webhook_heartbeat_get";
    // webhook guard rails
    pub const WEBHOOK_RATE_DROPPED: &str = "WEBHOOK_RATE_DROPPED";
    pub const WEBHOOK_SIGN_REJECTED: &str = "WEBHOOK_SIGN_REJECTED";
    pub const WEBHOOK_SPOOF_REJECTED: &str = "WEBHOOK_SPOOF_REJECTED";
    // 🆕 [F116] تصنيف أخطاء CJ الحساسة (أوديت البورطال 12-24، P0-4) — بدل "CJ API error" العام
    pub const CJ_API_SUSPENDED: &str = "CJ_API_SUSPENDED"; // 1600014 — reactivation self-service: My CJ → API page
    pub const CJ_POINTS_EXHAUSTED: &str = "CJ_POINTS_EXHAUSTED"; // 16900500 — التعويض كل دقيقة Total/1440
    pub const CJ_QUOTA_LIMIT: &str = "CJ_QUOTA_LIMIT"; // 1600201 — quota المستوى
    pub const CJ_SETTLEMENT_DIGEST: &str = "CJ_SETTLEMENT_DIGEST"; // daily rollup of Awaiting-payment (owner card settlement)
    pub const CJ_EBAY_PUBLISH: &str = "CJ_EBAY_PUBLISH"; // daily eBay batch via CJ publishSync (standby until an eBay store is bound in CJ)
    pub const WEBHOOK_UNHANDLED: &str = "WEBHOOK_UNHANDLED";
    pub const WEBHOOK_CATALOG: &str = "WEBHOOK_CATALOG";
    pub const WEBHOOK_ORDER_UNKNOWN_STATUS: &str = "WEBHOOK_ORDER_UNKNOWN_STATUS";
    pub const WEBHOOK_ORDER_DROPPED: &str = "WEBHOOK_ORDER_DROPPED";
    pub const WEBHOOK_LOGISTIC_DROPPED: &str = "WEBHOOK_LOGISTIC_DROPPED";
    pub const WEBHOOK_BRIDGE_FAILED: &str = "WEBHOOK_BRIDGE_FAILED";
    pub const WEBHOOK_TRACK_REPLACE_UNVERIFIED: &str = "WEBHOOK_TRACK_REPLACE_UNVERIFIED";
    pub const WEBHOOK_TRACK_REPLACE_REJECTED: &str = "WEBHOOK_TRACK_REPLACE_REJECTED";
    pub const WEBHOOK_MAKEUP_FORGED: &str = "WEBHOOK_MAKEUP_FORGED";
    pub const TRACK_REPLACE: &str = "track_replace";
    // cloudflare notifications webhook (/webhooks/cloudflare)
    pub const CF_ALERT: &str = "CF_ALERT";
    pub const CF_ALERT_REJECTED: &str = "CF_ALERT_REJECTED";
}

/// Fire-and-forget event log — failures are swallowed on purpose (observability
/// must never break a request path).
pub async fn log(env: &Env, r#type: &str, severity: &str, summary: &str, detail: Value) {
    match crate::bridge::Bridge::from_env(env) {
        Ok(b) => {
            let _ = b.log_event(r#type, severity, summary, detail).await;
        }
        Err(_) => {}
    }
}

pub async fn info(env: &Env, r#type: &str, summary: &str, detail: Value) {
    log(env, r#type, SEV_INFO, summary, detail).await;
}

pub async fn warn(env: &Env, r#type: &str, summary: &str, detail: Value) {
    log(env, r#type, SEV_WARNING, summary, detail).await;
}

pub async fn critical(env: &Env, r#type: &str, summary: &str, detail: Value) {
    log(env, r#type, SEV_CRITICAL, summary, detail).await;
}
