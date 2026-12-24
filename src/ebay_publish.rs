//! eBay publishing — the daily catalog → eBay push via CJ `publishSync`.
//!
//! المهمة (2026-12-25): «الموقع نتاعي كامل المنتجات نربطهم مع ebay».
//!
//! المسار الكامل: كاتالوگ laclarc (D1 `products` عبر phasec bridge) → أفضل
//! البائعين غير المنشورين (الvalidator كيختار + كيحصي retry-7d) → CJ listing
//! APIs (eBay = منصة **sync**: `publishSync` كيرجع رابط المنصة مباشرة، بلا
//! polling) → `ebay_listings` D1 + حدث `CJ_EBAY_PUBLISH`.
//!
//! القواعد من الوثائق (البوابة مقروءة كاملة — deepread 12-24/12-25):
//! - **QPS**: listing كيسمح بـ2/s للحساب — حنا نخدمو بـ1.2s بين المنتجات
//!   (الحد العام ديال الحساب 1/s هو الأضيق، وcj_fetch فيه retry على 1600200).
//! - **النقاط**: كل استدعاء `/listed/*` = 10 نقاط، **حتى الفاشل** (بلا
//!   استرجاع) — علاش الدفعة الافتراضية صغيرة (3/نهار).
//! - **eBay إجباريات**: categoryId leaf + categoryParentIds · item specifics
//!   (variationSpecifics=false) + Brand/MPN · siteCode + serviceType ·
//!   variants كلها inventoryCount > 0 · كوتا من `ebay/queryPolicies`.
//! - **السعر علينا** (CJ ما عندوش pricing API): نستعملو سعر laclarc المتجر
//!   (`products.price`) — نفس سياسة الهامش المسنّرة، shipping Flat included.
//! - **GTIN**: إلا الكاتيݣوري طالب UPC/EAN إجباري → المنتج كيتسكيب (ما نكذبوش
//!   على eBay أكواد من попي راسنا) — "Does not apply" غير فين مسموح.
//!
//! **Standby**: إلا ما كاينش متجر eBay مفوّض فCJ (المالك خاصو يدير My CJ →
//! Stores → eBay → OAuth) → حدث info واحد فالنهار، بلا إيميل — fail-visible
//! بلا سبام. الأنترنال كامل خدام؛ أول مفوضية = أول دفعة أوتوماتيكياً.

use serde_json::{json, Value};
use worker::*;

use crate::events::types as ev;

const SITE: &str = "US"; // eBay US — أكبر سوق؛ siteCode من queryCountryList (أسماء ماشي ISO)
const CURRENCY: &str = "USD"; // عملة الموقع US — نفس عملة أسعار laclarc
const PRICE_MIN: f64 = 5.0; // تحت هادي الأتعاب/الأغلاط كتاكل الهامش
const PRICE_MAX: f64 = 200.0; // فوقه المخاطرة/الجمارك/التغيّب — قناة آمنة للبداية
const TITLE_MAX: usize = 80; // eBay hard limit
const IMG_CAP: usize = 12;
const VARIANTS_CAP: usize = 100; // eBay يسمح 200 — حنا متحفظين
const SINGLE_SKU_CAP: usize = 10; // كاتيݣوري singleSkuListing: CJ كيقسم ≤10/نداء
const QPS_MS: u64 = 1200;
const POLICY_TTL: f64 = 20.0 * 3600.0; // كوتا/سياسات/شحن — cache يومي واحد
const CAT_TTL: f64 = 30.0 * 24.0 * 3600.0; // خريطة الكاتيݣوريات ثابتة نسبياً
const DESCRIPTION_CAP: usize = 20_000;

struct Summary {
    published: Vec<(String, String, f64)>, // title, url, price
    failed: Vec<(String, String)>,         // title, reason
}

