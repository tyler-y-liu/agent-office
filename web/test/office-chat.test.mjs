// 办公室页面的规则（public/office/chat.js）。
// 为什么重要：
// - 操作结果：这里能停掉正在干活的 agent、给它发话。把「不知道」当成「没成」就会重做一遍——重复停、重复发、派出两个。
// - 能做什么：网页先上线、Mac 后升级；按钮多给一个，人就会点到一个 Mac 不认的操作。
// - 消息身份：超过 200 条时最旧的被挤出，靠序号认消息会让整列重建，正在看的内容被换掉、展开的工具组收起。
// - 气泡认领：发出去的话先放一个本地气泡，等记录里出现了再交给记录显示。认错了，第二次发的「继续」会被
//   上一句「继续」吞掉——人以为发了、其实页面把它藏了；认不到又悄悄删掉，人不知道这句没送到。
// 跑法：node --test test/office-chat.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { messageIds, claimLocal, baseFor, LOST_AFTER, arrived, parseHash, isV2, hasOp, kindOf, needsLook, unseen, itemsOf, boardOf, allowed, canSay, canQueue, canCancel, dockOf,
  readReply, readReceipt, readLook, retryOf, deadEnd, mustAsk, resumeStep, deliveryOf, sentBlind, doubtful, quarantine, tooOld, TOO_OLD, IN_FLIGHT, heldByQueue, argsOf, warnOf, stepsOf, sigOf, overlay, HOLD, askIndex, pickedOf, askView,
  roundOf, sameRound, NEW, boxOf, dbOf, draftOf, stampOf, begin, applyResult, applyQueued, closeOp, adopt, migrate, ROLES, PLAIN, roleZh, castOf, rolesFor, plainDown, hostOk, fitPick } from '../public/office/chat.js';

const T = Date.parse('2026-11-27T10:00:00Z');
const iso = (ms) => new Date(ms).toISOString();
const you = (text, at) => ({ who: 'you', text, at: at == null ? '' : iso(at) });

test('最旧一条被挤出后，留下的消息身份不变', () => {
  const msgs = [you('一', T), { who: 'agent', text: '好', at: iso(T + 1) }, { who: 'tool', text: 'Read', at: iso(T + 2) }, you('二', T + 3)];
  const before = messageIds(msgs);
  const after = messageIds([...msgs.slice(1), { who: 'agent', text: '完成', at: iso(T + 4) }]);
  assert.deepEqual(after.slice(0, 3), before.slice(1));
});

test('没有时间的工具组（Cursor）身份跟着前一条走，不随序号变', () => {
  const msgs = [you('a'), { who: 'tool', text: 'x' }, you('b'), { who: 'tool', text: 'y' }];
  const ids = messageIds(msgs);
  const shifted = messageIds(msgs.slice(2));
  assert.equal(shifted[1], ids[3]);
  assert.notEqual(ids[1], ids[3]);
});

test('完全相同的两条消息身份不同', () => {
  const ids = messageIds([you('继续'), you('继续')]);
  assert.notEqual(ids[0], ids[1]);
});

test('第二次发「继续」：记录里只有上一句「继续」时不能被认领（不能吞掉）', () => {
  const old = [you('继续', T - 3600e3)];
  const local = [];
  const e = { text: '继续', state: 'sent', at: T, base: baseFor(local, old, '继续') };
  local.push(e);
  assert.equal(claimLocal(local, old, T + 5000).length, 1, '记录还没出现新的一句，气泡留着');
  assert.equal(claimLocal(local, [...old, you('继续', T + 2000)], T + 6000).length, 0, '新的一句到了，交给记录');
});

test('连发两句「继续」，记录里只到了一句：只认领一个', () => {
  const old = [you('继续', T - 3600e3)];
  const local = [];
  local.push({ text: '继续', state: 'sent', at: T, base: baseFor(local, old, '继续') });
  local.push({ text: '继续', state: 'sent', at: T + 1000, base: baseFor(local, old, '继续') });
  const left = claimLocal(local, [...old, you('继续', T + 500)], T + 3000);
  assert.equal(left.length, 1);
});

test('记录超过 200 条、旧的同一句被挤出去条数对不上时，靠时间认领', () => {
  const e = { text: '继续', state: 'sent', at: T, base: 1 };
  // 旧的「继续」被挤出，新的一句到了：条数还是 1，但时间晚于发送时间
  assert.equal(claimLocal([e], [you('继续', T + 1000)], T + 3000).length, 0);
});

test('发送前的旧消息时间早于发送时间，不算这次到了', () => {
  const e = { text: '好', state: 'sent', at: T, base: 2 };
  assert.equal(claimLocal([e], [you('好', T - 60e3), you('好', T - 30e3)], T + 1000).length, 1);
});

test('等太久没在记录里看到：不悄悄删掉，改成 lost；之后又出现了照样认领', () => {
  const e = { text: '在吗', state: 'sent', at: T, base: 0 };
  const left = claimLocal([e], [], T + LOST_AFTER + 1);
  assert.equal(left.length, 1);
  assert.equal(left[0].state, 'lost');
  assert.equal(claimLocal(left, [you('在吗', T + 500)], T + LOST_AFTER + 5000).length, 0);
});

// 派活的第一条：记录里给的是一行、最多 160 格的摘要，和原文对不上。派活已经有成功回执，
// 再说「可能没送到」，人就会再派一次，开出两个 agent
const firstBubble = (text) => ({ text, state: 'sent', at: T, base: 0, first: true });
const shown = (local) => local.filter((e) => e.state !== 'seen');
const TASKS = [['短的', '跑测试', '跑测试'], ['刚好 160 格', '测'.repeat(80), '测'.repeat(80)], ['超过 160 格', '测'.repeat(81), '测'.repeat(79) + '…'], ['多行', '先看代码\n\n再改接口', '先看代码 再改接口']];

test('派活的第一条气泡：等多久都不说可能没送到；记录里第一条站主消息一出现就算到了，不比文字', () => {
  for (const [name, task, summary] of TASKS) for (const timed of [true, false]) {
    let local = [firstBubble(task)];
    for (const late of [1000, LOST_AFTER + 1, 3600e3]) {
      local = claimLocal(local, [{ who: 'tool', text: 'x' }], T + late);
      assert.deepEqual(shown(local).map((e) => e.state), ['sent'], `${name} ${late}`);
    }
    // 超过 2 分钟才出现，时间也比派活晚得多
    local = claimLocal(local, [you(summary, timed ? T + 3000e3 : null)], T + 3601e3);
    assert.equal(shown(local).length, 0, `${name} 有时间=${timed}`);
  }
});

test('派活后又发了一句和任务一样的话：各认各的，反复刷新也不会被第一条认走，第一条也不认后面的', () => {
  for (const [name, task, summary] of TASKS) for (const timed of [true, false]) for (const before of [true, false]) {
    const what = `${name} 有时间=${timed} 第一条${before ? '还没' : '已经'}出现`;
    const opening = you(summary, timed ? T + 1000 : null);
    let local = [firstBubble(task)];
    if (!before) local = claimLocal(local, [opening], T + 2000);
    const seenMsgs = before ? [] : [opening];
    // 10 秒内又发了同样的一句：第一条的时间也「对得上」
    local.push({ text: task, state: 'sent', at: T + 5000, sure: true, base: baseFor(local, seenMsgs, task) });
    for (let i = 0; i < 3; i++) {
      local = claimLocal(local, [opening], T + 6000 + i);
      assert.deepEqual(shown(local).map((e) => !!e.first), [false], what);
    }
    local = claimLocal(local, [opening, you(task, timed ? T + 6000 : null)], T + 9000);
    assert.equal(shown(local).length, 0, what);
  }
});

test('记录不完整、看不到开头：派活那条收起、不说没送到，但不占用看得见的消息，后面发的照常认领', () => {
  const task = '测'.repeat(200);
  let local = [firstBubble(task)];
  local.push({ text: '继续', state: 'sent', at: T + 5000, base: baseFor(local, [], '继续') });
  local = claimLocal(local, [you('继续', T + 6000)], T + 7000, true);
  assert.equal(shown(local).length, 0);
  assert.equal(shown(claimLocal([firstBubble(task)], [], T + LOST_AFTER * 2, true)).length, 0);
});

test('只有派活那条特殊：普通的话还是逐字比较，等久了照样提醒', () => {
  const e = { text: '第一行\n第二行', state: 'sent', at: T, base: 0 };
  const left = claimLocal([e], [you('第一行 第二行', T + 1000)], T + LOST_AFTER + 1);
  assert.deepEqual(left.map((x) => x.state), ['lost']);
  // 派活那条占着第一条消息，不影响别的话有没有送到的判断
  const local = claimLocal([firstBubble('跑测试')], [you('跑测试', T + 1000)], T + 2000);
  const base = baseFor(local, [you('跑测试', T + 1000)], '跑测试');
  assert.equal(arrived({ text: '跑测试', base, at: T + 5000 }, [you('跑测试', T + 1000)]), false, '不能拿第一条证明这一句送到了');
  assert.equal(arrived({ text: '跑测试', base, at: T + 5000 }, [you('跑测试', T + 1000), you('跑测试', T + 6000)]), true);
});

test('发送中、发送失败的气泡不参与认领', () => {
  const local = [{ text: 'x', state: 'sending', at: T, base: 0 }, { text: 'y', state: 'fail', at: T, base: 0 }];
  assert.equal(claimLocal(local, [you('x', T), you('y', T)], T + LOST_AFTER * 2).length, 2);
});

// 续聊转到副本时，副本的记录可能带着原会话的历史：里面早就有一句「继续」，按条数会被立刻认领，新的那句就看不见了
test('副本记录里带着旧的同一句话：气泡不被旧消息认领，新的到了才认领', () => {
  const e = { text: '继续', state: 'sent', at: T, base: Infinity };
  const history = [you('继续', T - 3600e3), you('继续', T - 1800e3)];
  assert.equal(claimLocal([e], history, T + 2000).length, 1);
  assert.equal(claimLocal([e], [...history, you('继续', T + 1500)], T + 4000).length, 0);
});

// ── 操作结果 ──
const ID = '11111111-1111-4111-8111-111111111111';
const AGAIN = (op) => ({ op, again: true }); // 原来的编号，参数不变
const FRESH = (op) => ({ op, again: false }); // 换新编号
const OLD = { cid: ID, capsV2: true, start: T, at: T };
const look1 = (q, rec = OLD) => readLook(q, rec, T + IN_FLIGHT);
const read = (status, body, v2 = true) => readReply({ status, body, cid: ID, v2 });

