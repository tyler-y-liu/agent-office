import test, { after, afterEach } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, appendFileSync, utimesSync, rmSync, symlinkSync, realpathSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { readTranscript, transcriptReply, transcriptStats, TRANSCRIPT_FORMAT, handle, respond } from './bridge.mjs';

// The page polls a live session every few seconds and the bridge answers from
// a cache plus the appended bytes. Whatever way a session's file grew, the
// page must see exactly what a fresh read of the whole file shows: a drift
// here shows replies twice, loses them, or folds tool runs wrongly, and only
// in long-running sessions, where nobody re-opens the chat to notice.

// Each test's folders go when it ends, also when it fails: thousands a run
// otherwise fill the disk. Only the very paths made here, never a pattern,
// which could match another run's. One that will not go stays listed, for
// the next try.
const made = [];
const tmpDir = (prefix) => { const d = mkdtempSync(join(tmpdir(), prefix)); made.push(d); return d; };
const clean = () => { while (made.length) { rmSync(made.at(-1), { recursive: true, force: true }); made.pop(); } };
afterEach(clean);
after(clean);

const tmpFile = (text) => { const f = join(tmpDir('ao-inc-'), 's.jsonl'); writeFileSync(f, text); return f; };
const fresh = (text, opts) => readTranscript(tmpFile(text), opts);

// A small deterministic PRNG so a failure reproduces.
function rng(seed) { let s = seed >>> 0; return () => ((s = (s * 1664525 + 1013904223) >>> 0) / 2 ** 32); }

const ask = (id, questions = [{ header: '方案', question: `选哪个 ${id}`, multiSelect: false, options: [{ label: 'A', description: '快' }, { label: 'B', description: '稳' }] }]) => (
  { type: 'assistant', timestamp: 't', message: { role: 'assistant', content: [{ type: 'tool_use', id, name: 'AskUserQuestion', input: { questions } }] } });

// Key order as Claude Code writes it: who sent it comes after the text, and
// the text once more after that.
const queued = (prompt, extra = {}, entry = {}) => (
  { parentUuid: 'p', isSidechain: false, attachment: { type: 'queued_command', prompt, source_uuid: 'src', delivery_id: 'd', commandMode: 'prompt', origin: { kind: 'human' }, timestamp: 't', humanTurn: true, ...extra },
    type: 'attachment', uuid: 'own', timestamp: 't', rendered: [{ content: prompt }], renderedRole: 'user', ...entry });

function session(rand, n, longLine) {
  const lines = [];
  for (let i = 0; i < n; i++) {
    const k = rand();
    if (k < 0.25) lines.push(rand() < 0.5 ? { type: 'user', message: { role: 'user', content: `问 ${i} 😀` } }
      : { type: 'user', message: { role: 'user', content: rand() < 0.2 ? '久'.repeat(longLine) : `问 ${i % 3}` }, uuid: `u${i % 4}`, timestamp: `t${i % 3}` });
    else if (k < 0.5) lines.push({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: `答 ${i}：中文🎉` }] } });
    else if (k < 0.8) lines.push({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'tool_use', name: 'Bash', input: { command: `step ${i}` } }] } });
    else if (k < 0.83) lines.push(ask(`q${i}`));
    else if (k < 0.87) lines.push({ type: 'user', message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: `q${i - 1 - Math.floor(rand() * 3)}`, content: `选了 ${i}`, is_error: rand() < 0.3 }] } });
    else if (k < 0.885) lines.push(queued(`问 ${i % 3}`, { source_uuid: `u${i % 4}` }, { timestamp: `t${i % 3}` }));
    else if (k < 0.89) lines.push(queued('长'.repeat(longLine), { source_uuid: `u${i % 4}` }));
    else if (k < 0.9) lines.push({ type: 'agent-office', event: 'turn_end', reason: 'completed' });
    else lines.push({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: `长 ${i} ` + 'x'.repeat(longLine + 10) }] } }); // over longLine: a stub
  }
  return lines.map((l) => JSON.stringify(l) + '\n').join('');
}

