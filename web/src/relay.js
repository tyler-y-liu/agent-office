// The relay: one Durable Object holding the Mac's single outbound WebSocket.
// The page's calls go to the Mac through it and the Mac's receipts come back
// the same way. Nothing listens on the Mac.

export const STATE_MAX = 512 * 1024; // a Durable Object value tops out at 2 MB; ~100 sessions are ~60 KB
export const CALL_TIMEOUT = 45_000; // a dispatch waits for the host to start and hand back a session id
const OFFLINE_AFTER = 70_000; // the bridge pings every 25 s: two missed means offline

// 一个实例（idFromName('office')）：同一时间只挂一台 Mac。
// 用可休眠的 WebSocket：没人看页面时它不占着运行时，Mac 的心跳把它叫醒、记一笔又睡。
export class OfficeRelay {
  constructor(state, env) { this.state = state; this.env = env; this.pending = new Map(); }

  // 最新连上、还开着的那条：重连时被顶掉的旧连接可能还在列表里
  bridge() { return this.state.getWebSockets('bridge').filter((w) => w.readyState === 1).pop() || null; }

  // 连接断了，等它回执的请求马上失败，不白等 45 秒。请求可能已经到了 Mac，所以是 disconnected（结果未知），不是没送到
  failPending(ws, error) {
    for (const [id, p] of this.pending) if (!ws || p.ws === ws) { this.pending.delete(id); p.resolve({ ok: false, error, code: 'disconnected' }); }
  }

  async fetch(req) {
    const url = new URL(req.url), st = this.state.storage;
    if (url.pathname === '/bridge') {
      // 新连接顶掉旧的：Mac 重连时旧 socket 可能还没被平台判死
      for (const old of this.state.getWebSockets('bridge')) { this.failPending(old, '连接被新的一条顶掉，请再试一次'); try { old.close(1000, 'replaced'); } catch {} }
      const [client, server] = Object.values(new WebSocketPair());
      this.state.acceptWebSocket(server, ['bridge']);
      await st.put('seen', Date.now());
      return new Response(null, { status: 101, webSocket: client });
    }
    if (url.pathname === '/state') {
      const [state, seen, at, stateError] = await Promise.all([st.get('state'), st.get('seen'), st.get('stateAt'), st.get('stateError')]);
      const online = !!this.bridge() && Date.now() - (seen || 0) < OFFLINE_AFTER;
      return Response.json({ online, seen: seen || null, at: at || null, state: state || null, stateError: stateError || null }, { headers: { 'Cache-Control': 'no-store' } });
    }
    if (url.pathname === '/call' && req.method === 'POST') {
      const ws = this.bridge();
      if (!ws) return Response.json({ error: '电脑不在线：Mac 上的 bridge 没连上', code: 'offline' }, { status: 503 });
      const { op, args } = await req.json();
      const id = crypto.randomUUID();
      const reply = new Promise((resolve) => {
        const timer = setTimeout(() => { this.pending.delete(id); resolve({ ok: false, error: '电脑 45 秒没回应：派活可能已经开工，先看状态再决定要不要重派', code: 'timeout' }); }, CALL_TIMEOUT);
        this.pending.set(id, { ws, resolve: (r) => { clearTimeout(timer); resolve(r); } });
      });
      try { ws.send(JSON.stringify({ type: 'req', id, op, args })); } catch { this.pending.delete(id); return Response.json({ error: '发不出去：连接刚断', code: 'disconnected' }, { status: 503 }); }
      const r = await reply;
      if (r.ok) return Response.json({ data: r.data });
      // code 只由中转给（这次请求到没到 Mac）；Mac 真的答了就标 from:'mac'，失败回执原样放 detail。页面靠这两样分清「没成」和「不知道成没成」
      return Response.json(r.type === 'res' ? { error: r.error, detail: r.detail, from: 'mac' } : { error: r.error, code: r.code }, { status: 502 });
    }
    return new Response('not found', { status: 404 });
  }

  async webSocketMessage(ws, raw) {
    let m;
    try { m = JSON.parse(typeof raw === 'string' ? raw : new TextDecoder().decode(raw)); } catch { return; }
    const st = this.state.storage;
    if (m.type === 'state') {
      // 太大的快照存不进去：记下原因让页面说出来，不要显示「在线」却一直是旧状态
      const big = JSON.stringify(m.state ?? null).length > STATE_MAX;
      await st.put(big ? { stateError: '状态太大没存下，Mac 上会话太多', seen: Date.now() } : { state: m.state, stateAt: Date.now(), stateError: null, seen: Date.now() });
    } else if (m.type === 'ping') await st.put('seen', Date.now());
    else if (m.type === 'res') {
      const p = this.pending.get(m.id);
      if (p) { this.pending.delete(m.id); p.resolve(m); }
    }
  }

  async webSocketClose(ws, code) {
    this.failPending(ws, 'Mac 的连接断了，请稍后再试');
    try { ws.close(code === 1006 ? 1000 : code, 'bye'); } catch {}
  }

  async webSocketError(ws) {
    this.failPending(ws, 'Mac 的连接出错了，请稍后再试');
  }
}