pub async fn run(env: Env) {
    match publish_batch(&env).await {
        Ok(Some(summary)) => {
            let published = summary.published.len();
            let failed = summary.failed.len();
            let mut list_html = String::new();
            for (title, url, price) in &summary.published {
                list_html.push_str(&format!(
                    "<tr><td style=\"padding:5px 8px;border-bottom:1px solid #E2EBF3;\">{}</td>\
<td style=\"padding:5px 8px;border-bottom:1px solid #E2EBF3;\">${:.2}</td>\
<td style=\"padding:5px 8px;border-bottom:1px solid #E2EBF3;\"><a href=\"{}\">listing</a></td></tr>",
                    crate::email::escape(&truncate(title, 60)),
                    price,
                    crate::email::escape(url)
                ));
            }
            for (title, reason) in &summary.failed {
                list_html.push_str(&format!(
                    "<tr><td style=\"padding:5px 8px;border-bottom:1px solid #E2EBF3;\">{}</td>\
<td style=\"padding:5px 8px;border-bottom:1px solid #E2EBF3;\" colspan=\"2\">⚠ {}</td></tr>",
                    crate::email::escape(&truncate(title, 60)),
                    crate::email::escape(reason)
                ));
            }
            let subject =
                format!("[Laclarc] eBay publish — {published} listed, {failed} failed");
            let html = format!(
"<div style=\"font-family:Arial,sans-serif;max-width:560px;margin:0 auto;padding:20px;\">\
<h2 style=\"color:#5B7EA6;\">eBay publish run — {published} listed · {failed} failed</h2>\
<p>Daily batch pushed from the laclarc catalog to eBay via CJ publishSync \
(site {SITE}, prices match the storefront, shipping Flat included).</p>\
<table style=\"border-collapse:collapse;width:100%;\">\
<tr style=\"background:#F4F8FB;\"><th align=\"left\" style=\"padding:6px 8px;border:1px solid #E2EBF3;\">Product</th>\
<th align=\"left\" style=\"padding:6px 8px;border:1px solid #E2EBF3;\">Price</th>\
<th align=\"left\" style=\"padding:6px 8px;border:1px solid #E2EBF3;\">Result</th></tr>{list_html}</table>\
<p style=\"color:#888;\">Daily 07:00 Algiers · growth note: new eBay accounts start with a small \
monthly quota (~10 items / $500) that rises with sales — the batch stops politely when the \
quota says so · events: CJ_EBAY_PUBLISH</p></div>"
            );
            if let Err(e) = crate::email::notify_admin(&env, &subject, &html).await {
                crate::events::warn(
                    &env,
                    ev::CJ_EBAY_PUBLISH,
                    &format!("eBay publish summary email failed: {e}"),
                    json!({ "published": published, "failed": failed }),
                )
                .await;
            }
            crate::events::info(
                &env,
                ev::CJ_EBAY_PUBLISH,
                &format!("eBay batch done — {published} published, {failed} failed"),
                json!({
                    "published": published,
                    "failed": failed,
                    "failed_rows": summary.failed.iter()
                        .take(10).map(|(t, r)| json!({ "title": t, "reason": r }))
                        .collect::<Vec<_>>(),
                }),
            )
            .await;
        }
        Ok(None) => { /* standby — الحدث تسجل أصلاً فالمسار */ }
        Err(e) => {
            crate::events::warn(
                &env,
                ev::CJ_EBAY_PUBLISH,
                &format!("eBay publish run failed: {e}"),
                json!({}),
            )
            .await;
        }
    }
}