test('a session that grows in arbitrary pieces reads the same as reading it afresh', () => {
  for (let seed = 1; seed <= 150; seed++) {
    const rand = rng(seed);
    const longLine = 300;
    const limit = 3 + Math.floor(rand() * 12);
    const chunk = [7, 64, 500][seed % 3];
    const full = Buffer.from(session(rand, 40, longLine));
    const opts = { limit, chunk, longLine, lost: [null, 'past', 'all'][seed % 5 % 3] };
    // Start somewhere in the middle (maybe mid-line, mid-character), then append in random slices.
    let at = Math.floor(rand() * full.length * 0.5);
    const f = tmpFile('');
    appendFileSync(f, full.subarray(0, at));
    readTranscript(f, opts);
    while (at < full.length) {
      const next = Math.min(full.length, at + 1 + Math.floor(rand() * 400));
      appendFileSync(f, full.subarray(at, next));
      at = next;
      // What a fresh read shows of only the complete lines written so far.
      const upto = full.subarray(0, at);
      const complete = upto.subarray(0, upto.lastIndexOf(10) + 1).toString('utf8');
      assert.deepEqual(readTranscript(f, opts), fresh(complete, opts), `seed ${seed}, ${at}/${full.length} bytes, limit ${limit}, chunk ${chunk}`);
    }
  }
});

test('a short session that grows past the limit starts saying older messages were left out', () => {
  // The cache trims to limit+1 entries; without that one extra, a session that
  // crossed the limit by appends alone would never show the truncation note.
  const say = (i) => JSON.stringify({ type: 'user', message: { content: `第 ${i} 句` } }) + '\n';
  const f = tmpFile([0, 1, 2].map(say).join(''));
  assert.equal(readTranscript(f, { limit: 4 }).truncated, undefined);
  appendFileSync(f, say(3));
  assert.equal(readTranscript(f, { limit: 4 }).truncated, undefined, 'exactly at the limit: nothing left out');
  appendFileSync(f, say(4));
  const r = readTranscript(f, { limit: 4 });
  assert.equal(r.truncated, true);
  assert.deepEqual(r.messages.map((m) => m.text), ['第 1 句', '第 2 句', '第 3 句', '第 4 句']);
});

test('an over-long reply appended to a live session shows as a stub, not raw bytes', () => {
  // The forward (append) path has its own long-line handling; a slip there
  // would push megabytes of tool output through the relay on every poll.
  const f = tmpFile(JSON.stringify({ type: 'user', message: { content: '开始' } }) + '\n');
  readTranscript(f, { longLine: 200, chunk: 64 });
  appendFileSync(f, JSON.stringify({ type: 'user', message: { role: 'user', content: [{ type: 'tool_result', content: 'o'.repeat(5000) }] } }) + '\n');
  appendFileSync(f, JSON.stringify({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: 'r'.repeat(5000) }] } }) + '\n');
  const r = readTranscript(f, { longLine: 200, chunk: 64 });
  assert.deepEqual(r.messages.map((m) => [m.who, m.text]), [['you', '开始'], ['agent', '…（这条太长，网页上省略）']]);
  assert.ok(Buffer.byteLength(JSON.stringify(r)) < 500);
});

test('a dispatched session shows the task it was given, not the role card', () => {
  // The first prompt of a dispatch is the whole role card; the page must show
  // what the person asked, also once the reply comes from the cache.
  const card = JSON.stringify({ type: 'user', message: { content: '[office:backend] 你是后端……\n\n加缓存' } }) + '\n';
  const f = tmpFile(card);
  assert.equal(readTranscript(f, { task: '加缓存' }).messages[0].text, '加缓存');
  appendFileSync(f, JSON.stringify({ type: 'assistant', message: { content: [{ type: 'text', text: '好' }] } }) + '\n');
  assert.deepEqual(readTranscript(f, { task: '加缓存' }).messages.map((m) => m.text), ['加缓存', '好']);
  assert.equal(transcriptReply(card, { task: '' }).messages[0].text.slice(0, 9), '[office:b', 'no task known: shown as written');
});

