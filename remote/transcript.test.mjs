import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, writeFileSync, appendFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { readTranscript, transcriptReply } from './bridge.mjs';

// The page polls a live session every few seconds and the bridge answers from
// a cache plus the appended bytes. Whatever way a session's file grew, the
// page must see exactly what a fresh read of the whole file shows: a drift
// here shows replies twice, loses them, or folds tool runs wrongly, and only
// in long-running sessions, where nobody re-opens the chat to notice.

const tmpFile = (text) => { const f = join(mkdtempSync(join(tmpdir(), 'ao-inc-')), 's.jsonl'); writeFileSync(f, text); return f; };
const fresh = (text, opts) => readTranscript(tmpFile(text), opts);

// A small deterministic PRNG so a failure reproduces.
function rng(seed) { let s = seed >>> 0; return () => ((s = (s * 1664525 + 1013904223) >>> 0) / 2 ** 32); }

function session(rand, n, longLine) {
  const lines = [];
  for (let i = 0; i < n; i++) {
    const k = rand();
    if (k < 0.25) lines.push({ type: 'user', message: { role: 'user', content: `问 ${i} 😀` } });
    else if (k < 0.5) lines.push({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: `答 ${i}：中文🎉` }] } });
    else if (k < 0.8) lines.push({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'tool_use', name: 'Bash', input: { command: `step ${i}` } }] } });
    else if (k < 0.9) lines.push({ type: 'user', message: { role: 'user', content: [{ type: 'tool_result', content: 'o'.repeat(50) }] } });
    else lines.push({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: `长 ${i} ` + 'x'.repeat(longLine + 10) }] } }); // over longLine: a stub
  }
  return lines.map((l) => JSON.stringify(l) + '\n').join('');
}

test('a session that grows in arbitrary pieces reads the same as reading it afresh', () => {
  for (let seed = 1; seed <= 25; seed++) {
    const rand = rng(seed);
    const longLine = 300;
    const limit = 3 + Math.floor(rand() * 12);
    const chunk = [7, 64, 500][seed % 3];
    const full = Buffer.from(session(rand, 40, longLine));
    const opts = { limit, chunk, longLine };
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
