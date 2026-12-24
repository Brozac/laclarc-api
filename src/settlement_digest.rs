//! Settlement digest — the daily "Awaiting payment" rollup email to the owner.
//!
//! Funding model (2026-12-09 قرار المالك): the CJ wallet is empty → every paid
//! store order is created at CJ WITHOUT payment (payType=3 riding
//! createOrderV3, create-only = the official contract since 2026-12-13) and
//! piles up in My CJ → Orders → Awaiting payment; the owner settles them ONE
//! BY ONE with his card. Each order already fires its per-order settlement
//! email (fulfill::settlement_email) — this cron adds ONE daily rollup so the
//! owner sees the whole list + total in a single morning email instead of
//! collecting per-order emails.
//!
//! Cron `0 8 * * *` = 08:00 UTC = 09:00 الجزائر. QPS 1/s → 1.6s between pages.
//! Empty list = NO email (zero noise) — only an info event for observability.
//! Test/keepalive orders (LACLARC-*) are excluded — sandbox noise never lands
//! on the real portal page, and the API list must mirror exactly what the
//! owner sees there (mirror verified live 2026-12-25: status=UNPAID total=0
//! == portal page empty).

use serde_json::{json, Value};
use worker::*;

use crate::events::types as ev;

const PORTAL_URL: &str =
    "https://www.cjdropshipping.com/mine/dropshipping/orderList?orderType=3&childType=1";
const PAGE_SIZE: u32 = 50;
const PAGE_CAP: u32 = 4; // 200 orders max per digest — beyond that, the portal link is the source of truth

struct Row {
    num: String,
    amount: Option<f64>,
    created: String,
}

/// CJ list row → amount (orderAmount → actualPayment; BigDecimal-as-string
/// tolerant — CJ returns "89.99" or 89.99).
fn amount_of(row: &Value) -> Option<f64> {
    ["orderAmount", "actualPayment"]
        .iter()
        .find_map(|k| match row.get(*k)? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        })
}

pub async fn run(env: Env) {
    match digest(&env).await {
        Ok(0) => {
            crate::events::info(
                &env,
                ev::CJ_SETTLEMENT_DIGEST,
                "settlement digest: 0 awaiting payment — no email (silent)",
                json!({}),
            )
            .await;
        }
        Ok(n) => {
            crate::events::info(
                &env,
                ev::CJ_SETTLEMENT_DIGEST,
                &format!("settlement digest sent — {n} order(s) awaiting payment"),
                json!({ "orders": n }),
            )
            .await;
        }
        Err(e) => {
            crate::events::warn(
                &env,
                ev::CJ_SETTLEMENT_DIGEST,
                &format!("settlement digest failed: {e}"),
                json!({}),
            )
            .await;
        }
    }
}