// ── questions ──────────────────────────────────────────────────────────────
const lines = (...entries) => entries.map((e) => JSON.stringify(e) + '\n').join('');
const you = (text) => ({ type: 'user', timestamp: 'y', message: { role: 'user', content: text } });
const says = (text) => ({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text }] } });
const tool = (id, name = 'Bash') => ({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'tool_use', id, name, input: { command: 'ls' } }] } });
const result = (id, content, extra = {}) => ({ type: 'user', message: { role: 'user', content: [{ type: 'tool_result', tool_use_id: id, content, ...extra }] } });
// The same answer however the file is cut up: whole, in any chunks, or grown.
function everyWay(text, opts = {}) {
  const want = transcriptReply(text, opts);
  const least = Math.ceil(text.length / 20_000); // tiny chunks of a huge file only cost time
  for (const chunk of [1, 7, 50, 400, 1 << 20]) assert.deepEqual(readTranscript(tmpFile(text), { ...opts, chunk: chunk * least }), want, `chunk ${chunk * least}`);
  const f = tmpFile('');
  for (const l of text.split(/(?<=\n)/)) { appendFileSync(f, l); readTranscript(f, { ...opts, chunk: 50 * least }); }
  assert.deepEqual(readTranscript(f, { ...opts, chunk: 50 * least }), want, 'grown line by line');
  return want.messages;
}

test('a question shows as text on old pages and as options on new ones', () => {
  // It used to be a folded tool call: the person saw "waiting" and no question.
  const qs = [
    { header: '方案', question: '先做\n哪个？', multiSelect: false, options: [{ label: '甲\n一', description: '快', preview: 'SECRET' }, { label: '乙' }] },
    { question: '还要什么？', multiSelect: true, options: [] },
  ];
  const m = everyWay(lines(you('开始'), tool('t1'), ask('q1', qs))).at(-1);
  assert.deepEqual(m, {
    who: 'ask', id: 'q1', at: 't', open: true, state: 'open', answer: null,
    text: '**方案：先做 哪个？**\n\n1. 甲 一：快\n2. 乙\n\n**还要什么？**（可多选）\n',
    questions: [
      { header: '方案', question: '先做\n哪个？', multi: false, options: [{ label: '甲\n一', description: '快' }, { label: '乙', description: '' }] },
      { header: '', question: '还要什么？', multi: true, options: [] },
    ],
  });
  // One with nothing to ask is still shown as what it was, not lost.
  assert.equal(everyWay(lines(ask('q1', 'not a list'))).at(-1).who, 'tool');
});

test('only a real result answers a question', () => {
  // "Answered" tells the person there is nothing left to do. The session
  // going on is no answer: it goes on after a refusal or an interruption too.
  const state = (...after) => { const m = everyWay(lines(you('开始'), ask('q1'), ...after)).find((x) => x.who === 'ask'); assert.equal(m.open, m.state === 'open'); return [m.state, m.answer]; };
  assert.deepEqual(state(), ['open', null]);
  assert.deepEqual(state(result('q1', '选了 A')), ['answered', '选了 A'], 'before anything else is written');
  assert.deepEqual(state(result('q1', [{ type: 'text', text: '选了 A' }]), says('好')), ['answered', '选了 A']);
  assert.deepEqual(state(result('q1', '不想答', { is_error: true })), ['expired', null], 'refused or interrupted');
  assert.deepEqual(state(result('q1', '不想答', { is_error: true }), says('那我继续')), ['expired', null]);
  assert.deepEqual(state(you('别问了，直接做')), ['expired', null], 'the person went on without answering');
  assert.deepEqual(state(tool('t2'), says('我继续')), ['expired', null], 'not last, and never answered');
  assert.deepEqual(state(result('other', '别的结果')), ['open', null], 'another call’s result is not its answer');
  assert.deepEqual(state(you('<command-name>/status</command-name>')), ['open', null], 'nobody said anything');
  assert.deepEqual(state({ ...result('q1', 'x'), isSidechain: true }), ['open', null]);
  // Two at once: each gets its own result, in whatever order they come.
  const two = everyWay(lines(ask('q1'), ask('q2'), result('q2', '乙'), result('q1', '甲'))).map((m) => [m.id, m.answer]);
  assert.deepEqual(two, [['q1', '甲'], ['q2', '乙']]);
});

