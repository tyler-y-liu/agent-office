// 办公室页面里不碰 DOM 的规则，单独成模块，node 测试能直接导入：
// 消息身份和气泡认领；会话归组、能做什么；一次操作的回执和查询结果怎么解释；选择题怎么显示。

// 身份 = 谁 + 时间 + 内容，不靠序号：超过 200 条时最旧的被挤出、序号整体挪动，留下的消息身份不变，
// 页面就只删被挤出的节点，不整列重建。Cursor 的工具组没有时间，身份跟着它前面那条走。
// 完全相同的两条（同时间同内容）按先后加 #2、#3。
export function messageIds(msgs) {
  const seen = new Map();
  let prev = '';
  return msgs.map((m) => {
    // 选择题答完内容会变，身份认题目自己的 id
    const base = m.who === 'tool' ? `tool|${m.at || 'after:' + prev}` : m.who === 'ask' && m.id ? `ask|${m.id}` : `${m.who}|${m.at || ''}|${m.text || ''}`;
    const n = (seen.get(base) || 0) + 1;
    seen.set(base, n);
    prev = n > 1 ? `${base}#${n}` : base;
    return prev;
  });
}

export const countYou = (msgs, text) => (msgs || []).filter((m) => m.who === 'you' && (m.text || '').trim() === text).length;

const SLACK = 10_000; // Mac 和手机的时钟差、记录落盘的延迟
export const LOST_AFTER = 120_000;

// 本地气泡 e = { text, state, at(发送时间 ms；排过队的是排上队的时间，另有 sentAt 记送达), base(发送时记录里这句话的条数 + 还没认领的同样气泡数) }。
// 记录里这句话比 base 多了，或者有一条时间不早于发送时间、还没被别的气泡认领的同样的话，才算这条到了、交给记录显示。
// 只看「有没有同样的话」会吞掉第二次发的「继续」：上一句「继续」早就在记录里了。时间那条是给超过 200 条、
// 旧消息被挤出去以后条数对不上时兜底的。等了 LOST_AFTER 还没看到也不悄悄删掉：改成 lost，让人知道这句可能没到。
// 派活产生的第一条气泡（first）不一样：派活已经有成功回执，绝不说「可能没送到」；记录里给的是摘要，所以不比文字，
// 新会话的第一条站主消息就是它。认到以后留着（seen，不显示），一直占住那条消息，后面发的同样的话才不会误认。
// 记录不完整（truncated，丢的是最旧的）时看不到开头，但有这么多后文说明它早到了：收起来，不占看得见的消息
function withOpening(local, msgs, truncated) {
  const first = !truncated && local.find((e) => e.first);
  const i = first ? (msgs || []).findIndex((m) => m.who === 'you') : -1;
  return i < 0 ? msgs || [] : msgs.map((m, k) => (k === i ? { ...m, text: first.text.trim(), opening: true } : m));
}
export function claimLocal(local, msgs, now, truncated = false) {
  const you = withOpening(local, msgs, truncated).filter((m) => m.who === 'you');
  const used = new Set(you.filter((m) => m.opening));
  return local.filter((e) => {
    if (e.first) { if (truncated || used.size) e.state = 'seen'; return true; }
    if (e.state !== 'sent' && e.state !== 'lost') return true;
    const same = you.filter((m) => (m.text || '').trim() === e.text);
    const fresh = same.find((m) => { const t = Date.parse(m.at); return !used.has(m) && t && t >= e.at - SLACK; });
    if (same.length > (e.base || 0) || fresh) { if (fresh) used.add(fresh); return false; }
    if (e.state === 'sent' && now - (e.sentAt || e.at) > LOST_AFTER) e.state = 'lost';
    return true;
  });
}

// 发一句之前算它的 base：记录里已有的条数，加上还在等认领的同样的气泡
export const baseFor = (local, msgs, text, truncated = false) => countYou(withOpening(local, msgs, truncated), text) + local.filter((e) => e.text === text && (e.state === 'sent' || e.state === 'lost' || e.state === 'sending')).length;

// 结果未知的那句话，记录里有没有它：条数比发之前多，而且有一条时间对得上，两样都要。
// 发之前没读到过记录（base 为 null）、或记录不带时间（Cursor）就不下结论，宁可让人去查
export function arrived(rec, msgs) {
  if (!rec.text || rec.base == null || countYou(msgs, rec.text) <= rec.base) return false;
  return (msgs || []).some((m) => m.who === 'you' && (m.text || '').trim() === rec.text && Date.parse(m.at) >= rec.at - SLACK);
}

