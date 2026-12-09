// 我的办公室：轮询 /api/office/state 看状态，经 /api/office/call 让 Mac 列目录、派活、续聊、读对话。
// 以一个个对话为中心：#/ 列表，#/c/<id> 对话，#/new?dir= 新对话（派活）。
// agent 写的东西（任务、回复、目录名）一律 textContent 放进页面，不当 HTML；回复的 markdown 见 md.js。
import { parseMd, render } from './md.js?v=2'; // 改 md.js / chat.js 时把这里的版本号也加一，免得浏览器拿旧缓存
import { messageIds, claimLocal, baseFor, arrived, parseHash, sourceOf, isV2, hasOp, itemsOf, NEED, boardOf, isLive, allowed, canSay, canQueue, canCancel, dockOf,
  readReply, readLook, haltedBy, retryOf, stepsOf, sigOf, overlay, HOLD, askIndex, askView, needsLook, unseen, mustAsk, resumeStep, heldByQueue, argsOf, warnOf,
  deliveryOf, quarantine, isText, pending, deadEnd, IN_FLIGHT, roundOf, sameRound,
  NEW, boxOf, dbOf, draftOf, stampOf, begin, applyResult, applyQueued, closeOp, adopt, migrate, roleZh, castOf, rolesFor, plainDown, hostOk, fitPick } from './chat.js?v=8';
import { nextWord, itemTitle, summary, relabel } from './stats.js?v=1';

const HOSTS = [['claude', 'Claude'], ['cursor', 'Cursor'], ['dsh', 'DSH']];
const SOURCE = { 'claude-code': 'Claude', cursor: 'Cursor', dsh: 'DSH', codex: 'Codex' };
const SOURCE_AV = { 'claude-code': 'C', cursor: 'Cu', dsh: 'D', codex: 'Co' };
const DOT = { wait: 'wait', native: 'native', stuck: 'stuck', crashed: 'crashed', done: 'done', stopped: 'stopped', working: 'work', idle: 'idle', ended: 'ended', archived: 'archived' };
const WORD = { wait: '等你回答', native: '要去 Mac 上选', stuck: '卡住', crashed: '异常退出', done: '做完待看', stopped: '已停止', working: '工作中', idle: '闲着', ended: '已结束', archived: '已归档' };
const RECENT = 'office.recentDirs';
// 截断提示按 Mac 回的原因说；旧 bridge 不给原因时不写具体条数
const TRUNC = { count: '更早的记录省略了，只显示最近 200 条', bytes: '对话太长，更早的部分省略了', read: '记录文件太大，更早的部分没读', other: '更早的记录省略了' };
const DESK = matchMedia('(min-width: 900px)');

const $ = (id) => document.getElementById(id);
function el(tag, attrs = {}, ...kids) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (v == null || v === false) continue;
    if (k === 'class') n.className = v; else if (k.startsWith('on')) n.addEventListener(k.slice(2), v); else n.setAttribute(k, v === true ? '' : v);
  }
  for (const k of kids.flat()) if (k != null && k !== false) n.append(k instanceof Node ? k : String(k));
  return n;
}
function icon(id, cls) {
  const s = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  s.setAttribute('aria-hidden', 'true');
  if (cls) s.setAttribute('class', cls);
  const u = document.createElementNS('http://www.w3.org/2000/svg', 'use');
  u.setAttribute('href', '#' + id);
  s.append(u);
  return s;
}

// 登录后回到原来那段对话：next 固定以 /office/ 开头，后面只拼 hash，跳不出本站
let leaving = false;
function toLogin() { if (leaving) return; leaving = true; location.href = '/login?next=' + encodeURIComponent('/office/' + location.hash); }

// 发一次请求，把收到的原样交回：status 0 = 没收到完整的回应（断网、超时、页面被系统挂起）
async function post(op, args) {
  try {
    const r = await fetch('/api/office/call', { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ op, args }), signal: AbortSignal.timeout?.(60_000) });
    if (r.status === 401) { toLogin(); return { status: 401, body: { error: '先登录' } }; }
    return { status: r.status, body: await r.json() };
  } catch { return { status: 0, body: null }; }
}
// 只读的请求（目录、对话、查结果）：没成就抛出来，code 说明是哪一种没成
async function call(op, args = {}) {
  const { status, body } = await post(op, args);
  if (status === 200 && body?.data) return body.data;
  throw Object.assign(new Error(body?.error || (status ? `出错了（${status}）` : '网络不通')), { code: body?.detail?.code || body?.code });
}

