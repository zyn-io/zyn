import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { test } from 'node:test';
import { Notebook } from '../notebook.js';
import { newKey, indexOf, open, recoveryCode } from '../notebook-core.js';

const DAY = 86_400_000;
const unb64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const sha = (s) => createHash('sha256').update(s).digest('hex');
const text = (u8) => new TextDecoder().decode(u8);

// A store as an agent keeps one: JSON in, JSON out (no bytes, no shared objects).
function memKv() {
  const m = new Map();
  const copy = (v) => (v === undefined ? undefined : JSON.parse(JSON.stringify(v)));
  return { m, get: async (k) => copy(m.get(k)), put: async (k, v) => { m.set(k, copy(v)); }, del: async (k) => { m.delete(k); }, wipe: async () => m.clear() };
}

// The den's /notes routes, in memory. mode: 'ok', 'full' (507), 'quota' (429), 'offline' (fetch throws).
function fakeDen() {
  const den = { items: new Map(), mode: 'ok', posts: [], indexConflicts: false, delay: 0 };
  const json = (status, body) => new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });
  den.fetch = async (url, init = {}) => {
    if (den.mode === 'offline') throw new TypeError('fetch failed');
    if (den.delay) await new Promise((r) => setTimeout(r, den.delay));
    const h = new Headers(init.headers);
    assert.equal(init.credentials, 'omit');
    if (h.get('authorization') !== 'Bearer S') return json(401, { error: 'no session' });
    const u = new URL(url);
    const method = init.method || 'GET';
    let m;
    if (method === 'POST' && u.pathname === '/notes/versions') {
      const { ids } = JSON.parse(init.body);
      assert.ok(ids.length <= 500);
      const versions = {};
      for (const id of ids) if (den.items.has(id)) versions[id] = den.items.get(id).versions.length;
      return json(200, { versions });
    }
    if (method === 'POST' && (m = u.pathname.match(/^\/notes\/([0-9a-f]{64})\/delete$/))) {
      const it = den.items.get(m[1]);
      if (it && it.hash !== sha(JSON.parse(init.body).write)) return json(403, { error: 'no' });
      den.items.delete(m[1]);
      return new Response(null, { status: 204 });
    }
    if (method === 'POST' && (m = u.pathname.match(/^\/notes\/([0-9a-f]{64})$/))) {
      const id = m[1];
      den.posts.push(id);
      if (den.mode === 'full') return json(507, { error: 'the den is full for now; try again later' });
      if (den.mode === 'quota') return json(429, { error: 'this device has written enough to the notebook today' });
      const bytes = new Uint8Array(await new Response(init.body).arrayBuffer());
      const base = Number(h.get('x-note-base'));
      const it = den.items.get(id);
      if (!it) {
        if (base !== 0) return json(409, { version: 0 });
        den.items.set(id, { hash: sha(h.get('x-note-write')), versions: [{ bytes, at: new Date().toISOString() }] });
        return json(200, { version: 1 });
      }
      if (it.hash !== sha(h.get('x-note-write'))) return json(403, { error: 'no' });
      if (base !== it.versions.length || den.indexConflicts === id) return json(409, { version: it.versions.length });
      it.versions.push({ bytes, at: new Date().toISOString() });
      return json(200, { version: it.versions.length });
    }
    if (method === 'GET' && (m = u.pathname.match(/^\/notes\/([0-9a-f]{64})\/versions$/))) {
      const it = den.items.get(m[1]);
      if (!it) return json(404, { error: 'no such page' });
      return json(200, { versions: it.versions.map((v, i) => ({ version: i + 1, size: v.bytes.length, at: v.at })).reverse() });
    }
    if (method === 'GET' && (m = u.pathname.match(/^\/notes\/([0-9a-f]{64})$/))) {
      const it = den.items.get(m[1]);
      const n = u.searchParams.has('v') ? Number(u.searchParams.get('v')) : it?.versions.length;
      const v = it?.versions[n - 1];
      if (!v) return json(404, { error: 'no such page' });
      return new Response(v.bytes, { status: 200, headers: { 'content-type': 'application/octet-stream', 'x-note-version': String(n), 'x-note-at': v.at } });
    }
    return json(404, { error: 'no route' });
  };
  den.latest = (id) => den.items.get(id).versions.at(-1).bytes;
  return den;
}