test('an answer already on screen changes when its result is appended, not the reply sent before', () => {
  const f = tmpFile(lines(ask('q1')));
  const before = readTranscript(f);
  appendFileSync(f, lines(result('q1', '选了 A')));
  assert.equal(readTranscript(f).messages[0].state, 'answered');
  assert.equal(before.messages[0].state, 'open');
});

test('an answer is cut at 2000 characters and never brings an option’s preview along', () => {
  // The result repeats the chosen option's preview, which may hold code.
  const q = (preview) => [{ header: '', question: '选', options: [{ label: 'A', preview }, { label: 'B', preview: 'A' }] }];
  const answer = (preview, text) => everyWay(lines(ask('q1', q(preview)), result('q1', text)))[0].answer;
  assert.equal(answer('const SECRET = 1\n', '"选"="A" selected preview:\nconst SECRET = 1\n, "再"="B" selected preview:\nA. Done'), '"选"="A", "再"="B". Done');
  assert.equal(answer('SECRET', '"选"="A" selected preview:\nSEC-RET changed, "再"="B"'), '"选"="A"', 'one that does not match has no known end');
  assert.equal([...answer('', '🎉'.repeat(3000))].length, 2000);
});

test('a huge question stays under 8 KB and keeps its options', () => {
  const big = (c, n = 6) => Array.from({ length: n }, () => ({ header: c.repeat(500), question: c.repeat(5000), multiSelect: false, options: Array.from({ length: 9 }, () => ({ label: c.repeat(500), description: c.repeat(900) })) }));
  for (const c of ['x', '中', '🎉', '\u0001']) {
    const m = everyWay(lines(ask('q1', big(c))))[0];
    assert.ok(Buffer.byteLength(JSON.stringify({ id: m.id, questions: m.questions })) <= 8192, c);
    assert.equal(m.questions.length, 4);
    assert.equal(m.questions[0].options.length, 6);
    assert.ok(m.questions[3].question && m.questions[3].options[5].label);
    assert.ok(!JSON.stringify(m).includes('\\ud'), 'no half emoji');
  }
  // Descriptions go first: the question and labels are what is answered.
  const one = everyWay(lines(ask('q1', [{ header: 'h', question: '中'.repeat(900), options: Array.from({ length: 6 }, () => ({ label: '签'.repeat(100), description: '述'.repeat(500) })) }])))[0].questions[0];
  assert.equal(one.question.length, 900);
  assert.equal(one.options[0].label.length, 100);
  assert.equal(one.options[0].description, '');
  const small = everyWay(lines(ask('q1', big('x', 1).map((q) => ({ ...q, options: q.options.slice(0, 2) })))))[0].questions[0];
  assert.deepEqual([small.header.length, small.question.length, small.options[0].label.length, small.options[0].description.length], [200, 1000, 200, 500]);
});

test('questions count toward the size of a reply', () => {
  // Their options are not in `text`; leaving them out of the count lets a
  // chat full of questions grow past what the relay delivers.
  const qs = [{ header: '', question: '中'.repeat(1000), options: Array.from({ length: 6 }, () => ({ label: '签'.repeat(200), description: '' })) }];
  const text = lines(...Array.from({ length: 150 }, (_, i) => [ask(`q${i}`, qs), result(`q${i}`, '答'.repeat(3000))]).flat());
  const r = transcriptReply(text);
  assert.ok(Buffer.byteLength(JSON.stringify(r)) <= 900_000);
  assert.equal(r.truncated_by, 'bytes');
  assert.equal(r.messages.at(-1).id, 'q149');
  const one = transcriptReply(lines(says('中🎉'.repeat(200_000))));
  assert.ok(Buffer.byteLength(JSON.stringify(one)) <= 900_000, 'one message alone over the cap is cut');
  assert.equal(one.messages.length, 1);
});

