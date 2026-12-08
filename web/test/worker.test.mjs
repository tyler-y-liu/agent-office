// Why these matter: this page can make the Mac run things with full
// permissions. Nobody may reach it without signing in (or without the upstream
// header when it sits behind another site); with nothing configured it stays
// shut; the bridge gets in only with its token; the page can only send the
// listed operations; and the page must be able to tell "not sent" from "not
// known" when the Mac drops.
// Run: node --test test/worker.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import worker, { OfficeRelay } from '../src/worker.js';

const ORIGIN = 'https://office.example.com';
const ASSETS = { fetch: async (req) => new Response('ASSET ' + new URL(req.url).pathname, { headers: { 'Content-Type': 'text/html' } }) };

function fakeRelay() {
  const seen = [];
  return {
    seen,
    idFromName: (n) => n,
    get: () => ({ fetch: async (input, init) => { const r = new Request(input, init); seen.push({ path: new URL(r.url).pathname, body: r.method === 'POST' ? await r.text() : null }); return Response.json({ relayed: true }); } }),
  };
}

const env = (extra = {}) => ({ ASSETS, OFFICE_BRIDGE_TOKEN: 'bridge-token-xyz', OFFICE_PASSWORD: 'office pw', OFFICE_RELAY: fakeRelay(), ...extra });
const req = (path, { headers = {}, ...init } = {}) => new Request(ORIGIN + path, { headers: { Accept: 'text/html', ...headers }, ...init });
const signIn = (password, next = '/office/') => req('/login', { method: 'POST', body: new URLSearchParams({ password, next }), headers: { 'Content-Type': 'application/x-www-form-urlencoded' } });
async function cookie(e) { return (await worker.fetch(signIn('office pw'), e)).headers.get('Set-Cookie').split(';')[0]; }
const call = (e, body, headers = {}) => worker.fetch(req('/api/office/call', { method: 'POST', body: typeof body === 'string' ? body : JSON.stringify(body), headers: { 'Content-Type': 'application/json', 'Sec-Fetch-Site': 'same-origin', ...headers } }), e);

test('with neither a password nor an upstream secret, the office stays shut', async () => {
  const e = env({ OFFICE_PASSWORD: undefined });
  for (const path of ['/office/', '/api/office/state']) assert.equal((await worker.fetch(req(path), e)).status, 503, path);
  assert.equal((await worker.fetch(req('/login'), e)).status, 404, 'no sign-in to try');
  assert.equal(e.OFFICE_RELAY.seen.length, 0);
});

test('signed out, neither the page nor the API reaches the Mac', async () => {
  const e = env();
  const page = await worker.fetch(req('/office/'), e);
  assert.equal(page.status, 303);
  assert.match(page.headers.get('Location'), /^\/login\?next=/);
  assert.equal((await call(e, { op: 'dirs' })).status, 401);
  assert.equal((await worker.fetch(signIn('wrong'), e)).status, 401);
  const forged = 'office_session=' + (Date.now() + 1e9) + '.AAAA';
  assert.equal((await worker.fetch(req('/office/', { headers: { Cookie: forged } }), e)).status, 303);
  assert.equal(e.OFFICE_RELAY.seen.length, 0);
});

test('signed in, the page is served uncached and unframeable, and the cookie is locked down', async () => {
  const e = env();
  const res = await worker.fetch(signIn('office pw'), e);
  assert.match(res.headers.get('Set-Cookie'), /HttpOnly; Secure; SameSite=Strict/);
  const c = res.headers.get('Set-Cookie').split(';')[0];
  const page = await worker.fetch(req('/office/', { headers: { Cookie: c } }), e);
  assert.equal(await page.text(), 'ASSET /office/');
  assert.equal(page.headers.get('X-Frame-Options'), 'DENY');
  assert.equal(page.headers.get('Cache-Control'), 'no-store');
  const st = await worker.fetch(req('/api/office/state', { headers: { Cookie: c } }), e);
  assert.deepEqual(await st.json(), { relayed: true });
  assert.equal((await worker.fetch(req('/office/', { headers: { Cookie: c } }), env({ OFFICE_PASSWORD: 'changed' }))).status, 303, 'a new password signs everyone out');
});