test('没有明确回执的一律算不知道：断网、超时、断线、5xx、200 但没收完整，都不能说「没成」', () => {
  const cases = [[0, null], [502, { error: '45 秒没回应', code: 'timeout' }], [502, { error: '断了', code: 'disconnected' }], [503, { error: '旧中转，没有 code' }],
    [500, {}], [502, null], [408, {}], [200, {}], [200, null], [200, { data: { op_id: 'someone-else', ok: true } }], [200, { data: {} }],
    [502, { error: '有错但没有回执', from: 'mac' }], [502, { error: 'x', detail: { ok: false, op_id: 'someone-else', retry: 'new_op' } }]];
  for (const [status, body] of cases) {
    const r = read(status, body);
    assert.equal(r.phase, 'unknown', JSON.stringify([status, body]));
    assert.equal(retryOf({ op: 'stop', cid: ID, ...r }, T), null, '不知道的时候不能重来');
  }
});

test('肯定没送到的（Mac 离线、在门口被挡下）才能直接重试，而且沿用原来的编号', () => {
  for (const [status, body] of [[503, { error: '不在线', code: 'offline' }], [400, { error: '不认识的操作' }], [401, {}]]) {
    const r = read(status, body);
    assert.equal(r.phase, 'fail');
    assert.deepEqual(retryOf({ op: 'stop', ...OLD, ...r }, T), AGAIN('stop'));
  }
});

test('重试编号严格看回执：new_op 换新编号，check 和 never 不能重来，没写 retry 也不能重来', () => {
  const go = (retry) => { const r = read(502, { error: 'x', detail: { ok: false, code: 'locked', error: 'x', retry } }); return retryOf({ op: 'stop', cid: ID, ...r }, T); };
  assert.deepEqual(go('new_op'), FRESH('stop'));
  for (const x of ['check', 'never', undefined, 'whatever']) assert.equal(go(x), null, String(x));
});

test('same_op 不是失败也不是「还在执行」：先去查，不能重来', () => {
  for (const d of [{ ok: false, code: 'op_running', retry: 'same_op' }, { ok: false, code: 'x', retry: 'same_op' }]) {
    const r = readReceipt(d);
    assert.deepEqual(r, { phase: 'unknown', why: 'same' });
    assert.equal(retryOf({ op: 'say', cid: ID, ...r }, T), null);
  }
});

test('查结果：none 用原编号重试；running、unknown、查失败都不能重来；done 按原回执', () => {
  const look = (q) => readLook({ op_id: ID, ...q }, OLD, T);
  const none = look({ state: 'none', receipt: null });
  assert.equal(none.none, true);
  assert.deepEqual(retryOf({ op: 'say', ...OLD, ...none }, T), AGAIN('say'), '晚到的第一次和这次只会执行一次');
  for (const q of [{ state: 'running' }, { state: 'unknown' }, { state: 'done', receipt: null }, { state: 'weird' }, { state: 'done', receipt: { ok: false, retry: 'same_op' } }, { state: 'done', receipt: { ok: true, op_id: 'other' } }]) {
    const r = look(q);
    assert.equal(r.phase, 'unknown', JSON.stringify(q));
    assert.equal(retryOf({ op: 'say', cid: ID, ...r }, T), null);
  }
  assert.equal(look({ state: 'done', receipt: { ok: true } }).phase, 'ok');
  assert.deepEqual(retryOf({ op: 'say', cid: ID, ...look({ state: 'done', receipt: { ok: false, code: 'busy', retry: 'new_op' } }) }, T), FRESH('say'));
  assert.equal(look1({ op_id: 'other', state: 'none' }).phase, 'unknown', '别人的查询结果不能当成没送到');
  assert.equal(look1(undefined).phase, 'unknown');
});

test('改方向停下了、只差没发：只补发那句话，绝不再停一次；没停下的才整个重来', () => {
  const rec = (final, more) => ({ op: 'redirect', cid: ID, ...readReceipt({ ok: false, code: 'wake_failed', retry: 'new_op', sent: false, final, ...more }) });
  assert.deepEqual(retryOf(rec({ run: 'stopped' }, { interrupted: true }), T), FRESH('say'));
  assert.deepEqual(retryOf(rec({ run: 'running' }), T), FRESH('redirect'));
  assert.deepEqual(stepsOf(rec({ run: 'stopped' }, { interrupted: true })).map((x) => x[0]), ['ok', 'fail']);
  assert.deepEqual(stepsOf(rec({ run: 'running' })).map((x) => x[0]), ['fail', 'skip']);
});

test('等待时不猜进度；没有一轮在跑就不写「停下成功」', () => {
  assert.deepEqual(stepsOf({ op: 'redirect', phase: 'run' }), []);
  const ok = { op: 'redirect', ...readReceipt({ ok: true, interrupted: false, final: { run: 'running' } }) };
  assert.deepEqual(stepsOf(ok), [['skip', '停下这一轮', '没有在跑的一轮'], ['ok', '发送新要求']]);
  assert.deepEqual(stepsOf({ op: 'finish', live: true, phase: 'fail', retry: 'new', receipt: { ok: false, interrupted: true, final: { run: 'stopped', archived: false } } }).map((x) => x[0]), ['ok', 'fail']);
});

test('停下后还在跑的进程、Mac 说不准的事都要显示，不能只写「已停止」', () => {
  assert.equal(warnOf({ final: { leftover: [{ pid: 1, command: 'node' }], note: '不能确认没有残留命令' } }), '还有进程没停：node。不能确认没有残留命令。');
  assert.equal(warnOf({ final: { leftover: [], note: null } }), '');
  assert.equal(warnOf(null), '');
});

test('结果未知的那句：记录里条数变多、时间也对得上，才算送到；旧的同一句不算', () => {
  const rec = { text: '继续', base: 1, at: T };
  assert.equal(arrived(rec, [you('继续', T - 3600e3)]), false);
  assert.equal(arrived(rec, [you('继续', T - 3600e3), you('继续', T + 1000)]), true);
  assert.equal(arrived(rec, [you('继续', T - 3600e3), you('继续', T - 1800e3)]), false);
  assert.equal(arrived({ ...rec, base: null }, [you('继续', T + 1000)]), false, '发之前没读到过记录就不下结论');
  assert.equal(arrived({ ...rec, base: 0 }, [you('继续')]), false, '记录不带时间就不下结论');
});

// ── 送没送到只看 sent，能不能重来只看 retry ──
test('sent 决定怎么写：false 没有送到，true 已送到，null 或没有这个字段就是不确定，不从错误码和文字猜', () => {
  const d = (r) => deliveryOf({ op: 'say', ...readReceipt({ ok: false, error: '没有发送', ...r }) });
  for (const code of ['busy', 'stop_timeout', 'wake_failed', 'copy_stopped', 'raced', 'constructor', '__proto__']) for (const retry of ['new_op', 'check', 'never']) {
    assert.equal(d({ code, retry, sent: false }), 'no');
    assert.equal(d({ code, retry, sent: true }), 'yes');
    assert.equal(d({ code, retry, sent: null }), 'unsure');
    assert.equal(d({ code, retry }), 'unsure', '旧回执没有 sent，不能比以前更肯定');
  }
  for (const code of ['queue_full', 'stale', 'cancelled', 'resumes_agents']) {
    assert.equal(d({ code, retry: 'new_op' }), 'no', '这几种结果本身就是没送');
    assert.equal(d({ code, retry: 'new_op', sent: null }), 'unsure', '明说了不确定就听它的');
  }
  assert.equal(deliveryOf({ phase: 'unknown' }), 'unsure');
});

test('矛盾的回执按不能重来办：sent 是 true 或 null（或认不出的值）时 new_op 当 check，sent=true 时 same_op 也当 check；没有 sent 的旧回执照旧', () => {
  const got = (retry, more) => readReceipt({ ok: false, code: 'stop_timeout', error: 'x', retry, ...more });
  const go = (retry, more) => retryOf({ op: 'say', ...OLD, ...got(retry, more) }, T);
  for (const sent of [true, null, 'false', 0]) { assert.equal(go('new_op', { sent }), null, String(sent)); assert.equal(got('new_op', { sent }).retry, 'check'); }
  assert.deepEqual(go('new_op', { sent: false }), FRESH('say'));
  assert.deepEqual(go('new_op', {}), FRESH('say'));
  assert.equal(got('same_op', { sent: true }).phase, 'fail');
  assert.equal(got('same_op', { sent: true, code: 'op_running' }).retry, 'check');
  for (const sent of [false, null]) assert.equal(got('same_op', { sent }).why, 'same', '先去查');
  for (const retry of ['check', 'never', undefined]) for (const sent of [false, true, null]) assert.equal(go(retry, { sent }), null, 'sent=false 也不代表可以重发');
  assert.equal(resumeStep({ op: 'say', ...readReceipt({ ok: false, code: 'resumes_agents', retry: 'new_op', sent: null }) }), '', '【仍然发送】也不能给');
});

test('查询到的回执同样看 sent：包括执行到一半崩溃的 unknown；别人的回执不看', () => {
  const look = (q) => ({ op: 'say', ...readLook({ op_id: ID, ...q }, OLD, T) });
  assert.equal(deliveryOf(look({ state: 'done', receipt: { ok: false, code: 'stop_timeout', retry: 'check', sent: false } })), 'no');
  const crashed = look({ state: 'unknown', receipt: { ok: false, code: 'unknown', retry: 'check', sent: false } });
  assert.equal(crashed.phase, 'unknown');
  assert.equal(deliveryOf(crashed), 'no');
  assert.equal(retryOf(crashed, T), null);
  assert.equal(deliveryOf(look({ state: 'unknown', receipt: { op_id: 'other', sent: false } })), 'unsure');
  assert.equal(deliveryOf(look({ state: 'unknown', receipt: null })), 'unsure');
});

test('回执 ok 却明说没送出或不确定：不能显示成已送到；排队的 sent=false 是正常的', () => {
  for (const sent of [false, null]) {
    const r = readReceipt({ ok: true, sent });
    assert.equal(r.phase, 'fail');
    assert.equal(retryOf({ op: 'say', cid: ID, ...r }, T), null);
  }
  assert.equal(readReceipt({ ok: true, sent: true }).phase, 'ok');
  assert.equal(readReceipt({ ok: true }).phase, 'ok', '停止、归档和旧回执没有这个字段');
  assert.equal(readReceipt({ ok: true, queued: true, sent: false, blocked_by: 'busy' }).phase, 'queued');
});

