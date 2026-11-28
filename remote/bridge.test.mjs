import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, realpathSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { execFileSync } from 'node:child_process';
import { checkDispatch, checkSay, listDirs, parseTranscript, parseWorktrees, findTranscript, loadConfig, parseLedger, readTail, once, within } from './bridge.mjs';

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

const ROOTS = ['/code'];

test('a reply lands in the session it was typed under, in that session’s own directory', () => {
  const state = { agents: [
    { session_id: 'aa-1', source: 'claude-code', cwd: '/code/app/wt', parent: null, group: 'done' },
    { session_id: 'bb-2', source: 'codex', cwd: '/code/x', parent: null, group: 'idle' },
    { session_id: 'cc-3', source: 'claude-code', cwd: '/code/app', parent: 'aa-1', group: 'idle' },
  ] };
  const s = checkSay({ session_id: 'aa-1', text: '继续', dir: '/etc' }, state, [], ROOTS);
  assert.deepEqual(s, { host: 'claude', dir: '/code/app/wt', session: 'aa-1', text: '继续' });
  assert.match(checkSay({ session_id: 'zz', text: 'x' }, state, [], ROOTS).error, /没有这个会话/);
  assert.match(checkSay({ session_id: 'bb-2', text: 'x' }, state, [], ROOTS).error, /不能从网页续聊/);
  // A subagent answers to its parent, not to a person.
  assert.match(checkSay({ session_id: 'cc-3', text: 'x' }, state, [], ROOTS).error, /没有这个会话/);
});

test('the page reaches no further than a dispatch could', () => {
  // A live session in a work checkout, or one opened by hand outside the
  // roots, must not be driven with full permissions from the web.
  const state = { agents: [{ session_id: 'w-1', source: 'claude-code', cwd: '/work/api', parent: null, group: 'idle' },
    { session_id: 'p-1', source: 'claude-code', cwd: '/codex/evil', parent: null, group: 'idle' }] };
  assert.match(checkSay({ session_id: 'w-1', text: 'x' }, state, [], ROOTS).error, /不在可派活/);
  assert.match(checkSay({ session_id: 'p-1', text: 'x' }, state, [], ROOTS).error, /不在可派活/, '/codex is not under /code');
});

test('a session mid-turn is not given a second turn', () => {
  const state = { agents: [{ session_id: 'a', source: 'cursor', cwd: '/code/app', parent: null, group: 'working' }] };
  assert.match(checkSay({ session_id: 'a', text: 'x' }, state, [], ROOTS).error, /还在干/);
});

test('a dispatched session keeps the directory it was dispatched into', () => {
  const state = { agents: [{ session_id: 'a', source: 'claude-code', cwd: '/code/app/src/deep', parent: null, group: 'done' }] };
  const ledger = [{ session_id: 'a', host: 'claude', dir: '/code/app', task: 't' }];
  assert.equal(checkSay({ session_id: 'a', text: 'x' }, state, ledger, ROOTS).dir, '/code/app');
});

test('when the office has stopped, its last snapshot is not taken for live sessions', () => {
  const state = { stale: true, agents: [{ session_id: 'a', source: 'claude-code', cwd: '/code/app', parent: null, group: 'done' }] };
  assert.match(checkSay({ session_id: 'a', text: 'x' }, state, [], ROOTS).error, /没有这个会话/);
});

test('a dispatched session that already left the office can still be continued, in its own directory', () => {
  // A headless Cursor run exits when its turn ends and drops off the board;
  // the follow-up typed on the page must still reach it.
  const ledger = parseLedger('{"session_id":"dd-4","host":"cursor","role":"qa","dir":"/code/app","task":"跑测试"}\nnot json\n');
  assert.deepEqual(checkSay({ session_id: 'dd-4', text: '再看一下' }, { agents: [] }, ledger, ROOTS),
    { host: 'cursor', dir: '/code/app', session: 'dd-4', text: '再看一下' });
  assert.match(checkSay({ session_id: 'ee-5', text: 'x' }, { agents: [] }, ledger, ROOTS).error, /没有这个会话/);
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

test('repositories and their worktrees are offered, other folders are not', () => {
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'ao-dirs-')));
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
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'ao-deep-')));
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

test('a transcript is looked up by a session id only, never a path', () => {
  const base = mkdtempSync(join(tmpdir(), 'ao-proj-'));
  mkdirSync(join(base, '-code-app'));
  writeFileSync(join(base, '-code-app', 'ab-12.jsonl'), '');
  assert.equal(findTranscript('ab-12', base), join(base, '-code-app', 'ab-12.jsonl'));
  assert.equal(findTranscript('../../etc/passwd', base), null);
});

test('a long transcript is read from its end, cut at a line', () => {
  const dir = mkdtempSync(join(tmpdir(), 'ao-tail-'));
  const f = join(dir, 't.jsonl');
  writeFileSync(f, 'a'.repeat(50) + '\n{"x":1}\n{"x":2}\n');
  assert.equal(readTail(f, 12), '{"x":2}\n');
  assert.equal(readTail(f, 20), '{"x":1}\n{"x":2}\n');
  assert.equal(readTail(f, 1000).length, 67);
});

test('a retried call with the same client id runs once', async () => {
  // The page retries after a 45 s timeout; the first run may have started an
  // agent already, and a second run would put two on the same repository.
  let runs = 0;
  const ok = () => once('k1', async () => { runs++; return { session_id: 's' }; });
  assert.deepEqual(await ok(), { session_id: 's' });
  assert.deepEqual(await ok(), { session_id: 's' });
  assert.equal(runs, 1);
  // A refusal started nothing: a corrected retry under the same id must run.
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
  const dir = mkdtempSync(join(tmpdir(), 'ao-cfg-'));
  const f = join(dir, 'remote.env');
  writeFileSync(f, 'AGENT_OFFICE_REMOTE_URL=wss://x/office-bridge\nAGENT_OFFICE_REMOTE_TOKEN="t0k"\nAGENT_OFFICE_REMOTE_ROOTS=/a:/b\n');
  const c = loadConfig({}, f);
  assert.equal(c.url, 'wss://x/office-bridge');
  assert.equal(c.token, 't0k');
  assert.deepEqual(c.roots, ['/a', '/b']);
  assert.equal(loadConfig({ AGENT_OFFICE_REMOTE_TOKEN: 'env' }, f).token, 'env');
});
