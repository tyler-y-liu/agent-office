// agent-office on the web: see the Mac's office, dispatch roles, talk to
// sessions, from a phone. The Mac opens no port: its bridge
// (remote/bridge.mjs) dials out to /office-bridge with OFFICE_BRIDGE_TOKEN and
// hangs on the OfficeRelay Durable Object; the page's calls go through it.
//
// Who may open the page is one of two, and with neither set it stays shut:
// - OFFICE_PASSWORD: its own sign-in at /login, a signed cookie for 30 days.
// - OFFICE_UPSTREAM_SECRET: it sits behind another Worker's sign-in, which
//   forwards through a service binding and adds X-Office-Upstream. The header,
//   not the missing route, is what lets a request in: a route added by
//   mistake must not open the office.
// The page can only send the operations in OPS; the Mac still decides what
// each one may touch.

import { OfficeRelay } from './relay.js';

export { OfficeRelay };

const OPS = new Set(['dirs', 'dispatch', 'say', 'transcript', 'redirect', 'stop', 'finish', 'unarchive', 'cancel', 'op', 'stats', 'label']);
const BODY_MAX = 64 * 1024; // 8000 CJK characters, escaped, still fit
const COOKIE = 'office_session';
const SESSION_DAYS = 30;

const SEC = {
  'X-Robots-Tag': 'noindex, nofollow',
  'Referrer-Policy': 'same-origin',
  'X-Content-Type-Options': 'nosniff',
  'Strict-Transport-Security': 'max-age=31536000',
};
const enc = new TextEncoder();

const json = (data, status = 200) => new Response(JSON.stringify(data), { status, headers: { 'Content-Type': 'application/json; charset=utf-8', 'Cache-Control': 'no-store', ...SEC } });
const text = (body, status) => new Response(body, { status, headers: { 'Content-Type': 'text/plain; charset=utf-8', 'Cache-Control': 'no-store', ...SEC } });

// Constant time, so a wrong token says nothing about how close it was.
export function same(a, b) {
  const x = enc.encode(a), y = enc.encode(b);
  let diff = x.length ^ y.length;
  for (let i = 0; i < Math.max(x.length, y.length); i++) diff |= (x[i] ?? 0) ^ (y[i] ?? 0);
  return diff === 0;
}

const sameOriginJson = (req) => {
  const site = req.headers.get('Sec-Fetch-Site');
  return !(site && site !== 'same-origin') && (req.headers.get('Content-Type') || '').startsWith('application/json');
};

// No cache, no framing: the page can make the Mac run things.
export function guarded(res) {
  const out = new Response(res.body, res);
  for (const [k, v] of Object.entries(SEC)) out.headers.set(k, v);
  out.headers.set('Cache-Control', 'no-store');
  out.headers.set('X-Frame-Options', 'DENY');
  out.headers.set('Content-Security-Policy', "frame-ancestors 'none'");
  return out;
}

async function limited(env, key) {
  return !!env.OFFICE_LIMIT && !(await env.OFFICE_LIMIT.limit({ key })).success;
}

// Counts as it reads and stops at `max`: Content-Length may be missing or false.
async function readUpTo(req, max) {
  const parts = [];
  let size = 0;
  for (const reader = req.body?.getReader(); reader;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > max) { await reader.cancel().catch(() => {}); return null; }
    parts.push(value);
  }
  return new Blob(parts).text();
}

const b64 = (buf) => btoa(String.fromCharCode(...new Uint8Array(buf))).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');