test('改方向的「发送新要求」这一步也只看 sent，不从「已停下」「可以重试」推出没送到', () => {
  const second = (sent, retry = 'new_op') => stepsOf({ op: 'redirect', ...readReceipt({ ok: false, code: 'wake_failed', retry, sent, interrupted: true, final: { run: 'stopped' } }) })[1][0];
  assert.equal(second(false), 'fail');
  assert.equal(second(false, 'check'), 'fail');
  assert.equal(second(true, 'check'), 'ok');
  for (const sent of [null, undefined]) assert.equal(second(sent), 'unknown');
});

// ── Mac 升级前发出的请求 ──
const NOW2 = { caps: { v: 2, ops: ['op'] } };
test('没有 caps.v=2 时发的，升级后查到 none 也不是「没有送到」：旧 bridge 没记过启动，重发可能做两遍', () => {
  const none = { op_id: ID, state: 'none', receipt: null };
  for (const capsV2 of [false, undefined, null, 'true', 1]) {
    for (const op of ['say', 'redirect', 'stop', 'finish', 'dispatch']) {
      const r = { op, cid: ID, ...look1(none, { ...OLD, capsV2 }) };
      assert.equal(r.phase, 'unknown'); assert.equal(r.look, 'blind'); assert.ok(!r.none);
      assert.equal(retryOf(r, T), null);
      assert.equal(deliveryOf(r), 'unsure');
    }
  }
  assert.equal(look1(none).none, true, '有 caps.v=2 时发的照 A1');
  assert.equal(look1({ op_id: ID, state: 'done', receipt: { ok: true } }, { ...OLD, capsV2: false }).phase, 'ok', '有明确回执就听回执的');
  assert.equal(look1({ op_id: ID, state: 'running' }, { ...OLD, capsV2: false }).look, 'running');
});

test('升级前没回执、还留着原编号等重来的，升级后也改成不确定；有明确回执的照回执', () => {
  for (const capsV2 of [false, undefined]) {
    const rec = { ...OLD, phase: 'fail', retry: 'same', none: true, capsV2 };
    assert.equal(doubtful(rec, NOW2, T), true, String(capsV2));
    assert.equal(doubtful(rec, { agents: [] }, T), false, '还没升级，旧功能照旧');
    assert.equal(doubtful({ ...rec, receipt: { ok: false } }, NOW2, T), false);
    const q = quarantine(rec, NOW2, T);
    assert.equal(q.phase, 'unknown'); assert.equal(retryOf(q, T), null);
  }
  assert.equal(doubtful({ ...OLD, phase: 'fail', retry: 'same' }, NOW2, T), false);
  assert.equal(sentBlind({ capsV2: true }, NOW2), false);
  assert.equal(sentBlind({}, NOW2), true);
  assert.equal(sentBlind({}, null), false);
});

// ── 太久以前的、还在路上的 ──
test('超过 7 天、没有时间、时间在未来：查到 none 也不确定，什么都不能重来（Mac 的日志会清理）', () => {
  const none = { op_id: ID, state: 'none' };
  for (const start of [T - TOO_OLD - 1, undefined, null, NaN, 'x', T + IN_FLIGHT + 1]) for (const op of ['say', 'redirect', 'stop', 'finish', 'unarchive', 'cancel', 'dispatch']) {
    const rec = { ...OLD, op, start };
    const got = { ...rec, ...look1(none, rec) };
    assert.equal(got.look, 'blind', `${op} ${start}`);
    assert.equal(retryOf(got, T), null);
    // 当时查到没送到、一直没点的，放过 7 天也不能再重来
    const kept = { ...rec, phase: 'fail', retry: 'same', none: true };
    assert.equal(tooOld(kept, T), true); assert.equal(retryOf(kept, T), null);
    assert.equal(quarantine(kept, NOW2, T).phase, 'unknown');
  }
  assert.equal(look1(none, { ...OLD, start: T + IN_FLIGHT - TOO_OLD }).none, true, '刚好 7 天还算数');
});

test('没收到回应的请求可能还在路上：这时查到 none 先不下结论，等过了最长等待时间再说', () => {
  const none = { op_id: ID, state: 'none' };
  for (const why of ['net', 'reload']) {
    const rec = { ...OLD, why };
    assert.deepEqual(readLook(none, rec, T + 1000), { phase: 'unknown', look: 'early' });
    assert.equal(readLook(none, rec, T + IN_FLIGHT).none, true);
  }
  assert.equal(readLook(none, { ...OLD, why: 'disconnected' }, T + 1000).none, true, '中转已经答复过，请求不会再晚到');
});

test('id 在 Mac 上已经超过 20 天：op 或重试返回 unknown，按不确定，不能重来', () => {
  const r = read(502, { error: 'x', detail: { ok: false, op_id: ID, code: 'unknown', retry: 'check', sent: null } });
  assert.equal(r.phase, 'unknown'); assert.equal(deliveryOf({ op: 'say', ...r }), 'unsure'); assert.equal(retryOf(r, T), null);
});

// ── 旧 bridge 只有一句话的错误 ──
test('旧 bridge 启动 CLI 之前的拒绝，一字不差才算没送到；其他错误都可能已经做了，不能重发', () => {
  const old = (error) => read(502, { error, from: 'mac' }, false);
  for (const e of ['不认识的宿主：foo', '不认识的角色：boss', '这个目录不在可派活的仓库里', '任务是空的', '任务太长（最多 8000 字）', '办公室里没有这个会话（可能已经结束）',
    '这个会话不在可派活的仓库里，网页上只能看，不能接着聊', '它还在干这一轮，等它做完或卡住提醒你之后再说', 'dsh 的会话不能从网页续聊，请在它自己的 app 里回复', '消息是空的', '消息太长（最多 8000 字）', '不认识的操作：stop']) {
    assert.equal(old(e).phase, 'fail', e);
    assert.equal(old(e + '，已经开工').phase, 'unknown', '多一个字都不算');
  }
  for (const e of ['后台会话 abc12345 已经开工，但没找到记录，别重派', '已经开工', '别重派', '续聊失败', '没有回执', '它还在干这一轮', 'Error: timeout', '', undefined, null]) {
    const r = old(e);
    assert.equal(r.phase, 'unknown', String(e));
    for (const op of ['say', 'dispatch']) { assert.equal(deliveryOf({ op, ...r }), 'unsure'); assert.equal(retryOf({ op, ...OLD, ...r }, T), null); }
  }
  assert.equal(read(502, { error: '任务是空的', code: 'disconnected' }, false).phase, 'unknown', '不是 Mac 说的不算');
});

// ── 续聊会带起旧子代理 ──
test('allow_resume 只在人点了【仍然发送】时出现，其他时候整个字段都没有（传 false 会被拒）；排队的绝不带', () => {
  const base = { sid: 's', cid: ID, text: '好' };
  assert.deepEqual(argsOf({ ...base, op: 'say' }), { session_id: 's', client_id: ID, text: '好' });
  for (const resume of [false, undefined, 'true', 1]) assert.ok(!('allow_resume' in argsOf({ ...base, op: 'redirect', resume })), String(resume));
  assert.equal(argsOf({ ...base, op: 'say', resume: true }).allow_resume, true);
  assert.equal(argsOf({ ...base, op: 'redirect', resume: true }).allow_resume, true);
  const q = argsOf({ ...base, op: 'say', queue: true, resume: true });
  assert.equal(q.queue, true); assert.ok(!('allow_resume' in q));
  assert.ok(!('queue' in argsOf({ ...base, op: 'say', queue: false })));
  for (const op of ['stop', 'finish', 'unarchive', 'cancel']) assert.ok(!('allow_resume' in argsOf({ ...base, op, resume: true })), op);
});

test('发之前就知道会带起子代理：要先问', () => {
  assert.equal(mustAsk({ t: { resumes_agents: true } }), true);
  for (const item of [{ t: { resumes_agents: false } }, { t: {} }, { t: null }, null, undefined]) assert.equal(mustAsk(item), false);
});

test('被拒的 resumes_agents：换新编号重来，详情留着给人看；排队的也一样，算没送达', () => {
  const d = { ok: false, code: 'resumes_agents', error: '会恢复', retry: 'new_op', final: { run: 'idle', note: '可能重复执行命令' } };
  const r = read(502, { error: '会恢复', detail: d, from: 'mac' });
  assert.equal(r.code, 'resumes_agents');
  assert.equal(warnOf(r.receipt), '可能重复执行命令。');
  assert.deepEqual(retryOf({ op: 'say', ...OLD, ...r }, T), FRESH('say'));
  const q = look1({ op_id: ID, state: 'done', receipt: { ...d, queued: false, final: null } });
  assert.equal(q.phase, 'fail'); assert.equal(q.code, 'resumes_agents');
});

test('收到 resumes_agents：没排上过的当面问（哪怕请求里带了 queue）；真排过队的只把字还回去，不弹也不发', () => {
  const fail = { phase: 'fail', code: 'resumes_agents', retry: 'new' };
  for (const retry of ['check', 'none']) assert.equal(resumeStep({ ...fail, retry }), '', '回执没说能换新编号重来，就没有【仍然发送】');
  assert.equal(resumeStep(fail), 'ask');
  assert.equal(resumeStep({ ...fail, queue: true }), 'ask', '带 queue 被直接拒绝：人就在页面前');
  assert.equal(resumeStep({ ...fail, queue: true, queued: true }), 'returned', '排了几个小时后没送成：人不在');
  assert.equal(resumeStep({ phase: 'fail', code: 'busy' }), '');
  assert.equal(resumeStep({ phase: 'unknown', code: 'resumes_agents' }), '');
});

test('子代理没在跑但可能恢复（can 有 say、没有 queue）：普通输入框、发之前要问，不给排队', () => {
  const s = st([task({ group: 'waiting', run: 'idle', wait: 'reply', resumes_agents: true, can: ['say', 'redirect'] })]);
  assert.equal(dockOf({ online: true, item: only(s), state: s }), 'say');
  assert.equal(canQueue(s, only(s)), false);
  assert.equal(mustAsk(only(s)), true);
});