/// `None` = standby/صمت (بلا إيميل، بلا حدث زايد).
async fn publish_batch(env: &Env) -> Result<Option<Summary>> {
    let batch = batch_size(env);
    if batch == 0 {
        crate::events::info(
            env,
            ev::CJ_EBAY_PUBLISH,
            "eBay publish paused — EBAY_DAILY_BATCH=0",
            json!({}),
        )
        .await;
        return Ok(None);
    }

    // ── 1. متجر eBay مفوّض؟ (getShops — envelope code:0/success:true مكسوب فcj_fetch) ──
    let shops = crate::cj_fetch::cj_get(env, crate::cj_fetch::CJ_BASE, "/shop/getShops", "").await?;
    let shop = (shops.as_array().cloned().unwrap_or_default())
        .into_iter()
        .find(|s| {
            s.get("type").and_then(Value::as_str).map(|t| t.eq_ignore_ascii_case("ebay")).unwrap_or(false)
                && s.get("status").and_then(Value::as_i64).unwrap_or(0) == 1
        });
    let Some(shop) = shop else {
        crate::events::info(
            env,
            ev::CJ_EBAY_PUBLISH,
            "standby — no eBay store bound in CJ (owner step: My CJ → Stores → add eBay → OAuth)",
            json!({ "batch": batch }),
        )
        .await;
        return Ok(None);
    };
    let shop_id = shop.get("id").map(s_to_string).unwrap_or_default();
    if shop_id.is_empty() {
        return Err(Error::RustError("eBay store row has no id".into()));
    }

    // ── 2. الكوتا + سياسات العمل (cache يومي) ──
    let policies = cached(env, "EBAY_POLICIES_V1", POLICY_TTL, || async {
        crate::cj_fetch::cj_post(
            env,
            crate::cj_fetch::CJ_BASE,
            "/listed/ebay/queryPolicies",
            &json!({ "shopId": shop_id, "siteCode": SITE }),
        )
        .await
    })
    .await?;
    let quota = policies.get("quantityLimit").and_then(Value::as_i64).unwrap_or(0);
    if quota <= 0 {
        crate::events::info(
            env,
            ev::CJ_EBAY_PUBLISH,
            "standby — eBay listing quota is 0/exhausted (rises with account health)",
            json!({ "shop": shop_id }),
        )
        .await;
        return Ok(None);
    }

    // ── 3. خدمة الشحن الأولى (serviceType إجباري — cache يومي) ──
    let shipping = cached(env, "EBAY_SHIPPING_V1", POLICY_TTL, || async {
        crate::cj_fetch::cj_post(
            env,
            crate::cj_fetch::CJ_BASE,
            "/listed/queryLogisticsList",
            &json!({ "shopId": shop_id, "siteCode": SITE }),
        )
        .await
    })
    .await?;
    let (svc, svc_type) = (shipping.as_array().cloned().unwrap_or_default())
        .into_iter()
        .find_map(|s| {
            let t = s.get("serviceType").and_then(Value::as_str).unwrap_or("").to_string();
            let n = s.get("shippingService").and_then(Value::as_str).unwrap_or("").to_string();
            if t.is_empty() { None } else { Some((n, t)) }
        })
        .ok_or_else(|| Error::RustError("no eBay shipping service available for site US".into()))?;

    // ── 4. المرشحون من الكاتالوغ (validator كيختار + كيحصي retry) ──
    let bridge = crate::bridge::Bridge::from_env(env)?;
    let candidates = bridge.ebay_candidates(batch, PRICE_MIN, PRICE_MAX).await?;
    if candidates.is_empty() {
        crate::events::info(
            env,
            ev::CJ_EBAY_PUBLISH,
            "no new candidates — catalog fully processed for now",
            json!({}),
        )
        .await;
        return Ok(None);
    }

    // ── 5. الدفعة — تسلسل صارم (QPS) + كل منتج معزول بفشلو ──
    let mut summary = Summary { published: Vec::new(), failed: Vec::new() };
    for (i, row) in candidates.iter().enumerate() {
        if i > 0 {
            crate::config::sleep_ms(QPS_MS).await;
        }
        match publish_one(env, &bridge, &shop_id, &svc, &svc_type, &policies, row).await {
            Ok((title, url, price)) => summary.published.push((title, url, price)),
            Err(PublishSkip { title, reason }) => {
                crate::events::warn(
                    env,
                    ev::CJ_EBAY_PUBLISH,
                    &format!("eBay publish skipped: {} — {}", truncate(&title, 50), reason),
                    json!({ "reason": reason }),
                )
                .await;
                summary.failed.push((title, reason));
            }
        }
    }
    Ok(Some(summary))
}

struct PublishSkip { title: String, reason: String }

impl From<Error> for PublishSkip {
    fn from(e: Error) -> Self {
        PublishSkip { title: String::new(), reason: e.to_string() }
    }
}