// Keyed by the password itself, so changing it signs everyone out.
async function sign(password, value) {
  const key = await crypto.subtle.importKey('raw', enc.encode('agent-office:' + password), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
  return b64(await crypto.subtle.sign('HMAC', key, enc.encode(value)));
}

function readCookie(req, name) {
  for (const part of (req.headers.get('Cookie') || '').split(';')) {
    const i = part.indexOf('=');
    if (i > 0 && part.slice(0, i).trim() === name) return part.slice(i + 1).trim();
  }
  return null;
}

async function signedIn(req, env) {
  const c = readCookie(req, COOKIE);
  const [exp, mac] = (c || '').split('.');
  if (!exp || !mac || !(Number(exp) > Date.now())) return false;
  return same(mac, await sign(env.OFFICE_PASSWORD, exp));
}

/** 'open', 'login' (needs to sign in), or 'shut' (not configured). */
async function access(req, env) {
  if (env.OFFICE_UPSTREAM_SECRET) {
    return same(req.headers.get('X-Office-Upstream') || '', env.OFFICE_UPSTREAM_SECRET) ? 'open' : 'shut';
  }
  if (env.OFFICE_PASSWORD) return (await signedIn(req, env)) ? 'open' : 'login';
  return 'shut';
}

// Back to the conversation the sign-in interrupted, but never off this page.
const safeNext = (next) => (typeof next === 'string' && next.startsWith('/office/') && !next.startsWith('/office//') ? next : '/office/');

const LOGIN_PAGE = (next, wrong) => `<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><meta name="robots" content="noindex"><title>agent-office</title>
<style>body{font:16px/1.5 system-ui,sans-serif;background:#12142A;color:#E6E8F7;display:grid;place-items:center;min-height:100vh;margin:0}form{display:grid;gap:12px;width:min(320px,90vw)}input,button{font:inherit;padding:10px 12px;border-radius:10px;border:1px solid #3a3d63;background:#1c1f3d;color:inherit}button{background:#F2C14E;color:#12142A;border:0;font-weight:600}p{margin:0;color:#ff8a8a}</style></head>
<body><form method="post" action="/login"><h1 style="margin:0;font-size:20px">agent-office</h1>${wrong ? '<p>密码不对 / Wrong password</p>' : ''}
<input type="password" name="password" autocomplete="current-password" autofocus required aria-label="password">
<input type="hidden" name="next" id="next" value="${next.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`)}"><button>进入 / Sign in</button></form>
<script>(function(){var n=document.getElementById('next'),h=location.hash;if(h&&n.value.indexOf('#')<0)n.value+=h})()</script></body></html>`;

async function login(req, env, url) {
  if (!env.OFFICE_PASSWORD || env.OFFICE_UPSTREAM_SECRET) return text('not found', 404);
  const html = (body, status = 200) => new Response(body, { status, headers: { 'Content-Type': 'text/html; charset=utf-8', 'Cache-Control': 'no-store', 'X-Frame-Options': 'DENY', ...SEC } });
  if (req.method === 'GET') return html(LOGIN_PAGE(safeNext(url.searchParams.get('next')), false));
  if (req.method !== 'POST') return text('method not allowed', 405);
  const ip = req.headers.get('CF-Connecting-IP') || 'unknown';
  if (await limited(env, 'login:' + ip)) return text('slow down', 429);
  const form = await req.formData().catch(() => null);
  const next = safeNext(form?.get('next'));
  if (!same(String(form?.get('password') ?? ''), env.OFFICE_PASSWORD)) return html(LOGIN_PAGE(next, true), 401);
  const exp = String(Date.now() + SESSION_DAYS * 86_400_000);
  const cookie = `${COOKIE}=${exp}.${await sign(env.OFFICE_PASSWORD, exp)}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=${SESSION_DAYS * 86_400}`;
  return new Response(null, { status: 303, headers: { Location: next, 'Set-Cookie': cookie, 'Cache-Control': 'no-store', ...SEC } });
}

const relay = (env) => env.OFFICE_RELAY.get(env.OFFICE_RELAY.idFromName('office'));

// Before any sign-in: only the Mac's bridge comes here, and it has a token.
async function bridge(req, env) {
  if (!env.OFFICE_BRIDGE_TOKEN || !env.OFFICE_RELAY) return text('office not configured', 503);
  if ((req.headers.get('Upgrade') || '').toLowerCase() !== 'websocket') return text('expected websocket', 426);
  if (!same(req.headers.get('Authorization') || '', 'Bearer ' + env.OFFICE_BRIDGE_TOKEN)) {
    if (await limited(env, 'bridge:' + (req.headers.get('CF-Connecting-IP') || 'unknown'))) return text('slow down', 429);
    return text('Unauthorized', 401);
  }
  return relay(env).fetch(new Request('https://relay/bridge', req));
}

async function api(req, env, url) {
  if (url.pathname === '/api/office/state' && req.method === 'GET') return guarded(await relay(env).fetch('https://relay/state'));
  if (url.pathname === '/api/office/call') {
    if (req.method !== 'POST' || !sameOriginJson(req)) return json({ error: 'bad request' }, 400);
    const raw = await readUpTo(req, BODY_MAX);
    if (raw === null) return json({ error: '内容太长了，没有发送' }, 413);
    let body;
    try { body = JSON.parse(raw); } catch { return json({ error: 'bad json' }, 400); }
    if (typeof body?.op !== 'string' || !OPS.has(body.op)) return json({ error: '不认识的操作' }, 400);
    return guarded(await relay(env).fetch('https://relay/call', { method: 'POST', body: JSON.stringify({ op: body.op, args: body.args ?? {} }) }));
  }
  return json({ error: 'not found' }, 404);
}

export default {
  async fetch(req, env) {
    const url = new URL(req.url);
    if (url.pathname === '/office-bridge') return bridge(req, env);
    if (url.pathname === '/login') return login(req, env, url);
    const isApi = url.pathname.startsWith('/api/office/');
    if (!isApi && url.pathname !== '/office' && !url.pathname.startsWith('/office/')) return text('not found', 404);
    if (!env.OFFICE_BRIDGE_TOKEN || !env.OFFICE_RELAY) return text('办公室还没设置（缺 OFFICE_BRIDGE_TOKEN）。The office is not set up yet.', 503);
    const gate = await access(req, env);
    if (gate === 'shut') return text('办公室没有开放：设 OFFICE_PASSWORD 或 OFFICE_UPSTREAM_SECRET。The office is closed.', 503);
    if (gate === 'login') {
      if (isApi) return text('Unauthorized', 401);
      return new Response(null, { status: 303, headers: { Location: '/login?next=' + encodeURIComponent(url.pathname), 'Cache-Control': 'no-store', ...SEC } });
    }
    if (isApi) return api(req, env, url);
    if (url.pathname === '/office') return new Response(null, { status: 303, headers: { Location: '/office/', ...SEC } });
    return guarded(await env.ASSETS.fetch(req));
  },
};