// ── 排队 ──
test('排上队不是送到；查到 cancelled、stale 是没送达，绝不能显示成已送达', () => {
  assert.equal(read(200, { data: { ok: true, queued: true, blocked_by: 'busy', other: null, op_id: ID } }).phase, 'queued');
  const other = { task: 3, session_id: 'x', title: 't' };
  const q = look1({ op_id: ID, state: 'queued', blocked_by: 'sibling_busy', other });
  assert.equal(q.phase, 'queued'); assert.equal(q.receipt.blocked_by, 'sibling_busy'); assert.deepEqual(q.receipt.other, other);
  for (const code of ['cancelled', 'stale']) {
    const r = look1({ op_id: ID, state: 'done', receipt: { ok: false, queued: false, code, retry: 'new_op', error: '没有送达' } });
    assert.equal(r.phase, 'fail'); assert.equal(r.code, code);
  }
  assert.equal(look1({ op_id: ID, state: 'done', receipt: { ok: true, queued: false } }).phase, 'ok');
});

test('已有一句在排队：新的「说」不发（会被拒成 queue_full），改方向不受影响', () => {
  assert.equal(heldByQueue({ op_id: ID }, 'say'), true);
  assert.equal(heldByQueue(null, 'say'), false);
  assert.equal(heldByQueue({ op_id: ID }, 'redirect'), false);
});

test('排过很久才送到的气泡：从送达时开始算「没看到」，不能一送到就说可能没送到', () => {
  const e = { text: '好', state: 'sent', at: T - 3600e3, sentAt: T, base: 0 };
  assert.equal(claimLocal([e], [], T + 1000)[0].state, 'sent');
  assert.equal(claimLocal([e], [], T + LOST_AFTER + 1)[0].state, 'lost');
});

// ── 能做什么 ──
const OPS = ['say', 'stop', 'redirect', 'finish', 'unarchive', 'op', 'queue', 'cancel', 'allow_resume'];
const task = (o = {}) => ({ task: 17, session_id: 'a', host: 'claude', role: 'backend', dir: '/w/x', title: '任务', at: 1, turn: 1, group: 'working', run: 'running', outcome: null, since: 5, text: '',
  wait: null, ask: null, background: false, archived: false, copy_of: null, lineage: [], queued: null, can: ['stop', 'redirect', 'finish'], ...o });
const st = (tasks, o = {}) => ({ agents: [], recent: [], tasks, caps: { v: 2, ops: OPS }, ...o });
const only = (s, id = 'a') => itemsOf(s).find((i) => i.session_id === id);

test('缺 caps 或 tasks：整个按旧规则走，没有任何新按钮，派活、看对话、续聊照旧', () => {
  const agents = [{ session_id: 'a', source: 'claude-code', group: 'waiting', since: 1 }, { session_id: 'w', source: 'claude-code', group: 'working', since: 1 }, { session_id: 'd', source: 'dsh', group: 'idle', since: 1 }];
  const recent = [{ session_id: 'old', host: 'cursor', dir: '/w', role: 'qa', task: '旧活' }];
  const t = [task({ session_id: 'a', can: OPS }), task({ session_id: 'w', can: OPS })];
  for (const s of [{ agents, recent }, { agents, recent, tasks: t }, { agents, recent, caps: { v: 2, ops: OPS } }, { agents, recent, tasks: t, caps: { v: 1, ops: OPS } }, { agents, recent, tasks: t, caps: { v: 2 } }]) {
    assert.equal(isV2(s), false);
    const items = itemsOf(s);
    assert.deepEqual(items.map((i) => i.session_id), ['a', 'w', 'd', 'old']);
    for (const i of items) for (const op of ['stop', 'redirect', 'finish', 'unarchive', 'cancel']) assert.equal(allowed(s, i, op), false);
    for (const i of items) assert.equal(canQueue(s, i), false);
    assert.deepEqual(items.map((i) => canSay(s, i)), [true, false, false, true], '旧规则：Claude / Cursor 能续聊，在跑的和 DSH 不能');
  }
});

test('按钮要 caps、can、会话状态三样都满足', () => {
  const s = st([task()]);
  assert.equal(allowed(s, only(s), 'stop'), true);
  assert.equal(allowed(st([task()], { caps: { v: 2, ops: ['say'] } }), only(s), 'stop'), false, 'caps 没有');
  const no = st([task({ can: [] })]); assert.equal(allowed(no, only(no), 'stop'), false, 'can 没有');
  const idle = st([task({ group: 'idle', run: 'idle', can: OPS })]); assert.equal(allowed(idle, only(idle), 'stop'), false, '没在跑');
  assert.equal(allowed(idle, only(idle), 'unarchive'), false, '没归档');
  const arch = st([task({ archived: true, can: OPS })]); assert.equal(allowed(arch, only(arch), 'finish'), false);
  assert.equal(allowed(arch, only(arch), 'unarchive'), true);
  assert.equal(allowed(s, undefined, 'stop'), false, '快照里没有的会话没有按钮');
  assert.equal(allowed(s, { kind: 'working', t: null }, 'stop'), false, '手动打开的会话没有按钮');
});

test('能不能说话只看 can，不看是哪个宿主', () => {
  const s = st([task({ host: 'dsh', group: 'idle', run: 'idle', can: ['say'] }), task({ session_id: 'b', task: 18, host: 'claude', group: 'idle', run: 'idle', can: [] })]);
  assert.equal(canSay(s, only(s)), true);
  assert.equal(canSay(s, only(s, 'b')), false);
});

test('排队输入框：不能说、caps 和 can 都有 queue 才给；已有排队、已归档、刚操作完还没更新都不给', () => {
  const q = (o, c) => { const s = st([task({ can: ['queue', 'stop'], ...o })], c); return canQueue(s, only(s)); };
  assert.equal(q({}), true);
  assert.equal(q({ group: 'waiting', run: 'idle', wait: 'reply', background: true }), true, '子代理还在跑时也能排队回答');
  assert.equal(q({}, { caps: { v: 2, ops: ['say', 'stop'] } }), false);
  assert.equal(q({ can: ['stop'] }), false);
  assert.equal(q({ group: 'idle', run: 'idle', can: ['say', 'queue'] }), false, '能直接说就直接说');
  assert.equal(q({ queued: { op_id: ID } }), false);
  assert.equal(q({ archived: true }), false);
  const s = st([task({ can: ['queue'] })]); assert.equal(canQueue(s, { ...only(s), fresh: true }), false, '刚停下时 can 还是旧的');
});

test('取消：自己刚排上的凭回执里的编号马上能取消，不用等快照；别处排的要后端给 can', () => {
  const s = st([task({ can: ['stop'] })]);
  assert.equal(canCancel(s, { op_id: ID, own: {} }, only(s)), true);
  assert.equal(canCancel(s, { op_id: ID }, only(s)), false);
  const c = st([task({ can: ['cancel'] })]); assert.equal(canCancel(c, { op_id: ID }, only(c)), true);
  assert.equal(canCancel({ ...s, caps: { v: 2, ops: ['queue'] } }, { op_id: ID, own: {} }, only(s)), false);
  assert.equal(canCancel(s, null, only(s)), false);
});

test('底部显示什么的先后：找不到 > 离线 > 操作 > 已归档 > 排队 > 会话状态', () => {
  const s = st([task({ archived: true })]);
  const all = { missing: true, loaded: true, online: false, rec: { phase: 'unknown' }, queue: { op_id: ID }, item: only(s), state: s };
  assert.equal(dockOf(all), 'missing');
  assert.equal(dockOf({ ...all, missing: false }), 'offline');
  assert.equal(dockOf({ ...all, missing: false, online: true }), 'op');
  assert.equal(dockOf({ ...all, missing: false, online: true, rec: null }), 'archived');
  const live = st([task()]);
  assert.equal(dockOf({ ...all, missing: false, online: true, rec: null, item: only(live), state: live }), 'queued');
  assert.equal(dockOf({ online: true, item: only(live), state: live }), 'run');
  assert.equal(dockOf({ online: true, item: undefined, state: live }), 'gone', '快照里没有：对话能读，没有按钮');
  assert.equal(dockOf({ online: true, loaded: false }), 'loading');
});

test('状态：文字问题和选择题分开；进程没了不算在跑；不知道结果不写做完', () => {
  assert.equal(kindOf(task({ group: 'waiting', run: 'idle', wait: 'reply' })), 'wait');
  assert.equal(kindOf(task({ group: 'waiting', run: 'waiting', wait: 'prompt' })), 'native');
  assert.equal(kindOf(task({ group: 'waiting', run: 'idle', wait: 'reply', background: true })), 'wait', '子代理还在跑，问题照样显示');
  assert.equal(kindOf(task({ run: 'exited', outcome: 'failed' })), 'crashed');
  assert.equal(kindOf(task({ run: 'stopped', outcome: 'stopped' })), 'stopped');
  assert.equal(kindOf(task({ group: 'idle', run: 'idle' })), 'idle');
  assert.equal(kindOf(task({ archived: true, outcome: 'done' })), 'archived');
});

test('等你回答的会话空闲后自己退出（exited，或 blocked 没有进程时的 unknown）：还是等你回答、能回复，不是异常退出', () => {
  for (const run of ['exited', 'unknown', 'idle']) for (const outcome of [null, 'done', 'failed']) {
    const s = st([task({ group: 'waiting', run, wait: 'reply', outcome, text: '问：选哪个？', can: ['say', 'redirect', 'finish'] })]);
    assert.equal(only(s).kind, 'wait', `${run} ${outcome}`);
    assert.equal(dockOf({ online: true, item: only(s), state: s }), 'say');
    assert.equal(boardOf(itemsOf(s)).need[0].kind, 'wait');
  }
  assert.equal(kindOf(task({ group: 'waiting', run: 'exited', wait: 'prompt', ask: { id: '1', questions: [] } })), 'native', '没答的选择题退出后还是选择题');
  assert.equal(kindOf(task({ group: 'waiting', run: 'exited', wait: null, ask: { id: '1', questions: [] } })), 'native');
  assert.equal(kindOf(task({ group: 'working', run: 'exited', outcome: 'failed' })), 'crashed', '真的干到一半断了还是异常退出');
});

