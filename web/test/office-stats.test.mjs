import test from 'node:test';
import assert from 'node:assert/strict';
import { nextWord, itemTitle, summary, relabel } from '../public/office/stats.js';

test('what came next is told as who moved first, not as right or wrong', () => {
  assert.equal(nextWord({ owner: 600 }), '10 分钟后你先插手');
  assert.equal(nextWord({ agent: 30 }), '1 分钟后它自己接着动了');
  assert.equal(nextWord('nothing'), '之后没有动静');
  // A missing transcript must not read as "nothing happened".
  assert.equal(nextWord('unknown'), '读不到对话记录');
});

test('a stall and the two kinds of red ring read differently', () => {
  assert.equal(itemTitle({ kind: 'stall' }), '没进展提醒');
  assert.equal(itemTitle({ kind: 'spell', why: 'failing' }), '红圈：连续失败');
  assert.equal(itemTitle({ kind: 'spell', why: 'quiet', minutes: 12 }), '红圈：没动静，持续 12 分钟');
  assert.equal(itemTitle({ kind: 'spell', why: 'quiet' }), '红圈：没动静，还没结束');
});

test('timer alarms are counted apart from red rings', () => {
  const rows = summary({ over: 3, stalled: 2, undelivered: 1, stuck: 0 });
  const get = (t) => rows.find((r) => r[0] === t);
  assert.equal(get('提醒')[1], 6);
  assert.equal(get('卡住（红圈）')[1], 0);
  assert.equal(get('卡住（红圈）')[2], '这段时间没有');
});

test('relabelling moves one count, and counts beyond the listed items stay', () => {
  // 120 labels in the window, only 2 items listed: a click must shift by one, not recount the list.
  const r = { real: 40, fine: 30, unlabeled: 50, items: [{ id: 'a', label: null }, { id: 'b', label: 'real' }] };
  const a = relabel(r, 'a', 'fine');
  assert.deepEqual([a.real, a.fine, a.unlabeled], [40, 31, 49]);
  const b = relabel(a, 'b', 'clear');
  assert.deepEqual([b.real, b.fine, b.unlabeled], [39, 31, 50]);
  assert.equal(b.items.find((i) => i.id === 'b').label, null);
  assert.equal(r.items[0].label, null, 'the old report is left as it was, for rollback');
  assert.equal(relabel(r, 'nope', 'real'), r);
});