// ── messages sent while the agent was working ──────────────────────────────
const user = (text, uuid, timestamp) => ({ ...you(text), uuid, timestamp });
const brief = (ms) => ms.map((m) => [m.who, m.text]);

test('a message sent while the agent worked shows where it came, without its bookkeeping', () => {
  // It has no `user` record. Left out, the agent seems to change course by
  // itself, and the page reports the person's own message as lost.
  const m = everyWay(lines(you('开始'), tool('a'), queued('改成 B'), tool('b'), says('好')));
  assert.deepEqual(brief(m), [['you', '开始'], ['tool', 'Bash · ls'], ['you', '改成 B'], ['tool', 'Bash · ls'], ['agent', '好']]);
  assert.deepEqual(m[2], { who: 'you', text: '改成 B', at: 't' });
  // A page holding a `rev` from before would be told `unchanged` and never
  // get these messages.
  assert.equal(TRANSCRIPT_FORMAT, 4);
  // A list is not known to occur, but must not lose the message if it does.
  const image = { type: 'image', source: { data: 'x' } };
  assert.deepEqual(brief(everyWay(lines(queued([{ type: 'text', text: '看' }, image, { type: 'text', text: '这个' }]), queued([image], { source_uuid: 's2' }), queued('<b> 是什么？', { source_uuid: 's3' })))),
    [['you', '看\n这个'], ['you', '（没有文字，可能是图片或文件）'], ['you', '<b> 是什么？']]);
});

test('only an attachment that says a person sent it is shown as theirs', () => {
  // Task notices and other sessions' messages use the same attachment. Shown
  // as the person's, the chat would put words in their mouth.
  const not = [
    queued('x', { commandMode: 'task-notification', origin: { kind: 'task-notification' } }), queued('x', { commandMode: 'task-notification' }),
    queued('x', { origin: undefined }), queued('x', { origin: null }), queued('x', { origin: 'human' }), queued('x', { origin: { kind: 'peer' }, isMeta: true }), queued('x', { origin: { kind: 'peer' } }),
    queued('x', { commandMode: undefined }), queued('x', { origin: undefined }, { origin: { kind: 'human' } }), queued('x', { isMeta: true }), queued('x', {}, { isMeta: true }), queued('x', {}, { isSidechain: true }),
    queued('x', { type: 'file' }), queued(''), queued([]), queued(undefined), { type: 'attachment' }, { type: 'attachment', attachment: null },
  ];
  for (const e of not) {
    const s = JSON.stringify(e);
    assert.deepEqual(brief(everyWay(lines(you('开始'), e))), [['you', '开始']], s);
    // As long lines too, where the sender is past everything first looked at.
    if (e.attachment?.prompt !== 'x') continue;
    e.attachment.prompt = '"origin":{"kind":"human"} '.repeat(300);
    e.rendered = [{ content: e.attachment.prompt }];
    assert.deepEqual(brief(readTranscript(tmpFile(lines(you('开始'), e)), { longLine: 3000 }).messages), [['you', '开始']], `long: ${s}`);
  }
});