function device(den) {
  const kv = memKv();
  const events = [];
  const client = { kv, base: 'https://den.test', sessionToken: { session: 'S' }, on: (e, d) => events.push([e, d]) };
  const nb = new Notebook(client, { fetch: den.fetch, flushMs: 0 });
  return { kv, events, client, nb, saw: (what) => events.some(([e, d]) => e === 'notebook' && d.what === what) };
}

const keyOf = async (d) => unb64(await d.kv.get('nb:key'));

// What the den holds for a page, opened with the key the index gives it.
async function denPage(den, nb, id) {
  return open(unb64(nb.index.pages[id].key), id, den.latest(id));
}

async function denIndex(den, nbKey) {
  const ix = await indexOf(nbKey);
  return open(ix.key, ix.id, den.latest(ix.id));
}

test('a page is kept on the device before the den hears of it', async () => {
  const den = fakeDen();
  const a = device(den);
  assert.equal(await a.nb.load(), false);
  const id = await a.nb.newPage({ title: 'Plans', text: 'first' });
  await a.nb.edit(id, { text: 'second line' });
  assert.equal((await a.kv.get(`nb:page:${id}`)).text, 'second line');
  assert.ok((await a.kv.get('nb:outbox')).includes(id));
  assert.equal(typeof (await a.kv.get('nb:key')), 'string', 'the key is kept as base64');
  assert.equal(den.items.size, 0, 'nothing reached the den yet');
  assert.ok(a.nb.unsent() > 0);
  // A reload finds it all.
  const again = new Notebook(a.client, { fetch: den.fetch, flushMs: 0 });
  assert.equal(await again.load(), true);
  assert.equal((await again.read(id)).text, 'second line');
  assert.equal(again.unsent(), a.nb.unsent());
});

test('a change goes up on its own after flushMs', async () => {
  const den = fakeDen();
  const a = device(den);
  a.nb.flushMs = 20;
  const id = await a.nb.newPage({ title: 'Soon', text: 'x' });
  await new Promise((r) => setTimeout(r, 150));
  assert.equal((await denPage(den, a.nb, id)).text, 'x');
  assert.equal(a.nb.unsent(), 0);
});

test('flush sends the page and the index; a second device with the key reads both', async () => {
  const den = fakeDen();
  const a = device(den);
  const shelf = await a.nb.newShelf('Work');
  const id = await a.nb.newPage({ title: 'Plans', text: 'ship the notebook', shelf, tags: ['q4'] });
  await a.nb.flush();
  assert.equal(a.nb.unsent(), 0);
  assert.equal(den.items.size, 2, 'the page and the index');
  for (const it of den.items.values()) {
    const s = text(it.versions[0].bytes);
    for (const word of ['Plans', 'ship the notebook', 'Work', 'q4']) assert.ok(!s.includes(word), `the den cannot read ${word}`);
  }
  assert.equal((await denPage(den, a.nb, id)).text, 'ship the notebook');
  assert.equal((await denIndex(den, await keyOf(a))).pages[id].title, 'Plans');

  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  assert.equal(b.nb.shelves()[0].name, 'Work');
  assert.deepEqual(b.nb.pages({ shelf }).map((p) => p.title), ['Plans']);
  assert.equal((await b.nb.read(id)).text, 'ship the notebook');
  assert.equal((await b.kv.get(`nb:page:${id}`)).text, 'ship the notebook', 'kept on the second device too');
  assert.equal(b.nb.unsent(), 0, 'taking a notebook as it is sends nothing');
});