async fn publish_one(
    env: &Env,
    bridge: &crate::bridge::Bridge,
    shop_id: &str,
    svc: &str,
    svc_type: &str,
    policies: &Value,
    row: &Value,
) -> std::result::Result<(String, String, f64), PublishSkip> {
    let pid = row.get("id").and_then(Value::as_i64).unwrap_or(0);
    let cj_pid = row.get("cj_product_id").and_then(Value::as_str).unwrap_or("").to_string();
    let title = row.get("title").and_then(Value::as_str).unwrap_or("").to_string();
    let price = row.get("price").and_then(Value::as_f64).unwrap_or(0.0);
    let category = row.get("category").and_then(Value::as_str).unwrap_or("").to_string();
    let err_for = |reason: String| PublishSkip { title: title.clone(), reason: format!("{reason} [pid {pid}]") };

    if pid == 0 || cj_pid.is_empty() || title.is_empty() || price <= 0.0 {
        return Err(err_for("incomplete catalog row".into()));
    }

    // ── duplicate guard: 20001 = منشور من قبل (من بانل CJ) → نسجلوه published ──
    if let Err(e) = crate::cj_fetch::cj_post(
        env,
        crate::cj_fetch::CJ_BASE,
        "/listed/queryShopInfo",
        &json!({ "shopId": shop_id, "productId": cj_pid }),
    )
    .await
    {
        let s = e.to_string();
        if s.contains("20001") || s.to_lowercase().contains("already") {
            let note = "(already listed at CJ — URL not captured)".to_string();
            bridge.ebay_result(pid, &cj_pid, &title, price, &note, "published", "").await?;
            return Ok((title, note, price));
        }
        return Err(err_for(format!("queryShopInfo: {s}")));
    }
    crate::config::sleep_ms(QPS_MS).await;

    // ── category: خريطة KV ← tree-walk بالكلمات المفتاحية (بلا IDs مبرمجة) ──
    let (cat_id, cat_parents) = resolve_category(env, shop_id, &category)
        .await
        .map_err(err_for)?;
    crate::config::sleep_ms(QPS_MS).await;

    // ── GTIN requirements: Required = سكيب صريح (بلا UPC pool حقيقي) ──
    let features = crate::cj_fetch::cj_post(
        env,
        crate::cj_fetch::CJ_BASE,
        "/listed/getCategoryFeatureList",
        &json!({ "shopId": shop_id, "categoryId": cat_id, "siteCode": SITE }),
    )
    .await
    .map_err(|e| err_for(e.to_string()))?;
    let feat = features.as_array().and_then(|a| a.first()).cloned().unwrap_or(Value::Null);
    for k in ["upcEnabled", "eanEnabled", "isbnEnabled"] {
        if feat.get(k).and_then(Value::as_str) == Some("Required") {
            return Err(err_for(format!("GTIN required ({k}) in category {cat_id}")));
        }
    }
    let single_sku = feat.get("singleSkuListing").and_then(Value::as_bool).unwrap_or(false);
    crate::config::sleep_ms(QPS_MS).await;

    // ── item specifics إجبارية → attributes[] (variationSpecifics=false) ──
    let specifics = crate::cj_fetch::cj_post(
        env,
        crate::cj_fetch::CJ_BASE,
        "/listed/getCategorySpecificsList",
        &json!({
            "shopId": shop_id,
            "categoryId": cat_id,
            "productId": cj_pid,
            "siteCode": SITE,
        }),
    )
    .await
    .map_err(|e| err_for(e.to_string()))?;
    let mut attributes = required_specifics(&specifics).map_err(err_for)?;
    for (name, value) in [("Brand", "Unbranded"), ("MPN", "Does not apply")] {
        if !attributes.iter().any(|a| {
            a.get("attributeName").and_then(Value::as_str).unwrap_or("").eq_ignore_ascii_case(name)
        }) {
            attributes.push(json!({
                "attributeName": name,
                "attributeValue": value,
                "variationSpecifics": false,
            }));
        }
    }
    crate::config::sleep_ms(QPS_MS).await;

    // ── variants (vid إجباري؛ السعر الموحّد = سعر المتجر — سياسة الهامش) ──
    let variants_raw: Vec<Value> = row
        .get("variants")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    if variants_raw.is_empty() {
        return Err(err_for("no local variants".into()));
    }
    let (colors, sizes) = (row.get("colors").and_then(Value::as_str).unwrap_or("[]"), row.get("sizes").and_then(Value::as_str).unwrap_or("[]"));
    let has_colors = serde_json::from_str::<Value>(colors).map(|v| v.as_array().map(|a| !a.is_empty()).unwrap_or(false)).unwrap_or(false);
    let has_sizes = serde_json::from_str::<Value>(sizes).map(|v| v.as_array().map(|a| !a.is_empty()).unwrap_or(false)).unwrap_or(false);
    let option_name = if has_colors { "Color" } else if has_sizes { "Size" } else { "Style" };
    let cap = if single_sku { SINGLE_SKU_CAP } else { VARIANTS_CAP };
    let mut variants = Vec::new();
    for (idx, v) in variants_raw.into_iter().enumerate().take(cap) {
        let Some(vid) = v.get("vid").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let key = v.get("variantKey").and_then(Value::as_str).unwrap_or("").to_string();
        let sku_tail: String = vid.chars().take(8).collect();
        variants.push(json!({
            "vid": vid,
            "price": price,
            "sku": format!("LCL{pid}-{sku_tail}"),
            "image": v.get("variantImage").and_then(Value::as_str).unwrap_or(""),
            "inventoryCount": 5, // eBay: >0 إجباري — CJ كيعاود يحسب من المخزون الحقيقي
            "options": [{ "optionName": option_name, "optionValue": if key.is_empty() { format!("Opt {}", idx + 1) } else { truncate(&key, 50) } }],
        }));
    }
    if variants.is_empty() {
        return Err(err_for("no usable variants (missing vid)".into()));
    }

    // ── images ──
    let images: Vec<Value> = row
        .get("images")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
        .into_iter()
        .take(IMG_CAP)
        .map(|u| json!({ "url": u }))
        .collect();
    let big_img = row.get("image_url").and_then(Value::as_str).unwrap_or("");

    // ── publishSync — eBay = sync: الرد فيه رابط المنصة مباشرة ──
    let mut body = json!({
        "shopId": shop_id,
        "productId": cj_pid,
        "productTitle": truncate(&title, TITLE_MAX),
        "productDescription": truncate(row.get("description").and_then(Value::as_str).unwrap_or(""), DESCRIPTION_CAP),
        "bigImg": big_img,
        "images": images,
        "variants": variants,
        "productOptionNameList": [option_name],
        "publishPriceCurrency": CURRENCY,
        "shopCurrency": CURRENCY,
        "siteCode": SITE,
        "platformShippingService": svc,
        "platformShippingServiceType": svc_type,
        "categoryId": cat_id,
        "categoryParentIds": cat_parents,
        "attributes": attributes,
        "ebayPolicyVO": policies.get("ebayPolicy").cloned().unwrap_or(Value::Null),
        "logisticsWay": svc, // كيسجل كطريقة الشحن الافتراضية لأوردرات هاد المنتج
    });
    // "Does not apply" مسموح فقط فين ما إجباريوش — Required تسكّى فوق
    if feat.get("eanEnabled").and_then(Value::as_str).unwrap_or("Disabled") != "Disabled" {
        body["ean"] = json!("Does not apply");
    }

    match crate::cj_fetch::cj_post(env, crate::cj_fetch::CJ_BASE, "/listed/publishSync", &body).await {
        Ok(data) => {
            let url = match &data {
                Value::String(s) => s.clone(),
                other => other
                    .get("url")
                    .or_else(|| other.get("data"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            };
            if url.is_empty() {
                return Err(err_for("publishSync returned no URL".into()));
            }
            bridge.ebay_result(pid, &cj_pid, &title, price, &url, "published", "").await?;
            Ok((title, url, price))
        }
        Err(e) => {
            let s = e.to_string();
            let lower = s.to_lowercase();
            let reason = if lower.contains("quota") {
                format!("eBay quota — {s}")
            } else {
                s
            };
            bridge
                .ebay_result(pid, &cj_pid, &title, price, "", "failed", &truncate(&reason, 480))
                .await?;
            Err(err_for(reason))
        }
    }
}

// ── category mapping — live eBay tree walk + KV cache (سلاگ → مسار) ─────────

fn cat_cache_key(slug: &str) -> String {
    let clean: String = slug.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '/').collect();
    if clean.len() <= 100 {
        format!("EBAYCAT:{clean}")
    } else {
        // سلاگات طويلة: truncation + hash صغير باش ما يتبدلوش بين سلاگات متقاربة
        let mut h: u32 = 5381;
        for b in slug.as_bytes() {
            h = h.wrapping_mul(33).wrapping_add(*b as u32);
        }
        format!("EBAYCAT:{}-{:08x}", &clean[..100], h)
    }
}

/// الكلمات المفتاحية لكل مستوى من السلاگ — مستوى 0 من ROOT_MAP، والباقي توكنات.
fn slug_keywords(slug: &str) -> Vec<Vec<String>> {
    let segs: Vec<&str> = slug.split('/').filter(|s| !s.is_empty()).collect();
    let mut levels = Vec::new();
    for (i, seg) in segs.iter().enumerate() {
        if i == 0 {
            let root = ROOT_MAP.iter().find(|(k, _)| seg.contains(k));
            levels.push(root.map(|(_, kws)| kws.iter().map(|s| s.to_string()).collect())
                .unwrap_or_else(|| seg_tokens(seg)));
        } else {
            levels.push(seg_tokens(seg));
        }
    }
    levels
}

fn seg_tokens(seg: &str) -> Vec<String> {
    let mut out = vec![seg.replace('-', " ")];
    out.extend(seg.split('-').filter(|w| w.len() >= 4).map(|w| w.to_string()));
    out
}

const ROOT_MAP: &[(&str, &[&str])] = &[
    ("jewelry", &["jewelry"]),
    ("watches", &["watches", "jewelry"]),
    ("women-s-clothing", &["clothing, shoes & accessories", "clothing", "women"]),
    ("men-s-clothing", &["clothing, shoes & accessories", "clothing", "men"]),
    ("shoes", &["clothing, shoes & accessories", "shoes"]),
    ("sneakers", &["sporting goods", "clothing, shoes & accessories", "shoes"]),
    ("sports-and-outdoors", &["sporting goods", "sports"]),
    ("automobiles-and-motorcycles", &["ebay motors", "motors", "automotive"]),
    ("home-garden-and-furniture", &["home & garden", "home, furniture & diy", "home"]),
    ("computer-and-office", &["computers/tablets & networking", "computers", "electronics"]),
    ("phone", &["cell phones & accessories"]),
    ("health-and-beauty", &["health & beauty", "beauty"]),
    ("beauty", &["health & beauty", "beauty"]),
    ("toys", &["toys & hobbies", "toys"]),
    ("kids", &["toys & hobbies", "baby"]),
    ("pet", &["pet supplies"]),
    ("tools", &["home improvement", "business & industrial", "tools"]),
    ("light", &["lamps, lighting & ceiling fans", "home & garden"]),
];

fn name_matches(name: &str, kws: &[String]) -> bool {
    let n = name.to_lowercase();
    kws.iter().any(|k| {
        let k = k.to_lowercase();
        (k.len() >= 4 && n.contains(&k)) || (n.len() >= 4 && k.contains(&n))
    })
}

/// يرجع (categoryId, categoryParentIds) أو None — None كيتسكّپي المنتج مع سبب.
async fn resolve_category(
    env: &Env,
    shop_id: &str,
    slug: &str,
) -> std::result::Result<(String, Vec<String>), String> {
    if slug.is_empty() {
        return Err("category slug empty".into());
    }
    let bridge = crate::bridge::Bridge::from_env(env).map_err(|e| e.to_string())?;
    let key = cat_cache_key(slug);
    if let Ok(Some(v)) = bridge.get(&key).await {
        let at = v.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        if crate::config::now_secs() as f64 - at < CAT_TTL {
            let miss = v.get("miss").and_then(Value::as_bool).unwrap_or(false);
            if miss {
                return Err("no eBay category mapping (cached miss)".into());
            }
            let id = v.get("categoryId").and_then(Value::as_str).unwrap_or("").to_string();
            let parents: Vec<String> = v
                .get("categoryParentIds")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect())
                .unwrap_or_default();
            if !id.is_empty() {
                return Ok((id, parents));
            }
        }
    }

    let levels = slug_keywords(slug);
    let mut parents: Vec<String> = Vec::new();
    let mut node: Option<(String, String, bool)> = None; // (id, name, leaf)
    let mut kws_iter = levels.iter();
    let mut current_kws = kws_iter.next().cloned().unwrap_or_default();
    let mut parent_id = String::from("0");
    for _ in 0..5 {
        let data = crate::cj_fetch::cj_post(
            env,
            crate::cj_fetch::CJ_BASE,
            "/listed/getChildCategoryList",
            &json!({ "shopId": shop_id, "parentCategoryId": parent_id, "countryCode": SITE }),
        )
        .await
        .map_err(|e| format!("getChildCategoryList({parent_id}): {e}"))?;
        crate::config::sleep_ms(QPS_MS).await;
        let children = data.as_array().cloned().unwrap_or_default();
        if children.is_empty() {
            break;
        }
        let next = children.iter().find(|c| {
            name_matches(c.get("categoryName").and_then(Value::as_str).unwrap_or(""), &current_kws)
        });
        match next {
            Some(c) => {
                let id = c.get("categoryId").map(s_to_string).unwrap_or_default();
                let name = c.get("categoryName").and_then(Value::as_str).unwrap_or("").to_string();
                let leaf = c.get("leafCategory").and_then(Value::as_bool).unwrap_or(false);
                if !id.is_empty() && !leaf {
                    parents.push(id.clone());
                }
                node = Some((id.clone(), name.clone(), leaf));
                if leaf {
                    break;
                }
                parent_id = id;
                current_kws = kws_iter.next().cloned().unwrap_or_default();
                if current_kws.is_empty() {
                    // السلاگ سالا والمستوى ماشي leaf — ما نكملش بالتخمين
                    return Err(format!("category walk incomplete at '{}' (non-leaf)", name));
                }
            }
            None => {
                return Err(format!(
                    "no eBay category match at level {} (keywords: {:?})",
                    parents.len() + 1,
                    current_kws
                ));
            }
        }
    }
    let Some((id, _name, _leaf)) = node.filter(|(_, _, l)| *l) else {
        return Err("category walk did not reach a leaf".into());
    };
    let _ = bridge
        .put(
            &key,
            &json!({ "at": crate::config::now_secs(), "categoryId": id, "categoryParentIds": parents }),
        )
        .await;
    Ok((id, parents))
}

