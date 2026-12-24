//! laclarc-api — the backend worker behind `rpc.laclarc.com/*`.
//!
//! Re-authored from the production bundle (the compiled wasm is the ground truth:
//! routes, bindings, cron wiring, email templates, CAPI payloads and the error
//! taxonomy were recovered from the deployed module + the frontend contract in
//! the laclarc.com app).
//!
//! Modules keep the names visible in the production debug symbols:
//! `cj_fetch`, `cj_access_token`, `cj_logistics`, `cj_variant_stock`,
//! `cj_probe`, `cj_webhook`, `heartbeat`, `sandbox_flag`, `extract_cj_number`.

mod admin;
mod bridge;
mod capi;
mod cf_alert;
mod cj_access_token;
mod cj_fetch;
mod cj_logistics;
mod cj_probe;
mod cj_variant_stock;
mod cj_webhook;
mod config;
mod ebay_publish;
mod email;
mod events;
mod exchange;
mod extract_cj_number;
mod fulfill;
mod heartbeat;
mod jwt;
mod reconcile;
mod sandbox_flag;
mod settlement_digest;
mod stripe;
mod wallet;

use worker::*;

#[event(fetch)]
async fn fetch(req: Request, env: Env, ctx: Context) -> Result<Response> {
    let url = req.url()?;
    let path = url.path().to_string();
    let method = req.method();
    let origin = config::header(&req, "origin");

    // ── CORS preflight — every route answers OPTIONS identically ──
    if method == Method::Options {
        return config::preflight_response(&env, origin.as_deref());
    }

    let allowed_origin = config::allow_origin(&env, origin.as_deref());

    let responded = route(req, &env, &path, method, &ctx).await;
    let mut resp = match responded {
        Ok(r) => r,
        Err(e) => config::json_error(500, &format!("INTERNAL SERVER ERROR: {e}"))?,
    };
    config::apply_cors(&mut resp, allowed_origin.as_deref());
    Ok(resp)
}

async fn route(req: Request, env: &Env, path: &str, method: Method, ctx: &Context) -> Result<Response> {
    // ── Cloudflare Notifications webhook (public, secret-key gated) ──
    if path == "/webhooks/cloudflare" {
        if method != Method::Post {
            return config::json_error(404, "Not found");
        }
        return cf_alert::entry(req, env).await;
    }

    // ── heartbeat ping (public liveness probe; backs the CF alert self-probe) ──
    if path == "/api/heartbeat" {
        if method != Method::Get {
            return config::json_error(404, "Not found");
        }
        return cf_alert::heartbeat_ping().await;
    }

    // ── CJ webhook (public, signature-gated) — 🆕 [F116] ctx.wait_until: ack فوري 200، المعالجة فالخلفية ──
    if path == "/api/cj-webhook" {
        if method != Method::Post {
            return config::json_error(404, "Not found");
        }
        return cj_webhook::entry(req, env, ctx).await;
    }

    // ── Regular-order fulfillment (X-PhaseC-Key guarded — pb-fulfill contract) ──
    if path == "/api/orders/fulfill" {
        if method != Method::Post {
            return config::json_error(404, "Not found");
        }
        return fulfill::entry(req, env).await;
    }

    // ── CAPI browser second-shot (public, event_id-deduped) ──
    if path == "/api/payment/second-shot" {
        if method != Method::Post {
            return config::json_error(404, "Not found");
        }
        return capi::second_shot_endpoint(req, env).await;
    }

    // ── Exchange links (public, token-gated) ──
    if let Some(rest) = path.strip_prefix("/api/exchange/") {
        if rest.is_empty() {
            return config::json_error(404, "Not found");
        }
        return exchange::handle(req, env, rest, method).await;
    }

    // ── Admin surface (origin-checked + JWT-guarded) ──
    if path == "/api/admin" || path.starts_with("/api/admin/") {
        return admin::handle(req, env, path, method).await;
    }

    config::json_error(404, "Not found")
}

#[event(scheduled)]
async fn scheduled(event: ScheduledEvent, env: Env, ctx: ScheduleContext) {
    let cron = event.cron().to_string();
    match cron.as_str() {
        // heartbeat + CJ reconcile (makeup bills, wallet, shipped reconcile)
        // 🩹 CJ-QPS (2026-12-09): CJ كيحدد **1 طلب/ثانية** للحساب — المراحل
        //    المتوازية كانت كتضرب 1600200 على بعضها. دابا متسلسلين + تباعد.
        "*/15 * * * *" => {
            ctx.wait_until(async move {
                heartbeat::run(env.clone()).await;
                crate::config::sleep_ms(1200).await;
                reconcile::run(env.clone()).await;
                crate::config::sleep_ms(1200).await;
                fulfill::sweep(env).await;
            });
        }
        // review invites (daily 10:00 UTC)
        "0 10 * * *" => {
            ctx.wait_until(reconcile::review_invites(env.clone()));
        }
        // CJ settlement digest (daily 08:00 UTC = 09:00 الجزائر) — ONE rollup
        // email of the Awaiting-payment orders (owner settles by card;
        // empty list = silent, only an info event)
        "0 8 * * *" => {
            ctx.wait_until(settlement_digest::run(env.clone()));
        }
        // eBay publish batch (daily 06:00 UTC = 07:00 الجزائر) — catalog → CJ
        // publishSync. Standby (info event فقط) حتى يتّفوض متجر eBay فبانل CJ؛
        // بعد المفوضية الدفعة كتمشي أوتوماتيكياً داخل كوتا eBay (كتفصل على
        // 0 8 و 0 10 باش ما يتضاربوش مع digest/review ولا مع نقاط CJ).
        "0 6 * * *" => {
            ctx.wait_until(ebay_publish::run(env.clone()));
        }
        _ => {}
    }
}
