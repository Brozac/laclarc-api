# laclarc-api — الباك-أند تاع laclarc.com

Worker تاع Cloudflare مكتوب بـ **Rust** (crate `worker` 0.9.0 + `worker-build`)، خدّام على `rpc.laclarc.com/*`.
هاد الـ repo هو **مصدر الحقيقة الكامل**: السورس، الپايپلاين، والكونفيگ — كل پوش على `main`
يتبني ويتديپلوى أوتوماتيكياً على الإنتاج، بلا حتى أمر باليد.

## البنية

```
laclarc-api/
├── Cargo.toml                        # crate laclarc-api — lib name "index" (wasm-pack-style outputs)
├── Cargo.lock                        # نسخ مثبّتة بالضبط — البناء قابل للإعادة
├── src/
│   ├── lib.rs                        # #[event(fetch)] router + #[event(scheduled)] crons
│   ├── config.rs                     # env, CORS, JSON responses, constant-time eq
│   ├── jwt.rs                        # HS256 JWT (admin surface)
│   ├── sandbox_flag.rs               # CJ_SANDBOX_MODE
│   ├── bridge.rs                     # جسر التخزين: BRIDGE_URL + X-PhaseC-Key
│   ├── events.rs                     # system-events taxonomy (كلشي من ثوابت الإنتاج)
│   ├── email.rs                      # Brevo + قوالب الزبناء بالباليت Serene
│   ├── wallet.rs                     # CJ wallet / makeup bills → إيميلات المالك
│   ├── admin.rs                      # login/logout/settings/cj-balance/system-events
│   ├── exchange.rs                   # /api/exchange: options + pick + booking_deferred_phasec
│   ├── stripe.rs                     # checkout session verify + payment gate (halted_7d)
│   ├── capi.rs                       # Meta CAPI v18.0 + TikTok Events v1.3
│   ├── cj_fetch.rs                   # CJ HTTP client (CJ-Access-Token)
│   ├── cj_access_token.rs            # POST /data/accessToken + cache
│   ├── cj_logistics.rs               # freightCalculate + getOrderTrackHistory
│   ├── cj_variant_stock.rs           # getInventoryByPid + variantInventories → CJ_STOCK_GATE
│   ├── cj_probe.rs                   # alive/dead/ambiguous + probe_dead_ + anti-spoof
│   ├── extract_cj_number.rs          # STORE-{n} / item-{n}-0 walking (bumps, cap 50)
│   ├── cj_webhook.rs                 # POST /api/cj-webhook: rate-limit → signature → topics
│   ├── heartbeat.rs                  # */15: bridge heartbeat
│   └── reconcile.rs                  # */15: shipped reconcile + makeup verify · 0 10: review invites
├── worker/                           # (كيتولد وقت البناء — ماشي مخزن فالـ git)
│   ├── index.js                      # glue تاع worker-build (WorkerEntrypoint + source-phase import)
│   └── index_bg.wasm                 # Rust → WASM
├── .github/workflows/deploy.yml      # الپايپلاين أوتوماتيكي
└── wrangler.toml                     # كونفيگ مطابق للإنتاج حرفياً
```

## الپايپلاين (`.github/workflows/deploy.yml`)

كل پوش على `main` (ولا يدوي بـ workflow_dispatch) كيدير:

1. **validate** — `dtolnay/rust-toolchain@stable` + `cargo install worker-build --version 0.9.0`
   + `worker-build --release --out-dir worker` → `wrangler deploy --dry-run` (bundled — يتحقق من
   الـ source-phase import تاع الـ wasm). ما يحتاجش توكن.
2. **check-secret** — يتحقق واش سر `CLOUDFLARE_API_TOKEN` موجود.
3. **deploy** — نفس البناء، ومن بعد `wrangler deploy` (bundled).
   `concurrency` واحد باش ما يتداخلوش الديپلويات.

### علاش `worker-build` ماشي `wasm-pack`؟

الـ glue المطلوب للديپلوى هو اللي كيوجدّده worker-build: `WorkerEntrypoint` + `import source
from "./index_bg.wasm"` (source-phase import) + instantiation فوقية. wasm-pack `--target web`
كيعطي glue بـ async init — الـ wasm **ما يدخلش للـ bundle** وwrangler كيرفضو عملياً. هادشي
مثبت بالتجربة: dry-run بـ wasm-pack = 61.7 KiB بلا wasm؛ بـ worker-build = 1378 KiB بالwasm
(`65e6da3e…-index_bg.wasm` — نفس نمط تسمية الإنتاج).

