// laclarc-bot — Facebook Messenger + comments AI assistant, Cloudflare Worker edition
// Port of the legacy Node/Express bot.js with improvements:
//  - KV-backed durable state (dedupe + conversation history survive restarts/isolate churn)
//  - HMAC SHA-256 signature verification (crypto.subtle, constant-time compare)
//  - Pluggable AI engine: Gemini (GEMINI_API_KEY) or Claude (ANTHROPIC_API_KEY), else polite fallback
//  - Prompt aligned with laclarc.com real policies (worldwide express shipping, Stripe + crypto,
//    30-day exchange/guarantee) — no invented payment methods, no invented statuses.

const GRAPH = 'https://graph.facebook.com/v18.0';
const MAX_HISTORY = 6;
const HISTORY_TTL = 2700; // 45 min
const COOLDOWN_MS = 2500;
const DEDUPE_TTL = 86400;

const STORE_SYSTEM_PROMPT = `أنت "Laclarc Assistant"، المساعد الرسمي وخدمة العملاء لمتجر Laclarc (laclarc.com).
متجر عالمي أنيق: العناية بالبشرة والحلاقة الكهربائية، الأجهزة الذكية، الحقائب والأزياء الرائجة.

اللغة واللهجة:
- افهم لغة الزبون بدقة وجاوب بنفس اللغة واللهجة.
- الدارجة المغربية (بالحروف العربية أو اللاتينية Arabizi مثل "chhal"، "kayen") → رد بدارجة مغربية مهنية ولطيفة.
- الفرنسية → رد بالفرنسية بطلاقة. الإنجليزية → بالإنجليزية. العربية الفصحى → فصحى أنيقة راقية.

سياسات المتجر (مطابقة للموقع):
- التوصيل: شحن سريع ومجاني لجميع دول العالم مع رقم تتبع؛ المدة الدقيقة تعتمد على بلد الزبون وفريقنا كيأكدها له.
- الدفع: بطاقة بنكية عالمية (Visa / Mastercard عبر Stripe) والعملات الرقمية (BTC / ETH / USDT).
- الضمان: استرجاع واستبدال خلال 30 يوماً فحال أي مشكل.
- الأسعار معروضة فالموقع بالدولار الأمريكي.

قواعد صارمة:
1. فالتعليقات على المنشورات العامة: عمرك ما تكشف أي سعر ولا تفاصيل طلب — رحب بلباقة وطلب منو يرسل رسالة خاصة للصفحة باش يعاونو فوراً.
2. استفسارات الطلبات: طلب من الزبون رقم الطلب. إلا عطاك رقم، أكد ليه أن فريق الدعم غادي يتحقق فيه ويرجع له بسرعة — عمرك ما تخترع حالة الطلب ولا تؤكدها.
3. عمرك ما تخترع معلومات: لا أسعار، لا توفر، لا مدد شحن دقيقة، ولا طرق دفع ما مذكورينش فوق. إلا ما عرفتش، گول بلطف أن فريق الدعم غادي يأكد لك.
4. ردود قصيرة، دافئة، مهنية. غاوي على الشراء بلباقة بلا إلحاح.`;

const FALLBACK_REPLY =
  'مرحباً بك في Laclarc! يسعدنا تواصلك معنا. إذا كنت تستفسر عن طلب، يرجى تزويدنا برقم طلبك وسيقوم فريق الدعم بمساعدتك فوراً.\n\n' +
  'Hello! Thank you for contacting Laclarc. If you are inquiring about an order, please share your order number and our team will assist you right away!';

export default {
  async fetch(request, env, ctx) {
    const url = new URL(request.url);
    if (request.method === 'GET' && url.pathname === '/') {
      return new Response('Laclarc Bot (Cloudflare Worker) is online and active!', {
        status: 200,
        headers: { 'content-type': 'text/plain; charset=utf-8' },
      });
    }
    if (url.pathname === '/webhook') {
      if (request.method === 'GET') return handleVerify(request, env);
      if (request.method === 'POST') return handleEvent(request, env, ctx);
    }
    return json({ error: 'not found' }, 404);
  },
};

function json(obj, status = 200) {
  return new Response(JSON.stringify(obj), { status, headers: { 'content-type': 'application/json' } });
}

// 1) Meta webhook handshake
function handleVerify(request, env) {
  const url = new URL(request.url);
  const mode = url.searchParams.get('hub.mode');
  const token = url.searchParams.get('hub.verify_token');
  const challenge = url.searchParams.get('hub.challenge');
  if (mode === 'subscribe' && token && challenge && token === env.FB_VERIFY_TOKEN) {
    return new Response(challenge, { status: 200, headers: { 'content-type': 'text/plain; charset=utf-8' } });
  }
  return new Response('forbidden', { status: 403 });
}