test('unsent changes survive a failing den', async () => {
  const den = fakeDen();
  const a = device(den);
  const id = await a.nb.newPage({ title: 'Diary', text: 'one' });
  den.mode = 'full';
  await a.nb.flush();
  assert.ok(a.saw('full'));
  assert.ok(a.nb.unsent() > 0);
  den.mode = 'quota';
  await a.nb.edit(id, { text: 'two' });
  await a.nb.flush();
  assert.ok(a.saw('quota'));
  den.mode = 'offline';
  await a.nb.edit(id, { text: 'three' });
  await a.nb.flush();
  assert.ok(a.saw('unsent'));
  assert.ok(a.nb.unsent() > 0);
  assert.equal((await a.kv.get(`nb:page:${id}`)).text, 'three');
  assert.equal(den.items.size, 0);

  // The page is reloaded, the den is back: the next sync sends it all.
  den.mode = 'ok';
  const again = new Notebook(a.client, { fetch: den.fetch, flushMs: 0 });
  assert.equal(await again.load(), true);
  await again.sync();
  assert.equal(again.unsent(), 0);
  assert.deepEqual(await a.kv.get('nb:outbox'), []);
  assert.equal((await denPage(den, again, id)).text, 'three');
  assert.ok((await denIndex(den, await keyOf(a))).pages[id]);
});

test('a conflict keeps both texts', async () => {
  const den = fakeDen();
  const a = device(den);
  const shelf = await a.nb.newShelf('Work');
  const p = await a.nb.newPage({ title: 'Plans', text: 'base', shelf, tags: ['q4'] });
  await a.nb.flush();
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  assert.equal((await b.nb.read(p)).text, 'base');

  await a.nb.edit(p, { text: 'from A' });
  await b.nb.edit(p, { text: 'from B' });
  await a.nb.flush();
  await b.nb.flush();

  assert.ok(b.saw('conflict'));
  assert.equal((await denPage(den, a.nb, p)).text, 'from A', 'the den keeps the first writer');
  assert.equal((await b.nb.read(p)).text, 'from A', 'B now shows the den\'s text');
  const copy = b.nb.pages().find((x) => x.title === 'Plans (copy from this device)');
  assert.ok(copy, 'B\'s text is a new page');
  assert.equal(copy.shelf, shelf);
  assert.deepEqual(copy.tags, ['q4']);
  assert.equal((await b.nb.read(copy.id)).text, 'from B');
  assert.equal((await b.kv.get(`nb:page:${copy.id}`)).text, 'from B');
  assert.equal((await denPage(den, b.nb, copy.id)).text, 'from B');
  assert.equal(b.nb.unsent(), 0);

  await a.nb.sync();
  assert.equal((await a.nb.read(copy.id)).text, 'from B', 'A sees the copy');
  assert.equal((await a.nb.read(p)).text, 'from A');
});

test('a write the den kept but whose answer was lost is no conflict', async () => {
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Plans', text: 'one' });
  await a.nb.flush();
  await a.nb.edit(p, { text: 'two' });
  await a.nb.flush();
  // As if the den's answer to the last write never came back.
  a.nb.ver[p] = 1;
  a.nb.outbox.add(p);
  await a.nb.flush();
  assert.ok(!a.saw('conflict'));
  assert.equal(a.nb.pages().length, 1);
  assert.equal(a.nb.unsent(), 0);
});

test('two devices changing the index at once merge, nothing lost', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.create();
  await a.nb.flush();
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  const ixId = (await indexOf(await keyOf(a))).id;
  assert.equal(den.items.get(ixId).versions.length, 1);

  const s = await a.nb.newShelf('s');
  const q = await b.nb.newPage({ title: 'q', text: 'words' });
  await a.nb.flush();
  await b.nb.flush();
  await a.nb.sync();

  for (const d of [a, b]) {
    assert.ok(d.nb.index.shelves[s], 'shelf s is there');
    assert.ok(d.nb.index.pages[q], 'page q is there');
  }
  const onDen = await denIndex(den, await keyOf(a));
  assert.ok(onDen.shelves[s] && onDen.pages[q]);
  assert.equal((await a.nb.read(q)).text, 'words');
});

test('an index that keeps conflicting is tried at most 5 times and kept', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.create();
  await a.nb.flush();
  const ixId = (await indexOf(await keyOf(a))).id;
  den.indexConflicts = ixId;
  den.posts.length = 0;
  await a.nb.newShelf('s');
  await a.nb.flush();
  assert.ok(den.posts.filter((x) => x === ixId).length <= 5);
  assert.ok(a.saw('unsent'));
  assert.ok((await a.kv.get('nb:outbox')).includes(ixId));
  den.indexConflicts = false;
  await a.nb.flush();
  assert.equal(a.nb.unsent(), 0);
});

