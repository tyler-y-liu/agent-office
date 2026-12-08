import test, { after, afterEach } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, appendFileSync, realpathSync, readFileSync, existsSync, statSync, symlinkSync, rmSync, utimesSync, chmodSync } from 'node:fs';
import { createServer } from 'node:http';
import { createHash, randomUUID } from 'node:crypto';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import childProcess, { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import { syncBuiltinESMExports } from 'node:module';

// Before the bridge loads, so that a default path can only name something in
// here: an old installed agent-office opens its window and clears its events
// when given a subcommand it does not know.
const HOME = mkdtempSync(join(tmpdir(), 'ao-home-'));
for (const k of Object.keys(process.env)) if (/^(AGENT_OFFICE_|DSH_HOME$|CLAUDE_CONFIG_DIR$)/.test(k)) delete process.env[k];
Object.assign(process.env, { HOME, AGENT_OFFICE_SOCKET: join(HOME, 'office.sock') });
// `git commit` may leave maintenance running in a folder about to be removed.
Object.assign(process.env, { GIT_CONFIG_COUNT: '1', GIT_CONFIG_KEY_0: 'maintenance.auto', GIT_CONFIG_VALUE_0: 'false' });

// Each test's folders go when it ends, also when it fails: they otherwise
// pile up with every run. Only the very paths made here, never a pattern,
// which could match another run's. A test that fails half way can leave a
// request that starts the stand-in later, so first every request is answered
// and every process the bridge started, known by its handle, has exited. One
// still there after ten seconds is killed; if that does not help, its folders
// stay and the test fails.
const made = [];
const tmpDir = (prefix) => { const d = mkdtempSync(join(tmpdir(), prefix)); made.push(d); return d; };
const children = new Set();
const requests = new Set();
for (const name of ['spawn', 'execFile']) {
  const real = childProcess[name];
  childProcess[name] = (...args) => {
    const child = real(...args);
    if (child.pid) { children.add(child); child.once('exit', () => children.delete(child)); }
    return child;
  };
}
syncBuiltinESMExports(); // before the bridge loads, so that it gets these
async function clean() {
  for (let i = 0; children.size || requests.size; i++) {
    if (i >= 1500) throw new Error(`still busy: ${children.size} processes, ${requests.size} requests; kept ${made.join(', ')}`);
    if (i >= 1000) for (const child of children) child.kill('SIGKILL');
    await new Promise((r) => setTimeout(r, 10));
  }
  while (made.length) { rmSync(made.at(-1), { recursive: true, force: true }); made.pop(); }
}
afterEach(clean);
after(async () => { await clean(); rmSync(HOME, { recursive: true, force: true }); });

const { cliPlain, checkDispatch, checkTask, allowedDir, readLedger, parseArchived, recentRows, pickSnapshot, stateMessage, STATE_BYTES, respond, startBridge, Refusal, hideOther, noResend, listDirs, parseTranscript, parseWorktrees, findTranscript, loadConfig, parseLedger, once, within, transcriptReply, readTranscript, transcriptStats, handle, transcriptRev, TRANSCRIPT_FORMAT } = await import('./bridge.mjs');

const dirs = [{ path: '/code/app', name: 'app' }];

test('dispatch goes only to a repository the Mac offered', () => {
  // The page is one login away from running an agent with every permission:
  // a path it makes up must not reach `agent-office dispatch`.
  const ok = { host: 'claude', role: 'auto', dir: '/code/app', task: '跑测试' };
  assert.equal(checkDispatch(ok, dirs), null);
  assert.match(checkDispatch({ ...ok, dir: '/etc' }, dirs), /不在可派活/);
  assert.match(checkDispatch({ ...ok, dir: '/code/app/../..' }, dirs), /不在可派活/);
  assert.match(checkDispatch({ ...ok, host: 'bash' }, dirs), /宿主/);
  assert.match(checkDispatch({ ...ok, role: 'root' }, dirs), /角色/);
  assert.match(checkDispatch({ ...ok, task: '  ' }, dirs), /空/);
  assert.equal(checkDispatch({ ...ok, role: 'qa', host: 'cursor' }, dirs), null);
});

test('plain is a role only when the CLI takes it, and only on Claude', () => {
  // An older CLI reads `--plain` as a word of the task. cursor-agent would run
  // the task as its own option or subcommand (`- x`, `--version`, `logout`).
  const plain = { host: 'claude', role: 'plain', dir: '/code/app', task: '看看' };
  assert.match(checkDispatch(plain, dirs), /还不支持直接对话/);
  assert.equal(checkDispatch(plain, dirs, true), null);
  assert.equal(checkDispatch({ ...plain, host: 'cursor' }, dirs, true), '直接对话目前只支持 Claude');
  assert.equal(checkDispatch({ ...plain, host: 'dsh' }, dirs, true), '直接对话目前只支持 Claude');
  assert.match(checkDispatch({ ...plain, task: ' ' }, dirs, true), /空/);
});

test('ended plain sessions stay on the list; only copies leave it', () => {
  // `plain` is a role on the wire: an empty one is what marks a copy.
  const row = (id, role) => ({ session_id: id, host: 'claude', role, dir: '/code/app', task: 't' });
  const shown = recentRows([row('p', 'plain'), row('c', ''), row('q', 'qa')]).map((r) => r.session_id);
  assert.deepEqual(shown, ['p', 'q']);
});

// ── acting on tasks, with a stand-in for the agent-office binary ───────────
let OP1 = randomUUID(); // a new one per office: the bridge remembers ids
const OP2 = '22222222-2222-4222-8222-222222222222';
const SID = 'aaaaaaaa-0000-4000-8000-000000000001';
const jl = (rows) => rows.map((r) => JSON.stringify(r) + '\n').join('');
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const until = async (f, why) => { for (let i = 0; i < 400; i++) { const v = f(); if (v) return v; await sleep(25); } assert.fail(`timed out: ${why}`); };

// What the stand-in does, from `plan.json` beside it; every real call is
// appended to `calls.jsonl`. `say --task` with no value is the version question and
// is not one. Given `--op-id`, a finished operation answers from its own journal.
const FAKE = `#!${process.execPath}
const fs = require('fs'), path = require('path');
const at = (f) => path.join(path.dirname(process.argv[1]), f);
const args = process.argv.slice(2);
const plan = JSON.parse(fs.readFileSync(at('plan.json'), 'utf8'));
if (args.join(' ') === 'say --task') {
  if (plan.version === 2) console.log(JSON.stringify({ ok: false, op: 'say', code: 'bad_request', error: 'x', retry: 'never' }));
  else console.error(plan.version === 1 ? 'Error: 用法：agent-office say --host claude|cursor --session <id> --dir <目录> -- <消息>' : 'boom');
  process.exit(2);
}
if (args[0] === 'dispatch' && args.includes('--plain') && args.at(-1) === '--') {
  // The plain question, answered as the CLI with \`--plain\` and as one before it.
  fs.appendFileSync(at('probes'), args.join(' ') + '\\n');
  const error = plan.plain ? '--submit 要带任务' : '用法：agent-office dispatch (--role <角色> | --auto) [任务…]';
  console.log(JSON.stringify({ ok: false, op: 'dispatch', op_id: '', code: 'bad_request', retry: 'never', host: '', role: '', dir: '', error }));
  process.exit(1);
}
fs.appendFileSync(at('calls.jsonl'), JSON.stringify(args) + '\\n');
fs.writeFileSync(at('pid'), String(process.pid));
const end = args.indexOf('--') < 0 ? args.length : args.indexOf('--');
const opt = (k) => { const i = args.indexOf(k); return i >= 0 && i < end ? args[i + 1] : undefined; };
const id = opt('--op-id'), op = args[0];
const file = id && at('op-' + id);
if (op === 'op') {
  if (plan.query) { setTimeout(() => console.log(JSON.stringify(plan.query)), plan.querySleep || 0); }
  else {
    const done = fs.existsSync(file);
    console.log(JSON.stringify({ ok: true, op: 'op', op_id: id, state: done ? 'done' : 'none', receipt: done ? JSON.parse(fs.readFileSync(file)) : null }));
  }
} else if (file && fs.existsSync(file)) {
  const r = JSON.parse(fs.readFileSync(file));
  console.log(JSON.stringify({ ...r, replayed: true }));
  process.exitCode = r.ok ? 0 : 1;
} else setTimeout(() => {
  fs.appendFileSync(at('effects'), op + '\\n');
  const r = plan.receipt ? { ...plan.receipt } : { ok: true, op, op_id: id, task: 17, session_id: opt('--task') || opt('--session') || 'new-session', host: 'claude', dir: opt('--dir'), copy: false, replayed: false, interrupted: false,
    final: { run: 'running', archived: op === 'finish', pid: 1, cli_state: 'working', verified_by: 'claude-agents', checked_at: 1, leftover: [], note: null } };
  if (r.op_id === '$id') r.op_id = id;
  if (file && plan.journal !== false) fs.writeFileSync(file, JSON.stringify(r));
  if (plan.stderr) console.error(plan.stderr);
  if (plan.raw !== undefined) process.stdout.write(plan.raw); else console.log(JSON.stringify(r));
  process.exitCode = plan.code ?? (r.ok ? 0 : 1);
}, plan.sleep || 0);
`;

const FAKE_BIN = join(HOME, 'stand-in');
writeFileSync(FAKE_BIN, FAKE);
chmodSync(FAKE_BIN, 0o755);

// An office in a temporary folder: a root with a repository `app` and an
// excluded `ro`, a folder outside the root, and the stand-in binary.
function office(plan = {}) {
  if (!plan.query) OP1 = randomUUID();
  const top = realpathSync(tmpDir('ao-ops-'));
  const at = (...p) => join(top, ...p);
  for (const d of ['root/app', 'root/ro', 'outside', 'bin', 'state']) mkdirSync(at(d), { recursive: true });
  execFileSync('git', ['-C', at('root/app'), 'init', '-q']);
  const setPlan = (p) => writeFileSync(at('bin/plan.json'), JSON.stringify({ version: 2, ...p }));
  setPlan(plan);
  symlinkSync(FAKE_BIN, at('bin/agent-office')); // one file: macOS checks each new executable, which is slow
  const row = (id, extra = {}) => ({ session_id: id, host: 'claude', role: 'qa', dir: at('root/app'), task: '跑测试', ref: 17, at: 1, copy_of: null, lineage: [], ...extra });
  const writeLedger = (rows) => writeFileSync(at('state/dispatched.jsonl'), jl(rows));
  writeLedger([row(SID)]);
  const cfg = { roots: [at('root')], exclude: [at('root/ro')], bin: at('bin/agent-office'), socket: at('state/office.sock'), stateDirs: [at('state')], dshHome: at('dsh') };
  const o = {
    at, cfg, row, writeLedger, setPlan, live: { agents: [], tasks: [] },
    calls: () => (existsSync(at('bin/calls.jsonl')) ? readFileSync(at('bin/calls.jsonl'), 'utf8').trim().split('\n').map((l) => JSON.parse(l)) : []),
    effects: () => (existsSync(at('bin/effects')) ? readFileSync(at('bin/effects'), 'utf8').trim().split('\n') : []),
  };
  o.ctx = { cfg, state: () => o.live, ledger: () => readLedger(cfg.stateDirs) };
  o.ask = (op, args, bridge = respond) => {
    const answer = bridge({ type: 'req', id: 'r1', op, args }, o.ctx);
    requests.add(answer);
    const done = () => requests.delete(answer);
    answer.then(done, done);
    return answer;
  };
  return o;
}
const NEW_OPS = ['redirect', 'stop', 'finish', 'unarchive', 'cancel'];
const argsFor = (op, extra = {}) => ({ session_id: SID, client_id: OP1, ...(op === 'say' || op === 'redirect' ? { text: '继续' } : {}), ...(op === 'cancel' ? { target: OP2 } : {}), ...extra });
// A restarted bridge: the same code with nothing remembered.
let restarts = 0;
const restarted = async () => import(`./bridge.mjs?restart=${++restarts}`);

test('each operation reaches the CLI as one command on that task, and its receipt reaches the page', async () => {
  // The id is what makes a retry safe, and the text must never be read as a
  // flag: either going wrong runs something nobody asked for.
  for (const op of ['say', ...NEW_OPS]) {
    const o = office();
    const r = await o.ask(op, argsFor(op, op === 'say' || op === 'redirect' ? { text: '--add-dir=/' } : {}));
    assert.equal(r.ok, true, JSON.stringify(r));
    assert.equal(r.data.op, op);
    assert.equal(r.data.op_id, OP1);
    assert.equal(r.data.final.verified_by, 'claude-agents');
    assert.deepEqual(o.calls(), [[op, '--task', SID, '--op-id', OP1, ...(op === 'cancel' ? ['--target', OP2] : []), ...(op === 'say' || op === 'redirect' ? ['--', '--add-dir=/'] : [])]]);
  }
});

test('an id in capitals is the same id', async () => {
  // The CLI answers in lower case. Taken for another request's, its receipt
  // would turn a success into "unknown".
  const o = office();
  o.setPlan({ journal: false, receipt: { ok: true, op: 'stop', op_id: OP1, session_id: SID, final: { run: 'stopped' } } });
  assert.equal((await o.ask('stop', argsFor('stop', { client_id: OP1.toUpperCase() }))).ok, true);
  assert.equal(o.calls()[0][4], OP1.toUpperCase(), 'passed on as it came');
  o.setPlan({ query: { ok: true, op: 'op', op_id: OP1, state: 'done', receipt: { ok: true, op_id: OP1, session_id: SID } } });
  assert.equal((await o.ask('op', { client_id: OP1.toUpperCase() })).data.state, 'done');
});

test('a dispatch carries its id to the CLI', async () => {
  const o = office();
  const r = await o.ask('dispatch', { host: 'claude', role: 'auto', dir: o.at('root/app'), task: '--op-id x', client_id: OP1 });
  assert.equal(r.ok, true, JSON.stringify(r));
  assert.deepEqual(o.calls(), [['dispatch', '--submit', '--op-id', OP1, '--agent', 'claude', '--auto', '--dir', o.at('root/app'), '--', '--op-id x']]);
});

test('the plain probe tells the new CLI from the old, and the page hears it in caps', async () => {
  // Offered to an older CLI, a plain dispatch would start a role-less parse
  // error at best; offered nowhere, the page could never start one.
  const nu = office({ plain: true });
  const old = office();
  assert.equal(await cliPlain(nu.cfg), true);
  assert.equal(await cliPlain(nu.cfg), true);
  assert.equal(readFileSync(nu.at('bin/probes'), 'utf8'), 'dispatch --submit --plain --op-id f1a1e000-0000-4000-8000-000000000000 --\n', 'asked once while the binary stays');
  assert.equal(await cliPlain(old.cfg), false);
  assert.deepEqual([...nu.calls(), ...old.calls()], [], 'the probe starts nothing');
  const caps = (plain) => JSON.parse(stateMessage({ agents: [], tasks: [] }, { cfg: nu.cfg, cli: 2, plain })).state.caps.ops;
  assert.ok(caps(true).includes('plain'));
  assert.ok(!caps(false).includes('plain'));
  assert.equal(JSON.parse(stateMessage({ agents: [], tasks: [] }, { cfg: nu.cfg, cli: 1, plain: true })).state.caps, undefined);
});

test('a plain dispatch reaches the CLI as --plain with no role, and only where it is taken', async () => {
  const o = office({ plain: true });
  const r = await o.ask('dispatch', { host: 'claude', role: 'plain', dir: o.at('root/app'), task: '--role qa', client_id: OP1 });
  assert.equal(r.ok, true, JSON.stringify(r));
  assert.deepEqual(o.calls(), [['dispatch', '--submit', '--op-id', OP1, '--agent', 'claude', '--plain', '--dir', o.at('root/app'), '--', '--role qa']]);
  const old = office();
  const no = await old.ask('dispatch', { host: 'claude', role: 'plain', dir: old.at('root/app'), task: 'x', client_id: OP1 });
  assert.equal(no.detail.code, 'bad_request');
  assert.match(no.error, /还不支持直接对话/);
  assert.deepEqual(old.calls(), []);
  // Not on Cursor: cursor-agent would run the task as an option or a
  // subcommand. Refused before the CLI, so nothing is started.
  for (const [host, task] of [['cursor', '- 看看日志'], ['cursor', 'logout'], ['dsh', 'x']]) {
    const no = await o.ask('dispatch', { host, role: 'plain', dir: o.at('root/app'), task, client_id: randomUUID() });
    assert.equal(no.detail.code, 'bad_request');
    assert.equal(no.error, '直接对话目前只支持 Claude');
  }
  assert.equal(o.calls().length, 1);
});

test('a task older than the 30 the page lists can still be acted on', async () => {
  // How many rows are shown is about screen space. Permission read from the
  // shown rows would strand the 31st task, running with nobody able to stop it.
  const o = office();
  o.writeLedger([o.row(SID), ...Array.from({ length: 40 }, (_, i) => o.row(`later-${i}`))]);
  assert.ok(!recentRows(o.ctx.ledger()).some((r) => r.session_id === SID), 'not among those shown');
  o.live = null; // the office is not even running
  const r = await o.ask('stop', argsFor('stop'));
  assert.equal(r.ok, true, JSON.stringify(r));
});

test('a session no dispatch started cannot be acted on, whatever the page or the snapshot says', async () => {
  // It may be the one open in front of somebody on the Mac. `can` is a hint
  // for drawing buttons; taking it as permission lets a forged one through.
  const o = office();
  const hand = { session_id: 'by-hand', source: 'claude-code', cwd: o.at('root/app'), parent: null, group: 'idle' };
  o.live = { agents: [hand, { ...hand, session_id: 'sub', parent: SID }], tasks: [{ session_id: 'by-hand', dir: o.at('root/app'), can: ['say', 'stop', 'redirect', 'finish'] }] };
  for (const op of ['say', ...NEW_OPS]) {
    const r = await o.ask(op, argsFor(op, { session_id: 'by-hand', can: [op], dir: o.at('root/app') }));
    assert.equal(r.ok, false);
    assert.equal(r.detail.code, 'not_dispatched', op);
    assert.equal((await o.ask(op, argsFor(op, { session_id: 'sub' }))).detail.code, 'no_such_task', 'a subagent answers to its parent');
    assert.equal((await o.ask(op, argsFor(op, { session_id: 'nobody' }))).detail.code, 'no_such_task');
  }
  assert.deepEqual(o.calls(), []);
  const sent = JSON.parse(stateMessage(o.live, { ledger: o.ctx.ledger(), cfg: o.cfg, cli: 2 })).state;
  assert.deepEqual(sent.tasks[0].can, [], 'and the page is not offered it');
  assert.equal(sent.agents.length, 2, 'it can still be looked at');
});

test('outside the roots, excluded, or through a link: the CLI is never started', async () => {
  // The four new operations stop and steer agents with every permission: a
  // directory name that looks allowed must not reach one anywhere else.
  const o = office();
  symlinkSync(o.at('outside'), o.at('root/link-out'));
  symlinkSync(o.at('root/ro'), o.at('root/link-ro'));
  mkdirSync(o.at('root-evil'));
  const bad = { outside: 'outside', prefix: 'root-evil', excluded: 'root/ro', 'link-out': 'root/link-out', 'link-ro': 'root/link-ro', dots: 'root/../outside', gone: 'root/gone' };
  o.writeLedger(Object.entries(bad).map(([id, d]) => o.row(id, { dir: `${o.at()}/${d}` })));
  for (const id of Object.keys(bad)) {
    for (const op of ['say', ...NEW_OPS]) {
      const r = await o.ask(op, argsFor(op, { session_id: id, dir: o.at('root/app') }));
      assert.equal(r.ok, false, `${op} ${id}`);
      assert.equal(r.detail.code, 'unsupported', `${op} ${id}`);
      assert.equal(r.detail.retry, 'never');
    }
    const q = await o.ask('op', { client_id: OP1, session_id: id });
    assert.equal(q.detail?.code, 'unsupported', `op ${id}`);
    const d = await o.ask('dispatch', { host: 'claude', role: 'qa', dir: `${o.at()}/${bad[id]}`, task: 'x', client_id: OP1 });
    assert.equal(d.detail?.code, 'bad_request', `dispatch ${id}`);
  }
  assert.deepEqual(o.calls(), []);
  // A task that was fine becomes unreachable when its directory is swapped.
  o.writeLedger([o.row(SID)]);
  rmSync(o.at('root/app'), { recursive: true });
  symlinkSync(o.at('outside'), o.at('root/app'));
  assert.equal((await o.ask('stop', argsFor('stop'))).detail.code, 'unsupported');
  assert.deepEqual(o.calls(), []);
});

test('an exclusion holds however its name is spelled, and a linked root still works', () => {
  // The Mac's file system ignores letter case, so an excluded checkout has
  // more than one name.
  const o = office();
  const upper = o.at('root/RO');
  if (existsSync(upper)) assert.equal(allowedDir(upper, o.cfg.roots, o.cfg.exclude), false);
  symlinkSync(o.at('root'), o.at('alias'));
  assert.equal(allowedDir(o.at('root/app'), [o.at('alias')], [o.at('alias/ro')]), true);
  assert.equal(allowedDir(o.at('root/ro'), [o.at('alias')], [o.at('alias/ro')]), false);
  assert.equal(allowedDir('app', o.cfg.roots), false, 'a relative name depends on where the bridge started');
});

test('a repository cannot offer a worktree that is outside the roots', async () => {
  // `git worktree list` is data inside a repository. Offering whatever it
  // names would let that data choose where an agent with every permission runs.
  const o = office();
  const app = o.at('root/app');
  execFileSync('git', ['-C', app, '-c', 'user.email=a@b', '-c', 'user.name=a', 'commit', '-q', '--allow-empty', '-m', 'x']);
  execFileSync('git', ['-C', app, 'worktree', 'add', '-q', '-b', 'out', o.at('outside/wt')]);
  execFileSync('git', ['-C', app, 'worktree', 'add', '-q', '-b', 'in', o.at('root/wt')]);
  const paths = (await o.ask('dirs', {})).data.dirs.map((d) => d.path).sort();
  assert.deepEqual(paths, [app, o.at('root/wt')]);
  const r = await o.ask('dispatch', { host: 'claude', role: 'qa', dir: o.at('outside/wt'), task: 'x' });
  assert.equal(r.ok, false);
  assert.deepEqual(o.calls(), []);
});

test('a request without a proper id, text or session is refused before anything runs', async () => {
  // Without an id, a retry after a timeout stops or redirects a second time.
  const o = office();
  const code = async (op, args) => (await o.ask(op, args)).detail?.code;
  for (const op of NEW_OPS) assert.equal(await code(op, argsFor(op, { client_id: undefined })), 'bad_request', op);
  for (const op of ['dispatch', 'say', 'op', ...NEW_OPS]) {
    for (const client_id of ['x', '', 7, `${OP1}\n`, `--${OP1}`]) assert.equal(await code(op, argsFor(op, { client_id })), 'bad_request', `${op} ${client_id}`);
  }
  for (const op of ['say', 'redirect']) {
    for (const text of [undefined, ' ', 7, 'a\0b', '字'.repeat(8001)]) assert.equal(await code(op, argsFor(op, { text })), 'bad_request', `${op}`);
  }
  // `--task 17` means task 17: a session id that reads as a number, or as a
  // flag, could reach another task.
  o.writeLedger([o.row('17'), o.row('#17'), o.row('--all'), o.row('odd', { host: 'codex' })]);
  for (const id of ['17', '#17', '--all']) assert.equal(await code('stop', argsFor('stop', { session_id: id })), 'bad_request', id);
  assert.equal(await code('stop', argsFor('stop', { session_id: 'odd' })), 'wrong_host');
  assert.equal(await code('stop', null), 'bad_request');
  assert.equal(await code('rm', argsFor('stop')), 'unsupported');
  assert.deepEqual(o.calls(), []);
  // Pages from before the id still get to dispatch and reply.
  o.writeLedger([o.row(SID)]);
  assert.equal((await o.ask('say', { session_id: SID, text: '继续' })).ok, true);
  assert.deepEqual(o.calls(), [['say', '--task', SID, '--', '继续']]);
});

test('a session mid-turn is not given a second turn, and a retry is never told it was not sent', async () => {
  // Two turns on one context is two agents. With an id that judgement is the
  // CLI's, after its log: the message being retried may be why it is busy,
  // and "busy, send again" would deliver it twice.
  const o = office();
  o.live.agents = [{ session_id: SID, source: 'claude-code', cwd: o.at('root/app'), parent: null, group: 'working' }];
  const r = await o.ask('say', { session_id: SID, text: 'x' });
  assert.equal(r.detail.code, 'busy');
  assert.match(r.error, /还在干/);
  assert.deepEqual(o.calls(), []);
  assert.equal((await o.ask('say', argsFor('say'))).ok, true);
  // A snapshot from an office that stopped says nothing about now.
  o.live.stale = true;
  assert.equal((await o.ask('say', { session_id: SID, text: 'x' })).ok, true);
});

test('checkTask takes the directory the task was dispatched into, not the live one', () => {
  // The live cwd follows every `cd` the agent makes.
  const o = office();
  o.live.agents = [{ session_id: SID, source: 'claude-code', cwd: o.at('outside'), parent: null, group: 'done' }];
  assert.equal(checkTask('say', { session_id: SID, dir: '/etc' }, o.ctx).dir, o.at('root/app'));
  assert.throws(() => checkTask('say', { session_id: 'x' }, o.ctx), Refusal);
});

test('after a bridge restart, the same id reaches the CLI again and brings back the first receipt', async () => {
  // The bridge forgets on restart; the CLI's log does not. Not passing the
  // id on would run the operation a second time.
  for (const [op, args] of [['redirect', argsFor('redirect')], ['dispatch', null]]) {
    const o = office();
    const a = args || { host: 'claude', role: 'qa', dir: o.at('root/app'), task: 'x', client_id: OP1 };
    const first = await o.ask(op, a);
    assert.equal(first.ok, true, JSON.stringify(first));
    const again = await o.ask(op, a, (await restarted()).respond);
    assert.deepEqual(again.data, { ...first.data, replayed: true });
    assert.equal(o.calls().length, 2);
    assert.deepEqual(o.calls()[0], o.calls()[1]);
    assert.deepEqual(o.effects(), [op], 'it happened once');
  }
});

test('an id reused for something else never gets the first one’s success', async () => {
  // Answering from memory by id alone would report a stop that never ran.
  const o = office();
  assert.equal((await o.ask('say', argsFor('say'))).ok, true);
  const r = await o.ask('stop', argsFor('stop'));
  assert.equal(o.calls().length, 2, 'the CLI is asked');
  assert.equal(r.ok, false, 'its receipt is for the say, not the stop');
  assert.equal(r.detail.retry, 'check');
});

test('permission is checked again even when the answer is remembered', async () => {
  const o = office();
  assert.equal((await o.ask('stop', argsFor('stop'))).ok, true);
  o.cfg.exclude.push(o.at('root/app'));
  assert.equal((await o.ask('stop', argsFor('stop'))).detail.code, 'unsupported');
});

// What the web relay does with a reply, before and after it knows `detail`.
const oldRelay = (r) => (r.ok ? { status: 200, data: r.data } : { status: 502, error: r.error });
const newRelay = (r) => (r.ok ? { status: 200, data: r.data } : { status: 502, error: r.error, detail: r.detail });

test('a failure is a failure on the old relay and on the new one', async () => {
  // A copy that took the message looks like a success unless the reply itself
  // says no: the task would show as answered while another agent edits files.
  const final = { run: 'stopped', archived: false, pid: null, cli_state: 'stopped', verified_by: 'claude-agents', checked_at: 1, leftover: [], note: null };
  for (const [code, retry] of [['copy_stopped', 'check'], ['copy_running', 'check'], ['busy', 'new_op'], ['op_running', 'same_op'], ['unknown', 'check'], ['interactive', 'never']]) {
    const want = { ok: false, op: 'redirect', op_id: '$id', task: 17, session_id: SID, code, error: `失败：${code}`, retry, final };
    const o = office({ receipt: want, stderr: `失败：${code}` });
    const r = await o.ask('redirect', argsFor('redirect'));
    assert.equal(r.ok, false);
    assert.equal(r.data, undefined);
    assert.deepEqual(r.detail, { ...want, op_id: OP1 }, 'the receipt reaches the page whole');
    assert.deepEqual(oldRelay(r), { status: 502, error: `失败：${code}` });
    assert.deepEqual(newRelay(r), { status: 502, error: `失败：${code}`, detail: { ...want, op_id: OP1 } });
  }
});

test('a receipt that says a copy is safe to send again is not believed', async () => {
  for (const code of ['copy_running', 'copy_stopped', 'unknown']) {
    const o = office({ receipt: { ok: false, op: 'say', op_id: '$id', code, error: 'x', retry: 'new_op' } });
    assert.equal((await o.ask('say', argsFor('say'))).detail.retry, 'check', code);
  }
});

test('without a receipt for this very request, the result is unknown and not to be sent again', async () => {
  // The CLI may have died after stopping the session or sending the message.
  // Anything but `check` invites the page to do it twice.
  const good = { ok: true, op: 'stop', op_id: '$id', session_id: SID, final: { run: 'stopped' } };
  const cases = {
    'no output': { raw: '' },
    'a panic': { raw: '', stderr: 'thread main panicked', code: 101 },
    'half a line': { raw: '{"ok":true,' },
    'not an object': { raw: '[]\n' },
    'says ok, exits 1': { receipt: good, code: 1 },
    'says failed, exits 0': { receipt: { ...good, ok: false, code: 'busy', error: 'x', retry: 'new_op' }, code: 0 },
    'another op': { receipt: { ...good, op: 'say' } },
    'another id': { receipt: { ...good, op_id: OP2 } },
    'a failure for another id': { receipt: { ok: false, op: 'stop', op_id: OP2, code: 'busy', error: 'x', retry: 'new_op' } },
    'no id': { receipt: { ...good, op_id: undefined } },
    'no final state': { receipt: { ...good, final: null } },
    'no session': { receipt: { ...good, session_id: null } },
  };
  for (const [name, plan] of Object.entries(cases)) {
    const o = office({ ...plan, journal: false });
    const r = await o.ask('stop', argsFor('stop'));
    assert.equal(r.ok, false, name);
    assert.equal(r.detail.code, 'unknown', name);
    assert.equal(r.detail.retry, 'check', name);
    assert.equal(r.detail.op_id, OP1, name);
    assert.match(r.error, /不要重发/, name);
  }
});

test('a slow CLI is waited for, then left alone to finish', async () => {
  // Killed between stopping a session and waking it, the CLI would leave the
  // task stopped and the message lost, with nothing in the log to say so.
  const o = office({ sleep: 1500 });
  o.cfg.cliWaitMs = 400;
  const r = await o.ask('redirect', argsFor('redirect'));
  assert.equal(r.ok, false);
  assert.equal(r.detail.code, 'unknown');
  assert.equal(r.detail.retry, 'check');
  assert.deepEqual(o.effects(), [], 'it has not got there yet');
  const pid = Number(readFileSync(o.at('bin/pid'), 'utf8'));
  // launchd ends the bridge's whole process group when it restarts it.
  assert.equal(Number(execFileSync('ps', ['-o', 'pgid=', '-p', String(pid)], { encoding: 'utf8' })), pid, 'a process group of its own');
  // Long after the page gave up, it still counts as under way.
  assert.equal((await o.ask('op', { client_id: OP1, session_id: SID })).data.state, 'running');
  await until(() => o.effects().length, 'the CLI finishing');
  await until(() => { try { process.kill(pid, 0); return false; } catch { return true; } }, 'its exit');
  await sleep(100);
  const q = await o.ask('op', { client_id: OP1, session_id: SID });
  assert.equal(q.data.state, 'done');
  assert.equal(q.data.receipt.ok, true);
  assert.equal((await o.ask('redirect', argsFor('redirect'))).data.replayed, true, 'the same id brings its receipt');
  assert.deepEqual(o.effects(), ['redirect'], 'it happened once');
});

test('a missing binary is only safe to retry under the same id', async () => {
  // An earlier try under this id may have run before the binary was replaced.
  const o = office();
  o.cfg.bin = o.at('bin/none');
  const r = await o.ask('say', argsFor('say'));
  assert.equal(r.detail.code, 'office_down');
  assert.equal(r.detail.retry, 'same_op');
  assert.equal((await o.ask('say', { session_id: SID, text: 'x' })).detail.retry, 'new_op', 'with no id there was no earlier try');
});

// ── looking up an operation ────────────────────────────────────────────────
test('looking up an operation never sets it off', async () => {
  // The page looks after a timeout and on every reload. If looking could run
  // a request that never arrived, opening the page would send old messages.
  const o = office();
  for (const session_id of [SID, undefined]) {
    assert.deepEqual((await o.ask('op', { client_id: OP1, session_id, op: 'redirect', text: '继续', task: 'x' })).data, { op_id: OP1, state: 'none', receipt: null });
  }
  assert.deepEqual(o.calls(), [['op', '--op-id', OP1], ['op', '--op-id', OP1]]);
  assert.deepEqual(o.effects(), []);
  const ran = await o.ask('stop', argsFor('stop'));
  assert.deepEqual((await o.ask('op', { client_id: OP1 })).data, { op_id: OP1, state: 'done', receipt: ran.data });
  assert.deepEqual(o.effects(), ['stop']);
});

test('a request the bridge is still handling is running, before the CLI knows of it', async () => {
  // Between its arrival and the CLI's first log line only the bridge knows.
  // `none` would tell the person it never arrived, and they would send again.
  const o = office({ sleep: 600 });
  const going = o.ask('dispatch', { host: 'claude', role: 'qa', dir: o.at('root/app'), task: 'x', client_id: OP1 });
  assert.equal((await o.ask('op', { client_id: OP1.toUpperCase() })).data.state, 'running', 'still listing directories; ids ignore case');
  assert.deepEqual(o.calls(), []);
  await until(() => o.calls().length, 'the dispatch to start');
  assert.equal((await o.ask('op', { client_id: OP1 })).data.state, 'running');
  assert.equal(o.calls().length, 1, 'the CLI was not asked');
  assert.equal((await going).ok, true);
  assert.equal((await o.ask('op', { client_id: OP1 })).data.state, 'done');
});

test('a request that arrives during a lookup is running, not missing', async () => {
  OP1 = randomUUID();
  const none = { ok: true, op: 'op', op_id: OP1, state: 'none', receipt: null };
  const o = office({ sleep: 1500, query: none, querySleep: 500 });
  const looking = o.ask('op', { client_id: OP1 });
  await until(() => o.calls().length, 'the lookup to start');
  const going = o.ask('stop', argsFor('stop'));
  assert.equal((await looking).data.state, 'running');
  await going;
});

test('a receipt is shown only while its session’s directory is allowed', async () => {
  // A receipt says what a session was doing. The folders allowed may have
  // been narrowed since it ran.
  const receipt = (extra = {}) => ({ ok: false, op: 'stop', op_id: OP1, session_id: SID, code: 'stop_timeout', error: '没停下来', retry: 'check', final: null, ...extra });
  const look = async (rec, args = {}, change = () => {}) => {
    const o = office({ query: {} });
    o.setPlan({ query: { ok: true, op: 'op', op_id: OP1, state: 'done', receipt: typeof rec === 'function' ? rec(o) : rec } });
    change(o);
    return o.ask('op', { client_id: OP1, ...args });
  };
  assert.deepEqual((await look(receipt())).data.receipt, receipt());
  for (const change of [(o) => o.cfg.exclude.push(o.at('root/app')), (o) => { o.cfg.roots = [o.at('outside')]; }, (o) => rmSync(o.at('root/app'), { recursive: true }), (o) => o.writeLedger([])]) {
    const r = await look(receipt(), {}, change);
    assert.equal(r.ok, false);
    assert.equal(r.detail.code, 'unsupported');
    assert.ok(!JSON.stringify(r).includes('没停下来'));
  }
  assert.equal((await look(receipt(), { session_id: 'other' }, (o) => o.writeLedger([o.row(SID), o.row('other')]))).detail.code, 'bad_request', 'another session’s operation');
  // A dispatch that failed, or whose ledger write did, has only its folder.
  // The person needs that receipt most: it says not to dispatch again.
  const lost = (dir) => (o) => receipt({ op: 'dispatch', session_id: 'not-on-ledger', dir: o.at(dir), code: 'unknown' });
  assert.equal((await look(lost('root/app'))).data.state, 'done');
  assert.equal((await look(lost('outside'))).detail.code, 'unsupported');
});

test('a lookup that fails or makes no sense is never `none`', async () => {
  // `none` is the one answer that lets the person send again.
  const ok = { ok: true, op: 'op', op_id: OP1, state: 'none', receipt: null };
  for (const query of [{ ...ok, ok: false }, { ...ok, op_id: OP2 }, { ...ok, op: 'say' }, { ...ok, state: 'gone' }, { ...ok, state: 'done' }, { ...ok, state: 'done', receipt: { ok: true, op_id: OP2 } }, 'x']) {
    const r = await office({ query }).ask('op', { client_id: OP1 });
    assert.equal(r.ok, false, JSON.stringify(query));
    assert.equal(r.detail.code, 'unknown');
    assert.equal(r.detail.retry, 'check');
  }
  const slow = office({ query: ok, querySleep: 5000 });
  slow.cfg.queryWaitMs = 300;
  assert.equal((await slow.ask('op', { client_id: OP1 })).detail.code, 'unknown');
  for (const state of ['running', 'unknown']) {
    assert.deepEqual((await office({ query: { ...ok, state } }).ask('op', { client_id: OP1 })).data, { op_id: OP1, state, receipt: null });
  }
});

// ── queued replies, and the related session in the way ─────────────────────
test('a reply is queued only when the page asked for exactly that', async () => {
  // A queued message is delivered later, with nobody watching. Pages that
  // know nothing of queues must keep getting a refusal they can see.
  for (const [op, extra] of [['say', {}], ['say', { queue: false }], ['say', { queue: 'true' }], ['say', { queue: 1 }], ['redirect', { queue: true }], ['stop', { queue: true }]]) {
    const o = office();
    assert.equal((await o.ask(op, argsFor(op, extra))).ok, true);
    assert.ok(!o.calls()[0].includes('--queue'), `${op} ${JSON.stringify(extra)}`);
  }
  const o = office();
  assert.equal((await o.ask('say', argsFor('say', { queue: true, text: '--queue' }))).ok, true);
  assert.deepEqual(o.calls(), [['say', '--task', SID, '--op-id', OP1, '--queue', '--', '--queue']]);
  assert.equal((await o.ask('say', { session_id: SID, text: 'x', queue: true })).detail.code, 'bad_request', 'without an id it could not be cancelled');
  const old = office({ version: 1 });
  old.writeLedger([old.row(SID, { host: 'cursor' })]);
  assert.equal((await old.ask('say', argsFor('say', { queue: true }))).detail.code, 'unsupported');
  assert.deepEqual(old.calls(), []);
});

test('old subagents may run again only on an exact, well-placed consent', async () => {
  // They can repeat whatever commands they were running. A careless `true`
  // must not count as the person's yes, and a consent dropped in silence
  // would send something other than what was confirmed.
  for (const op of ['say', 'redirect']) {
    const o = office();
    assert.equal((await o.ask(op, argsFor(op, { text: '--allow-resume' }))).ok, true);
    assert.deepEqual(o.calls(), [[op, '--task', SID, '--op-id', OP1, '--', '--allow-resume']], 'never on its own');
    const yes = office();
    assert.equal((await yes.ask(op, argsFor(op, { allow_resume: true }))).ok, true);
    assert.deepEqual(yes.calls(), [[op, '--task', SID, '--op-id', OP1, '--allow-resume', '--', '继续']]);

    const no = office();
    for (const allow_resume of ['true', 1, 0, '', false, null, {}, [true]]) {
      const r = await no.ask(op, argsFor(op, { allow_resume }));
      assert.deepEqual([r.ok, r.detail?.code, r.detail?.retry], [false, 'bad_request', 'never'], `${op} ${JSON.stringify(allow_resume)}`);
    }
    // Queued, it would take effect later, with nobody watching.
    assert.equal((await no.ask(op, argsFor(op, { allow_resume: true, queue: true }))).detail.code, 'bad_request', op);
    assert.equal((await no.ask(op, argsFor(op, { allow_resume: true, client_id: undefined }))).detail.code, 'bad_request', op);
    assert.deepEqual(no.calls(), []);
  }
  const o = office();
  for (const op of ['stop', 'finish', 'unarchive', 'cancel']) assert.equal((await o.ask(op, argsFor(op, { allow_resume: true }))).detail?.code, 'bad_request', op);
  const dispatch = { host: 'claude', role: 'qa', dir: o.at('root/app'), task: 'x', client_id: OP1, allow_resume: true };
  assert.equal((await o.ask('dispatch', dispatch)).detail?.code, 'bad_request');
  // Consent widens nothing else.
  o.cfg.exclude.push(o.at('root/app'));
  assert.equal((await o.ask('say', argsFor('say', { allow_resume: true }))).detail.code, 'unsupported');
  assert.deepEqual(o.calls(), []);
  const old = office({ version: 1 });
  old.writeLedger([old.row(SID, { host: 'cursor' })]);
  assert.equal((await old.ask('say', argsFor('say', { allow_resume: true }))).detail.code, 'unsupported', 'not sent without it');
  assert.deepEqual(old.calls(), []);
});

test('the turn a message answers goes to the CLI, and a bad one sends nothing', async () => {
  // It keeps an answer to an old question from reaching a new turn. Dropped
  // or rounded, the message would go out without that check.
  const queue = { queue: true }, consent = { allow_resume: true };
  for (const [op, extra, flags] of [['say', {}, []], ['say', queue, ['--queue']], ['say', consent, ['--allow-resume']], ['redirect', {}, []], ['redirect', consent, ['--allow-resume']]]) {
    const o = office();
    const r = await o.ask(op, argsFor(op, { ...extra, expect_turn: 3, text: '--expect-turn 9' }));
    assert.equal(r.ok, true, JSON.stringify(r));
    assert.deepEqual(o.calls(), [[op, '--task', SID, '--op-id', OP1, ...flags, '--expect-turn', '3', '--', '--expect-turn 9']]);
    const plain = office();
    await plain.ask(op, argsFor(op, extra));
    assert.ok(!plain.calls()[0].includes('--expect-turn'), 'never on its own');
  }
  const o = office();
  assert.equal((await o.ask('say', argsFor('say', { expect_turn: Number.MAX_SAFE_INTEGER, client_id: undefined }))).ok, true);
  assert.deepEqual(o.calls()[0].slice(-4), ['--expect-turn', '9007199254740991', '--', '继续']);
  const no = office();
  for (const op of MESSAGES) {
    for (const expect_turn of [0, -1, 1.5, '3', '', null, true, [3], {}, NaN, Infinity, Number.MAX_SAFE_INTEGER + 1]) {
      const { ok, detail } = await no.ask(op, argsFor(op, { expect_turn }));
      assert.deepEqual([ok, detail?.code, detail?.retry, detail?.sent], [false, 'bad_request', 'never', false], `${op} ${String(expect_turn)}`);
    }
  }
  for (const op of ['stop', 'finish', 'unarchive', 'cancel']) assert.equal((await no.ask(op, argsFor(op, { expect_turn: 3 }))).detail?.code, 'bad_request', op);
  assert.equal((await no.ask('dispatch', { host: 'claude', role: 'qa', dir: no.at('root/app'), task: 'x', client_id: OP1, expect_turn: 3 })).detail?.code, 'bad_request');
  assert.deepEqual(no.calls(), []);
  const old = office({ version: 1 });
  old.writeLedger([old.row(SID, { host: 'cursor' })]);
  const refused = (await old.ask('say', argsFor('say', { expect_turn: 3 }))).detail;
  assert.deepEqual([refused?.code, refused?.sent], ['unsupported', false], 'not sent without the check');
  assert.deepEqual(old.calls(), []);
  const want = { ok: false, op: 'say', op_id: '$id', task: 17, session_id: SID, code: 'stale', error: '已经到了新的一轮', retry: 'new_op', sent: false, final: null };
  const stale = office({ receipt: want });
  assert.deepEqual((await stale.ask('say', argsFor('say', { expect_turn: 3 }))).detail, { ...want, op_id: OP1 });
});

test('the turn a message answers is part of the request: kept on every retry, and another one is another request', async () => {
  // Answered from memory, a reply meant for turn 4 would get the success of
  // the one for turn 3; a retry that lost its turn would go unchecked.
  for (const op of MESSAGES) {
    const o = office({ receipt: { ok: true, op, op_id: '$id', session_id: SID, sent: true, final: { run: 'running' } } });
    const turns = () => o.calls().map((c) => (c.includes('--expect-turn') ? c[c.indexOf('--expect-turn') + 1] : null));
    const ask = (expect_turn, bridge) => o.ask(op, argsFor(op, expect_turn === undefined ? {} : { expect_turn }), bridge);
    assert.equal((await ask(1e3)).ok, true);
    assert.deepEqual(turns(), ['1000'], 'plain digits, however it was written');
    assert.equal((await ask(1000)).ok, true);
    assert.deepEqual(turns(), ['1000'], 'the same request, from memory');
    assert.equal((await ask(1000, (await restarted()).respond)).data.replayed, true);
    assert.deepEqual(o.calls()[1], o.calls()[0], 'the same command after a restart');
    // Each of these must reach the CLI, whose word on it reaches the page.
    const conflict = { ok: false, op, op_id: OP1, task: 17, session_id: SID, code: 'op_conflict', error: '编号用过了', retry: 'never', sent: null, final: null };
    writeFileSync(o.at('bin', `op-${OP1}`), JSON.stringify(conflict));
    for (const other of [1001, undefined]) {
      const r = await ask(other);
      assert.deepEqual([r.ok, r.detail], [false, { ...conflict, replayed: true }], `${op} ${other}`);
    }
    assert.deepEqual(turns(), ['1000', '1000', '1001', null], 'and none is made up for one without');
    assert.deepEqual(o.effects(), [op]);
  }
  // One whose result was not known is asked again as it was.
  const o = office({ raw: '', journal: false });
  for (let i = 0; i < 2; i++) await o.ask('say', argsFor('say', { queue: true, expect_turn: 7 }));
  assert.equal(o.calls().length, 2);
  assert.deepEqual(o.calls()[1], o.calls()[0]);
  assert.ok(o.calls()[0].includes('--expect-turn'));
});

test('the warning that old subagents would run again reaches the page whole', async () => {
  // The page asks for consent on this code; a changed `retry` or a lost note
  // would leave the person unable to go on, or going on unwarned.
  const note = '再次续聊时，之前的子代理会恢复，可能重复执行命令';
  const final = { run: 'stopped', archived: false, pid: null, cli_state: 'stopped', verified_by: 'claude-agents', checked_at: 1, leftover: [], note };
  for (const op of ['say', 'redirect']) {
    const want = { ok: false, op, op_id: '$id', task: 17, session_id: SID, code: 'resumes_agents', error: '之前的子代理会恢复', retry: 'new_op', final };
    const o = office({ receipt: want });
    const r = await o.ask(op, argsFor(op));
    assert.deepEqual([r.ok, r.error, r.detail], [false, want.error, { ...want, op_id: OP1 }]);
    assert.deepEqual((await o.ask('op', { client_id: OP1, session_id: SID })).data.receipt, { ...want, op_id: OP1 });
  }
  // The page warns before sending, so the flag has to survive every cut.
  const o = office();
  const tasks = [true, false].map((resumes_agents, i) => bigTask(o, `w${i}`, { group: 'waiting', text: emoji, resumes_agents }));
  for (const max of [STATE_BYTES, 3500]) {
    const { state } = JSON.parse(stateMessage({ agents: [], tasks }, { cfg: o.cfg, cli: 2, max }));
    assert.deepEqual(state.tasks.map((t) => t.resumes_agents), [true, false], `${max}`);
    assert.equal([...state.tasks[0].text].length, max === STATE_BYTES ? [...emoji].length : 200);
  }
});

test('a queued reply is never remembered as the last word', async () => {
  // It is delivered, dropped or cancelled later. Answering a retry from
  // memory would say "still queued" for half an hour after it was sent.
  const final = { run: 'idle' };
  const o = office({ receipt: { ok: true, op: 'say', op_id: '$id', session_id: SID, queued: true, blocked_by: 'background', final } });
  const first = await o.ask('say', argsFor('say', { queue: true }));
  assert.deepEqual([first.data.queued, first.data.blocked_by], [true, 'background']);
  writeFileSync(o.at('bin', `op-${OP1}`), JSON.stringify({ ok: true, op: 'say', op_id: OP1, session_id: SID, copy: false, final }));
  const later = await o.ask('say', argsFor('say', { queue: true }));
  assert.equal(later.data.queued, undefined);
  assert.equal(later.data.replayed, true);
});

test('cancelling names one message by its id, in a task the page may act on', async () => {
  // The target becomes a command argument, and cancelling somebody else's
  // message loses it without a trace.
  const o = office();
  for (const target of [undefined, '', 'x', 7, '--all', `${OP2}/../x`]) {
    const r = await o.ask('cancel', argsFor('cancel', { target }));
    assert.equal(r.detail?.code, 'bad_request', String(target));
  }
  for (const client_id of [undefined, 'x']) assert.equal((await o.ask('cancel', argsFor('cancel', { client_id }))).detail.code, 'bad_request');
  assert.equal((await o.ask('cancel', argsFor('cancel', { session_id: 'not-ours' }))).detail.code, 'no_such_task');
  o.cfg.exclude.push(o.at('root/app'));
  assert.equal((await o.ask('cancel', argsFor('cancel'))).detail.code, 'unsupported');
  assert.deepEqual(o.calls(), []);
});

test('refusals about a queued reply reach the page as the CLI gave them', async () => {
  for (const [op, code, retry] of [['say', 'queue_full', 'new_op'], ['say', 'stale', 'new_op'], ['cancel', 'already_sent', 'never']]) {
    const o = office({ receipt: { ok: false, op, op_id: '$id', session_id: SID, code, error: code, retry, final: null } });
    const { detail } = await o.ask(op, argsFor(op));
    assert.deepEqual([detail.code, detail.retry], [code, retry]);
  }
});

test('a cancelled message is a failure that was not delivered, and the cancel itself succeeds', async () => {
  // Shown as a success, the person would wait for an answer to something the
  // agent never got. `new_op` is right here: it is certain nothing was sent.
  const o = office({ receipt: { ok: true, op: 'cancel', op_id: '$id', session_id: SID } });
  assert.equal((await o.ask('cancel', argsFor('cancel'))).ok, true);
  const cancelled = { ok: false, op: 'say', op_id: OP2, task: 17, session_id: SID, queued: false, code: 'cancelled', error: '排队的消息已取消，没有送达', retry: 'new_op', final: null };
  writeFileSync(o.at('bin', `op-${OP2}`), JSON.stringify(cancelled));
  assert.deepEqual((await o.ask('op', { client_id: OP2, session_id: SID })).data, { op_id: OP2, state: 'done', receipt: cancelled });
  o.setPlan({ receipt: cancelled, journal: false });
  rmSync(o.at('bin', `op-${OP2}`));
  const again = await o.ask('say', argsFor('say', { client_id: OP2, queue: true }));
  assert.deepEqual([again.ok, again.error, again.detail], [false, cancelled.error, cancelled]);
});

test('what a reply waits for has one shape everywhere', async () => {
  // The page reads `blocked_by` and `other` from the receipt, a lookup and
  // the task. The CLI leaves an empty `other` out, and puts a lookup's
  // inside its receipt.
  const receipt = { ok: true, op: 'say', op_id: OP1, session_id: SID, queued: true, blocked_by: 'background', final: { run: 'idle' } };
  const both = { blocked_by: 'background', other: null };
  const query = { ok: true, op: 'op', op_id: OP1, state: 'queued', blocked_by: 'background', receipt };
  const look = async (q, change = () => {}) => { const o = office({ query: q }); change(o); return o.ask('op', { client_id: OP1, session_id: SID }); };
  assert.deepEqual((await look(query)).data, { op_id: OP1, state: 'queued', receipt: { ...receipt, ...both }, ...both });
  assert.deepEqual((await look({ ...query, receipt: null })).data, { op_id: OP1, state: 'queued', receipt: null, ...both });
  assert.deepEqual((await look({ ...query, blocked_by: 'locked' })).data.blocked_by, 'locked', 'the current reason, not the first');
  assert.equal((await office({ query }).ask('op', { client_id: OP1 })).data.state, 'queued');
  const o = office({ query });
  o.cfg.exclude.push(o.at('root/app'));
  const refused = await o.ask('op', { client_id: OP1 });
  assert.equal(refused.detail.code, 'unsupported', 'a queued receipt is a receipt: same permission');

  const q = office({ receipt: { ...receipt, op_id: '$id' } });
  const sent = await q.ask('say', argsFor('say', { queue: true }));
  assert.deepEqual([sent.data.blocked_by, sent.data.other], ['background', null]);
  const task = bigTask(q, SID, { queued: { op_id: OP1, text: 'x', at: 1, blocked_by: 'SECRET' } });
  const state = JSON.parse(stateMessage({ agents: [], tasks: [task] }, { ledger: q.ctx.ledger(), cfg: q.cfg, cli: 2 })).state;
  assert.deepEqual(state.tasks[0].queued, { op_id: OP1, text: 'x', at: 1, blocked_by: null, other: null });
});

test('a related session outside the allowed folders is never named', async () => {
  // `other` sends the person to the session in the way. That one may be in
  // an excluded checkout, whose task titles are not for the web.
  const other = (id) => ({ task: 9, session_id: id, title: 'SECRET 标题' });
  const ids = { mine: true, ro: false, linked: false, gone: false, stranger: false, 'live-in': true, 'live-out': false };
  const set = (o) => {
    symlinkSync(o.at('outside'), o.at('root/link'));
    o.writeLedger([o.row(SID), o.row('mine'), o.row('ro', { dir: o.at('root/ro') }), o.row('linked', { dir: o.at('root/link') }), o.row('gone', { dir: o.at('root/gone') })]);
    o.live = { agents: [['live-in', 'root/app'], ['live-out', 'outside']].map(([session_id, d]) => ({ session_id, source: 'claude-code', cwd: o.at(d), parent: null, group: 'working' })) };
  };
  const check = (reply, seen, why) => {
    assert.equal(JSON.stringify(reply).includes('SECRET'), seen, `${why}: ${JSON.stringify(reply)}`);
  };
  for (const [id, seen] of Object.entries(ids)) {
    const final = { run: 'idle', note: 'SECRET 在干活' };
    const refused = { ok: false, op: 'say', op_id: '$id', session_id: SID, code: 'sibling_busy', error: 'SECRET 标题 正在干活', retry: 'new_op', other: other(id), final };
    const o = office({ receipt: refused });
    set(o);
    const r = await o.ask('say', argsFor('say'));
    assert.deepEqual([r.ok, r.detail.code, r.detail.retry], [false, 'sibling_busy', 'new_op']);
    assert.deepEqual(r.detail.other, seen ? other(id) : null);
    assert.equal(r.error, r.detail.error);
    check(r, seen, `refused ${id}`);

    const looked = await o.ask('op', { client_id: OP1, session_id: SID });
    assert.equal(looked.data.state, 'done');
    check(looked, seen, `looked up ${id}`);
    o.setPlan({ query: { ok: true, op: 'op', op_id: OP1, state: 'queued', blocked_by: 'sibling_busy', other: other(id), receipt: null } });
    const waiting = await o.ask('op', { client_id: OP1 });
    assert.deepEqual(waiting.data.other, seen ? other(id) : null);
    // Inside the queued receipt, as the CLI has it.
    o.setPlan({ query: { ok: true, op: 'op', op_id: OP1, state: 'queued', blocked_by: 'sibling_busy', receipt: { ok: true, op: 'say', op_id: OP1, session_id: SID, queued: true, blocked_by: 'sibling_busy', other: other(id), final } } });
    const inside = await o.ask('op', { client_id: OP1 });
    assert.deepEqual([inside.data.other, inside.data.receipt.other], seen ? [other(id), other(id)] : [null, null]);
    check(inside, seen, `queued lookup ${id}`);

    const q = office({ receipt: { ok: true, op: 'say', op_id: '$id', session_id: SID, queued: true, blocked_by: 'sibling_busy', other: other(id), final } });
    set(q);
    check(await q.ask('say', argsFor('say', { queue: true })), seen, `queued ${id}`);

    const task = bigTask(q, SID, { queued: { op_id: OP1, text: 'x', at: 1, blocked_by: 'sibling_busy', other: other(id) } });
    const sent = JSON.parse(stateMessage({ ...q.live, tasks: [task, { ...task, other: other(id), queued: null }] }, { ledger: q.ctx.ledger(), cfg: q.cfg, cli: 2 })).state;
    check(sent, seen, `snapshot ${id}`);
    assert.equal(sent.tasks[0].queued.text, 'x');
  }
  // Remembered replies are judged again too.
  const o = office({ receipt: { ok: true, op: 'stop', op_id: '$id', session_id: SID, other: other('mine'), final: { run: 'idle' } } });
  set(o);
  mkdirSync(o.at('root/other'));
  o.writeLedger([o.row(SID), o.row('mine', { dir: o.at('root/other') })]);
  check(await o.ask('stop', argsFor('stop')), true, 'allowed');
  o.cfg.exclude.push(o.at('root/other'));
  check(await o.ask('stop', argsFor('stop')), false, 'remembered');
  assert.equal(o.calls().length, 1);
  assert.equal(hideOther({ other: other('mine'), error: 'x' }, { ...o.ctx, ledger: () => { throw new Error('EACCES'); } }).other, null);
});

// ── whether the message was sent ───────────────────────────────────────────
const MESSAGES = ['say', 'redirect'];

test('whether a message was sent is the CLI’s word, on every way it reaches the page', async () => {
  // Only the CLI knows which step it got to. Guessing for one that does not
  // say would turn "not known" into "not sent", and the message goes twice.
  const final = { run: 'idle' };
  for (const op of MESSAGES) {
    for (const sent of [true, false, null, undefined]) {
      const word = sent === undefined ? {} : { sent };
      const said = (x, why) => assert.deepEqual([Object.hasOwn(x, 'sent'), x.sent], [sent !== undefined, sent], `${op} ${sent} ${why}`);
      for (const receipt of [
        { ok: true, op, op_id: '$id', session_id: SID, copy: false, final, ...word },
        { ok: false, op, op_id: '$id', session_id: SID, code: 'stop_timeout', error: 'x', retry: 'check', final, ...word },
        { ok: false, op, op_id: '$id', session_id: SID, code: 'unknown', error: 'x', retry: 'check', final, ...word },
      ]) {
        const o = office({ receipt });
        const of = (r) => (receipt.ok ? r.data : r.detail);
        said(of(await o.ask(op, argsFor(op))), 'first');
        said(of(await o.ask(op, argsFor(op))), 'remembered or asked again');
        const replayed = of(await o.ask(op, argsFor(op), (await restarted()).respond));
        assert.equal(replayed.replayed, true);
        said(replayed, 'after a restart');
        said((await o.ask('op', { client_id: OP1, session_id: SID })).data.receipt, 'looked up');
      }
    }
  }
  const o = office({ receipt: { ok: true, op: 'say', op_id: '$id', session_id: SID, queued: true, blocked_by: 'busy', sent: false, final } });
  assert.equal((await o.ask('say', argsFor('say', { queue: true }))).data.sent, false);
  o.setPlan({ query: { ok: true, op: 'op', op_id: OP1, state: 'queued', blocked_by: 'busy', receipt: { ok: true, op: 'say', op_id: OP1, session_id: SID, queued: true, sent: false, final } } });
  assert.equal((await o.ask('op', { client_id: OP1 })).data.receipt.sent, false);
  // The old CLI has no such word, and none is made up for it.
  for (const receipt of [{ ok: true, session_id: SID, copy: false }, { ok: false, error: 'x' }]) {
    const old = office({ version: 1, receipt });
    old.writeLedger([old.row(SID, { host: 'cursor' })]);
    const r = await old.ask('say', argsFor('say'));
    assert.ok(!Object.hasOwn(r.data || r.detail, 'sent'), JSON.stringify(r));
  }
});

// Everything that stops a message before the CLI is started for it: how to
// set it up (returning how to undo it), and what to send.
const STOPPED = {
  'bad text': [() => {}, { text: ' ' }],
  'bad consent': [() => {}, { allow_resume: 'true' }],
  'consent in a queue': [() => {}, { allow_resume: true, queue: true }],
  'not on the ledger': [(o) => { o.writeLedger([]); return () => o.writeLedger([o.row(SID)]); }],
  'wrong host': [(o) => { o.writeLedger([o.row(SID, { host: 'codex' })]); return () => o.writeLedger([o.row(SID)]); }],
  'not allowed': [(o) => { o.cfg.exclude.push(o.at('root/app')); return () => o.cfg.exclude.pop(); }],
  'no binary': [(o) => { const { bin } = o.cfg; o.cfg.bin = o.at('bin/none'); return () => { o.cfg.bin = bin; }; }],
  'unreadable ledger': [(o) => { const { ledger } = o.ctx; o.ctx.ledger = () => { throw new Error('EACCES'); }; return () => { o.ctx.ledger = ledger; }; }],
};

test('a message stopped before the CLI was not sent', async () => {
  for (const op of MESSAGES) {
    for (const [why, [set, args = {}]] of Object.entries(STOPPED)) {
      const o = office();
      set(o);
      for (let i = 0; i < 2; i++) { // trying again proves nothing new
        const r = await o.ask(op, argsFor(op, args));
        assert.deepEqual([r.ok, r.detail.sent], [false, false], `${op}: ${why}: ${JSON.stringify(r)}`);
      }
      assert.deepEqual(o.calls(), [], why);
    }
    const bad = office();
    for (const client_id of ['x', 7, `${OP1}x`]) assert.equal((await bad.ask(op, argsFor(op, { client_id }))).detail.sent, false);
    for (const version of [0, 1]) assert.equal((await office({ version }).ask(op, argsFor(op))).detail.sent, false, `${op}: version ${version}`);
  }
  const o = office();
  assert.equal((await o.ask('redirect', argsFor('redirect', { client_id: undefined }))).detail.sent, false);
  o.live.agents = [{ session_id: SID, source: 'claude-code', cwd: o.at('root/app'), parent: null, group: 'working' }];
  const busy = await o.ask('say', { session_id: SID, text: 'x' });
  assert.deepEqual([busy.detail.code, busy.detail.sent], ['busy', false]);
});

test('once the CLI was started, a message without its receipt may have been sent', async () => {
  const good = { ok: true, op: 'say', op_id: '$id', session_id: SID, sent: false, final: { run: 'idle' } };
  for (const op of MESSAGES) {
    for (const [why, plan] of Object.entries({
      'no output': { raw: '' }, 'a panic': { raw: '', code: 101 }, 'exit code': { receipt: { ...good, op }, code: 1 }, 'another id': { receipt: { ...good, op, op_id: OP2 } },
      'another op': { receipt: { ...good, op: 'stop' } }, 'no state': { receipt: { ...good, op, final: null } }, 'a copy': { receipt: { ...good, op, copy: true } }, 'another session': { receipt: { ...good, op, session_id: 'b' } },
    })) {
      // With no id there is none to compare; only say may go without.
      for (const client_id of op === 'say' && why !== 'another id' ? [true, false] : [true]) {
        const o = office({ ...plan, journal: false });
        const { detail } = await o.ask(op, argsFor(op, client_id ? {} : { client_id: undefined }));
        assert.equal(detail.sent, null, `${op}: ${why}, ${client_id ? 'with' : 'without'} an id: ${JSON.stringify(detail)}`);
      }
    }
    const slow = office({ sleep: 800 });
    slow.cfg.cliWaitMs = 300;
    assert.equal((await slow.ask(op, argsFor(op))).detail.sent, null, `${op}: timed out`);
    await until(() => slow.effects().length, 'the slow CLI');
  }
});

test('a message that ran earlier under the same id is never called unsent, also after a restart', async () => {
  // The retry is stopped before the CLI, but the first try was not: "not
  // sent" would have the person write it again. After a restart only the disk
  // knows, and the old CLI writes nothing there.
  for (const version of [2, 1]) {
    for (const op of version === 2 ? MESSAGES : ['say']) {
      for (const [why, [set, args = {}]] of Object.entries(STOPPED)) {
        const o = office({ version, raw: '', journal: false });
        o.writeLedger([o.row(SID, { host: 'cursor' })]);
        assert.equal((await o.ask(op, argsFor(op))).detail.sent, null);
        set(o);
        const later = { ...argsFor(op, args), client_id: OP1.toUpperCase() };
        for (const bridge of [respond, (await restarted()).respond]) assert.equal((await o.ask(op, later, bridge)).detail.sent, null, `v${version} ${op}: ${why}`);
        assert.equal((await o.ask(op, { ...later, client_id: randomUUID() })).detail.sent, false, 'another id is another message');
        assert.equal(o.calls().length, 1);
      }
    }
  }
  // Nor when the binary went missing between the two.
  const o = office({ raw: '', journal: false });
  await o.ask('say', argsFor('say'));
  const undo = STOPPED['no binary'][0](o);
  assert.equal((await o.ask('say', argsFor('say'))).detail.sent, null);
  undo();
  // Something else ran under the id, says the CLI's own log.
  const other = office();
  writeFileSync(other.at('state/ops.jsonl'), jl([{ op_id: OP1, kind: 'say', phase: 'begin' }]));
  assert.equal((await other.ask('say', argsFor('say', { text: ' ' }))).detail.sent, null);
});

// What the page may be told to do after each answer to whether it was sent.
const MAY = { true: ['check', 'never'], null: ['check', 'never', 'same_op'], false: ['check', 'never', 'same_op', 'new_op'] };
const errorLines = async (run) => {
  const lines = [], real = console.error;
  console.error = (l) => lines.push(String(l));
  try { await run(); } finally { console.error = real; }
  return lines;
};

test('a message that was or may have been sent never comes with `new_op`, whatever the error', async () => {
  // The page puts a button to send again on `new_op`.
  const codes = ['bad_request', 'no_such_task', 'not_dispatched', 'wrong_host', 'interactive', 'unsupported', 'busy', 'waiting', 'background', 'sibling_busy', 'locked', 'office_down', 'host_down', 'host_archived',
    'queue_pending', 'queue_full', 'stale', 'already_sent', 'cancelled', 'resumes_agents', 'identity', 'stop_timeout', 'raced', 'leftover', 'copy_stopped', 'copy_running', 'wake_failed', 'still_running', 'op_running', 'op_conflict', 'unknown', undefined];
  await errorLines(() => {
    for (const op of [...MESSAGES, undefined]) for (const code of codes) for (const sent of [true, false, null]) for (const retry of MAY.false) {
      const r = { op, code, sent, retry };
      assert.deepEqual(noResend(r, OP1), { ...r, retry: MAY[sent].includes(retry) ? retry : 'check' }, JSON.stringify(r));
    }
  });
  // And every error the bridge makes itself: before the CLI and after it, with
  // no id, a new one, one that ran before, and one the CLI's log has begun.
  const seen = new Set();
  const check = ({ ok, detail }, why) => {
    assert.equal(ok, false, why);
    assert.ok(MAY[detail.sent].includes(detail.retry), `${why}: ${JSON.stringify(detail)}`);
    seen.add(`${detail.sent} ${detail.retry}`);
  };
  const cases = {
    ...STOPPED,
    'unknown version': [(o) => o.setPlan({ version: 0 })],
    'old version': [(o) => o.setPlan({ version: 1 })],
    'cannot note it': [(o) => { rmSync(o.at('state/bridge-launched.log'), { force: true }); mkdirSync(o.at('state/bridge-launched.log')); }],
    'no receipt': [(o) => o.setPlan({ raw: '', journal: false })],
    'a copy': [(o) => o.setPlan({ journal: false, receipt: { ok: true, op: 'say', op_id: '$id', session_id: 'b', copy: true, sent: true, final: {} } })],
    'timed out': [(o) => { o.setPlan({ sleep: 400 }); o.cfg.cliWaitMs = 100; }],
    busy: [(o) => { o.live.agents = [{ session_id: SID, source: 'claude-code', cwd: o.at('root/app'), parent: null, group: 'working' }]; o.setPlan({ raw: '', journal: false }); }],
  };
  for (const op of MESSAGES) {
    for (const [why, [set, args = {}]] of Object.entries(cases)) {
      for (const id of ['new', 'ran', 'begun', ...(op === 'say' && why !== 'cannot note it' ? ['none'] : [])]) { // without an id nothing is noted
        const o = office();
        if (id === 'ran') writeFileSync(o.at('state/bridge-launched.log'), `\n+${OP1} ${Math.floor(Date.now() / 1000)}\n`);
        if (id === 'begun') writeFileSync(o.at('state/ops.jsonl'), jl([{ op_id: OP1, kind: op, phase: 'begin' }]));
        set(o);
        check(await o.ask(op, argsFor(op, { ...args, ...(id === 'none' && { client_id: undefined }) })), `${op}, ${why}, id ${id}`);
      }
    }
  }
  for (const want of ['false new_op', 'false same_op', 'false never', 'null same_op', 'null never', 'null check']) assert.ok(seen.has(want), `${want} among ${[...seen]}`);
});

test('a message receipt that contradicts itself is corrected wherever it shows, and logged', async () => {
  // An older or broken CLI may write one; its log keeps it for good, so the
  // replay and the lookup say it again.
  const final = { run: 'idle' };
  for (const op of MESSAGES) {
    for (const [sent, retry] of [true, null, false, undefined, 'false', 0].flatMap((x) => MAY.false.map((y) => [x, y]))) {
      const receipt = { ok: false, op, op_id: '$id', task: 17, session_id: SID, code: 'wake_failed', error: 'x', retry, final, ...(sent !== undefined && { sent }) };
      const kept = sent === undefined || (MAY[sent === true || sent === false ? sent : null]).includes(retry);
      const o = office({ receipt });
      const want = { ...receipt, op_id: OP1, retry: kept ? retry : 'check' };
      let replies;
      const lines = await errorLines(async () => {
        replies = [(await o.ask(op, argsFor(op))).detail, (await o.ask(op, argsFor(op))).detail, (await o.ask('op', { client_id: OP1, session_id: SID })).data.receipt];
      });
      assert.deepEqual(replies, [want, { ...want, replayed: true }, want], `${op} ${JSON.stringify(sent)} ${retry}`);
      assert.equal(lines.length, kept ? 0 : 3, 'one line each');
      for (const l of lines) assert.ok(l.includes(OP1) && l.includes(retry) && !l.includes('\n'), l);
    }
  }
  // A success too, remembered or not, and none gets a `retry` it did not have.
  await errorLines(async () => {
    for (const [extra, want] of [[{ sent: true, retry: 'new_op' }, 'check'], [{ sent: true }, undefined], [{ retry: 'new_op' }, 'new_op'], [{ sent: false, queued: true, retry: 'new_op' }, 'new_op']]) {
      const o = office({ receipt: { ok: true, op: 'say', op_id: '$id', session_id: SID, final, ...extra } });
      for (let i = 0; i < 2; i++) assert.equal((await o.ask('say', argsFor('say'))).data.retry, want);
      assert.equal((await o.ask('op', { client_id: OP1 })).data.receipt.retry, want);
    }
    // Other operations send no message: theirs are left alone.
    const o = office({ receipt: { ok: false, op: 'stop', op_id: '$id', session_id: SID, code: 'busy', error: 'x', retry: 'new_op', sent: null, final } });
    assert.equal((await o.ask('stop', argsFor('stop'))).detail.retry, 'new_op');
    assert.equal((await o.ask('op', { client_id: OP1 })).data.receipt.retry, 'new_op');
  });
});

test('a message still being handled elsewhere is not called unsent', async () => {
  // The other request may start the CLI right after this answer.
  const o = office({ sleep: 300 });
  const going = o.ask('say', argsFor('say'));
  assert.ok(!existsSync(o.at('state/bridge-launched.log')), 'nothing on disk yet');
  assert.equal((await o.ask('say', argsFor('say', { text: ' ' }))).detail.sent, null);
  assert.equal((await going).ok, true);
});

test('a message is only started once that is on disk, and a failed start is taken back', async () => {
  // Started first and noted after, a crash in between leaves a message that
  // ran with nothing to show for it.
  const o = office();
  const log = o.at('state/bridge-launched.log');
  writeFileSync(log, '+half a li'); // the Mac lost power mid-line
  assert.equal((await o.ask('say', argsFor('say'))).ok, true);
  const noted = readFileSync(log, 'utf8').split('\n').filter(Boolean);
  assert.equal(noted.length, 2, 'ids and times only, never the text');
  assert.equal(noted[0], '+half a li');
  assert.match(noted[1], new RegExp(`^\\+${OP1} \\d{10}$`));
  assert.ok(Math.abs(Number(noted[1].slice(-10)) - Date.now() / 1000) < 60, 'when it was started');
  const first = office();
  first.cfg.stateDirs = [first.at('not/there/yet')];
  first.ctx.ledger = () => [first.row(SID)];
  assert.equal((await first.ask('say', argsFor('say'))).ok, true);
  assert.equal(statSync(first.at('not/there/yet')).mode & 0o777, 0o700);
  assert.equal(statSync(first.at('not/there/yet/bridge-launched.log')).mode & 0o777, 0o600);

  for (const op of MESSAGES) {
    const no = office();
    mkdirSync(no.at('state/bridge-launched.log'));
    const r = await no.ask(op, argsFor(op));
    assert.deepEqual([r.detail.code, r.detail.retry, r.detail.sent], ['office_down', 'same_op', null], 'unreadable, so nothing is proven');
    assert.deepEqual(no.calls(), []);
  }
  // The probe found it, and then it would not start.
  const gone = office();
  assert.equal((await gone.ask('stop', argsFor('stop'))).ok, true); // now probed
  const bin = join(gone.at('bin'), 'broken');
  writeFileSync(bin, FAKE);
  chmodSync(bin, 0o755);
  gone.cfg.bin = bin;
  assert.equal((await gone.ask('stop', argsFor('stop', { client_id: OP2 }))).ok, true);
  chmodSync(bin, 0o644); // same file, size and mtime: not probed again
  for (let i = 0; i < 2; i++) {
    const r = await gone.ask('say', argsFor('say', { client_id: '33333333-3333-4333-8333-333333333333' }));
    assert.deepEqual([r.detail.code, r.detail.sent], ['office_down', false], JSON.stringify(r));
  }
});

const DAY = 86400;
const NOW = 1_800_000_000; // the tests below hold the clock here
const launchLog = (o, ...lines) => writeFileSync(o.at('state/bridge-launched.log'), lines.map((l) => `\n${l.replace('ID', OP1)}\n`).join(''));

test('a message started too long ago is neither called missing nor started again', async (t) => {
  // The CLI's log forgets an operation after 30 days. From then on it knows
  // of no such id, and would send a message from last month as a new one.
  t.mock.timers.enable({ apis: ['Date'], now: NOW * 1000 });
  const at = (days, seconds = 0) => `+ID ${NOW - days * DAY - seconds}`;
  const cases = [
    ['never started', false], ['just now', false, at(0)], ['19 days', false, at(19)], ['exactly 20 days', false, at(20)],
    ['20 days and a second', true, at(20, 1)], ['21 days', true, at(21)], ['31 days', true, at(31)],
    ['no time', true, '+ID'], ['in the future', true, at(0, -1)], ['far in the future', true, at(-30)],
    ...['+ID ', '+ID x', `+ID ${NOW}x`, `+ID  ${NOW}`, `+ID ${NOW} 1`, `+ID\t${NOW}`, `+ID ${NOW}000`, `+ID -${NOW}`, '+ID 17999', `+ID ${NOW}.5`, '+IDx'].map((l) => [`unreadable: ${l}`, true, l]),
    ['several: the earliest counts', true, at(21), at(1)], ['several, out of order', true, at(1), at(21)], ['several, all recent', false, at(19), at(1)],
    ['several, one with no time', true, at(1), '+ID'], ['several, no time first', true, '+ID', at(1)],
    ['taken back', false, at(21), '-ID'], ['no time, taken back', false, '+ID', '-ID'], ['old one taken back, then a recent one', false, at(21), '-ID', at(1)],
    ['only the recent one taken back', true, at(21), at(1), '-ID'], ['both taken back', false, at(21), at(1), '-ID', '-ID'],
    ['a stray take-back cancels nothing later', true, '-ID', at(21)],
    ['someone else’s', false, `+${OP2} ${NOW - 30 * DAY}`], ['half a line, then a recent one', false, '+half', at(1)],
  ];
  for (const [why, old, ...lines] of cases) {
    for (const bridge of [respond, (await restarted()).respond]) {
      for (const op of MESSAGES) {
        const o = office();
        launchLog(o, ...lines);
        const before = readFileSync(o.at('state/bridge-launched.log'), 'utf8');
        const id = OP1.toUpperCase();
        const looked = await o.ask('op', { client_id: id, session_id: SID }, bridge);
        assert.deepEqual(looked.data, { op_id: id, state: old ? 'unknown' : 'none', receipt: null }, why);
        rmSync(o.at('bin/calls.jsonl'));
        const r = await o.ask(op, argsFor(op, { client_id: id }), bridge);
        if (old) {
          assert.deepEqual([r.ok, r.detail.code, r.detail.retry, r.detail.sent], [false, 'unknown', 'check', null], `${op}: ${why}`);
          assert.match(r.error, /不要重发/);
          assert.deepEqual([o.calls(), o.effects()], [[], []], `${op}: ${why}`);
          assert.equal(readFileSync(o.at('state/bridge-launched.log'), 'utf8'), before, 'nothing was started, so nothing is noted');
        } else {
          assert.equal(r.ok, true, `${op}: ${why}: ${JSON.stringify(r)}`);
          assert.deepEqual(o.effects(), [op], why);
        }
      }
    }
  }
});

test('a message started too long ago does not start the binary at all, not even to ask its version', async (t) => {
  t.mock.timers.enable({ apis: ['Date'], now: NOW * 1000 });
  for (const op of MESSAGES) {
    const o = office();
    launchLog(o, `+ID ${NOW - 21 * DAY}`);
    o.cfg.bin = o.at('bin/never'); // starting anything would be `office_down`
    const r = await o.ask(op, argsFor(op));
    assert.deepEqual([r.detail.code, r.detail.retry, r.detail.sent], ['unknown', 'check', null], op);
  }
});

test('a message’s own note ages: sent once, its id stops working after 20 days', async (t) => {
  // As it really happens: the CLI died before its first log line.
  t.mock.timers.enable({ apis: ['Date'], now: NOW * 1000 });
  const o = office({ raw: '', journal: false });
  const tries = async () => [(await o.ask('say', argsFor('say'), (await restarted()).respond)).detail.code, o.calls().filter((c) => c[0] === 'say').length];
  assert.deepEqual(await tries(), ['unknown', 1]);
  t.mock.timers.setTime((NOW + 20 * DAY) * 1000);
  assert.deepEqual(await tries(), ['unknown', 2], 'still tried again under the same id');
  // That try does not make the first one any younger.
  t.mock.timers.setTime((NOW + 20 * DAY + 1) * 1000);
  assert.deepEqual(await tries(), ['unknown', 2]);
  assert.equal((await o.ask('op', { client_id: OP1 })).data.state, 'unknown');
});

test('a message started long ago: what is known about it still stands, and other operations are not held up', async (t) => {
  t.mock.timers.enable({ apis: ['Date'], now: NOW * 1000 });
  const old = (plan) => { const o = office(plan); launchLog(o, `+ID ${NOW - 25 * DAY}`); return o; };
  // Its log still has the end: that is the answer, not "unknown".
  const o = old();
  const receipt = { ok: true, op: 'say', op_id: OP1, session_id: SID, sent: true, final: { run: 'idle' } };
  writeFileSync(o.at('bin', `op-${OP1}`), JSON.stringify(receipt));
  assert.deepEqual((await o.ask('op', { client_id: OP1 })).data, { op_id: OP1, state: 'done', receipt });
  for (const state of ['running', 'queued', 'unknown']) {
    const q = old();
    q.setPlan({ query: { ok: true, op: 'op', op_id: OP1, state, receipt: null } });
    assert.equal((await q.ask('op', { client_id: OP1 })).data.state, state);
  }
  // They send no message and have no note of their own.
  assert.equal((await old().ask('stop', argsFor('stop'))).ok, true);
  // Still being handled in this bridge: running, whatever the file says.
  const going = office({ sleep: 400 });
  const answer = going.ask('say', argsFor('say'));
  await until(() => going.calls().length, 'the CLI to start');
  launchLog(going, `+ID ${NOW - 25 * DAY}`);
  assert.equal((await going.ask('op', { client_id: OP1 })).data.state, 'running');
  const again = await going.ask('say', argsFor('say', { text: '换了内容' }));
  assert.deepEqual([again.detail.code, again.detail.sent], ['unknown', null]);
  assert.equal((await answer).ok, true);
  assert.equal(going.calls().filter((c) => c[0] === 'say').length, 1);
  // A file that cannot be read proves nothing either way.
  const broken = office();
  mkdirSync(broken.at('state/bridge-launched.log'));
  assert.equal((await broken.ask('op', { client_id: OP1 })).data.state, 'unknown');
});

test('other operations say nothing about a message', async () => {
  // A page that sees `sent` on a stop would report a message nobody wrote.
  for (const op of ['stop', 'finish', 'unarchive', 'cancel']) {
    const replies = [await office({ raw: '', journal: false }).ask(op, argsFor(op)), await office().ask(op, argsFor(op, { session_id: 'nobody' })), await office().ask(op, argsFor(op, { client_id: 'x' })), await office().ask(op, argsFor(op))];
    for (const r of replies) assert.ok(!Object.hasOwn(r.detail || r.data, 'sent'), `${op} ${JSON.stringify(r)}`);
  }
  const o = office({ raw: '', journal: false });
  for (const [op, args] of [['dispatch', {}], ['dispatch', { host: 'claude', role: 'qa', dir: o.at('root/app'), task: 'x', client_id: OP1 }], ['op', {}], ['transcript', {}], ['rm', {}]]) {
    assert.ok(!Object.hasOwn((await o.ask(op, args)).detail, 'sent'), op);
  }
  assert.ok(!existsSync(o.at('state/bridge-launched.log')));
});

// ── an agent-office from before these operations ───────────────────────────
test('an old agent-office is never given an operation it does not have', async () => {
  // It opens the office window on a subcommand it does not know, and takes
  // `--op-id …` as words of a dispatched task. Neither looks like a failure.
  const o = office({ version: 1, receipt: { ok: true, host: 'claude', role: 'qa', dir: '/r', session_id: 'new-session', text: '已开工' } });
  for (const op of [...NEW_OPS, 'op']) {
    const r = await o.ask(op, argsFor(op));
    assert.equal(r.ok, false);
    assert.equal(r.detail.code, 'unsupported', op);
    assert.match(r.error, /更新/);
  }
  // Its way of resuming a Claude session starts a copy with every permission.
  assert.equal((await o.ask('say', argsFor('say'))).detail.code, 'unsupported');
  assert.deepEqual(o.calls(), []);
  const r = await o.ask('dispatch', { host: 'claude', role: 'qa', dir: o.at('root/app'), task: 'x', client_id: OP1 });
  assert.equal(r.data.text, '已开工', 'its receipt still works');
  assert.deepEqual(o.calls(), [['dispatch', '--submit', '--agent', 'claude', '--role', 'qa', '--dir', o.at('root/app'), '--', 'x']]);
  const sent = JSON.parse(stateMessage({ agents: [], tasks: [{ session_id: SID, can: ['stop'] }] }, { ledger: o.ctx.ledger(), cfg: o.cfg, cli: 1 })).state;
  assert.equal(sent.caps, undefined);
  assert.deepEqual(sent.tasks[0].can, []);
});

test('an old agent-office can still continue a Cursor session, in its own directory', async () => {
  const o = office({ version: 1, receipt: { ok: true, session_id: SID, copy: false } });
  o.writeLedger([o.row(SID, { host: 'cursor' })]);
  assert.deepEqual((await o.ask('say', argsFor('say'))).data, { ok: true, session_id: SID, copy: false });
  assert.deepEqual(o.calls(), [['say', '--host', 'cursor', '--session', SID, '--dir', o.at('root/app'), '--', '继续']]);
});

test('an old receipt that landed in a copy is a failure, and is not run again', async () => {
  // The old CLI keeps no log, so a retry under the same id would start
  // another copy; what cannot be told must be remembered here instead.
  for (const plan of [{ receipt: { ok: true, session_id: 'the-copy', copy: true } }, { raw: '' }]) {
    const o = office({ version: 1, ...plan });
    o.writeLedger([o.row(SID, { host: 'cursor' })]);
    const r = await o.ask('say', argsFor('say'));
    assert.equal(r.ok, false);
    assert.equal(r.detail.code, plan.raw === '' ? 'unknown' : 'copy_running');
    assert.equal(r.detail.retry, 'check');
    if (plan.receipt) assert.match(r.error, /the-copy/);
    assert.deepEqual(await o.ask('say', argsFor('say')), r);
    assert.equal(o.calls().length, 1);
  }
});

test('an old failure receipt without code or retry is not taken as safe to send again', async () => {
  // One of its errors is "started, but the ledger write failed".
  const o = office({ receipt: { ok: false, host: 'claude', role: 'qa', dir: '/r', error: '写派活台账失败' } });
  const r = await o.ask('dispatch', { host: 'claude', role: 'qa', dir: o.at('root/app'), task: 'x', client_id: OP1 });
  assert.equal(r.error, '写派活台账失败');
  assert.equal(r.detail.code, 'unknown');
  assert.equal(r.detail.retry, 'check');
});

test('a binary that will not say what it is gets nothing', async () => {
  const o = office({ version: 0 });
  for (const op of ['say', ...NEW_OPS]) assert.equal((await o.ask(op, argsFor(op))).detail.code, 'office_down', op);
  assert.equal((await o.ask('op', { client_id: OP1 })).detail.code, 'office_down');
  assert.deepEqual(o.calls(), []);
});

test('the chat shows what was typed and replied, not tool plumbing', () => {
  const lines = [
    { type: 'user', message: { content: '[office:qa] 跑全量测试' }, timestamp: 't1' },
    { type: 'assistant', message: { content: [{ type: 'text', text: '好的' }, { type: 'tool_use', name: 'Bash', input: { command: 'cargo test' } }] } },
    { type: 'user', message: { content: [{ type: 'tool_result', content: 'ok' }] } },
    { type: 'assistant', message: { content: [{ type: 'tool_use', name: 'Read', input: { file_path: '/a.rs' } }] } },
    { type: 'user', message: { content: '<command-name>/clear</command-name>' } },
    { type: 'assistant', isSidechain: true, message: { content: [{ type: 'text', text: 'subagent noise' }] } },
    { type: 'assistant', message: { content: [{ type: 'text', text: '410 个测试全过' }] } },
  ].map((l) => JSON.stringify(l)).join('\n') + '\nnot json\n';
  const m = parseTranscript(lines, 80, '跑全量测试');
  assert.deepEqual(m.map((x) => x.who), ['you', 'agent', 'tool', 'agent']);
  assert.equal(m[0].text, '跑全量测试', 'the role card is not what was asked');
  assert.equal(m[2].count, 2, 'consecutive tool calls fold into one line');
  assert.equal(m[2].text, 'Read · /a.rs');
  assert.equal(m[3].text, '410 个测试全过');
});

test('a cursor-agent log reads as the same conversation', () => {
  const log = [
    { type: 'system', subtype: 'init' },
    { type: 'user', message: { content: [{ type: 'text', text: '[office:qa] 角色：测试\n\n长长的角色说明' }] } },
    { type: 'assistant', message: { content: [{ type: 'text', text: '我先看一下' }] } },
    { type: 'tool_call', subtype: 'started', tool_call: { shellToolCall: { args: { command: 'git status --short' } } } },
    { type: 'tool_call', subtype: 'completed', tool_call: { shellToolCall: { args: { command: 'git status --short' } } } },
    { type: 'assistant', message: { content: [{ type: 'text', text: '有 6 个改动文件' }] } },
  ].map((l) => JSON.stringify(l)).join('\n');
  const m = parseTranscript(log, 80, '数一下改动');
  assert.deepEqual(m.map((x) => [x.who, x.text]), [['you', '数一下改动'], ['agent', '我先看一下'], ['tool', 'shell · git status --short'], ['agent', '有 6 个改动文件']]);
});

const jsonl = (entries) => entries.map((l) => JSON.stringify(l)).join('\n');
const toolUse = (name, input) => ({ type: 'assistant', message: { content: [{ type: 'tool_use', name, input }] } });

test('a run of tool calls keeps every step for the page to unfold', () => {
  // Folding keeps the replies on screen, but the page still has to show what
  // the agent did in between, not only the last step and a number.
  const m = parseTranscript(jsonl([
    { type: 'user', message: { content: '看一下' } },
    toolUse('Bash', { command: 'cargo test\n--release', description: '' }),
    toolUse('Read', { file_path: '/a.rs' }),
    toolUse('Grep', { pattern: 'x'.repeat(200) }),
    { type: 'assistant', message: { content: [{ type: 'text', text: '好了' }] } },
  ]));
  const t = m[1];
  assert.deepEqual(t.steps, [{ name: 'Bash', what: 'cargo test' }, { name: 'Read', what: '/a.rs' }, { name: 'Grep', what: 'x'.repeat(80) }]);
  // Pages written before `steps` render text/count; they must keep working.
  assert.equal(t.who, 'tool');
  assert.equal(t.count, 3);
  assert.equal(t.text, 'Grep · ' + 'x'.repeat(80));
  assert.equal(typeof t.at, 'string');
});

test('a run of hundreds of tool calls keeps its last 50 steps', () => {
  const m = parseTranscript(jsonl(Array.from({ length: 300 }, (_, i) => toolUse('Read', { file_path: `/f${i}` }))));
  assert.equal(m.length, 1);
  assert.equal(m[0].count, 300, 'the count still says how many ran');
  assert.equal(m[0].steps.length, 50);
  assert.deepEqual(m[0].steps.at(-1), { name: 'Read', what: '/f299' });
  assert.deepEqual(m[0].steps[0], { name: 'Read', what: '/f250' });
});

test('an agent reply reaches the page as written', () => {
  // The page renders markdown; a cut or rewritten reply breaks code blocks and tables.
  const reply = '## 结果\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```rust\nfn main() {}\n```\n' + 'y'.repeat(5000);
  const m = parseTranscript(jsonl([{ type: 'assistant', message: { content: [{ type: 'text', text: reply }] } }]));
  assert.equal(m[0].text, reply.trim());
});

test('the page is told when older messages were left out', () => {
  const says = (n) => jsonl(Array.from({ length: n }, (_, i) => ({ type: 'user', message: { content: `第 ${i} 句` } })));
  assert.deepEqual(transcriptReply(says(3)), { messages: parseTranscript(says(3)) }, 'a whole short file is not truncated');
  const r = transcriptReply(says(250));
  assert.equal(r.messages.length, 200, 'the default shows 200 messages');
  assert.equal(r.messages.at(-1).text, '第 249 句', 'the newest are kept');
  assert.equal(r.truncated, true);
  // Only the tail of a long file was read: older messages exist even if few parsed.
  assert.equal(transcriptReply(says(3), { partial: true }).truncated, true);
});

test('a huge conversation still fits in one relay message', () => {
  // The reply crosses a Durable Object WebSocket in one message; an oversized
  // one is never delivered and the page waits forever.
  const big = 'z'.repeat(100_000);
  const r = transcriptReply(jsonl(Array.from({ length: 20 }, (_, i) => ({ type: 'assistant', message: { content: [{ type: 'text', text: `${i}${big}` }] } }))));
  assert.ok(Buffer.byteLength(JSON.stringify(r)) <= 900_000);
  assert.equal(r.truncated, true);
  assert.equal(r.messages.length, 8, 'as many as fit, not fewer');
  assert.ok(r.messages.at(-1).text.startsWith('19'), 'the oldest are dropped first');
  assert.equal(r.messages.at(-1).text.length, 100_002, 'kept replies are whole');
});

test('the newest message shows even when it alone is over the cap', () => {
  // A pasted log can be bigger than one relay message; dropping it would show
  // an empty chat right when the person wants to see what just happened.
  const r = transcriptReply(jsonl([
    { type: 'user', message: { content: '旧的一句' } },
    { type: 'assistant', message: { content: [{ type: 'text', text: '长😀"\n'.repeat(2000) + '尾巴' }] } },
  ]), { maxBytes: 1000 });
  assert.equal(r.messages.length, 1);
  assert.equal(r.messages[0].who, 'agent');
  assert.ok(r.messages[0].text.startsWith('长😀"'));
  assert.ok(r.messages[0].text.endsWith('…（太长，后面省略）'));
  assert.ok(!r.messages[0].text.includes('\ufffd'), 'no half emoji');
  assert.ok(Buffer.byteLength(JSON.stringify(r)) <= 1000);
  assert.ok(Buffer.byteLength(JSON.stringify(r)) > 900, 'cut to fill the room, not to nothing');
  assert.equal(r.truncated, true);
});

// A session where tool output dwarfs the chat, as in a real long jsonl.
const noisySession = (n) => jsonl(Array.from({ length: n }, (_, i) => [
  { type: 'user', message: { content: `第 ${i} 句` } },
  { type: 'user', message: { content: [{ type: 'tool_result', content: 'o'.repeat(4000) }] } },
]).flat()) + '\n';

const tmpFile = (text) => { const f = join(tmpDir('ao-tr-'), 's.jsonl'); writeFileSync(f, text); return f; };
const bytesRead = (fn) => { const b = transcriptStats.bytes; const r = fn(); return [r, transcriptStats.bytes - b]; };

test('a long file is read backwards only as far as the chat needs', () => {
  // A long session is hundreds of MB, nearly all tool output: the chat must
  // reach back to its last `limit` messages without reading the whole file.
  const text = noisySession(100);
  const f = tmpFile(text);
  const [r, n] = bytesRead(() => readTranscript(f, { limit: 50, chunk: 8000 }));
  assert.equal(r.messages.length, 50);
  assert.equal(r.messages.at(-1).text, '第 99 句');
  assert.equal(r.truncated, true, 'older messages exist');
  assert.ok(n < text.length * 0.7, `read ${n} of ${text.length} bytes`);
  assert.deepEqual(readTranscript(f, { limit: 500, chunk: 8000 }), { messages: parseTranscript(text, 500) }, 'read to the file head: everything, not truncated');
  // A guard on one read: past it the page gets what was found, marked truncated.
  const capped = readTranscript(f, { limit: 500, chunk: 8000, maxRead: 40_000 });
  assert.ok(capped.messages.length > 0 && capped.messages.length < 20);
  assert.equal(capped.truncated, true);
});

test('lines and characters cut by chunk edges read back whole', () => {
  // Chunks split lines, multi-byte characters and runs of tool calls at
  // arbitrary bytes; any of these going wrong garbles or loses messages.
  const text = jsonl([
    { type: 'user', message: { content: '看看 😀 这个' } },
    toolUse('Bash', { command: 'echo 你好' }),
    toolUse('Read', { file_path: '/路径/a.rs' }),
    toolUse('Grep', { pattern: '😀' }),
    { type: 'assistant', message: { content: [{ type: 'text', text: '## 好\n\n多字节：中文、emoji 😀🎉' }] } },
    toolUse('Bash', { command: 'ls' }),
    toolUse('Bash', { command: 'pwd' }),
    { type: 'user', message: { content: '谢谢' } },
  ]) + '\n';
  const want = transcriptReply(text);
  for (const chunk of [1, 2, 3, 5, 7, 13, 64, 1 << 20]) assert.deepEqual(readTranscript(tmpFile(text), { chunk }), want, `chunk ${chunk}`);
  // A line still being written is not a message yet.
  assert.deepEqual(readTranscript(tmpFile(text + '{"type":"user","message":{"content":"半'), { chunk: 5 }), want);
});

test('a line too long to parse is skipped, or a stub when it is a reply', () => {
  // Such lines are images and tool output; parsing them costs seconds. A long
  // reply or prompt still has to show that something was said.
  const line = (type, content, extra = {}) => ({ parentUuid: 'p', isSidechain: false, ...extra, type, message: type === 'assistant' ? { model: 'm', id: 'i', type: 'message', role: 'assistant', content } : { role: 'user', content } });
  const huge = 'h'.repeat(3000);
  const text = jsonl([
    line('user', '短的'),
    line('user', [{ tool_use_id: 't', type: 'tool_result', content: [{ type: 'image', source: { data: huge } }] }]),
    line('assistant', [{ type: 'text', text: huge }]),
    line('user', huge),
    line('assistant', [{ type: 'text', text: huge }], { isSidechain: true }),
    line('user', '<command-name>' + huge),
    line('assistant', [{ type: 'text', text: '完' }]),
  ]) + '\n';
  const stub = '…（这条太长，网页上省略）';
  for (const chunk of [64, 1000, 1 << 20]) {
    const r = readTranscript(tmpFile(text), { chunk, longLine: 2000 });
    assert.deepEqual(r.messages.map((m) => [m.who, m.text]), [['you', '短的'], ['agent', stub], ['you', stub], ['agent', '完']], `chunk ${chunk}`);
  }
});

test('an active session reads only what it appended', () => {
  // A working session writes every few seconds and the page polls as often:
  // each poll must cost the new bytes, not another walk back through the file.
  const text = noisySession(100) + jsonl([toolUse('Bash', { command: 'a' })]) + '\n';
  const f = tmpFile(text);
  const first = readTranscript(f, { chunk: 8000 });
  const [same, n0] = bytesRead(() => readTranscript(f, { chunk: 8000 }));
  assert.equal(same, first, 'unchanged: the cached answer');
  assert.ok(n0 <= 128, `unchanged file read ${n0} bytes`);
  const more = jsonl([toolUse('Read', { file_path: '/b' })]) + '\n';
  appendFileSync(f, more);
  const [r, n] = bytesRead(() => readTranscript(f, { chunk: 8000 }));
  assert.ok(n <= more.length + 128, `append read ${n} bytes`);
  assert.deepEqual(r, readTranscript(tmpFile(text + more), { chunk: 8000 }), 'same as reading the grown file afresh');
  assert.equal(r.messages.at(-1).count, 2, 'a run of tool calls continues across the append');
  // Half a line, then its end: shown once it is whole, and once only.
  const tail = JSON.stringify({ type: 'user', message: { content: '新的一句' } });
  appendFileSync(f, tail.slice(0, 10));
  assert.equal(readTranscript(f, { chunk: 8000 }).messages.at(-1).who, 'tool');
  appendFileSync(f, tail.slice(10) + '\n');
  const done = readTranscript(f, { chunk: 8000 });
  assert.equal(done.messages.filter((m) => m.text === '新的一句').length, 1);
  assert.equal(first.messages.at(-1).count, undefined, 'an answer already sent is not changed by later reads');
});

test('a rewritten or shortened file is read afresh', () => {
  // Appending onto a stale cache after a rewrite would show messages that are
  // no longer in the file.
  const f = tmpFile(noisySession(5));
  readTranscript(f, { chunk: 500 });
  const shorter = jsonl([{ type: 'user', message: { content: '重来' } }]) + '\n';
  writeFileSync(f, shorter);
  assert.deepEqual(readTranscript(f, { chunk: 500 }), transcriptReply(shorter));
  const longer = jsonl([{ type: 'user', message: { content: '又重来' } }, { type: 'user', message: { content: '第二句' } }]) + '\n';
  writeFileSync(f, longer);
  assert.deepEqual(readTranscript(f, { chunk: 500 }), transcriptReply(longer), 'same file, new start: not an append');
});

test('a big append is read backwards instead of all the way forward', () => {
  // A session that ran unwatched for a while can append hundreds of MB; reading
  // them all forward is slower than a cold read that stops at `limit`.
  const f = tmpFile(noisySession(5));
  readTranscript(f, { limit: 5, chunk: 1000 });
  const more = noisySession(40);
  appendFileSync(f, more);
  const [r, n] = bytesRead(() => readTranscript(f, { limit: 5, chunk: 1000 }));
  assert.ok(n < more.length / 2, `read ${n} of ${more.length} appended bytes`);
  assert.deepEqual(r, readTranscript(tmpFile(noisySession(5) + more), { limit: 5, chunk: 1000 }));
});

test('a truncated reply says why', () => {
  // The page tells the person what is missing: "only the last 200" is wrong
  // when one huge reply pushed the rest out, or the file was too long to read back.
  const says = (n, size = 1) => jsonl(Array.from({ length: n }, (_, i) => ({ type: 'user', message: { content: `${i}`.padEnd(size, 'x') } }))) + '\n';
  assert.equal(transcriptReply(says(3)).truncated_by, undefined);
  assert.equal(readTranscript(tmpFile(says(3))).truncated_by, undefined);
  assert.equal(readTranscript(tmpFile(says(250))).truncated_by, 'count');
  assert.equal(readTranscript(tmpFile(says(20, 100_000))).truncated_by, 'bytes');
  assert.equal(readTranscript(tmpFile(says(20, 1000)), { chunk: 1000, maxRead: 5000 }).truncated_by, 'read');
});

test('a poll of an unchanged session gets no messages back', async () => {
  // The page polls every 4 s; a full reply each time is up to 900 KB, about
  // 13 MB a minute on a phone's network for a chat that did not change.
  const base = tmpDir('ao-rev-');
  mkdirSync(join(base, 'projects', '-code-app'), { recursive: true });
  const f = join(base, 'projects', '-code-app', 'ab-12.jsonl');
  writeFileSync(f, jsonl([{ type: 'user', message: { content: '你好' } }]) + '\n');
  const ctx = { cfg: { roots: [base], exclude: [], stateDirs: [base], dshHome: base }, state: () => ({ agents: [{ session_id: 'ab-12', source: 'claude-code', cwd: base }] }), ledger: () => [] };
  const saved = process.env.CLAUDE_CONFIG_DIR;
  process.env.CLAUDE_CONFIG_DIR = base;
  try {
    const first = await handle('transcript', { session_id: 'ab-12' }, ctx);
    assert.equal(first.messages[0].text, '你好');
    assert.match(first.rev, /^[0-9a-f]{16}$/);
    // After a bridge upgrade changes the reply's shape, an old rev must not match.
    assert.equal(transcriptRev(f), first.rev);
    assert.notEqual(transcriptRev(f, '', TRANSCRIPT_FORMAT + 1), first.rev);
    assert.deepEqual(await handle('transcript', { session_id: 'ab-12', rev: first.rev }, ctx), { unchanged: true, rev: first.rev });
    // A page without `rev` (written before it) still gets the whole chat.
    assert.deepEqual(await handle('transcript', { session_id: 'ab-12' }, ctx), first);
    appendFileSync(f, jsonl([{ type: 'assistant', message: { content: [{ type: 'text', text: '在' }] } }]) + '\n');
    const next = await handle('transcript', { session_id: 'ab-12', rev: first.rev }, ctx);
    assert.notEqual(next.rev, first.rev, 'a new message is a new rev');
    assert.equal(next.messages.at(-1).text, '在');
  } finally {
    if (saved === undefined) delete process.env.CLAUDE_CONFIG_DIR; else process.env.CLAUDE_CONFIG_DIR = saved;
  }
});

test('repositories and their worktrees are offered, other folders are not', () => {
  const root = realpathSync(tmpDir('ao-dirs-'));
  const repo = join(root, 'app');
  mkdirSync(repo);
  execFileSync('git', ['-C', repo, 'init', '-q', '-b', 'main']);
  execFileSync('git', ['-C', repo, '-c', 'user.email=a@b', '-c', 'user.name=a', 'commit', '-q', '--allow-empty', '-m', 'x']);
  execFileSync('git', ['-C', repo, 'worktree', 'add', '-q', '-b', 'feat', join(root, 'app-feat')]);
  mkdirSync(join(root, 'notes'));
  return listDirs([root]).then((out) => {
    const paths = out.map((d) => d.path).sort();
    // The worktree has a .git file too, so it shows once, as a repository.
    assert.ok(paths.includes(repo));
    assert.ok(paths.includes(join(root, 'app-feat')));
    assert.ok(!paths.includes(join(root, 'notes')));
    assert.equal(new Set(paths).size, paths.length);
  });
});

test('repositories a few levels down are found, named by their path, excluded ones left out', async () => {
  // With all of ~/code as the root, work repos sit at work/x and work/team/x;
  // a read-only checkout listed in the exclusions must not be offered.
  const root = realpathSync(tmpDir('ao-deep-'));
  const mk = (rel) => { const d = join(root, rel); mkdirSync(d, { recursive: true }); execFileSync('git', ['-C', d, 'init', '-q']); return d; };
  mk('personal/app');
  mk('work/team/api');
  const ro = mk('work/team/readonly');
  mkdirSync(join(root, 'work/team/api/node_modules/dep'), { recursive: true });
  mkdirSync(join(root, 'a/b/c/too-deep'), { recursive: true });
  execFileSync('git', ['-C', join(root, 'a/b/c/too-deep'), 'init', '-q']);
  const names = (await listDirs([root], 'git', [ro])).map((d) => d.name).sort();
  assert.deepEqual(names, ['personal/app', 'work/team/api']);
  assert.ok(within(join(root, 'work/team/api/src'), [root], [ro]));
  assert.ok(!within(join(ro, 'src'), [root], [ro]), 'a session in an excluded checkout is not reachable either');
});

test('worktree list is read branch by branch, bare entries kept apart', () => {
  const t = parseWorktrees('worktree /a\nHEAD 1\nbranch refs/heads/main\n\nworktree /b\nbare\n');
  assert.deepEqual(t, [{ path: '/a', branch: 'main', bare: false }, { path: '/b', branch: '', bare: true }]);
});

const TALK = '{"type":"user","message":{"content":"你好"}}\n';
const CLOSING = '{"type":"last-prompt"}\n\n{"type":"cost-state"}\n';
// Session `ab-12`'s files, one per project folder, in both orders: which one
// the folder listing gives first is chance.
const bothWays = (files, check) => {
  for (const names of [files, [...files].reverse()]) {
    const base = tmpDir('ao-proj-');
    const paths = names.map((text, i) => {
      mkdirSync(join(base, `-p${i}`));
      const f = join(base, `-p${i}`, 'ab-12.jsonl');
      writeFileSync(f, text);
      return f;
    });
    mkdirSync(join(base, '-other'));
    writeFileSync(join(base, 'not-a-folder'), '');
    check((text) => paths[names.indexOf(text)], base, () => findTranscript('ab-12', base));
  }
};

test('a transcript is looked up by a session id only, never a path', () => {
  bothWays([TALK], (at, base, find) => {
    assert.equal(find(), at(TALK));
    assert.equal(findTranscript('../../etc/passwd', base), null);
    assert.equal(findTranscript('ab-13', base), null);
    assert.equal(findTranscript('ab-12', join(base, 'none')), false, 'no projects folder: it may be elsewhere');
  });
});

test('of several files for one session, the one that holds the conversation is read', () => {
  // Claude Code can leave a second file with only its closing records in
  // another project folder. Taking whichever came first showed an empty chat
  // for a session that has one.
  for (const stub of ['', '\n \n', CLOSING, '{"type":"note","message":{"type":"user"}}\n', CLOSING.trimEnd()]) {
    bothWays([TALK, stub], (at, base, find) => assert.equal(find(), at(TALK), JSON.stringify(stub)));
    bothWays([stub], (at, base, find) => assert.equal(find(), null, `alone: ${JSON.stringify(stub)}`));
    bothWays([stub, CLOSING + '\n'], (at, base, find) => assert.equal(find(), null, 'none of them has one'));
  }
  const reply = CLOSING + '{"message":{},"type":"assistant"}';
  bothWays([reply, CLOSING], (at, base, find) => assert.equal(find(), at(reply), 'a reply counts, and so does a last line with no line break'));
});

test('when it is not sure which file is the session’s, none is guessed', () => {
  // The bigger or newer one may be another conversation: shown as this one,
  // the person would answer something the agent never said.
  bothWays([TALK, TALK + TALK], (at, base, find) => {
    utimesSync(at(TALK), 1000, 1000);
    assert.equal(find(), false);
  });
  bothWays([TALK, TALK.trim(), CLOSING], (at, base, find) => assert.equal(find(), false));
  // What cannot be judged may be the conversation, when there is a choice.
  // Alone, there is no wrong one to take.
  for (const odd of ['not json\n', CLOSING + '{"type":"us', 'not json\n' + TALK, '[1]\n', 'null\n', '{"message":{"type":"user"}}\n', '{"type":1}\n', '{"type":null}\n']) {
    bothWays([odd, TALK], (at, base, find) => assert.equal(find(), false, odd));
    bothWays([odd, CLOSING], (at, base, find) => assert.equal(find(), false, odd));
    bothWays([odd], (at, base, find) => assert.equal(find(), at(odd), `alone: ${odd}`));
  }
  // Once it has talked, what follows does not matter.
  const then = TALK + 'not json\n';
  bothWays([then, CLOSING], (at, base, find) => assert.equal(find(), at(then)));
});

test('a first message as long as a pasted picture is still a conversation, up to 16 MiB a line', () => {
  const line = (n, type = 'user') => { const l = (t) => `{"message":"${t}","type":"${type}"}`; return l('x'.repeat(n - l('').length)); };
  const max = 16 << 20;
  // The line break counts, as it does for the CLI: both must pick the same file.
  for (const text of [line(max - 1) + '\n', line(max), line(3 << 20, 'note') + '\n' + TALK]) {
    bothWays([text, CLOSING], (at, base, find) => assert.equal(find(), at(text)));
  }
  for (const text of [line(max) + '\n', line(max + 1), line(max, 'note') + '\n' + TALK]) {
    bothWays([text, CLOSING], (at, base, find) => assert.equal(find(), false, 'too long to judge'));
    bothWays([text], (at, base, find) => assert.equal(find(), at(text), 'alone'));
  }
  bothWays([line(max - 1, 'note') + '\n', TALK], (at, base, find) => assert.equal(find(), at(TALK)));
});

test('judging a transcript file stops somewhere', () => {
  // It runs while the bridge can do nothing else.
  const base = tmpDir('ao-proj-');
  for (const d of ['-a', '-b']) mkdirSync(join(base, d));
  const big = join(base, '-a', 'ab-12.jsonl');
  for (let i = 0; i < 9; i++) appendFileSync(big, `{"type":"note","x":"${'x'.repeat(8 << 20)}"}\n`);
  appendFileSync(big, TALK);
  const [alone, cost] = bytesRead(() => findTranscript('ab-12', base));
  assert.equal(alone, big, 'alone, there is no wrong one');
  assert.ok(cost < 200 << 20, `${cost}`);
  writeFileSync(join(base, '-b', 'ab-12.jsonl'), CLOSING);
  const [both, again] = bytesRead(() => findTranscript('ab-12', base));
  assert.equal(both, false);
  assert.ok(again < 1000);
});

test('a transcript that cannot be read is not called missing', async () => {
  // "No record" reads as if the session never said anything.
  bothWays([TALK, CLOSING], (at, base, find) => {
    for (const text of [TALK, CLOSING]) {
      chmodSync(at(text), 0);
      assert.equal(find(), false);
      chmodSync(at(text), 0o600);
    }
    assert.equal(find(), at(TALK));
    chmodSync(join(base, '-p1'), 0);
    assert.equal(find(), false, 'a folder that may hold another');
    chmodSync(join(base, '-p1'), 0o700);
    chmodSync(base, 0);
    assert.equal(find(), false);
    chmodSync(base, 0o700);
  });
  bothWays([TALK], (at, base, find) => { chmodSync(at(TALK), 0); assert.equal(find(), false, 'also alone'); });
  const o = office();
  const projects = join(tmpDir('ao-proj-'), 'projects');
  for (const d of ['-a', '-b']) { mkdirSync(join(projects, d), { recursive: true }); writeFileSync(join(projects, d, `${SID}.jsonl`), TALK); }
  process.env.CLAUDE_CONFIG_DIR = join(projects, '..');
  try {
    const r = await o.ask('transcript', { session_id: SID });
    assert.deepEqual([r.ok, r.data.messages, r.data.rev], [true, [], undefined]);
    assert.match(r.data.note, /对话记录读不到/);
    rmSync(join(projects, '-a'), { recursive: true });
    rmSync(join(projects, '-b'), { recursive: true });
    const none = await o.ask('transcript', { session_id: SID });
    assert.notEqual(none.data.note, r.data.note);
  } finally { delete process.env.CLAUDE_CONFIG_DIR; }
});

// Runs `hook(path)` each time the bridge is about to open a file.
const onOpen = (hook, run) => {
  const real = fs.openSync;
  fs.openSync = (f, ...rest) => { hook(String(f)); return real(f, ...rest); };
  syncBuiltinESMExports();
  try { return run(); } finally { fs.openSync = real; syncBuiltinESMExports(); }
};

test('a transcript file that vanishes while being looked at is looked for once more', () => {
  // Claude Code may be moving it. Found again, it is the answer; if it keeps
  // vanishing, "no record" would be a guess.
  bothWays([TALK, CLOSING], (at, base, find) => {
    let gone = false;
    assert.equal(onOpen((f) => { if (!gone && f === at(CLOSING)) { gone = true; rmSync(f); } }, find), at(TALK));
    assert.ok(gone);
  });
  bothWays([TALK], (at, base, find) => {
    let opened = 0;
    const vanish = () => { opened++; throw Object.assign(new Error('gone'), { code: 'ENOENT' }); };
    assert.equal(onOpen(vanish, find), false);
    assert.equal(opened, 2);
  });
});

test('polling a transcript does not judge its files all over again', () => {
  // The page polls every few seconds and the session appends each time.
  const long = CLOSING.repeat(20_000);
  bothWays([long + TALK, long], (at, base, find) => {
    assert.equal(find(), at(long + TALK));
    const cost = (run) => bytesRead(run)[1];
    assert.equal(cost(find), 0, 'nothing changed');
    appendFileSync(at(long + TALK), TALK);
    appendFileSync(at(long), CLOSING);
    assert.ok(cost(find) < 1000, 'only what was added');
    assert.equal(find(), at(long + TALK));
    appendFileSync(at(long), '{"type":"us');
    assert.equal(find(), false);
    appendFileSync(at(long), 'er"}\n');
    assert.equal(find(), false, 'now there are two');
    writeFileSync(at(long), CLOSING);
    assert.equal(find(), at(long + TALK), 'rewritten shorter');
    writeFileSync(at(long + TALK), long + CLOSING.repeat(20));
    assert.equal(find(), null, 'rewritten in place, no shorter');
  });
  // The same size and the same beginning, where the type comes last.
  const of = (type) => `{"message":"${'x'.repeat(500)}","type":"${type}"}\n`;
  bothWays([of('user')], (at, base, find) => {
    const f = at(of('user'));
    utimesSync(f, 1000, 1000);
    assert.equal(find(), f);
    writeFileSync(f, of('note'));
    assert.equal(find(), null);
  });
  bothWays([TALK, 'bad\n' + long], (at, base, find) => {
    assert.equal(find(), false);
    appendFileSync(at('bad\n' + long), CLOSING);
    assert.ok(bytesRead(find)[1] < 1000, 'what cannot be judged stays so');
  });
});

test('a retried call with the same client id runs once', async () => {
  // The page retries after a 45 s timeout; the first run may have started an
  // agent already, and a second run would put two on the same repository.
  let runs = 0;
  const ok = () => once('k1', async () => { runs++; return { session_id: 's' }; });
  assert.deepEqual(await ok(), { session_id: 's' });
  assert.deepEqual(await ok(), { session_id: 's' });
  assert.equal(runs, 1);
  // A failure is asked for again: it may be fixed, or the CLI knows more by then.
  let tries = 0;
  const bad = () => once('k2', async () => { tries++; if (tries === 1) throw new Error('目录不对'); return 'ran'; });
  await assert.rejects(bad());
  await new Promise((r) => setTimeout(r, 0));
  assert.equal(await bad(), 'ran');
  // No id: every call runs.
  await once(undefined, async () => runs++);
  await once(undefined, async () => runs++);
  assert.equal(runs, 3);
});

test('config comes from the env file when the environment has none', () => {
  const dir = tmpDir('ao-cfg-');
  const f = join(dir, 'remote.env');
  writeFileSync(f, 'AGENT_OFFICE_REMOTE_URL=wss://x/office-bridge\nAGENT_OFFICE_REMOTE_TOKEN="t0k"\nAGENT_OFFICE_REMOTE_ROOTS=/a:/b\n');
  const c = loadConfig({}, f);
  assert.equal(c.url, 'wss://x/office-bridge');
  assert.equal(c.token, 't0k');
  assert.deepEqual(c.roots, ['/a', '/b']);
  assert.equal(loadConfig({ AGENT_OFFICE_REMOTE_TOKEN: 'env' }, f).token, 'env');
});

test('state is looked for where the office keeps it, and in /tmp only when the socket has not moved', () => {
  // A test office moved by AGENT_OFFICE_SOCKET must never list or act on the
  // real one's tasks, and the upgrade must still find rows left in /tmp.
  const none = join(tmpdir(), 'ao-no-such-file');
  assert.deepEqual(loadConfig({ AGENT_OFFICE_SOCKET: '/x/y/office.sock' }, none).stateDirs, ['/x/y']);
  const dirs = loadConfig({}, none).stateDirs;
  assert.equal(dirs.length, 2);
  assert.match(dirs[0], /\/\.config\/agent-office\/state$/);
  assert.match(dirs[1], /^\/tmp\/agent-office-\d+$/);
  assert.equal(loadConfig({ DSH_HOME: '/dsh' }, none).dshHome, '/dsh');
  // No test may run the installed binary: even the default is not it.
  assert.equal(loadConfig({}, none).bin, join(HOME, '.cargo/bin/agent-office'));
  assert.ok(!existsSync(loadConfig({}, none).bin));
});

// ── ledger and snapshot ────────────────────────────────────────────────────
test('rows only in the old place are kept, and the new place wins', () => {
  // A dispatch started before the upgrade finishes after the import and
  // writes to /tmp. Until it is imported, its task must not be lost.
  const dirs = ['new', 'old'].map(() => tmpDir('ao-led-'));
  assert.deepEqual(readLedger(dirs), [], 'no file yet is an empty ledger');
  writeFileSync(join(dirs[0], 'dispatched.jsonl'), '{"session_id":"a","dir":"/new"}\nnot json\nnull\n{"session_id":"b"}\n');
  writeFileSync(join(dirs[1], 'dispatched.jsonl'), '{"session_id":"a","dir":"/old"}\n{"session_id":"late"}\n{"session_id":"half');
  assert.deepEqual(readLedger(dirs).map((r) => r.session_id), ['late', 'b', 'a'], 'newest first');
  assert.equal(readLedger(dirs)[2].dir, '/new');
  // Unreadable is not empty: that would say every task is gone.
  const broken = tmpDir('ao-led-');
  mkdirSync(join(broken, 'dispatched.jsonl'));
  assert.throws(() => readLedger([broken]));
});

test('the snapshot of whichever office wrote last is the one used', () => {
  // During the upgrade, the old window may still be writing to /tmp.
  const dirs = [0, 1].map(() => tmpDir('ao-snap-'));
  assert.equal(pickSnapshot(dirs), null);
  const files = dirs.map((d) => join(d, 'remote-state.json'));
  files.forEach((f, i) => { writeFileSync(f, '{}'); utimesSync(f, 1000 + i, 1000 + i); });
  assert.equal(pickSnapshot(dirs).file, files[1]);
  utimesSync(files[0], 2000, 2000);
  assert.equal(pickSnapshot(dirs).file, files[0]);
});

test('old pages list the last 30 tasks that are neither archived nor copies', () => {
  // They have no archive or copy of their own: whatever is here is on the
  // main list, and a copy there gets the replies meant for its source.
  const row = (id, extra = {}) => ({ session_id: id, role: 'qa', copy_of: null, ...extra });
  const ops = parseArchived(jl([
    { kind: 'finish', phase: 'end', session_id: 'done', receipt: { ok: true } },
    { kind: 'finish', phase: 'end', session_id: 'back', receipt: { ok: true } },
    { kind: 'say', phase: 'end', session_id: 'back', receipt: { ok: true } },
    { kind: 'finish', phase: 'end', session_id: 'failed', receipt: { ok: false } },
    { kind: 'finish', phase: 'begin', session_id: 'begun', receipt: null },
    { kind: 'finish', phase: 'end', session_id: 'stopped', receipt: { ok: true } },
    { kind: 'stop', phase: 'end', session_id: 'stopped', receipt: { ok: true } },
    { kind: 'finish', phase: 'end', session_id: 'typed-at-mac', receipt: { ok: true } },
  ]) + 'half a li');
  const ledger = ['done', 'back', 'failed', 'begun', 'stopped', 'typed-at-mac', 'plain'].map((id) => row(id));
  ledger.push(row('copy', { copy_of: 'plain' }), row('unknown-copy', { copy_of: 'unknown' }), row('old-copy', { role: '', copy_of: undefined }), row('task-copy'));
  // The snapshot also sees what was typed on the Mac, so it wins.
  const tasks = [{ session_id: 'typed-at-mac', archived: false, copy_of: null }, { session_id: 'task-copy', archived: false, copy_of: 17 }];
  assert.deepEqual(recentRows(ledger, tasks, ops).map((r) => r.session_id), ['back', 'failed', 'begun', 'typed-at-mac', 'plain']);
  assert.equal(recentRows(Array.from({ length: 40 }, (_, i) => row(`s${i}`))).length, 30);
});

test('an old snapshot goes out as before, and only a new agent-office is announced', () => {
  // The new page shows its buttons when it sees `caps`; a file that claims
  // them does not make the installed binary able.
  const o = office();
  const old = { agents: [{ session_id: 'a', group: 'working' }], stale: false, caps: { v: 2, ops: ['stop'] } };
  const sent = (cli) => JSON.parse(stateMessage(old, { ledger: o.ctx.ledger(), cfg: o.cfg, cli, at: 5 }));
  assert.deepEqual(sent(1), { type: 'state', state: { agents: old.agents, stale: false, recent: [o.row(SID)] }, at: 5 });
  assert.deepEqual(sent(2).state.caps, { v: 2, ops: ['dispatch', 'say', 'redirect', 'stop', 'finish', 'unarchive', 'cancel', 'op', 'queue', 'allow_resume', 'expect_turn', 'stats', 'label'] });
  assert.equal(JSON.parse(stateMessage(null, { cfg: o.cfg })).state, null);
});

test('what was said in a folder off limits is not uploaded', () => {
  // Such a session may be listed, and its replies, questions and unsent
  // messages must stay on the Mac: they quote a checkout that is not for the
  // web. Each thing said has a marker of its own, looked for in the whole
  // message, so that no field can carry it out unnoticed.
  const o = office();
  symlinkSync(o.at('outside'), o.at('root/link-out'));
  symlinkSync(o.at('root/ro'), o.at('root/link-ro'));
  symlinkSync(o.at('root/app'), o.at('outside/link-in'));
  const [IN, OUT] = [o.at('root/app'), o.at('outside')];
  // id: the ledger's folder (none: not dispatched), the live folder, its parent, whether it may be read
  const sessions = {
    inside: [IN, IN, null, true], outside: [OUT, OUT, null, false], excluded: [o.at('root/ro'), IN, null, false],
    linkout: [o.at('root/link-out'), IN, null, false], linkro: [o.at('root/link-ro'), IN, null, false], linkin: [o.at('outside/link-in'), OUT, null, true],
    deleted: [o.at('root/gone'), IN, null, false], moved: [IN, OUT, null, true], nodir: [undefined, IN, null, false],
    handin: [null, IN, null, true], handout: [null, OUT, null, false], handgone: [null, o.at('root/gone'), null, false], handnone: [null, undefined, null, false],
    subin: [null, IN, 'inside', true], subout: [null, OUT, 'inside', false], subofout: [null, IN, 'excluded', false], subsub: [null, IN, 'subofout', false], suboflost: [null, IN, 'unlisted', false],
    loop: [null, IN, 'loop', false],
  };
  const said = (id) => Object.fromEntries(['text', 'question', 'label', 'queued', 'agent', 'reason'].map((k) => [k, `SAID-${id}-${k}.`]));
  const ask = (id, ...words) => ({ id: `ask-${id}`, questions: words.map((w) => ({ header: w, question: w, multi: false, options: [{ label: w, description: w }] })) });
  const ledger = [o.row('unlisted', { dir: OUT })];
  const state = { agents: [], tasks: [] };
  for (const [id, [dir, cwd, parent]] of Object.entries(sessions)) {
    const m = said(id);
    state.agents.push({ session_id: id, parent, source: 'claude-code', cwd, label: `label-${id}`, group: 'waiting', status: 's', since: 1, line: `line-${id}`, outcome: null, todos: [], ask: ask(id, m.agent) });
    if (dir === null) continue;
    ledger.push(o.row(id, { dir, task: `title-${id}`, note: `SAID-${id}-row.` }));
    state.tasks.push(bigTask(o, id, { dir, title: `title-${id}`, group: 'waiting', run: 'waiting', can: ['say'], text: m.text, ask: ask(id, m.question, m.label),
      queued: { op_id: `op-${id}`, text: m.queued, at: 1, blocked_by: 'busy', other: null } }));
  }
  // Seen by the window and not on the ledger yet: judged by where it is now.
  state.tasks.push(bigTask(o, 'handout', { dir: IN, text: 'SAID-handout-late.' }), bigTask(o, 'handin', { dir: OUT, text: 'SAID-handin-late.' }),
    bigTask(o, 'noagent', { dir: OUT, text: 'SAID-noagent-late.' }));
  const before = JSON.stringify(state);
  for (const cli of [2, 1, null]) {
    for (const max of [STATE_BYTES, before.length - 2000]) {
      const text = stateMessage(state, { ledger, cfg: o.cfg, cli, max });
      const sent = JSON.parse(text).state;
      for (const [id, [dir, , , open]] of Object.entries(sessions)) {
        const leaked = text.match(new RegExp(`SAID-${id}-\\w+`, 'g')) || [];
        const a = sent.agents.find((x) => x.session_id === id);
        if (!open) {
          assert.deepEqual(leaked, [], `${id}, cli ${cli}, max ${max}`);
          assert.ok(!Object.hasOwn(a, 'ask'), id);
        } else if (max === STATE_BYTES) {
          assert.ok(leaked.includes(`SAID-${id}-agent`), id);
          assert.equal(leaked.includes(`SAID-${id}-text`), dir !== null, id);
          assert.equal(leaked.includes(`SAID-${id}-queued`), dir !== null, id);
          assert.equal(leaked.includes(`SAID-${id}-question`), dir !== null, id);
        }
        assert.equal(a.line, `line-${id}`, 'what was shown before still is');
        const t = sent.tasks.find((x) => x.session_id === id);
        if (dir === null || !t) { assert.ok(dir === null, id); continue; }
        assert.deepEqual([t.task, t.title, t.group, t.run, t.queued.op_id, t.queued.blocked_by], [1, `title-${id}`, 'waiting', 'waiting', `op-${id}`, 'busy'], id);
        assert.deepEqual(t.can, open && cli === 2 ? ['say'] : [], id);
        if (!open) assert.deepEqual([t.text, t.ask, t.queued.text], ['', null, ''], id);
      }
      assert.ok(!text.includes('SAID-noagent'));
    }
  }
  assert.equal(JSON.stringify(state), before, 'the next push starts from the same snapshot');
  // With no ledger to tell, a dispatched session is judged by where it is;
  // and a snapshot from before tasks has only its figures.
  const bare = stateMessage({ agents: state.agents }, { cfg: o.cfg });
  assert.ok(bare.includes('SAID-inside-agent') && !bare.includes('SAID-outside-agent') && !bare.includes('SAID-handout-agent'));
});

const bigTask = (o, id, extra = {}) => ({ task: 1, session_id: id, host: 'claude', role: 'qa', dir: o.at('root/app'), title: '任务', at: 1, turn: 1, group: 'ended', run: 'exited', outcome: 'done', since: 1, text: '好'.repeat(1000), wait: null, ask: null, background: false, archived: false, copy_of: null, lineage: [], can: ['say'], ...extra });
const emoji = '🎉中文'.repeat(400);

test('a snapshot over the limit in bytes loses what is finished, never what is going on', () => {
  // The relay refuses a message over its cap and the page stays on the old
  // state. Chinese is three bytes a character, emoji four: counted in
  // characters, a message three times too big looks fine. Dropping a waiting
  // task instead would hide the one thing that needs the person.
  const o = office();
  const many = (n, f) => Array.from({ length: n }, (_, i) => f(i));
  const busy = ['waiting', 'stuck', 'working'].flatMap((group) => many(5, (i) => bigTask(o, `${group}-${i}`, { group, text: emoji })));
  const queued = { op_id: OP2, text: '字'.repeat(200), at: 1, blocked_by: 'background', other: null };
  const odd = [bigTask(o, 'archived-but-running', { archived: true, run: 'running' }), bigTask(o, 'queued-ended', { queued, since: 0 }), bigTask(o, 'queued-archived', { queued, archived: true, since: 0 }), bigTask(o, 'done-1', { group: 'done' }), bigTask(o, 'idle-1', { group: 'idle' })];
  const state = {
    agents: [{ session_id: 'waiting-0', cwd: o.at('root/app'), group: 'waiting', outcome: emoji }, { session_id: 'idle-agent', group: 'idle', since: 1, line: '一句', outcome: emoji, todos: [] }],
    tasks: [...many(80, (i) => bigTask(o, `archived-${i}`, { archived: true, since: 100 + i })), ...many(150, (i) => bigTask(o, `ended-${i}`, { since: 100 + i })), ...busy, ...odd],
    truncated: { agents: 0, ended: 2, archived: 7 },
  };
  const before = JSON.stringify(state);
  const text = stateMessage(state, { cfg: o.cfg, cli: 2 });
  assert.ok(text.length * 2 < Buffer.byteLength(before), 'well under by characters alone');
  assert.ok(Buffer.byteLength(text) <= STATE_BYTES, `${Buffer.byteLength(text)}`);
  assert.ok(Buffer.byteLength(text) > STATE_BYTES - 10_000, 'no more dropped than needed');
  const { state: s } = JSON.parse(text);
  const ids = new Set(s.tasks.map((t) => t.session_id));
  for (const t of [...busy, ...odd]) assert.ok(ids.has(t.session_id), t.session_id);
  assert.deepEqual(s.tasks.find((t) => t.session_id === 'queued-archived').queued, queued, 'a reply still to be delivered stays in sight');
  assert.equal(s.tasks.find((t) => t.session_id === 'waiting-0').text, emoji, 'what stays is whole while it fits');
  assert.ok(!ids.has('archived-79'), 'archived go first');
  const ended = [...ids].filter((id) => id.startsWith('ended-'));
  assert.ok(ended.length && ids.has('ended-149') && !ids.has('ended-0'), 'then the oldest ended');
  assert.deepEqual(s.truncated, { agents: 0, ended: 2 + 150 - ended.length, archived: 7 + 80 }, 'on top of what the office already left out');
  assert.equal(s.agents[1].outcome, emoji, 'idle figures are not touched before that');
  assert.equal(JSON.stringify(state), before, 'the snapshot itself is kept whole for the next push');
});

test('a snapshot under the limit goes out whole, with the 50 newest archived tasks', () => {
  const o = office();
  const small = (id, extra) => bigTask(o, id, { text: '', ...extra });
  const state = { agents: [], tasks: [...Array.from({ length: 60 }, (_, i) => small(`a${i}`, { archived: true, since: i })), small('e')] };
  const { state: s } = JSON.parse(stateMessage(state, { cfg: o.cfg, cli: 2 }));
  assert.equal(s.tasks.length, 51);
  assert.ok(s.tasks.some((t) => t.session_id === 'a59') && !s.tasks.some((t) => t.session_id === 'a9'));
  assert.deepEqual(s.truncated, { agents: 0, ended: 0, archived: 10 });
});

test('idle figures go next, except those with work under them', () => {
  // A subagent is filed under its parent: without the parent, one that is
  // working or waiting disappears from the page.
  const o = office();
  const idle = (id, extra = {}) => ({ session_id: id, group: 'idle', since: 5, parent: null, line: emoji, outcome: emoji, todos: [{ state: 'done', text: emoji }], label: 'x'.repeat(500), ...extra });
  const state = { agents: [idle('parent', { since: 0 }), idle('grand', { since: 0 }), { session_id: 'kid', group: 'working', parent: 'mid' }, idle('mid', { parent: 'grand', since: 0 }), idle('newest', { since: 9 }), ...Array.from({ length: 60 }, (_, i) => idle(`i${i}`))] };
  const details = JSON.parse(stateMessage(state, { cfg: o.cfg, max: 60_000 })).state;
  assert.equal(details.agents.length, state.agents.length, 'their details go before any figure does');
  assert.deepEqual([details.agents[0].line, details.agents[0].outcome, details.agents[0].todos], [null, null, []]);
  const text = stateMessage(state, { cfg: o.cfg, max: 8000 });
  assert.ok(Buffer.byteLength(text) <= 8000);
  const ids = JSON.parse(text).state.agents.map((a) => a.session_id);
  for (const id of ['kid', 'mid', 'grand', 'newest']) assert.ok(ids.includes(id), id);
  assert.ok(!ids.includes('parent'));
  assert.equal(JSON.parse(text).state.truncated.agents, state.agents.length - ids.length);
});

test('as a last resort texts and questions are shortened, and then nothing is sent', () => {
  // Better the question's first words than no news that a task waits. If even
  // that is too big, the relay keeps the last state rather than one that
  // leaves a waiting task out.
  const o = office();
  const ask = { id: 'q', questions: [{ header: '头', question: '🎉'.repeat(300), multi: false, options: [{ label: '甲', description: '乙'.repeat(400) }] }] };
  const short = { id: 'q', questions: [{ header: '头', question: '选哪个', multi: true, options: [{ label: '甲', description: '长' }, { label: '乙'.repeat(300), description: '' }] }] };
  const tasks = Array.from({ length: 20 }, (_, i) => bigTask(o, `w${i}`, { group: 'waiting', text: emoji, ask: i ? ask : short }));
  const text = stateMessage({ agents: [{ session_id: 'w0', cwd: o.at('root/app'), group: 'waiting', ask }], tasks }, { cfg: o.cfg, max: 60_000 });
  assert.ok(Buffer.byteLength(text) <= 60_000);
  assert.ok(!text.includes('�') && !/\\ud[89a-f]/.test(text), 'no half emoji');
  const { state: s } = JSON.parse(text);
  assert.equal(s.tasks.length, 20);
  assert.equal([...s.tasks[0].text].length, 200);
  assert.deepEqual(s.tasks[1].ask.questions[0], { header: '', question: '🎉'.repeat(200), multi: false, options: [] });
  assert.deepEqual(s.tasks[0].ask.questions[0].options, [{ label: '甲', description: '' }, { label: '乙'.repeat(196), description: '' }]);
  assert.deepEqual(s.agents[0].ask, s.tasks[1].ask);
  assert.throws(() => stateMessage({ agents: [], tasks }, { cfg: o.cfg, max: 5000 }), /不能删/);
});

// ── the whole bridge, against a relay on this machine ──────────────────────
// Just enough of a WebSocket server: one text message per frame.
async function relay() {
  const r = { got: [], socket: null, auth: null };
  const server = createServer();
  server.on('upgrade', (req, socket) => {
    r.auth = req.headers.authorization;
    r.socket = socket;
    const accept = createHash('sha1').update(req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
    socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
    let buf = Buffer.alloc(0);
    socket.on('error', () => {});
    socket.on('data', (d) => {
      buf = Buffer.concat([buf, d]);
      for (;;) {
        if (buf.length < 2) return;
        let n = buf[1] & 127, at = 2;
        if (n === 126) { if (buf.length < 4) return; n = buf.readUInt16BE(2); at = 4; } else if (n === 127) { if (buf.length < 10) return; n = Number(buf.readBigUInt64BE(2)); at = 10; }
        if (buf.length < at + 4 + n) return;
        const mask = buf.subarray(at, at + 4);
        const body = Buffer.from(buf.subarray(at + 4, at + 4 + n));
        for (let i = 0; i < n; i++) body[i] ^= mask[i % 4];
        const op = buf[0] & 15;
        buf = buf.subarray(at + 4 + n);
        if (op === 1) r.got.push({ bytes: n, msg: JSON.parse(body) });
        if (op === 8) return socket.end(Buffer.from([0x88, 0]));
      }
    });
  });
  await new Promise((ok) => server.listen(0, '127.0.0.1', ok));
  r.url = `ws://127.0.0.1:${server.address().port}`;
  r.call = async (id, op, args) => {
    const body = Buffer.from(JSON.stringify({ type: 'req', id, op, args }));
    const head = body.length < 126 ? Buffer.from([0x81, body.length]) : Buffer.from([0x81, 126, body.length >> 8, body.length & 255]);
    r.socket.write(Buffer.concat([head, body]));
    return (await until(() => r.got.find((m) => m.msg.type === 'res' && m.msg.id === id), `reply ${id}`)).msg;
  };
  r.close = () => { r.socket?.destroy(); server.close(); };
  return r;
}

test('over a real socket: what can be done is announced, done, and not done twice after a restart', async () => {
  const o = office();
  writeFileSync(o.at('state/remote-state.json'), JSON.stringify({ agents: [], tasks: [
    ...Array.from({ length: 300 }, (_, i) => bigTask(o, `ended-${i}`)), bigTask(o, SID, { group: 'waiting', can: ['say', 'stop'] })] }));
  const cfg = { ...o.cfg, token: 't0k' };
  const first = await relay();
  const stop = startBridge({ ...cfg, url: first.url });
  let data;
  try {
    const { msg, bytes } = await until(() => first.got.find((m) => m.msg.state?.caps), 'a state with caps');
    assert.equal(first.auth, 'Bearer t0k');
    assert.ok(bytes <= STATE_BYTES);
    assert.equal(msg.state.stale, false);
    assert.deepEqual(msg.state.tasks.find((t) => t.session_id === SID).can, ['say', 'stop']);
    assert.equal(msg.state.recent[0].session_id, SID);
    const r = await first.call('a', 'stop', argsFor('stop'));
    assert.equal(r.ok, true, JSON.stringify(r));
    data = r.data;
    const bad = await first.call('b', 'stop', argsFor('stop', { session_id: 'nobody', client_id: OP2 }));
    assert.deepEqual([bad.ok, bad.detail.code, bad.error], [false, 'no_such_task', bad.detail.error]);
    // The office's 30 s heartbeat rewrites the same text: not worth an upload.
    const pushed = first.got.length;
    utimesSync(o.at('state/remote-state.json'), new Date(), new Date());
    await sleep(1300);
    assert.equal(first.got.length, pushed);
    // A new ledger row shows up on the page without a new snapshot, also when
    // a request happened to read it before the timer did.
    appendFileSync(o.at('state/dispatched.jsonl'), jl([o.row('just-now')]));
    await first.call('e', 'transcript', { session_id: SID });
    await until(() => first.got.some((m) => m.msg.state?.recent?.[0]?.session_id === 'just-now'), 'the new row');
  } finally { stop(); first.close(); }

  const second = await relay();
  const stopSecond = (await restarted()).startBridge({ ...cfg, url: second.url });
  try {
    await until(() => second.got.length, 'the restarted bridge');
    assert.deepEqual((await second.call('c', 'op', { client_id: OP1, session_id: SID })).data, { op_id: OP1, state: 'done', receipt: data });
    assert.deepEqual((await second.call('d', 'stop', argsFor('stop'))).data, { ...data, replayed: true });
    assert.deepEqual(o.effects(), ['stop']);
  } finally { stopSecond(); second.close(); }
});

test('stats reads the office records through the CLI, with a bounded range', async () => {
  // The page asks for any number of days; only 1–90 reach the CLI, or a
  // typo could have it read and parse every record ever kept on each poll.
  const o = office({ raw: '{"days":30,"items":[]}' });
  assert.deepEqual((await o.ask('stats', { days: 30 })).data, { days: 30, items: [] });
  await o.ask('stats', { days: 9999 });
  await o.ask('stats', { days: '30; rm -rf /' });
  assert.deepEqual(o.calls(), [['stats', '--json', '--days', '30'], ['stats', '--json', '--days', '7'], ['stats', '--json', '--days', '7']]);
});

test('a label reaches the CLI only for a stall or a spell, and only as real, fine or clear', async () => {
  // What the page sends is written to the owner's record: anything else in
  // it must stop here, before the CLI is even started.
  const o = office({ raw: '{"ok":true}' });
  for (const [id, label] of [['anything', 'real'], ['spell:a:1', 'maybe'], ['spell:a 1', 'real'], ['--help', 'real'], [['spell:a:1'], 'real'], ['x:timer:over:1:1', 'fine']]) {
    const r = await o.ask('label', { id, label });
    assert.deepEqual([r.ok, r.detail?.code], [false, 'bad_request'], JSON.stringify(id));
  }
  assert.deepEqual(o.calls(), []);
  assert.equal((await o.ask('label', { id: 'spell:a:1', label: 'real' })).ok, true);
  assert.equal((await o.ask('label', { id: 'a:timer:stalled:9', label: 'clear' })).ok, true);
  assert.deepEqual(o.calls(), [['stats', 'label', 'spell:a:1', 'real'], ['stats', 'label', 'a:timer:stalled:9', 'clear']]);
});