test('「需要你处理」没有题目：按文字回答显示，不当选择题，也不把更早的问题翻出来', () => {
  const t = task({ group: 'waiting', run: 'unknown', wait: 'prompt', text: '需要你处理：没有权限' });
  assert.equal(needsLook(t), true);
  assert.equal(kindOf(t), 'wait');
  assert.equal(kindOf(task({ ...t, run: 'exited' })), 'wait');
  assert.equal(kindOf(task({ group: 'waiting', wait: 'prompt', text: '需要你处理', ask: { id: '1', questions: [] } })), 'native', '真有题目就还是选择题');
  const msgs = [{ who: 'you', text: 'x' }, { who: 'agent', text: '问：选哪个？' }, { who: 'tool' }, { who: 'agent', text: '没有权限' }];
  assert.equal(askIndex(msgs, true), 3);
});

test('问题后面又有子代理的步骤：标的还是那条问题；上一轮答过的不算', () => {
  assert.equal(askIndex([{ who: 'agent', text: '先说明。\n\n问：选哪个？' }, { who: 'tool' }]), 0);
  assert.equal(askIndex([{ who: 'agent', text: '问：选哪个？' }, { who: 'you', text: '1' }, { who: 'tool' }]), -1);
  assert.equal(askIndex([{ who: 'agent', text: '要删吗？' }]), 0);
  assert.equal(askIndex([]), -1);
});

// ── 归组 ──
test('归档后续聊会从「已归档」回到主列表：始终是同一个会话', () => {
  const at = (o) => boardOf(itemsOf(st([task(o)])));
  assert.deepEqual(at({ archived: true, outcome: 'done' }).archived.map((i) => i.session_id), ['a']);
  const back2 = at({ archived: false, turn: 2 });
  assert.equal(back2.archived.length, 0);
  assert.deepEqual(back2.working.map((i) => i.session_id), ['a']);
});

test('副本不占主列表，收在源头下面；源头找不到、已归档、来源不明的单独列出来，不能消失', () => {
  const t = (id, n, o = {}) => task({ session_id: id, task: n, group: 'idle', run: 'idle', can: [], ...o });
  const b = boardOf(itemsOf(st([t('src', 1), t('c1', 2, { copy_of: 1 }), t('c2', 3, { copy_of: 2 }), t('lost', 4, { copy_of: 99 }), t('old', 5, { archived: true }), t('c5', 6, { copy_of: 5 }), t('loopA', 7, { copy_of: 8 }), t('loopB', 8, { copy_of: 7 })])));
  assert.deepEqual(b.idle.map((i) => i.session_id).sort(), ['c5', 'loopA', 'loopB', 'lost', 'src']);
  assert.deepEqual(b.copies.get('src').map((i) => i.session_id).sort(), ['c1', 'c2'], '副本的副本也收在最早的源头下面');
});

test('编号 0 是没有编号，copy_of 0 是来源不明：两个 0 不能配成「原会话和副本」', () => {
  const t = (id, o) => task({ session_id: id, task: 0, group: 'idle', run: 'idle', ...o });
  const b = boardOf(itemsOf(st([t('plain', {}), t('copy', { copy_of: 0 })])));
  assert.deepEqual(b.idle.map((i) => i.session_id).sort(), ['copy', 'plain']);
  assert.equal(b.copies.size, 0);
});

test('「需要你处理」按 卡住、异常、文字问题、选择题、做完 排；已停止单独一组，不算待处理', () => {
  const mk = (id, o) => task({ session_id: id, task: id.length + 30, run: 'idle', ...o });
  const b = boardOf(itemsOf(st([mk('done', { group: 'done' }), mk('native', { group: 'waiting', wait: 'prompt' }), mk('ask', { group: 'waiting', wait: 'reply' }), mk('crashed', { group: 'idle', run: 'exited', outcome: 'failed' }), mk('stuck1', { group: 'stuck' }), mk('stopped', { group: 'idle', run: 'stopped', outcome: 'stopped' })])));
  assert.deepEqual(b.need.map((i) => i.kind), ['stuck', 'crashed', 'wait', 'native', 'done']);
  assert.equal(b.needAll, 5);
  assert.deepEqual(b.stopped.map((i) => i.session_id), ['stopped']);
});

test('tasks 和 agents 合成一份：任务为准，派出去的不会列两遍，手动打开的照样在', () => {
  const s = st([task({ title: '任务名' })], { agents: [{ session_id: 'a', source: 'claude-code', group: 'idle', task: '旧名', parent: 'x' }, { session_id: 'm', source: 'claude-code', group: 'waiting' }, { session_id: 'k', group: 'working', parent: 'a' }], recent: [{ session_id: 'r' }] });
  const items = itemsOf(s);
  assert.deepEqual(items.map((i) => i.session_id), ['a', 'm', 'k']);
  assert.equal(items[0].task, '任务名'); assert.equal(items[0].kind, 'working'); assert.equal(items[0].parent, null);
  assert.deepEqual(boardOf(items).top.map((i) => i.session_id), ['a', 'm']);
});

test('刚停下、快照还是旧的：先按回执显示，但按钮仍听后端；快照一变就听快照的，不会一直盖着', () => {
  const s = st([task()]);
  const item = only(s);
  const rec = { op: 'stop', phase: 'ok', sig: sigOf(item), doneAt: T, receipt: { ok: true, interrupted: true, final: { run: 'stopped', checked_at: 9 } } };
  const o = overlay(item, rec, T + 1000);
  assert.equal(o.kind, 'stopped');
  assert.equal(allowed(s, o, 'stop'), false);
  assert.equal(canSay(s, o), false, 'can 里还没有 say');
  assert.equal(overlay(item, rec, T + HOLD + 1).kind, 'working');
  const next = { ...item, since: 99 };
  assert.equal(overlay(next, rec, T + 1000), next);
  const done = overlay(item, { ...rec, receipt: { ok: true, interrupted: false, final: { run: 'idle' } } }, T);
  assert.notEqual(done.kind, 'stopped', '没有打断任何一轮，不能写「已停止」');
});

// ── 链接 ──
test('推送链接：DSH 的 id 不是 UUID、会编码；坏掉的编码也打开会话页，由 Mac 说找不到', () => {
  const id = 'session-a/b?c#1';
  assert.deepEqual(parseHash('#/c/' + encodeURIComponent(id)), { view: 'chat', id });
  assert.deepEqual(parseHash('#/c/%E0%A4%A'), { view: 'chat', id: '%E0%A4%A' });
  assert.equal(parseHash('').view, 'list');
  assert.deepEqual(parseHash('#/new?dir=%2Fw%2Fx'), { view: 'new', dir: '/w/x' });
  assert.deepEqual(parseHash('#/stats'), { view: 'stats' });
  assert.equal(parseHash('#/statsx').view, 'list');
});

// ── 选择题 ──
// 假的 h：记下标签、属性和文字。题目里的 HTML 只要还是一个完整的字符串子节点，真的 h（textContent）就只会显示成文字
const fakeH = (tag, attrs, ...kids) => ({ tag, attrs, kids: kids.flat().filter((k) => k != null && k !== false) });
const walk = (n, out = { tags: new Set(), texts: [], attrs: [] }) => {
  if (typeof n === 'string') { out.texts.push(n); return out; }
  out.tags.add(n.tag); out.attrs.push(...Object.entries(n.attrs));
  n.kids.forEach((k) => walk(k, out));
  return out;
};
const EVIL = '<img src=x onerror=alert(1)>';

test('题目、选项、说明、答案都来自 agent：只当文字，不变成标签，也进不了属性', () => {
  const questions = [{ header: EVIL, question: EVIL, multi: false, options: [{ label: EVIL, description: EVIL, preview: '不该出现' }] }];
  for (const m of [{ questions, state: 'open' }, { questions, state: 'answered', answer: EVIL }, { questions, state: 'answered', answer: `"${EVIL}"="${EVIL}x"` }, { questions: [], text: EVIL, state: 'expired' }]) {
    const out = walk(askView(m, fakeH, (id) => fakeH('svg', { id }), true));
    for (const t of out.tags) assert.ok(['section', 'header', 'span', 'p', 'h4', 'ol', 'li', 'i', 'small', 'footer', 'svg'].includes(t), t);
    assert.ok(out.texts.some((t) => t.includes(EVIL)), '原文还在');
    assert.ok(!JSON.stringify(out.attrs).includes('onerror'));
    assert.ok(!out.texts.join('').includes('不该出现'), '不显示预览');
  }
});

test('选择题的答案：对得上选项才打勾，自己写的显示原文；有一题读不出来就给全部原文', () => {
  const qs = [{ question: '用哪个？', multi: false, options: [{ label: 'A' }, { label: 'B, C' }] }, { question: '迁哪些？', multi: true, options: [{ label: '新' }, { label: '旧' }] }];
  assert.deepEqual(pickedOf(qs, 'x: "用哪个？"="B, C", "迁哪些？"="新, 旧". done'), [{ labels: ['B, C'] }, { labels: ['新', '旧'] }]);
  assert.deepEqual(pickedOf(qs, '"用哪个？"="我自己写", "迁哪些？"="新, 别的"'), [{ text: '我自己写' }, { text: '新, 别的' }]);
  assert.deepEqual(pickedOf(qs, '看不懂的格式'), [null, null]);
  const texts = walk(askView({ questions: qs, state: 'answered', answer: '看不懂的格式' }, fakeH, () => null, false)).texts.join('');
  assert.ok(texts.includes('看不懂的格式') && !texts.includes('✓'));
});

test('会话继续跑不等于已回答：只有 answered 才写已回答；open 但快照没在等就写还没读到', () => {
  const qs = [{ question: 'q', options: [{ label: 'A' }] }];
  const say = (m, waiting) => walk(askView({ questions: qs, ...m }, fakeH, () => null, waiting)).texts.join('|');
  assert.match(say({ state: 'expired' }), /没有回答，已经失效/);
  assert.doesNotMatch(say({ state: 'expired', answer: '"q"="A"' }), /已在 Mac 上回答|✓/);
  assert.match(say({ state: 'open' }, false), /还没读到答案/);
  assert.match(say({ state: 'open' }, true), /网页上只能看/);
});

test('选择题答完后内容变了，身份不变：原地更新，不会多出一道题', () => {
  const ask = { who: 'ask', id: 'toolu_1', text: '题', state: 'open', at: '' };
  assert.deepEqual(messageIds([ask]), messageIds([{ ...ask, state: 'answered', text: '题（已答）' }]));
});