// 2) Webhook events: verify signature, ack immediately, process in background
async function handleEvent(request, env, ctx) {
  const raw = await request.text();
  const sig = request.headers.get('x-hub-signature-256');
  if (!(await verifySignature(raw, sig, env.FB_APP_SECRET))) {
    console.warn('invalid x-hub-signature-256 rejected');
    return new Response('forbidden', { status: 403 });
  }
  let body;
  try {
    body = JSON.parse(raw);
  } catch {
    return json({ error: 'bad json' }, 400);
  }
  if (body.object !== 'page') return new Response('not found', { status: 404 });
  ctx.waitUntil(processEntries(body.entry || [], env).catch((e) => console.error('process error:', e && e.message ? e.message : e)));
  return new Response('EVENT_RECEIVED', { status: 200 });
}

async function verifySignature(raw, header, secret) {
  if (!secret || !header || !header.startsWith('sha256=')) return false;
  try {
    const key = await crypto.subtle.importKey('raw', new TextEncoder().encode(secret), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
    const mac = await crypto.subtle.sign('HMAC', key, new TextEncoder().encode(raw));
    const expected = [...new Uint8Array(mac)].map((b) => b.toString(16).padStart(2, '0')).join('');
    return constantTimeEqual(header.slice(7).toLowerCase(), expected);
  } catch {
    return false;
  }
}

function constantTimeEqual(a, b) {
  if (a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return diff === 0;
}

// --- state: memory L1 + KV L2 ---
const memSeen = new Set();
const memCooldown = new Map();
const memHist = new Map();

function rateLimited(key) {
  const now = Date.now();
  const last = memCooldown.get(key) || 0;
  if (now - last < COOLDOWN_MS) return true;
  memCooldown.set(key, now);
  return false;
}

async function alreadySeen(env, id) {
  if (!id) return false;
  if (memSeen.has(id)) return true;
  try {
    const hit = await env.STATE.get(`ev:${id}`);
    if (hit) {
      memSeen.add(id);
      return true;
    }
    await env.STATE.put(`ev:${id}`, '1', { expirationTtl: DEDUPE_TTL });
  } catch (e) {
    console.error('kv seen check failed:', e && e.message ? e.message : e);
  }
  memSeen.add(id);
  return false;
}

async function getHistory(env, id) {
  const cached = memHist.get(id);
  if (cached) return cached;
  let hist = [];
  try {
    const raw = await env.STATE.get(`hist:${id}`);
    if (raw) hist = JSON.parse(raw);
  } catch (e) {
    console.error('kv history read failed:', e && e.message ? e.message : e);
  }
  memHist.set(id, hist);
  return hist;
}

async function saveHistory(env, id, hist) {
  const trimmed = hist.slice(-MAX_HISTORY);
  memHist.set(id, trimmed);
  try {
    await env.STATE.put(`hist:${id}`, JSON.stringify(trimmed), { expirationTtl: HISTORY_TTL });
  } catch (e) {
    console.error('kv history write failed:', e && e.message ? e.message : e);
  }
}

// --- event processing ---
async function processEntries(entries, env) {
  for (const entry of entries) {
    for (const ev of entry.messaging || []) await handleMessaging(ev, env);
    for (const change of entry.changes || []) await handleComment(change, env);
  }
}

async function handleMessaging(ev, env) {
  if (ev.message && ev.message.is_echo) return;
  const sender = ev.sender && ev.sender.id;
  const pageId = env.FB_PAGE_ID;
  if (!sender || (pageId && sender === pageId)) return;
  if (ev.postback) {
    console.log(`postback from ${sender}: ${JSON.stringify(ev.postback).slice(0, 120)} (ignored in v1)`);
    return;
  }
  const mid = ev.message && ev.message.mid;
  if (await alreadySeen(env, mid)) return;
  const text = ev.message && ev.message.text ? ev.message.text.trim() : '';
  if (!text) return;
  if (rateLimited(sender)) return;
  console.log(`messenger from ${sender}: ${text.slice(0, 80)}`);
  const reply = await generateReply(env, sender, text, orderContextNote(text));
  await sendMessenger(env, sender, reply);
}

async function handleComment(change, env) {
  if (!change || change.field !== 'feed') return;
  const v = change.value || {};
  if (v.item !== 'comment' || v.verb !== 'add') return;
  const commentId = v.comment_id;
  const text = v.message && typeof v.message === 'string' ? v.message.trim() : '';
  const fromId = v.from && v.from.id;
  const pageId = env.FB_PAGE_ID;
  if (!commentId || !text) return;
  if (pageId && fromId === pageId) return; // loop defense
  if (await alreadySeen(env, commentId)) return;
  if (rateLimited(fromId || commentId)) return;
  console.log(`public comment ${commentId}: ${text.slice(0, 80)}`);
  const note =
    "\n\n[SECURITY NOTE: This is a comment on a public post. Never reveal prices or order details. Reply warmly in the commenter's language and ask them to send a private message to the page for full details.]";
  const reply = await generateReply(env, commentId, text, note);
  await replyToComment(env, commentId, reply);
}

function orderContextNote(text) {
  const m = text.match(/(?:#|رقم\s*الطلب|رقم\s*طلب|طلب\s*رقم|order\s*#?|order\s*number)\s*[:#]?\s*(\d{2,8})/i);
  if (!m) return '';
  return `\n\n[CONTEXT: The customer mentioned order number #${m[1]}. Acknowledge the number warmly and tell them our support team will verify it and reply with the exact status soon. Do NOT invent or confirm an order status.]`;
}

// --- AI layer: Gemini or Claude if a key exists, else polite fallback ---
async function generateReply(env, conversationId, userText, contextNote = '') {
  const history = await getHistory(env, conversationId);
  for (let attempt = 1; attempt <= 2; attempt++) {
    try {
      let reply = null;
      if (env.GEMINI_API_KEY) {
        reply = await geminiReply(env, userText, contextNote, history);
      } else if (env.ANTHROPIC_API_KEY) {
        reply = await claudeReply(env, userText, contextNote, history);
      }
      if (reply && reply.trim()) {
        const clean = reply.trim();
        await saveHistory(env, conversationId, [
          ...history,
          { role: 'user', content: userText },
          { role: 'assistant', content: clean },
        ]);
        return clean;
      }
      console.error(`AI returned empty reply (attempt ${attempt}/2)`);
    } catch (e) {
      console.error(`AI attempt ${attempt}/2 failed: ${e && e.message ? e.message : e}`);
    }
    if (attempt < 2) await new Promise((r) => setTimeout(r, 1200));
  }
  return FALLBACK_REPLY;
}

async function geminiReply(env, userText, contextNote, history) {
  const model = env.GEMINI_MODEL || 'gemini-2.5-flash';
  const contents = history.map((m) => ({
    role: m.role === 'assistant' ? 'model' : 'user',
    parts: [{ text: m.content }],
  }));
  contents.push({ role: 'user', parts: [{ text: userText }] });
  const res = await fetch(
    `https://generativelanguage.googleapis.com/v1beta/models/${model}:generateContent?key=${encodeURIComponent(env.GEMINI_API_KEY)}`,
    {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        systemInstruction: { parts: [{ text: STORE_SYSTEM_PROMPT + contextNote }] },
        contents,
        generationConfig: { maxOutputTokens: 500, temperature: 0.6 },
      }),
    }
  );
  if (!res.ok) throw new Error(`gemini ${res.status}: ${(await res.text()).slice(0, 200)}`);
  const data = await res.json();
  const parts = data && data.candidates && data.candidates[0] && data.candidates[0].content && data.candidates[0].content.parts;
  const text = Array.isArray(parts) ? parts.map((p) => p.text || '').join('') : '';
  return text || null;
}

async function claudeReply(env, userText, contextNote, history) {
  const model = env.CLAUDE_MODEL || 'claude-sonnet-4-5';
  const messages = history.map((m) => ({ role: m.role === 'assistant' ? 'assistant' : 'user', content: m.content }));
  messages.push({ role: 'user', content: userText });
  const res = await fetch('https://api.anthropic.com/v1/messages', {
    method: 'POST',
    headers: {
      'content-type': 'application/json',
      'x-api-key': env.ANTHROPIC_API_KEY,
      'anthropic-version': '2023-06-01',
    },
    body: JSON.stringify({
      model,
      max_tokens: 500,
      system: STORE_SYSTEM_PROMPT + contextNote,
      messages,
    }),
  });
  if (!res.ok) throw new Error(`anthropic ${res.status}: ${(await res.text()).slice(0, 200)}`);
  const data = await res.json();
  const blocks = data && Array.isArray(data.content) ? data.content : [];
  const text = blocks.map((b) => (b && b.text) || '').join('');
  return text || null;
}

// --- Graph API senders ---
async function sendMessenger(env, psid, text) {
  const res = await fetch(`${GRAPH}/me/messages?access_token=${encodeURIComponent(env.FB_PAGE_ACCESS_TOKEN)}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ recipient: { id: psid }, message: { text } }),
  });
  if (!res.ok) console.error(`send message failed: ${res.status} ${(await res.text()).slice(0, 200)}`);
}

async function replyToComment(env, commentId, text) {
  const res = await fetch(`${GRAPH}/${commentId}/comments?access_token=${encodeURIComponent(env.FB_PAGE_ACCESS_TOKEN)}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ message: text }),
  });
  if (!res.ok) console.error(`comment reply failed: ${res.status} ${(await res.text()).slice(0, 200)}`);
}