const ago = (sec) => {
  const s = Math.max(0, Math.round(Date.now() / 1000 - sec));
  return s < 60 ? `${s}秒` : s < 3600 ? `${Math.floor(s / 60)}分钟` : s < 86400 ? `${Math.floor(s / 3600)}小时` : `${Math.floor(s / 86400)}天`;
};
// transcript 的 at 是 ISO 时间（Claude 的 jsonl），也可能是秒或毫秒数、或空
function when(at) {
  const ms = typeof at === 'number' ? (at < 1e12 ? at * 1000 : at) : Date.parse(at);
  if (!ms) return '';
  const d = new Date(ms);
  const hm = `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
  return d.toDateString() === new Date().toDateString() ? hm : `${d.getMonth() + 1}/${d.getDate()} ${hm}`;
}
// 名牌是「cc·仓库」：worktree 的目录名（funny-chandrasekhar-…）认不出是哪个项目，仓库名才认得出
const repoOf = (a) => (a.label || '').split('·')[1] || (a.cwd || '').split('/').filter(Boolean).pop() || a.label || '';
const wtOf = (a) => { const m = (a.cwd || '').match(/\/(?:\.claude\/)?worktrees\/([^/]+)/); return m ? m[1] : ''; };
const day = (sec) => { if (!(sec > 0)) return ''; const d = new Date(sec * 1000); return `${d.getMonth() + 1}月${d.getDate()}日`; };
const firstLine = (s) => (s || '').split('\n').map((l) => l.trim()).find(Boolean) || '';
// 标题是对话固定的名字：任务优先，没有就用当前在做的事、结果第一行、仓库名
const titleOf = (a) => firstLine(a.task) || firstLine(a.line) || firstLine(a.outcome) || repoOf(a) || '（没有任务）';
const tilde = (p) => (p || '').replace(/^\/(?:Users|home)\/[^/]+/, '~');
const stripStuck = (s) => (s || '').replace(/^卡住[:：]\s*/, '');
const desk = () => DESK.matches;
// 没有内容可看时怎么说；有内容就是空串
const blankOf = (a) => (a?.t && a.kind === 'wait' && !a.t.text ? '它在等你，但这里看不到问题，请去 Mac 上看。' : unseen(a?.t) ? (a.kind === 'native' ? '它在等你，但这里看不到题目，请去 Mac 上看。' : '这里看不到回复内容。') : '');
const numOf = (a) => (a.t?.task > 0 ? `#${a.t.task}` : ''); // 0 = 没有编号
const wordOf = (a) => (a.kind === 'wait' && needsLook(a.t) ? '需要你处理' : WORD[a.kind] || a.kind);
const srcName = (a) => SOURCE[a?.source] || a?.source || '';
const ime = (e) => e.isComposing || e.keyCode === 229; // 输入法选字时的按键；Safari 收尾那一下只有 229

// ── 状态 ──
let office = { online: false, state: null };
let items = [];
let loaded = false;
let lastBoard = '';
let lastBanner = '';
let idleOpen = false;
let endedAll = false;
let archOpen = false;
let archShown = 10;
const copiesOpen = new Set();
let query = '';

let refreshing = false;
async function refresh() {
  if (refreshing || leaving) return; // 网慢时上一次还没回，不叠请求
  refreshing = true;
  try {
    const r = await fetch('/api/office/state', { cache: 'no-store' });
    if (r.status === 401) { toLogin(); return; }
    office = await r.json();
  } catch { office = { ...office, online: false, fetchFailed: true }; } finally { refreshing = false; }
  loaded = true;
  items = itemsOf(office.state);
  renderNet();
  await tend();
  renderAll();
}

function renderNet() {
  const n = $('net');
  n.dataset.on = office.online ? 'yes' : 'no';
  n.textContent = office.online ? 'Mac 在线' : 'Mac 离线';
  let b = null;
  if (!office.online) {
    b = ['', office.fetchFailed ? '连不上网站，等网络恢复会自动重试。'
      : office.seen ? `Mac 上次连上是 ${ago(office.seen / 1000)}前。下面是那时候的状态；所有操作都要等它回来。` : 'Mac 还没连上过：在 Mac 上启动 agent-office 的 bridge。'];
  } else if (office.state?.stale) b = ['warn', 'Mac 在线，但 agent-office 窗口没在运行：下面是它停下前的状态，派活要等它重新打开。'];
  else if (office.stateError) b = ['', office.stateError];
  const key = JSON.stringify(b);
  if (key === lastBanner) return;
  lastBanner = key;
  $('banners').replaceChildren(...(b ? [el('div', { class: 'oc-banner ' + b[0], role: 'status' }, b[1])] : []));
}

// 这个会话现在的样子；刚操作完、快照还没跟上时按回执显示
function findItem(id) {
  return overlay(rawItem(id), db.ops.get(boxOf(id)), Date.now()) || (seed?.id === id ? seed.agent : null);
}
const v2 = () => isV2(office.state);

function renderBoard() {
  const sel = desk() && chat ? chat.id : '';
  const shown = items.map((a) => overlay(a, db.ops.get(boxOf(a.session_id)), Date.now()));
  const cut = office.state?.truncated?.archived || 0;
  const key = JSON.stringify([loaded, shown, cut, db.queues.ids(), Math.floor(Date.now() / 60000), query, idleOpen, endedAll, archOpen, archShown, [...copiesOpen], sel]);
  if (key === lastBoard) return; // 没变就不重画，滚动位置和点按不受打扰
  lastBoard = key;
  const q = query.trim().toLowerCase();
  const hit = (a) => !q || [titleOf(a), repoOf(a), wtOf(a), roleZh(a), a.role || '', numOf(a)].some((s) => s.toLowerCase().includes(q));
  const b = boardOf(shown, hit, !!q);
  const { top } = b;
  const current = top.filter((a) => a.kind !== 'ended' && a.kind !== 'archived').length;
  $('sum').textContent = current ? `${current} 个会话${b.needAll ? ` · ${b.needAll} 个要你处理` : ''}` : '你的 Mac 上的 agent 会话';
  $('searchBox').hidden = top.length <= 8;
  const ph = v2() ? '搜任务或仓库，归档的也搜' : '搜任务或仓库';
  $('q').placeholder = ph;
  $('q').setAttribute('aria-label', ph);
  const row = (a) => {
    const subs = shown.filter((s) => s.parent === a.session_id);
    const own = b.copies.get(a.session_id) || [];
    const out = [listRow(a, subs, sel, own.length)];
    if (!own.length || q) return out;
    const open = copiesOpen.has(a.session_id) || own.some((x) => x.session_id === sel);
    const n = own.filter((x) => NEED.includes(x.kind)).length;
    out.push(el('button', { type: 'button', class: 'oc-gh kid', 'data-k': 'copies:' + a.session_id, 'aria-expanded': String(open),
      onclick: () => { if (copiesOpen.has(a.session_id)) copiesOpen.delete(a.session_id); else copiesOpen.add(a.session_id); renderBoard(); } },
    `旧副本 ${own.length}${n ? ` · ${n} 份要处理` : ''}`, el('span', { class: 'tog' }, open ? '收起' : '展开')));
    if (open) out.push(...own.map((x) => listRow(x, [], sel, 0, true)));
    return out;
  };
  const group = (title, list, cls = '') => list.length && out.push(el('h3', { class: 'oc-gh' + cls }, title + ' ', el('b', {}, list.length)), list.map(row));
  const fold = (title, list, open, toggle) => out.push(el('button', { type: 'button', class: 'oc-gh', 'data-k': title, 'aria-expanded': String(open), onclick: toggle },
    title + ' ', el('b', {}, list.length), el('span', { class: 'tog' }, open ? '收起' : '展开')));
  const more = (k, n, fn) => out.push(el('button', { type: 'button', class: 'oc-more', 'data-k': k, onclick: fn }, `再看 ${n} 条`));
  const out = [];
  group('需要你处理', b.need, ' need');
  group('进行中', b.working);
  group('已停止', b.stopped);
  // 闲着的往往上百个：默认收起，要找再展开（搜索时直接展开）
  if (b.idle.length) {
    const open = idleOpen || !!q;
    fold('闲着', b.idle, open, () => { idleOpen = !idleOpen; renderBoard(); });
    if (open) out.push(b.idle.map(row));
  }
  if (b.ended.length) {
    const list = endedAll || q ? b.ended : b.ended.slice(0, 10);
    out.push(el('h3', { class: 'oc-gh' }, '已结束 ', el('b', {}, b.ended.length)), list.map(row));
    if (list.length < b.ended.length) more('ended-more', b.ended.length - list.length, () => { endedAll = true; renderBoard(); });
  }
  if (b.archived.length) {
    const open = archOpen || !!q;
    fold('已归档', b.archived, open, () => { archOpen = !archOpen; renderBoard(); });
    if (open) {
      const list = q ? b.archived : b.archived.slice(0, archShown);
      out.push(list.map(row));
      if (list.length < b.archived.length) more('arch-more', Math.min(10, b.archived.length - list.length), () => { archShown += 10; renderBoard(); });
      else if (cut > 0) out.push(el('p', { class: 'oc-gnote' }, `还有 ${cut} 个更早归档的没列出来，也搜不到。用原来的链接还能打开。`));
    }
  }
  if (!loaded) out.push(el('p', { class: 'oc-center' }, '读取中…'));
  else if (!top.length) {
    out.push(el('div', { class: 'oc-center' }, el('h3', {}, '办公室里现在没人'), '派个活，它会出现在这里。', el('br'),
      el('button', { type: 'button', class: 'oc-ghost solid', onclick: () => go('#/new') }, icon('i-plus'), '新对话')));
  } else if (!out.length) {
    out.push(el('div', { class: 'oc-center' }, el('h3', {}, `没找到「${query.trim()}」`), cut > 0 ? `换个词，或者清空搜索。还有 ${cut} 个更早归档的不在搜索范围里。` : '换个词，或者清空搜索。'));
  }
  // 重画会换掉正拿着焦点的那一行：记下是谁，画完还给它
  const f = $('groups').contains(document.activeElement) ? document.activeElement.dataset.k : '';
  $('groups').replaceChildren(...out.flat(2));
  if (f) focusRow(f);
}
function focusRow(k) { for (const n of $('groups').querySelectorAll('[data-k]')) if (n.dataset.k === k) { n.focus({ preventScroll: false }); return true; } return false; }

function listRow(a, subs, sel, copies = 0, kid = false) {
  const off = a.kind === 'ended' || a.kind === 'archived';
  const isCopy = a.t?.copy_of != null;
  const meta = [numOf(a), roleZh(a), repoOf(a), wtOf(a), a.source !== 'claude-code' && srcName(a), a.t?.turn > 1 && `第 ${a.t.turn} 轮`,
    isCopy && a.t.at > 0 && `${day(a.t.at)}分出`, copies > 0 && `有 ${copies} 份旧副本`, queueOf(a.session_id, a) && '有一句在排队', a.kind === 'ended' && canSay(office.state, a) && '可以接着聊'].filter(Boolean).join(' · ');
  const said = blankOf(a) || a.outcome || a.line || '';
  const pv2 = (cls, lead, text) => el('span', { class: 'pv ' + cls }, lead && el('span', { class: 'lead' }, lead), text);
  let pv = null;
  if (a.kind === 'wait') pv = pv2('wait', wordOf(a) + '：', said.replace(/^(需要你处理|问)[：:\s]*/, ''));
  else if (a.kind === 'native') {
    const qs = a.ask?.questions || [];
    pv = pv2('wait', '去 Mac 上选：', qs[0]?.question ? qs[0].question + (qs.length > 1 ? ` 等 ${qs.length} 题` : '') : said);
  } else if (a.kind === 'stuck') pv = pv2('stuck', '卡住：', stripStuck(a.status));
  else if (a.kind === 'crashed') pv = pv2('stuck', '异常退出：', firstLine(said));
  else if (a.kind === 'done') pv = pv2('done', '做完待看：', said);
  else if (a.kind === 'stopped') pv = pv2('', '', `${STOPPED_BY[a.t?.by] || '停了'}，还没做完`);
  else if (a.kind === 'working') {
    const todos = a.todos || [];
    const k = todos.filter((t) => t.state === 'done').length;
    const running = subs.filter((s) => s.group === 'working').length;
    pv = pv2('', '', [firstLine(a.status), todos.length && `第 ${Math.min(k + 1, todos.length)}/${todos.length} 步`, running && `${running} 个子任务在跑`].filter(Boolean).join(' · '));
  }
  return el('button', { type: 'button', class: 'oc-row' + (a.kind === 'idle' || off ? ' dimmed' : '') + (kid ? ' kid' : ''), 'data-k': a.session_id, 'aria-current': sel === a.session_id ? 'page' : null,
    onclick: () => go('#/c/' + encodeURIComponent(a.session_id)) },
  el('i', { class: 'dot ' + DOT[a.kind], role: 'img', 'aria-label': wordOf(a) }),
  el('span', { class: 't1' }, isCopy && el('span', { class: 'oc-tag' }, '副本'), titleOf(a)),
  el('time', {}, a.since > 0 ? ago(a.since) : ''),
  meta && el('span', { class: 'meta' }, meta), pv,
  a.t?.resumes_agents === true && el('span', { class: 'meta' }, '之前的子代理可能会恢复'));
}
const STOPPED_BY = { remote: '你远程停的', local: '在 Mac 上停的' };

// ── 路由：#/ 列表，#/c/<id> 对话，#/new?dir= 新对话 ──
let routeKey = '';
// 本页 push 的历史都带 {oc:1}：返回按钮据此决定是 history.back() 还是回到列表（从分享链接直接打开时不离开站点）
function go(hash) { if (location.hash === hash) return; history.pushState({ oc: 1 }, '', hash); route(); }
function back() { if (history.state?.oc) history.back(); else go('#/'); }
function route() {
  const r = parseHash(location.hash);
  const was = document.body.dataset.view === 'chat' ? chat?.id : '';
  const key = `${r.view}|${r.id || r.dir || ''}|${desk()}`;
  if (key === routeKey) return;
  routeKey = key;
  closeSheet(false);
  document.body.dataset.view = r.view;
  if (r.view === 'chat') openChat(r.id); else closeChat();
  if (r.view === 'new' || (desk() && r.view !== 'stats')) enterNew(r.view === 'new' ? r.dir : '');
  if (r.view === 'stats') loadStats();
  renderBoard();
  if (r.view === 'stats') $('statsTitle').focus({ preventScroll: true });
  if (r.view === 'chat' && r.id !== was) $('chatTitle').focus({ preventScroll: true });
  else if (r.view === 'list' && was) focusRow(was);
}

// ── 统计（#/stats）：Mac 上 `agent-office stats --json`，加上每条提醒「真卡了 / 没卡」 ──
let stats = { days: 7, r: null, seq: 0 };
function statDays() {
  $('statDays').replaceChildren(...[[7, '最近 7 天'], [30, '最近 30 天']].map(([d, t]) =>
    el('button', { type: 'button', class: 'oc-pk', 'aria-pressed': String(stats.days === d), onclick: () => { if (stats.days !== d) { stats.days = d; loadStats(); } } }, t)));
}
async function loadStats() {
  statDays();
  const err = $('statErr');
  err.hidden = true;
  if (!hasOp(office.state, 'stats') && office.state) {
    $('statBody').replaceChildren(el('p', { class: 'oc-center' }, 'Mac 上的 agent-office 还不支持统计，更新以后再来。'));
    return;
  }
  if (!stats.r) $('statBody').replaceChildren(el('p', { class: 'oc-center' }, '读取中…'));
  const seq = ++stats.seq;
  try {
    const r = await call('stats', { days: stats.days });
    if (seq !== stats.seq) return;
    stats.r = r;
    drawStats();
  } catch (e) {
    if (seq !== stats.seq) return;
    err.textContent = '读不到统计：' + e.message;
    err.hidden = false;
    if (!stats.r) $('statBody').replaceChildren();
  }
}
function drawStats() {
  const r = stats.r;
  const items = r.items || [];
  const list = items.map((it) => {
    const pick = (label, text, cls) => el('button', { type: 'button', class: 'oc-ghost ' + cls, 'aria-pressed': String(it.label === label),
      onclick: () => mark(it.id, it.label === label ? 'clear' : label) }, text);
    return el('li', { class: 'oc-it' },
      el('div', { class: 't' }, el('b', {}, itemTitle(it)), el('span', {}, when(it.at) + (it.repo ? ' · ' + it.repo : ''))),
      it.task && el('div', { class: 's' }, it.task),
      el('div', { class: 's' }, nextWord(it.next)),
      el('div', { class: 'a', role: 'group', 'aria-label': '当时卡住了吗' }, pick('real', '真卡了', 'real'), pick('fine', '没卡', 'fine')));
  });
  $('statBody').replaceChildren(
    el('dl', { class: 'oc-sum' }, summary(r).map(([t, num, note]) => el('div', {}, el('dt', {}, t), el('dd', {}, num), note && el('small', {}, note)))),
    el('h3', { class: 'oc-gh' }, '要你判断的 ', el('b', {}, items.length)),
    items.length ? el('ul', { class: 'oc-its' }, list) : el('p', { class: 'oc-gnote' }, '这段时间没有「没进展」提醒，也没有红圈。'));
}
async function mark(id, label) {
  const old = stats.r.items.find((it) => it.id === id)?.label;
  const seq = stats.seq;
  stats.r = relabel(stats.r, id, label);
  drawStats();
  const { status, body } = await post('label', { id, label });
  if (status === 200 && body?.data) return;
  // Undo only this click, and only on the report it was made on: other
  // clicks since may have been saved, and a new load already shows the Mac.
  if (seq === stats.seq) { stats.r = relabel(stats.r, id, old ?? 'clear'); drawStats(); }
  $('statErr').textContent = '没记上：' + (body?.error || (status ? `出错了（${status}）` : '网络不通'));
  $('statErr').hidden = false;
}

// ── 操作：说话、停止、改方向、归档、恢复、派活 ──
// 记录、草稿、排队都在 localStorage 里现读现写（规则和形状见 chat.js），这里只管界面、锁和发请求。
const db = dbOf(() => window.localStorage);
migrate(db, () => window.sessionStorage, () => window.localStorage);
const locals = new Map(); // 会话 → 已经送出、等记录里出现的气泡
const panels = new Map(); // 会话 → 打开着的「改方向」输入框，值是打开时的轮次 { live, round }
const bubbled = new Set(); // 已经放过气泡的编号
const ours = new Set(); // 这个标签页正在发的编号
const visited = new Set(); // 这个标签页看过的：刚打开一个会话时，没说准的先查一次。别的会话、打开以后才超时的，都等人点
const toCheck = new Set(); // 能查就马上查的编号
const looking = new Map(); // 正在查的编号 → 是不是悄悄查
const lookedAt = new Map(); // 编号 → 上次查的时间
const unqueued = new Set(); // 已经知道不在排队的编号：快照还没跟上时别再当成排队
const QUIET = 120_000; // 说是送到了、这么久还没开工，就当不确定
const CHECK_FIRST = ['disconnected', 'net', 'same', 'upgrade', 'aged']; // 这几种说不准的，能查就马上先查
const UNSAVED = '浏览器没法保存这次操作的记录，所以没有发送。';
const NEW_ROUND = '它已经到了新的一轮，请看过后再决定。';
const NEW_ASK = '它的问题变了，请看过后再决定。';
// 对不上时（sameRound 说不行）怎么说：不知道是哪一轮写的、到了新的一轮、还是同一轮里问题变了
const roundWhy = (then, now) => (!then ? '不知道这段话是对哪一轮写的，请看过后再决定。' : then.turn !== now?.turn ? NEW_ROUND : NEW_ASK);
const sleep = (ms) => new Promise((ok) => { setTimeout(ok, ms); });
const rawItem = (id) => items.find((a) => a.session_id === id);
const bubblesOf = (id) => { if (!locals.has(id)) locals.set(id, []); return locals.get(id); };
const opFor = (box) => { const rec = db.ops.get(box); return rec?.phase === 'unknown' && looking.get(rec.cid) === false ? { ...rec, phase: 'check' } : rec; };
const opOf = (id) => opFor(boxOf(id));
const working = (rec) => ['run', 'check', 'unknown'].includes(rec?.phase); // 还不知道结果
const here = () => (chat ? boxOf(chat.id) : '');
// 发送这一刻 Mac 有没有 caps.v=2，跟着记录存下来：升级以后怎么解释查询结果全看它
const capsNow = () => office.state?.caps?.v === 2;

// 改记录都在这把锁里做，锁里先重新读。localStorage 的改动传到别的标签页要一点时间，所以多拿一会儿再放。
// 没有 navigator.locks 的旧浏览器：launch 写完等一下再读回来核对；两边恰好都在对方核对完之后才写的那一点空档挡不住
const locks = navigator.locks;
function locked(fn) {
  if (!locks) return Promise.resolve().then(fn);
  return new Promise((ok, bad) => { locks.request('office.write', async () => { try { ok(await fn()); } catch (e) { bad(e); } await sleep(60); }); });
}

// ── 草稿 ──
const inputs = (box) => (box === NEW ? [$('task')] : chat && box === here() ? [$('sayText'), $('rdText')] : []);
const bases = new Map(); // 输入框里的字是从哪一版草稿来的
function showDraft(box) {
  const text = draftOf(db, box);
  bases.set(box, text);
  for (const t of inputs(box)) if (t.value !== text) { t.value = text; autosize(t); }
  if (box === NEW) renderNew(); else updateSay();
}
// 把输入框里的字存成草稿。别的标签页改过或发出去了（存的和我这版对不上）就以存的为准，不能把旧内容写回去。返回 ok / moved / unsaved
function keepDraft(box, text) {
  const old = db.drafts.get(box);
  if ((old?.text || '') !== (bases.get(box) || '')) { showDraft(box); return 'moved'; }
  const saved = text ? db.drafts.put(box, { text, round: old?.text ? old.round : box === NEW ? null : roundOf(rawItem(chat.id)) }) : db.drafts.del(box);
  bases.set(box, draftOf(db, box));
  for (const t of inputs(box)) if (t.value !== text) { t.value = text; autosize(t); }
  return saved ? 'ok' : 'unsaved';
}
// 写好以后到了新的一轮：说话要先点「看过了」，改方向要重新打开输入框，都是人自己确认，不替人换
// 返回为什么要先看一眼；不用看就是空串。别处排的、旧版留下的，不知道是对哪一轮写的
const late = (id) => { const d = db.drafts.get(boxOf(id)); return !d?.text || sameRound('say', d.round, roundOf(rawItem(id))) ? '' : roundWhy(d.round, roundOf(rawItem(id))); };
function confirmRound() {
  const d = chat && db.drafts.get(here());
  if (d?.text) db.drafts.put(here(), { ...d, round: roundOf(rawItem(chat.id)) });
}

// 这个会话现在排着的那句。Mac 的快照为准；刚排上、快照还没跟上时用本机记的。别处排的只有前 200 字
function queueOf(id, item = rawItem(id)) {
  const q = item?.t?.queued;
  const own = db.queues.get(id);
  if (q && !unqueued.has(q.op_id)) return own?.rec?.cid === q.op_id ? { ...q, text: own.rec.text, round: own.rec.round, own } : { ...q, cut: !q.text || q.text.length >= 200 }; // 原文不全、或者不让看：放不回输入框
  return own?.rec ? { op_id: own.rec.cid, text: own.rec.text, round: own.rec.round, blocked_by: own.blocked_by, other: own.other, own } : null;
}
function announce(box, text) { if (box === NEW || box === here()) $('live').textContent = text; }
function note(box, text, warn = false) {
  if (box === NEW) { if (text) showSendErr(text); } else if (box === here()) { chat.note = text; chat.warn = warn; }
  if (text) announce(box, text);
}

// ── 发出去 ──
// 会话上的一次操作。req: { op, text, useDraft（发的就是草稿）, round, queue, resume, target, prev（顶替哪条记录）, again（同一个编号再来一次）}
function start(sid, req) {
  const { op, text = '', prev, again } = req;
  return launch(boxOf(sid), req, (cid) => {
    const item = rawItem(sid);
    // 原编号重来也要核对：Mac 只比轮次，同一轮里换了问题它看不出来
    if (isText(req) && !sameRound(op, req.round, roundOf(item))) return 'round';
    if (again) return { ...prev, // 参数一个都不变（expect 也是）
      phase: 'run', at: Date.now(), snap: office.at || 0, why: '' };
    const queue = queueOf(sid, item);
    if (op === 'cancel' && queue?.op_id !== req.target) return 'moved'; // 排着的已经不是点的那句
    const expect = isText(req) && hasOp(office.state, 'expect_turn') && req.round?.turn > 0 ? req.round.turn : undefined;
    return { sid, op, text, cid, phase: 'run', start: Date.now(), at: Date.now(), v2: v2(), capsV2: capsNow(), snap: office.at || 0,
      queue: !!req.queue, resume: req.resume === true && !req.queue, round: req.round, expect, target: req.target,
      q: queue && { op_id: queue.op_id, text: queue.text, cut: !!queue.cut, round: queue.round }, // 这时候排着的那句：回执说取消了，指的就是它
      base: chat?.id === sid && chat.r ? baseFor(bubblesOf(sid), chat.r.messages, text, chat.r.truncated) : null,
      live: isLive(item?.kind) || item?.kind === 'native', sig: sigOf(item), turn: item?.t?.turn };
  });
}
// 先同步存好记录、删掉草稿，再发请求。发请求期间一直拿着 office.live:<编号>：别的标签页凭它知道这一条还有人在等
async function launch(box, { useDraft, prev, again, round }, build) {
  const cid = again ? prev.cid : crypto.randomUUID();
  const now = db.ops.get(box);
  if (ours.has(cid) || (pending(now) && now.cid !== prev?.cid)) { renderAll(); return; }
  const expect = stampOf(prev || now);
  ours.add(cid);
  const go2 = async () => {
    let got = await locked(() => { const rec = build(cid); return typeof rec === 'string' ? rec : begin(db, box, rec, { expect, useDraft }); });
    if (got === 'ok' && !locks) { await sleep(200); if (db.ops.get(box)?.cid !== cid) got = 'moved'; }
    if (got !== 'ok') {
      ours.delete(cid);
      if (got === 'round') { if (prev) await close(box, prev.cid); note(box, roundWhy(round, roundOf(chat && rawItem(chat.id)))); panels.delete(chat?.id); } else if (got === 'unsaved') note(box, UNSAVED, true); else showDraft(box);
      renderAll();
      return;
    }
    const rec = db.ops.get(box);
    toCheck.delete(cid);
    if (useDraft) showDraft(box);
    if (box === here()) { panels.delete(chat.id); chat.pin = chat.pin || isText(rec); note(box, ''); }
    announce(box, runWord(rec));
    renderAll();
    if (box === here() && isText(rec)) toBottom();
    const { status, body } = await post(rec.op, argsOf(rec));
    ours.delete(cid);
    await settle(box, cid, readReply({ status, body, cid, v2: rec.v2 || rec.capsV2 }));
  };
  if (locks) await locks.request('office.live:' + cid, go2); else await go2();
}
// 说话和改方向都从这里走：续聊会带起旧子代理的，先问过人
function sendText(sid, req) {
  if (heldByQueue(queueOf(sid), req.op)) return;
  if (!req.queue && mustAsk(rawItem(sid))) askResume(sid, req); else start(sid, req);
}
// 输入框里的字：先存成草稿（浏览器存不下就不发），再发
function sendInput(box, input, go2) {
  const text = input.value.trim();
  if (!text || !office.online) return;
  const got = keepDraft(box, input.value);
  if (got !== 'ok') { note(box, got === 'unsaved' ? UNSAVED : '这段草稿在别的标签页里改过或发出去了，先看看再发。', true); renderAll(); return; }
  go2(text, db.drafts.get(box).round);
}

// 一次操作有了说法。存储怎么变在 applyResult 里（同一个编号只生效一次），这里只管这个标签页上看得见的
async function settle(box, cid, res, apply = applyResult) {
  const was = stampOf(db.ops.get(box));
  const out = await locked(() => (apply === applyResult ? applyResult(db, box, cid, res, office.state, Date.now()) : apply()));
  if (out) told(box, out, was);
  renderAll();
  if (out) refresh();
}
function told(box, { rec, quiet, copy, done, q, dropped }, was) {
  const r = rec.receipt;
  const c = box === here() ? chat : null;
  if (dropped) unqueued.add(dropped);
  if (rec.phase === 'queued') unqueued.delete(rec.cid);
  if (rec.phase === 'unknown' && !rec.look && CHECK_FIRST.includes(rec.why)) toCheck.add(rec.cid); // 断开的等连上就先查；Mac 说已经在处理的马上查
  showDraft(box);
  if (rec.op === 'dispatch') { if (rec.phase === 'ok') { remember(rec.args.dir); landed(rec); } else announce(box, opCard(rec)?.title || ''); return; }
  const say = [];
  if (done) {
    if (copy) { toCopy(rec, copy); return; }
    if (!quiet) addSent(rec);
    else say.push('Mac 确实收到了这句，只是还没看到它开工。');
    if (c) { c.rev = null; setTimeout(() => { if (chat === c) loadMessages(); }, 2500); } // 刚发的话要等完整的一份对话来替换本地气泡，不收 unchanged
    if (rec.warn) say.push(rec.note);
  }
  if (rec.op === 'cancel' && rec.phase === 'ok') say.push(`已取消，没有发出去。${BACK[q](rec.q.text)}`);
  else if (rec.op === 'cancel' && rec.code === 'already_sent') { unqueued.add(rec.target); lookedAt.delete(rec.target); say.push('来不及取消，Mac 已经开始送这句了。'); }
  else if (q) say.push(`排队的那句也取消了。${BACK[q](rec.q.text)}`);
  if (say.length) note(box, say.join(''), !!rec.warn);
  if (resumeStep(rec) === 'ask') setTimeout(() => { // 等底部先换好再弹，焦点才有地方回
    if (c && chat === c && db.ops.get(box)?.cid === rec.cid && $('sheet').hidden) askResume(rec.sid, { op: resumeOp(rec), text: rec.text, round: rec.round, prev: rec });
  }, 0);
  if (stampOf(rec) === was || say.length) return;
  const m = opCard(rec, findItem(rec.sid));
  announce(box, rec.phase === 'queued' ? '已排队，还没送到' : (rec.op === 'stop' && rec.warn && r.interrupted ? '已停止。' : '') + (rec.note || '') || m?.title || (rec.op === 'stop' ? '已停止，可以接着说' : rec.op === 'finish' ? '已归档，可以恢复' : '已送到'));
}
const BACK = { back: () => '写的内容放回了输入框。', cut: () => '', lost: (text) => `浏览器存不下，没能放回输入框：「${text}」` };
// 送到了的话先放一个气泡，等对话记录里出现（每个标签页放一次）
function addSent(rec) {
  if (bubbled.has(rec.cid)) return;
  bubbled.add(rec.cid);
  bubblesOf(rec.sid).push({ text: rec.text, state: 'sent', at: rec.at, base: rec.base ?? Infinity, sure: rec.v2 || rec.receipt?.sent === true, sentAt: rec.doneAt || Date.now() });
}

// 旧 bridge 才会这样（新 bridge 把开出副本当失败）：原会话还在别处开着，Claude 另开了一份副本接着做，对话换到副本上看。
// 只在人还停在这段对话上时才跳；已经去看别的了就不打扰，副本会出现在列表里。Mac 升级后可以删掉
function toCopy(rec, id) {
  bubblesOf(id).push({ text: rec.text, state: 'sent', at: rec.at, base: Infinity /* 副本记录可能带着原会话的历史：条数不作数，只按时间认领 */ });
  copied.add(id);
  if (chat?.id !== rec.sid) return;
  history.replaceState(history.state, '', '#/c/' + encodeURIComponent(id));
  route();
  announce(boxOf(id), '这是副本，原会话收不到刚才那句');
}
const copied = new Set();

// 查一下：只发只读的 op，绝不重发原来的请求。查不了返回 null
async function ask(rec, silent) {
  if (looking.has(rec.cid)) return null;
  toCheck.delete(rec.cid);
  if (!hasOp(office.state, 'op')) return { phase: 'unknown', look: 'old' };
  looking.set(rec.cid, silent);
  renderAll();
  try {
    return readLook(await call('op', rec.op === 'dispatch' ? { client_id: rec.cid } : { client_id: rec.cid, session_id: rec.sid }), rec, Date.now());
  } catch (e) { return { phase: 'unknown', look: /不认识的操作/.test(e.message) ? 'old' : 'error' }; } finally {
    looking.delete(rec.cid);
    lookedAt.set(rec.cid, Date.now());
  }
}
async function lookUp(box, rec, silent = false) {
  if (!silent) announce(box, '正在查');
  const res = rec.phase === 'unknown' && await ask(rec, silent);
  if (res) await settle(box, rec.cid, res);
}
// 排着的那句从快照里不见了：只查不发，问清楚是送到了、没送到、还是说不准，再交给平常那套处理
async function lookQueue(id, { rec }) {
  const res = await ask(rec, true);
  if (!res || ['error', 'old', 'early'].includes(res.look)) return; // 等下一轮再查
  if (res.phase === 'queued' || res.look === 'running') {
    await locked(() => {
      const q = db.queues.get(id);
      if (q?.rec?.cid === rec.cid) db.queues.put(id, res.phase === 'queued' ? { rec, blocked_by: res.receipt.blocked_by, other: res.receipt.other || null } : { ...q, look: 'running' });
    });
    renderAll();
  } else await settle(boxOf(id), rec.cid, res, () => applyQueued(db, boxOf(id), id, rec.cid, res, office.state, Date.now()));
}

// 每次拿到新状态后照看一遍。改存储的都在锁里一次做完，要查的出了锁再查
async function tend() {
  const jobs = [];
  await locked(async () => {
    const held = locks ? new Set((await locks.query()).held.map((l) => l.name)) : null;
    const now = Date.now();
    const fresh = [NEW, here()].filter((box) => !visited.has(box));
    for (const box of db.ops.ids()) {
      let rec = db.ops.get(box);
      if (!rec?.cid) continue;
      if (rec.phase === 'run') {
        // 发它的标签页不在了（锁没人拿着）；旧浏览器没有锁、或那个标签页被系统冻住，就等到请求肯定超时以后
        if (ours.has(rec.cid) || (now - rec.at < IN_FLIGHT && now >= rec.at && (!held || held.has('office.live:' + rec.cid)))) continue;
        rec = adopt(db, box, rec);
        toCheck.add(rec.cid);
        if (box === NEW || box === here()) showDraft(box);
      }
      const sure = quarantine(rec, office.state, now);
      if (sure !== rec) { db.ops.put(box, sure); rec = sure; toCheck.add(rec.cid); }
      const unsureNow = rec.phase === 'unknown';
      if (unsureNow && (fresh.includes(box) || !office.online)) toCheck.add(rec.cid); // 连上后先查结果，再恢复按钮
      if (!office.online) continue;
      const item = rec.sid && rawItem(rec.sid);
      if ((unsureNow || rec.none) && rec.op === 'say' && item?.t?.queued?.op_id === rec.cid) { // 快照里排着的正是这个编号：Mac 自己说它在排队，不用再查
        const out = applyResult(db, box, rec.cid, { phase: 'queued', receipt: { ...item.t.queued } }, office.state, now);
        if (out) told(box, out, '');
        continue;
      }
      const again = ['running', 'early'].includes(rec.look) && now - (lookedAt.get(rec.cid) || 0) > 8000;
      const upgraded = rec.look === 'old' && hasOp(office.state, 'op') && !lookedAt.has(rec.cid); // 之前 Mac 太旧查不了，现在升级了
      if (unsureNow && (toCheck.has(rec.cid) || again || upgraded)) { jobs.push([box, rec, again && !toCheck.has(rec.cid)]); continue; }
      if (!rec.sid) continue;
      const moved = !!item && sigOf(item) !== rec.sig;
      const turned = !!item && item.t?.turn !== rec.turn;
      if (rec.phase === 'sent') {
        const waiting = bubblesOf(rec.sid).some((e) => e.text === rec.text && e.at === rec.at);
        if ((moved && isLive(item.kind)) || turned || (chat?.id === rec.sid && chat.r && !waiting && now - rec.doneAt > 20_000)) db.ops.del(box);
        else if (now - rec.doneAt > QUIET) { rec = { ...rec, phase: 'unknown', why: 'quiet' }; db.ops.put(box, rec); announce(box, opCard(rec, item).title); }
      } else if (rec.phase === 'ok') {
        if (rec.note ? turned || (!rec.warn && now - rec.doneAt > 300_000) : moved || now - rec.doneAt > HOLD) db.ops.del(box);
      } else if (rec.phase === 'fail' && rec.retry === 'new' && moved && !haltedBy(rec.receipt) && !isLive(item.kind)
        && (isText(rec) ? ['busy', 'background', 'waiting'].includes(rec.code) : rec.op === 'stop')) { // 没成的原因已经过去了：收起提示，写的字放回草稿
        if (closeOp(db, box, rec.cid)) showDraft(box);
      }
    }
    if (loaded) fresh.forEach((box) => visited.add(box));
  });
  for (const [box, rec, silent] of jobs) lookUp(box, rec, silent);
  if (!office.online || !hasOp(office.state, 'op')) return;
  for (const id of db.queues.ids()) {
    const q = db.queues.get(id);
    if (!q?.rec || (rawItem(id)?.t?.queued?.op_id === q.rec.cid && !unqueued.has(q.rec.cid))) continue;
    if (pending(db.ops.get(boxOf(id)))) continue; // 上一步还没收尾，别盖掉它的提示
    if (!lookedAt.has(q.rec.cid)) lookedAt.set(q.rec.cid, unqueued.has(q.rec.cid) ? 0 : q.rec.doneAt || 0);
    if (Date.now() - lookedAt.get(q.rec.cid) > 6000) lookQueue(id, q);
  }
}

// 收起提示；返回 false = 还不能收
async function close(box, cid) {
  const out = await locked(() => closeOp(db, box, cid));
  if (!out) { if (db.ops.get(box)?.cid === cid) note(box, UNSAVED.replace('，所以没有发送', '，原文先留在这里'), true); renderAll(); return false; }
  const { rec, got } = out;
  showDraft(box);
  if (got === 'yes' && rec.why !== 'quiet' && isText(rec)) addSent({ ...rec, v2: true });
  // 说不准送到没有的那句留在对话里看得见
  if (got === 'unsure' && isText(rec)) bubblesOf(rec.sid).push({ text: rec.text, state: 'lost', unsure: true, at: rec.at, base: rec.base ?? Infinity });
  if (got === 'unsure' && rec.op === 'dispatch') showSendErr(`上次这份不确定派出去没有，先看看列表里有没有开工：「${rec.text}」`);
  if (got === 'no' && rec.op === 'dispatch') Object.assign(pick, { role: rec.args.role, host: rec.args.host, dir: rec.args.dir });
  renderAll();
  return true;
}
function renderAll() { renderBoard(); renderChat(); tendDialog(); renderNew(); }

const RUN = { dispatch: '派活中…', say: '正在发送…', redirect: '正在改方向…', stop: '正在停下…', finish: '正在归档…', unarchive: '正在恢复…', cancel: '正在取消…' };
const runWord = (rec) => (rec.queue ? '正在排队…' : RUN[rec.op]);
const UNSURE = {
  dispatch: ['不确定派出去没有', '它可能已经开工了。先查一下，免得派出两个。'],
  say: ['不确定有没有送到', '先查一下，免得发两遍。'],
  redirect: ['不确定改成了没有', '新要求可能已经发了，先查一下，免得发两遍。'],
  stop: ['不确定停下了没有', '它可能停了，也可能还在跑。先查一下，别重复停。'],
  finish: ['不确定归档了没有', '对话还在，不会丢。'],
  unarchive: ['不确定恢复了没有', '对话还在，不会丢。'],
  cancel: ['不确定取消了没有', '那句可能已经送出去了。先查一下。'],
  queue: ['不确定这句排上队没有', '它可能在排队，也可能已经送到。先查一下，免得发两遍。'],
};
const WHY = { timeout: '等了 45 秒，Mac 没有回应。', disconnected: 'Mac 的连接中途断了。', quiet: '两分钟了，还没看到它开工。', reload: '这一步发出后页面重新打开过，没拿到结果。', net: '没收到完整的回应。', same: 'Mac 说这一步已经在处理了。', upgrade: '这是 Mac 端升级前发出的，没拿到明确的结果。', aged: '这是七天以前发出的，没拿到明确的结果。' };
const LOOK_FIRST = '先看会话现在的状态，不要直接重发';
const REFUSED = { __proto__: null, // 发不出去的原因 → [标题后半句, 下一步, 图标]
  interactive: ['它正在 Mac 上打开着', '在 Mac 上退出这个会话再重发，或者直接在 Mac 上回答。', 'i-mac'],
  busy: ['它又开工了', '等它做完，或者停下并改方向。'],
  background: ['它还有后台任务在跑', '等后台任务跑完再发。'],
  queue_full: ['已经有一句在排队了', '等那句送到，或者先取消它。'],
  cancelled: ['已取消，没有送达', '点「知道了」把原文放回输入框，不会自动再发。'],
  stale: ['后来有了新消息或新问题', '点「看看再说」把原文放回输入框。先看看上面的对话，再决定要不要发。'],
  waiting: ['它在等你去 Mac 上选', '', 'i-mac'],
};
const BLOCKED = { __proto__: null, // 排队在等什么 → 一句话
  busy: '它还在干这一轮', background: '它的后台任务或子代理还在跑', waiting: '它在等你去 Mac 上处理', interactive: '它正在 Mac 上打开着，要先在 Mac 上退出', locked: '它的另一个操作还没完',
};
// 同源的另一个会话在干活；没有权限看的话 Mac 不给 other，就不说是哪个，也没有按钮
const sibling = (other) => `${other?.title ? `「${other.title}」` : '同源的另一个会话'}正在干活`;
const toOther = (other) => (other?.session_id ? [['other', '去那个会话', 'i-relay']] : []);
const HELD = '已经有一句在排队，先等它送到，或者取消它。';
const RESUME = '之前的子代理会先恢复，再由它尝试停掉，期间可能把命令再跑一遍。';
const NO_RESUME = '之前的子代理可能会恢复，把命令再跑一遍。现在这版 Mac 端还不能确认后再发，请先更新 Mac 端。你写的内容还在。';
// 改方向已经停下、只差没发的，补发就是普通的一句
const resumeOp = (rec) => (rec.op === 'redirect' && rec.receipt?.interrupted === true && haltedBy(rec.receipt) ? 'say' : rec.op);
const clockOf = (rec) => `已等 ${Math.max(0, Math.round((Date.now() - rec.at) / 1000))} 秒`;

const aboutNew = (rec) => (rec.op === 'dispatch' && rec.text ? `任务：「${rec.text}」` : ''); // 派活的原文在记录里，表单是空的，这里要看得到
// 操作进行中、失败、不确定时底部的卡片。送没送到只按回执的 sent 写（deliveryOf），有没有重来的按钮只看 retry
function opCard(rec, item) {
  const { op, phase } = rec;
  const both = op === 'finish' && rec.live;
  const steps = stepsOf(rec);
  const text = isText(rec);
  const keep = text ? '你写的内容还在。' : '';
  const got = text ? deliveryOf(rec) : '';
  if (phase === 'run') return { title: both ? '正在停下并归档…' : runWord(rec), clock: true, text: `最多等 45 秒，有结果前不能再点。${aboutNew(rec)}` };
  if (phase === 'check') return { cls: 'warn', title: '正在查…', text: '只是问一下 Mac 结果，不会再做一遍。' };
  if (phase === 'sent') return { cls: rec.warn ? 'warn' : 'off', icon: 'i-check', title: op === 'redirect' ? (rec.receipt?.interrupted === false ? '它刚好已经做完了，新要求已发出' : '已停下，新要求已发出') : '已送到 Mac，等它开工', text: `${rec.note || ''}不用再发一遍，开工后这里会自动更新。`, steps };
  if (phase === 'unknown') {
    const check = [['check', text || op === 'unarchive' || op === 'dispatch' || op === 'cancel' || (op === 'finish' && !rec.live) ? '查一下' : '查一下现在的状态', '', 'pri']];
    if (got === 'no' || got === 'yes') { // 这一步怎样了说不准，但送没送到 Mac 说清楚了
      const saying = rec.receipt.error ? `Mac 说：${rec.receipt.error}` : '';
      const btns = deadEnd(rec) ? [['dismiss', '知道了，先看对话'], ...check] : check;
      if (got === 'no') return { cls: 'warn', title: '没有送到', text: [LOOK_FIRST, saying].filter(Boolean).map((s) => s + '。').join(''), steps, btns };
      return { cls: 'warn', title: rec.why === 'quiet' ? '已经送到了，还没看到它开工' : '已经送到了，不知道后来怎样', text: `不用再发。${saying || '可以查一下，或者先看对话。'}`, steps, btns };
    }
    const [title, tip] = UNSURE[rec.queue && !rec.queued ? 'queue' : op];
    if (rec.look === 'blind') {
      const next = op === 'dispatch' ? `先看看列表里有没有开工，再决定要不要另派一份。${aboutNew(rec)}` : text ? '先看看对话，再决定要不要另发一条。' : '先看看它现在的状态。';
      return { cls: 'warn', title, text: `${rec.capsV2 === true ? '这是七天以前发出的（或者时间对不上）' : '这是 Mac 端升级前发出的'}，现在查不到记录，也说明不了结果。${next}`, steps, btns: [['dismiss', op === 'dispatch' ? '知道了，先看列表' : '知道了，先看对话', '', 'pri']] };
    }
    if (rec.look === 'early') return { cls: 'warn', title, text: '刚发出去不久，Mac 还没有记录。请求可能还在路上，过一会儿会自动再查。', steps, btns: check };
    if (rec.look === 'running') return { cls: 'warn', title: '查到了：Mac 还在执行', text: '还没有结果，这里会自动再查。先别重复操作。', steps, btns: check };
    if (rec.look === 'old') return { cls: 'warn', title, text: `现在这版 Mac 端查不了结果，请先更新 Mac 端。不会重发。${aboutNew(rec)}`, steps, btns: [['dismiss', op === 'dispatch' ? '知道了，先看列表' : '知道了，先看对话'], ...check] };
    if (rec.look === 'error') return { cls: 'warn', title, text: `还是查不到，稍后再查。${op === 'stop' ? '别重复停。' : text ? '先别重发。' : ''}`, steps, btns: check };
    if (rec.look === 'unknown') {
      const snap = office.at > rec.snap && item ? `Mac 在 ${when(office.at)} 报的状态是「${wordOf(item)}」，但这说明不了${text ? '这句送到没有' : '这一步做完没有'}。` : '';
      return { cls: 'warn', title, text: `查到了：${rec.queued ? '它排过队，但没有最终结果' : 'Mac 开始执行过，但没留下结果'}。${snap}先看看${op === 'dispatch' ? '列表里有没有开工' : '对话和改过的文件'}。${aboutNew(rec)}`, steps, btns: [['dismiss', op === 'dispatch' ? '知道了，先看列表' : '知道了，先看对话'], ...check] };
    }
    return { cls: 'warn', title, text: (WHY[rec.why] || WHY.net) + tip + aboutNew(rec), steps, btns: check };
  }
  if (phase !== 'fail') return null;

  const r = rec.receipt;
  const halted = haltedBy(r);
  const can = !!retryOf(rec, Date.now());
  const said = rec.error ? `Mac 说：${rec.error}` : '';
  const left = (r?.final?.leftover || []).map((x) => x?.command).filter(Boolean);
  const after = [warnOf(r), rec.retry === 'check' && '先看看对话和改过的文件，别急着重来。'].filter(Boolean).join('');
  const line = (...a) => a.filter(Boolean).map((s) => (/[。！？.!?]$/.test(s) ? s : s + '。')).join('');
  const ok = ['dismiss', '知道了'];
  if (rec.none) {
    if (op === 'stop' && !isLive(item?.kind)) return { cls: 'warn', title: '查到了：没有送到', text: '停止请求没送到，不过它现在也没在跑了。', btns: [ok] };
    const [tip, again] = { say: ['Mac 没收到这句。' + keep, '重新发送'], redirect: ['Mac 没收到，没有停它，新要求也没发。' + keep, '再试一次'], stop: ['Mac 没收到停止请求，没有停它。', '再停一次'],
      finish: ['Mac 没收到，还没归档。', '再试一次'], cancel: ['Mac 没收到取消，那句还按原样排着。', '再取消一次'], dispatch: ['没有派出去，再派一次不会重复。' + aboutNew(rec), '再派一次'], unarchive: ['Mac 没收到，还没恢复。', '再试一次'] }[op];
    return { cls: 'warn', title: '查到了：没有送到', text: tip, btns: [text || op === 'dispatch' ? ['edit', '改一下'] : ['dismiss', op === 'stop' ? '先不停' : '先不管'], ['retry', again, '', op === 'stop' || op === 'redirect' ? 'bad' : 'pri']] };
  }
  if (resumeStep(rec) === 'returned') { // 排着的时候没人在看：只把字还回来，等人自己点发送时再问
    return { cls: 'warn', title: `${{ no: '没送到', yes: '已经送到了', unsure: '不确定有没有送到' }[got]}：继续的话，之前的子代理会恢复`, text: line(got === 'yes' ? '不用再发' : '原文放回了输入框，不会自动再发', '点发送时会先问你一次', warnOf(r)), btns: [['edit', '看看再说', '', 'pri']] };
  }
  if (resumeStep(rec) === 'ask' && text) {
    const yes = hasOp(office.state, 'allow_resume');
    return { cls: 'warn', title: `${{ no: '还没发', yes: '已经送到了', unsure: '不确定有没有送到' }[got]}：之前的子代理可能会恢复`, text: yes ? line('直接续聊可能把命令再跑一遍', warnOf(r), keep) : NO_RESUME, btns: yes ? [['edit', '先不发'], ['resume', '仍然发送…']] : [['edit', '知道了']] };
  }
  if (rec.code === 'sibling_busy' && text) {
    const q = op === 'say' && canQueue(office.state, item);
    return { cls: 'warn', title: `${sibling(r?.other)}，这边先不能发`, text: `${{ no: '没有送到。', yes: '已经送到了。', unsure: '不确定有没有送到。' }[got]}两边同时改文件会互相覆盖。${got === 'no' && rec.retry === 'check' ? LOOK_FIRST + '。' : rec.retry === 'check' ? after : keep}`, steps,
      btns: [...toOther(r?.other), ...(can ? [['edit', '改一下'], ...(op === 'say' ? [['retry', q ? '排队发送' : '重新发送', '', q ? 'pri' : '']] : [])] : [ok])] };
  }
  if (op === 'dispatch') {
    const sure = deliveryOf(rec) === 'no';
    return { cls: 'warn', title: sure ? '没有派出去' : UNSURE.dispatch[0], text: line(rec.receipt ? said : rec.error, !sure && '先看看列表里有没有开工，再决定要不要另派一份') + aboutNew(rec),
      btns: !sure ? [['dismiss', '知道了，先看列表']] : [['edit', '改一下'], ...(can ? [['retry', '再派一次', '', 'pri']] : [])] };
  }
  if (rec.code === 'stale' && !rec.queued && got === 'no') return { cls: 'warn', title: '它已经到了新的一轮，没有送到', text: '看过再决定要不要发。点「看看再说」把原文放回输入框，不会自动重发。', btns: [['edit', '看看再说', '', 'pri']] };
  if (op === 'cancel') return { cls: 'warn', title: '没取消成', text: line(said, after), btns: can ? [['dismiss', '先不取消'], ['retry', '再取消一次', '', 'pri']] : [ok] };
  if (op === 'say') {
    const [why, next, ic] = REFUSED[rec.code] || (rec.code === 'wrong_host' || (rec.code === 'unsupported' && !rec.expect) ? [`${srcName(item) || '这个宿主'} 的会话要在它自己的 app 里回复`, ''] : []);
    const sure = rec.retry !== 'check';
    const turn = rec.code === 'busy' && allowed(office.state, item, 'redirect');
    const again = canQueue(office.state, item) ? '排队发送' : '重新发送'; // 现在能排队，再来一次就改成排队
    const btns = rec.retry === 'new' && (rec.code === 'stale' || rec.code === 'cancelled') ? [['edit', rec.code === 'stale' ? '看看再说' : '知道了', '', 'pri']] : !sure || !can || rec.code === 'queue_full' ? [ok] : rec.code === 'waiting' && again === '重新发送' ? [ok]
      : rec.code === 'busy' && again === '重新发送' ? (turn ? [['dismiss', '先等等'], ['redirect', '停下并改方向', 'i-turn', 'pri']] : [['edit', '改一下'], ['retry', again, '', 'pri']])
        : [['edit', '改一下'], ['retry', again, '', 'pri']];
    const title = got === 'yes' ? '已经送到了，但后面出了问题' : got === 'unsure' ? '不确定有没有送到' : rec.code === 'cancelled' ? why : rec.code === 'stale' ? `没送到：${why}`
      : !r && !rec.v2 ? '没发出去' : why && sure ? `没有送到：${why}` : '没有送到';
    const body = got === 'yes' ? line('不用再发', said, warnOf(r)) : !sure ? (got === 'no' ? line(LOOK_FIRST, said, warnOf(r), keep) : line(said, after))
      : got === 'no' && (rec.code === 'stale' || rec.code === 'cancelled') ? next : why ? line(got === 'unsure' && why, next, keep) : line(rec.v2 ? said : rec.error, after, keep);
    return { cls: 'warn', icon: ic, title, text: body, btns };
  }
  if (op === 'redirect') {
    const again = r?.interrupted && r.final?.run === 'running';
    const sent = { no: '新要求没有送到', yes: '新要求已经送到了', unsure: '不确定新要求有没有送到' }[got];
    const title = halted ? (left.length ? `停下了，但还有进程没停；${sent}` : got === 'yes' ? `停下了，${sent}` : `停下了，但${sent}`) : again ? `停过一次，但它又开工了；${sent}`
      : r?.final?.run === 'running' ? `没停下来，${sent}` : sent;
    const tip = got === 'no' && !can ? LOOK_FIRST : halted && can ? (got === 'no' ? '它已经停了，重新发送就行，不用再停一次。' : '它已经停了，不用再停一次。') : '';
    const go2 = halted || allowed(office.state, item, 'redirect');
    return { cls: 'warn', title, text: got === 'no' && !can ? line(tip, said, warnOf(r), keep) : line(said, tip, after, can && keep), steps,
      btns: !can ? [ok] : [['edit', '改一下'], ...(go2 ? [['retry', halted ? '重新发送' : '再试一次', '', halted ? 'pri' : 'bad']] : [])] };
  }
  if (op === 'stop') {
    const title = halted ? (left.length ? '停下了，但还有进程没停' : '停下了，但没有收尾') : r?.final?.run === 'running' ? '没停下来，它还在跑' : '没停下来';
    const again = can && !halted && allowed(office.state, item, 'stop');
    return { cls: 'warn', title, text: line(said, after, again && '可以再试一次，或者去 Mac 上停'), btns: again ? [['dismiss', '先不停'], ['retry', '再停一次', '', 'bad']] : [ok] };
  }
  const un = op === 'unarchive';
  const title = un ? '没恢复' : both ? (halted ? '已停下，但没归档' : '没停下来，也没归档') : '没归档';
  const again = can && allowed(office.state, item, op);
  return { cls: 'warn', title, text: line(said, after, '对话还在，不会丢'), steps,
    btns: again ? [['dismiss', un ? '先不恢复' : '先不归档'], ['retry', both && halted ? '再归档一次' : '再试一次', '', both && !halted ? 'bad' : 'pri']] : [ok] };
}

// ── 底部操作区：输入框、「改方向」输入框、卡片，同一个位置只显示一个 ──
let lastCard = '';
function renderDock(item) {
  const c = chat;
  const rec = opOf(c.id);
  const queue = queueOf(c.id, item);
  const mode = dockOf({ missing: gone(c), loaded, online: office.online, rec, queue, item, state: office.state });
  const queueable = (mode === 'queue' || mode === 'native') && canQueue(office.state, item);
  const can = (op) => allowed(office.state, item, op);
  let panel = panels.get(c.id);
  if (mode === 'op') panel = null;
  else if (panel && !['offline', 'loading', 'missing'].includes(mode)) {
    const same = sameRound('redirect', panel.round, roundOf(rawItem(c.id)));
    const why = same ? '它已经停下来了，直接发就行。' : roundWhy(panel.round, roundOf(rawItem(c.id)));
    if (!same || !can('redirect') || (panel.live ? !isLive(item.kind) : item.kind !== 'native')) {
      // 还没发，会话就变了：字留在草稿里，不替人发
      panels.delete(c.id);
      panel = null;
      if (!same || mode === 'say') note(here(), why);
    }
  }
  const showPanel = !!panel && ['run', 'native', 'queue', 'queued'].includes(mode);
  const composer = !showPanel && (mode === 'say' || queueable);

  $('say').hidden = !composer;
  $('redir').hidden = !showPanel;
  if (composer) {
    $('say').classList.toggle('queue', queueable);
    $('sayGo').hidden = queueable;
    $('sayQ').hidden = $('sayTip').hidden = !queueable;
    $('sayQ').classList.toggle('pri', item.kind !== 'stuck');
    $('sayTip').textContent = `${item.kind === 'native' ? '这不算那道题的答案。' : item.kind === 'wait' && item.t?.background ? '它的后台任务还在跑。' : ''}等它空下来再送，不会打断它。`;
    $('sayKeys').textContent = `Enter ${queueable ? '排队' : '发送'} · Shift+Enter 换行`;
    for (const op of ['stop', 'redirect']) $(op === 'stop' ? 'sayStop' : 'sayTurn').hidden = !queueable || mode !== 'queue' || !can(op);
    $('sayTurn').classList.toggle('pri', item.kind === 'stuck');
    const own = item.t?.copy_of != null ? '发给这个副本，原会话收不到' : copiesOf(item).length ? '发给原会话，副本收不到' : '';
    const ph = own || (item.kind === 'wait' ? '输入你的回答' : item.kind === 'crashed' ? '比如：继续' : '接着说，或者给它下一步');
    $('sayText').placeholder = ph;
    $('sayText').setAttribute('aria-label', ph);
  }
  $('say').classList.toggle('wait', item?.kind === 'wait');
  if (showPanel) {
    const void2 = !panel.live;
    $('rdTitle').textContent = void2 ? '停下，改用文字回答' : '停下并改方向';
    $('rdTip').textContent = void2 ? '这道题会作废，已改的文件不会撤回。' : '会中断正在跑的命令，后台任务也可能一起停，已改的文件不会撤回。';
    $('rdText').placeholder = void2 ? '直接写你的答案，比如：第一题选 A' : '新要求，比如：先别动旧接口';
    $('rdText').setAttribute('aria-label', void2 ? '你的回答' : '新要求');
  }

  const old = late(c.id);
  const tip = (rec?.phase === 'ok' && rec.note || '') + (old ? (c.note || '').replace(NEW_ROUND, '').replace(NEW_ASK, '') + old : c.note || '');
  $('sayNote').textContent = tip;
  $('sayNote').classList.toggle('warn', (!!rec?.warn && rec.phase === 'ok') || (!!c.warn && !!c.note));
  $('sayOk').hidden = !old || !composer;
  $('sayNote').hidden = !tip || !office.online || mode === 'op';

  const m = ['say', 'queue', 'missing', 'loading'].includes(mode) || showPanel ? null : cardOf(mode, item, rec, can, queue);
  const key = JSON.stringify(m);
  if (key === lastCard) return; // 内容没变就不重建，按着的按钮、焦点都不受打扰
  lastCard = key;
  fillCard($('card'), m, rec);
}
function fillCard(box, m, rec) {
  box.hidden = !m;
  if (!m) { box.replaceChildren(); return; }
  box.className = `oc-comp oc-dk ${m.cls || ''}`;
  box.replaceChildren(...[
    el('div', { class: 'txt' },
      el('p', { class: 'oc-dk-t', tabindex: '-1' }, m.icon && icon(m.icon), el('span', {}, m.title), m.clock && el('span', { class: 'clock', 'aria-hidden': 'true' }, clockOf(rec))),
      m.text && el('p', { class: 'oc-dk-p' }, m.text),
      m.steps?.length > 0 && el('ol', { class: 'oc-steps' }, m.steps.map(([st, name, more]) => el('li', { 'data-st': st },
        el('span', { class: 'mk', 'aria-hidden': 'true' }, st === 'ok' ? icon('i-check') : st === 'fail' ? icon('i-x') : st === 'unknown' ? el('b', {}, '?') : null),
        el('span', {}, name), el('span', { class: 'r' }, more || STEP[st]))))),
    m.btns?.length ? el('div', { class: 'oc-btns' }, m.btns.map(([a, label, ic, cls]) => el('button', { type: 'button', class: 'oc-btn ' + (cls || ''), 'data-a': a }, ic && icon(ic), label))) : null,
  ].filter(Boolean));
}
const STEP = { ok: '成功', fail: '失败', unknown: '不确定', skip: '没有执行' };

const seenAgo = () => (office.fetchFailed ? '等网络恢复会自动重试。' : office.seen ? `上次连上是 ${ago(office.seen / 1000)}前。` : 'Mac 还没连上过。');
const offWord = () => (office.fetchFailed ? '连不上网站' : 'Mac 离线');
function cardOf(mode, item, rec, can, queue) {
  if (mode === 'op') {
    const m = opCard(rec, item);
    const next = rec.code === 'resumes_agents' ? resumeOp(rec) : retryOf(rec, Date.now())?.op;
    if (rec.phase !== 'fail' || !heldByQueue(queue, next) || !m.btns?.some(([a]) => a === 'retry' || a === 'resume')) return m;
    return { ...m, text: `${m.text || ''}${HELD}`, btns: [['dismiss', '看排队的那句', '', 'pri']] };
  }
  if (mode === 'offline') return { cls: 'off', icon: 'i-lock', title: `${offWord()}，现在什么都操作不了`, text: `${seenAgo()}所有操作都要等它回来，连上后这里会自动恢复。${draftOf(db, here()) || pending(rec) ? '你写的内容还在。' : ''}` };
  if (mode === 'archived') {
    if (can('unarchive')) return { cls: 'run off', title: '已归档，对话都还在', text: '恢复后会回到列表，也能接着说。', btns: [['unarchive', '恢复会话', 'i-box', 'pri']] };
    return { cls: 'off', icon: 'i-box', title: '已归档，对话都还在', text: item.fresh ? '恢复按钮马上就好。' : '这个会话现在不能从网页恢复。' };
  }
  if (mode === 'queued') {
    if (queue.own?.look === 'running') return { title: 'Mac 正在送排队的那句', text: '送到后这里会自动更新。' };
    const why = queue.blocked_by === 'sibling_busy' ? sibling(queue.other) : BLOCKED[queue.blocked_by] || '它现在还接不了新消息';
    const btns = [...(queue.blocked_by === 'sibling_busy' ? toOther(queue.other) : [])];
    if (canCancel(office.state, queue, item)) btns.push(['cancel', '取消', 'i-x']);
    if (can('stop') && isLive(item.kind)) btns.push(['stop', '停止', 'i-stop', 'stop']);
    if (can('redirect') && isLive(item.kind)) btns.push(['redirect', '改方向', 'i-turn']);
    return { cls: 'inq', icon: 'i-clock', title: '已排队，还没送到', text: `在等：${why}。空下来就送，不会打断它，不用再发一遍。`, btns };
  }
  if (mode === 'native') {
    const n = item.ask?.questions?.length || 0;
    const title = !n ? '它在等你去 Mac 上处理' : `${n === 1 ? '这道题' : n === 2 ? '这两题' : `这 ${n} 题`}要在 Mac 上选`;
    const btns = can('redirect') ? [['redirect', '停下，改用文字回答', 'i-turn']] : [];
    return { cls: 'off' + (btns.length ? ' run' : ''), icon: 'i-mac', title,
      text: `${n ? `在网页上选不了，${canQueue(office.state, item) ? '下面排队的话也不算答案' : '也不能直接打字回答'}。` : ''}请在 Mac 上打开「${titleOf(item)}」。`, btns };
  }
  if (mode === 'run') {
    const btns = [];
    if (can('stop')) btns.push(['stop', '停止', 'i-stop', 'stop']);
    if (can('redirect')) btns.push(['redirect', '停下并改方向', 'i-turn', item.kind === 'stuck' ? 'pri' : '']);
    if (btns.length) return { cls: 'run', title: '要插话，得先让它停下', text: item.kind === 'stuck' ? '停下后可以接着说。' : '不急的话，等它做完再说。', btns };
    if (item.fresh) return { cls: 'off', title: '等 Mac 更新状态', text: '马上就好。' };
    if (!v2()) return { cls: 'off', icon: 'i-lock', title: item.kind === 'stuck' ? '它卡住了，先处理好卡点再接着说' : '它还在干这一轮，做完后再接着说' };
    return { cls: 'off', icon: 'i-lock', title: item.kind === 'stuck' ? '它卡住了，网页上停不了' : '它还在干活，做完就能接着说', text: `${item.t ? `这个 ${srcName(item)} 会话` : '这个会话不是派出来的，'}还不能从网页停下，急的话去 Mac 上停。` };
  }
  if (mode === 'readonly') {
    if (item.fresh) return { cls: 'off', icon: 'i-check', title: rec?.note ? '等 Mac 更新状态' : item.kind === 'stopped' ? '已停止' : '等 Mac 更新状态', text: '马上就能接着说。' };
    if (!v2()) return { cls: 'off', icon: 'i-lock', title: `${srcName(item)} 的会话请在它自己的 app 里回复` };
    return { cls: 'off', icon: 'i-lock', title: '这个会话在网页上只能看', text: item.t ? '它可能正在 Mac 上打开着，或者这个目录不能远程操作。' : '它不是派出来的，要接着说请去 Mac 上。' };
  }
  if (mode === 'gone') {
    const cwd = chat.last?.cwd;
    return { cls: 'off' + (cwd ? ' run' : ''), icon: 'i-lock', title: v2() ? '它不在当前列表里，只能看' : '会话已经不在办公室里了', text: v2() && !chat.last ? '对话还能读，但网页上操作不了它。' : '',
      btns: cwd ? [['relay', '在这个目录派新活', 'i-relay']] : [] };
  }
  return null;
}

async function act(a) {
  const c = chat;
  if (!c) return;
  const box = here();
  const rec = db.ops.get(box);
  const item = findItem(c.id);
  if (a === 'check') { if (rec) lookUp(box, rec); } else if (a === 'retry') {
    const n = rec && office.online && retryOf(rec, Date.now());
    if (!n || heldByQueue(queueOf(c.id), n.op)) return;
    const req = { op: n.op, text: rec.text, round: rec.round, target: rec.target, prev: rec, again: n.again, queue: n.op === 'say' && canQueue(office.state, item) };
    // 换了新编号就是新的一次，不沿用上次的同意。没送到的那次沿用原编号，但 allow_resume 仍要人再点一次【仍然发送】
    if (n.again && rec.resume) askResume(c.id, req);
    else if (!n.again && isText(rec)) sendText(c.id, req);
    else start(c.id, req);
  } else if (a === 'dismiss') { if (rec) close(box, rec.cid); } else if (a === 'edit') {
    if (!rec || !await close(box, rec.cid) || chat !== c) return;
    if (rec.op === 'redirect' && rec.code !== 'stale' && isLive(item?.kind) && sameRound('redirect', rec.round, roundOf(rawItem(c.id)))) openPanel(); else if (!$('say').hidden) $('sayText').focus();
  } else if (a === 'resume') {
    if (rec && resumeStep(rec) === 'ask') askResume(c.id, { op: resumeOp(rec), text: rec.text, round: rec.round, prev: rec });
  } else if (a === 'relay') relayHere();
  else if (a === 'other') {
    const other = rec?.phase === 'fail' ? rec.receipt?.other : queueOf(c.id)?.other;
    if (other?.session_id) go('#/c/' + encodeURIComponent(other.session_id));
  } else if (!office.online || working(rec)) return;
  else if (a === 'cancel') {
    const q = queueOf(c.id);
    if (canCancel(office.state, q, item)) start(c.id, { op: 'cancel', target: q.op_id });
  } else if (!allowed(office.state, item, a)) return;
  else if (a === 'unarchive') start(c.id, { op: 'unarchive' });
  else if (a === 'redirect' && item.kind !== 'native') {
    if (rec?.phase === 'fail' && !await close(box, rec.cid)) return;
    if (chat === c) openPanel();
  } else confirmBox(a);
}

function openPanel() {
  const item = findItem(chat.id);
  if (!allowed(office.state, item, 'redirect')) return;
  confirmRound(); // 看着现在这一轮点开的
  panels.set(chat.id, { live: isLive(item.kind), round: roundOf(rawItem(chat.id)) });
  if (!chat.warn) chat.note = ''; // 「不能确认旧子代理停了」这类提醒要一直看得到
  renderChat();
  autosize($('rdText'));
  $('rdText').focus();
}
function closePanel() {
  panels.delete(chat.id);
  renderChat();
  ($('card').querySelector('[data-a="redirect"]') || (alive($('sayTurn')) ? $('sayTurn') : $('chatTitle'))).focus({ preventScroll: true });
}
function sendPanel() {
  const panel = chat && panels.get(chat.id);
  const id = chat?.id;
  if (panel && allowed(office.state, findItem(id), 'redirect')) sendInput(here(), $('rdText'), (text) => sendText(id, { op: 'redirect', text, useDraft: true, round: panel.round }));
}

// ── 确认框 ──
// 打开以后会话可能变了：每次拿到新状态都重新算一遍内容，变了就换成真实情况，不让人按旧情况确认
let asked = null; // { sid, act, turn, ask, req, key, at }
function openDialog(more) {
  asked = { sid: chat.id, key: '', at: 0, ...more };
  tendDialog();
  $('dlg').showModal();
  $('dlg').querySelector('button')?.focus();
}
function confirmBox(a) {
  const item = findItem(chat.id);
  openDialog({ act: a, live: isLive(item.kind), turn: item.t?.turn, ask: item.ask?.id });
}
function askResume(sid, req) { if (chat?.id === sid && !$('dlg').open) openDialog({ act: 'resume', req }); }
function dlgModel() {
  const item = findItem(asked.sid);
  const who = castOf(item) || srcName(item) || '它';
  const live = isLive(item?.kind);
  const now = item ? `它现在的状态：${wordOf(item)}。` : '';
  const ack = (title, text = now) => ({ who, title, text, no: '知道了' });
  if (!office.online) return ack(`${offWord()}，现在操作不了`, '等它回来再试。');
  if (asked.act === 'resume') {
    if (heldByQueue(queueOf(asked.sid), asked.req.op)) return ack('还没发：已经有一句在排队', `${HELD}你写的内容还在。`);
    if (!hasOp(office.state, 'allow_resume')) return ack('现在还不能发', NO_RESUME);
    const fits = asked.req.op === 'redirect' ? allowed(office.state, item, 'redirect') : item?.kind !== 'archived' && item?.kind !== 'native';
    if (!fits) return ack('它的状态变了，还没发', `${now}你写的内容还在。`);
    if (!sameRound(asked.req.op, asked.req.round, roundOf(rawItem(asked.sid)))) return ack(roundWhy(asked.req.round, roundOf(rawItem(asked.sid))) === NEW_ASK ? '它的问题变了，还没发' : '它已经到了新的一轮，还没发', '请看过现在的对话再决定。你写的内容还在。');
    return { who, sub: `${titleOf(item)} · ${repoOf(item)}`, title: '仍然发送？', text: RESUME, no: '先不发', yes: '仍然发送' };
  }
  if (asked.act === 'stop' && !live) return ack('它已经停下来了');
  if (asked.act === 'redirect' && (item?.kind !== 'native' || item.ask?.id !== asked.ask)) return ack('题目已经有变化了');
  if (!allowed(office.state, item, asked.act)) return ack('现在操作不了了');
  if (live && asked.live && item.t.turn !== asked.turn) return ack('它已经开始新的一轮了', '刚才那一轮已经结束。要停的话，看看现在在做什么再点。');
  const cuts = '正在跑的命令，后台任务也可能一起停';
  const keeps = ['不会撤回', '已经改过的文件'];
  if (queueOf(asked.sid)) keeps[1] += '（排队还没送的那句会取消，放回输入框）';
  const sub = `${titleOf(item)} · ${repoOf(item)}`;
  if (asked.act === 'stop') return { who, sub, title: `让「${who}」停下？`, rows: [['会中断', cuts], keeps, ['停下后', '可以在这段对话里接着说']], no: '先不停', yes: '停止', ic: 'i-stop' };
  if (asked.act === 'redirect') return { who, sub, title: '停下，改用文字回答？', rows: [['会作废', '这道题会作废，Mac 上也不能再选'], keeps, ['接下来', '先写答案，点「停下并发送」才会真的停']], no: '先不改', yes: '去写答案' };
  const after = ['之后', '从列表收起，对话不会删，随时能恢复'];
  if (live) return { who, sub, title: `先停下「${who}」，再归档？`, rows: [['会中断', cuts], keeps, after], no: '先不归档', yes: '停下并归档' };
  return { who, sub, title: `结束并归档「${who}」？`, rows: [item.kind === 'native' ? ['会作废', '还没回答的这道题'] : ['会中断', '后台任务（还有在跑的话）'], keeps, after], no: '先不归档', yes: '归档', soft: true };
}
function tendDialog() {
  if (!asked) return;
  const m = dlgModel();
  const key = JSON.stringify(m);
  if (key === asked.key) return;
  const changed = !!asked.key;
  asked.key = key;
  asked.at = changed ? Date.now() : 0;
  $('dlg').replaceChildren(
    el('div', { class: 'who' }, el('span', { class: 'oc-av', 'aria-hidden': 'true' }, m.who[0]), el('div', {}, el('h3', { id: 'dlgT' }, m.title), m.sub && el('p', {}, m.sub))),
    el('div', { id: 'dlgD' }, m.rows ? el('ul', {}, m.rows.map(([k, v]) => el('li', {}, el('span', {}, k), el('div', {}, v)))) : el('p', { class: 'say' }, m.text)),
    el('div', { class: 'oc-btns' }, el('button', { type: 'button', class: 'oc-btn', onclick: () => $('dlg').close() }, m.no),
      m.yes && el('button', { type: 'button', class: 'oc-btn ' + (m.soft ? 'pri' : 'bad'), onclick: confirmed }, m.ic && icon(m.ic), m.yes)));
  if (changed) { $('dlg').querySelector('button').focus(); announce(asked.sid, m.title); }
}
function confirmed() {
  if (!asked || Date.now() - asked.at < 600) return; // 内容刚换，这一下是冲着旧内容点的
  const { sid, act: a, req } = asked;
  const key = asked.key;
  tendDialog();
  if (key !== asked.key) return;
  asked = null;
  $('dlg').close(); // 先关（焦点同步回到原按钮），再换操作区：close 事件是异步的，靠它恢复焦点会丢
  if (chat?.id !== sid) return;
  if (a === 'resume') start(sid, { ...req, resume: true });
  else if (a === 'redirect') openPanel(); else start(sid, { op: a });
}

// 底部换内容时焦点不能掉：原来的元素没了才移，先到底部标题，再到对话标题
const alive = (n) => n.isConnected && !n.disabled && n.getClientRects().length > 0;
function refocus(had) {
  if ($('dlg').open || !$('sheet').hidden) return;
  if (!had || (alive(had) && document.activeElement === had)) return;
  if (alive(had)) return;
  const t = $('card').hidden ? null : $('card').querySelector('.oc-dk-t');
  (t || $('chatTitle')).focus({ preventScroll: true });
}

// ── 对话 ──
let chat = null; // { id, timer, r, rev, failed({msg, code}), lastOk, open(展开的工具组), views(diff 用), last(最后见到的会话), busy, shown(定位过了), pin(跟着底部走), note }
let seed = null; // 刚派出去、Mac 的状态里还没有它时，先用派单的内容顶着
const gone = (c) => c.failed?.code === 'no_such_task'; // 只有 Mac 明说没有这个会话才算找不到

function openChat(id) {
  if (chat?.id === id) return;
  closeChat();
  chat = { id, r: null, failed: null, lastOk: 0, open: new Set(), views: {}, pin: true, note: '', timer: setInterval(loadMessages, 4000) };
  if (seed?.id === id && !seed.shown) { seed.shown = true; bubblesOf(id).push({ text: seed.task, state: 'sent', at: seed.at, base: 0, first: true }); }
  for (const id2 of ['top', 'log', 'tail']) $(id2).replaceChildren();
  $('newMsg').hidden = true;
  showDraft(here());
  renderChat();
  autosize($('sayText'));
  loadMessages();
}
function closeChat() {
  if (!chat) return;
  clearInterval(chat.timer);
  if (asked) { asked = null; $('dlg').close(); }
  chat = null;
}

function renderChat() {
  if (!chat) return;
  const f = document.activeElement;
  const had = document.querySelector('.oc-chat').contains(f) ? f : null;
  const rec = db.ops.get(here());
  if (rec?.phase === 'sent') addSent(rec);
  const item = findItem(chat.id);
  if (item) chat.last = item;
  renderChatMeta(item);
  renderDock(item);
  updateSay();
  paintChat();
  refocus(had);
}

const copiesOf = (item) => (item?.t ? boardOf(items).copies.get(item.session_id) || [] : []);
// 停止这类操作没说准之前，会话在不在跑也说不准；说一句话没说准不影响它的状态
const unsure = (rec) => (rec?.phase === 'unknown' || rec?.phase === 'check') && rec.live && rec.op !== 'say';

function renderChatMeta(item) {
  const a = item || (office.online ? null : chat.last);
  const rec = opOf(chat.id);
  const missing = gone(chat);
  const you = firstLine(chat.r?.messages?.find((m) => m.who === 'you')?.text);
  const title = missing ? '找不到这个会话' : a || chat.last ? titleOf(a || chat.last) : chat.r ? you || '这个会话'
    : loaded && !office.online ? '暂时读不到' : chat.failed ? '读不到这段对话' : '读取中…';
  if ($('chatTitle').dataset.t !== title + !!a?.t?.copy_of) {
    $('chatTitle').dataset.t = title + !!a?.t?.copy_of;
    $('chatTitle').replaceChildren(...[a?.t?.copy_of != null && !missing && el('span', { class: 'oc-tag' }, '副本'), title].filter(Boolean));
  }
  let meta = [];
  if (a && !missing) {
    let [dot, st, word] = [DOT[a.kind], a.kind, wordOf(a)];
    if (!office.online) [dot, st, word] = ['idle', 'offline', loaded ? `离线前：${word}` : word];
    else if (rec?.phase === 'run' && rec.live && rec.op !== 'say') word = '正在停下';
    else if (unsure(rec)) [dot, st, word] = ['idle', 'offline', '状态不确定'];
    else if (rec?.phase === 'sent') [dot, st, word] = ['idle', 'stopped', '已送到'];
    const rest = [numOf(a), a.t?.turn > 1 && `第 ${a.t.turn} 轮`, roleZh(a), repoOf(a), srcName(a)].filter(Boolean).join(' · ');
    meta = [['i', dot], ['st', word, st], ['span', rest], desk() && a.cwd && ['code', tilde(a.cwd), a.cwd]].filter(Boolean);
  }
  const key = JSON.stringify(meta);
  if ($('chatMeta').dataset.k !== key) {
    $('chatMeta').dataset.k = key;
    $('chatMeta').replaceChildren(...meta.map(([t, x, y]) => (t === 'i' ? el('i', { class: 'dot ' + x, 'aria-hidden': 'true' }) : t === 'st' ? el('span', { class: 'st', 'data-s': y }, x)
      : t === 'code' ? el('code', { title: y }, x) : el('span', {}, x))));
  }
  const off = !office.online || pending(rec);
  $('relay').hidden = missing || !(a || chat.last)?.cwd;
  $('relay').disabled = !office.online || working(rec);
  $('arch').hidden = missing || !allowed(office.state, item, 'finish');
  $('arch').disabled = off;
  $('archText').textContent = isLive(a?.kind) ? '停下并归档' : '结束并归档';
  $('more').hidden = missing || !(a || chat.last);
}
function updateSay() {
  const no = !$('sayText').value.trim() || (!!chat && !!late(chat.id));
  $('sayGo').disabled = no;
  $('sayQ').setAttribute('aria-disabled', String(no));
  $('rdGo').setAttribute('aria-disabled', String(!$('rdText').value.trim()));
}

async function loadMessages() {
  if (!chat || chat.busy || document.hidden || leaving) return; // 上一次还没回就跳过，Mac 慢时不叠请求
  if (loaded && !office.online) return; // 知道它不在线就不问了，回来后下一轮自动接上
  const c = chat;
  c.busy = true;
  try {
    // 带上次的 rev：记录没变时 Mac 只回 {unchanged}，不再把几百 KB 的对话原样传一遍
    const r = await call('transcript', c.r && c.rev ? { session_id: c.id, rev: c.rev } : { session_id: c.id });
    if (chat !== c) return; // 期间换了会话：这份是别人的对话
    c.rev = r.rev || null;
    c.lastOk = Date.now();
    const before = JSON.stringify(bubblesOf(c.id));
    const same = r.unchanged && c.r;
    if (!same) c.r = { messages: r.messages || [], truncated: !!r.truncated, by: r.truncated_by, note: r.note };
    // 本地先放上的气泡：记录里真出现了这一句（见 chat.js），就交给记录显示
    locals.set(c.id, claimLocal(bubblesOf(c.id), c.r.messages, Date.now(), c.r.truncated));
    const rec = db.ops.get(boxOf(c.id));
    if (rec && isText(rec) && rec.phase === 'unknown' && arrived(rec, c.r.messages)) {
      await locked(() => { if (db.ops.get(boxOf(c.id))?.cid === rec.cid) db.ops.del(boxOf(c.id)); });
      note(boxOf(c.id), '查到了：这句已经在对话记录里，不用再发。');
    } else if (same && !c.failed && before === JSON.stringify(bubblesOf(c.id))) return; // 什么都没变：不重画
    c.failed = null;
  } catch (e) {
    if (chat !== c) return;
    c.failed = { msg: e.message, code: e.code };
  } finally {
    c.busy = false;
  }
  if (chat === c) renderChat();
}

// 把一组 [id, sig, make] 放进容器。id 是这条消息自己的身份（时间 + 谁 + 内容），不靠序号：
// 超过 200 条时最旧的被挤出、前面的序号整体挪动，也只删掉被挤出的那几个节点；id 相同、内容（sig）没变的节点原样留着，
// 展开的工具组、选中的文字、读屏都不受打扰，新消息只是追加。返回有没有新出现的 id。
function diff(box, name, list) {
  const v = (chat.views[name] ||= new Map()); // id → { sig, node }
  const next = new Map();
  let grew = false;
  for (const [id, sig, make] of list) {
    const old = v.get(id);
    if (!old) grew = true;
    next.set(id, old && old.sig === sig ? old : { sig, node: make(), stale: old?.node });
  }
  for (const [id, o] of v) if (next.get(id) !== o && !next.get(id)?.stale) o.node.remove();
  let at = box.firstChild;
  for (const o of next.values()) {
    if (o.stale) { if (at === o.stale) at = o.node; o.stale.replaceWith(o.node); delete o.stale; }
    if (o.node !== at) box.insertBefore(o.node, at);
    at = o.node.nextSibling;
  }
  chat.views[name] = next;
  return grew;
}

// 读者往上翻着看时，记下视口里头几个节点离顶边多远；改完 DOM 挑第一个还在的挪回原位（被挤出的、换了内容的跳过）。
// 浏览器自带的 overflow-anchor Safari 不支持，所以自己补
function anchors(s) {
  const r = s.getBoundingClientRect();
  const out = [];
  for (const n of $('log').children) {
    const b = n.getBoundingClientRect();
    if (b.bottom <= r.top) continue;
    if (b.top >= r.bottom || out.length >= 6) break;
    out.push({ n, y: b.top });
  }
  return out;
}

const avatar = (a) => el('span', { class: 'oc-av', 'aria-hidden': 'true' }, castOf(a)[0] || SOURCE_AV[a?.source] || 'A');
const whoName = (a) => castOf(a) || srcName(a) || 'agent';
const head = (a, at) => el('div', { class: 'oc-head' }, avatar(a), el('span', { class: 'oc-who' }, el('b', {}, whoName(a)), when(at)));

function toolGroup(m, k) {
  const steps = Array.isArray(m.steps) ? m.steps : [];
  const n = Math.max(m.count || 1, steps.length);
  const lastStep = steps[steps.length - 1];
  const last = lastStep ? lastStep.what || lastStep.name : m.text;
  return el('details', { class: 'oc-tools oc-in', open: chat.open.has(k), ontoggle: (e) => (e.target.open ? chat.open.add(k) : chat.open.delete(k)) },
    el('summary', {}, icon('i-tool'), el('span', {}, n > 1 && `用了 ${n} 个工具 · `, el('b', {}, last || '工具')), icon('i-chev', 'chev')),
    el('ol', {},
      n > steps.length && steps.length > 0 && el('li', {}, el('code', {}, '…'), el('span', {}, `前面还有 ${n - steps.length} 步`)),
      steps.length ? steps.map((s) => el('li', {}, el('code', { title: s.name }, s.name), el('span', {}, s.what || '')))
        : el('li', {}, el('code', {}, '·'), el('span', {}, m.text || ''))));
}

// 一轮收尾：做完 / 已停止 / 异常退出。不知道结果就不写「做完」
function endStrip(a) {
  const t = a?.t;
  const kind = a?.kind === 'stopped' || a?.kind === 'crashed' ? a.kind : a?.kind === 'done' || (['idle', 'ended', 'archived'].includes(a?.kind) && t?.outcome === 'done') ? 'done'
    : a?.kind === 'archived' ? { stopped: 'stopped', failed: 'crashed' }[t?.outcome] : '';
  if (!kind || !t) return null; // 旧 bridge 的状态只有一句话，不加收尾条
  const say = canSay(office.state, a) ? '可以接着说。' : '';
  const open = a.kind !== 'archived' && allowed(office.state, a, 'finish');
  const text = unseen(t) ? blankOf(a) : kind === 'done' ? (a.kind === 'archived' ? '结果在上面。' : `结果在上面。${say && open ? '要改直接说，没问题就归档。' : ''}`)
    : kind === 'stopped' ? `${STOPPED_BY[t.by] || '停了'}，还没做完。改过的文件都在${say ? '，可以接着说' : ''}。${t.resumes_agents === true ? '再续聊时，之前的子代理可能会恢复，把命令再跑一遍。' : ''}`
      : `没做完就断了${firstLine(a.outcome) ? `：${firstLine(a.outcome).slice(0, 200).replace(/[。.]$/, '')}` : ''}。改过的文件都在${say ? '，发一句「继续」可以接着做' : ''}。`;
  return { kind, text, time: when(a.since), arch: open, off: !office.online || pending(db.ops.get(boxOf(a.session_id))) };
}
const END = { done: ['i-check', '做完了'], stopped: ['i-stop', '已停止'], crashed: ['i-warn', '异常退出'] };

function paintChat() {
  if (!chat) return;
  const c = chat;
  const item = findItem(c.id);
  const a = item || c.last;
  const rec = opOf(c.id);
  const mine = bubblesOf(c.id).filter((e) => e.state !== 'seen');
  const s = $('stream');
  const stick = c.pin || !c.shown;
  const msgs = gone(c) ? [] : c.r?.messages || [];
  const on = office.online;
  const still = !on || unsure(rec); // 说不准还在不在跑：动画停下，只写最后看到的

  // top / tail 里的东西没有轮换问题：身份就是内容
  const top = [];
  const add = (list, k, make) => list.push([k, k, make]);
  if (c.r && !gone(c) && loaded && !on) { const t = `${offWord()}，下面是 ${ago(c.lastOk / 1000)}前的内容`; add(top, t, () => el('div', { class: 'oc-trunc bad', role: 'status' }, t)); }
  else if (c.r && c.failed && !gone(c)) { const t = `刷新失败，下面是 ${ago(c.lastOk / 1000)}前的内容`; add(top, t, () => el('div', { class: 'oc-trunc bad', role: 'status' }, t)); }
  if (copied.has(c.id) && !v2()) add(top, 'copy', () => el('div', { class: 'oc-banner warn' }, '这是副本：原会话正在 Mac 上开着，Claude 另开了这一份接着做。下面是副本的对话，在这里说的话原会话收不到。'));
  if (a?.t && !gone(c)) {
    const link = (label, id) => el('button', { type: 'button', class: 'oc-link', onclick: () => go('#/c/' + encodeURIComponent(id)) }, label);
    if (a.t.copy_of != null) {
      const src = a.t.copy_of > 0 && items.find((x) => x.t?.task === a.t.copy_of);
      const t = `${a.t.copy_of > 0 ? `这是副本，${day(a.t.at)}从「${src ? titleOf(src) : `#${a.t.copy_of}`}」分出来的` : `这是副本${day(a.t.at) ? `，${day(a.t.at)}分出来的` : ''}，不知道原会话是哪个`}。在这里说的话，原会话收不到。`;
      add(top, t + (src ? src.session_id : ''), () => el('div', { class: 'oc-banner info' }, t, src && el('br'), src && link('看原会话', src.session_id)));
    }
    const kids = copiesOf(a);
    if (kids.length) {
      const t = `这个会话有 ${kids.length} 份旧副本${day(kids[0].since) ? `，最近一份 ${day(kids[0].since)}还在更新` : ''}。在这里说的话，副本收不到。`;
      add(top, t + kids[0].session_id, () => el('div', { class: 'oc-banner warn' }, t, el('br'), link('看最近的副本', kids[0].session_id)));
    }
  }
  if (c.r?.note && !msgs.length && !gone(c)) { const t = c.r.note; add(top, 'note:' + t, () => el('div', { class: 'oc-banner info' }, t)); }
  if (c.r?.truncated && !gone(c)) { const t = TRUNC[c.r.by] || TRUNC.other; add(top, 'trunc:' + t, () => el('div', { class: 'oc-trunc' }, t)); }

  const bubble = rec && isText(rec) && ['run', 'check', 'unknown', 'fail'].includes(rec.phase) && rec.why !== 'quiet' ? rec : null;
  const log = [];
  const ids = messageIds(msgs);
  const lastMsg = msgs[msgs.length - 1];
  const queue = gone(c) ? null : queueOf(c.id);
  const asking = item?.kind === 'wait' && !!item.t && !mine.length && (!bubble || bubble.phase === 'fail');
  const askAt = asking ? askIndex(msgs, needsLook(item.t)) : -1; // 最后一条回复就是在问你
  const askTag = asking ? (on ? '' : '离线前：') + wordOf(item) : '';
  const reply = (text, ask) => el('div', { class: 'md oc-in' + (ask ? ' oc-ask' : '') }, ask && el('span', { class: 'tag' }, ask), render(parseMd(text), el));
  const native = item?.kind === 'native';
  let turn = '';
  const turnHead = (id, at) => { if (!turn) { turn = id; log.push(['head|' + id, JSON.stringify([whoName(a), when(at)]), () => head(a, at)]); } };
  msgs.forEach((m, i) => {
    const text = m.text || '';
    const id = ids[i];
    if (m.who === 'you') { turn = ''; log.push([id, '', () => el('div', { class: 'oc-you' }, text)]); return; }
    turnHead(id, m.at);
    if (m.who === 'tool') log.push([id, JSON.stringify(m), () => toolGroup(m, id)]);
    else if (m.who === 'ask') log.push([id, JSON.stringify([m, native && on]), () => askView(m, el, icon, native && on)]);
    else { const ask = i === askAt ? askTag : ''; log.push([id, ask, () => reply(text, ask)]); }
  });
  // 对话记录读不到回复正文（比如 DSH 的旧会话），但有结果或问题：当成一条 agent 回复
  const bare = c.r && !gone(c) && a?.outcome && !native && !(a.t && isLive(a.kind)) && (!msgs.length || (asking && askAt < 0));
  if (bare) { turnHead('outcome', ''); log.push(['outcome|' + a.outcome, asking ? askTag : '', () => reply(a.outcome, asking ? askTag : '')]); }

  const tail = [];
  // 题目只在快照里有、对话里还没读到（或者根本没读到）
  if (c.r && native && !msgs.some((m) => m.who === 'ask' && (m.state === 'open' || m.open || m.id === item.ask?.id))) {
    const q = { ...item.ask, state: 'open', text: '它在等你选，但题目没读到。请去 Mac 上看。' };
    tail.push([JSON.stringify(['ask', q, on]), () => askView(q, el, icon, on)]);
  }
  const end = c.r && !gone(c) && !unsure(rec) && endStrip(item);
  if (end) {
    const [ic, word] = END[end.kind];
    tail.push([JSON.stringify(['end', end]), () => el('section', { class: 'oc-end ' + end.kind }, el('span', { class: 'mk', 'aria-hidden': 'true' }, icon(ic)),
      el('div', {}, end.time && el('time', {}, end.time), el('b', {}, word), el('p', {}, end.text),
        end.arch && el('div', { class: 'oc-btns oc-mob' }, el('button', { type: 'button', class: 'oc-btn', disabled: end.off, onclick: () => act('finish') }, icon('i-box'), '结束并归档'))))]);
  }
  const addBubble = (text, cls, st, stCls = '') => {
    tail.push([JSON.stringify(['local', text, cls]), () => el('div', { class: 'oc-you' + cls }, text)]);
    if (st) tail.push([JSON.stringify(['st', st]), () => el('div', { class: 'oc-you-st' + stCls }, st)]);
  };
  for (const e of mine) {
    addBubble(e.text, '', e.state === 'lost' ? (e.unsure ? '不确定有没有送到' : e.sure ? 'Mac 收到了，还没在记录里看到' : '没在记录里看到这条，可能没送到') : e.sure ? '已送到' : '');
  }
  if (queue && !bubble && !(queue.own && arrived(queue.own.rec, msgs))) {
    addBubble(queue.text ? queue.text + (queue.cut ? '…' : '') : '（这里看不到排队的内容）', ' queued', queue.own?.look === 'running' ? '正在送' : '已排队，还没送到');
  }
  if (bubble?.phase === 'run') addBubble(bubble.text, ' pending', bubble.queue ? '正在排队…' : bubble.op === 'redirect' ? '正在改方向…' : '发送中…');
  else if (bubble) {
    const got = deliveryOf(bubble);
    if (got !== 'no') addBubble(bubble.text, '', got === 'yes' ? '已送到' : '不确定有没有送到');
    else if (bubble.code === 'cancelled') addBubble(bubble.text, '', '已取消，没有送达');
    else addBubble(bubble.text, '', !bubble.receipt && !bubble.v2 ? '没发出去' : '没有送到', ' fail');
  }

  const lastIsAgent = !mine.length && !bubble && msgs.length && lastMsg.who !== 'you';
  if (gone(c)) {
    tail.length = 0;
    tail.push(['gone', () => el('div', { class: 'oc-center' }, el('h3', {}, '找不到这个会话'), '这台 Mac 上没有它的记录。可能已经删掉，也可能是链接不完整。', el('br'),
      el('button', { type: 'button', class: 'oc-btn', onclick: () => go('#/') }, '回会话列表'))]);
  } else if (!c.r && loaded && !on) {
    const t = `${seenAgo()}${office.fetchFailed ? '' : '连上后会自动打开，不用刷新。'}`;
    tail.push([JSON.stringify(['off', offWord(), t]), () => el('div', { class: 'oc-center' }, el('h3', {}, `${offWord()}，读不到这段对话`), t)]);
    const said = item && (item.outcome || item.line || item.status);
    if (said) tail.push([JSON.stringify(['seen', item.kind, said]), () => el('div', { class: 'md oc-ask oc-last' }, el('span', { class: 'tag' }, `离线前最后看到：${wordOf(item)}`), render(parseMd(said), el))]);
  } else if (!c.r && !mine.length && !bubble) {
    if (c.failed) tail.push([JSON.stringify(['err0', c.failed]), () => el('div', { class: 'oc-center' }, el('h3', {}, '读不到这段对话'), c.failed.msg, el('br'),
      el('button', { type: 'button', class: 'oc-btn', onclick: () => { c.failed = null; renderChat(); loadMessages(); } }, '重试'))]);
    else tail.push(['sk', skeleton]);
  } else if (c.r && !c.r.note && !msgs.length && !c.r.truncated && !mine.length && !bubble && !a?.outcome && a?.kind !== 'working' && !blankOf(a)) {
    tail.push(['empty', () => el('div', { class: 'oc-center' }, el('h3', {}, '还没有对话'), '这个会话还没说过话。发一句给它，或者等它开工。')]);
  }
  if (c.r && !gone(c) && !bare && !native && blankOf(item) && !end) {
    const t = blankOf(item);
    tail.push([t, () => (item.kind === 'wait' ? el('div', { class: 'md oc-in oc-ask' }, el('span', { class: 'tag' }, askTag || wordOf(item)), t) : el('p', { class: 'oc-lastseen oc-in' }, t))]);
  }
  if (c.r && !gone(c) && a && isLive(a.kind) && still) {
    const t = `最后看到：${firstLine(stripStuck(a.status)) || WORD[a.kind]}`;
    tail.push([t, () => el('p', { class: 'oc-lastseen oc-in' }, t)]);
  } else if (item?.kind === 'working' && !gone(c) && (on || !loaded)) {
    if (!lastIsAgent) tail.push(['whead', () => el('div', { class: 'oc-head' }, avatar(a), el('span', { class: 'oc-who' }, el('b', {}, whoName(a))))]);
    const todos = a.todos || [];
    const txt = `${firstLine(a.status) || '在干活'}${a.since > 0 ? ` · 已 ${ago(a.since)}` : ''}`;
    // 点的动画不能每 4 秒被重建打断：key 只认会变的文字
    tail.push([JSON.stringify(['work', txt, todos.map((t) => t.state)]), () => el('div', { class: 'oc-working oc-in' },
      el('span', { class: 'oc-dots', 'aria-hidden': 'true' }, el('i'), el('i'), el('i')), txt,
      todos.length > 0 && el('span', { class: 'oc-bar2', role: 'img', 'aria-label': `${todos.filter((t) => t.state === 'done').length}/${todos.length} 步` }, todos.map((t) => el('i', { class: t.state === 'done' ? 'on' : null }))))]);
  } else if (item?.kind === 'stuck' && !gone(c)) {
    const t = stripStuck(a.status);
    tail.push([JSON.stringify(['stuck', t]), () => el('div', { class: 'oc-callout stuck' }, el('b', {}, '卡住了'), t ? `卡在：${t}` : '没有说原因，可以看看上面的对话。')]);
  }

  const tailIds = new Map();
  const tail3 = tail.map(([k, make]) => { const n = (tailIds.get(k) || 0) + 1; tailIds.set(k, n); return [`${k}#${n}`, '', make]; });
  const marks = stick ? [] : anchors(s);
  diff($('top'), 'top', top);
  const grew = diff($('log'), 'log', log);
  const tailGrew = diff($('tail'), 'tail', tail3);
  if (!c.shown) {
    s.scrollTop = s.scrollHeight;
    // 推送链接打开：状态和对话都到了才定位一次。问题一屏放不下就对齐到它的开头，之后的刷新不再抢滚动位置
    if ((!c.r && !gone(c)) || !loaded) return;
    c.shown = true;
    const q = document.querySelector('.oc-q.now, #log .oc-ask');
    const y = q ? q.getBoundingClientRect().top - s.getBoundingClientRect().top - 12 : 0;
    if (y < 0) { s.scrollTop += y; c.pin = false; }
    return;
  }
  if (stick) { if (grew || tailGrew) s.scrollTop = s.scrollHeight; return; }
  const m = marks.find((x) => x.n.isConnected);
  if (m) s.scrollTop += m.n.getBoundingClientRect().top - m.y;
  if (grew || tailGrew) $('newMsg').hidden = false;
}

function skeleton() {
  return el('div', { class: 'oc-sk', 'aria-busy': 'true' }, el('span', { class: 'oc-vh' }, '读取对话中…'),
    el('div', { class: 'sk', style: 'align-self:flex-end;width:62%;height:40px;border-radius:18px 18px 6px 18px' }),
    el('div', { class: 'row' }, el('div', { class: 'sk', style: 'width:28px;height:28px;border-radius:9px;flex:none' }),
      el('div', { class: 'lines' }, el('div', { class: 'sk', style: 'width:40%' }), el('div', { class: 'sk' }), el('div', { class: 'sk', style: 'width:85%' }), el('div', { class: 'sk', style: 'width:60%' }))));
}

function toBottom() { const s = $('stream'); if (chat) chat.pin = true; s.scrollTop = s.scrollHeight; $('newMsg').hidden = true; }

function sendSay() {
  const id = chat?.id;
  if (!id || $('say').hidden || late(id)) return;
  const queue = !canSay(office.state, findItem(id)) && canQueue(office.state, findItem(id));
  sendInput(here(), $('sayText'), (text, round) => sendText(id, { op: 'say', text, useDraft: true, round, queue }));
}

// 「在这个目录派新活」：会话的目录直接成为派活的目录，角色也沿用这个会话的
let relayRole;
function relayHere() {
  const a = chat && (findItem(chat.id) || chat.last);
  if (!a?.cwd) return;
  relayRole = a.role || '';
  go('#/new?dir=' + encodeURIComponent(a.cwd));
}

// ── 新对话（派活）──
let dirs = [];
let dirsError = '';
let dirQ = '';
let lastRecent = '';
let lastNewCard = '';
const pick = { role: 'auto', host: 'claude', dir: '' };

function recent() { try { return JSON.parse(localStorage.getItem(RECENT)) || []; } catch { return []; } }
function remember(dir) { try { localStorage.setItem(RECENT, JSON.stringify([dir, ...recent().filter((d) => d !== dir)].slice(0, 8))); } catch { /* 隐私模式存不了也不影响派活 */ } }
const dirName = (p) => dirs.find((d) => d.path === p)?.name || (p || '').split('/').filter(Boolean).pop() || p;

let loadingDirs = null;
function loadDirs() { return (loadingDirs ||= fetchDirs().finally(() => { loadingDirs = null; })); }
async function fetchDirs() {
  try {
    dirs = (await call('dirs')).dirs || [];
    dirsError = '';
    if (!pick.dir) pick.dir = recent().find((p) => dirs.some((d) => d.path === p)) || '';
  } catch (e) { dirsError = e.message; }
  renderNew();
  if (sheetKind === 'dir') fillDirSheet();
}

async function enterNew(dir) {
  if (relayRole !== undefined) {
    const r = relayRole === 'pm' ? 'auto' : relayRole;
    if (rolesFor(office.state).some(([v]) => v === r)) pick.role = r;
    relayRole = undefined;
  }
  $('sendErr').hidden = true;
  renderNew();
  if (!dirs.length && !dirsError) await loadDirs();
  if (!dir) return;
  if (!dirs.length) { pick.dir = dir; dirQ = ''; } // 读不到目录表：先用它，Mac 那边还会再查一遍
  else if (dirs.some((d) => d.path === dir)) { pick.dir = dir; dirQ = ''; }
  else {
    pick.dir = '';
    dirQ = dir.split('/').filter(Boolean).pop() || '';
    showSendErr(`${dir} 不在可派活的仓库里，请在下面挑一个`);
  }
  renderNew();
  if (desk()) $('task').focus();
}

function showSendErr(t) { const e = $('sendErr'); e.textContent = t; e.hidden = false; }

function pk(btn, k, v, need) {
  btn.className = 'oc-pk' + (need ? ' need' : '');
  btn.replaceChildren(...(need ? [v] : [el('span', { class: 'k' }, k), el('span', { class: 'v' }, v)]), icon('i-down'));
  btn.setAttribute('aria-label', need ? '选目录' : `${k}：${v}`);
  btn.disabled = pending(db.ops.get(NEW));
}

function renderNew() {
  fitPick(pick);
  pk($('pkRole'), '交给', rolesFor(office.state, pick.role).find(([v]) => v === pick.role)[1].replace(/（.*）/, ''));
  pk($('pkDir'), '目录', pick.dir ? dirName(pick.dir) : '选目录', !pick.dir);
  $('pkDir').title = pick.dir || '';
  pk($('pkHost'), '用', HOSTS.find(([v]) => v === pick.host)[1]);
  const rec = opFor(NEW);
  const m = rec && opCard(rec);
  const card = JSON.stringify(m);
  if (card !== lastNewCard) { lastNewCard = card; fillCard($('newOp'), m, rec); }
  if (m) $('sendErr').hidden = true; // 上一次的说法（比如叫人重试）和这张卡片会打架
  $('task').disabled = !!m;
  const down = plainDown(office.state, pick);
  $('go').disabled = !!m || !pick.dir || !$('task').value.trim() || !office.online || down;
  $('newOff').hidden = !loaded || office.online;
  $('newPlain').hidden = !loaded || !office.online || !down;
  const rank = recent().filter((p) => dirs.some((d) => d.path === p)).slice(0, 4);
  $('recentDirs').hidden = !rank.length;
  // 轮询每 4 秒都会走到这里：内容没变就不重建，免得按着的按钮、键盘焦点被换掉
  const key = JSON.stringify([rank.map((p) => dirs.find((x) => x.path === p)), pick.dir, !!m]);
  if (key === lastRecent) return;
  lastRecent = key;
  $('recentList').replaceChildren(...rank.map((p) => {
    const d = dirs.find((x) => x.path === p);
    return el('button', { type: 'button', 'aria-pressed': String(pick.dir === p), title: p, disabled: !!m, onclick: () => { pick.dir = p; $('sendErr').hidden = true; renderNew(); } },
      d.name, d.branch && el('span', {}, d.branch));
  }));
}

function send(ev) {
  ev?.preventDefault();
  if (!pick.dir || pending(db.ops.get(NEW)) || plainDown(office.state, pick)) return;
  $('sendErr').hidden = true;
  sendInput(NEW, $('task'), (task) => startNew({ useDraft: true, args: { host: pick.host, role: pick.role, dir: pick.dir, task } }));
}
const startNew = (req) => launch(NEW, req, (cid) => (req.again ? { ...req.prev, phase: 'run', at: Date.now(), why: '' }
  : { op: 'dispatch', args: req.args, text: req.args.task, cid, phase: 'run', start: Date.now(), at: Date.now(), v2: hasOp(office.state, 'op'), capsV2: capsNow(), snap: office.at || 0, from: location.hash }));
function landed(rec) {
  const r = rec.receipt;
  if (!r?.session_id) return;
  const { host, dir, role: asked2 } = rec.args;
  const role = r.role === 'auto' ? 'pm' : r.role || (asked2 === 'auto' ? 'pm' : asked2);
  seed = { id: r.session_id, task: rec.text, at: rec.at, agent: { session_id: r.session_id, source: sourceOf(host), role, cwd: dir, label: '·' + dirName(dir),
    kind: 'working', t: null, status: '开工中…', line: rec.text, task: rec.text, since: Math.floor(Date.now() / 1000), todos: [] } };
  // 换掉派活页这条历史：返回键从新对话回列表，而不是回到空的派活表单。
  // 等开工的半分钟里人可能去看别的对话了：那就不跳，新会话出现在列表里
  if (location.hash === rec.from) {
    history.replaceState(history.state, '', '#/c/' + encodeURIComponent(r.session_id));
    route();
  }
}

// ── 抽屉 / 弹层 ──
let sheetKind = '';
let sheetBack = null;
function openSheet(kind, title, anchor, kids, wide) {
  const s = $('sheet');
  sheetKind = kind;
  sheetBack = anchor || document.activeElement;
  s.className = 'oc-sheet' + (wide ? ' wide' : '');
  s.replaceChildren(el('div', { class: 'grab', 'aria-hidden': 'true' }), el('h3', { id: 'sheetTitle' }, title), ...kids);
  s.style.cssText = '';
  s.hidden = false;
  $('scrim').hidden = false;
  if (desk() && anchor) {
    const r = anchor.getBoundingClientRect();
    const h = s.offsetHeight;
    s.style.left = Math.max(12, Math.min(r.left, innerWidth - s.offsetWidth - 12)) + 'px';
    s.style.top = (r.bottom + 6 + h > innerHeight - 12 ? Math.max(12, r.top - 6 - h) : r.bottom + 6) + 'px';
  }
  (s.querySelector('input, [aria-selected="true"], button') || s).focus();
}
function closeSheet(restore = true) {
  if ($('sheet').hidden) return;
  $('sheet').hidden = true;
  $('scrim').hidden = true;
  sheetKind = '';
  if (restore) sheetBack?.focus?.();
}

function optSheet(kind, title, anchor, items, cur, set) {
  openSheet(kind, title, anchor, [el('div', { class: 'opts', role: 'listbox', 'aria-label': title },
    items.map(([v, label, off]) => el('button', { type: 'button', class: 'oc-opt', role: 'option', 'aria-selected': String(cur === v), disabled: off, onclick: () => { set(v); closeSheet(); renderNew(); } }, label)))]);
}

function fillDirSheet() {
  const box = $('sheet').querySelector('.opts');
  if (!box) return;
  const q = dirQ.trim().toLowerCase();
  const rank = recent();
  const list = dirs
    .filter((d) => !q || d.name.toLowerCase().includes(q) || (d.branch || '').toLowerCase().includes(q))
    .sort((a, b) => ((rank.indexOf(a.path) + 1 || 99) - (rank.indexOf(b.path) + 1 || 99)));
  if (dirsError && !dirs.length) {
    box.replaceChildren(el('p', { class: 'msg' }, `读不到目录：${dirsError}`, el('button', { type: 'button', class: 'oc-ghost', onclick: () => { dirsError = ''; box.replaceChildren(el('p', { class: 'msg' }, '读取目录中…')); loadDirs(); } }, '重试')));
    return;
  }
  if (!dirs.length) { box.replaceChildren(el('p', { class: 'msg' }, loadingDirs ? '读取目录中…' : '没有可用的仓库')); return; }
  if (!list.length) { box.replaceChildren(el('p', { class: 'msg' }, '没有匹配的目录')); return; }
  box.replaceChildren(...list.map((d) => el('button', { type: 'button', class: 'oc-opt' + (d.worktree ? ' wt' : ''), role: 'option', 'aria-selected': String(pick.dir === d.path), title: d.path,
    onclick: () => { pick.dir = d.path; dirQ = ''; $('sendErr').hidden = true; closeSheet(); renderNew(); } },
  el('span', { class: 'nm' }, d.name), d.branch && el('span', { class: 'br' }, d.branch))));
}
function openDirSheet() {
  if (!dirs.length && !loadingDirs) loadDirs();
  const input = el('input', { type: 'search', placeholder: '搜仓库或分支', 'aria-label': '搜目录', autocomplete: 'off', oninput: (e) => { dirQ = e.target.value; fillDirSheet(); } });
  input.value = dirQ;
  openSheet('dir', '在哪个目录', $('pkDir'), [el('label', { class: 'oc-search' }, icon('i-search'), input), el('div', { class: 'opts', role: 'listbox', 'aria-label': '目录' })], true);
  fillDirSheet();
  input.focus();
}

function openMore() {
  const a = chat && (findItem(chat.id) || chat.last);
  if (!a) return;
  const item = findItem(chat.id);
  const rec = opOf(chat.id);
  const copy = el('button', { type: 'button', class: 'oc-ghost', onclick: async (e) => { const b = e.currentTarget; b.textContent = await copyText(a.cwd) ? '已复制' : '复制失败'; b.focus(); } }, '复制');
  const why = !office.online ? `${offWord()}。派活、停止和归档要等它回来。` : working(rec) ? '上一步还没有结果，先等一下。' : rec?.phase === 'fail' ? '先处理完下面的提示。' : '';
  // 先关菜单、焦点还给 ⋯，再开弹窗：弹窗关掉时才有地方可回
  const opt = (op, label, ic) => el('button', { type: 'button', class: 'oc-opt', onclick: () => { closeSheet(); if (op === 'relay') relayHere(); else act(op); } }, icon(ic), label);
  const can = (op) => allowed(office.state, item, op);
  const live = isLive(item?.kind);
  const opts = why && !((rec?.phase === 'run' || rec?.phase === 'fail') && office.online) ? [] : [
    !why && live && can('stop') && opt('stop', '停止', 'i-stop'),
    !why && live && can('redirect') && opt('redirect', '停下并改方向', 'i-turn'),
    a.cwd && opt('relay', '在这个目录派新活', 'i-relay'),
    !why && can('unarchive') && opt('unarchive', '恢复会话', 'i-box'),
    !why && can('finish') && opt('finish', live ? '停下并归档' : '结束并归档', 'i-box'),
  ].filter(Boolean);
  openSheet('more', '这个会话', $('more'), [
    a.cwd && el('div', { class: 'path' }, el('span', {}, a.cwd), copy),
    why && el('p', { class: 'note' }, why),
    opts.length > 0 && el('div', { class: 'opts' }, opts),
  ].filter(Boolean));
}

// 剪贴板接口要求页面有焦点、浏览器授权；不行就退回老办法
async function copyText(t) {
  try { await navigator.clipboard.writeText(t); return true; } catch { /* 退回下面 */ }
  const ta = el('textarea', { readonly: true, style: 'position:fixed;opacity:0' });
  ta.value = t;
  document.body.append(ta);
  ta.select();
  let ok = false;
  try { ok = document.execCommand('copy'); } catch { /* 都不行就算了 */ }
  ta.remove();
  return ok;
}

function autosize(t) { t.style.height = 'auto'; if (t.value && t.scrollHeight) t.style.height = Math.min(t.scrollHeight + 2, innerHeight * 0.4) + 'px'; }

// ── 接线 ──
$('newDesk').addEventListener('click', () => go('#/new'));
$('newMob').addEventListener('click', () => go('#/new'));
for (const b of document.querySelectorAll('[data-back]')) b.addEventListener('click', back);
$('relay').addEventListener('click', relayHere);
$('more').addEventListener('click', openMore);
$('q').addEventListener('input', (e) => { query = e.target.value; renderBoard(); });
$('say').addEventListener('submit', (e) => { e.preventDefault(); sendSay(); });
$('redir').addEventListener('submit', (e) => { e.preventDefault(); sendPanel(); });
const onType = (e, box) => {
  autosize(e.target);
  keepDraft(box, e.target.value); // 存不下也先让人写，发送时再说
  if (box === NEW) renderNew(); else updateSay();
};
for (const id of ['sayText', 'rdText']) $(id).addEventListener('input', (e) => { if (chat) onType(e, here()); });
$('sayOk').addEventListener('click', () => { confirmRound(); note(here(), ''); renderChat(); $('sayText').focus(); });
// 桌面上 Enter 发送、Shift+Enter 换行；手机上 Enter 就是换行。输入法选字时的 Enter 不算
$('sayText').addEventListener('keydown', (e) => {
  if (e.key === 'Enter' && !e.shiftKey && !ime(e) && desk()) { e.preventDefault(); sendSay(); }
});
// 改方向会打断正在跑的活：Enter 只换行，⌘/Ctrl+Enter 才发
$('rdText').addEventListener('keydown', (e) => { if (e.key === 'Enter' && (e.metaKey || e.ctrlKey) && !ime(e)) { e.preventDefault(); sendPanel(); } });
for (const id of ['sayStop', 'sayTurn']) $(id).addEventListener('click', (e) => act(e.currentTarget.dataset.a));
addEventListener('storage', (e) => { // 别的标签页动了记录、草稿或排队
  if (e.key !== null && !e.key.startsWith('office.')) return;
  for (const box of [NEW, here()]) if (box && (e.key === null || e.key === 'office.draft:' + box)) showDraft(box);
  renderAll();
});
$('rdClose').addEventListener('click', closePanel);
$('arch').addEventListener('click', () => act('finish'));
$('card').addEventListener('click', (e) => { const b = e.target.closest('[data-a]'); if (b) act(b.dataset.a); });
$('newOp').addEventListener('click', async (e) => {
  const a = e.target.closest('[data-a]')?.dataset.a;
  const rec = db.ops.get(NEW);
  if (!a || !rec) return;
  if (a === 'check') lookUp(NEW, rec);
  else if (a === 'retry') {
    const n = office.online && retryOf(rec, Date.now());
    if (n) startNew({ prev: rec, again: n.again, args: rec.args });
  } else if (await close(NEW, rec.cid)) $('task').focus();
});
$('dlg').addEventListener('close', () => { asked = null; if (document.activeElement === document.body && chat) refocus($('dlg')); });
$('dlg').addEventListener('click', (e) => { if (e.target === $('dlg')) $('dlg').close(); }); // 点遮罩 = 取消
$('form').addEventListener('submit', send);
$('task').addEventListener('input', (e) => onType(e, NEW));
$('task').addEventListener('keydown', (e) => { if (e.key === 'Enter' && (e.metaKey || e.ctrlKey) && !ime(e)) send(e); });
$('pkRole').addEventListener('click', (e) => optSheet('role', '交给谁', e.currentTarget, rolesFor(office.state, pick.role), pick.role, (v) => { pick.role = v; }));
$('pkHost').addEventListener('click', (e) => optSheet('host', '用哪个 agent', e.currentTarget, HOSTS.map(([v, label]) => (hostOk(pick.role, v) ? [v, label] : [v, `${label}（直接对话目前只支持 Claude）`, true])), pick.host, (v) => { pick.host = v; }));
$('pkDir').addEventListener('click', openDirSheet);
$('scrim').addEventListener('click', () => closeSheet());
$('newMsg').addEventListener('click', toBottom);
$('stream').addEventListener('scroll', () => {
  const s = $('stream');
  const end = s.scrollTop + s.clientHeight >= s.scrollHeight - 40;
  if (end) $('newMsg').hidden = true;
  if (chat?.shown) chat.pin = end;
}, { passive: true });
// 底部操作区一变高、键盘一弹出，对话流就变矮：本来在看最新内容的，继续停在最新内容
new ResizeObserver(() => { if (chat?.pin) $('stream').scrollTop = $('stream').scrollHeight; }).observe($('stream'));
// 代码块的「复制」：节点是 md.js 拼的，不带监听，这里统一接
$('log').addEventListener('click', async (e) => {
  const b = e.target.closest('.oc-copy');
  if (!b) return;
  const ok = await copyText(b.closest('.pre').querySelector('pre').textContent);
  b.textContent = ok ? '已复制' : '复制失败';
  setTimeout(() => { b.textContent = '复制'; }, 1500);
});
addEventListener('keydown', (e) => {
  if (ime(e) || $('dlg').open) return; // 确认框用原生 dialog，Esc 和 Tab 它自己管
  const sheet = $('sheet');
  if (e.key === 'Escape') {
    if (!sheet.hidden) closeSheet(); else if (chat && !$('redir').hidden && $('redir').contains(document.activeElement)) closePanel();
  } else if (e.key === 'Tab' && !sheet.hidden) {
    const list = [...sheet.querySelectorAll('button, input')].filter((n) => !n.disabled);
    const at = list.indexOf(document.activeElement);
    if (!list.length || (at > 0 && at < list.length - 1)) return;
    if (at < 0 || (e.shiftKey ? at === 0 : at === list.length - 1)) { e.preventDefault(); list[e.shiftKey ? list.length - 1 : 0].focus(); }
  }
});
setInterval(() => { const n = $('card').querySelector('.clock'); const rec = db.ops.get(here()); if (n && rec) n.textContent = clockOf(rec); }, 1000);

// 键盘弹出时 iOS 不改 100dvh，自己把看得见的高度写进去。矮了 120px 以上才算键盘（地址栏收放不算），缩放时不管
const vv = window.visualViewport;
function fitKeyboard() {
  const st = document.documentElement.style;
  if (vv.scale === 1 && innerHeight - vv.height > 120) {
    st.setProperty('--vvh', vv.height + 'px');
    st.setProperty('--vvt', vv.offsetTop + 'px');
    document.body.dataset.kb = '';
  } else {
    st.removeProperty('--vvh');
    st.removeProperty('--vvt');
    delete document.body.dataset.kb;
  }
}
vv?.addEventListener('resize', fitKeyboard);
vv?.addEventListener('scroll', fitKeyboard);
addEventListener('hashchange', route);
addEventListener('popstate', route);
DESK.addEventListener('change', () => { routeKey = ''; lastBoard = ''; closeSheet(false); route(); renderChat(); });

// 页面在前台才轮询：锁屏、切走时不耗电不耗流量
let poll = null;
const startPoll = () => { if (!poll) { refresh(); poll = setInterval(refresh, 4000); } };
const stopPoll = () => { clearInterval(poll); poll = null; };
document.addEventListener('visibilitychange', () => { if (document.hidden) stopPoll(); else { startPoll(); loadMessages(); } });
showDraft(NEW);
route();
startPoll();