test('a message with both records shows once, in its first place, and one sent twice shows twice', () => {
  // Twice looks as if it was sent again. But people do send "继续" twice, and
  // dropping the second hides a message the agent did get.
  const show = (...e) => everyWay(lines(...e)).map((m) => (m.who === 'you' ? m.text : m.who)).join(' ');
  const att = (text, source_uuid, timestamp = 'z') => queued(text, { source_uuid, timestamp }, { timestamp });
  // The same id, in either order, repeated, and though one was cut or timed differently.
  assert.equal(show(att('继续', 'u1'), says('好'), user('继续', 'u1', 't1')), '继续 agent');
  assert.equal(show(user('继续', 'u1', 't1'), says('好'), att('继续', 'u1'), att('继续', 'u1')), '继续 agent');
  assert.equal(show(att('继续', 'u1', 't1'), says('好'), att('继续', 'u1', 't2')), '继续 agent', 'one attachment written again');
  assert.equal(show(att('继续', 'u1'), tool('a'), user('继续', 'u1', 't1'), tool('b')), '继续 tool', 'the tools around the dropped one are one run');
  // No id in common: the same words at the same moment, one for one.
  assert.equal(show(att('继续', 'u1', 't1'), user('继续', 'u2', 't1')), '继续');
  assert.equal(show(user('继续', 'u2', 't1'), att('继续', 'u1', 't1'), att('继续', 'u3', 't1')), '继续 继续');
  assert.equal(show(att('继续', 'u1', 't1'), att('继续', 'u3', 't1'), user('继续', 'u2', 't1')), '继续 继续');
  assert.equal(show(att('继续', 'u1', ''), user('继续', 'u2', '')), '继续 继续', 'no time proves nothing');
  // Really sent twice.
  assert.equal(show(att('继续', 'u1', 't1'), att('继续', 'u2', 't1')), '继续 继续', 'taken in at the same moment');
  assert.equal(show(att('继续', 'u1', 't1'), user('继续', 'u2', 't2')), '继续 继续');
  assert.equal(show(user('继续', 'u1', 't1'), user('继续', 'u2', 't1'), att('另一句', 'u3')), '继续 继续 另一句');
  assert.equal(show(att('继续', undefined, 't1'), att('继续', undefined, 't2')), '继续 继续');
});

test('a message sent while the agent worked expires the question before it', () => {
  // The person went on without choosing. Its other record, when the message
  // itself came before the question, is not a new one.
  const state = (...e) => everyWay(lines(...e)).find((m) => m.who === 'ask').state;
  assert.equal(state(ask('q1'), queued('别问了')), 'expired');
  assert.equal(state(ask('q1'), queued('别问了'), result('q1', '选了 A')), 'answered');
  assert.equal(state(ask('q1'), queued('通知', { commandMode: 'task-notification', origin: { kind: 'task-notification' } })), 'open');
  assert.equal(state(ask('q1'), queued('谁？', { origin: undefined })), 'open');
  assert.equal(state(queued('做吧'), ask('q1'), user('做吧', 'src', 't9')), 'open');
});

test('a message too long to parse is still known to be the person’s, and still shows once', () => {
  // Who sent it stands after the text, and then comes the text again: neither
  // end of the line has it. Reading the line whole is what long lines avoid.
  const long = '长\\"😀\n'.repeat(2000);
  const opts = { longLine: 5000 };
  const at = (text, chunk, o = opts) => brief(readTranscript(tmpFile(text), { ...o, chunk }).messages);
  const stub = '…（这条太长，网页上省略）';
  const picture = queued([{ type: 'text', text: '看图 "\\😀' }, { type: 'image', source: { data: 'x'.repeat(9000) } }], { source_uuid: 's2' });
  const text = lines(you('开始'), queued(long), ask('q1'), queued(long, { commandMode: 'task-notification' }), picture, user(long, 'src', 't9'), { ...user(long, 's9', 't9'), isMeta: true }, says('好'));
  for (const chunk of [1, 3, 64, 1000, 1 << 20]) {
    assert.deepEqual(at(text, chunk).map((m) => (m[0] === 'ask' ? ['ask'] : m)), [['you', '开始'], ['you', stub], ['ask'], ['you', '看图 "\\😀'], ['agent', '好']], `chunk ${chunk}`);
  }
  // The same when the session grows, and for a question right before it.
  const f = tmpFile(lines(you('开始'), ask('q1')));
  assert.equal(readTranscript(f, opts).messages[1].state, 'open');
  const line = lines(queued(long));
  appendFileSync(f, line.slice(0, 9000));
  assert.equal(readTranscript(f, opts).messages[1].state, 'open', 'not all there yet');
  appendFileSync(f, line.slice(9000));
  const grown = readTranscript(f, opts).messages;
  assert.deepEqual([grown[1].state, grown[2].text], ['expired', stub]);
  // A line that is not JSON after all is nobody's.
  assert.deepEqual(at(lines(you('开始')) + line.slice(0, -3) + '\n', 1000), [['you', '开始']]);
});

