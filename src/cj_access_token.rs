//! CJ access token — **apiKey mode** (docs `api2/api/auth.html#_1-1-get-access-token-post`).
//!
//! 🩹 CJ-AUTH (2026-12-09): CJ retired the old `/data/accessToken` {apiKey,
//! openId} interface — it now answers `1600101 "Interface not found"` (dead
//! since 2026-12-06 18:15 UTC → EVERY CJ call went down with it: booking,
//! logistics, makeup, wallet). The live interface is
//! `POST /authentication/getAccessToken` with `{"apiKey": …}` — body only,
//! no openId. Token validity: 180 days · QPS 1/s on minting · CJ serves the
//! SAME token within a 24h server-side window.
//!
//! Caching: in-process (2h, conservative — inside the 24h window) + one
//! shared bridge-KV entry so parallel isolates don't race the QPS limit.
//! `CJ_OPEN_ID` is no longer required for minting (the response still
//! carries openId; the stored secret is simply unused).

use serde_json::{json, Value};
use wasm_bindgen::{wasm_bindgen, JsValue};
use worker::*;

// 🔧 CJ-AUTH-2 (2026-12-09): mint QPS 1/s — العاصفة الباردة (deploy جديد / انتهاء
//    الكاش + بزاف isolates كيطلبو نفس اللحظة) كتضرب 429 `1600200 QPS limit is 1
//    time/1second` → cj_auth_failed → cj_balance fail-open → createOrder فشل →
//    defer عام 24h بلا فايدة. الحل: retry مع backoff + إعادة قراءة الكاش المشترك
//    بعد كل انتظار (isolate آخر يمكن سخّنو فالوساطة).
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = setTimeout)]
    fn js_set_timeout(callback: &js_sys::Function, ms: f64);
}

async fn delay_ms(ms: u64) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let resolve = resolve.clone();
        let cb = wasm_bindgen::closure::Closure::once_into_js(move || {
            let _ = resolve.call0(&JsValue::NULL);
        });
        js_set_timeout(&js_sys::Function::unchecked_from_js(cb), ms as f64);
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

const TOKEN_PATH: &str = "/authentication/getAccessToken";
/// Refresh one minute before the advertised expiry.
const SAFETY_MARGIN_SECS: f64 = 60.0;
/// In-process TTL — well inside CJ's 24h server-side token cache window.
const CACHE_TTL_SECS: f64 = 7200.0;
/// Shared cross-isolate cache key (bridge KV).
const KV_TOKEN_KEY: &str = "CJ_ACCESS_TOKEN_CACHE";

struct Cached {
    token: String,
    expires_at: f64,
}

thread_local! {
    static CACHE: std::cell::RefCell<Option<Cached>> = const { std::cell::RefCell::new(None) };
}

/// Valid access token — `cj_auth: …` / `cj_auth_failed` error taxonomy.
pub async fn token(env: &Env) -> Result<String> {
    // 1) in-process hit
    if let Some(hit) = CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|c| c.expires_at > crate::config::now_secs() + SAFETY_MARGIN_SECS)
            .map(|c| c.token.clone())
    }) {
        return Ok(hit);
    }

    // 2) cross-isolate hit (bridge KV — مين يسبق يدير mint، البقية كيقراو)
    let bridge = crate::bridge::Bridge::from_env(env).ok();
    if let Some(b) = &bridge {
        if let Ok(Some(v)) = b.get(KV_TOKEN_KEY).await {
            let token = v.get("token").and_then(Value::as_str).unwrap_or_default().to_string();
            let exp = v.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0);
            if !token.is_empty() && exp > crate::config::now_secs() + SAFETY_MARGIN_SECS {
                CACHE.with(|c| {
                    *c.borrow_mut() = Some(Cached { token: token.clone(), expires_at: exp });
                });
                return Ok(token);
            }
        }
    }

    // 3) mint — apiKey mode (openId ما بقاش مطلوب) · resilient على QPS 1/s:
    //    فالتشغيلة الباردة (deploy جديد / TTL 2h خوا) عدة isolates كيطلبو
    //    التوكن فنفس الثانية → 1600200. على كل 429: نعاود نقرا الـ KV (الـ
    //    isolate الفائز غالباً كتبو) وملي ما كاينش → mint إضافي (حد 3).
    let api_key = crate::cj_fetch::require_api_key(env)?;
    let body = json!({ "apiKey": api_key });
    let mut attempts = 0u8;
    let data = loop {
        attempts += 1;
        let res = crate::cj_fetch::cj_post_open(env, crate::cj_fetch::CJ_BASE, TOKEN_PATH, &body).await;
        match res {
            Ok(d) => break Ok(d),
            Err(e) if e.to_string().contains("1600200") => {
                if attempts >= 3 {
                    break Err(e); // 3 محاولات 429 — خلّي التشغيلة الجاية تكمل
                }
                // 🔧 CJ-AUTH-2: QPS 1/s — نسنى 1.5s قبل العاود (بدون هادا العاود
                //    فوري كيرجع 429 تاني)، ونعطيو isolate الفائز وقت يكتب الكاش
                delay_ms(1500).await;
                if let Some(b) = &bridge {
                    if let Ok(Some(v)) = b.get(KV_TOKEN_KEY).await {
                        let tok = v.get("token").and_then(Value::as_str).unwrap_or_default().to_string();
                        let exp = v.get("expires_at").and_then(Value::as_f64).unwrap_or(0.0);
                        if !tok.is_empty() && exp > crate::config::now_secs() + SAFETY_MARGIN_SECS {
                            CACHE.with(|c| {
                                *c.borrow_mut() = Some(Cached { token: tok.clone(), expires_at: exp });
                            });
                            return Ok(tok);
                        }
                    }
                }
            }
            Err(e) => break Err(e),
        }
    };
    let data = data.map_err(|e| Error::RustError(format!("cj_auth_failed: {e}")))?;

    let access = data
        .get("accessToken")
        .or_else(|| data.get("access_token"))
        .and_then(Value::as_str)
        .ok_or_else(|| Error::RustError("cj_auth_failed: unknown accessToken response".into()))?
        .to_string();
    // الرد الجديد كيجيب accessTokenExpiryDate (تاريخ) ماشي expiresIn —
    // fallback 7200s محافظ: التوكن صالح 180 يوم والكاش ديال CJ 24h
    let ttl = data
        .get("expiresIn")
        .or_else(|| data.get("expires_in"))
        .and_then(Value::as_f64)
        .unwrap_or(CACHE_TTL_SECS);

    let expires_at = crate::config::now_secs() + ttl;
    CACHE.with(|c| {
        *c.borrow_mut() = Some(Cached { token: access.clone(), expires_at });
    });
    if let Some(b) = &bridge {
        let _ = b.put(KV_TOKEN_KEY, &json!({ "token": access, "expires_at": expires_at })).await;
    }
    Ok(access)
}
