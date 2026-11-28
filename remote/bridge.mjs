#!/usr/bin/env node
// The office's way out to the web page: one outbound WebSocket to the relay,
// nothing listening on this Mac. It uploads remote-state.json when the office
// rewrites it and runs what the page asks: list directories, dispatch, reply
// to a session, read a transcript. The Mac decides what is allowed; the page
// is never trusted with a path or a session it was not offered.
//
// Config (env, or ~/.config/agent-office/remote.env as KEY=value lines):
//   AGENT_OFFICE_REMOTE_URL    wss://…/office-bridge
//   AGENT_OFFICE_REMOTE_TOKEN  the relay's OFFICE_BRIDGE_TOKEN
//   AGENT_OFFICE_REMOTE_ROOTS  colon-separated folders whose repos may be used (default ~/code/personal),
//                              found up to three levels down
//   AGENT_OFFICE_REMOTE_EXCLUDE colon-separated folders under them that are off limits (read-only checkouts)
//   AGENT_OFFICE_BIN           the agent-office binary (default ~/.cargo/bin/agent-office)

import { execFile } from 'node:child_process';
import { readFileSync, readdirSync, statSync, existsSync, openSync, readSync, closeSync } from 'node:fs';
import { homedir, userInfo } from 'node:os';
import { join, resolve, basename, dirname } from 'node:path';
import { pathToFileURL } from 'node:url';

const HOME = homedir();
export const HOSTS = ['claude', 'dsh', 'cursor'];
export const ROLES = ['product', 'ux', 'architect', 'frontend', 'backend', 'qa', 'devops', 'reviewer'];
const TASK_MAX = 8000;
// agent-office rewrites the snapshot at least every 30 s; older than this, it is not running.
const STALE_MS = 95_000;
const TRANSCRIPT_TAIL = 2 << 20;

const paths = (v) => v.split(':').filter(Boolean).map((p) => resolve(p.replace(/^~(?=\/|$)/, HOME)));

