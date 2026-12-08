#!/usr/bin/env node
// The office's way out to the web page: one outbound WebSocket to the relay,
// nothing listening on this Mac. It uploads remote-state.json when the office
// rewrites it and runs what the page asks: list directories, dispatch, reply
// to, stop, redirect or archive a dispatched session, cancel a queued reply,
// look up what became of an operation, read a transcript. The Mac decides what is allowed; the page
// is never trusted with a path or a session it was not offered.
//
// Config (env, or ~/.config/agent-office/remote.env as KEY=value lines):
//   AGENT_OFFICE_REMOTE_URL    wss://…/office-bridge
//   AGENT_OFFICE_REMOTE_TOKEN  the relay's OFFICE_BRIDGE_TOKEN
//   AGENT_OFFICE_REMOTE_ROOTS  colon-separated folders whose repos may be used (default ~/code/personal),
//                              found up to three levels down
//   AGENT_OFFICE_REMOTE_EXCLUDE colon-separated folders under them that are off limits (read-only checkouts)
//   AGENT_OFFICE_BIN           the agent-office binary (default ~/.cargo/bin/agent-office)

import { execFile, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync, readdirSync, statSync, lstatSync, fstatSync, existsSync, openSync, readSync, writeSync, fsyncSync, closeSync, mkdirSync, mkdtempSync, realpathSync, rmSync } from 'node:fs';
import { homedir, tmpdir, userInfo } from 'node:os';
import { join, resolve, basename, dirname } from 'node:path';
import { pathToFileURL } from 'node:url';

const HOME = homedir();
export const HOSTS = ['claude', 'dsh', 'cursor'];
export const ROLES = ['product', 'ux', 'architect', 'frontend', 'backend', 'qa', 'devops', 'reviewer'];
const TASK_MAX = 8000;
// agent-office rewrites the snapshot at least every 30 s; older than this, it is not running.
const STALE_MS = 95_000;
const TRANSCRIPT_CHUNK = 1 << 20;
const LONG_LINE = 1 << 20; // longer lines are not parsed, only sniffed
const LONG_HEAD = 2048;
const TRANSCRIPT_MAX_READ = 512 << 20; // one backward read stops here, marked truncated
const TRANSCRIPT_LIMIT = 200;
// In every `rev`: bump it when the reply's shape changes, or a page holding a
// rev from the old bridge keeps hearing `unchanged` and shows the old shape.
export const TRANSCRIPT_FORMAT = 4;
const TOOL_STEPS = 50; // per folded run: a loop of hundreds of calls stays one screen
const TRANSCRIPT_BYTES = 900_000; // under the relay's 1 MiB WebSocket message cap, with room for the envelope
// The whole `state` message: under the relay's 512 KB snapshot cap, which
// refuses a bigger one and leaves the page on an old office.
export const STATE_BYTES = 480 * 1024;
const RECENT = 30;
const ARCHIVED_MAX = 50;
// How long the page's request waits for the CLI. The CLI is never killed for
// being slow: between stopping a session and waking it, that would leave the
// task stopped with its message lost.
const CLI_WAIT_MS = 120_000;
const QUERY_WAIT_MS = 15_000;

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
    // The same rule as the Rust `state_dir()`, newest location first. The
    // /tmp one is where versions before it kept everything: until they are
    // gone, rows and snapshots can still appear there.
    stateDirs: get('AGENT_OFFICE_SOCKET') ? [resolve(get('AGENT_OFFICE_SOCKET'), '..')]
      : [join(HOME, '.config/agent-office/state'), `/tmp/agent-office-${userInfo().uid}`],
    dshHome: get('DSH_HOME') || join(HOME, '.dsh'),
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
  // git also lists worktrees outside the roots: offering one would let a
  // repository's metadata widen what the page may reach.
  const add = (d) => { if (!seen.has(d.path) && allowedDir(d.path, roots, exclude)) { seen.add(d.path); out.push(d); } };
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
// `plain` (a session with no role) only once the CLI is known to take it: an
// older one reads `--plain` as a word of the task.
export function checkDispatch(args, dirs, plain = false) {
  const { host, role, dir, task } = args || {};
  if (!HOSTS.includes(host)) return `不认识的宿主：${host}`;
  if (role === 'plain') {
    if (!plain) return 'Mac 上的 agent-office 还不支持直接对话，先更新它';
    // cursor-agent takes the prompt as an argument: a task like `- x` or
    // `logout` would run as an option or a subcommand.
    if (host !== 'claude') return '直接对话目前只支持 Claude';
  } else if (role !== 'auto' && !ROLES.includes(role)) return `不认识的角色：${role}`;
  if (!dirs.some((d) => d.path === dir)) return '这个目录不在可派活的仓库里';
  return badText(task, '任务');
}

function badText(text, what) {
  if (typeof text !== 'string' || !text.trim()) return `${what}是空的`;
  if (text.length > TASK_MAX) return `${what}太长（最多 ${TASK_MAX} 字）`;
  if (text.includes('\0')) return `${what}里有不能传给命令行的字符`;
  return null;
}

const SOURCE_OF = { claude: 'claude-code', cursor: 'cursor', dsh: 'dsh' };

// The sessions a dispatch started (`dispatched.jsonl`, one JSON per line),
// newest first. A headless Cursor run leaves the office when it finishes;
// this is how its conversation stays reachable. All of them: how many rows
// the page shows must not decide which tasks it may still act on.
export function parseLedger(text) {
  const rows = new Map();
  for (const line of (text || '').split('\n')) {
    try {
      const r = JSON.parse(line);
      if (typeof r?.session_id === 'string' && r.session_id && !rows.has(r.session_id)) rows.set(r.session_id, r);
    } catch {}
  }
  return [...rows.values()].reverse();
}

const readOr = (file, missing) => {
  try { return readFileSync(file, 'utf8'); } catch (e) {
    if (e.code === 'ENOENT') return missing;
    throw e; // an unreadable ledger is not an empty one
  }
};

// Rows only in the old place come from a CLI that started before the upgrade
// and finished after the import: newer than everything imported.
export function readLedger(dirs) {
  const [now, ...old] = dirs.map((d) => parseLedger(readOr(join(d, 'dispatched.jsonl'), '')));
  const have = new Set(now.map((r) => r.session_id));
  return [...old.flat().filter((r) => !have.has(r.session_id)), ...now];
}

// What the operation log says is archived, for a task the snapshot does not
// list: it carries only some of them, and none when the office never wrote one.
export function parseArchived(text) {
  const out = new Map();
  for (const line of (text || '').split('\n')) {
    let e;
    try { e = JSON.parse(line); } catch { continue; }
    if (e?.phase !== 'end' || e.receipt?.ok !== true) continue;
    const id = e.session_id || e.receipt.session_id;
    if (id && ['finish', 'unarchive', 'say', 'redirect'].includes(e.kind)) out.set(id, e.kind === 'finish');
  }
  return out;
}

// What pages before `tasks` list as ended. A row with no role is a copy an
// old `say` left behind, whether or not its source could be told.
export function recentRows(ledger, tasks = [], archived = new Map()) {
  const byId = new Map(tasks.map((t) => [t.session_id, t]));
  const hidden = (r) => byId.get(r.session_id)?.archived ?? archived.get(r.session_id) ?? false;
  return ledger.filter((r) => r.copy_of == null && byId.get(r.session_id)?.copy_of == null && r.role !== '' && !hidden(r)).slice(0, RECENT);
}

// The snapshot of whichever office wrote last: during the upgrade the window
// moves from the old directory to the new one.
export function pickSnapshot(dirs) {
  let best = null;
  for (const d of dirs) {
    const file = join(d, 'remote-state.json');
    try { const { mtimeMs } = statSync(file); if (!best || mtimeMs > best.mtimeMs) best = { file, mtimeMs }; } catch {}
  }
  return best;
}

const under = (dir, top) => dir === top || dir.startsWith(top + '/');
export const within = (dir, roots, exclude = []) => typeof dir === 'string' && roots.some((r) => under(dir, r)) && !exclude.some((x) => under(dir, x));

// `native` also settles letter case, which the Mac's file system ignores: an
// excluded checkout must not be reachable by spelling it differently.
const realPath = (p) => { try { return realpathSync.native(p); } catch { return null; } };

// Where an agent would really run. A name under a root can be a link to
// anywhere, so the target is what has to be allowed; one that cannot be
// resolved is refused. An exclusion counts by name and by target.
export function allowedDir(dir, roots, exclude = []) {
  if (typeof dir !== 'string' || !dir.startsWith('/')) return false;
  const real = realPath(dir);
  if (!real) return false;
  const off = exclude.flatMap((x) => [x, realPath(x)]).filter(Boolean);
  return within(real, roots.map(realPath).filter(Boolean), off) && !off.some((x) => under(resolve(dir), x));
}

// Reading a conversation: a finished task's worktree is often deleted, and
// its conversation stays readable.
// What is left of its path still has to be allowed.
function mayRead(dir, { roots, exclude }) {
  if (typeof dir !== 'string' || !dir.startsWith('/')) return false;
  const full = resolve(dir);
  let top = full;
  while (top !== '/' && !lstatSync(top, { throwIfNoEntry: false })) top = dirname(top);
  return allowedDir(top, roots, exclude) && !exclude.some((x) => under(full, x));
}

// A session the page may look at: a top-level one the office is showing now,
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