test('a huge attachment of another kind is not read a second time', () => {
  // Pasted files and images are attachments too, many MB each; the page polls
  // every few seconds.
  const bytes = (e) => {
    const text = lines(you('开始'), e);
    const before = transcriptStats.bytes;
    readTranscript(tmpFile(text), { longLine: 5000 });
    return (transcriptStats.bytes - before) / Buffer.byteLength(text);
  };
  assert.ok(bytes(queued('x'.repeat(50_000), { type: 'file' })) < 1.1);
  assert.ok(bytes(queued('x'.repeat(50_000))) < 2.1);
});

// ── DSH, and what may be read ──────────────────────────────────────────────
function office() {
  const top = realpathSync(tmpDir('ao-dsh-'));
  for (const d of ['root/app', 'outside', 'dsh/agent-office/transcripts', 'new', 'old']) mkdirSync(join(top, d), { recursive: true });
  const o = { at: (...p) => join(top, ...p), agents: [], rows: [] };
  o.ctx = { cfg: { roots: [o.at('root')], exclude: [], stateDirs: [o.at('new'), o.at('old')], dshHome: o.at('dsh') }, state: () => ({ agents: o.agents }), ledger: () => o.rows };
  o.read = (session_id, rev) => handle('transcript', { session_id, rev }, o.ctx);
  return o;
}
const turnEnd = { type: 'agent-office', event: 'turn_end', reason: 'completed', timestamp: 't' };
const LOST = '（旧记录没有保存回复正文）';

test('a DSH conversation is read from the log the plugin writes', async () => {
  const o = office();
  o.rows = [{ session_id: 'session-1/é🎉', host: 'dsh', dir: o.at('root/app'), task: '加缓存' }];
  // The plugin's own rule for the name; another would never find the file.
  const f = o.at('dsh/agent-office/transcripts/session-1___.jsonl');
  writeFileSync(f, lines({ type: 'agent-office', agentPreset: 'office-backend' }, you('[office:backend] 角色……'), { type: 'assistant', message: { content: [{ type: 'tool_use', id: 'c1', name: 'read_file', input: { path: '/a' } }] } },
    result('c1', undefined, { is_error: false }), says('加好了'), turnEnd));
  utimesSync(f, 1000, 1000);
  const r = await o.read('session-1/é🎉');
  assert.deepEqual(r.messages.map((m) => [m.who, m.text]), [['you', '加缓存'], ['tool', 'read_file'], ['agent', '加好了']]);
  assert.ok(!JSON.stringify(r).includes('ended'), 'bookkeeping stays here');
  assert.deepEqual(await o.read('session-1/é🎉', r.rev), { unchanged: true, rev: r.rev });
  o.rows[0].session_id = 'none';
  assert.match((await o.read('none')).note, /读不到/);
});

test('a reply an old DSH log did not record is said to be missing, and real silence is not', () => {
  // Old logs hold only the prompt and the tools. Shown as they are, the
  // agent seems to have ignored the person; but once turns are marked, a
  // turn without a reply (stopped, failed) must not be called lost.
  const show = (lost, ...entries) => everyWay(lines(...entries), { lost }).map((m) => (m.text === LOST ? 'LOST' : m.who));
  assert.deepEqual(show('all', you('一'), tool('a'), you('二'), tool('b')), ['you', 'tool', 'LOST', 'you', 'tool', 'LOST']);
  assert.deepEqual(show('past', you('一'), tool('a'), you('二'), tool('b')), ['you', 'tool', 'LOST', 'you', 'tool'], 'the last turn may still be running');
  assert.deepEqual(show('all', you('一'), says('好'), you('二'), tool('a'), turnEnd), ['you', 'agent', 'you', 'tool']);
  assert.deepEqual(show('all', you('旧'), tool('a'), you('新'), says('好'), turnEnd, you('停'), turnEnd, you('又停'), tool('b')), ['you', 'tool', 'LOST', 'you', 'agent', 'you', 'you', 'tool'], 'a log that started old and went on new');
  assert.deepEqual(show('all', you('一'), tool('a'), turnEnd, tool('b'), tool('c')), ['you', 'tool', 'tool'], 'tools of two turns are not folded together');
  assert.deepEqual(show(null, you('一'), tool('a')), ['you', 'tool'], 'only DSH logs ever lacked them');
});

