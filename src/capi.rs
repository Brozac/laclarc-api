//! Purchase conversion APIs — Meta CAPI (v18.0) + TikTok Events API (v1.3).
//! Field names are verbatim from the production constant pool.

use serde_json::{json, Value};
use worker::*;

pub const META_DEFAULT_IP: &str = "127.0.0.1";

pub struct Purchase<'a> {
    pub event_id: &'a str,
    pub value: f64,
    pub currency: &'a str,
    pub content_id: &'a str,
    pub source_url: &'a str,
    pub client_ip: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub fbp: Option<&'a str>,
    pub fbc: Option<&'a str>,
    pub phone: Option<&'a str>,
}

fn event_time_ms() -> i64 {
    js_sys::Date::now() as i64
}

// ── Meta (Facebook) CAPI ────────────────────────────────────────────────────

pub async fn meta_purchase(env: &Env, p: &Purchase<'_>) -> Result<bool> {
    let pixel = match crate::config::secret(env, "META_CAPI_PIXEL_ID") {
        Some(v) => v,
        None => {
            crate::events::warn(env, crate::events::types::CAPI_FAILED, "Meta env missing pixel — skipped", json!({})).await;
            return Ok(false);
        }
    };
    let token = match crate::config::secret(env, "META_CAPI_TOKEN") {
        Some(v) => v,
        None => {
            crate::events::warn(env, crate::events::types::CAPI_FAILED, "Meta env missing token — skipped", json!({})).await;
            return Ok(false);
        }
    };

    let mut user_data = json!({
        "client_ip_address": p.client_ip.unwrap_or(META_DEFAULT_IP),
        "client_user_agent": p.user_agent.unwrap_or_default(),
    });
    if let Some(fbp) = p.fbp {
        user_data["fbp"] = json!(fbp);
    }
    if let Some(fbc) = p.fbc {
        user_data["fbc"] = json!(fbc);
    }
    if let Some(phone) = p.phone {
        user_data["ph"] = json!(phone);
    }

    let mut event = json!({
        "event_name": "Purchase",
        "event_time": event_time_ms() / 1000,
        "event_id": p.event_id,
        "event_source_url": p.source_url,
        "action_source": "website",
        "user_data": user_data,
        "custom_data": {
            "currency": p.currency,
            "value": p.value,
            "content_type": "product",
            "content_ids": [p.content_id],
        }
    });

    let mut url = format!("https://graph.facebook.com/v18.0/{pixel}/events?access_token={token}");
    if let Some(test_code) = crate::config::secret(env, "META_TEST_EVENT_CODE") {
        event["test_event_code"] = json!(test_code);
        // test code goes in the body per CAPI spec; keep URL clean
        let mut body = json!({ "data": [event] });
        body["test_event_code"] = json!(test_code);
        return meta_send(env, &url, &body).await;
    }
    let body = json!({ "data": [event] });
    let _ = &mut url;
    meta_send(env, &url, &body).await
}

async fn meta_send(env: &Env, url: &str, body: &Value) -> Result<bool> {
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(wasm_bindgen::JsValue::from_str(&body.to_string())));
    let mut headers = Headers::new();
    let _ = headers.set("Content-Type", "application/json");
    init.with_headers(headers);
    let req = Request::new_with_init(url, &init)?;
    let mut resp = match worker::Fetch::Request(req).send().await {
        Ok(r) => r,
        Err(e) => {
            crate::events::warn(env, crate::events::types::CAPI_FAILED, &format!("Meta request failed: {e}"), json!({ "url": "graph.facebook.com" })).await;
            return Ok(false);
        }
    };
    let payload: Value = resp.json().await.unwrap_or(Value::Null);
    let received = payload
        .pointer("/events_received")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    if resp.status_code() == 200 && received == 0 {
        crate::events::info(env, crate::events::types::CAPI_PURCHASE, "HTTP 200 events_received=0", json!({ "note": "Meta skipped" })).await;
        return Ok(true);
    }
    if resp.status_code() == 200 {
        return Ok(true);
    }
    crate::events::warn(env, crate::events::types::CAPI_FAILED, "Meta CAPI rejected", json!({ "status": resp.status_code(), "raw": payload })).await;
    Ok(false)
}

// (meta_skip removed — skips now log directly via events::warn at their site)

// ── TikTok Events API ───────────────────────────────────────────────────────