test('after signing in it goes back to the conversation from the push link, and never off the page', async () => {
  const e = env();
  const hash = '#/c/' + encodeURIComponent('session-a/b 1');
  assert.equal((await worker.fetch(signIn('office pw', '/office/' + hash), e)).headers.get('Location'), '/office/' + hash);
  for (const next of ['https://evil.example/', '//evil.example/office/', '/office//evil.example', '/menu/']) {
    assert.equal((await worker.fetch(signIn('office pw', next), e)).headers.get('Location'), '/office/', next);
  }
});

test('behind another site, only its header opens the office: a password cookie or a stray route does not', async () => {
  const e = env({ OFFICE_UPSTREAM_SECRET: 'upstream-secret' });
  const c = await cookie(env());
  assert.equal((await worker.fetch(req('/office/'), e)).status, 503);
  assert.equal((await worker.fetch(req('/office/', { headers: { Cookie: c } }), e)).status, 503);
  assert.equal((await worker.fetch(req('/office/', { headers: { 'X-Office-Upstream': 'wrong' } }), e)).status, 503);
  assert.equal((await worker.fetch(req('/login'), e)).status, 404, 'no sign-in of its own to guess at');
  assert.equal(e.OFFICE_RELAY.seen.length, 0);
  const ok = { 'X-Office-Upstream': 'upstream-secret' };
  assert.equal(await (await worker.fetch(req('/office/', { headers: ok }), e)).text(), 'ASSET /office/');
  assert.equal((await call(e, { op: 'dirs' }, ok)).status, 200);
});

test('the page can only send listed operations, as same-origin JSON', async () => {
  const e = env({ OFFICE_UPSTREAM_SECRET: 's' });
  const h = { 'X-Office-Upstream': 's' };
  assert.equal((await call(e, { op: 'exec', args: { cmd: 'rm -rf /' } }, h)).status, 400);
  assert.equal((await call(e, { op: 'dispatch', args: {} }, { ...h, 'Sec-Fetch-Site': 'cross-site' })).status, 400);
  for (const op of ['queue', 'allow_resume', 'toString', '__proto__', ['stop']]) assert.equal((await call(e, { op }, h)).status, 400, String(op));
  assert.equal(e.OFFICE_RELAY.seen.length, 0);
  for (const op of ['dirs', 'dispatch', 'say', 'transcript', 'redirect', 'stop', 'finish', 'unarchive', 'cancel', 'op', 'stats', 'label']) assert.equal((await call(e, { op, args: { x: 1 } }, h)).status, 200, op);
  assert.deepEqual(JSON.parse(e.OFFICE_RELAY.seen[1].body), { op: 'dispatch', args: { x: 1 } });
});

test('the bridge gets in with its token only', async () => {
  const e = env();
  const c = await cookie(e);
  const ws = (headers) => req('/office-bridge', { headers: { Upgrade: 'websocket', ...headers } });
  assert.equal((await worker.fetch(ws({ Cookie: c }), e)).status, 401);
  assert.equal((await worker.fetch(ws({ Authorization: 'Bearer wrong' }), e)).status, 401);
  assert.equal((await worker.fetch(req('/office-bridge', { headers: { Authorization: 'Bearer bridge-token-xyz' } }), e)).status, 426);
  assert.equal(e.OFFICE_RELAY.seen.length, 0);
  assert.equal((await worker.fetch(ws({ Authorization: 'Bearer bridge-token-xyz' }), e)).status, 200);
  assert.equal(e.OFFICE_RELAY.seen[0].path, '/bridge');
  assert.equal((await worker.fetch(ws({ Authorization: 'Bearer bridge-token-xyz' }), env({ OFFICE_BRIDGE_TOKEN: undefined }))).status, 503);
});