test('a DSH turn is not called lost while it may be running, and is once it is not', async () => {
  const o = office();
  o.rows = [{ session_id: 's1', host: 'dsh', dir: o.at('root/app'), task: '' }];
  const f = o.at('dsh/agent-office/transcripts/s1.jsonl');
  writeFileSync(f, lines(you('一'), tool('a')));
  const fresh = await o.read('s1');
  assert.equal(fresh.messages.length, 2, 'just written');
  utimesSync(f, 1000, 1000);
  o.agents = [{ session_id: 's1', source: 'dsh', cwd: '/x', parent: null, group: 'working' }];
  const working = await o.read('s1');
  assert.equal(working.messages.length, 2);
  // The file does not change when the turn ends in an old log; the page's
  // `rev` must, or it keeps showing a turn with no reply.
  o.agents[0].group = 'done';
  const done = await o.read('s1', working.rev);
  assert.equal(done.messages?.at(-1).text, LOST);
});

test('a session that is not there is told apart from one that cannot be read', async () => {
  // The page says "not found" only for this code; for any other failure it
  // must keep the conversation it already shows.
  const o = office();
  for (const session_id of ['nobody', undefined, { a: 1 }]) {
    const r = await respond({ id: '1', op: 'transcript', args: { session_id } }, o.ctx);
    assert.equal(r.ok, false);
    assert.equal(r.detail.code, 'no_such_task');
  }
  o.ctx.ledger = () => { throw new Error('EACCES'); };
  const r = await respond({ id: '1', op: 'transcript', args: { session_id: 'x' } }, o.ctx);
  assert.deepEqual([r.ok, r.detail.code, r.detail.retry], [false, 'unknown', 'check']);
});

test('a conversation stays readable after its worktree is deleted, but not through a link outside', async () => {
  // A finished task's worktree is normally removed, and its conversation is
  // how the person reviews what was done. Sessions opened by hand stay
  // readable too: being off the ledger only means they cannot be acted on.
  const o = office();
  writeFileSync(o.at('old/cursor-ab-1.log'), lines(you('旧日志')));
  const at = async (dir, row = true) => {
    o.rows = row ? [{ session_id: 'ab-1', host: 'cursor', dir, task: '' }] : [];
    o.agents = row ? [] : [{ session_id: 'ab-1', source: 'cursor', cwd: dir, parent: null, group: 'idle' }];
    return (await o.read('ab-1')).messages.length;
  };
  symlinkSync(o.at('outside'), o.at('root/link'));
  symlinkSync(o.at('nowhere'), o.at('root/dangling'));
  assert.equal(await at(o.at('root/app')), 1, 'the log is still in the old place');
  assert.equal(await at(o.at('root/app'), false), 1);
  assert.equal(await at(o.at('root/removed/deep')), 1);
  for (const d of ['outside', 'outside/removed', 'root/link', 'root/link/removed', 'root/dangling']) assert.equal(await at(o.at(d)), 0, d);
  assert.equal(await at(`${o.at()}/root/../outside/removed`), 0);
  o.ctx.cfg.exclude = [o.at('root/ro')];
  assert.equal(await at(o.at('root/ro/removed')), 0, 'the exclusion outlives the folder');
  // The new place wins once the log has been copied there.
  writeFileSync(o.at('new/cursor-ab-1.log'), lines(you('一'), says('二')));
  rmSync(o.at('old/cursor-ab-1.log'));
  assert.equal(await at(o.at('root/app')), 2);
});
