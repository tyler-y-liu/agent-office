// 办公室对话里 agent 回复的 markdown（public/office/md.js）。
// 为什么重要：回复是 agent 写的、可能夹着它读到的网页或文件内容——在登录门后面的页面上，
// 一段 <script> 或 javascript: 链接被当真就能拿登录 cookie 去指挥全权限的 Mac。
// 所以渲染只能产出固定的几种标签、文字只作文字、链接只放行 http(s)；排版本身（标题、列表、代码块、表格）
// 是长回复能不能读的前提。跑法：node --test test/office-md.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { parseMd, render, safeHref } from '../public/office/md.js';

// 假 h：拼成 {tag, attrs, kids}，字符串原样留着——等同页面上 textContent 放进去
const h = (tag, attrs, ...kids) => ({ tag, attrs, kids });
const md = (s) => render(parseMd(s), h);
const walk = (nodes, f) => { for (const n of nodes) if (typeof n !== 'string') { f(n); walk(n.kids, f); } };
const textOf = (n) => (typeof n === 'string' ? n : n.kids.map(textOf).join(''));
const find = (nodes, tag) => { const out = []; walk(nodes, (n) => { if (n.tag === tag) out.push(n); }); return out; };

const TAGS = new Set(['h3', 'h4', 'h5', 'p', 'br', 'strong', 'em', 'code', 'a', 'ul', 'ol', 'li', 'div', 'header', 'span', 'button', 'pre', 'table', 'thead', 'tbody', 'tr', 'th', 'td', 'blockquote', 'hr']);
const ATTRS = new Set(['href', 'target', 'rel', 'class', 'type', 'aria-label', 'start', 'tabindex']);
function assertSafe(nodes) {
  walk(nodes, (n) => {
    assert.ok(TAGS.has(n.tag), `不该出现的标签 ${n.tag}`);
    for (const k of Object.keys(n.attrs)) assert.ok(ATTRS.has(k), `不该出现的属性 ${k}`);
    if (n.tag === 'a') { assert.match(n.attrs.href, /^https?:\/\//); assert.equal(n.attrs.rel, 'noopener noreferrer'); }
  });
}

test('夹在回复里的 HTML 只是文字：<script>、<img onerror> 原样显示，不会变成标签', () => {
  const src = '看这个 <script>alert(1)</script>\n\n<img src=x onerror="alert(2)">\n\n- <b>粗</b>\n\n| a |\n|---|\n| <svg onload=x> |';
  const out = md(src);
  assertSafe(out);
  const all = out.map(textOf).join('\n');
  assert.ok(all.includes('<script>alert(1)</script>'));
  assert.ok(all.includes('<img src=x onerror="alert(2)">'));
  assert.ok(all.includes('<svg onload=x>'));
});

test('链接只放行 http(s)，并且新窗口打开、不带 opener；别的协议只留文字', () => {
  const out = md('[好](https://example.com/a?b=1) [坏](javascript:alert(1)) [数据](data:text/html,x) [相对](/admin) 裸链 https://example.org/x。');
  assertSafe(out);
  const links = find(out, 'a');
  assert.deepEqual(links.map((a) => a.attrs.href), ['https://example.com/a?b=1', 'https://example.org/x']);
  assert.equal(links[0].attrs.target, '_blank');
  const text = textOf(out[0]);
  assert.ok(text.includes('坏') && text.includes('数据') && text.includes('相对'), '不放行的链接文字还在');
  assert.equal(links[1].kids[0], 'https://example.org/x', '句末的全角句号不算进链接');
  assert.equal(safeHref('JaVaScRiPt:alert(1)'), null);
  assert.equal(safeHref('  javascript:alert(1)'), null);
});

test('链接文字里的网址不再套一层链接（<a> 不能嵌 <a>）', () => {
  const out = md('[https://a.com](https://b.com)');
  assert.equal(find(out, 'a').length, 1);
});

test('标题、粗体、斜体、行内码按 markdown 排出来', () => {
  const out = md('# 做好了\n## 改动\n### 细节\n**粗** 和 *斜* 和 `checkout.js`');
  assert.deepEqual(out.slice(0, 3).map((n) => [n.tag, textOf(n)]), [['h3', '做好了'], ['h4', '改动'], ['h5', '细节']]);
  const p = out[3];
  assert.equal(find([p], 'strong')[0].kids[0], '粗');
  assert.equal(find([p], 'em')[0].kids[0], '斜');
  assert.equal(find([p], 'code')[0].kids[0], 'checkout.js');
});

test('行内码里的星号、尖括号不再解析', () => {
  const out = md('`a **b** <i>`');
  assert.deepEqual(find(out, 'code').map(textOf), ['a **b** <i>']);
  assert.equal(find(out, 'strong').length, 0);
});

test('有序、无序列表，能嵌一层子列表，有序列表保留起始号', () => {
  const out = md('- 一\n- 二\n  - 二点一\n  - 二点二\n- 三\n\n3. 第三步\n4. 第四步');
  const [ul, ol] = out;
  assert.equal(ul.tag, 'ul');
  assert.deepEqual(ul.kids.map((li) => textOf(li.kids[0])), ['一', '二', '三']);
  const sub = find([ul.kids[1]], 'ul')[0];
  assert.deepEqual(sub.kids.map(textOf), ['二点一', '二点二']);
  assert.equal(ol.tag, 'ol');
  assert.equal(ol.attrs.start, '3');
  assert.equal(ol.kids.length, 2);
});

test('代码块保留原文（含 HTML 和缩进）、带语言名和复制按钮，不解析里面的 markdown', () => {
  const out = md('看：\n```js\nif (a < b) {\n  **x** = "<b>";\n}\n```\n后面');
  const pre = out[1];
  assert.equal(pre.attrs.class, 'pre');
  assert.equal(textOf(find([pre], 'span')[0]), 'js');
  assert.equal(find([pre], 'button')[0].attrs.class, 'oc-copy');
  assert.equal(textOf(find([pre], 'pre')[0]), 'if (a < b) {\n  **x** = "<b>";\n}');
  assert.equal(textOf(out[2]), '后面');
});

test('没写收尾 ``` 的代码块吃到末尾，不丢内容', () => {
  const out = md('```\nline1\nline2');
  assert.equal(textOf(find(out, 'pre')[0]), 'line1\nline2');
});

test('表格：表头、行，单元格里能有行内格式；外面包一层可横向滚动的 .tbl', () => {
  const out = md('| 测试 | 结果 |\n|---|:---:|\n| `checkout.spec` | **12 过** |\n| coupon | 5 过 |');
  assert.equal(out.length, 1);
  assert.equal(out[0].attrs.class, 'tbl');
  assert.deepEqual(find(out, 'th').map(textOf), ['测试', '结果']);
  assert.deepEqual(find(out, 'td').map(textOf), ['checkout.spec', '12 过', 'coupon', '5 过']);
  assert.equal(find(out, 'strong').length, 1);
});

test('引用、分隔线；段落里的单个换行保留成换行', () => {
  const out = md('> 引用一句\n\n---\n\n第一行\n第二行');
  assert.deepEqual(out.map((n) => n.tag), ['blockquote', 'hr', 'p']);
  assert.equal(find([out[2]], 'br').length, 1);
});

test('空文本、只有空行不出错', () => {
  assert.deepEqual(md(''), []);
  assert.deepEqual(md('\n\n  \n'), []);
  assert.deepEqual(md(null), []);
});

// 回复里可能贴了几千层 > 或缩进列表（日志、生成的东西）：递归没上限会把整页的渲染栈撑爆，对话整段打不开
test('几千层引用、几千层列表不抛异常，超过上限的部分当普通文字', () => {
  const q = md('>'.repeat(5000) + ' 深处');
  assertSafe(q);
  assert.ok(q.map(textOf).join('').includes('深处'));
  let deep = '';
  for (let i = 0; i < 3000; i++) deep += '  '.repeat(i) + '- 第' + i + '层\n';
  const l = md(deep);
  assertSafe(l);
  const all = l.map(textOf).join('');
  assert.ok(all.includes('第0层') && all.includes('第2999层'), '深处的内容还在，只是不再缩进');
  assert.ok(find(l, 'ul').length <= 13, '嵌套层数有上限');
});
