// agent 回复的 markdown：先解析成一棵普通对象树，再由调用方传进来的 h(tag, attrs, ...kids) 拼成节点。
// 树里只有固定的几种标签和 href/class/start 几个属性，文字一律是字符串（h 用 textContent 放进去），
// 所以回复里的 <script>、<img onerror> 只会是文字；链接只放行 http(s)。不碰 DOM，node 测试能直接导入。

const FENCE = /^ {0,3}(`{3,}|~{3,})\s*([^\s`]*)/;
const HEAD = /^ {0,3}(#{1,6})\s+(.*?)(?:\s+#+)?\s*$/;
const HR = /^ {0,3}([-*_])(?:\s*\1){2,}\s*$/;
const QUOTE = /^ {0,3}>\s?/;
const ITEM = /^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$/;
const TSEP = /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/;

export function safeHref(s) {
  try {
    const u = new URL(s);
    return u.protocol === 'http:' || u.protocol === 'https:' ? u.href : null;
  } catch { return null; }
}

const indentOf = (s) => s.match(/^\s*/)[0].replace(/\t/g, '    ').length;
const isTableStart = (lines, i) => lines[i].includes('|') && i + 1 < lines.length && TSEP.test(lines[i + 1]) && lines[i + 1].includes('-');
// 引用、列表每套一层就递归一层：回复里有人贴了几千个 > 也不能把栈撑爆。超过这么深的就当普通段落
const MAX_DEPTH = 12;
const startsBlock = (lines, i, deep = false) => FENCE.test(lines[i]) || HEAD.test(lines[i]) || HR.test(lines[i]) || (!deep && (QUOTE.test(lines[i]) || ITEM.test(lines[i]))) || isTableStart(lines, i);

function cells(row) {
  let s = row.trim();
  if (s.startsWith('|')) s = s.slice(1);
  if (s.endsWith('|') && !s.endsWith('\\|')) s = s.slice(0, -1);
  return s.split(/(?<!\\)\|/).map((c) => inline(c.trim().replace(/\\\|/g, '|')));
}

export function parseMd(text) {
  return blocks(String(text ?? '').replace(/\r\n?/g, '\n').split('\n'));
}

function blocks(lines, depth = 0) {
  const deep = depth >= MAX_DEPTH;
  const out = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) { i++; continue; }
    let m;
    if ((m = line.match(FENCE))) {
      const fence = m[1];
      const body = [];
      for (i++; i < lines.length && !lines[i].trim().startsWith(fence); i++) body.push(lines[i]);
      i++; // 收尾的 ```；没写收尾就吃到末尾
      out.push({ t: 'code', lang: m[2] || '', text: body.join('\n') });
    } else if ((m = line.match(HEAD))) {
      out.push({ t: 'h', level: Math.min(m[1].length, 3), kids: inline(m[2]) });
      i++;
    } else if (HR.test(line)) {
      out.push({ t: 'hr' });
      i++;
    } else if (isTableStart(lines, i)) {
      const head = cells(line);
      const rows = [];
      for (i += 2; i < lines.length && lines[i].includes('|') && lines[i].trim(); i++) rows.push(cells(lines[i]));
      out.push({ t: 'table', head, rows });
    } else if (!deep && QUOTE.test(line)) {
      const body = [];
      for (; i < lines.length && QUOTE.test(lines[i]); i++) body.push(lines[i].replace(QUOTE, ''));
      out.push({ t: 'quote', kids: blocks(body, depth + 1) });
    } else if (!deep && ITEM.test(line)) {
      i = list(lines, i, out, depth);
    } else {
      const body = [line];
      for (i++; i < lines.length && lines[i].trim() && !startsBlock(lines, i, deep); i++) body.push(lines[i]);
      out.push({ t: 'p', kids: inline(body.map((l) => l.trim()).join('\n')) });
    }
  }
  return out;
}

// 一个列表：同一缩进的项目是兄弟；缩进更深的行归上一项（子列表、代码块、续行）
function list(lines, i, out, depth) {
  const first = lines[i].match(ITEM);
  const base = indentOf(first[1]);
  const ordered = /\d/.test(first[2]);
  const node = { t: ordered ? 'ol' : 'ul', items: [] };
  if (ordered && parseInt(first[2], 10) !== 1) node.start = parseInt(first[2], 10);
  let cur = null;
  while (i < lines.length) {
    const line = lines[i];
    const m = line.match(ITEM);
    if (!line.trim()) {
      // 空行后接着同类项目算同一个列表；否则列表结束
      let j = i + 1;
      while (j < lines.length && !lines[j].trim()) j++;
      const n = j < lines.length && lines[j].match(ITEM);
      const deeper = j < lines.length && cur && indentOf(lines[j]) > base;
      if (!(n && indentOf(n[1]) === base && /\d/.test(n[2]) === ordered) && !deeper) break;
      if (cur && deeper) cur.sub.push('');
      i++;
      continue;
    }
    const ind = indentOf(line);
    if (m && ind <= base + 1) {
      if (/\d/.test(m[2]) !== ordered) break;
      cur = { text: [m[3]], sub: [] };
      node.items.push(cur);
    } else if (cur && ind > base + 1) {
      if (cur.sub.length || ITEM.test(line) || FENCE.test(line)) cur.sub.push(line.slice(Math.min(ind, base + 2)));
      else cur.text.push(line.trim());
    } else if (cur && !startsBlock(lines, i)) {
      cur.text.push(line.trim()); // 懒续行
    } else break;
    i++;
  }
  node.items = node.items.map((it) => ({ kids: inline(it.text.join('\n')), sub: blocks(it.sub, depth + 1) }));
  out.push(node);
  return i;
}

