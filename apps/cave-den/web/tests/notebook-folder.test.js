import { test } from 'node:test';
import assert from 'node:assert/strict';
import { layout, zip, LiveFolder, clean, unique } from '../notebook-folder.js';

const H = (c) => c.repeat(64);
const idx = (pages = {}, shelves = {}) => ({ v: 1, shelves, pages, gone: {} });
const ent = (title, o = {}) => ({ key: 'k', write: 'w', title, shelf: null, tags: [], order: 0, at: 1, binned: null, ...o });
const pg = (title, text = '', tags = [], at = 1700000000000) => ({ v: 1, title, text, tags, at });

test('paths are safe and unique', () => {
  const titles = ['/etc/x', '..', 'a:b', '🙂 plan', 'Same', 'Same', 'x'.repeat(300), ''];
  const pages = {}; const texts = new Map();
  titles.forEach((t, i) => { pages[H(String(i))] = ent(t, { order: i }); texts.set(H(String(i)), pg(t)); });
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
    [H('a')]: ent('One', { shelf: 's2' }), [H('b')]: ent('Two', { tags: ['x'] }), [H('c')]: ent('Gone', { binned: 5 }),
  };
  const texts = new Map([[H('a'), pg('One', 'hello', ['a', 'b,c', 'q"r', 'x\ny: z'], Date.UTC(2026, 10, 1))], [H('b'), pg('Two', 't')]]);
  const out = layout(idx(pages, shelves), texts);
  assert.deepEqual([...out.keys()].sort(), ['Two.md', 'Work/Plans_2026/One.md'].sort());
  assert.equal(out.get('Work/Plans_2026/One.md'), `---\nid: ${H('a')}\ntags: ["a", "b,c", "q\\"r", "x\\ny: z"]\nupdated: 2026-11-01T00:00:00.000Z\n---\n\nhello`);
  assert.match(out.get('Two.md'), /^---\nid: b{64}\ntags: \[\]\n/);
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

test('a shelf and a page never take the same name', () => {
  const shelves = { s1: { name: 'Notes.md', parent: null, order: 0, at: 1 } };
  const out = layout(idx({ [H('a')]: ent('Notes') }, shelves), new Map([[H('a'), pg('Notes')]]));
  assert.deepEqual([...out.keys()], ['Notes (2).md']);
  const inner = layout(idx({ [H('a')]: ent('x', { shelf: 's1' }) }, shelves), new Map([[H('a'), pg('x')]]));
  assert.deepEqual([...inner.keys()], ['Notes.md/x.md']);
});

test('a page id that is not 64 hex is refused', () => {
  assert.throws(() => layout(idx({ 'a\nb': ent('x') }), new Map()));
});

// An in-memory stand-in for FileSystemDirectoryHandle. With ci, names ignore case.
function dir(ci = false) {
  const kids = new Map();
  const k = (n) => (ci ? n.toLowerCase() : n);
  const nf = () => Object.assign(new Error('nf'), { name: 'NotFoundError' });
  return {
    kids,
    async getDirectoryHandle(n, { create } = {}) { if (!kids.has(k(n))) { if (!create) throw nf(); kids.set(k(n), dir(ci)); } return kids.get(k(n)); },
    async getFileHandle(n, { create } = {}) {
      if (!kids.has(k(n))) { if (!create) throw nf(); kids.set(k(n), { bytes: new Uint8Array(0) }); }
      const f = kids.get(k(n));
      if (!f.bytes) throw Object.assign(new Error('type'), { name: 'TypeMismatchError' });
      return {
        async getFile() { return { text: async () => new TextDecoder().decode(f.bytes), arrayBuffer: async () => f.bytes.slice().buffer }; },
        async createWritable() { let buf; return { async write(d) { buf = typeof d === 'string' ? new TextEncoder().encode(d) : d; }, async close() { f.bytes = buf; } }; },
      };
    },
    async removeEntry(n) { if (!kids.has(k(n))) throw nf(); kids.delete(k(n)); },
  };
}
const kvOf = () => { const m = new Map(); return { get: async (k) => m.get(k), put: async (k, v) => { m.set(k, v); }, del: async (k) => { m.delete(k); } }; };
const text = (d, n) => new TextDecoder().decode(d.kids.get(n).bytes);
async function connected(root) {
  const kv = kvOf(); const lf = new LiveFolder(kv);
  globalThis.showDirectoryPicker = async () => root;
  await lf.connect();
  return { kv, lf };
}

test('LiveFolder never removes a file someone changed', async () => {
  const root = dir();
  const kv = kvOf(); const lf = new LiveFolder(kv);
  assert.equal(await lf.state(), 'none');
  globalThis.showDirectoryPicker = async () => root;
  await lf.connect();
  assert.equal(await lf.state(), 'ok');
  await lf.write(new Map([['Plan.md', 'v1'], ['Work/Other.md', 'o1'], ['Stale.md', 's']]));
  assert.equal(text(root.kids.get('Work'), 'Other.md'), 'o1');
  root.kids.get('Plan.md').bytes = new TextEncoder().encode('edited by hand');
  await lf.write(new Map([['Renamed.md', 'v1'], ['Work/Other.md', 'o1']]));
  assert.equal(text(root, 'Renamed.md'), 'v1');
  assert.equal(text(root, 'Plan.md'), 'edited by hand', 'hand-edited file stays');
  assert.ok(!root.kids.has('Stale.md'), 'untouched old file goes');
  assert.equal(text(root.kids.get('Work'), 'Other.md'), 'o1', 'unchanged nested file stays');
  await lf.write(new Map([['Renamed.md', 'v1']]));
  assert.ok(!root.kids.get('Work').kids.has('Other.md'), 'nested file removed when untouched');
  assert.ok(root.kids.has('Work'), 'directories stay');
  assert.deepEqual(Object.keys(await kv.get('nb:folder:written')), ['Renamed.md']);
  root.queryPermission = async () => 'prompt';
  root.requestPermission = async () => 'granted';
  assert.equal(await lf.state(), 'reconnect');
  assert.equal(await lf.resume(), true);
});

test('LiveFolder keeps a hand edit beside the new version', async () => {
  const root = dir();
  const { lf } = await connected(root);
  await lf.write(new Map([['Plan.md', 'v1']]));
  root.kids.get('Plan.md').bytes = new TextEncoder().encode('mine');
  await lf.write(new Map([['Plan.md', 'v2']]));
  assert.equal(text(root, 'Plan.md'), 'v2');
  assert.equal(text(root, 'Plan (edited in folder).md'), 'mine');
  root.kids.get('Plan.md').bytes = new TextEncoder().encode('mine again');
  await lf.write(new Map([['Plan.md', 'v3']]));
  assert.equal(text(root, 'Plan (edited in folder).md'), 'mine');
  assert.equal(text(root, 'Plan (edited in folder 2).md'), 'mine again');
  assert.equal(text(root, 'Plan.md'), 'v3');
});

test('LiveFolder keeps a file that was there before connecting', async () => {
  const root = dir();
  const f = await root.getFileHandle('Plan.md', { create: true });
  const w = await f.createWritable(); await w.write('old'); await w.close();
  const { lf } = await connected(root);
  await lf.write(new Map([['Plan.md', 'new']]));
  assert.equal(text(root, 'Plan.md'), 'new');
  assert.equal(text(root, 'Plan (edited in folder).md'), 'old');
});

test('LiveFolder on a disk that ignores case keeps a renamed file', async () => {
  const root = dir(true);
  const { lf } = await connected(root);
  await lf.write(new Map([['Plan.md', 'v1']]));
  await lf.write(new Map([['plan.md', 'v1']]));
  assert.equal(text(root, 'plan.md'), 'v1');
  assert.equal(root.kids.size, 1);
  await lf.write(new Map([['plan.md', 'v2']]));
  assert.equal(root.kids.size, 1);
  assert.equal(text(root, 'plan.md'), 'v2');
});

test('a name a member chose becomes a safe folder name: dots, separators, control characters and reserved names', () => {
  assert.equal(clean('..', 'm-x'), 'm-x');
  assert.equal(clean(' . ', 'm-x'), 'm-x');
  assert.equal(clean('CON', 'm-x'), '_CON');
  assert.equal(clean('a/b\u0007c.', 'm-x'), 'a_b_c');
  const taken = new Set();
  assert.deepEqual([unique(taken, 'scout', ''), unique(taken, 'Scout', '')], ['scout', 'Scout (2)']);
});
