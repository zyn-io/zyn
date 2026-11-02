import { test } from 'node:test';
import assert from 'node:assert/strict';
import { parse, toggleCheck } from '../notebook-md.js';

test('headings, lists, checklists, quotes, code, tables, rules', () => {
  const b = parse('# A\n\n- [ ] one\n- [x] two\n\n> q\n\n```js\nx<1\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n---');
  assert.deepEqual(b.map((x) => x.t), ['h', 'list', 'quote', 'code', 'table', 'hr']);
  assert.deepEqual(b[1].items.map((i) => i.check), [false, true]);
  assert.equal(b[3].text, 'x<1');
  assert.equal(b[3].lang, 'js');
  assert.deepEqual(b[4].head, [['a'], ['b']]);
  assert.deepEqual(b[4].rows, [[['1'], ['2']]]);
});

test('links: only http, https and mailto become links; [[Title]] links a page', () => {
  const [p] = parse('[a](javascript:alert(1)) [b](https://x.y) [[Plans]]');
  assert.equal(p.kids.filter((k) => k.t === 'a').length, 1);
  assert.equal(p.kids.find((k) => k.t === 'a').href, 'https://x.y');
  assert.deepEqual(p.kids.find((k) => k.t === 'page'), { t: 'page', title: 'Plans' });
});

test('raw HTML stays text', () => {
  assert.deepEqual(parse('<img src=x onerror=1>'), [{ t: 'p', kids: ['<img src=x onerror=1>'] }]);
});

test('inline bold, italic, code', () => {
  const [p] = parse('**b** *i* _j_ `c *x*`');
  assert.deepEqual(p.kids.filter((k) => typeof k !== 'string').map((k) => k.t), ['b', 'i', 'i', 'code']);
  assert.equal(p.kids.at(-1).text, 'c *x*');
});

test('ordered and bullet lists, quotes hold blocks, headings have levels', () => {
  const b = parse('1. a\n2. b\n\n* c\n\n> # Q\n> text\n\n### H');
  assert.equal(b[0].ordered, true);
  assert.equal(b[0].items.length, 2);
  assert.equal(b[1].ordered, false);
  assert.deepEqual(b[2].blocks.map((x) => x.t), ['h', 'p']);
  assert.equal(b[3].level, 3);
});

test('toggleCheck flips the n-th box only', () => {
  assert.equal(toggleCheck('- [ ] a\n- [ ] b', 1), '- [ ] a\n- [x] b');
  assert.equal(toggleCheck('- [x] a\n* [X] b', 1), '- [x] a\n* [ ] b');
  assert.equal(toggleCheck('- [x] a', 0), '- [ ] a');
});

test('toggleCheck ignores boxes inside fenced code', () => {
  const t = '```\n- [ ] no\n```\n- [ ] yes';
  assert.equal(toggleCheck(t, 0), '```\n- [ ] no\n```\n- [x] yes');
});

test('checkbox order from parse matches toggleCheck order', () => {
  const t = '- [ ] a\n\ntext\n\n- [x] b\n- [ ] c';
  const boxes = parse(t).filter((x) => x.t === 'list').flatMap((l) => l.items).filter((i) => i.check !== null);
  assert.equal(boxes.length, 3);
  assert.equal(toggleCheck(t, 2), '- [ ] a\n\ntext\n\n- [x] b\n- [x] c');
});