test('a body over 64 KiB is refused while it is read, whatever Content-Length says; 8000 CJK characters still go', async () => {
  const e = env({ OFFICE_UPSTREAM_SECRET: 's' });
  const h = { 'X-Office-Upstream': 's' };
  const MAX = 64 * 1024;
  const body = (bytes) => { const empty = JSON.stringify({ op: 'say', args: { text: '' } }); return JSON.stringify({ op: 'say', args: { text: 'x'.repeat(bytes - empty.length) } }); };
  const send = (text, headers = {}, stream = false) => worker.fetch(req('/api/office/call', { method: 'POST', headers: { ...h, 'Content-Type': 'application/json', 'Sec-Fetch-Site': 'same-origin', ...headers },
    ...(stream ? { duplex: 'half', body: new Blob([text]).stream() } : { body: text }) }), e);
  assert.equal((await send(body(MAX))).status, 200);
  assert.equal((await send(body(MAX), {}, true)).status, 200);
  for (const [headers, stream] of [[{}, false], [{}, true], [{ 'Content-Length': '10' }, true]]) assert.equal((await send(body(MAX + 1), headers, stream)).status, 413);
  let pulled = 0;
  const endless = new ReadableStream({ pull(c) { pulled++; c.enqueue(new Uint8Array(16 * 1024)); } }, { highWaterMark: 0 });
  assert.equal((await worker.fetch(req('/api/office/call', { method: 'POST', duplex: 'half', body: endless, headers: { ...h, 'Content-Type': 'application/json', 'Sec-Fetch-Site': 'same-origin' } }), e)).status, 413);
  assert.ok(pulled < 20, `read ${pulled} chunks`);
  assert.equal(e.OFFICE_RELAY.seen.length, 2);
  const text = '汉'.repeat(8000);
  assert.equal((await send(JSON.stringify({ op: 'say', args: { text } }), {}, true)).status, 200);
  assert.equal((await send('{')).status, 400);
});

// ── relay：页面的请求经 Mac 的 socket 来回 ──
function fakeState(withSocket) {
  const store = new Map();
  const sent = [];
  const ws = { readyState: 1, send: (m) => sent.push(JSON.parse(m)), close() {} };
  return {
    sent, ws,
    state: {
      storage: {
        get: async (k) => store.get(k),
        put: async (k, v) => { if (typeof k === 'object') for (const [a, b] of Object.entries(k)) store.set(a, b); else store.set(k, v); },
      },
      getWebSockets: () => (withSocket ? [ws] : []),
    },
  };
}

test('Mac 没连上：状态显示离线，派活直接说电脑不在线', async () => {
  const { state } = fakeState(false);
  const r = new OfficeRelay(state, {});
  assert.equal((await (await r.fetch(new Request('https://relay/state'))).json()).online, false);
  const call = await r.fetch(new Request('https://relay/call', { method: 'POST', body: JSON.stringify({ op: 'dirs', args: {} }) }));
  assert.equal(call.status, 503);
  assert.match((await call.json()).error, /不在线/);
});

test('请求带着编号发给 Mac，Mac 的回执交回给发起的那个请求', async () => {
  const f = fakeState(true);
  const r = new OfficeRelay(f.state, {});
  await r.webSocketMessage(f.ws, JSON.stringify({ type: 'state', state: { agents: [{ session_id: 'a' }] } }));
  const st = await (await r.fetch(new Request('https://relay/state'))).json();
  assert.equal(st.online, true);
  assert.deepEqual(st.state, { agents: [{ session_id: 'a' }] });

  const pending = r.fetch(new Request('https://relay/call', { method: 'POST', body: JSON.stringify({ op: 'dispatch', args: { task: 'x' } }) }));
  await new Promise((ok) => setTimeout(ok, 0));
  const out = f.sent[0];
  assert.equal(out.type, 'req'); assert.equal(out.op, 'dispatch');
  await r.webSocketMessage(f.ws, JSON.stringify({ type: 'res', id: 'someone-else', ok: true, data: 1 }));
  await r.webSocketMessage(f.ws, JSON.stringify({ type: 'res', id: out.id, ok: false, error: '这个目录不在可派活的仓库里' }));
  const res = await pending;
  assert.equal(res.status, 502);
  assert.equal((await res.json()).error, '这个目录不在可派活的仓库里');
});

test('Mac 断线时，正在等回执的请求马上失败，不白等 45 秒', async () => {
  const f = fakeState(true);
  const r = new OfficeRelay(f.state, {});
  const pending = r.fetch(new Request('https://relay/call', { method: 'POST', body: JSON.stringify({ op: 'dirs', args: {} }) }));
  await new Promise((ok) => setTimeout(ok, 0));
  const t0 = Date.now();
  await r.webSocketClose(f.ws, 1006);
  const res = await pending;
  assert.ok(Date.now() - t0 < 1000);
  assert.equal(res.status, 502);
  assert.match((await res.json()).error, /断了/);
  assert.equal(r.pending.size, 0);
});

