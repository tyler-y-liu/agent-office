import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, appendFileSync, realpathSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { execFileSync } from 'node:child_process';
import { checkDispatch, checkSay, listDirs, parseTranscript, parseWorktrees, findTranscript, loadConfig, parseLedger, once, within, transcriptReply, readTranscript, transcriptStats, handle, transcriptRev, TRANSCRIPT_FORMAT } from './bridge.mjs';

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

const tmpFile = (text) => { const f = join(mkdtempSync(join(tmpdir(), 'ao-tr-')), 's.jsonl'); writeFileSync(f, text); return f; };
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
  const base = mkdtempSync(join(tmpdir(), 'ao-rev-'));
  mkdirSync(join(base, 'projects', '-code-app'), { recursive: true });
  const f = join(base, 'projects', '-code-app', 'ab-12.jsonl');
  writeFileSync(f, jsonl([{ type: 'user', message: { content: '你好' } }]) + '\n');
  const ctx = { cfg: { roots: ['/code'], exclude: [], state: join(base, 'state.json') }, state: () => ({ agents: [{ session_id: 'ab-12', source: 'claude-code', cwd: '/code/app' }] }), ledger: () => [] };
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