// ── 存在浏览器里的东西：多个标签页共用一份 localStorage ──
// 为什么重要：编号没存好就发、草稿没清、别的标签页把旧草稿写回来，人都会以为没发出去、再点一次，Mac 就做两遍。
function storage({ full = () => false } = {}) {
  const m = new Map();
  return { m, get length() { return m.size; }, key: (i) => [...m.keys()][i] ?? null, getItem: (k) => (m.has(k) ? m.get(k) : null),
    setItem(k, v) { if (full(k, v)) throw new DOMException('full', 'QuotaExceededError'); m.set(k, String(v)); }, removeItem: (k) => { m.delete(k); } };
}
const CH = boxOf('a');
const R1 = { turn: 1, q: '', ask: '' };
const opRec = (o = {}) => ({ sid: 'a', op: 'say', text: 'R', cid: ID, phase: 'run', start: T, at: T, v2: true, capsV2: true, round: R1, q: null, ...o });
const V2 = { caps: { v: 2, ops: OPS } };
const apply = (db, res, cid = ID, box = CH) => applyResult(db, box, cid, res, V2, T + 1000);
const starting = (o) => { const s = storage(); const db = dbOf(() => s); db.drafts.put(CH, { text: o?.text || 'R', round: R1 }); assert.equal(begin(db, CH, opRec(o), { expect: '', useDraft: true }), 'ok'); return db; };
const Q = { op_id: 'q-1', text: 'Q', cut: false, round: R1 };

test('发请求之前：记录存好、草稿已经清掉；标签页这时关掉，再打开也只有一条「不知道结果」，没有能再发一次的字', () => {
  const db = starting();
  assert.equal(draftOf(db, CH), '');
  assert.equal(db.ops.get(CH).text, 'R', '原文在记录里');
  const again = dbOf(() => ({ ...{} })); assert.equal(again.ops.get(CH), null, '读不了就当没有，不报错');
  const rec = adopt(db, CH, db.ops.get(CH));
  assert.equal(rec.phase, 'unknown'); assert.equal(draftOf(db, CH), '');
  // 存好记录、还没删草稿时标签页就没了
  db.drafts.put(CH, { text: ' R ', round: R1 });
  adopt(db, CH, rec);
  assert.equal(draftOf(db, CH), '', '和没收尾的记录一样的字不能留在输入框里');
});

test('两个标签页同时点：后到的看到记录或草稿变了，就不发', () => {
  const db = starting();
  for (const expect of ['', stampOf(db.ops.get(CH))]) assert.equal(begin(db, CH, opRec({ cid: 'other' }), { expect, useDraft: true }), 'moved');
  assert.equal(db.ops.get(CH).cid, ID);
  // 先点的那次已经有结果、记录都删了，后点的还拿着旧的输入框
  apply(db, { phase: 'ok', receipt: { ok: true } }); db.ops.del(CH);
  assert.equal(begin(db, CH, opRec({ cid: 'other' }), { expect: '', useDraft: true }), 'moved', '草稿已经被那次用掉了');
  // 重试按钮：另一个标签页已经重试过
  db.ops.put(CH, opRec({ phase: 'fail', retry: 'new' }));
  const stale = stampOf(db.ops.get(CH));
  assert.equal(begin(db, CH, opRec({ cid: 'b' }), { expect: stale }), 'ok');
  assert.equal(begin(db, CH, opRec({ cid: 'c' }), { expect: stale }), 'moved');
});

test('浏览器存不下（禁用、写满、写了读不回来）：不能发，草稿和原来的记录都还在', () => {
  for (const make of [() => storage({ full: (k) => k.startsWith('office.op:') }), () => { const s = storage(); const set = s.setItem; s.setItem = (k, v) => set(k, k.startsWith('office.op:') ? v.slice(0, -1) : v); return s; },
    () => { const s = storage(); s.removeItem = () => {}; return s; }]) {
    const s = make(); const db = dbOf(() => s);
    s.m.set('office.draft:' + CH, JSON.stringify({ text: 'R', round: R1 }));
    assert.equal(begin(db, CH, opRec(), { expect: '', useDraft: true }), 'unsaved');
    assert.equal(draftOf(db, CH), 'R');
  }
  const off = dbOf(() => { throw new DOMException('denied', 'SecurityError'); });
  assert.equal(begin(off, CH, opRec(), { expect: '', useDraft: false }), 'unsaved');
  assert.deepEqual(off.ops.ids(), []);
});

test('每条一个键：改一个会话不影响别的；删掉的草稿不会被别的标签页写回来', () => {
  const s = storage(); const one = dbOf(() => s); const two = dbOf(() => s);
  one.drafts.put(boxOf('x'), { text: '甲' }); two.drafts.put(boxOf('y'), { text: '乙' });
  one.drafts.del(boxOf('x')); two.drafts.put(boxOf('y'), { text: '乙2' });
  assert.equal(draftOf(two, boxOf('x')), ''); assert.equal(draftOf(one, boxOf('y')), '乙2');
});

test('特殊的会话 id 不会撞到派活或对象自带的属性', () => {
  const s = storage(); const db = dbOf(() => s);
  const ids = ['new', '__proto__', 'constructor', 'toString', 'hasOwnProperty', 'c:new', ''];
  for (const id of ids) for (const t of ['ops', 'drafts', 'queues']) assert.equal(db[t].get(boxOf(id)), null, id);
  db.ops.put(NEW, opRec({ op: 'dispatch' }));
  for (const id of ids) { assert.notEqual(boxOf(id), NEW); db.ops.put(boxOf(id), opRec({ sid: id, cid: 'cid-' + id })); }
  for (const id of ids) assert.equal(db.ops.get(boxOf(id)).cid, 'cid-' + id);
  assert.equal(db.ops.get(NEW).op, 'dispatch');
  assert.equal(db.ops.ids().length, ids.length + 1);
});

test('M2：改方向的结果说不准、排着的 Q 被取消：只放回 Q；关掉提示后 R 也不回输入框', () => {
  for (const sent of [null, undefined, true]) {
    const db = starting({ op: 'redirect', q: Q });
    const out = apply(db, readReceipt({ ok: false, code: 'copy_stopped', retry: 'check', sent, queue_cancelled: true }));
    assert.equal(out.q, 'back'); assert.equal(draftOf(db, CH), 'Q');
    closeOp(db, CH, ID);
    assert.equal(draftOf(db, CH), 'Q', `sent=${sent}`);
    assert.equal(db.ops.get(CH), null);
  }
});

test('M2：没送到的 R 点重新发送：R 一直在记录里，送到以后输入框只剩 Q；不重发而是收起，R 才和 Q 一起放回', () => {
  const lost = readReceipt({ ok: false, code: 'wake_failed', retry: 'new_op', sent: false, queue_cancelled: true, interrupted: true, final: { run: 'stopped' } });
  const db = starting({ op: 'redirect', q: Q });
  apply(db, lost);
  assert.equal(draftOf(db, CH), 'Q');
  assert.deepEqual(retryOf(db.ops.get(CH), T), FRESH('say'));
  assert.equal(begin(db, CH, opRec({ cid: 'b' }), { expect: stampOf(db.ops.get(CH)) }), 'ok');
  apply(db, { phase: 'ok', receipt: { ok: true, sent: true } }, 'b');
  assert.equal(draftOf(db, CH), 'Q');
  const db2 = starting({ op: 'redirect', q: Q });
  apply(db2, lost); closeOp(db2, CH, ID);
  assert.equal(draftOf(db2, CH), 'R\n\nQ', '两段都证明没送到，都不能丢');
});

test('M2：取消只认操作开始时排着的那句，一份回执只处理一次；之后别处新排的 N 不受影响', () => {
  const db = starting({ op: 'redirect', q: Q });
  const res = () => readReceipt({ ok: false, code: 'unknown', retry: 'check', sent: null, queue_cancelled: true });
  assert.equal(apply(db, res()).dropped, 'q-1');
  db.drafts.del(CH); // 人把放回来的 Q 发走或删掉了
  db.queues.put('a', { rec: opRec({ cid: 'n-1', text: 'N' }) });
  for (let i = 0; i < 2; i++) { const out = apply(db, res()); assert.equal(out?.q || '', ''); }
  assert.equal(draftOf(db, CH), ''); assert.equal(db.queues.get('a').rec.text, 'N');
  // 开始时没有排队的，回执说取消了也不知道是哪句：什么都不放
  const none = starting({ op: 'stop', q: null }); none.queues.put('a', { rec: opRec({ cid: 'n-1', text: 'N' }) });
  apply(none, readReceipt({ ok: true, queue_cancelled: true, final: { run: 'stopped' } }));
  assert.equal(draftOf(none, CH), ''); assert.ok(none.queues.get('a'));
});

test('别处排的只有前 200 字，或者不让看（空的）：取消后不放回输入框', () => {
  for (const text of ['', '前两百字']) {
    const s = storage(); const db = dbOf(() => s);
    db.ops.put(CH, opRec({ op: 'cancel', text: '', q: { op_id: 'q', text, cut: true } }));
    assert.equal(apply(db, { phase: 'ok', receipt: { ok: true } }).q, 'cut');
    assert.equal(draftOf(db, CH), '');
  }
});

test('同一个编号的结论只生效一次：两个标签页都查到、回执晚到、别人的编号，都不会重复处理或盖掉明确结论', () => {
  const db = starting();
  assert.ok(apply(db, { phase: 'fail', retry: 'same', none: true }));
  assert.equal(apply(db, { phase: 'unknown', why: 'timeout' }), null, '含糊的不能盖掉明确的');
  assert.equal(apply(db, { phase: 'ok', receipt: { ok: true } }, 'other'), null);
  assert.equal(apply(db, { phase: 'ok', receipt: { ok: true, sent: true } }).rec.phase, 'sent', '真正的回执晚到，比查到的 none 更准');
  assert.equal(apply(db, { phase: 'ok', receipt: { ok: true } }), null);
  assert.equal(draftOf(db, CH), '');
});

test('一个标签页查到「已送到」：记录先留成 sent，别的标签页也要看得到，不能什么都不说就没了', () => {
  for (const v2 of [true, false]) {
    const db = starting({ v2 });
    apply(db, readReceipt({ ok: true, sent: true }));
    assert.equal(db.ops.get(CH)?.phase, 'sent', `v2=${v2}`);
    assert.equal(draftOf(db, CH), '');
  }
  const legacy = starting({ v2: false }); apply(legacy, readReceipt({ ok: true }));
  assert.equal(legacy.ops.get(CH), null, '旧 Mac 照旧');
});

