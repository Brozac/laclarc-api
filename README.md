# laclarc-api — الباك-أند تاع laclarc.com

Worker تاع Cloudflare مكتوب بـ **Rust/WASM** (wasm-bindgen)، خدّام على `rpc.laclarc.com/*`.
هاد الـ repo هو **مصدر الحقيقة للپايپلاين والكونفيگ**: كل پوش على `main` يتتحقق
أوتوماتيكياً، والديپلوى كيتم أوتوماتيكياً — بلا حتى أمر باليد.

## البنية

```
laclarc-api/
├── scripts/
│   ├── fetch_bundle.py                          # يسحب الموديولات المجمّعة من الإنتاج + تحقق sha256 (مرحلتين)
│   └── patch_colors.py                          # يطبّق باليت Serene على قوالب الإيميل فالـ wasm (بنفس الطول)
├── worker/                                      # (كيتولد وقت الديپلوى — ماشي مخزن فالـ git)
│   ├── index.js                                 # entry (glue تاع wasm-bindgen)
│   └── 69ed6cff…-index_bg.wasm                  # Rust → WASM
├── .github/workflows/deploy.yml                 # الپايپلاين أوتوماتيكي
└── wrangler.toml                                # كونفيگ مطابق للإنتاج حرفياً
```

## الپايپلاين (`.github/workflows/deploy.yml`)

كل پوش على `main` (ولا يدوي بـ workflow_dispatch) كيدير:

1. **validate** — `wrangler deploy --dry-run`: يبني الباندل ويتأكد من الكونفيگ.
   ما يحتاجش توكن، وكيدوز **دائماً** (بـ placeholders كي ما كاينش التوكن).
   إلا كان `Cargo.toml` فالـ repo كيبني من السورس (`wasm-pack build`)؛ إلا لا،
   كيسحب الباندل من الإنتاج وكيطبّق patch الألوان.
2. **check-secret** — يتحقق واش سر `CLOUDFLARE_API_TOKEN` موجود.
3. **deploy** — كيتنفذ غير إلا التوكن موجود: يسحب الموديولات من الإنتاج (تحقق sha256
   pin بمرحلتين: قبل/بعد الـ patch)، وكيطبّق patch ألوان الإيميلات، ومن بعد
   `wrangler deploy`. `concurrency` واحد باش ما يتداخلوش الديپلويات. إلا كان
   `Cargo.toml` موجود كيبني من السورس مباشرة وما كيسحبش ولا كيطبّقش patch.

### حالة الپايپلاين — مسلّح كامل ✓

