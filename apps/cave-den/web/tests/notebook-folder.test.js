import { test } from 'node:test';
import assert from 'node:assert/strict';
import { layout, zip, LiveFolder } from '../notebook-folder.js';

const idx = (pages = {}, shelves = {}) => ({ v: 1, shelves, pages, gone: {} });
const ent = (title, o = {}) => ({ key: 'k', write: 'w', title, shelf: null, tags: [], order: 0, at: 1, binned: null, ...o });
const pg = (title, text = '', tags = [], at = 1700000000000) => ({ v: 1, title, text, tags, at });

test('paths are safe and unique', () => {
  const titles = ['/etc/x', '..', 'a:b', '🙂 plan', 'Same', 'Same', 'x'.repeat(300), ''];
  const pages = {}; const texts = new Map();
  titles.forEach((t, i) => { pages['p' + i] = ent(t, { order: i }); texts.set('p' + i, pg(t)); });
  const out = layout(idx(pages), texts);
  const paths = [...out.keys()];
  assert.equal(paths.length, 8);
  assert.equal(new Set(paths).size, 8);
  for (const p of paths) {
    for (const seg of p.split('/')) {
      assert.ok(seg !== '' && seg !== '.' && seg !== '..', p);
      assert.ok(!/[\\:*?"<>|]/.test(seg), p);
      assert.ok(seg.replace(/\.md$/, '').length <= 120, p);
    }
    assert.ok(!p.includes('/'));
  }
  assert.ok(paths.includes('Same.md') && paths.includes('Same (2).md'));
  assert.ok(paths.includes('Untitled.md'));
  assert.deepEqual([...layout(idx(pages), texts).keys()], paths);
});

test('nested shelves are folders; front matter carries id, tags, updated', () => {
  const shelves = { s1: { name: 'Work', parent: null, order: 0, at: 1 }, s2: { name: 'Plans/2026', parent: 's1', order: 0, at: 1 } };
  const pages = {
    a: ent('One', { shelf: 's2' }), b: ent('Two', { tags: ['x'] }), c: ent('Gone', { binned: 5 }),
  };
  const texts = new Map([['a', pg('One', 'hello', ['a', 'b,c', 'q"r'], Date.UTC(2026, 10, 1))], ['b', pg('Two', 't')]]);
  const out = layout(idx(pages, shelves), texts);
  assert.deepEqual([...out.keys()].sort(), ['Two.md', 'Work/Plans_2026/One.md'].sort());
  assert.equal(out.get('Work/Plans_2026/One.md'), '---\nid: a\ntags: [a, "b,c", "q\\"r"]\nupdated: 2026-11-01T00:00:00.000Z\n---\n\nhello');
  assert.match(out.get('Two.md'), /^---\nid: b\ntags: \[\]\n/);
});

function unzip(u8) {
  const dv = new DataView(u8.buffer, u8.byteOffset, u8.byteLength);
  const out = new Map(); let o = 0;
  while (dv.getUint32(o, true) === 0x04034b50) {
    const size = dv.getUint32(o + 18, true), nl = dv.getUint16(o + 26, true), xl = dv.getUint16(o + 28, true);
    const name = new TextDecoder().decode(u8.slice(o + 30, o + 30 + nl));
    out.set(name, u8.slice(o + 30 + nl + xl, o + 30 + nl + xl + size));
    o += 30 + nl + xl + size;
  }
  assert.equal(dv.getUint32(o, true), 0x02014b50);
  assert.equal(dv.getUint32(u8.length - 22, true), 0x06054b50);
  assert.equal(dv.getUint16(u8.length - 12, true), out.size);
  return out;
}

test('zip: a reader sees the same files back', () => {
  const files = new Map([['a.md', 'héllo 🙂'], ['d/b.md', new Uint8Array([1, 2, 3])], ['empty.md', '']]);
  const back = unzip(zip(files));
  assert.deepEqual([...back.keys()], ['a.md', 'd/b.md', 'empty.md']);
  assert.equal(new TextDecoder().decode(back.get('a.md')), 'héllo 🙂');
  assert.deepEqual([...back.get('d/b.md')], [1, 2, 3]);
  const one = zip(new Map([['x', 'abc']]));
  assert.equal(new DataView(one.buffer).getUint32(14, true), 0x352441c2);
});

// An in-memory stand-in for FileSystemDirectoryHandle.
function dir() {
  const kids = new Map();
  const nf = () => Object.assign(new Error('nf'), { name: 'NotFoundError' });
  return {
    kids,
    async getDirectoryHandle(n, { create } = {}) { if (!kids.has(n)) { if (!create) throw nf(); kids.set(n, dir()); } return kids.get(n); },
    async getFileHandle(n, { create } = {}) {
      if (!kids.has(n)) { if (!create) throw nf(); kids.set(n, { bytes: new Uint8Array(0) }); }
      const f = kids.get(n);
      return {
        async getFile() { return { text: async () => new TextDecoder().decode(f.bytes), arrayBuffer: async () => f.bytes.slice().buffer }; },
        async createWritable() { let buf; return { async write(d) { buf = typeof d === 'string' ? new TextEncoder().encode(d) : d; }, async close() { f.bytes = buf; } }; },
      };
    },
    async removeEntry(n) { if (!kids.has(n)) throw nf(); kids.delete(n); },
  };
}
const kvOf = () => { const m = new Map(); return { get: async (k) => m.get(k), put: async (k, v) => { m.set(k, v); }, del: async (k) => { m.delete(k); } }; };

test('LiveFolder never removes a file someone changed', async () => {
  const kv = kvOf(); const root = dir();
  const lf = new LiveFolder(kv);
  assert.equal(await lf.state(), 'none');
  globalThis.showDirectoryPicker = async () => root;
  await lf.connect();
  assert.equal(await lf.state(), 'ok');
  await lf.write(new Map([['Plan.md', 'v1'], ['Work/Other.md', 'o1'], ['Stale.md', 's']]));
  assert.equal(root.kids.get('Work').kids.has('Other.md'), true);
  root.kids.get('Plan.md').bytes = new TextEncoder().encode('edited by hand');
  // unchanged file is not rewritten
  root.kids.get('Other.md')?.bytes;
  await lf.write(new Map([['Renamed.md', 'v1'], ['Work/Other.md', 'o1']]));
  assert.ok(root.kids.has('Renamed.md'));
  assert.ok(root.kids.has('Plan.md'), 'hand-edited file stays');
  assert.ok(!root.kids.has('Stale.md'), 'untouched old file goes');
  assert.ok(root.kids.get('Work') && !root.kids.has('Work/Other.md'));
  const w = await kv.get('nb:folder:written');
  assert.deepEqual(Object.keys(w).sort(), ['Renamed.md', 'Work/Other.md']);
  // permission states
  root.queryPermission = async () => 'prompt';
  root.requestPermission = async () => 'granted';
  assert.equal(await lf.state(), 'reconnect');
  assert.equal(await lf.resume(), true);
});