test('flushes run one at a time, and words typed during one are not lost', async () => {
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Plans', text: 'one' });
  await Promise.all([a.nb.flush(), a.nb.flush(), a.nb.flush()]);
  assert.equal(den.posts.filter((x) => x === p).length, 1, 'the page went up once');

  den.delay = 20;
  await a.nb.edit(p, { text: 'two' });
  const sending = a.nb.flush();
  await new Promise((r) => setTimeout(r, 5));
  await a.nb.edit(p, { text: 'three' });
  await sending;
  assert.ok(a.nb.unsent() > 0, 'the newer words wait for the next flush');
  await a.nb.flush();
  assert.equal((await denPage(den, a.nb, p)).text, 'three');
  assert.equal(a.nb.unsent(), 0);
  assert.ok(!a.saw('conflict'));
});

test('bin, restore, and purge after 30 days', async () => {
  const den = fakeDen();
  const a = device(den);
  const shelf = await a.nb.newShelf('Work');
  const p = await a.nb.newPage({ title: 'Old', text: 'gone soon', shelf });
  const keep = await a.nb.newPage({ title: 'Keep', text: 'stays' });
  await a.nb.flush();

  await a.nb.bin(p);
  assert.deepEqual(a.nb.pages().map((x) => x.id), [keep]);
  assert.deepEqual(a.nb.pages({ binned: true }).map((x) => x.id), [p]);
  await a.nb.restore(p);
  assert.deepEqual(a.nb.pages({ shelf }).map((x) => x.id), [p], 'back on its shelf');
  assert.equal(a.nb.pages({ binned: true }).length, 0);

  await a.nb.bin(p);
  await a.nb.flush();
  await a.nb.purge(Date.now() + 29 * DAY);
  assert.ok(den.items.has(p), 'not yet: 29 days');
  assert.ok(a.nb.index.pages[p]);
  await a.nb.purge(Date.now() + 31 * DAY);
  assert.ok(!den.items.has(p), 'deleted on the den');
  assert.ok(den.items.has(keep));
  assert.ok(!a.nb.index.pages[p]);
  assert.ok(a.nb.index.gone[p]);
  assert.equal(await a.kv.get(`nb:page:${p}`), undefined);
  await a.nb.flush();
  const onDen = await denIndex(den, await keyOf(a));
  assert.ok(!onDen.pages[p] && onDen.gone[p] && onDen.pages[keep]);

  // Another device drops its copy when it next syncs.
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  assert.ok(!b.nb.index.pages[p]);
});

test('versions: restoring version 1 writes it as the newest', async () => {
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Plans', text: 'v1' });
  await a.nb.flush();
  await a.nb.edit(p, { text: 'v2' });
  await a.nb.flush();
  const vs = await a.nb.versions(p);
  assert.deepEqual(vs.map((v) => v.version), [2, 1]);
  assert.equal((await a.nb.readVersion(p, 1)).text, 'v1');
  await a.nb.restoreVersion(p, 1);
  assert.equal((await a.nb.read(p)).text, 'v1');
  await a.nb.flush();
  assert.equal((await a.nb.versions(p)).length, 3);
  assert.equal((await denPage(den, a.nb, p)).text, 'v1');
  assert.equal((await a.nb.readVersion(p, 2)).text, 'v2', 'the version it replaced is kept');
});

test('recover never makes a new notebook', async () => {
  const den = fakeDen();
  const c = device(den);
  await assert.rejects(c.nb.recover(await recoveryCode(newKey())), { message: 'No notebook on this den opens with that key.' });
  await assert.rejects(c.nb.recover('ABCDE-FGHJK'), { message: 'That recovery key is not right: check each group.' });
  assert.equal(await c.nb.load(), false);
  assert.equal(await c.kv.get('nb:key'), undefined);
  assert.equal(den.items.size, 0, 'nothing was written to the den');
  assert.equal(c.nb.unsent(), 0);

  // The right code, typed carelessly, opens the notebook.
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Plans', text: 'kept' });
  await a.nb.flush();
  const code = (await recoveryCode(await keyOf(a))).toLowerCase().replace(/-/g, ' ').replace(/0/g, 'o');
  await c.nb.recover(code);
  assert.equal(await c.nb.load(), true);
  assert.equal((await c.nb.read(p)).text, 'kept');
});