test('回执到了就从等待表里清掉；太大的快照不存，并说出原因', async () => {
  const f = fakeState(true);
  const r = new OfficeRelay(f.state, {});
  const pending = r.fetch(new Request('https://relay/call', { method: 'POST', body: JSON.stringify({ op: 'dirs', args: {} }) }));
  await new Promise((ok) => setTimeout(ok, 0));
  await r.webSocketMessage(f.ws, JSON.stringify({ type: 'res', id: f.sent[0].id, ok: true, data: { dirs: [] } }));
  assert.equal((await pending).status, 200);
  assert.equal(r.pending.size, 0);
  await r.webSocketMessage(f.ws, JSON.stringify({ type: 'state', state: { agents: [{ x: 'y'.repeat(600 * 1024) }] } }));
  const st = await (await r.fetch(new Request('https://relay/state'))).json();
  assert.match(st.stateError, /太大/);
});

const callRelay = async (r, op = 'stop') => {
  const pending = r.fetch(new Request('https://relay/call', { method: 'POST', body: JSON.stringify({ op, args: {} }) }));
  await new Promise((ok) => setTimeout(ok, 0));
  return pending;
};

test('Mac 拒绝时，原因和失败回执原样交给页面：只剩一句话的话，页面不知道停没停、能不能重试', async () => {
  const f = fakeState(true);
  const r = new OfficeRelay(f.state, {});
  const pending = callRelay(r, 'redirect');
  await new Promise((ok) => setTimeout(ok, 5));
  const detail = { ok: false, code: 'resumes_agents', retry: 'new_op', final: { run: 'stopped', note: '子代理会恢复' } };
  await r.webSocketMessage(f.ws, JSON.stringify({ type: 'res', id: f.sent[0].id, ok: false, error: '没发', detail }));
  const res = await pending;
  assert.equal(res.status, 502);
  assert.deepEqual(await res.json(), { error: '没发', detail, from: 'mac' });
});

test('页面要能分清「肯定没送到」和「不知道」：没连上是 offline，断开是 disconnected，超时是 timeout', async (t) => {
  const off = new OfficeRelay(fakeState(false).state, {});
  const r0 = await callRelay(off);
  assert.equal(r0.status, 503);
  assert.equal((await r0.json()).code, 'offline');

  for (const cut of [(r, f) => r.webSocketClose(f.ws, 1006), (r, f) => r.webSocketError(f.ws)]) {
    const f = fakeState(true);
    const r = new OfficeRelay(f.state, {});
    const pending = callRelay(r);
    await new Promise((ok) => setTimeout(ok, 5));
    await cut(r, f);
    const j = await (await pending).json();
    assert.equal(j.code, 'disconnected');
    assert.equal(j.from, undefined, '断线不是 Mac 的答复');
  }

  const f2 = fakeState(true);
  f2.ws.send = () => { throw new Error('closing'); };
  assert.equal((await (await callRelay(new OfficeRelay(f2.state, {}))).json()).code, 'disconnected');

  t.mock.timers.enable({ apis: ['setTimeout'] });
  const r3 = new OfficeRelay(fakeState(true).state, {});
  const slow = r3.fetch(new Request('https://relay/call', { method: 'POST', body: JSON.stringify({ op: 'stop', args: {} }) }));
  for (let i = 0; i < 20 && !r3.pending.size; i++) await Promise.resolve();
  t.mock.timers.tick(45_000);
  const j3 = await (await slow).json();
  assert.equal(j3.code, 'timeout');
  assert.equal(j3.from, undefined);
});

test('Mac 的回执想冒充中转的 code 也不行：offline 会让页面以为肯定没送到', async () => {
  const f = fakeState(true);
  const r = new OfficeRelay(f.state, {});
  const pending = callRelay(r);
  await new Promise((ok) => setTimeout(ok, 5));
  await r.webSocketMessage(f.ws, JSON.stringify({ type: 'res', id: f.sent[0].id, ok: false, error: 'x', code: 'offline' }));
  assert.equal((await (await pending).json()).code, undefined);
});