// ── helpers ──────────────────────────────────────────────────────────────────

/// specifics إجبارية (variationSpecifics=false) → attributes[] — إلا واحدة
/// ما تعمّرش (بلا values وبلا custom) → خطأ كيسكيّب المنتج بأسمها.
fn required_specifics(specifics: &Value) -> std::result::Result<Vec<Value>, String> {
    let list = specifics.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    for attr in &list {
        let required = attr.get("isRequired").and_then(Value::as_bool).unwrap_or(false);
        let is_variation = attr
            .get("variationSpecifics")
            .and_then(Value::as_bool)
            .or_else(|| attr.get("variationAttribute").and_then(Value::as_bool))
            .unwrap_or(false);
        if !required || is_variation {
            continue;
        }
        let name = attr
            .get("name")
            .or_else(|| attr.get("label"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            continue;
        }
        let value = if name.eq_ignore_ascii_case("brand") {
            Some("Unbranded".to_string())
        } else if name.eq_ignore_ascii_case("mpn") {
            Some("Does not apply".to_string())
        } else {
            attr.get("values")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|v| v.get("value").and_then(Value::as_str))
                .map(String::from)
                .or_else(|| {
                    attr.get("valueRecommendations")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .map(String::from)
                })
                .or_else(|| {
                    if attr.get("isSupportCustomizedValue").and_then(Value::as_bool).unwrap_or(false) {
                        Some("Does not apply".to_string())
                    } else {
                        None
                    }
                })
        };
        match value {
            Some(v) => out.push(json!({
                "attributeName": name,
                "attributeValue": v,
                "variationSpecifics": false,
            })),
            None => return Err(format!("required item specific '{}' unfillable", name)),
        }
    }
    Ok(out)
}

/// cache عام على phasec_kv — القيمة {at, data}، القارئ كيتحقق من TTL.
async fn cached<F, Fut>(env: &Env, key: &str, ttl: f64, fetch: F) -> Result<Value>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let bridge = crate::bridge::Bridge::from_env(env)?;
    if let Ok(Some(v)) = bridge.get(key).await {
        let at = v.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        if crate::config::now_secs() as f64 - at < ttl {
            if let Some(d) = v.get("data") {
                return Ok(d.clone());
            }
        }
    }
    let data = fetch().await?;
    let _ = bridge
        .put(key, &json!({ "at": crate::config::now_secs(), "data": data }))
        .await;
    Ok(data)
}

fn batch_size(env: &Env) -> u32 {
    crate::config::var(env, "EBAY_DAILY_BATCH")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(3)
}

fn s_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    match cut.rfind(' ') {
        Some(i) if i > max / 2 => format!("{}…", &cut[..i]),
        _ => format!("{}…", cut),
    }
}