test('adopt moves this device\'s pages into the received notebook', async () => {
  const den = fakeDen();
  const a = device(den);
  const pa = await a.nb.newPage({ title: 'From A', text: 'a words' });
  await a.nb.flush();
  const b = device(den);
  const shelf = await b.nb.newShelf('Mine');
  const pb = await b.nb.newPage({ title: 'From B', text: 'b words', shelf });
  await b.nb.flush();
  const oldIx = (await indexOf(await keyOf(b))).id;

  await b.nb.adopt(await keyOf(a));
  assert.deepEqual(await keyOf(b), await keyOf(a));
  assert.ok(b.nb.index.pages[pa] && b.nb.index.pages[pb] && b.nb.index.shelves[shelf]);
  await b.nb.flush();
  assert.ok(!den.items.has(oldIx), 'the old index is gone from the den once the new one holds its pages');

  await a.nb.sync();
  assert.equal((await a.nb.read(pb)).text, 'b words');
  assert.equal(a.nb.index.shelves[shelf].name, 'Mine');
  assert.equal((await b.nb.read(pa)).text, 'a words');
  assert.equal((await b.nb.read(pb)).text, 'b words');
});

test('search finds words in titles, text and tags, case-insensitively', async () => {
  const den = fakeDen();
  const a = device(den);
  const p1 = await a.nb.newPage({ title: 'Garden Plans', text: 'Plant tomatoes in May.' });
  const p2 = await a.nb.newPage({ title: 'Work', text: 'Quarterly review notes', tags: ['Budget'] });
  const p3 = await a.nb.newPage({ title: 'Binned', text: 'tomatoes again' });
  await a.nb.bin(p3);
  assert.deepEqual(a.nb.search('garden').map((r) => r.id), [p1]);
  assert.deepEqual(a.nb.search('TOMATOES').map((r) => r.id), [p1]);
  assert.deepEqual(a.nb.search('budget').map((r) => r.id), [p2]);
  assert.deepEqual(a.nb.search('review quarterly').map((r) => r.id), [p2]);
  assert.match(a.nb.search('tomatoes')[0].snippet, /tomatoes/i);
  assert.equal(a.nb.search('tomatoes')[0].title, 'Garden Plans');
  assert.deepEqual(a.nb.search('nowhere'), []);
  assert.deepEqual(a.nb.search('  '), []);
});

test('shelves nest, move, and give their things to their parent when removed', async () => {
  const den = fakeDen();
  const a = device(den);
  const top = await a.nb.newShelf('Top');
  const mid = await a.nb.newShelf('Mid', top);
  const low = await a.nb.newShelf('Low', mid);
  const p = await a.nb.newPage({ title: 'In mid', shelf: mid });
  await a.nb.renameShelf(mid, 'Middle');
  assert.equal(a.nb.index.shelves[mid].name, 'Middle');
  await assert.rejects(a.nb.moveShelf(top, low, 0));
  await a.nb.removeShelf(mid);
  assert.equal(a.nb.index.shelves[low].parent, top);
  assert.equal(a.nb.index.pages[p].shelf, top);
  assert.ok(!a.nb.index.shelves[mid]);
  await a.nb.move(p, null, 0);
  assert.equal(a.nb.index.pages[p].shelf, null);
  await a.nb.edit(p, { tags: ['b', 'a'] });
  assert.deepEqual(a.nb.tags(), ['a', 'b']);
  assert.deepEqual(a.nb.pages({ tag: 'a' }).map((x) => x.id), [p]);
});

test('deleteAll removes every item on the den', async () => {
  const den = fakeDen();
  const a = device(den);
  const s = await a.nb.newShelf('Work');
  await a.nb.newPage({ title: 'One', text: '1', shelf: s });
  const two = await a.nb.newPage({ title: 'Two', text: '2' });
  await a.nb.bin(two);
  await a.nb.flush();
  assert.equal(den.items.size, 3);
  await a.nb.deleteAll();
  assert.equal(den.items.size, 0);
  assert.equal(a.nb.unsent(), 0);
});