test('Mac 已经给过回执的，之后查到 none 也不能当成没送到：不给重试，原文不回输入框，仍然可以收起', () => {
  for (const [first, got] of [[{ ok: true, sent: true }, 'yes'], [{ ok: true }, 'unsure'], [{ ok: false, code: 'unknown', retry: 'check', sent: null }, 'unsure']]) {
    const db = starting();
    apply(db, readReceipt(first));
    db.ops.put(CH, { ...db.ops.get(CH), phase: 'unknown', why: 'quiet' });
    apply(db, look1({ op_id: ID, state: 'none' }));
    const rec = db.ops.get(CH);
    assert.equal(rec.phase, 'unknown', JSON.stringify(first)); assert.equal(retryOf(rec, T), null); assert.equal(deliveryOf(rec), got);
    assert.ok(closeOp(db, CH, ID)); assert.equal(draftOf(db, CH), '');
  }
});

test('可能已经送到的，无论怎么收起都不回输入框；证明没送到的才回，浏览器存不下就不收起', () => {
  const ends = [['unsure', { phase: 'unknown', look: 'unknown' }], ['unsure', { phase: 'unknown', look: 'blind' }], ['unsure', { phase: 'unknown', look: 'old' }],
    ['unsure', readReceipt({ ok: false, code: 'raced', retry: 'check', sent: null })], ['unsure', readReceipt({ ok: false, code: 'raced', retry: 'new_op' })], ['yes', readReceipt({ ok: false, code: 'raced', retry: 'new_op', sent: true })],
    ['no', { phase: 'fail', retry: 'same', none: true }], ['no', readReceipt({ ok: false, code: 'stale', retry: 'new_op', sent: false })]];
  for (const [got, res] of ends) {
    const db = starting();
    apply(db, res);
    assert.equal(draftOf(db, CH), '', '没收起之前原文只在记录里');
    assert.equal(closeOp(db, CH, 'other'), null);
    assert.equal(closeOp(db, CH, ID).got, got);
    assert.equal(draftOf(db, CH), got === 'no' ? 'R' : '', JSON.stringify(res));
  }
  for (const res of [{ phase: 'unknown', why: 'timeout' }, { phase: 'unknown', look: 'running' }, { phase: 'unknown', look: 'early' }, { phase: 'unknown', look: 'error' }]) {
    const db = starting(); apply(db, res); assert.equal(closeOp(db, CH, ID), null, '还查得到结果的不能关');
  }
  let full = false; const s = storage({ full: (k) => full && k.startsWith('office.draft:') }); const db = dbOf(() => s);
  db.ops.put(CH, opRec({ phase: 'fail', retry: 'same', none: true })); full = true;
  assert.equal(closeOp(db, CH, ID), null); assert.equal(db.ops.get(CH).text, 'R', '放不回去就还留在记录里');
});

test('派活：只有能证明没派出去才放回表单', () => {
  const end = (res) => { const s = storage(); const db = dbOf(() => s); db.ops.put(NEW, opRec({ op: 'dispatch', sid: undefined })); apply(db, res, ID, NEW); return [closeOp(db, NEW, ID)?.got, draftOf(db, NEW)]; };
  assert.deepEqual(end(readReceipt({ ok: false, code: 'busy', retry: 'new_op' })), ['no', 'R']);
  assert.deepEqual(end(readReceipt({ ok: false, code: 'bad_request', retry: 'never' })), ['no', 'R']);
  assert.deepEqual(end(readReceipt({ ok: false, code: 'op_conflict', retry: 'never' })), ['unsure', '']);
  assert.deepEqual(end(readReceipt({ ok: false, code: 'x', retry: 'check' })), ['unsure', '']);
  assert.deepEqual(end({ phase: 'unknown', look: 'old' }), ['unsure', '']);
});

test('排队：排上了挪到排队记录；有最终结果时不盖掉没收尾的操作；没送到的要人收起才放回', () => {
  const db = starting({ queue: true });
  apply(db, readReceipt({ ok: true, queued: true, blocked_by: 'busy' }));
  assert.equal(db.ops.get(CH), null); assert.equal(db.queues.get('a').rec.text, 'R');
  const stale = readReceipt({ ok: false, code: 'stale', retry: 'new_op', sent: false, queued: false });
  db.ops.put(CH, opRec({ op: 'stop', cid: 'stop' }));
  assert.equal(applyQueued(db, CH, 'a', ID, stale, V2, T), null); assert.ok(db.queues.get('a'));
  db.ops.del(CH);
  assert.equal(applyQueued(db, CH, 'a', 'other', stale, V2, T), null);
  assert.ok(applyQueued(db, CH, 'a', ID, stale, V2, T));
  assert.equal(db.queues.get('a'), null); assert.equal(draftOf(db, CH), '');
  assert.equal(retryOf(db.ops.get(CH), T), null);
  closeOp(db, CH, ID); assert.equal(draftOf(db, CH), 'R');
});

// 为什么重要：排队回执的 sent:false 只说「当时还在排队」。之后 Mac 可能已经开始送、送到一半崩了，再说「没有送到」人就会再发一遍
test('N1：排过队以后说不准（unknown、none、查询出错，或排队记录存不下）：不能拿排队回执当结论，原文不回输入框', () => {
  const inQueue = readReceipt({ ok: true, queued: true, sent: false, blocked_by: 'busy' });
  const fromSnapshot = { phase: 'queued', receipt: { op_id: ID, text: 'R', at: 1, blocked_by: 'busy', other: null } };
  const looks = [{ state: 'unknown', receipt: null }, { state: 'none', receipt: null }, { state: 'weird' }];
  for (const first of [inQueue, fromSnapshot]) for (const saved of [true, false]) for (const q of looks) {
    const what = JSON.stringify([first.receipt, saved, q]);
    const s = storage({ full: (k) => !saved && k.startsWith('office.queue:') }); const db = dbOf(() => s);
    db.ops.put(CH, opRec({ queue: true }));
    apply(db, first);
    const res = look1({ op_id: ID, ...q });
    if (saved) assert.ok(applyQueued(db, CH, 'a', ID, res, V2, T + 1000), what);
    else { assert.equal(deliveryOf(db.ops.get(CH)), 'unsure', what); apply(db, res); }
    const rec = db.ops.get(CH);
    assert.equal(rec.phase, 'unknown', what); assert.equal(deliveryOf(rec), 'unsure', what); assert.equal(retryOf(rec, T), null, what);
    if (closeOp(db, CH, ID) === null) assert.ok(!deadEnd(rec), what);
    assert.equal(draftOf(db, CH), '', what);
  }
  // 以前存下来的排队记录里还带着排队回执
  const old = dbOf(() => s0); const s0 = storage();
  old.queues.put('a', { rec: opRec({ phase: 'queued', queued: true, receipt: inQueue.receipt }) });
  applyQueued(old, CH, 'a', ID, look1({ op_id: ID, state: 'unknown' }), V2, T);
  assert.equal(deliveryOf(old.ops.get(CH)), 'unsure'); closeOp(old, CH, ID); assert.equal(draftOf(old, CH), '');
});

test('N1：排队后真正的最终回执照旧：没送到的能放回，送到的不放回，之后查不到也不丢', () => {
  for (const [r, got] of [[{ ok: false, code: 'stale', retry: 'new_op', sent: false, queued: false }, 'no'], [{ ok: false, code: 'raced', retry: 'check', sent: true }, 'yes']]) {
    const db = starting({ queue: true });
    apply(db, readReceipt({ ok: true, queued: true, sent: false, blocked_by: 'busy' }));
    applyQueued(db, CH, 'a', ID, readReceipt(r), V2, T);
    assert.equal(deliveryOf(db.ops.get(CH)), got); closeOp(db, CH, ID); assert.equal(draftOf(db, CH), got === 'no' ? 'R' : '');
  }
  const db = starting({ queue: true });
  apply(db, readReceipt({ ok: true, queued: true, sent: false, blocked_by: 'busy' }));
  applyQueued(db, CH, 'a', ID, readReceipt({ ok: true, sent: true }), V2, T);
  db.ops.put(CH, { ...db.ops.get(CH), phase: 'unknown', why: 'quiet' });
  apply(db, look1({ op_id: ID, state: 'none' }));
  assert.equal(deliveryOf(db.ops.get(CH)), 'yes');
});

test('N3：同一轮里问题很长，只有 100 字以后的选项变了，也是另一个问题；完整和截短的状态互相变化也要再看一眼', () => {
  const at = (text) => roundOf(only(st([task({ group: 'waiting', run: 'idle', wait: 'reply', text })])));
  const long = '问：' + '前面的说明很长，'.repeat(30);
  const a = at(long + '1. 删 2. 留');
  for (const op of ['say', 'redirect']) {
    assert.equal(sameRound(op, a, at(long + '1. 删 2. 留')), true);
    assert.equal(sameRound(op, a, at(long + '1. 留 2. 删')), false, '选项换了顺序，「选 1」就是另一个意思');
    assert.equal(sameRound(op, a, at((long + '1. 删 2. 留').slice(0, 200))), false);
  }
});