const UUID = /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
const TASK_OPS = ['say', 'redirect', 'stop', 'finish', 'unarchive', 'cancel'];
const WITH_TEXT = new Set(['say', 'redirect']);
const CAPS = { v: 2, ops: ['dispatch', ...TASK_OPS, 'op', 'queue', 'allow_resume', 'expect_turn', 'stats', 'label'] };
const PLAIN_CAPS = { ...CAPS, ops: [...CAPS.ops, 'plain'] };

// A refusal in the shape of the CLI's failure receipt (the page reads
// `detail`; a relay from before it passes only the message). `retry` says
// what is safe: new_op only when nothing can have been sent.
export class Refusal extends Error {
  constructor(op, args, code, error, retry, extra = {}) {
    super(error);
    const str = (v) => (typeof v === 'string' ? v.slice(0, 200) : null);
    this.detail = { ok: false, op: str(op), op_id: str(args?.client_id), task: null, session_id: str(args?.session_id), code, error, retry, final: null, ...extra };
  }
}

// Acting on a session needs its row in the ledger, whatever the snapshot
// says it can do: one opened by hand on the Mac is only there to look at.
// The row's directory is the one checked; the page never names one.
export function checkTask(op, args, ctx) {
  const no = (code, error) => { throw new Refusal(op, args, code, error, 'never'); };
  const id = args.session_id;
  if (typeof id !== 'string' || !id) no('bad_request', '没有会话 id');
  const row = ctx.ledger().find((r) => r.session_id === id);
  if (!row) {
    if (findSession(ctx.state(), id)) no('not_dispatched', '这个会话不是派活开出来的，网页上只能看');
    no('no_such_task', '办公室里没有这个会话');
  }
  // `--task` also takes a task number, so an id that reads as one (or as a
  // flag) could reach another task.
  if (!/^(?!\d+$)[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/.test(id)) no('bad_request', '会话 id 不对');
  if (!HOSTS.includes(row.host)) no('wrong_host', `${row.host} 的会话不能从网页操作`);
  if (!allowedDir(row.dir, ctx.cfg.roots, ctx.cfg.exclude)) no('unsupported', '这个会话不在可派活的仓库里，网页上不能操作');
  return row;
}

// A receipt or a task that names a busy related session (`other`), as the
// page may see it: that session can be in a folder off limits here, and then
// its title must not show either, in `other` or in the words around it.
export function hideOther(r, ctx) {
  const x = r.other;
  if (!x) return r;
  let s = null;
  try { s = findSession(ctx.state(), x.session_id, ctx.ledger()); } catch {} // an unreadable ledger allows nothing
  if (s && allowedDir(s.cwd, ctx.cfg.roots, ctx.cfg.exclude)) return r;
  const out = { ...r, other: null };
  if (typeof r.error === 'string') out.error = '同源的另一个会话正在干活，这边先不能发';
  if (r.final?.note) out.final = { ...r.final, note: null };
  return out;
}

// What a queued message waits for: always both fields, beside each other.
const BLOCKED_BY = new Set(['busy', 'background', 'sibling_busy', 'waiting', 'interactive', 'locked']);
const waitingFor = (q) => ({ ...q, blocked_by: BLOCKED_BY.has(q.blocked_by) ? q.blocked_by : null, other: q.other ?? null });

// ── transcripts ──────────────────────────────────────────────────────────
// Claude Code keeps one jsonl per session under ~/.claude/projects/<slug>/,
// and can leave a second with only its closing records under another slug.
// The same rule as the Rust `find_transcript`: the path, null when there is
// none, false when that is not sure. With several files, only the one that
// is certain to be the only conversation; their size or age says nothing. A
// single file that cannot be judged is used as it is: there is no wrong one
// to take. A file gone between listing and opening is looked for once more.
export function findTranscript(sessionId, base = join(process.env.CLAUDE_CONFIG_DIR || join(HOME, '.claude'), 'projects')) {
  if (!/^[0-9a-f-]+$/i.test(sessionId || '')) return null;
  for (let i = 0; i < 2; i++) {
    const files = [];
    try {
      for (const d of readdirSync(base)) {
        const f = join(base, d, `${sessionId}.jsonl`);
        try { if (statSync(f).isFile()) files.push(f); } catch (e) { if (e.code !== 'ENOENT' && e.code !== 'ENOTDIR') return false; }
      }
    } catch (e) { if (e.code === 'ENOENT') continue; return false; }
    try {
      const kinds = files.map(judge);
      const talk = files.filter((f, j) => kinds[j] === 'talk');
      if (kinds.includes('unsure')) return files.length === 1 ? files[0] : false;
      return talk.length > 1 ? false : talk[0] || null;
    } catch (e) { if (e.code !== 'ENOENT') return false; }
  }
  return false;
}

const LINE_MAX = 16 << 20; // with its line break, as the CLI counts it
const JUDGE_MAX = 64 << 20; // real ones talk within the first few KB
const JUDGE_BLOCK = 64 << 10;

function lineKind(buf) {
  const text = buf.toString('utf8').trim();
  if (!text) return 'none';
  try {
    const e = JSON.parse(text);
    if (typeof e?.type !== 'string') return 'unsure';
    return e.type === 'user' || e.type === 'assistant' ? 'talk' : 'none';
  } catch { return 'unsure'; }
}

// Whether a file holds a conversation: the first line that is one, or that
// cannot be judged, decides. The page polls while the file grows, so an
// appended file is read on from where the last look stopped, and one that is
// decided for good is not read again. `mark`, the bytes around that place,
// tells an append from a rewrite.
const judged = new Map();
function judge(file) {
  const fd = openSync(file, 'r');
  try {
    const st = fstatSync(fd);
    const around = (pos, size) => readAt(fd, Math.max(0, pos - 64), Math.min(size, pos + 64) - Math.max(0, pos - 64));
    let c = judged.get(file);
    if (c && c.ino === st.ino && c.size === st.size && c.mtimeMs === st.mtimeMs) return c.kind;
    if (c && (c.ino !== st.ino || st.size <= c.size || !around(c.pos, c.size).equals(c.mark))) c = null;
    let { pos = 0, kind = 'none', done = false } = c || {};
    if (!done) kind = 'none';
    for (let want = JUDGE_BLOCK; !done && pos < st.size;) {
      if (pos >= JUDGE_MAX) { kind = 'unsure'; done = true; break; }
      const n = Math.min(want, st.size - pos);
      const buf = readAt(fd, pos, n);
      if (buf.length < n) throw new Error('shrank while being read');
      let from = 0;
      for (let nl; !done && (nl = buf.indexOf(10, from)) >= 0;) {
        kind = nl + 1 - from > LINE_MAX ? 'unsure' : lineKind(buf.subarray(from, nl));
        if (kind === 'none') from = nl + 1; else done = true;
      }
      pos += from;
      if (from) want = JUDGE_BLOCK;
      else if (!done && n > LINE_MAX) { kind = 'unsure'; done = true; }
      else if (!done && pos + n === st.size) { kind = lineKind(buf); break; } // may still grow
      else want = Math.min(want * 4, LINE_MAX + 1);
    }
    judged.delete(file);
    judged.set(file, { ino: st.ino, size: st.size, mtimeMs: st.mtimeMs, pos, kind, done, mark: around(pos, st.size) });
    if (judged.size > 64) judged.delete(judged.keys().next().value);
    return kind;
  } finally { closeSync(fd); }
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
export function parseTranscript(text, limit = TRANSCRIPT_LIMIT, task = '') {
  return transcriptReply(text, { limit, task }).messages;
}

// The `transcript` reply for a whole text. `partial` says older messages
// exist that the page does not get; `truncated` tells the page so.
export function transcriptReply(text, { limit = TRANSCRIPT_LIMIT, task = '', partial = false, maxBytes = TRANSCRIPT_BYTES, lost = null } = {}) {
  const part = newPart();
  for (const line of text.split('\n')) for (const m of lineMsgs(line)) pushMsg(part, m);
  return fitReply(part.items, { limit, partial, maxBytes, task, lost });
}

// A session's reply, read from its file. A long session's jsonl runs to
// hundreds of MB, nearly all of it tool output and images, so the file is
// read backwards in chunks until it holds `limit` messages. The page polls
// every few seconds while the session appends: an unchanged file answers
// from the cache, an appended one reads only the new bytes, backwards too:
// a session that ran unwatched can append hundreds of MB, and the chat may
// need only the last of them.
const transcriptCache = new Map();
export const transcriptStats = { reads: 0, bytes: 0 }; // for tests: what was read
export function readTranscript(file, { limit = TRANSCRIPT_LIMIT, task = '', lost = null, maxBytes = TRANSCRIPT_BYTES, chunk = TRANSCRIPT_CHUNK, longLine = LONG_LINE, maxRead = TRANSCRIPT_MAX_READ } = {}) {
  const key = JSON.stringify([file, limit, chunk, longLine, maxRead]);
  const fd = openSync(file, 'r');
  try {
    const st = fstatSync(fd);
    let c = transcriptCache.get(key);
    if (c && (c.ino !== st.ino || st.size < c.size || (st.size === c.size && st.mtimeMs !== c.mtimeMs) || !readAt(fd, c.endOff - c.mark.length, c.mark.length).equals(c.mark))) c = null; // rewritten
    if (!c) {
      const back = readBack(fd, st.size, { limit, chunk, longLine, maxRead });
      c = { ino: st.ino, endOff: back.endOff, part: back.part, head: back.head };
    } else if (st.size > c.size) {
      const back = readBack(fd, st.size, { limit, chunk, longLine, maxRead, start: c.endOff });
      if (back.head) Object.assign(c, { part: joinParts(c.part, back.part), endOff: back.endOff });
      else c = { ino: st.ino, endOff: back.endOff, part: back.part, head: false }; // enough without the cached part
      c.reply = null;
    }
    // Older entries beyond `limit` are never shown again; one more keeps `truncated` honest.
    const items = c.part.items;
    if (items.length > limit + 1) items.splice(0, items.length - limit - 1);
    // Later lines can only answer a question shown here; other calls' ids
    // and results would pile up for as long as the session is watched.
    c.part.results.clear();
    c.part.calls = new Map(items.filter((m) => m.who === 'ask').map((m) => [m.id, true]));
    c.size = st.size;
    c.mtimeMs = st.mtimeMs;
    c.mark = readAt(fd, Math.max(0, c.endOff - 64), Math.min(64, c.endOff));
    if (!c.reply || c.task !== task || c.lost !== lost || c.maxBytes !== maxBytes) Object.assign(c, { task, lost, maxBytes, reply: fitReply(items, { limit, partial: !c.head, maxBytes, task, lost }) });
    transcriptCache.delete(key);
    transcriptCache.set(key, c);
    if (transcriptCache.size > 16) transcriptCache.delete(transcriptCache.keys().next().value);
    return c.reply;
  } finally { closeSync(fd); }
}

// Names the file state a reply was read from. The page sends it back on its
// next poll and gets `unchanged` instead of the same messages again. Taken
// before the read: a write in between makes the next poll fetch again,
// never skip what it has not seen.
export function transcriptRev(file, task = '', format = TRANSCRIPT_FORMAT, lost = null) {
  const st = statSync(file);
  return createHash('sha256').update(JSON.stringify([format, file, task, lost, st.ino, st.size, st.mtimeMs])).digest('hex').slice(0, 16);
}

function readAt(fd, pos, n) {
  const buf = Buffer.alloc(n);
  let got = 0;
  while (got < n) {
    const k = readSync(fd, buf, got, n - got, pos + got);
    if (!k) break;
    got += k;
  }
  transcriptStats.reads++;
  transcriptStats.bytes += got;
  return got < n ? buf.subarray(0, got) : buf;
}

// One line's bytes, gathered back to front from chunks. A line over
// `longLine` is never decoded whole: only its first bytes are kept, to tell
// what it is.
class LineBytes {
  constructor(longLine) { this.longLine = longLine; this.bufs = []; this.len = 0; }
  prepend(b) {
    if (!b.length) return;
    this.len += b.length;
    this.bufs.unshift(b);
    if (this.len > this.longLine) this.bufs = [Buffer.concat(this.bufs).subarray(0, LONG_HEAD)];
  }
  take() {
    const out = this.len > this.longLine ? { head: this.bufs[0].toString('utf8'), len: this.len } : Buffer.concat(this.bufs).toString('utf8');
    this.bufs = []; this.len = 0;
    return out;
  }
}

// Complete lines only: the bytes after the file's last newline are a line
// still being written, read once it ends.
function readBack(fd, size, { limit, chunk, longLine, maxRead, start = 0 }) {
  let pos = size, endOff = null, all = newPart(), read = 0;
  const line = new LineBytes(longLine);
  // A long line's bytes are gone by the time its head says what it is: what
  // is worth a second look is read again from where it starts.
  const take = (at) => { const l = line.take(); return typeof l === 'string' ? l : { head: l.head, slim: () => readSlim(fd, at, l.len, chunk) }; };
  while (pos > start && all.items.length <= limit && read < maxRead) {
    const n = Math.min(chunk, pos - start);
    pos -= n;
    const buf = readAt(fd, pos, n);
    read += n;
    const lines = [];
    let stop = buf.length;
    for (let i = buf.length - 1; i >= 0; i--) {
      if (buf[i] !== 10) continue;
      if (endOff === null) { endOff = pos + i + 1; line.take(); }
      else { line.prepend(buf.subarray(i + 1, stop)); lines.push(take(pos + i + 1)); }
      stop = i;
    }
    if (endOff !== null) line.prepend(buf.subarray(0, stop)); // else still inside the unfinished last line
    if (pos === start && endOff !== null && line.len) lines.push(take(start)); // `start` is a line start
    const part = newPart();
    for (const l of lines.reverse()) for (const m of lineMsgs(l)) pushMsg(part, m);
    all = joinParts(part, all);
  }
  return { part: all, endOff: endOff ?? start, head: pos === start };
}

// A line too long to parse is nearly always a tool result or an image. Its
// first bytes tell the rare reply or typed prompt, which the chat must not
// silently lose; it shows as a stub.
const LONG_STUB = '…（这条太长，网页上省略）';
const STUB_BYTES = Buffer.from(LONG_STUB);
function longLineMsgs({ head, slim }) {
  if (/"is(Sidechain|Meta)":\s*true/.test(head)) return [];
  // Who sent an attachment stands after its text. Attachments of other types
  // (files, images) are not worth the second read.
  if (/"attachment":\s*\{(?!\s*"type":\s*"(?!queued_command"))/.test(head)) return queuedMsgs(slim());
  if (/"role":\s*"assistant",\s*"content":\s*\[\s*\{\s*"type":\s*"text"/.test(head)) return [{ who: 'agent', text: LONG_STUB, at: '' }];
  if (/"role":\s*"user",\s*"content":\s*"(?!<)/.test(head)) {
    const e = slim(); // its id and time follow the text too, and tell a message from its other record
    return e?.isSidechain || e?.isMeta ? [] : [{ who: 'you', text: LONG_STUB, at: e?.timestamp || '', uid: e?.uuid }];
  }
  return [];
}

// A long line as JSON with every long string swapped for the stub, so that
// memory stays small whatever the line's size. Null if it does not parse.
function readSlim(fd, at, len, chunk) {
  const parts = [];
  let size = 0, inString = false, escaped = false, text = [], n = 0;
  const keep = (b) => { parts.push(Buffer.from(b)); size += b.length; };
  const add = (b) => {
    n += b.length;
    if (n > LONG_HEAD) text = []; else if (b.length) text.push(Buffer.from(b));
  };
  for (let off = 0; off < len;) {
    const buf = readAt(fd, at + off, Math.min(chunk, len - off));
    if (!buf.length) return null;
    off += buf.length;
    let from = 0;
    for (let i = 0; i < buf.length; i++) {
      const b = buf[i];
      if (escaped) escaped = false;
      else if (inString && b === 92) escaped = true;
      else if (b === 34) {
        if (inString) {
          add(buf.subarray(from, i));
          for (const t of n > LONG_HEAD ? [STUB_BYTES] : text) keep(t);
          text = []; n = 0;
        } else keep(buf.subarray(from, i));
        from = i;
        inString = !inString;
        if (inString) { keep(buf.subarray(i, i + 1)); from = i + 1; }
      }
    }
    if (inString) add(buf.subarray(from)); else keep(buf.subarray(from));
    if (size > LONG_LINE) return null;
  }
  try { return JSON.parse(Buffer.concat(parts).toString('utf8')); } catch { return null; }
}

// What a person sent while the agent was working has no `user` record, only
// this attachment. Notices and other sessions' messages come the same way,
// so one that does not say a person sent it is not shown as theirs.
function queuedMsgs(e) {
  const a = e?.attachment;
  if (e?.type !== 'attachment' || e.isSidechain || e.isMeta || a?.type !== 'queued_command' || a.isMeta) return [];
  if (a.commandMode !== 'prompt' || a.origin?.kind !== 'human') return [];
  // Every one seen so far is a string. A list may hold a picture alone.
  const text = textOf(a.prompt).trim() || (Array.isArray(a.prompt) && a.prompt.length ? '（没有文字，可能是图片或文件）' : '');
  return text ? [{ who: 'you', text, at: e.timestamp || '', uid: a.source_uuid, queued: true }] : [];
}

// A message can have both records. Their id says so; failing that, only the
// same words at the same millisecond do, one record for one, since a person
// may well send the same words twice. In doubt both show: a message twice is
// better than one lost. The first place stays. Done on what is shown, not
// while reading, so that how much was read cannot change the outcome.
function withoutTwins(items) {
  if (!items.some((m) => m.queued)) return items;
  const part = newPart(); // folds the tools on either side of a dropped one
  const ids = [new Set(), new Set()], sent = [new Set(), new Set()]; // user records, attachments
  for (const m of items) {
    if (m.who === 'you') {
      const mine = m.queued ? 1 : 0, other = 1 - mine;
      const id = typeof m.uid === 'string' && m.uid, when = m.at && `${m.at} ${m.text}`;
      const repeated = mine && id && ids[1].has(id);
      const sameTime = !repeated && sent[other].delete(when);
      const twin = sameTime || (id && ids[other].has(id));
      if (id) ids[mine].add(id);
      if (repeated || twin) continue;
      if (when) sent[mine].add(when);
    }
    pushMsg(part, m);
  }
  return part.items;
}

function lineMsgs(line) {
  if (typeof line === 'object') return longLineMsgs(line);
  if (!line.trim()) return [];
  let e;
  try { e = JSON.parse(line); } catch { return []; }
  if (!e || e.isSidechain || e.isMeta) return [];
  const m = e.message;
  const out = [];
  if (e.type === 'attachment') return queuedMsgs(e);
  if (e.type === 'agent-office' && e.event === 'turn_end') out.push({ who: 'end' });
  if (e.type === 'user' && m) {
    // Tool results and command echoes (`<command-name>…`) are not something anyone typed.
    const typed = typeof m.content === 'string' || (Array.isArray(m.content) && m.content.every((c) => c?.type === 'text'));
    const t = textOf(m.content).trim();
    if (!typed && Array.isArray(m.content)) {
      for (const c of m.content) if (c?.type === 'tool_result' && c.tool_use_id) out.push({ who: 'result', id: c.tool_use_id, ok: c.is_error !== true && c.rejected !== true, text: textOf(c.content) });
    }
    if (typed && t && !t.startsWith('<')) out.push({ who: 'you', text: t, at: e.timestamp || '', uid: e.uuid });
  } else if (e.type === 'tool_call' && e.subtype === 'started' && e.tool_call) {
    const [name, call] = Object.entries(e.tool_call)[0] || [];
    if (name) out.push(toolMsg({ name: name.replace(/ToolCall$/, ''), input: { ...call?.args, description: call?.description } }, ''));
  } else if (e.type === 'assistant' && Array.isArray(m?.content)) {
    for (const c of m.content) {
      if (c.type === 'text' && c.text.trim()) out.push({ who: 'agent', text: c.text.trim(), at: e.timestamp || '' });
      else if (c.type === 'tool_use') out.push({ ...(askMsg(c, e.timestamp || '') || toolMsg(c, e.timestamp || '')), call: c.id });
    }
  }
  return out;
}

// Runs of tool calls fold into one entry, so the replies stay on screen;
// `steps` keeps each call for the page to unfold, `text`/`count` are what
// pages before `steps` show. Entries are replaced, never changed in place:
// a cached reply holds them.
const mergeTool = (a, b) => ({ ...a, ...(b.ended && { ended: true }), count: (a.count || 1) + (b.count || 1), text: b.text, steps: a.steps.concat(b.steps).slice(-TOOL_STEPS) });

// A stretch of a session. What its lines say about an entry before it is
// kept for the stretch read next: `lead`, a turn's end before the first
// entry, and `results` of calls made earlier. `calls` maps each call's id to
// whether it asked the person something.
const newPart = () => ({ items: [], lead: false, calls: new Map(), results: new Map() });
function pushMsg(part, { call, ...m }) {
  const { items } = part;
  const last = items[items.length - 1];
  if (m.who === 'end') {
    if (last) items[items.length - 1] = { ...last, ended: true };
    else part.lead = true;
  } else if (m.who === 'result') {
    if (!part.calls.has(m.id)) part.results.set(m.id, m);
    else if (part.calls.get(m.id)) {
      const i = items.findLastIndex((x) => x.who === 'ask' && x.id === m.id);
      if (i >= 0) items[i] = { ...items[i], result: { ok: m.ok, text: m.text } };
    }
  } else {
    if (call) part.calls.set(call, m.who === 'ask');
    if (m.who === 'tool' && last?.who === 'tool' && !last.ended) items[items.length - 1] = mergeTool(last, m);
    else items.push(m);
  }
}
function joinParts(a, b) {
  if (b.lead) pushMsg(a, { who: 'end' });
  for (const r of b.results.values()) pushMsg(a, r);
  for (const [id, ask] of b.calls) a.calls.set(id, ask);
  const last = a.items[a.items.length - 1];
  a.items = last?.who === 'tool' && !last.ended && b.items[0]?.who === 'tool'
    ? [...a.items.slice(0, -1), mergeTool(last, b.items[0]), ...b.items.slice(1)] : a.items.concat(b.items);
  return a;
}

const clip = (v, n) => { const s = typeof v === 'string' ? v : ''; return s.length <= n ? s : [...s].slice(0, n).join(''); };
const jsonBytes = (v) => Buffer.byteLength(JSON.stringify(v));
const ASK_BYTES = 8192;
const ANSWER_MAX = 2000;

// The questions as the page gets them, never an option's preview. Too big
// drops the descriptions first, then shortens the questions, and the labels
// only when 24 of them alone are over.
function askQuestions({ id, input }) {
  if (!Array.isArray(input?.questions)) return null;
  const shape = (q, l, d) => input.questions.filter((x) => x && typeof x.question === 'string' && x.question).slice(0, 4).map((x) => ({
    header: clip(x.header, l), question: clip(x.question, q), multi: x.multiSelect === true,
    options: (Array.isArray(x.options) ? x.options : []).filter((o) => typeof o?.label === 'string' && o.label).slice(0, 6).map((o) => ({ label: clip(o.label, l), description: clip(o.description, d) })),
  }));
  let out;
  for (const [q, l, d] of [[1000, 200, 500], [1000, 200, 0], [300, 200, 0], [100, 200, 0], [100, 60, 0], [50, 10, 0]]) {
    out = shape(q, l, d);
    if (jsonBytes({ id, questions: out }) <= ASK_BYTES) break;
  }
  return out.length ? out : null;
}

// `text` is what pages from before `ask` show. One line per option, or a
// line break in a label would end the list.
function askMsg(c, at) {
  if (c.name !== 'AskUserQuestion' || typeof c.id !== 'string' || !c.id) return null;
  const questions = askQuestions(c);
  if (!questions) return null;
  const line = (s) => s.replace(/\s+/g, ' ').trim();
  const text = questions.map((q) => [`**${line(q.header ? `${q.header}：${q.question}` : q.question)}**${q.multi ? '（可多选）' : ''}`, '',
    ...q.options.map((o, i) => `${i + 1}. ${line(o.label)}${o.description ? `：${line(o.description)}` : ''}`)].join('\n')).join('\n\n');
  const previews = c.input.questions.flatMap((q) => (Array.isArray(q?.options) ? q.options : [])).map((o) => (typeof o?.preview === 'string' ? o.preview : '')).filter(Boolean);
  return { who: 'ask', id: c.id, at, text, questions, previews };
}

// Only a real result answers a question: one that failed or was turned down
// expired it, and so did anything that came after it without a result. The
// result repeats a chosen option's preview; that stays on the Mac.
function showAsk({ previews, result, ...m }, isLast) {
  const state = result ? (result.ok ? 'answered' : 'expired') : isLast ? 'open' : 'expired';
  let answer = null;
  if (state === 'answered') {
    answer = result.text;
    const mark = ' selected preview:\n';
    for (const p of [...previews].sort((a, b) => b.length - a.length)) answer = answer.replaceAll(mark + p, '');
    // One that does not match what was offered has no end to find: stop there.
    answer = clip(answer.split(mark)[0].trim(), ANSWER_MAX);
  }
  return { ...m, open: state === 'open', state, answer };
}

// DSH logs from before replies were recorded hold a turn's prompt and tools
// only; left alone, they read as if the agent never replied. A log that has
// marked a turn's end comes from a plugin that records replies, so silence
// after that is real. `lost` says whether the last turn can be judged
// ('all') or may still be running ('past').
const LOST_REPLY = { who: 'agent', text: '（旧记录没有保存回复正文）', at: '' };
function withLostReplies(items, lost) {
  const out = [];
  let silent = false, current = false;
  for (const m of items) {
    if (m.who === 'you') {
      if (silent) out.push(LOST_REPLY);
      silent = !current;
    }
    out.push(m);
    if (m.who === 'agent' || m.ended) silent = false;
    if (m.ended) current = true;
  }
  if (silent && lost === 'all') out.push(LOST_REPLY);
  return out;
}

function fitReply(items, { limit, partial, maxBytes, task, lost }) {
  let truncated = partial || items.length > limit;
  const shown = withoutTwins(items.slice(-limit));
  const last = shown[shown.length - 1];
  const out = (lost ? withLostReplies(shown, lost) : shown).map((item) => {
    const { ended, uid, queued, ...m } = item;
    if (m.who === 'ask') return showAsk(m, item === last);
    return task && m.who === 'you' && m.text.startsWith('[office:') ? { ...m, text: task } : m;
  });
  // The reply crosses the relay's WebSocket as one message, which has a size
  // cap: drop the oldest messages until the whole reply fits.
  let bytes = Buffer.byteLength(JSON.stringify({ messages: [], truncated: true, truncated_by: 'bytes', rev: 'x'.repeat(16) }));
  let keep = out.length;
  while (keep > 0) {
    const b = Buffer.byteLength(JSON.stringify(out[keep - 1])) + 1;
    if (bytes + b > maxBytes) break;
    bytes += b;
    keep--;
  }
  // Why older messages are missing, so the page can say so: too many, too
  // big for one relay message, or past the most one read goes back.
  const by = keep > 0 ? 'bytes' : items.length > limit ? 'count' : partial ? 'read' : null;
  if (keep > 0) truncated = true;
  const messages = out.slice(keep);
  // One message alone over the cap (a pasted log, say): the newest one still
  // shows, cut short, rather than an empty chat.
  if (!messages.length && out.length) messages.push(cutToFit(out[out.length - 1], maxBytes - bytes - 1));
  return truncated ? { messages, truncated, truncated_by: by } : { messages };
}

const CUT_MARK = '…（太长，后面省略）';
function cutToFit(m, room) {
  const size = (t) => Buffer.byteLength(JSON.stringify({ ...m, text: t }));
  let lo = 0, hi = m.text.length;
  while (lo < hi) { // the longest prefix that fits
    const mid = Math.ceil((lo + hi) / 2);
    if (size(m.text.slice(0, mid) + CUT_MARK) <= room) lo = mid; else hi = mid - 1;
  }
  let t = m.text.slice(0, lo);
  if (/[\ud800-\udbff]$/.test(t)) t = t.slice(0, -1); // not half an emoji
  return { ...m, text: t + CUT_MARK };
}

function toolMsg(c, at) {
  const step = toolStep(c);
  return { who: 'tool', text: `${step.name}${step.what ? ' · ' + step.what : ''}`, at, steps: [step] };
}

function toolStep(c) {
  const i = c.input || {};
  const what = i.description || i.command || i.file_path || i.pattern || i.url || i.prompt || '';
  return { name: String(c.name || ''), what: String(what).split('\n')[0].slice(0, 80) };
}

// ── the CLI ──────────────────────────────────────────────────────────────
// Runs agent-office and waits up to `waitMs` for it. Unless `kill` (read-only
// calls), one still running then is left to finish: it may be half way
// through stopping or waking a session. Its own process group survives
// launchd ending ours, and files instead of pipes mean that neither a bridge
// that is gone nor a long output can break or block it.
function runCli(cfg, argv, { waitMs, kill = false, onExit = () => {} }) {
  return new Promise((done) => {
    const fds = [];
    const failed = (e) => { for (const fd of fds.splice(0)) closeSync(fd); onExit({}); done({ spawnError: e, stdout: '', stderr: '' }); };
    let child;
    try {
      const tmp = mkdtempSync(join(tmpdir(), 'ao-cli-'));
      try { for (const n of ['out', 'err']) fds.push(openSync(join(tmp, n), 'wx+', 0o600)); } finally { rmSync(tmp, { recursive: true, force: true }); } // open, with nothing left on disk
      child = spawn(cfg.bin, argv, {
        detached: true,
        stdio: ['ignore', ...fds],
        env: cfg.socket ? { ...process.env, AGENT_OFFICE_SOCKET: cfg.socket } : process.env,
      });
    } catch (e) { return failed(e); }
    const timer = setTimeout(() => {
      if (kill) child.kill('SIGKILL');
      done({ timedOut: true, stdout: '', stderr: '' });
    }, waitMs);
    child.on('error', (e) => { if (!child.pid) { clearTimeout(timer); failed(e); } });
    // Not `close`: an agent it started may hold its output open for hours.
    child.on('exit', (code, signal) => {
      clearTimeout(timer);
      const [stdout, stderr] = fds.map((fd) => { const n = fstatSync(fd).size; return readAt(fd, Math.max(0, n - (1 << 20)), Math.min(n, 1 << 20)).toString('utf8'); });
      for (const fd of fds.splice(0)) closeSync(fd);
      onExit({ code, signal });
      done({ code, signal, stdout, stderr });
    });
  });
}

const lastLine = (t) => (t || '').trim().split('\n').filter(Boolean).pop() || '';
const lastJson = (t) => { try { const r = JSON.parse(lastLine(t)); return r && typeof r === 'object' && !Array.isArray(r) ? r : null; } catch { return null; } };

// Which operations the installed CLI has: 2, 1 (before `--op-id`), or null
// when it would not say. An old one must never be handed a new operation: it
// opens the office window on a subcommand it does not know, and `dispatch`
// takes `--op-id …` as words of the task. `say --task` with no value is safe
// to ask with, since no version gets past reading it: the new one answers
// with a receipt, the old one, which has no `--task`, with a usage line. (A
// bare `say` will not do: the new one still takes the old form, and may
// answer that with the old usage.) Asked again when the binary changes.
let probed = null;
export function cliVersion(cfg) {
  let key = cfg.bin;
  try { const st = statSync(cfg.bin); key = `${cfg.bin}:${st.ino}:${st.size}:${st.mtimeMs}`; } catch {}
  if (probed?.key === key && (probed.v !== null || Date.now() - probed.at < 30_000)) return probed.p;
  const mine = (probed = { key, at: Date.now(), v: undefined });
  mine.p = runCli(cfg, ['say', '--task'], { waitMs: 5000, kill: true }).then(({ code, stdout, stderr }) => {
    const r = lastJson(stdout);
    mine.v = r?.op === 'say' && r.ok === false ? 2 : code && !stdout.trim() && /agent-office say --host/.test(stderr) ? 1 : null;
    if (mine.v === null) mine.at = Date.now();
    return mine.v;
  });
  return mine.p;
}

// Whether the installed CLI takes `dispatch --plain`: true, false, or null
// when it would not say. Asked with an empty plain dispatch, which no version
// gets past parsing: one that knows `--plain` stops at the missing task with
// exactly this text, an older one at the missing role (its `--plain` is a word
// of the task). Neither starts a session. Asked again when the binary changes.
const PLAIN_PROBE = ['dispatch', '--submit', '--plain', '--op-id', 'f1a1e000-0000-4000-8000-000000000000', '--'];
let plainProbed = null;
export function cliPlain(cfg) {
  let key = cfg.bin;
  try { const st = statSync(cfg.bin); key = `${cfg.bin}:${st.ino}:${st.size}:${st.mtimeMs}`; } catch {}
  if (plainProbed?.key === key && (plainProbed.v !== null || Date.now() - plainProbed.at < 30_000)) return plainProbed.p;
  const mine = (plainProbed = { key, at: Date.now(), v: undefined });
  mine.p = runCli(cfg, PLAIN_PROBE, { waitMs: 5000, kill: true }).then(({ code, stdout }) => {
    const r = lastJson(stdout);
    mine.v = r?.op === 'dispatch' && r.ok === false && r.error === '--submit 要带任务' ? true : code ? false : null;
    if (mine.v === null) mine.at = Date.now();
    return mine.v;
  });
  return mine.p;
}

// The CLI answers with its ids in lower case, whatever case it was given.
const sameId = (a, b) => String(a).toLowerCase() === String(b).toLowerCase();
const RETRIES = new Set(['new_op', 'same_op', 'check', 'never']);
const UNSURE = '结果不确定，可能已经执行：先看会话现在的状态，不要重发';

// The CLI's receipt, or a Refusal. Only a receipt for this very request
// counts; without one the request may or may not have run, and the page must
// not be told that sending it again is safe.
function receipt(op, args, v, res) {
  const id = args.client_id;
  const no = (code, error, retry, extra) => new Refusal(op, args, code, error, retry, extra);
  const unsure = (why) => Object.assign(no('unknown', `${why}。${UNSURE}`, 'check'), { unsure: true });
  // With an id, an earlier try under it may have run before the binary went
  // missing: only the same id is safe then.
  if (res.spawnError) throw no('office_down', `启动不了 agent-office（${res.spawnError.code || '原因不明'}）`, id ? 'same_op' : 'new_op');
  if (res.timedOut) throw unsure('Mac 上的命令还没做完');
  const r = lastJson(res.stdout);
  if (!r || typeof r.ok !== 'boolean') throw unsure(clip(lastLine(res.stderr), 500) || '没有收到回执');
  const isNew = v === 2 && op !== 'dispatch';
  const same = (key, want) => (r[key] == null ? !isNew || want == null : want == null || sameId(r[key], want));
  if (r.ok !== (res.code === 0) || !same('op', op) || !same('op_id', id)) throw unsure('回执和这次请求对不上');
  if (!r.ok) {
    const known = typeof r.code === 'string' && RETRIES.has(r.retry);
    const code = typeof r.code === 'string' ? r.code : 'unknown';
    const retry = !known || ['unknown', 'copy_stopped', 'copy_running'].includes(code) ? 'check' : r.retry;
    const error = clip(r.error, 2000) || '失败了，没有说明原因';
    // Whether the message was sent is the CLI's to say here, or to leave out.
    throw Object.assign(no(code, error, retry, { ...r, op, op_id: id ?? r.op_id ?? null, session_id: r.session_id ?? args.session_id ?? null, code, error, retry }), { fromCli: true });
  }
  if (typeof r.session_id !== 'string' || !r.session_id) throw unsure('回执里没有会话 id');
  if (op === 'dispatch') return r;
  // The message went to another session: to the one it was typed under,
  // that is not a success.
  if (r.copy === true || r.session_id !== args.session_id) {
    throw Object.assign(no('copy_running', `没有接着原会话，另开了副本 ${clip(r.session_id, 200)}，它可能还在改文件：先检查工作区，不要重发`, 'check'), { unsure: true });
  }
  if (isNew && op !== 'cancel' && (!r.final || typeof r.final !== 'object')) throw unsure('回执里没有实际状态');
  return r.queued === true ? waitingFor(r) : r;
}

// ── handling a request ───────────────────────────────────────────────────
// A retry of a call that timed out on the page carries the same client id:
// answer with the first run's result instead of starting a second agent. The
// CLI's own log is what guarantees that across restarts; this saves a run.
const seenCalls = new Map();
export function once(key, run) {
  if (typeof key !== 'string' || !key) return run();
  for (const [k, v] of seenCalls) if (Date.now() - v.at > 30 * 60_000) seenCalls.delete(k);
  const hit = seenCalls.get(key);
  if (hit) return hit.p;
  const p = run();
  seenCalls.set(key, { at: Date.now(), p });
  // A failure is asked for again: a refusal may be fixed by then, and the
  // CLI knows what really happened. `keep` marks one it could not tell. A
  // queued message too: by then it may have been delivered or dropped.
  p.then((r) => { if (r?.queued) seenCalls.delete(key); }, (e) => { if (!e?.keep) seenCalls.delete(key); });
  return p;
}

// Requests under way, by client id, until the CLI has really exited. Before
// it writes its log, only this knows that the request arrived.
const inFlight = new Map();
function track(id) {
  if (!id) return () => {};
  const k = id.toLowerCase();
  inFlight.set(k, (inFlight.get(k) || 0) + 1);
  return () => {
    const n = inFlight.get(k) - 1;
    if (n > 0) inFlight.set(k, n); else inFlight.delete(k);
  };
}

// The page offers to send again on `new_op`. That must never stand beside a
// message that was sent, or may have been, whoever wrote the two: a CLI that
// contradicts itself would have it sent twice. Once sent, there is nothing to
// ask again under the same id either. Receipts with no `sent` stay as they are.
export function noResend(r, id) {
  if (r.sent === undefined || r.sent === false || (r.op != null && !WITH_TEXT.has(r.op))) return r;
  if (r.retry !== 'new_op' && !(r.sent === true && r.retry === 'same_op')) return r;
  console.error(`bridge: ${r.op || 'receipt'} ${id || '-'} has retry ${r.retry} but was ${r.sent === true ? '' : 'maybe '}sent; answered check`);
  return { ...r, retry: 'check' };
}

// Which ids a message was handed to the CLI under, kept on disk: after a
// restart, a request refused before the CLI starts may be a retry of one that
// ran. The CLI's log cannot answer for it: the old one keeps none, and the new
// one starts some time before its first line. `+id <unix seconds>` goes in
// before the CLI is started, `-id` when it could not be. Each starts on a new
// line, whatever was left half written.
const launchedFile = (cfg) => join(cfg.stateDirs[0], 'bridge-launched.log');
function noteLaunch(cfg, sign, id) {
  mkdirSync(cfg.stateDirs[0], { recursive: true, mode: 0o700 });
  const fd = openSync(launchedFile(cfg), 'a', 0o600);
  try {
    const line = Buffer.from(`\n${sign}${id.toLowerCase()}${sign === '+' ? ` ${unixNow()}` : ''}\n`);
    if (writeSync(fd, line) !== line.length) throw new Error('short write');
    fsyncSync(fd);
  } finally { closeSync(fd); }
}

const unixNow = () => Math.floor(Date.now() / 1000);

// When the CLI was started under this id, leaving out the starts that failed:
// a `-` takes back the latest before it, so what is left is never too recent.
// NaN where the line does not say. Throws when the file cannot be read.
function launches(cfg, id) {
  const k = id.toLowerCase();
  const times = [];
  for (const l of readOr(launchedFile(cfg), '').split('\n')) {
    if (l === `-${k}`) times.pop();
    else if (l.startsWith(`+${k}`)) times.push(Number(l.slice(k.length + 1).match(/^ (\d{10})$/)?.[1] ?? NaN));
  }
  return times;
}

// The CLI's log forgets an operation after 30 days and would then run it
// again as new. Well before that, its "no such operation" stops counting. So
// does one whose time is missing or still to come: it may be as old. Within
// this, a retry under the same id stays possible, for a CLI that died before
// its first line.
const LAUNCH_TRUST_S = 20 * 86400;
const launchedLongAgo = (cfg, id) => launches(cfg, id).some((t) => { const age = unixNow() - t; return !(age >= 0 && age <= LAUNCH_TRUST_S); });

// Proof that nothing was ever started under this id. What cannot be read, and
// another request with the id that is not over, prove nothing.
function neverLaunched(cfg, id) {
  if (!id) return true; // no id, no earlier try
  const k = id.toLowerCase();
  if (inFlight.get(k) > 1) return false; // one is the request being answered
  try {
    if (readOr(join(cfg.stateDirs[0], 'ops.jsonl'), '').toLowerCase().includes(k)) return false;
    return !launches(cfg, id).length;
  } catch { return false; }
}

async function mutate(op, args, ctx) {
  const { cfg } = ctx;
  const no = (code, error, retry = 'never') => { throw new Refusal(op, args, code, error, retry); };
  const id = args.client_id ?? undefined;
  const valid = typeof id === 'string' && UUID.test(id);
  const release = track(valid && id);
  let launched = false;
  try {
    // dispatch and say predate the id, and old pages may send none.
    if (id === undefined && op !== 'dispatch' && op !== 'say') no('bad_request', '请求没有编号，请刷新页面再试');
    if (id !== undefined && !valid) no('bad_request', '请求编号不对，请刷新页面再试');
    const queue = op === 'say' && args.queue === true;
    // Without its id, a queued message could be neither looked up nor cancelled.
    if (queue && !id) no('bad_request', '排队的消息要有编号，请刷新页面再试');
    // The person's consent to old subagents running their commands again. One
    // that is malformed, or sent where it means nothing, is refused rather than
    // dropped: whoever sent it expects it to count. Nor may it wait in a queue,
    // to take effect later with nobody watching.
    const resume = args.allow_resume === true;
    if (args.allow_resume !== undefined && !(resume && WITH_TEXT.has(op))) no('bad_request', 'allow_resume 只能是 true，而且只能用于续聊和改方向');
    if (resume && args.queue === true) no('bad_request', '排队的消息不能同时允许恢复子代理');
    if (resume && !id) no('bad_request', '允许恢复子代理的请求要有编号，请刷新页面再试');
    // The turn the person was answering. Refused, not dropped, for the same
    // reason: without it, the message could answer another question.
    const turn = args.expect_turn;
    if (turn !== undefined && !(Number.isSafeInteger(turn) && turn > 0 && WITH_TEXT.has(op))) no('bad_request', 'expect_turn 只能是正整数，而且只能用于续聊和改方向');
    if (op === 'cancel' && !(typeof args.target === 'string' && UUID.test(args.target))) no('bad_request', '要取消的消息编号不对');
    let dir, row;
    if (op === 'dispatch') {
      const plain = args.role === 'plain' && (await cliVersion(cfg)) === 2 && (await cliPlain(cfg)) === true;
      const bad = checkDispatch(args, await listDirs(cfg.roots, 'git', cfg.exclude), plain);
      if (bad) no('bad_request', bad);
      dir = realPath(args.dir); // the directory checked below is the one used
    } else {
      row = checkTask(op, args, ctx);
      dir = row.dir;
      const bad = WITH_TEXT.has(op) && badText(args.text, '消息');
      if (bad) no('bad_request', bad);
    }
    const kept = id && WITH_TEXT.has(op);
    const onDisk = (f) => { try { return f(); } catch (e) { return no('office_down', `Mac 上记不下这次请求（${e.code || '原因不明'}），这次没有执行`, 'same_op'); } };
    if (kept && onDisk(() => launchedLongAgo(cfg, id))) no('unknown', `这个编号以前启动过，时间太久或无法确认，查不到当时的结果。${UNSURE}`, 'check');
    const v = await cliVersion(cfg);
    if (v === null) no('office_down', '启动不了 agent-office，或者认不出它的版本', id ? 'same_op' : 'new_op');
    if (v === 1 && (queue || resume || turn || (op !== 'dispatch' && op !== 'say'))) no('unsupported', 'Mac 上的 agent-office 还不支持这个操作，先更新它');
    // The old one resumes a Claude session as a copy with every permission.
    if (v === 1 && row?.host === 'claude') no('unsupported', 'Mac 上的 agent-office 是旧版，续聊会另开副本，先更新它');
    if (v === 1 && row?.host === 'dsh') no('unsupported', 'DSH 的会话要更新 Mac 上的 agent-office 才能续聊');
    if (!allowedDir(dir, cfg.roots, cfg.exclude)) no('unsupported', '这个目录不在可派活的仓库里');

    const opId = v === 2 && id ? ['--op-id', id] : [];
    const argv = op === 'dispatch'
      ? ['dispatch', '--submit', ...opId, '--agent', args.host, ...(args.role === 'auto' ? ['--auto'] : args.role === 'plain' ? ['--plain'] : ['--role', args.role]), '--dir', dir, '--', args.task]
      : [op, ...(v === 2 ? ['--task', row.session_id] : ['--host', row.host, '--session', row.session_id, '--dir', dir]), ...opId,
        ...(op === 'cancel' ? ['--target', args.target] : []), ...(queue ? ['--queue'] : []), ...(resume ? ['--allow-resume'] : []),
        ...(turn ? ['--expect-turn', String(turn)] : []), ...(WITH_TEXT.has(op) ? ['--', args.text] : [])];
    // Keyed by the whole command: an id reused for something else must reach
    // the CLI and be refused, not get the first command's success.
    const r = await once(id && JSON.stringify([op, id, argv]), async () => {
      // With an id, the new CLI judges a busy session after its log: a retry
      // of a message that did arrive finds the session busy with that very
      // message, and must not hear "not sent".
      const live = (v === 1 || !id) && op === 'say' && findSession(ctx.state(), args.session_id, [row]);
      if (live && ['working', 'stuck'].includes(live.group)) no('busy', '它还在干这一轮，等它做完或卡住提醒你之后再说', id ? 'same_op' : 'new_op');
      if (kept) onDisk(() => noteLaunch(cfg, '+', id));
      const began = Date.now();
      const running = track(id);
      launched = true;
      const log = (what) => console.log(`bridge: ${op} ${id || '-'} ${what} after ${Date.now() - began}ms`);
      let waiting = true;
      const onExit = ({ code, signal }) => { running(); if (!waiting) log(`exited late (${signal || code})`); };
      const res = await runCli(cfg, argv, { waitMs: cfg.cliWaitMs || CLI_WAIT_MS, onExit });
      waiting = false;
      if (res.spawnError) {
        launched = false;
        // Left as it is, it only makes the next answer less sure.
        if (kept) try { noteLaunch(cfg, '-', id); } catch {}
      }
      try {
        const r = receipt(op, args, v, res);
        log('ok');
        return r;
      } catch (e) {
        log(`failed: ${e.detail?.code || 'error'}`);
        // The old CLI keeps no log: asking it again would run it again.
        if (v === 1 && e.unsure) e.keep = true;
        throw e;
      }
    });
    return noResend(hideOther(r, ctx), valid && id);
  } catch (e) {
    const known = asRefusal(op, args, e);
    // Judged on every reply, remembered ones too: what is allowed can change.
    let d = { ...hideOther(known.detail, ctx) };
    // For a message, whether it was sent: no only when nothing can have been
    // started for it, under this id or now. Anything else is not known.
    if (WITH_TEXT.has(op) && !known.fromCli) d.sent = !launched && neverLaunched(cfg, valid && id) ? false : null;
    d = noResend(d, valid && id);
    throw new Refusal(op, args, d.code, d.error, d.retry, d);
  } finally { release(); }
}

// What became of an operation. Only ever asks: a page that reloads or timed
// out must be able to look without setting the operation off.
async function queryOp(args, ctx) {
  const no = (code, error, retry = 'never') => { throw new Refusal('op', args, code, error, retry); };
  const id = args.client_id;
  if (typeof id !== 'string' || !UUID.test(id)) no('bad_request', '请求编号不对');
  if (args.session_id != null) checkTask('op', args, ctx);
  const running = () => inFlight.has(id.toLowerCase()) && { op_id: id, state: 'running', receipt: null };
  if (running()) return running();
  const v = await cliVersion(ctx.cfg);
  if (v === null) no('office_down', '启动不了 agent-office，或者认不出它的版本', 'check');
  if (v === 1) no('unsupported', 'Mac 上的 agent-office 还不能查询结果，先更新它');
  const res = await runCli(ctx.cfg, ['op', '--op-id', id], { waitMs: ctx.cfg.queryWaitMs || QUERY_WAIT_MS, kill: true });
  // It may have arrived while this was looking.
  if (running()) return running();
  const r = res.code === 0 ? lastJson(res.stdout) : null;
  const rec = r?.receipt;
  const whole = r?.ok === true && r.op === 'op' && sameId(r.op_id, id) && ['none', 'running', 'queued', 'done', 'unknown'].includes(r.state)
    && ((r.state !== 'done' && !(r.state === 'queued' && rec)) || (rec && typeof rec === 'object' && typeof rec.ok === 'boolean' && (rec.op_id == null || sameId(rec.op_id, id))));
  if (!whole) no('unknown', '查不到这次操作的结果，稍后再查，不要重发', 'check');
  if (r.state === 'none') {
    let old = true; // also when that cannot be read
    try { old = launchedLongAgo(ctx.cfg, id); } catch {}
    if (old) r.state = 'unknown';
  }
  // Queued, the receipt is the one that said so; what it waits for now is
  // beside it.
  const { blocked_by, other } = r.state === 'queued' ? hideOther(waitingFor({ blocked_by: r.blocked_by ?? rec?.blocked_by, other: r.other ?? rec?.other }), ctx) : {};
  const queued = r.state === 'queued' && { blocked_by, other };
  if (r.state !== 'done' && !(queued && rec)) return { op_id: id, state: r.state, receipt: null, ...queued };
  // The folders allowed may have changed since it ran. A dispatch that never
  // reached the ledger is judged by the folder it was sent to.
  const { roots, exclude } = ctx.cfg;
  const row = rec.session_id && ctx.ledger().find((x) => x.session_id === rec.session_id);
  if (args.session_id != null && rec.session_id !== args.session_id) no('bad_request', '这个编号不是这个会话的操作');
  if (!allowedDir(row ? row.dir : rec.dir, roots, exclude)) no('unsupported', '这次操作的会话不在可派活的仓库里');
  return { op_id: id, state: r.state, receipt: noResend(hideOther(queued ? waitingFor(rec) : rec, ctx), id), ...queued };
}

// The name DSH's plugin gives a session's log (`task_log` in tasks/mod.rs).
const dshLog = (home, id) => join(home, 'agent-office', 'transcripts', `${id.replace(/[^A-Za-z0-9._-]/gu, '_')}.jsonl`);
const DSH_QUIET_MS = 60_000;

function transcript(args, ctx) {
  const { cfg } = ctx;
  const s = typeof args.session_id === 'string' ? findSession(ctx.state(), args.session_id, ctx.ledger()) : null;
  if (!s) throw new Refusal('transcript', args, 'no_such_task', '办公室里没有这个会话', 'never');
  if (!mayRead(s.cwd, cfg)) return { messages: [], note: '这个会话不在可派活的仓库里，网页上只看摘要' };
  let f = null;
  let lost = null;
  if (s.source === 'claude-code') f = findTranscript(s.session_id);
  else if (s.source === 'cursor' && /^[0-9a-f-]+$/i.test(s.session_id)) f = cfg.stateDirs.map((d) => join(d, `cursor-${s.session_id}.log`)).find((x) => existsSync(x));
  else if (s.source === 'dsh') f = dshLog(cfg.dshHome, s.session_id);
  if (f === false) return { messages: [], note: '这个会话的对话记录读不到：文件打不开，或者不止一份、没法确认是哪一份' };
  if (!f || !existsSync(f)) return { messages: [], note: `${s.source} 的对话记录这里读不到，只能看摘要` };
  if (s.source === 'dsh') lost = ['working', 'stuck', 'waiting'].includes(s.group) || Date.now() - statSync(f).mtimeMs < DSH_QUIET_MS ? 'past' : 'all';
  const task = s.task || '';
  const rev = transcriptRev(f, task, TRANSCRIPT_FORMAT, lost);
  if (args.rev === rev) return { unchanged: true, rev };
  return { ...readTranscript(f, { task, lost }), rev };
}

// The office's own records, read by `agent-office stats`, and the owner's
// verdict on one stall or spell. The page names a label by the id the report
// gave it; the binary checks it again before filing it.
const LABEL_ID = /^(spell:|[^\s]+:timer:stalled:)[^\s]{1,280}$/;

async function stats(args, ctx) {
  const days = Number.isInteger(args.days) && args.days >= 1 && args.days <= 90 ? args.days : 7;
  const r = await run(ctx.cfg.bin, ['stats', '--json', '--days', String(days)]);
  if (r.err) throw new Refusal('stats', args, 'failed', `统计没读出来：${clip(r.stderr.trim() || String(r.err.message), 300)}`, 'never');
  return JSON.parse(r.stdout);
}

async function label(args, ctx) {
  if (typeof args.id !== 'string' || !LABEL_ID.test(args.id) || !['real', 'fine', 'clear'].includes(args.label)) {
    throw new Refusal('label', args, 'bad_request', '要标的那条不对', 'never');
  }
  const r = await run(ctx.cfg.bin, ['stats', 'label', args.id, args.label]);
  if (r.err) throw new Refusal('label', args, 'failed', `没标上：${clip(r.stderr.trim() || String(r.err.message), 300)}`, 'new_op');
  return { ok: true };
}

export async function handle(op, rawArgs, ctx) {
  const args = rawArgs && typeof rawArgs === 'object' ? rawArgs : {};
  if (op === 'dirs') return { dirs: (await listDirs(ctx.cfg.roots, 'git', ctx.cfg.exclude)).map(({ mtime, ...d }) => d) };
  if (op === 'dispatch' || TASK_OPS.includes(op)) return mutate(op, args, ctx);
  if (op === 'op') return queryOp(args, ctx);
  if (op === 'transcript') return transcript(args, ctx);
  if (op === 'stats') return stats(args, ctx);
  if (op === 'label') return label(args, ctx);
  throw new Refusal(op, args, 'unsupported', `不认识的操作：${op}`, 'never');
}

// Every failure has `detail`; one nobody foresaw says nothing about whether
// the request ran.
function asRefusal(op, args, e) {
  if (e instanceof Refusal) return e;
  console.error(`bridge: ${clip(String(op), 50)} failed unexpectedly: ${e?.code || e?.name || 'error'}`);
  return new Refusal(op, args, 'unknown', `Mac 上出错了：${clip(String(e?.message || e), 500)}`, 'check');
}

// The whole reply to one request.
export async function respond(msg, ctx) {
  try {
    return { type: 'res', id: msg.id, ok: true, data: await handle(msg.op, msg.args, ctx) };
  } catch (e) {
    const known = asRefusal(msg.op, msg.args, e);
    return { type: 'res', id: msg.id, ok: false, error: known.message, detail: known.detail };
  }
}

// ── the snapshot ─────────────────────────────────────────────────────────
const ACTIVE = new Set(['waiting', 'stuck', 'working']);
// A queued message is still to be delivered: its task must stay in sight.
const isActive = (t) => ACTIVE.has(t.group) || t.run === 'running' || t.run === 'waiting' || !!t.queued;
const SHORT = 200;

// The last resort before an update is given up on: the whole question in
// `n` characters, its wording before its options. The conversation has it all.
function shortAsk(ask, n) {
  if (!Array.isArray(ask?.questions)) return null;
  let left = n;
  const take = (s) => { const t = clip(s, left); left -= [...t].length; return t; };
  const asked = ask.questions.map((q) => ({ ...q, header: '', question: take(q.question) }));
  const questions = asked.filter((q) => q.question)
    .map((q) => ({ ...q, options: (q.options || []).map((o) => ({ label: take(o.label), description: '' })).filter((o) => o.label) }));
  return { ...ask, questions };
}

// The `state` message as sent, or a throw when what must stay does not fit
// and the relay should keep the last one. `can` is only the page's hint of
// what to offer, checked again on every request.
export function stateMessage(state, { ledger = [], archived = new Map(), cfg, cli = null, plain = false, max = STATE_BYTES, at = Date.now() }) {
  const wrap = (s) => JSON.stringify({ type: 'state', state: s, at });
  if (!state) return wrap(null);
  const { caps, recent, truncated, ...rest } = state;
  const ctx = { cfg, state: () => state, ledger: () => ledger };
  const rows = new Map(ledger.map((r) => [r.session_id, r]));
  const dirs = new Map();
  const reachable = (dir) => { if (!dirs.has(dir)) dirs.set(dir, allowedDir(dir, cfg.roots, cfg.exclude)); return dirs.get(dir); };
  const all = Array.isArray(state.agents) ? state.agents : [];
  const figures = new Map(all.map((a) => [a.session_id, a]));
  // What was said in a session off limits here stays on the Mac: replies,
  // questions, messages not sent yet. A dispatched one is judged by the folder
  // it was sent to, whatever its live one is, and a subagent also by its
  // parents: it works for them.
  const mayShow = (id, dir) => reachable(rows.has(id) ? rows.get(id).dir : figures.has(id) ? figures.get(id).cwd : dir);
  const mayShowFigure = (a) => {
    const seen = new Set();
    for (let id = a.session_id; id; id = figures.get(id)?.parent) {
      if (seen.has(id) || !mayShow(id)) return false;
      seen.add(id);
    }
    return true;
  };
  const agents = all.map((a) => { if (a.ask === undefined || mayShowFigure(a)) return a; const { ask, ...b } = a; return b; });
  const shownRow = (r) => (reachable(r.dir) ? r : { session_id: r.session_id, host: r.host, role: r.role, dir: r.dir, task: r.task });
  const s = { ...rest, agents, recent: recentRows(ledger, Array.isArray(state.tasks) ? state.tasks : [], archived).map(shownRow) };
  if (cli === 2) s.caps = plain ? PLAIN_CAPS : CAPS;
  const cut = { agents: 0, ended: 0, archived: 0, ...truncated };
  const older = (a, b) => (a.since || a.at || 0) - (b.since || b.at || 0);
  if (Array.isArray(state.tasks)) {
    s.tasks = state.tasks.map((t) => (mayShow(t.session_id, t.dir) ? t : { ...t, text: '', ask: null, ...(t.queued && { queued: { ...t.queued, text: '' } }) }))
      .map((t) => (cli === 2 && rows.has(t.session_id) && reachable(rows.get(t.session_id).dir) ? t : { ...t, can: [] }))
      .map((t) => (t.queued ? { ...t, queued: hideOther(waitingFor(t.queued), ctx) } : t)).map((t) => hideOther(t, ctx));
    const old = s.tasks.filter((t) => t.archived && !isActive(t)).sort(older);
    const extra = new Set(old.slice(0, Math.max(0, old.length - ARCHIVED_MAX)));
    s.tasks = s.tasks.filter((t) => !extra.has(t));
    cut.archived += extra.size;
  }
  const full = () => wrap(cut.agents || cut.ended || cut.archived ? { ...s, truncated: cut } : s);
  const over = () => Buffer.byteLength(full()) - max;
  // Oldest first, only as many as it takes; 100 bytes cover `truncated`.
  const drop = (list, count, gone) => {
    let need = over();
    if (need <= 0) return;
    need += 100;
    const out = new Set();
    for (const x of s[list].filter(gone).sort(older)) {
      if (need <= 0) break;
      need -= jsonBytes(x) + 1;
      out.add(x);
      cut[count]++;
    }
    s[list] = s[list].filter((x) => !out.has(x));
  };
  if (s.tasks) {
    drop('tasks', 'archived', (t) => t.archived && !isActive(t));
    drop('tasks', 'ended', (t) => t.group === 'ended' && !isActive(t));
  }
  if (over() > 0) {
    s.agents = s.agents.map((a) => (a.group === 'idle' ? { ...a, line: null, outcome: null, todos: [], ...(a.ask !== undefined && { ask: null }) } : a));
    // An idle figure stays while something at work is listed under it.
    const keep = new Set((s.tasks || []).filter(isActive).map((t) => t.session_id));
    const byId = new Map(s.agents.map((a) => [a.session_id, a]));
    for (const a of s.agents) if (a.group !== 'idle') for (let p = a.parent; p && !keep.has(p); p = byId.get(p)?.parent) keep.add(p);
    drop('agents', 'agents', (a) => a.group === 'idle' && !keep.has(a.session_id));
  }
  if (over() > 0) {
    const short = (x) => (x.ask ? { ...x, ask: shortAsk(x.ask, SHORT) } : x);
    s.agents = s.agents.map(short);
    if (s.tasks) s.tasks = s.tasks.map((t) => short({ ...t, text: clip(t.text, SHORT) }));
  }
  if (over() > 0) throw new Error(`快照有 ${Buffer.byteLength(full())} 字节，超过 ${max}，只剩不能删的任务`);
  return full();
}

// ── the connection ───────────────────────────────────────────────────────
// Returns what ends it: the tests run it against a relay of their own.
export function startBridge(cfg) {
  let state = null;
  let stateText = '';
  let stateStamp = '';
  let recordStamp = '';
  let ledger = [];
  let archived = new Map();
  let cli = null;
  let plain = false;
  let ws = null;
  let backoff = 1000;
  let stale = null;
  let stopped = false;
  // Requests read the state too; what they were first to notice still has to
  // be pushed.
  let dirty = false;
  const reported = new Map();
  // Once until it changes: this runs every second.
  const report = (what, e) => {
    const why = e.code || e.message;
    if (reported.get(what) !== why) console.error(`bridge: ${what}: ${why}`);
    reported.set(what, why);
  };
  const stamp = (f) => { try { const s = statSync(f); return `${f}:${s.ino}:${s.size}:${s.mtimeMs}`; } catch { return ''; } };
  const readState = () => {
    const snap = pickSnapshot(cfg.stateDirs);
    const now = snap ? stamp(snap.file) : '';
    if (snap && now !== stateStamp) {
      try {
        // Rewritten every 30 s as a heartbeat: the same text is not news.
        const t = readFileSync(snap.file, 'utf8');
        if (t !== stateText) { state = JSON.parse(t); stateText = t; dirty = true; }
        stateStamp = now;
      } catch (e) { report('cannot read the snapshot', e); }
    }
    const isStale = !snap || Date.now() - snap.mtimeMs > STALE_MS;
    if (isStale !== stale) { stale = isStale; dirty = true; }
    if (state) state.stale = stale;
    const opsFile = join(cfg.stateDirs[0], 'ops.jsonl');
    const records = [...cfg.stateDirs.map((d) => join(d, 'dispatched.jsonl')), opsFile].map(stamp).join('|');
    if (records !== recordStamp) {
      try {
        ledger = readLedger(cfg.stateDirs);
        archived = parseArchived(readOr(opsFile, ''));
        recordStamp = records;
        dirty = true;
      } catch (e) { report('cannot read the ledger', e); }
    }
  };
  const send = (text) => { if (ws?.readyState === 1) ws.send(text); };
  const pushState = () => {
    dirty = false;
    // Too big to send: the relay keeps showing the last one that fit.
    try { send(stateMessage(state, { ledger, archived, cfg, cli, plain })); } catch (e) { report('state not sent', e); }
  };
  // Asked again whenever the binary changes, so an upgrade or a rollback
  // shows up without a restart.
  const checkCli = async () => {
    const v = await cliVersion(cfg);
    const p = v === 2 && (await cliPlain(cfg)) === true;
    if ((v !== cli || p !== plain) && !stopped) { cli = v; plain = p; pushState(); }
  };
  const ctx = { cfg, state: () => (readState(), state), ledger: () => readLedger(cfg.stateDirs) };

  // One reconnect per socket, whichever of close, error or the watchdog
  // notices first. A handshake refused at startup (the relay answering 503)
  // once left the bridge with neither event and no retry, connected to nothing.
  const retry = (sock, why) => {
    if (sock.retried || stopped) return;
    sock.retried = true;
    try { sock.close(); } catch {}
    console.log(`bridge: ${why}; retry in ${backoff / 1000}s`);
    setTimeout(connect, backoff);
    backoff = Math.min(backoff * 2, 60_000);
  };
  const connect = () => {
    if (stopped) return;
    // Node's WebSocket (undici) takes headers; the token never rides in the URL, where logs keep it.
    const sock = (ws = new WebSocket(cfg.url, { headers: { Authorization: `Bearer ${cfg.token}` } }));
    const slow = setTimeout(() => { if (sock.readyState !== 1) retry(sock, 'no connection after 15s'); }, 15_000);
    sock.onopen = () => { clearTimeout(slow); backoff = 1000; console.log('bridge: connected'); readState(); pushState(); };
    sock.onmessage = async (ev) => {
      let msg;
      try { msg = JSON.parse(ev.data); } catch { return; }
      if (msg?.type === 'req') send(JSON.stringify(await respond(msg, ctx)));
    };
    sock.onclose = (ev) => retry(sock, `closed (${ev.code})`);
    sock.onerror = () => retry(sock, 'error');
  };
  const timers = [
    // A socket that went quiet-closed without telling anyone is caught here too.
    setInterval(() => { if (ws && ws.readyState === 3) retry(ws, 'found closed'); }, 30_000),
    setInterval(() => { readState(); if (dirty) pushState(); checkCli(); }, 1000),
    // A heartbeat both ways: the relay marks the office offline when these stop.
    setInterval(() => send(JSON.stringify({ type: 'ping', at: Date.now() })), 25_000),
  ];
  checkCli();
  connect();
  return () => { stopped = true; timers.forEach(clearInterval); ws?.close(); };
}

function main() {
  const cfg = loadConfig();
  if (!cfg.url || !cfg.token) {
    console.error('agent-office bridge：缺 AGENT_OFFICE_REMOTE_URL 或 AGENT_OFFICE_REMOTE_TOKEN');
    process.exit(2);
  }
  startBridge(cfg);
}

if (import.meta.url === pathToFileURL(process.argv[1] || '').href) main();
