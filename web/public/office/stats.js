// 统计页（#/stats）的文字：Mac 上 `agent-office stats --json` 的结果怎么说给人听。
// 这里只有纯函数，页面怎么画在 app.js。
//
// 为什么「之后谁先动」不直接说成对错：你插手可能只是因为收到了提醒，它自己接着动也可能是在原地打转。
// 所以每一条都让人自己标「真卡了 / 没卡」，统计只数人标的。

const min = (secs) => Math.max(1, Math.round(secs / 60));

/** 提醒或红圈之后，谁先动了。 */
export function nextWord(next) {
  if (next && typeof next === 'object') {
    if (Number.isFinite(next.owner)) return `${min(next.owner)} 分钟后你先插手`;
    if (Number.isFinite(next.agent)) return `${min(next.agent)} 分钟后它自己接着动了`;
  }
  if (next === 'nothing') return '之后没有动静';
  return '读不到对话记录';
}

/** 一条要人判断的：是哪种提醒。 */
export function itemTitle(item) {
  if (item?.kind === 'stall') return '没进展提醒';
  if (item?.why === 'failing') return '红圈：连续失败';
  const long = Number.isFinite(item?.minutes) ? `，持续 ${item.minutes} 分钟` : '，还没结束';
  return `红圈：没动静${item?.why === 'quiet' ? long : ''}`;
}

const n = (v) => (Number.isFinite(v) ? v : 0);
const join = (m) => Object.entries(m || {}).map(([k, v]) => `${k} ${v}`).join(' · ');

/** 页面顶上的几行：[标题, 大数字, 说明]。 */
export function summary(r) {
  const median = (m) => (Number.isFinite(m) ? `中位 ${m} 分钟` : '');
  return [
    ['派活', n(r.dispatched), [`做完 ${n(r.done)} · 停了 ${n(r.stopped)} · 失败 ${n(r.failed)} · 还没结果 ${n(r.open)}`, join(r.by_role)].filter(Boolean).join('\n')],
    ['等你', n(r.waits), n(r.answered) ? `看得到你回复的 ${n(r.answered)} 次，${median(r.answer_median_min)}` : '还看不到你的回复'],
    ['提醒', n(r.over) + n(r.stalled) + n(r.undelivered), `跑太久 ${n(r.over)} · 没进展 ${n(r.stalled)} · 没送到 ${n(r.undelivered)}`],
    ['卡住（红圈）', n(r.stuck), n(r.stuck) ? `连续失败 ${n(r.stuck_failing)} · 没动静 ${n(r.stuck_quiet)}${median(r.stuck_median_min) ? ' · ' + median(r.stuck_median_min) : ''}` : '这段时间没有'],
    ['你的判断', n(r.real) + n(r.fine), `真卡 ${n(r.real)} · 没卡 ${n(r.fine)} · 还没看 ${n(r.unlabeled)}`],
  ];
}

/** 标完以后在页面上先改掉，不等下一次统计：返回新的报告。计数可能比列出来的多（只列最近 50 条），所以按这一条的变化加减。 */
export function relabel(r, id, label) {
  const old = (r.items || []).find((it) => it.id === id);
  if (!old) return r;
  const next = label === 'clear' ? null : label;
  const bucket = (l) => (l === 'real' ? 'real' : l === 'fine' ? 'fine' : 'unlabeled');
  const out = { ...r, items: r.items.map((it) => (it.id === id ? { ...it, label: next } : it)) };
  out[bucket(old.label)] = Math.max(0, n(out[bucket(old.label)]) - 1);
  out[bucket(next)] = n(out[bucket(next)]) + 1;
  return out;
}