pub async fn tiktok_purchase(env: &Env, p: &Purchase<'_>) -> Result<bool> {
    let pixel = match crate::config::secret(env, "TIKTOK_PIXEL_ID") {
        Some(v) => v,
        None => {
            crate::events::warn(env, crate::events::types::CAPI_FAILED, "TikTok env missing pixel — skipped", json!({})).await;
            return Ok(false);
        }
    };
    let token = match crate::config::secret(env, "TIKTOK_EVENTS_TOKEN") {
        Some(v) => v,
        None => {
            crate::events::warn(env, crate::events::types::CAPI_FAILED, "TikTok env missing token — skipped", json!({})).await;
            return Ok(false);
        }
    };

    let mut item = json!({
        "event": "CompletePayment",
        "event_time": event_time_ms() / 1000,
        "event_id": p.event_id,
        "user": {
            "ip": p.client_ip.unwrap_or(META_DEFAULT_IP),
            "user_agent": p.user_agent.unwrap_or_default(),
        },
        "properties": {
            "currency": p.currency,
            "value": p.value,
            "content_id": p.content_id,
            "content_type": "product",
        }
    });
    if let Some(phone) = p.phone {
        item["user"]["phone"] = json!(phone);
    }
    if let Some(fbp) = p.fbp {
        item["user"]["tp"] = json!(fbp);
    }

    let mut body = json!({
        "event_source": "web",
        "event_source_id": pixel,
        "data": [item],
    });
    if let Some(test_code) = crate::config::secret(env, "TIKTOK_TEST_EVENT_CODE") {
        body["test_event_code"] = json!(test_code);
    }

    let url = "https://business-api.tiktok.com/open_api/v1.3/event/track/";
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_body(Some(wasm_bindgen::JsValue::from_str(&body.to_string())));
    let mut headers = Headers::new();
    let _ = headers.set("Content-Type", "application/json");
    let _ = headers.set("Access-Token", &token);
    init.with_headers(headers);
    let req = Request::new_with_init(url, &init)?;
    let mut resp = match worker::Fetch::Request(req).send().await {
        Ok(r) => r,
        Err(e) => {
            crate::events::warn(env, crate::events::types::CAPI_FAILED, &format!("TikTok request failed: {e}"), json!({})).await;
            return Ok(false);
        }
    };
    let payload: Value = resp.json().await.unwrap_or(Value::Null);
    let code = payload.get("code").and_then(Value::as_i64).unwrap_or(-1);
    Ok(resp.status_code() == 200 && code == 0)
}

// ── browser second-shot endpoint (`POST /api/payment/second-shot`) ──────────
//
// Phase E-2: the success page re-fires the Purchase with the full browser
// fingerprints (`_fbp`/`_fbc` + UA/IP from the request) under the SAME
// `event_id` (= local order id string) — Meta/TikTok dedup, no double count.
// Restored 2026-12-07: the route was missing from the re-authored worker
// (success page fetched it → 404 swallowed).
pub async fn second_shot_endpoint(mut req: Request, env: &Env) -> Result<Response> {
    let body: Value = req.json().await.unwrap_or(Value::Null);
    let order_id = body.get("orderId").and_then(Value::as_i64).unwrap_or(0);
    if order_id <= 0 || order_id > 2_000_000_000 {
        return crate::config::json_ok(&json!({ "ok": true, "sent": false, "reason": "bad_order" }));
    }
    let fbp = body
        .get("_fbp")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .map(String::from);
    let fbc = body
        .get("_fbc")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .map(String::from);

    let bridge = match crate::bridge::Bridge::from_env(env) {
        Ok(b) => b,
        Err(_) => return crate::config::json_ok(&json!({ "ok": true, "sent": false, "reason": "bridge" })),
    };
    let ctx = match bridge.capi_ctx(order_id).await {
        Ok(Some(v)) => v,
        _ => return crate::config::json_ok(&json!({ "ok": true, "sent": false, "reason": "no_ctx" })),
    };

    let content_id = ctx
        .get("items")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|first| {
            first
                .get("vid")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| first.get("id").map(|v| v.to_string()))
        })
        .unwrap_or_default();
    let ua = crate::config::header(&req, "user-agent")
        .filter(|s| !s.is_empty() && s.len() <= 512)
        .map(String::from);
    let ip = crate::config::header(&req, "cf-connecting-ip")
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(String::from);
    let event_id = order_id.to_string();
    let p = Purchase {
        event_id: &event_id,
        value: ctx.get("total_amount").and_then(Value::as_f64).unwrap_or(0.0),
        currency: "USD",
        content_id: &content_id,
        source_url: "https://laclarc.com",
        client_ip: ip.as_deref(),
        user_agent: ua.as_deref(),
        fbp: fbp.as_deref(),
        fbc: fbc.as_deref(),
        phone: ctx.get("customer_phone").and_then(Value::as_str),
    };
    let ok_meta = meta_purchase(env, &p).await.unwrap_or(false);
    let ok_tiktok = tiktok_purchase(env, &p).await.unwrap_or(false);
    crate::events::info(
        env,
        crate::events::types::CAPI_SECOND_SHOT,
        "browser second shot",
        json!({ "meta": ok_meta, "tiktok": ok_tiktok, "orderId": order_id }),
    )
    .await;
    crate::config::json_ok(&json!({ "ok": true, "meta": ok_meta, "tiktok": ok_tiktok }))
}