// 推送链接里的 id 编过码（DSH 的是 session-…，不是 UUID）。解不开就原样拿去问 Mac，由它说找不到
export function parseHash(hash) {
  const h = (hash || '').replace(/^#/, '') || '/';
  const m = h.match(/^\/c\/([^?]+)/);
  if (m) { let id = m[1]; try { id = decodeURIComponent(id); } catch { /* 用原样的 */ } return { view: 'chat', id }; }
  if (/^\/new(\?|$)/.test(h)) return { view: 'new', dir: new URLSearchParams(h.split('?')[1] || '').get('dir') || '' };
  if (/^\/stats(\?|$)/.test(h)) return { view: 'stats' };
  return { view: 'list' };
}

// ── 会话 ──
const SOURCE_OF = { claude: 'claude-code', cursor: 'cursor', dsh: 'dsh' };
const LEGACY_SAY = new Set(['claude-code', 'cursor']);
export const sourceOf = (host) => SOURCE_OF[host] || host;

// 网页先上线、Mac 后升级：caps 和 tasks 缺一样就整个按旧规则走，不半新半旧
export const isV2 = (s) => s?.caps?.v === 2 && Array.isArray(s.caps.ops) && Array.isArray(s.tasks);
export const hasOp = (s, op) => s?.caps?.v === 2 && Array.isArray(s.caps.ops) && s.caps.ops.includes(op);

// ── 交给谁 ──
export const ROLES = [['auto', '项目经理（自动分工）'], ['product', '产品'], ['ux', '设计'], ['architect', '架构'], ['frontend', '前端'], ['backend', '后端'], ['qa', '测试'], ['devops', '运维'], ['reviewer', '审查']];
// 直接对话：不带角色的普通会话。role 照样是 'plain'，但它不是一个叫「直接对话」的人
export const PLAIN = 'plain';
const ROLE_ZH = Object.fromEntries([['pm', '项目经理'], ['auto', '项目经理'], ...ROLES.slice(1), [PLAIN, '直接对话']]);
export const roleZh = (a) => (a?.role ? ROLE_ZH[a.role] || a.role : '');
// 名字和头像用的「谁」：直接对话没有角色，交给调用方按来源（Claude / Cursor）叫
export const castOf = (a) => (a?.role && a.role !== PLAIN ? roleZh(a) : '');
// 旧 bridge 不认 plain，会拒绝；Mac 没报这项能力就不给选，免得发一个必败的请求。
// 但人已经选了直接对话时照样列出来：能力只是暂时没报（重连、探测超时），得让人看见自己选的是什么、能改选
export const rolesFor = (state, role) => (hasOp(state, PLAIN) || role === PLAIN ? [ROLES[0], [PLAIN, '直接对话'], ...ROLES.slice(1)] : ROLES);
// 选了直接对话、这一刻 Mac 却没报这项能力：先别发，等能力回来；不替人改成别的角色
export const plainDown = (state, pick) => pick.role === PLAIN && !hasOp(state, PLAIN);
// 这一版 Mac 端直接对话只接 Claude
export const hostOk = (role, host) => role !== PLAIN || host === 'claude';
// 宿主不支持时拉回 Claude；角色不动，能力闪断由 plainDown 挡住发送
export function fitPick(pick) {
  if (!hostOk(pick.role, pick.host)) pick.host = 'claude';
  return pick;
}

// 页面上的状态：wait 文字问题、native 要在 Mac 上选、crashed 异常退出、stopped 已停止，其余同 group
// blocked 但没有「问：」：要人看一眼，但没有题目。不管 wait 写的什么，都不当成选择题
// 不允许看的目录，Mac 会清空文字和能力：是「这里看不到」，不是「没有回复」
export const unseen = (t) => !!t && !t.text && !t.ask && !t.can?.length;
export const needsLook = (t) => !t?.ask && /^需要你处理/.test(t?.text || '');
export function kindOf(t) {
  if (t.archived) return 'archived';
  const over = t.run === 'stopped' || t.run === 'exited';
  // 等你回答的会话空闲几小时会自己退出（exited / unknown），还是在等你，不是异常退出
  if (t.run !== 'stopped' && t.group === 'waiting') return !needsLook(t) && (t.wait === 'prompt' || (!t.wait && t.ask)) ? 'native' : 'wait';
  if (!over && (t.group === 'stuck' || t.group === 'working')) return t.group;
  if (t.outcome === 'failed') return 'crashed';
  if (t.outcome === 'stopped') return 'stopped';
  if (t.group === 'waiting') return t.wait === 'prompt' && !needsLook(t) ? 'native' : 'wait'; // 停了但没记下结果，也可能还在等回答
  return t.group === 'stuck' || t.group === 'working' ? 'idle' : t.group;
}

// agents（办公室里的小人）和 tasks（派出去的任务）按 session_id 合成一份，任务为准
export function itemsOf(state) {
  const agents = state?.agents || [];
  const plain = (a) => ({ ...a, kind: a.group === 'waiting' ? (a.ask ? 'native' : 'wait') : a.group, t: null });
  if (!isV2(state)) {
    const live = new Set(agents.map((a) => a.session_id));
    // 派出去、已经离开办公室的会话（Cursor 跑完一轮就退出）：照样能点开看、接着聊
    return [...agents.map((a) => ({ ...plain(a), kind: a.group === 'waiting' ? 'wait' : a.group })),
      ...(state?.recent || []).filter((r) => !live.has(r.session_id)).map((r) => ({ session_id: r.session_id, source: sourceOf(r.host), cwd: r.dir, role: r.role,
        kind: 'ended', status: '已结束，可以接着聊', line: r.task, task: r.task, since: 0, todos: [], t: null }))];
  }
  const by = new Map(agents.map((a) => [a.session_id, a]));
  const tasks = state.tasks.map((t) => {
    const a = by.get(t.session_id);
    by.delete(t.session_id);
    const kind = kindOf(t);
    const status = a && a.group === t.group ? a.status : t.text;
    return { todos: [], ...a, session_id: t.session_id, source: a?.source || sourceOf(t.host), cwd: t.dir, role: t.role || a?.role, parent: null,
      task: t.title, status, outcome: t.text, since: t.since, ask: t.ask || null, kind, t };
  });
  return [...tasks, ...agents.filter((a) => by.has(a.session_id)).map(plain)];
}

export const NEED = ['stuck', 'crashed', 'wait', 'native', 'done']; // 「需要你处理」组内的先后

// task 为 0 = 没有编号，copy_of 为 0 = 来源不明的副本：两个 0 没有关系，不能当成「原会话和副本」。
// 主列表一个任务只占一行：副本收在它的源头下面。源头不在、或两边归档状态不同就单独列，免得哪边都找不到
export function boardOf(items, hit = () => true, flat = false) {
  const top = items.filter((i) => !i.parent);
  const byNum = new Map(top.filter((i) => i.t?.task > 0).map((i) => [i.t.task, i]));
  const copies = new Map();
  const main = [];
  for (const i of top) {
    let src = i;
    for (let n = 0; n < 50 && src?.t?.copy_of != null; n++) src = byNum.get(src.t.copy_of);
    if (!src || src === i || src.t?.copy_of != null || src.kind === 'archived' || i.kind === 'archived') { main.push(i); continue; }
    copies.set(src.session_id, [...(copies.get(src.session_id) || []), i]);
    if (flat) main.push(i);
  }
  const byNew = (a, b) => (b.since || 0) - (a.since || 0);
  const of = (...kinds) => main.filter((i) => kinds.includes(i.kind) && hit(i)).sort(byNew);
  for (const l of copies.values()) l.sort(byNew);
  return { top: main, needAll: main.filter((i) => NEED.includes(i.kind)).length, copies,
    need: of(...NEED).sort((a, b) => NEED.indexOf(a.kind) - NEED.indexOf(b.kind) || byNew(a, b)),
    working: of('working'), stopped: of('stopped'), idle: of('idle'), ended: of('ended'), archived: of('archived') };
}

export const isLive = (kind) => kind === 'working' || kind === 'stuck';
const RULE = { // 每个按钮除了后端给的能力，还要看会话现在的状态
  stop: isLive, redirect: (k) => isLive(k) || k === 'native', finish: (k) => k !== 'archived', unarchive: (k) => k === 'archived', cancel: () => true,
};
export const allowed = (state, item, op) => isV2(state) && hasOp(state, op) && !!item?.t && Array.isArray(item.t.can) && item.t.can.includes(op) && RULE[op](item.kind);
// 现在不能直接说，但可以先排着，等它空下来由 Mac 送。刚操作完、can 还是旧的时候不算（免得刚停下就给出「排队」）
export const canQueue = (state, item) => isV2(state) && hasOp(state, 'queue') && !!item?.t?.can?.includes?.('queue') && !item.t.queued && !item.fresh && item.kind !== 'archived' && !canSay(state, item);
// 取消看回执里的编号就够了，不用等快照：刚排上的这一会儿正是最想反悔的时候。别处排的要后端给 can
export const canCancel = (state, queue, item) => hasOp(state, 'cancel') && !!queue?.op_id && (!!queue.own || allowed(state, item, 'cancel'));
export function canSay(state, item) {
  if (!item || isLive(item.kind) || item.kind === 'archived' || item.kind === 'native') return false;
  return isV2(state) ? !!item.t?.can?.includes?.('say') : LEGACY_SAY.has(item.source);
}

// 底部显示什么，谁优先：找不到 > 离线 > 操作进行中/失败/未知 > 已归档 > 会话状态
export function dockOf({ missing, loaded = true, online, rec, queue, item, state }) {
  if (missing) return 'missing';
  if (!loaded) return 'loading';
  if (!online) return 'offline';
  if (rec && ['run', 'check', 'unknown', 'fail', 'sent'].includes(rec.phase)) return 'op';
  if (!item) return 'gone';
  if (item.kind === 'archived') return 'archived';
  if (queue) return 'queued';
  if (item.kind === 'native') return 'native'; // 能排队的话，卡片下面再加输入框
  if (canQueue(state, item)) return 'queue';
  if (isLive(item.kind)) return 'run';
  return canSay(state, item) ? 'say' : 'readonly';
}

// ── 操作 ──
// 一次操作 rec = { sid, op, text, cid, start, at, live, sig, phase, … }，每个会话（和派活）最多一条。phase：
//   run 已发出在等 → sent 已送到等开工 / queued 排上队了（挪到排队记录里，腾出位置给停止、取消）/ ok 成了 / fail 有结论：没成 / unknown 不知道成没成
// 只有 fail 才可能重来，怎么重来看 retry：same 用原来的编号，new 换新编号，check / none 不能重来。
// 「正在查」（check）只是页面上的样子，不存。start 是这个编号第一次发的时间，同一编号重来不变；at 是这一次的
export const isText = (rec) => rec.op === 'say' || rec.op === 'redirect';
// 还没收尾：所有标签页都显示它，别的操作都不能开始，只能照它给的按钮走
export const pending = (rec) => ['run', 'unknown', 'fail'].includes(rec?.phase);
// 再查也不会有新说法：Mac 说做过但没留下结果、Mac 太旧查不了，或者查到没有也不算数。这时才让人关掉提示，否则这个会话就一直锁着
export const deadEnd = (rec) => rec.phase === 'unknown' && ['unknown', 'old', 'blind'].includes(rec.look);

// Mac 的操作日志只留 30 天，太久以前的查到 none 说明不了没送到。没有时间、时间在未来（改过时钟）的也一样
export const TOO_OLD = 7 * 86400_000;
export const tooOld = (rec, now) => !Number.isFinite(rec.start) || rec.start > now || now - rec.start > TOO_OLD;
// 没收到回应的请求可能还在路上：这么久以内查到 none 先不下结论（页面最多等 60 秒）
export const IN_FLIGHT = 65_000;
const maybeInFlight = (rec, now) => (rec.why === 'net' || rec.why === 'reload') && now - rec.at < IN_FLIGHT;

// 旧 bridge 拒绝时只有一句话。下面是它启动 CLI 之前就会返回的全部拒绝（02c4732 到 b94b628 四个版本相同，一字不差才算），
// 只有这些能证明没送到。其余的（CLI 失败、派活「已经开工…别重派」）都可能已经做了
const OLD_REFUSALS = [
  /^不认识的宿主：[a-z]*$/, /^不认识的角色：[a-z]*$/, /^这个目录不在可派活的仓库里$/, /^任务是空的$/, /^任务太长（最多 8000 字）$/,
  /^办公室里没有这个会话（可能已经结束）$/, /^这个会话不在可派活的仓库里，网页上只能看，不能接着聊$/, /^它还在干这一轮，等它做完或卡住提醒你之后再说$/,
  /^[a-z-]+ 的会话不能从网页续聊，请在它自己的 app 里回复$/, /^消息是空的$/, /^消息太长（最多 8000 字）$/, /^不认识的操作：[a-z]+$/,
];

// 发出去以后收到的东西（status 0 = 断网、超时、没收完整）说明什么。没有明确回执的一律算不知道
export function readReply({ status, body, cid, v2 }) {
  const mine = (r) => !r.op_id || r.op_id === cid;
  if (status >= 200 && status < 300) {
    const d = body?.data;
    if (!d || typeof d !== 'object' || !mine(d)) return { phase: 'unknown', why: 'net' };
    if (d.ok === false) return readReceipt(d);
    return d.ok === true || !v2 ? readReceipt({ ...d, ok: true }) : { phase: 'unknown', why: 'net' };
  }
  const d = body?.detail;
  if (d && typeof d === 'object' && d.ok === false && mine(d)) return readReceipt({ ...d, error: d.error || body.error });
  // 中转说 Mac 不在线，或请求在门口就被挡下（4xx）：肯定没送到，原来的编号还能用
  if (body?.code === 'offline' || (status >= 400 && status < 500 && status !== 408)) return { phase: 'fail', retry: 'same', error: body?.error || `出错了（${status}）` };
  if (!v2 && body?.from === 'mac' && !d && OLD_REFUSALS.some((x) => x.test(body.error))) return { phase: 'fail', retry: 'same', error: body.error || 'Mac 没说原因' };
  return { phase: 'unknown', why: body?.code || 'net' };
}

export function readReceipt(r) {
  // 送到了、或说不准送没送到，却说可以重来：自相矛盾，按不能重来办（页面自己也要防住，不能全靠后端）
  if ('sent' in r && r.sent !== false && (r.retry === 'new_op' || (r.sent === true && r.retry === 'same_op'))) return readReceipt({ ...r, retry: 'check', code: r.code === 'op_running' ? 'raced' : r.code });
  // ok 却明说没送出、或说不准：不能显示成送到了
  if (r.ok && !r.queued && (r.sent === false || r.sent === null)) return { phase: 'fail', receipt: r, code: r.code, error: r.error, retry: 'check' };
  if (r.ok) return { phase: r.queued === true ? 'queued' : 'ok', receipt: r };
  if (r.code === 'op_running' || r.retry === 'same_op') return { phase: 'unknown', why: 'same' }; // 马上去查 op，不能一直说「还在执行」
  if (r.code === 'unknown') return { phase: 'unknown', look: 'unknown', receipt: r };
  return { phase: 'fail', receipt: r, code: r.code, error: r.error || 'Mac 没说原因', retry: r.retry === 'new_op' ? 'new' : r.retry === 'never' ? 'none' : 'check' };
}

// 这句话（say / redirect）到底送没送到：no / yes / unsure。只影响怎么写，能不能重来仍然只看 retry。
// 没有 sent 的旧回执按说不准，只有这几种排队、确认的结果本身就说明没送
const NEVER_SENT = new Set(['queue_full', 'stale', 'cancelled', 'resumes_agents']);
export function deliveryOf(rec) {
  const r = rec.receipt;
  if (rec.op === 'dispatch' && r) return r.ok ? 'yes' : rec.phase === 'fail' && (r.retry === 'new_op' || r.code === 'bad_request') ? 'no' : 'unsure'; // 派活的回执没有 sent
  if (!r) return rec.phase === 'fail' ? 'no' : 'unsure'; // 没有回执的 fail 只有：查到 none、在门口被挡下、旧 bridge 一句话拒绝
  if (typeof r.sent === 'boolean') return r.sent ? 'yes' : 'no';
  return r.sent === undefined && NEVER_SENT.has(r.code) ? 'no' : 'unsure';
}

// 升级前的 bridge 不记启动过哪些编号，所以没有 caps.v=2 时发出去的（capsV2 不是 true，包括没有这个字段的旧记录），
// 升级后查到 none 也说明不了没送到：原编号、新编号都不能替人重发
export const sentBlind = (rec, state) => state?.caps?.v === 2 && rec.capsV2 !== true;
// 没有回执、还留着原编号等着重来的：升级前发的、或放太久了，就改成说不准
export const doubtful = (rec, state, now) => !rec.receipt && rec.phase === 'fail' && (sentBlind(rec, state) || tooOld(rec, now));
export function quarantine(rec, state, now) {
  if (!doubtful(rec, state, now)) return rec;
  const { retry, error, code, none, look, ...kept } = rec;
  return { ...kept, phase: 'unknown', why: sentBlind(rec, state) ? 'upgrade' : 'aged' };
}

// 「查一下」（只读的 op）的回答
export function readLook(q, rec, now) {
  const { cid } = rec;
  if (!q || q.op_id !== cid) return { phase: 'unknown', look: 'error' };
  if (q.state === 'queued') return { phase: 'queued', receipt: { ...q.receipt, ok: true, queued: true, blocked_by: q.blocked_by ?? q.receipt?.blocked_by, other: q.other ?? q.receipt?.other } };
  if (q.state === 'none') {
    if (rec.capsV2 !== true || tooOld(rec, now)) return { phase: 'unknown', look: 'blind' };
    return maybeInFlight(rec, now) ? { phase: 'unknown', look: 'early' } : { phase: 'fail', retry: 'same', none: true };
  }
  if (q.state === 'running') return { phase: 'unknown', look: q.state };
  if (q.state === 'unknown') return { phase: 'unknown', look: q.state, ...(q.receipt && (!q.receipt.op_id || q.receipt.op_id === cid) ? { receipt: q.receipt } : {}) };
  if (q.state === 'done' && q.receipt && (!q.receipt.op_id || q.receipt.op_id === cid)) {
    const res = readReceipt(q.receipt);
    return res.why === 'same' ? { phase: 'unknown', look: 'error' } : res;
  }
  return { phase: 'unknown', look: 'error' };
}

// Mac 查到的会话已经没有一轮在跑
export const haltedBy = (r) => ['stopped', 'idle', 'exited'].includes(r?.final?.run);

// 用户点了「再来一次」该发什么；null = 不能重来。
// 改方向已经停下、只差没发：只补发（say），不再停一次
export function retryOf(rec, now) {
  // 到了新的一轮、或者被取消了：回执虽然说能换编号，也得先放回输入框，人看过再自己发
  if (rec.phase !== 'fail' || rec.code === 'stale' || rec.code === 'cancelled') return null;
  if (rec.retry === 'same') return tooOld(rec, now) ? null : { op: rec.op, again: true }; // again：原来的编号，参数一个都不变
  return rec.retry === 'new' ? { op: rec.op === 'redirect' && haltedBy(rec.receipt) ? 'say' : rec.op, again: false } : null;
}

// 续聊会把之前的子代理带起来、命令可能再跑一遍：发之前要人再点一次头
export const mustAsk = (item) => item?.t?.resumes_agents === true;

// 用户动笔时看到的是哪一轮：轮次、等回答的问题、选择题。不是派出来的会话没有这些，就不核对
export function roundOf(item) {
  if (!item?.t) return null;
  const text = item.t.text || '';
  const q = item.kind === 'wait' ? text.slice(Math.max(0, text.search(/问：/))).trim() : '';
  return { turn: item.t.turn || 0, q, ask: item.ask?.id || '' };
}
// 写好的话还能不能发给现在这一轮。说话：轮次没变、也没有出现别的问题（问题消失了可以发）；
// 改方向会打断它，任何一样变了都不行
export function sameRound(op, then, now) {
  if (!now) return true;
  if (!then || then.turn !== now.turn) return false;
  return op === 'redirect' ? then.q === now.q && then.ask === now.ask : (!now.q || now.q === then.q) && (!now.ask || now.ask === then.ask);
}

// 收到 resumes_agents 该怎么办：真的排上过队、后来才没送成的，那会儿没人在看，只把字还回去（returned）；
// 其他的当面问（ask），但只有回执允许换新编号重来时才问。请求里带了 queue 但没排上的也要问，不能改成排队
export const resumeStep = (rec) => (rec.phase !== 'fail' || rec.code !== 'resumes_agents' ? '' : rec.queued ? 'returned' : rec.retry === 'new' ? 'ask' : '');

// 已经有一句在排队时，任何新的「说」都会被拒（queue_full）：不发，先让人等它送到或取消它。改方向不受影响，停下后 Mac 自己会取消排队的
export const heldByQueue = (queue, op) => op === 'say' && !!queue;

// 一次操作发给 Mac 的参数。排队的以后才送、没人看着，绝不能带 allow_resume；它只能是人当面点的那一次
export function argsOf(rec) {
  if (rec.op === 'dispatch') return { ...rec.args, client_id: rec.cid };
  const args = { session_id: rec.sid, client_id: rec.cid };
  if (isText(rec)) args.text = rec.text;
  if (rec.op === 'say' && rec.queue) args.queue = true;
  else if (isText(rec) && rec.resume === true) args.allow_resume = true;
  if (isText(rec) && Number.isSafeInteger(rec.expect) && rec.expect > 0) args.expect_turn = rec.expect;
  if (rec.op === 'cancel') args.target = rec.target;
  return args;
}

// 回执里必须让人看到的：停了以后还在跑的进程，和 Mac 说不准的事（比如「不能确认没有残留命令」）
export function warnOf(r) {
  const left = (r?.final?.leftover || []).map((x) => x?.command).filter(Boolean);
  const note = typeof r?.final?.note === 'string' ? r.final.note.trim() : '';
  return (left.length ? `还有进程没停：${left.join('、')}。` : '') + (note && !/[。！？.!?]$/.test(note) ? note + '。' : note);
}

// 分步结果只照回执写：[状态, 名字, 补充说明]
export function stepsOf(rec) {
  const second = rec.op === 'redirect' ? '发送新要求' : rec.op === 'finish' ? '归档' : '';
  if (!second || (rec.op === 'finish' && !rec.live)) return [];
  const r = rec.receipt;
  const first = '停下这一轮';
  const got = { no: '', yes: 'ok', unsure: 'unknown' }[deliveryOf(rec)]; // 新要求送没送到看 sent，不从 retry 猜
  if (rec.phase === 'unknown' || rec.phase === 'check') return [['unknown', first], ['unknown', second]].map((x, n) => (n && rec.op === 'redirect' && r ? [got || 'fail', second] : x));
  if (!r) return [];
  const idle = r.interrupted === false && (r.ok || haltedBy(r)); // 停的时候本来就没有一轮在跑
  const halted = idle || r.interrupted === true || haltedBy(r);
  const a = idle ? ['skip', first, '没有在跑的一轮'] : halted ? ['ok', first]
    : r.final?.run === 'running' || r.final?.run === 'waiting' ? ['fail', first] : rec.retry === 'check' ? ['unknown', first] : ['skip', first];
  if (r.ok) return [a, ['ok', second]];
  if (rec.op === 'finish' && r.final) return [a, [r.final.archived ? 'ok' : halted ? 'fail' : 'skip', second]];
  return [a, [rec.op === 'redirect' ? got || (halted ? 'fail' : 'skip') : rec.retry === 'check' ? 'unknown' : halted ? 'fail' : 'skip', second]];
}

// 刚拿到回执、快照还没跟上：先按回执里 Mac 查到的状态显示。快照里这个会话一有变化、或过了 HOLD 就听快照的。
// 只改显示的状态，不动 can：按钮仍然要等后端给
export const HOLD = 30_000;
export const sigOf = (i) => (i ? JSON.stringify([i.kind, i.since, i.t?.turn, i.t?.archived]) : '');
export function overlay(item, rec, now) {
  if (!item || (rec?.phase !== 'ok' && rec?.phase !== 'fail') || rec.sig !== sigOf(item) || now - rec.doneAt > HOLD) return item;
  const f = rec.receipt?.final || {};
  if (f.archived) return { ...item, kind: 'archived', fresh: true };
  if (rec.phase === 'ok' && rec.op === 'unarchive') return { ...item, kind: kindOf({ ...item.t, archived: false }), fresh: true };
  if (haltedBy(rec.receipt) && isLive(item.kind)) { // 失败了也可能已经停下（改方向、停下并归档只成了一半）
    return rec.receipt.interrupted ? { ...item, kind: 'stopped', since: f.checked_at || item.since, t: { ...item.t, outcome: 'stopped', by: 'remote' }, fresh: true }
      : { ...item, kind: 'idle', fresh: true };
  }
  return item;
}

// 会话在等文字回答时，问题是哪一条：子代理还在跑的话，问题后面可能又有工具步骤。找不到就返回 -1。
// look = 只是「需要你处理」、没有问题：不往前找，免得把早先答过的问题翻出来
export function askIndex(msgs, look = false) {
  if (!look) for (let i = msgs.length - 1; i >= 0 && msgs[i].who !== 'you'; i--) if (msgs[i].who === 'agent' && /(^|\n)\s*问：/.test(msgs[i].text || '')) return i;
  return msgs.length && msgs[msgs.length - 1].who === 'agent' ? msgs.length - 1 : -1;
}

// ── 存在浏览器里的东西 ──
// 操作、草稿、排队各一张表，一条记录一个键，存的就是唯一的一份：每次都现读现写，不在内存里留副本，多个标签页才不会互相覆盖。
// 键是任意字符串拼在前缀后面，#/c/__proto__、#/c/new 这种会话 id 不会撞到别的东西
export const NEW = 'new'; // 派活
export const boxOf = (sid) => 'c:' + sid; // 一个会话
export function tableOf(storage, prefix) {
  const get = (id) => { try { return JSON.parse(storage().getItem(prefix + id)); } catch { return null; } };
  return {
    get,
    // 写完读回来一致才算存好
    put(id, v) { try { const s = JSON.stringify(v); storage().setItem(prefix + id, s); return storage().getItem(prefix + id) === s; } catch { return false; } },
    del(id) { try { storage().removeItem(prefix + id); return storage().getItem(prefix + id) === null; } catch { return false; } },
    ids() { try { const s = storage(); return Array.from({ length: s.length }, (_, i) => s.key(i)).filter((k) => k?.startsWith(prefix)).map((k) => k.slice(prefix.length)); } catch { return []; } },
  };
}
export const dbOf = (storage) => ({ ops: tableOf(storage, 'office.op:'), drafts: tableOf(storage, 'office.draft:'), queues: tableOf(storage, 'office.queue:') });

// 草稿 { text, round }：round 是动笔时看到的那一轮
export const draftOf = (db, box) => db.drafts.get(box)?.text || '';
// 证明没送到的话放回草稿。已经有别的字就接在前面，两段都没送出去，合在一起也不会重发；轮次按放回来的那句算
function putBack(db, box, text, round) {
  const now = draftOf(db, box);
  if (!text || now.trim() === text) return true;
  return db.drafts.put(box, { text: now.trim() ? `${text}\n\n${now}` : text, round: round || null });
}

export const stampOf = (rec) => (rec ? `${rec.cid}|${rec.phase}|${rec.look || ''}` : '');
// 开始一次操作：存好记录（原文在里面）→ 删掉草稿，都成了才能发请求。expect 是点按钮时看到的记录、useDraft 是这次发的就是草稿，
// 对不上说明别的标签页先动了手。返回 ok / moved / unsaved（浏览器存不下：一个请求都不能发）
export function begin(db, box, rec, { expect, useDraft }) {
  const old = db.ops.get(box);
  const draft = db.drafts.get(box);
  if (stampOf(old) !== expect || (useDraft && (draft?.text || '').trim() !== rec.text)) return 'moved';
  if (db.ops.put(box, rec) && (!useDraft || db.drafts.del(box))) return 'ok';
  if (old) db.ops.put(box, old); else db.ops.del(box);
  return 'unsaved';
}

// 一次操作有了说法（回执，或者查到的结果）。同一个编号的结论只认第一次，含糊的说法不能盖掉明确的；不该处理就返回 null。
// 返回 { rec, quiet, copy, q }：q 说明操作开始时排着的那句怎么了（back 放回了草稿 / cut 只有前 200 字没法放回 / lost 没存下）
export function applyResult(db, box, cid, res, state, now) {
  const old = db.ops.get(box);
  if (!old || old.cid !== cid || !pending(old) || (old.phase === 'fail' && (old.receipt || res.phase === 'unknown'))) return null;
  const { look, note, warn, none, error, code, retry, receipt: had, ...kept } = old;
  const receipt = had?.queued === true ? undefined : had; // 排队回执（sent:false）只说明当时在排队，之后可能已经开始送了，不能当结论
  if (res.none && (receipt || old.queued)) res = { phase: 'unknown', look: 'unknown' }; // Mac 已经给过回执、或排上过队：它后来说没有记录，证明不了没送到
  if (res.phase === 'unknown' && receipt) kept.receipt = receipt; // 只是没查到新说法时，已经拿到的回执不能丢
  const rec = quarantine({ ...kept, ...res, doneAt: now }, state, now); // 等回应的时候 Mac 可能正好升级了
  const r = rec.receipt;
  const out = { rec, quiet: old.why === 'quiet', q: '' };
  let keep = true;
  // 停下之前 Mac 先取消了排队的那句：只认操作开始时记下的那一句，之后新排的不动
  const back = (q) => {
    const own = db.queues.get(rec.sid);
    const kept2 = q.cut || putBack(db, box, q.text, q.round);
    if (own?.rec?.cid === q.op_id && kept2) db.queues.del(rec.sid);
    out.dropped = q.op_id;
    out.q = q.cut ? 'cut' : kept2 ? 'back' : 'lost';
  };
  if (rec.phase === 'queued') {
    rec.queued = true;
    delete rec.receipt; // 同上；从快照里认出来的没有 queued 字段，所以在这里就去掉
    keep = !db.queues.put(rec.sid, { rec, blocked_by: r.blocked_by, other: r.other || null });
    if (keep) Object.assign(rec, { phase: 'unknown', look: 'running' }); // 存不下就还留在这里，过会儿再查
  } else if (rec.op === 'cancel' && rec.phase === 'ok') { keep = false; back(rec.q); } else if (rec.op === 'cancel' && rec.code === 'already_sent') keep = false;
  else if (rec.phase === 'ok' && rec.op === 'dispatch') keep = false;
  else if (rec.phase === 'ok' && isText(rec)) {
    out.copy = !rec.v2 && r.copy && r.session_id !== rec.sid ? r.session_id : '';
    out.done = true;
    // 明确送到的记录留一会儿，别的标签页也看得到
    if ((rec.v2 || r.sent === true) && !out.quiet) rec.phase = 'sent'; else keep = false;
  } else if (rec.phase === 'ok') rec.note = rec.op === 'unarchive' ? '已恢复，回到列表了。' : r.interrupted !== false ? '' : rec.op === 'stop' ? '它已经做完了，没有被停下。' : rec.live ? '归档的时候它已经做完了，没有被停下。' : '';
  if (r?.queue_cancelled && rec.q && !rec.qDone && rec.op !== 'cancel') { back(rec.q); rec.qDone = true; }
  const say = r?.ok && !rec.queued ? warnOf(r) : '';
  if (say) Object.assign(rec, { note: (rec.note || '') + say, warn: true });
  if (keep) db.ops.put(box, rec); else db.ops.del(box);
  return out;
}

// 排着的那句有了最终说法：搬回操作记录，再按平常那套处理。这个会话有没收尾的操作就先等着，不盖掉它
export function applyQueued(db, box, sid, cid, res, state, now) {
  const q = db.queues.get(sid);
  if (q?.rec?.cid !== cid || pending(db.ops.get(box)) || !db.ops.put(box, { ...q.rec, phase: 'unknown' })) return null;
  db.queues.del(sid);
  return applyResult(db, box, cid, res, state, now);
}

// 收起提示。原文这时才离开记录：能证明没送到的放回草稿（放不回去就不收），其余的不放回，免得随手又发一遍。返回 null = 不能收
export function closeOp(db, box, cid) {
  const rec = db.ops.get(box);
  if (rec?.cid !== cid || !(rec.phase === 'fail' || deadEnd(rec))) return null;
  const got = isText(rec) || rec.op === 'dispatch' ? deliveryOf(rec) : '';
  if (got === 'no' && !putBack(db, box, rec.text, rec.round)) return null;
  db.ops.del(box);
  return { rec, got };
}

// 没人在等的 run（发它的标签页关了）：不知道成没成。记录还没收尾时草稿里不该有同一段字（存完记录、删草稿之前标签页就没了）
export function adopt(db, box, rec) {
  const next = { ...rec, phase: 'unknown', why: rec.why || 'reload' };
  db.ops.put(box, next);
  if (draftOf(db, box).trim() === rec.text) db.drafts.del(box);
  return next;
}

// 旧版把整张表存成一个键：操作在 sessionStorage，草稿和排队在 localStorage。拆成一条一个键，存好一条才删一条
export function migrate(db, session, local) {
  const each = (storage, key, take) => {
    try {
      const all = JSON.parse(storage().getItem(key));
      if (!all || typeof all !== 'object') return;
      const left = Object.entries(all).filter(([id, v]) => !take(id, v));
      if (left.length) storage().setItem(key, JSON.stringify(Object.fromEntries(left))); else storage().removeItem(key);
    } catch { /* 读不了就留着，下次再搬 */ }
  };
  const drop = new Map();
  each(session, 'office.ops', (id, v) => {
    if (!v?.cid || !v.phase) return true;
    const box = v.op === 'dispatch' ? NEW : boxOf(id);
    if (v.text) drop.set(box, v.text);
    const rec = { ...v, start: v.start ?? v.at, phase: ['check', 'again'].includes(v.phase) ? 'run' : v.phase };
    return db.ops.get(box) ? db.ops.get(box).cid === v.cid : db.ops.put(box, rec);
  });
  each(local, 'office.drafts', (id, text) => typeof text !== 'string' || !text || text.trim() === drop.get(boxOf(id)) || !!db.drafts.get(boxOf(id)) || db.drafts.put(boxOf(id), { text, round: null }));
  each(local, 'office.queues', (id, q) => !q?.rec?.cid || !!db.queues.get(id) || db.queues.put(id, { ...q, rec: { ...q.rec, start: q.rec.start ?? q.rec.at } }));
}

// ── 选择题 ──
// Claude 的答案长这样：… "题目"="选项", "题目"="选项A, 选项B". …  对得上选项才打勾，对不上就把原文给人看
export function pickedOf(questions, answer) {
  return (questions || []).map((q) => {
    const start = (answer || '').indexOf(`"${q.question}"="`);
    if (!q.question || start < 0) return null;
    const m = answer.slice(start + q.question.length + 4).match(/^([\s\S]*?)"(?=[.,\s]|$)/);
    if (!m) return null;
    const labels = (q.options || []).map((o) => o.label);
    if (labels.includes(m[1])) return { labels: [m[1]] };
    const parts = m[1].split(/,\s*/);
    return q.multi && parts.every((p) => labels.includes(p)) ? { labels: parts } : { text: m[1] };
  });
}

// 题目、选项、答案都来自外面：只经 h(tag, attrs, ...文字) 放进去，不当 HTML 也不当 markdown。
// 只读，所以不画单选框。waiting = 快照也说它正停在这道题上
export function askView(m, h, icon, waiting) {
  const qs = Array.isArray(m.questions) ? m.questions : [];
  const state = m.state || (m.open ? 'open' : 'expired');
  const answered = state === 'answered';
  const picked = answered ? pickedOf(qs, m.answer) : [];
  const parsed = picked.length > 0 && picked.every(Boolean);
  const right = answered ? '已在 Mac 上回答' : state === 'expired' ? '没有回答' : !waiting ? '还没读到答案' : `共 ${qs.length} 题`;
  return h('section', { class: 'oc-q oc-in' + (state === 'open' && waiting ? ' now' : ''), 'aria-label': '选择题' },
    h('header', {}, icon(answered ? 'i-check' : 'i-lock'), state === 'open' && waiting ? '选择题，网页上只能看' : '选择题', h('span', {}, right)),
    qs.length ? qs.map((q, n) => h('section', {},
      h('p', { class: 'kind' }, [`第 ${n + 1} 题`, q.header, q.multi ? '可选多个' : '选一个'].filter(Boolean).join(' · ')),
      h('h4', {}, q.question || ''),
      h('ol', {}, (q.options || []).map((o, k) => {
        const on = !!picked[n]?.labels?.includes(o.label);
        return h('li', { class: on ? 'picked' : null }, h('i', { 'aria-hidden': 'true' }, on ? '✓' : String.fromCharCode(65 + k)),
          h('span', {}, o.label || '', on && h('span', { class: 'oc-vh' }, '（已选）'), o.description && h('small', {}, o.description)));
      })),
      picked[n]?.text && h('p', { class: 'own' }, `自己写的答案：${picked[n].text}`)))
      : h('section', {}, h('p', { class: 'own' }, m.text || '题目没读到，请去 Mac 上看。')),
    answered && !parsed && h('footer', {}, m.answer ? `Mac 上的回答：${m.answer}` : '已经回答，但没读到答案内容。'),
    state === 'expired' && h('footer', {}, '这道题没有回答，已经失效。'),
    state === 'open' && waiting && h('footer', {}, '在 Mac 上还可以选「其他」，自己写答案。选完后这里会自动更新。'));
}