## الروتينگ

| Pattern | Worker |
|---|---|
| `www.laclarc.com/*` | laclarc (الفرانت-أند) |
| `api.laclarc.com/*` | laclarc (الفرانت-أند) |
| `rpc.laclarc.com/*` | **laclarc-api** (هاد الـ repo) |

## الـ Bindings (17 — القيم كلها فالـ Cloudflare dashboard، ماكاين حتى واحد هنا)

**plain_text (3):** `BRIDGE_URL` (= `https://laclarc.com/api/phasec-db`، الجسر)، `CJ_SANDBOX_MODE`، `CORS_ORIGINS`

**secret_text (14):** `ADMIN_EMAIL` · `ADMIN_PASSWORD` · `BREVO_API_KEY` · `BREVO_USER` ·
`CJ_API_KEY` · `CJ_OPEN_ID` · `CJ_WEBHOOK_SECRET` · `CJ_WEBHOOK_URL_KEY` · `JWT_SECRET` ·
`META_CAPI_PIXEL_ID` · `META_CAPI_TOKEN` · `META_TEST_EVENT_CODE` · `PHASEC_BRIDGE_KEY` ·
`STRIPE_SECRET_KEY`

الديپلوى **ما كيمسّش الأسرار**: `keep_vars = true` كيخلي الـ plain vars كما هم، والأسرار تبقى
مخزنة فالـ Cloudflare برك.

## واجهة الـ API

| Route | الوصف |
|---|---|
| `POST /api/cj-webhook` | ويبهوك تاع CJ: rate-limit → signature (HMAC-SHA256 / MD5) → topics (ORDER / logistics / makeup / stock) + anti-spoof probe |
| `GET /api/exchange/{orderId}/options?t={uuid}` | حالات الإستبدال + العروض (variants مفلترة بالـ stock gate) |
| `POST /api/exchange/{orderId}` `{pick, token}` | تسجيل الإختيار → booking مؤجل بـ `wait_until` (financial gate → stock gate → createOrderV3/V2) |
| `POST /api/admin/login` / `logout` | JWT HS256 + cookie `admin_token` (4h) |
| `GET/PUT /api/admin/settings[/{key}]` | show_reels / hidden_route / hidden_sections (عبر الجسر) |
| `GET /api/admin/cj-balance` | رصيد CJ wallet (من آخر `balanceAfter`) |
| `GET /api/admin/system-events?limit=&type=` | أحداث النظام (≤200) |

كل الأخطاء JSON: `{"error": "..."}`. الـ CORS: origins مسموحين + preflight كامل (Max-Age 86400).

## الـ Crons (2)

| Cron | الدور |
|---|---|
| `*/15 * * * *` | heartbeat (جسر) + reconcile (shipped/delivered من CJ + makeup bills + wallet) |
| `0 10 * * *` | review invites (إيميلات التقييم للزبائن الواصلين) |

## قوالب الإيميل — Serene v2 (من السورس مباشرة، issue #2 مقفول)

القوالب الثلاثة (replacement / shipped / tracking) مكتوبة فـ `src/email.rs` بالباليت Serene
**من البداية** — لا patch ولا binary surgery:

| التوكن | الاستعمال |
|---|---|
| `#5B7EA6` | عناوين `<h2>` |
| `#F4F8FB` | خلفية بوكس المعلومات |
| `#E2EBF3` | حدود البوكس |
| `#2E4057` | رقم التراكينگ |

التحقق: `grep -ci "8b78c6" worker/index_bg.wasm` بعد البناء → **0** (الباختراج القديم PDC ما
رجعش). هاد التحقق يجري محلياً بعد كل بناء.

## النقطة الوحيدة غير المثبتة (بتوثيق صريح)

شكل transport تاع الجسر (`/api/phasec-db`): op/keys/payloads مأخوذين من ثوابت الإنتاج
(`op:get/put/list/log`, `/data/r/{orderId}`, `/r/{stripe_session_id}`, `system_events`,
`settings`…) — بصح الـ endpoint الحقيقي راهو فالـ app تاع laclarc.com. إلا ولّى الجسر بدّل
الشكل، تبديل واحد فـ `src/bridge.rs` كافي.

## التراجع

`wrangler rollback` كيرجّع النسخة السابقة فثواني (الـ crons ما كيتبدلوش فالـ rollback)،
والـ push الجاي كيعاود يبني من السورس لوحدو.