/// Paginate `status=UNPAID` (the API mirror of the Awaiting-payment page),
/// build the rollup and email it. Returns the number of orders in the digest
/// (0 = nothing to pay → caller stays silent).
async fn digest(env: &Env) -> Result<usize> {
    let mut rows: Vec<Value> = Vec::new();
    let mut total_listed = 0i64;
    for page in 1..=PAGE_CAP {
        if page > 1 {
            crate::config::sleep_ms(1600).await; // QPS 1/s — 1.6s بين الصفحات
        }
        let query = format!("status=UNPAID&pageNum={page}&pageSize={PAGE_SIZE}");
        let data = crate::cj_fetch::cj_get(env, crate::cj_fetch::CJ_BASE, "/shopping/order/list", &query).await?;
        if let Some(t) = data.get("total").and_then(Value::as_i64) {
            total_listed = t;
        }
        let list = data
            .get("list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if list.is_empty() {
            break;
        }
        let last_page = list.len() < PAGE_SIZE as usize;
        rows.extend(list);
        if last_page || (rows.len() as i64) >= total_listed {
            break;
        }
    }

    // الحقيقي فقط — LACLARC-* (اختبار/keepalive) عمرو ما كيبان فالبورطال
    let mut kept: Vec<Row> = Vec::new();
    let mut excluded = 0usize;
    for r in &rows {
        let num = r
            .get("orderNum")
            .and_then(Value::as_str)
            .or_else(|| r.get("orderNumber").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        if num.starts_with("LACLARC-") {
            excluded += 1;
            continue;
        }
        let amount = amount_of(r);
        let created = r
            .get("createTime")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        kept.push(Row { num, amount, created });
    }
    if kept.is_empty() {
        return Ok(0);
    }

    kept.sort_by(|a, b| a.created.cmp(&b.created)); // الأقدم أولا — سد عليه قبل
    let n = kept.len();
    let total: f64 = kept.iter().filter_map(|r| r.amount).sum();
    let missing = kept.iter().filter(|r| r.amount.is_none()).count();

    let bal = crate::cj_fetch::balance_cached(env).await;
    let bal_txt = match bal {
        Some(b) => format!("${b:.2}"),
        None => "unavailable".to_string(),
    };

    let cap_note = if total_listed > (PAGE_CAP * PAGE_SIZE) as i64 {
        format!(
            " Showing the oldest {} of {total_listed} — the portal link below has the full list.",
            PAGE_CAP * PAGE_SIZE
        )
    } else {
        String::new()
    };
    let missing_note = if missing > 0 {
        format!(" {missing} row(s) had no readable amount (shown as ?).")
    } else {
        String::new()
    };

    let mut list_html = String::new();
    for r in &kept {
        let amt = r
            .amount
            .map(|a| format!("${a:.2}"))
            .unwrap_or_else(|| "?".to_string());
        list_html.push_str(&format!(
            "<tr>\
<td style=\"padding:6px 10px;border-bottom:1px solid #E2EBF3;\"><strong>{}</strong></td>\
<td style=\"padding:6px 10px;border-bottom:1px solid #E2EBF3;\">{}</td>\
<td style=\"padding:6px 10px;border-bottom:1px solid #E2EBF3;\">{}</td>\
</tr>",
            crate::email::escape(&r.num),
            amt,
            crate::email::escape(&r.created)
        ));
    }

    let subject = format!("[Laclarc] CJ settlement digest — {n} awaiting payment (${total:.2})");
    let html = format!(
"<div style=\"font-family:Arial,sans-serif;max-width:560px;margin:0 auto;padding:20px;\">\
<h2 style=\"color:#5B7EA6;\">CJ settlement digest — {n} order(s) awaiting payment</h2>\
<p>Paid store orders booked at CJ <strong>without payment</strong> (wallet settlement model — \
payType=3) are waiting for your card: <strong>total ${total:.2}</strong> across \
<strong>{n}</strong> order(s), oldest first.{cap_note}{missing_note}</p>\
<table style=\"border-collapse:collapse;width:100%;\">\
<tr style=\"background:#F4F8FB;\">\
<th align=\"left\" style=\"padding:6px 10px;border:1px solid #E2EBF3;\">Store order</th>\
<th align=\"left\" style=\"padding:6px 10px;border:1px solid #E2EBF3;\">CJ amount</th>\
<th align=\"left\" style=\"padding:6px 10px;border:1px solid #E2EBF3;\">Created (UTC)</th>\
</tr>{list_html}</table>\
<p style=\"background:#F4F8FB;border:1px solid #E2EBF3;border-radius:8px;padding:12px;\">\
<strong>Settle (≈1 minute each):</strong> \
<a href=\"{PORTAL_URL}\">My CJ → Orders → Awaiting payment</a> → select the order → \
<strong>Pay</strong> with your <strong>card</strong>. The card pays ORDERS fine — only the \
wallet <em>top-up</em> page rejects cards (it only offers WorldFirst / Payoneer / Wire from $2,000).</p>\
<p>CJ wallet balance: <strong>{bal_txt}</strong>. Customers were already confirmed — nothing is \
pending on the store side. Optional full auto-pay: top up ≥$2,000 via Payoneer / WorldFirst / Wire \
→ new orders book <em>and</em> pay automatically (payType=2) and the digest stays empty.</p>\
<p style=\"color:#888;\">Daily 09:00 Algiers · Admin → events: CJ_SETTLEMENT_DIGEST · CJ_SETTLEMENT_DIGEST_V1</p></div>"
    );
    crate::email::notify_admin(env, &subject, &html).await?;

    crate::events::info(
        env,
        ev::CJ_SETTLEMENT_DIGEST,
        "settlement digest emailed",
        json!({
            "orders": n,
            "total": total,
            "missing_amount": missing,
            "excluded_test": excluded,
            "total_listed": total_listed,
            "balance": bal,
        }),
    )
    .await;
    Ok(n)
}
