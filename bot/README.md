# laclarc-bot — Facebook AI Assistant (Cloudflare Worker)

بوت خدمة العملاء ديال laclarc.com على فيسبوك (Messenger + تعليقات المنشورات)، معاود من
Node/Express (Render) لـ **Cloudflare Worker** — مجاني، بلا sleep، فنفس الأنفاستركتشر ديال laclarc.

## الواجهة

| Route | الدور |
|---|---|
| `GET /` | فحص السيرفر — "Laclarc Bot is online" |
| `GET /webhook` | handshake ديال Meta (`hub.verify_token`) |
| `POST /webhook` | الرسائل والتعليقات: signature HMAC-SHA256 → ack فوري → معالجة فالخلفية |

## البنية

- `src/worker.js` — كلشي: verification، dedupe (KV بـ TTL 24h)، rate-limit (2.5s)، ذاكرة المحادثة
  (KV بـ TTL 45min، آخر 6 رسائل)، طبقة AI، إرسال عبر Graph API v18.0.
- `wrangler.toml` — Worker `laclarc-bot` + KV namespace `STATE` + observability.
- `.github/workflows/deploy.yml` — كل push على main: validate (dry-run بلا توكن) → deploy.

## الأسرار (كلها فالـ Cloudflare dashboard، حتى واحد هنا)

| الاسم | الدور |
|---|---|
| `FB_APP_SECRET` | التحقق من `x-hub-signature-256` |
| `FB_PAGE_ACCESS_TOKEN` | إرسال الرسائل والردود على التعليقات |
| `FB_PAGE_ID` | منع الـ looping (تجاهل رسائل/تعليقات الصفحة) |
| `FB_VERIFY_TOKEN` | handshake تاع /webhook |
| `GEMINI_API_KEY` (اختياري) | المحرك AI رقم 1 — الموديل عبر `GEMINI_MODEL` (افتراضي `gemini-2.5-flash`) |
| `ANTHROPIC_API_KEY` (اختياري) | المحرك AI رقم 2 — الموديل عبر `CLAUDE_MODEL` (افتراضي `claude-sonnet-4-5`) |

إلا ما كاين حتى مفتاح AI، البوت كيرد بالرسالة البديلة المهنية (مقدم من 3 لغات) وكيبقى الخدمة شغالة.

## البرومبت

مدرب على الدارجة المغربية / الفرنسية / الإنجليزية / الفصحى، ومطابق لسياسات الموقع الحقيقية:
شحن سريع ومجاني عالمي + تتبع، دفع بـ Visa/Mastercard (Stripe) ولا Crypto (BTC/ETH/USDT)،
ضمان استرجاع واستبدال 30 يوم. بلا BaridiMob، بلا وعود مختلقة، وبلا كشف أسعار فالتعليقات العامة.

## الروابط

- الصفحة: Laclarc (`1281767388358293`) — الأپ: "Laclarc bot" (`1448238317139870`)
- الحقول المشتركة فالصفحة: `messages`, `messaging_postbacks`, `feed`
- Callback URL: `https://laclarc-bot.xaanabroza75.workers.dev/webhook`

## البديل القديم (Render)

`bot.js` القديم (Node/Express + Gemini 1.5 Flash + Neon Postgres) تجمد فالـ git للتاريخ —
ما كيتديپلوىش. البحث فحالة الأوردر عبر Postgres ما زال مش مفعّل فالـ Worker (v2 عبر جسر phasec-db).