test('旧版的整张表要搬过来：没收尾的还在、都只能先查；和它们一样的草稿不搬；搬不进去的留着', () => {
  const session = storage(); const local = storage(); const db = dbOf(() => local);
  session.setItem('office.ops', JSON.stringify({ a: { op: 'say', text: 'R', cid: 'c1', phase: 'unknown', at: T }, b: { op: 'redirect', text: 'S', cid: 'c2', phase: 'again', at: T }, n: { op: 'stop', cid: 'c3', phase: 'check' },
    new: { op: 'dispatch', text: 'D', cid: 'c4', phase: 'run', at: T, args: {} }, bad: null }));
  local.setItem('office.drafts', JSON.stringify({ a: 'R', b: ' S\n', z: '没发过的' }));
  local.setItem('office.queues', JSON.stringify({ q: { rec: { cid: 'c5', text: 'Q', at: T } } }));
  migrate(db, () => session, () => local);
  for (const [box, cid] of [[boxOf('a'), 'c1'], [boxOf('b'), 'c2'], [boxOf('n'), 'c3'], [NEW, 'c4']]) { const rec = db.ops.get(box); assert.equal(rec.cid, cid); assert.ok(['run', 'unknown'].includes(rec.phase)); assert.equal(retryOf(rec, T), null); }
  assert.equal(db.ops.get(boxOf('a')).start, T); assert.equal(tooOld(db.ops.get(boxOf('n')), T), true, '没有时间的按太久处理');
  assert.equal(draftOf(db, boxOf('a')), ''); assert.equal(draftOf(db, boxOf('b')), ''); assert.equal(draftOf(db, boxOf('z')), '没发过的');
  assert.equal(db.queues.get('q').rec.text, 'Q');
  for (const [s, k] of [[session, 'office.ops'], [local, 'office.drafts'], [local, 'office.queues']]) assert.equal(s.getItem(k), null);
  migrate(db, () => session, () => local); // 再来一次什么都不变
  // 写满了：旧的还在，下次再搬；已经有别的记录占着的也留着
  const old = storage(); old.setItem('office.ops', JSON.stringify({ a: { op: 'say', text: 'X', cid: 'x', phase: 'run', at: T } }));
  migrate(db, () => old, () => storage()); assert.equal(db.ops.get(boxOf('a')).cid, 'c1'); assert.ok(old.getItem('office.ops').includes('"x"'));
  const fullDb = dbOf(() => storage({ full: () => true })); migrate(fullDb, () => old, () => storage()); assert.ok(old.getItem('office.ops'));
});

// ── 轮次 ──
test('写好的话只能发给动笔时看到的那一轮：轮次变了、出现别的问题都不行；问题消失了可以说话，但不能改方向', () => {
  const at = (o) => { const s = st([task({ group: 'waiting', run: 'idle', wait: 'reply', text: '做好了。\n\n问：选哪个？', ...o })]); return roundOf(only(s)); };
  const then = at({});
  assert.deepEqual(then, { turn: 1, q: '问：选哪个？', ask: '' });
  for (const op of ['say', 'redirect']) {
    assert.equal(sameRound(op, then, at({})), true);
    assert.equal(sameRound(op, then, at({ turn: 2 })), false);
    assert.equal(sameRound(op, then, at({ text: '问：放哪里？' })), false, '同一轮里换了问题');
    assert.equal(sameRound(op, null, at({})), false, '不知道是哪一轮写的');
    assert.equal(sameRound(op, then, null), true, '没有任务信息的旧状态不核对');
  }
  const gone = at({ group: 'working', run: 'running', text: '在跑' });
  assert.equal(sameRound('say', then, gone), true); assert.equal(sameRound('redirect', then, gone), false);
  const ask = roundOf(only(st([task({ group: 'waiting', run: 'waiting', wait: 'prompt', ask: { id: 'k1', questions: [] } })])));
  assert.equal(sameRound('redirect', ask, { ...ask, ask: 'k2' }), false);
  assert.equal(roundOf({ t: null }), null);
});

test('expect_turn 从记录里来：是正整数才带，只用于 say / redirect，排队和【仍然发送】也带；同一编号重来一个字都不变', () => {
  for (const op of ['say', 'redirect']) assert.equal(argsOf(opRec({ op, expect: 3 })).expect_turn, 3);
  assert.equal(argsOf(opRec({ queue: true, expect: 3 })).expect_turn, 3);
  assert.equal(argsOf(opRec({ resume: true, expect: 3 })).expect_turn, 3);
  for (const expect of [0, -1, 1.5, NaN, undefined, null, '3', 2 ** 53]) assert.ok(!('expect_turn' in argsOf(opRec({ expect }))), String(expect));
  for (const op of ['stop', 'finish', 'unarchive', 'cancel']) assert.ok(!('expect_turn' in argsOf(opRec({ op, expect: 3 }))), op);
  for (const expect of [3, undefined]) {
    const db = starting({ expect, queue: true });
    const first = JSON.stringify(argsOf(db.ops.get(CH)));
    apply(db, { phase: 'fail', retry: 'same', none: true });
    assert.deepEqual(retryOf(db.ops.get(CH), T), AGAIN('say'));
    assert.equal(JSON.stringify(argsOf({ ...db.ops.get(CH), phase: 'run' })), first, '原来没带的也不能补上');
  }
});

test('stale 的回执虽然是 new_op，也不能直接重发：只能放回输入框，带着旧的轮次，要人看过再发', () => {
  for (const op of ['say', 'redirect']) {
    const db = starting({ op, expect: 1 });
    apply(db, readReceipt({ ok: false, code: 'stale', retry: 'new_op', sent: false, final: null }));
    assert.equal(retryOf(db.ops.get(CH), T), null);
    closeOp(db, CH, ID);
    assert.deepEqual(db.drafts.get(CH), { text: 'R', round: R1 });
    assert.equal(sameRound('say', db.drafts.get(CH).round, { turn: 2, q: '', ask: '' }), false);
  }
  assert.equal(retryOf({ op: 'say', ...OLD, phase: 'fail', code: 'cancelled', retry: 'new' }, T), null);
});

test('不让看内容的任务（文字和能力都清空）是「这里看不到」，不是没有回复', () => {
  assert.equal(unseen(task({ text: '', can: [] })), true);
  assert.equal(unseen(task({ text: '', can: ['say'] })), false);
  assert.equal(unseen(task({ text: 'x', can: [] })), false);
  assert.equal(unseen(null), false);
});

// ── 直接对话（role = 'plain'）──
// 旧 bridge 不认 plain、会拒绝派活：Mac 没报这项能力时给了这个选项，人点了就是一个必败的请求
test('Mac 没报 plain 能力：「交给」里没有直接对话；报了才有，默认仍是项目经理', () => {
  for (const s of [null, {}, { caps: { v: 2, ops: OPS } }, { caps: { v: 1, ops: [...OPS, 'plain'] } }]) {
    assert.deepEqual(rolesFor(s), ROLES);
    assert.ok(!rolesFor(s).some(([v]) => v === PLAIN));
  }
  const on = rolesFor({ caps: { v: 2, ops: [...OPS, 'plain'] } });
  assert.deepEqual(on.find(([v]) => v === PLAIN), [PLAIN, '直接对话']);
  assert.equal(on[0][0], 'auto');
});

// 能力是每次轮询的快照，bridge 重连、探测超时、Mac 窗口没开都会让 plain 暂时消失。
// 以前这时把选择悄悄改成项目经理，人按发送开出的是会自动派活改代码的 PM：选择必须原样保留，只是先不让发
test('caps 闪断：直接对话的选择保留、列表里仍有这一项，发送被挡住', () => {
  const pick = { role: PLAIN, host: 'claude', dir: '/w/x' };
  for (const s of [null, {}, { caps: { v: 2, ops: ['op'] } }]) {
    assert.equal(fitPick(pick).role, PLAIN, '不替人换成别的角色');
    assert.equal(plainDown(s, pick), true, '这时发出去会被旧 bridge 拒，或被改写成别的角色');
    assert.ok(rolesFor(s, pick.role).some(([v]) => v === PLAIN), '人得看得见自己选的是直接对话，才能决定等还是改选');
  }
});

// 能力回来后不需要人重新选：同一个 pick 直接就能发
test('caps 回来后同一个直接对话选择可以发送', () => {
  const pick = fitPick({ role: PLAIN, host: 'claude', dir: '/w/x' });
  assert.equal(plainDown({ caps: { v: 2, ops: ['op'] } }, pick), true);
  assert.equal(plainDown({ caps: { v: 2, ops: ['op', 'plain'] } }, pick), false);
  assert.equal(pick.role, PLAIN);
});

// 没选过直接对话的人不该因为这次改动多看到一个用不了的选项，也不该被挡住发送
test('没有 caps 且没选过直接对话：不显示这一项，其他角色照常能发', () => {
  for (const role of ['auto', 'qa']) {
    assert.deepEqual(rolesFor({ caps: { v: 2, ops: ['op'] } }, role), ROLES);
    assert.equal(plainDown({ caps: { v: 2, ops: ['op'] } }, { role, host: 'dsh' }), false);
  }
});

// 这一轮 Mac 端直接对话只接 Claude：Cursor、DSH 选了会开失败；带角色的派活不受影响
test('直接对话只能用 Claude：Cursor / DSH 被拉回 Claude，带角色的照旧', () => {
  assert.deepEqual(fitPick({ role: PLAIN, host: 'dsh' }), { role: PLAIN, host: 'claude' });
  assert.deepEqual(fitPick({ role: PLAIN, host: 'cursor' }), { role: PLAIN, host: 'claude' });
  assert.deepEqual(fitPick({ role: 'qa', host: 'dsh' }), { role: 'qa', host: 'dsh' });
  assert.deepEqual(fitPick({ role: 'auto', host: 'cursor' }), { role: 'auto', host: 'cursor' });
  assert.equal(hostOk(PLAIN, 'claude'), true);
  assert.equal(hostOk(PLAIN, 'cursor'), false);
  assert.equal(hostOk(PLAIN, 'dsh'), false);
});

// 和 Mac 的约定：派活只多一个 role 值，别的字段不变；页面自己改写了 role，Mac 就开成带角色的会话
test('选直接对话派活：发给 Mac 的 args.role 就是 plain，其余字段照旧', () => {
  const pick = fitPick({ role: PLAIN, host: 'claude', dir: '/w/x' });
  const args = argsOf({ op: 'dispatch', cid: 'c1', args: { host: pick.host, role: pick.role, dir: pick.dir, task: '看看日志' } });
  assert.deepEqual(args, { host: 'claude', role: 'plain', dir: '/w/x', task: '看看日志', client_id: 'c1' });
});

// 列表、对话头上写的是给人看的字：写成「plain」人看不懂；把它当成一个角色，头像会是「直」、名字叫「直接对话」，像是有个叫这个的人
test('直接对话的任务显示「直接对话」，名字和头像按来源叫，不当成角色', () => {
  const s = st([task({ role: PLAIN, host: 'cursor' })], { caps: { v: 2, ops: [...OPS, 'plain'] } });
  const a = only(s);
  assert.equal(a.role, PLAIN);
  assert.equal(roleZh(a), '直接对话');
  assert.equal(castOf(a), '', '名字和头像交给来源（Cursor）');
  assert.equal(castOf(only(st([task({ role: 'backend' })]))), '后端');
  assert.equal(castOf(only(st([task({ role: 'pm' })]))), '项目经理');
});