export function loadConfig(env = process.env, file = join(HOME, '.config/agent-office/remote.env')) {
  const fromFile = {};
  if (existsSync(file)) {
    for (const line of readFileSync(file, 'utf8').split('\n')) {
      const m = line.match(/^\s*([A-Z_]+)\s*=\s*(.*?)\s*$/);
      if (m) fromFile[m[1]] = m[2].replace(/^["']|["']$/g, '');
    }
  }
  const get = (k) => env[k] || fromFile[k] || '';
  return {
    url: get('AGENT_OFFICE_REMOTE_URL'),
    token: get('AGENT_OFFICE_REMOTE_TOKEN'),
    roots: paths(get('AGENT_OFFICE_REMOTE_ROOTS') || join(HOME, 'code/personal')),
    exclude: paths(get('AGENT_OFFICE_REMOTE_EXCLUDE')),
    bin: get('AGENT_OFFICE_BIN') || join(HOME, '.cargo/bin/agent-office'),
    socket: get('AGENT_OFFICE_SOCKET'),
    state: join(get('AGENT_OFFICE_SOCKET') ? resolve(get('AGENT_OFFICE_SOCKET'), '..') : `/tmp/agent-office-${userInfo().uid}`, 'remote-state.json'),
  };
}

function run(bin, args, opts = {}) {
  return new Promise((ok) => {
    execFile(bin, args, { timeout: 60_000, maxBuffer: 4 << 20, ...opts }, (err, stdout, stderr) => ok({ err, stdout: String(stdout), stderr: String(stderr) }));
  });
}

// ── directories ──────────────────────────────────────────────────────────
// A repository is a folder with a .git in it, up to three levels under a
// root (~/code/work/hkchat/x); the walk stops at a repository and skips
// what is excluded. Its linked worktrees come along, since a role is often
// meant to work in one. Names are the path under the root: with a whole
// ~/code there are dozens of repos, and `toolhub` alone says too little.
const DEPTH = 3;
const SKIP = new Set(['node_modules', 'worktrees', 'target', 'dist', 'build', 'vendor']);

function findRepos(root, exclude) {
  const found = [];
  const walk = (dir, depth) => {
    if (exclude.some((x) => dir === x || dir.startsWith(x + '/'))) return;
    let git = null;
    try { git = statSync(join(dir, '.git')); } catch {}
    // A worktree has a .git file; it is listed under its repository instead.
    if (git?.isDirectory()) return found.push({ path: dir, mtime: git.mtimeMs });
    if (git || depth === DEPTH) return;
    let names = [];
    try { names = readdirSync(dir, { withFileTypes: true }); } catch { return; }
    for (const n of names) if (n.isDirectory() && !n.name.startsWith('.') && !SKIP.has(n.name)) walk(join(dir, n.name), depth + 1);
  };
  walk(root, 0);
  return found;
}

export async function listDirs(roots, git = 'git', exclude = []) {
  const out = [];
  const seen = new Set();
  const add = (d) => { if (!seen.has(d.path) && !exclude.some((x) => d.path === x || d.path.startsWith(x + '/'))) { seen.add(d.path); out.push(d); } };
  for (const root of roots) {
    const repos = findRepos(root, exclude);
    const lists = await Promise.all(repos.map((r) => run(git, ['-C', r.path, 'worktree', 'list', '--porcelain'], { timeout: 5000 })));
    repos.forEach(({ path: repo, mtime }, i) => {
      const name = repo === root ? basename(repo) : repo.slice(root.length + 1);
      const trees = parseWorktrees(lists[i].stdout);
      const main = trees.find((t) => t.path === repo);
      add({ path: repo, name, branch: main?.branch || '', worktree: false, mtime });
      for (const t of trees) {
        if (t.path !== repo && !t.bare && existsSync(t.path)) add({ path: t.path, name: `${name} · ${basename(t.path)}`, branch: t.branch, worktree: true, mtime });
      }
    });
  }
  return out.sort((a, b) => b.mtime - a.mtime || a.name.localeCompare(b.name));
}

export function parseWorktrees(text) {
  const trees = [];
  let cur = null;
  for (const line of text.split('\n')) {
    if (line.startsWith('worktree ')) trees.push((cur = { path: line.slice(9), branch: '', bare: false }));
    else if (cur && line.startsWith('branch ')) cur.branch = line.slice(7).replace(/^refs\/heads\//, '');
    else if (cur && line === 'bare') cur.bare = true;
  }
  return trees;
}

// ── checks: the page asks, the Mac decides ─────────────────────────────────
export function checkDispatch(args, dirs) {
  const { host, role, dir, task } = args || {};
  if (!HOSTS.includes(host)) return `不认识的宿主：${host}`;
  if (role !== 'auto' && !ROLES.includes(role)) return `不认识的角色：${role}`;
  if (!dirs.some((d) => d.path === dir)) return '这个目录不在可派活的仓库里';
  if (typeof task !== 'string' || !task.trim()) return '任务是空的';
  if (task.length > TASK_MAX) return `任务太长（最多 ${TASK_MAX} 字）`;
  return null;
}

const SAY_HOST = { 'claude-code': 'claude', claude: 'claude', cursor: 'cursor' };
const SOURCE_OF = { claude: 'claude-code', cursor: 'cursor', dsh: 'dsh' };

// The sessions a dispatch started (`dispatched.jsonl`, one JSON per line).
// A headless Cursor run leaves the office when it finishes; this is how its
// conversation stays reachable.
export function parseLedger(text, limit = 30) {
  const rows = [];
  for (const line of (text || '').split('\n')) {
    try { const r = JSON.parse(line); if (r?.session_id) rows.push(r); } catch {}
  }
  return rows.slice(-limit).reverse();
}

const under = (dir, top) => dir === top || dir.startsWith(top + '/');
export const within = (dir, roots, exclude = []) => typeof dir === 'string' && roots.some((r) => under(dir, r)) && !exclude.some((x) => under(dir, x));

// A session the page may talk to: a top-level one the office is showing now,
// or one a dispatch started. Its directory is its own, the one it was
// dispatched into when there is one (the live cwd follows every `cd`); the
// page never names one. `state.stale` means the office stopped: its sessions
// are not live, whatever the last snapshot says.
export function findSession(state, sessionId, ledger = []) {
  const live = state?.stale ? null : (state?.agents || []).find((a) => a.session_id === sessionId && !a.parent);
  const row = ledger.find((r) => r.session_id === sessionId);
  if (!live && !row) return null;
  return {
    session_id: sessionId,
    source: live?.source || SOURCE_OF[row.host] || row.host,
    cwd: row?.dir || live.cwd,
    task: row?.task || '',
    group: live?.group || 'ended',
  };
}

export function checkSay(args, state, ledger = [], roots = [], exclude = []) {
  const s = findSession(state, args?.session_id, ledger);
  if (!s) return { error: '办公室里没有这个会话（可能已经结束）' };
  // The same reach as a dispatch: only the repositories under the roots, not
  // a work checkout or a session someone opened elsewhere by hand.
  if (!within(s.cwd, roots, exclude)) return { error: '这个会话不在可派活的仓库里，网页上只能看，不能接着聊' };
  // A second turn on a session mid-turn runs two agents on one context.
  if (s.group === 'working' || s.group === 'stuck') return { error: '它还在干这一轮，等它做完或卡住提醒你之后再说' };
  const host = SAY_HOST[s.source];
  if (!host) return { error: `${s.source} 的会话不能从网页续聊，请在它自己的 app 里回复` };
  if (typeof args.text !== 'string' || !args.text.trim()) return { error: '消息是空的' };
  if (args.text.length > TASK_MAX) return { error: `消息太长（最多 ${TASK_MAX} 字）` };
  return { host, dir: s.cwd, session: s.session_id, text: args.text };
}

// ── transcripts ──────────────────────────────────────────────────────────
// The end of a file: a long session's jsonl runs to tens of MB, and the chat
// shows its last messages only.
export function readTail(file, max = TRANSCRIPT_TAIL) {
  const size = statSync(file).size;
  if (size <= max) return readFileSync(file, 'utf8');
  const fd = openSync(file, 'r');
  try {
    const buf = Buffer.alloc(max);
    readSync(fd, buf, 0, max, size - max);
    const text = buf.toString('utf8');
    return text.slice(text.indexOf('\n') + 1); // the first line is cut
  } finally { closeSync(fd); }
}

// Claude Code keeps one jsonl per session under ~/.claude/projects/<slug>/.
export function findTranscript(sessionId, base = join(process.env.CLAUDE_CONFIG_DIR || join(HOME, '.claude'), 'projects')) {
  if (!/^[0-9a-f-]+$/i.test(sessionId || '')) return null;
  let dirs = [];
  try { dirs = readdirSync(base); } catch { return null; }
  for (const d of dirs) {
    const f = join(base, d, `${sessionId}.jsonl`);
    if (existsSync(f)) return f;
  }
  return null;
}

const textOf = (content) => {
  if (typeof content === 'string') return content;
  if (!Array.isArray(content)) return '';
  return content.filter((c) => c?.type === 'text').map((c) => c.text).join('\n');
};

// What a person reads in the chat: their prompts and the agent's replies,
// with a line per tool call so a long silence is not a mystery. Claude Code's
// jsonl and cursor-agent's stream-json log share this shape. A dispatch's
// first prompt carries the role card; `task` shows what was asked instead.
export function parseTranscript(text, limit = 80, task = '') {
  const msgs = [];
  for (const line of text.split('\n')) {
    if (!line.trim()) continue;
    let e;
    try { e = JSON.parse(line); } catch { continue; }
    if (e.isSidechain || e.isMeta) continue;
    const m = e.message;
    if (e.type === 'user' && m) {
      // Tool results and command echoes (`<command-name>…`) are not something anyone typed.
      const typed = typeof m.content === 'string' || (Array.isArray(m.content) && m.content.every((c) => c?.type === 'text'));
      const t = textOf(m.content).trim();
      if (typed && t && !t.startsWith('<')) msgs.push({ who: 'you', text: task && t.startsWith('[office:') ? task : t, at: e.timestamp || '' });
    } else if (e.type === 'tool_call' && e.subtype === 'started' && e.tool_call) {
      const [name, call] = Object.entries(e.tool_call)[0] || [];
      if (name) msgs.push({ who: 'tool', text: toolLine({ name: name.replace(/ToolCall$/, ''), input: { ...call?.args, description: call?.description } }), at: '' });
    } else if (e.type === 'assistant' && Array.isArray(m?.content)) {
      for (const c of m.content) {
        if (c.type === 'text' && c.text.trim()) msgs.push({ who: 'agent', text: c.text.trim(), at: e.timestamp || '' });
        else if (c.type === 'tool_use') msgs.push({ who: 'tool', text: toolLine(c), at: e.timestamp || '' });
      }
    }
  }
  // Runs of tool lines fold into one, so the replies stay on screen.
  const folded = [];
  for (const m of msgs) {
    const last = folded[folded.length - 1];
    if (m.who === 'tool' && last?.who === 'tool') { last.count = (last.count || 1) + 1; last.text = m.text; }
    else folded.push({ ...m });
  }
  return folded.slice(-limit);
}

function toolLine(c) {
  const i = c.input || {};
  const what = i.description || i.command || i.file_path || i.pattern || i.url || i.prompt || '';
  return `${c.name}${what ? ' · ' + String(what).split('\n')[0].slice(0, 80) : ''}`;
}

// ── handling a request ───────────────────────────────────────────────────
// A retry of a dispatch or a reply that timed out on the page carries the
// same client id: answer with the first run's result instead of starting a
// second agent.
const seenCalls = new Map();
export function once(key, run) {
  if (typeof key !== 'string' || !key) return run();
  for (const [k, v] of seenCalls) if (Date.now() - v.at > 30 * 60_000) seenCalls.delete(k);
  const hit = seenCalls.get(key);
  if (hit) return hit.p;
  const p = run();
  seenCalls.set(key, { at: Date.now(), p });
  // A refusal (bad dir, empty task) is not a run; let a corrected retry through.
  p.catch(() => seenCalls.delete(key));
  return p;
}

export async function handle(op, args, ctx) {
  if (op === 'dirs') return { dirs: (await listDirs(ctx.cfg.roots, 'git', ctx.cfg.exclude)).map(({ mtime, ...d }) => d) };
  const env = ctx.cfg.socket ? { env: { ...process.env, AGENT_OFFICE_SOCKET: ctx.cfg.socket } } : {};
  if (op === 'dispatch') {
    return once(args?.client_id, async () => {
      const dirs = await listDirs(ctx.cfg.roots, 'git', ctx.cfg.exclude);
      const bad = checkDispatch(args, dirs);
      if (bad) throw new Error(bad);
      const roleArgs = args.role === 'auto' ? ['--auto'] : ['--role', args.role];
      const { stdout, stderr } = await run(ctx.cfg.bin, ['dispatch', '--submit', '--agent', args.host, ...roleArgs, '--dir', args.dir, '--', args.task], env);
      return receipt(stdout, stderr);
    });
  }
  if (op === 'say') {
    return once(args?.client_id, async () => {
      const s = checkSay(args, ctx.state(), ctx.ledger(), ctx.cfg.roots, ctx.cfg.exclude);
      if (s.error) throw new Error(s.error);
      const { err, stdout, stderr } = await run(ctx.cfg.bin, ['say', '--host', s.host, '--session', s.session, '--dir', s.dir, '--', s.text], env);
      if (err) throw new Error(lastLine(stderr) || lastLine(stdout) || '续聊失败');
      return receipt(stdout, stderr);
    });
  }
  if (op === 'transcript') {
    const s = findSession(ctx.state(), args?.session_id, ctx.ledger());
    if (!s) throw new Error('办公室里没有这个会话');
    if (!within(s.cwd, ctx.cfg.roots, ctx.cfg.exclude)) return { messages: [], note: '这个会话不在可派活的仓库里，网页上只看摘要' };
    const host = SAY_HOST[s.source];
    const f = host === 'claude' ? findTranscript(s.session_id)
      : host === 'cursor' && /^[0-9a-f-]+$/i.test(s.session_id) ? join(dirname(ctx.cfg.state), `cursor-${s.session_id}.log`) : null;
    if (!f || !existsSync(f)) return { messages: [], note: `${s.source} 的对话记录这里读不到，只能看摘要` };
    return { messages: parseTranscript(readTail(f), 80, s.task || '') };
  }
  throw new Error(`不认识的操作：${op}`);
}

const lastLine = (t) => (t || '').trim().split('\n').filter(Boolean).pop() || '';

function receipt(stdout, stderr) {
  const line = lastLine(stdout);
  let r;
  try { r = JSON.parse(line); } catch { throw new Error(lastLine(stderr) || line || '没有回执'); }
  if (!r.ok) throw new Error(r.error || '失败');
  return r;
}

// ── the connection ───────────────────────────────────────────────────────
function main() {
  const cfg = loadConfig();
  if (!cfg.url || !cfg.token) {
    console.error('agent-office bridge：缺 AGENT_OFFICE_REMOTE_URL 或 AGENT_OFFICE_REMOTE_TOKEN');
    process.exit(2);
  }
  let state = null;
  let stateText = '';
  const ledgerFile = join(dirname(cfg.state), 'dispatched.jsonl');
  const ledger = () => { try { return parseLedger(readFileSync(ledgerFile, 'utf8')); } catch { return []; } };
  let ledgerText = '';
  let ws = null;
  let backoff = 1000;
  let stale = null;
  const readState = () => {
    let changed = false;
    try {
      const t = readFileSync(cfg.state, 'utf8');
      if (t !== stateText) { state = JSON.parse(t); stateText = t; changed = true; }
    } catch {}
    let age = Infinity;
    try { age = Date.now() - statSync(cfg.state).mtimeMs; } catch {}
    const isStale = age > STALE_MS;
    if (isStale !== stale) { stale = isStale; changed = true; }
    if (state) state.stale = stale;
    let l = '';
    try { l = readFileSync(ledgerFile, 'utf8'); } catch {}
    if (l !== ledgerText) { ledgerText = l; changed = true; }
    return changed;
  };
  const send = (o) => { if (ws?.readyState === 1) ws.send(JSON.stringify(o)); };
  // What dispatches started rides along, so the page can list one that has
  // already left the office.
  const pushState = () => send({ type: 'state', state: state && { ...state, recent: parseLedger(ledgerText) }, at: Date.now() });

  // One reconnect per socket, whichever of close, error or the watchdog
  // notices first. A handshake refused at startup (the relay answering 503)
  // once left the bridge with neither event and no retry, connected to nothing.
  const retry = (sock, why) => {
    if (sock.retried) return;
    sock.retried = true;
    try { sock.close(); } catch {}
    console.log(`bridge: ${why}; retry in ${backoff / 1000}s`);
    setTimeout(connect, backoff);
    backoff = Math.min(backoff * 2, 60_000);
  };
  const connect = () => {
    // Node's WebSocket (undici) takes headers; the token never rides in the URL, where logs keep it.
    const sock = (ws = new WebSocket(cfg.url, { headers: { Authorization: `Bearer ${cfg.token}` } }));
    setTimeout(() => { if (sock.readyState !== 1) retry(sock, 'no connection after 15s'); }, 15_000);
    sock.onopen = () => { backoff = 1000; console.log('bridge: connected'); readState(); pushState(); };
    sock.onmessage = async (ev) => {
      let msg;
      try { msg = JSON.parse(ev.data); } catch { return; }
      if (msg.type !== 'req') return;
      try {
        const data = await handle(msg.op, msg.args, { cfg, state: () => (readState(), state), ledger });
        send({ type: 'res', id: msg.id, ok: true, data });
      } catch (e) {
        send({ type: 'res', id: msg.id, ok: false, error: String(e.message || e) });
      }
    };
    sock.onclose = (ev) => retry(sock, `closed (${ev.code})`);
    sock.onerror = () => retry(sock, 'error');
  };
  // A socket that went quiet-closed without telling anyone is caught here too.
  setInterval(() => { if (ws && ws.readyState === 3) retry(ws, 'found closed'); }, 30_000);
  setInterval(() => { if (readState()) pushState(); }, 1000);
  // A heartbeat both ways: the relay marks the office offline when these stop.
  setInterval(() => send({ type: 'ping', at: Date.now() }), 25_000);
  connect();
}

if (import.meta.url === pathToFileURL(process.argv[1] || '').href) main();