السر `CLOUDFLARE_API_TOKEN` راهو فالـ [repo secrets](https://github.com/Brozac/laclarc-api/settings/secrets/actions):
**كل پوش على main = تحقق بالـ pins + ديپلوى إنتاج مباشر، أوتوماتيكي 100%.**
الديپلوى الأول الأوتوماتيكي الكامل دوز يوم 30 Nov 2026 (validate ✓ + deploy ✓) — والإنتاج سليم من بعده.

### علاش الموديولات المجمّعة ماشي مخزنة فالـ git؟

الـ wasm هو الكود المجمّع تاع laclarc-api — النسخة المرجعية راهي فالإنتاج، والسورس
Rust راه على الـ PC. الـ CI كيسحب الموديولات الحية وقت الديپلوى ويتحقق بالـ pins:

| ملف | الحجم | sha256 (pin) |
|---|---|---|
| `index.js` | 50,307 B | `b50ef929cbe97d1198315ca365125739632a93befbb64a4a10509b22909f9f55` |
| `69ed6cff…(×4)-index_bg.wasm` قبل الـ patch | 1,223,128 B | `b06c2708d985b8c927603913fc87111e645f493d5183d2afdc8e68a71e6e9dbc` |
| `69ed6cff…(×4)-index_bg.wasm` بعد الـ patch (Serene) | 1,223,128 B | `fad037fbe036939d9a0c25e4231da9de6ba2dd7687de9b88205896d623f92e8c` |


> الديپلوى هنا كيستعمل `--no-bundle`: الباندل المسحوب راهو معالَج من wrangler، فالرفع كيتم **byte-exact** — الديپلوى تاعنا لا يبدل حاجة = الـ pins يثبتو. غير الديپلوى الخارجي (كود جديد) كيحركهم.
إلا تبدل شي موديول فالإنتاج من برا (مثلاً ديپلوى من الـ PC)، الديپلوى هنا **كيتوقف
بخطأ واضح** بدل ما يرجّع نسخة قديمة بصمت. كي تجيب `src/` (شوف [#1](https://github.com/Brozac/laclarc-api/issues/1))
هاد المرحلة الانتقالية تطيح: `wasm-pack build` كيولي هو اللي كيدير الموديولات.

## Patch ألوان الإيميلات — Serene v2 (انتقالي، [#2](https://github.com/Brozac/laclarc-api/issues/2))

قوالب الإيميل الثلاثة المجمّعة فالـ wasm (replacement / shipped / tracking) كانت
مازال بالبنفسجي القديم PDC، والسورس Rust راه على الـ PC — فالـ CI كيطبّق الباليت
**فيه** بـ `scripts/patch_colors.py`: استبدالات **بنفس الطول بالبايت** داخل قسم
الـ data، قبل كل رفع:

| القديم (PDC) | الجديد (Serene v2) | المواضع |
|---|---|---|
| `#8B78C6` | `#5B7EA6` | عناوين `<h2>` ×6 |
| `#F9F8FC` | `#F4F8FB` | خلفية بوكس المعلومات ×5 |
| `#E5E7EB` | `#E2EBF3` | حدود البوكس ×5 |
| `#1D1E3C` | `#2E4057` | رقم التراكينگ ×4 |

**علاش آمن**: نفس عدد البايتات لكل توكن = الـ offsets والـ sizes والـ imports/exports
والبنية ما كيتبدل والو — غير 72 بايت كيتبدلو فعلياً (كلهم داخل الـ 20 توكن، متحقق
بهم بايت-بايت). الـ wasm كيتعاود يتصادق بـ `WebAssembly.validate()` بعد الـ patch،
والـ patch **idempotent** (باندل معمّج = no-op)، و`index.js` ما كيتلمسش إطلاقاً
(إلا لقا توكن فيه كيوقف بخطأ واضح).

**الـ pins بمرحلتين**: الإنتاج يمكن يكون بالقديم (قبل الـ patch) ولا بالجديد
(بعد الديپلوى تاعنا) — الجوج مقبولين فـ `fetch_bundle.py`؛ أي حالة أخرى = drift
وخطأ واضح.

**التراجع**: `wrangler rollback` كيرجّع الباندل السابق، بصح الـ push الجاي كيعاود
يطبّق الـ patch أوتوماتيكياً (هادا هو المقصود — Serene هو المعتمد). باش يرجع
القديم نهائياً: حيّد خطوة الـ patch من الـ workflow.

⚠️ **كي يجي السورس** ([#1](https://github.com/Brozac/laclarc-api/issues/1)): حدّث
القوالب فـ `src/` بنفس الجدول فوق **قبل** أول بناء — وإلا البنفسجي يرجع للإيميلات
(الـ patch ما كيخدمش على الباندل المبني من السورس، والمسار تاع السورس كيتجاوزو أوتوماتيكياً).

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

الديپلوى هنا **ما كيمسّش الأسرار**: `keep_vars = true` كيخلي الـ plain vars كما هم،
والأسرار تبقى مخزنة فالـ Cloudflare برك.

## الـ Crons (2)

| Cron | الدور |
|---|---|
| `*/15 * * * *` | heartbeat + CJ reconcile |
| `0 10 * * *` | review invites |

## الكونفيگ المطبق فكل ديپلوى

| الإعداد | القيمة |
|---|---|
| `compatibility_date` | `2026-11-12` |
| `observability` | enabled، sampling 1، logs persist + invocation_logs |
| `keep_vars` | `true` |
| wasm rules | `CompiledWasm` على `**/*.wasm` |

## كيفاش تدخل السورس Rust من الـ PC

باش تعدل الكود (مثلاً قوالب الإيميل، تاع [#2](https://github.com/Brozac/laclarc-api/issues/2)):

1. نسخ `src/` و`Cargo.toml` و`wasm-pack` config ديال laclarc-api من الـ PC لهنا.
2. **ما تحتاجش تبدل والو فالـ workflow** — راهو جاهز: كي يكشف `Cargo.toml` كيبدل
   لوحدو للبناء من السورس (`wasm-pack build`)، وكيوقف يسحب من الإنتاج وكيوقف
   يطبّق الـ patch.
3. ⚠️ حدّث قوالب الإيميل فـ `src/` للباليت Serene (الجدول فالقسم فوق) **قبل**
   أول بناء — وإلا البنفسجي يرجع للإيميلات.
4. `git push` — الباقي أوتوماتيكي كامل.

## علّات مفتوحة

- [#1 — السورس Rust (src/) باش الپايپلاين يبني كامل](https://github.com/Brozac/laclarc-api/issues/1) (الـ workflow راهو جاهز يتبدل لوحدو)
- [#2 — قوالب الإيميل: نفسجي `#8B78C6` → Serene `#5B7EA6`](https://github.com/Brozac/laclarc-api/issues/2) (**منجز مؤقتاً بـ patch فالـ CI** — يتسكر نهائياً كي السورس يبني بالباليت)