// 行内：`码`、[文字](链接)、**粗**、*斜*、裸 http(s) 链接、换行。每次调用自己 new 正则，递归时不共享 lastIndex。
// noLink：链接文字里不再套链接（<a> 不能嵌 <a>）。
export function inline(s, noLink = false) {
  const re = /(`+)([^\n]*?[^`\n])\1(?!`)|\[([^\]\n]+)\]\(\s*([^()\s]*(?:\([^()\s]*\)[^()\s]*)*)(?:\s+"[^"\n]*")?\s*\)|\*\*(?=\S)([^\n]*?\S)\*\*|(?<![\w*])\*(?=[^\s*])([^*\n]*?[^\s*])\*(?![\w*])|(https?:\/\/[^\s<>"'`]+)|\n/g;
  const out = [];
  let last = 0;
  let m;
  const text = (t) => { if (!t) return; if (typeof out[out.length - 1] === 'string') out[out.length - 1] += t; else out.push(t); };
  while ((m = re.exec(s))) {
    text(s.slice(last, m.index));
    if (m[1]) out.push({ t: 'code', text: m[2].replace(/^ (.*) $/, '$1') });
    else if (m[3] != null) {
      const href = safeHref(m[4]);
      if (href && !noLink) out.push({ t: 'a', href, kids: inline(m[3], true) });
      else out.push(...inline(m[3], true)); // 不放行的链接：只留文字
    } else if (m[5] != null) out.push({ t: 'b', kids: inline(m[5]) });
    else if (m[6] != null) out.push({ t: 'i', kids: inline(m[6]) });
    else if (m[7] != null) {
      // 句末的标点、全角符号不算链接的一部分
      const url = m[7].replace(/[.,;:!?)\]}'"]+$|[，。；：！？、）】」』].*$/u, '');
      const href = safeHref(url);
      if (href && !noLink) out.push({ t: 'a', href, kids: [url] }); else text(url);
      re.lastIndex = m.index + url.length;
    } else out.push({ t: 'br' });
    last = re.lastIndex;
  }
  text(s.slice(last));
  return out;
}

// 树 → 节点。h 由调用方给：页面里是 createElement + textContent 的 el()，测试里是拼对象的假 h。
const H_TAG = { 1: 'h3', 2: 'h4', 3: 'h5' };
export function render(tree, h) {
  const ins = (kids) => kids.map((k) => {
    if (typeof k === 'string') return k;
    if (k.t === 'br') return h('br', {});
    if (k.t === 'code') return h('code', {}, k.text);
    if (k.t === 'a') return h('a', { href: k.href, target: '_blank', rel: 'noopener noreferrer' }, ...ins(k.kids));
    return h(k.t === 'b' ? 'strong' : 'em', {}, ...ins(k.kids));
  });
  const blk = (b) => {
    switch (b.t) {
      case 'h': return h(H_TAG[b.level], {}, ...ins(b.kids));
      case 'p': return h('p', {}, ...ins(b.kids));
      case 'hr': return h('hr', {});
      case 'quote': return h('blockquote', {}, ...b.kids.map(blk));
      case 'code': return h('div', { class: 'pre' },
        h('header', {}, h('span', {}, b.lang || 'text'), h('button', { type: 'button', class: 'oc-copy', 'aria-label': '复制代码' }, '复制')),
        h('pre', {}, h('code', {}, b.text)));
      case 'table': return h('div', { class: 'tbl', tabindex: '0' }, h('table', {},
        h('thead', {}, h('tr', {}, ...b.head.map((c) => h('th', {}, ...ins(c))))),
        h('tbody', {}, ...b.rows.map((r) => h('tr', {}, ...b.head.map((_, j) => h('td', {}, ...ins(r[j] || []))))))));
      default: return h(b.t, b.start ? { start: String(b.start) } : {}, ...b.items.map((it) => h('li', {}, ...ins(it.kids), ...it.sub.map(blk))));
    }
  };
  return tree.map(blk);
}
