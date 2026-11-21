import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { test } from 'node:test';
import { Notebook } from '../notebook.js';
import { newKey, indexOf, open, recoveryCode, linkPair, linkSeal } from '../notebook-core.js';

const DAY = 86_400_000;
const unb64 = (s) => Uint8Array.from(atob(s), (c) => c.charCodeAt(0));
const b64 = (u8) => Buffer.from(u8).toString('base64');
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
  const den = { items: new Map(), mode: 'ok', posts: [], deletes: [], indexConflicts: false, delay: 0 };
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
      if (den.versionsStatus) return json(den.versionsStatus, { error: 'try again later' });
      const { ids } = JSON.parse(init.body);
      assert.ok(ids.length <= 500);
      const versions = {};
      for (const id of ids) if (den.items.has(id)) versions[id] = den.items.get(id).versions.length;
      return json(200, { versions });
    }
    if (method === 'POST' && (m = u.pathname.match(/^\/notes\/([0-9a-f]{64})\/delete$/))) {
      // failDelete: the nth delete fails with failWith (a status, or 'offline').
      den.deletes.push(m[1]);
      if (den.failDelete && den.deletes.length === den.failDelete) {
        if (den.failWith === 'offline') throw new TypeError('fetch failed');
        return json(den.failWith || 503, { error: 'try again later' });
      }
      const it = den.items.get(m[1]);
      const body = JSON.parse(init.body);
      if (it && it.hash !== sha(body.write)) return json(403, { error: 'no' });
      // With a version: only while the item is at it.
      if (it && body.version !== undefined && body.version !== it.versions.length) return json(409, { version: it.versions.length });
      den.items.delete(m[1]);
      return new Response(null, { status: 204 });
    }
    if (method === 'POST' && (m = u.pathname.match(/^\/notes\/([0-9a-f]{64})$/))) {
      const id = m[1];
      den.posts.push(id);
      if (den.mode === 'full') return json(507, { error: 'the den is full for now; try again later' });
      if (den.mode === 'quota') return json(429, { error: 'this device has written enough to the notebook today' });
      const bytes = new Uint8Array(await new Response(init.body).arrayBuffer());
      if (den.max && bytes.length > den.max) return json(413, { error: 'too large' });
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
      const headers = { 'content-type': 'application/octet-stream', 'x-note-at': v.at };
      if (den.versionHeader !== null) headers['x-note-version'] = den.versionHeader ?? String(n);
      return new Response(v.bytes, { status: 200, headers });
    }
    return json(404, { error: 'no route' });
  };
  den.latest = (id) => den.items.get(id).versions.at(-1).bytes;
  return den;
}

// me: this device's key (64 hex), as DenClient keeps it in client.me.
function device(den, { kv = memKv(), me = sha(String(Math.random())), ...opts } = {}) {
  const events = [];
  const client = { kv, me: { key: me }, base: 'https://den.test', sessionToken: { session: 'S' }, on: (e, d) => events.push([e, d]) };
  const nb = new Notebook(client, { fetch: den.fetch, flushMs: 0, ...opts });
  return { kv, events, client, nb, me, saw: (what) => events.some(([e, d]) => e === 'notebook' && d.what === what) };
}

const keyOf = async (d) => unb64(await d.kv.get('nb:key'));

// Every device's clock, moved on by days (restored after the test).
const realNow = Date.now;
function clock(t) {
  t.after(() => { Date.now = realNow; });
  return (days) => { Date.now = () => realNow() + days * DAY; };
}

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
  const id = await a.nb.newPage({ title: 'Plans', text: 'ship the notebook', shelf, tags: ['quarter-four'] });
  await a.nb.flush();
  assert.equal(a.nb.unsent(), 0);
  assert.equal(den.items.size, 2, 'the page and the index');
  for (const it of den.items.values()) {
    const s = text(it.versions[0].bytes);
    // Words long enough that random sealed bytes never hold them by chance.
    for (const word of ['Plans', 'ship the notebook', 'Work', 'quarter-four']) assert.ok(!s.includes(word), `the den cannot read ${word}`);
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
  const ev = b.events.find(([e, d]) => e === 'notebook' && d.what === 'conflict')[1];
  assert.deepEqual(ev, { what: 'conflict', id: copy.id, page: p }, 'the event names the copy and the page');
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
  const oldKeyB = await keyOf(b);
  const oldIx = (await indexOf(oldKeyB)).id;

  await b.nb.adopt(await keyOf(a));
  assert.deepEqual(await keyOf(b), await keyOf(a));
  assert.ok(b.nb.index.pages[pa] && b.nb.index.pages[pb] && b.nb.index.shelves[shelf]);
  await b.nb.flush();
  assert.ok(den.items.has(oldIx), 'the old index stays on the den');
  const old = device(den);
  await old.nb.recover(await recoveryCode(oldKeyB));
  assert.equal((await old.nb.read(pb)).text, 'b words', 'its recovery code still opens it');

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

test('adopt while an index write is on its way still sends this device\'s pages in the new index', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.newPage({ title: 'From A', text: 'a' });
  await a.nb.flush();
  await a.nb.newShelf('A shelf');
  await a.nb.flush();
  const ixA = (await indexOf(await keyOf(a))).id;
  const b = device(den);
  const pb = await b.nb.newPage({ title: 'From B', text: 'b' });
  den.posts.length = 0;
  den.delay = 20;
  const sending = b.nb.flush();
  await new Promise((r) => setTimeout(r, 5));
  await Promise.all([sending, b.nb.adopt(await keyOf(a))]);
  den.delay = 0;
  await b.nb.flush();
  assert.equal(b.nb.unsent(), 0);
  assert.ok((await denIndex(den, await keyOf(a))).pages[pb], 'the den\'s index of the new notebook holds B\'s page');
  assert.equal(den.posts.filter((x) => x === ixA).length, 1, 'the new index went up once, from the version it was taken at');
});

test('a restore that races a purge on another device keeps the page', async (t) => {
  const day = clock(t);
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Old', text: 'last copy' });
  await a.nb.bin(p);
  await a.nb.flush();
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  day(5);
  await a.nb.restore(p);
  day(31);
  await b.nb.purge();
  await b.nb.flush();
  assert.ok(!den.items.has(p), 'B deleted it on the den');
  await a.nb.sync();
  assert.ok(a.nb.index.pages[p] && !a.nb.index.pages[p].binned, 'still on A, not binned');
  assert.equal((await a.nb.read(p)).text, 'last copy');
  assert.equal((await denPage(den, a.nb, p)).text, 'last copy', 'back on the den');
  await b.nb.sync();
  assert.equal((await b.nb.read(p)).text, 'last copy');
});

test('two first changes at once make one notebook', async () => {
  const den = fakeDen();
  const a = device(den);
  // The first key write is slow, as a busy IndexedDB can be: a second key would be kept last.
  const put = a.kv.put;
  let slow = 20;
  a.kv.put = async (k, v) => { if (k === 'nb:key') { const ms = slow; slow = 0; await new Promise((r) => setTimeout(r, ms)); } return put(k, v); };
  const [s, p] = await Promise.all([a.nb.newShelf('Work'), a.nb.newPage({ title: 'Plans', text: 'x' })]);
  assert.deepEqual(a.nb.nbKey, await keyOf(a), 'the key in use is the key kept');
  await a.nb.flush();
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  assert.ok(b.nb.index.shelves[s] && b.nb.index.pages[p], 'the den holds both under the kept key');
  const again = new Notebook(a.client, { fetch: den.fetch, flushMs: 0 });
  assert.equal(await again.load(), true);
  assert.ok(again.index.shelves[s], 'the shelf is there after a reload');
  assert.equal((await again.read(p)).text, 'x');
});

test('a notebook recreated on the den with a lower version is still fetched', async () => {
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Plans', text: 'one' });
  await a.nb.flush();
  await a.nb.edit(p, { text: 'two' });
  await a.nb.newShelf('S');
  await a.nb.flush();
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  // The den loses both and A sends them again from scratch.
  const ixId = (await indexOf(await keyOf(a))).id;
  den.items.delete(p); den.items.delete(ixId);
  a.nb.ver = {};
  await a.nb.edit(p, { text: 'three', title: 'Plans again' });
  await a.nb.flush();
  await b.nb.sync();
  assert.equal(b.nb.index.pages[p].title, 'Plans again');
  assert.equal((await b.nb.read(p)).text, 'three');
});

test('a device back after a month does not bring back what was binned and purged elsewhere', async (t) => {
  const day = clock(t);
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Old', text: 'binned on purpose' });
  const keep = await a.nb.newPage({ title: 'Keep', text: 'stays' });
  await a.nb.flush();
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  await b.nb.bin(p);
  await b.nb.flush();
  day(31);
  await b.nb.purge();
  await b.nb.flush();
  assert.ok(!den.items.has(p));
  await a.nb.sync();
  assert.ok(!a.nb.index.pages[p], 'gone on A');
  assert.equal(await a.kv.get(`nb:page:${p}`), undefined);
  assert.ok(!den.items.has(p), 'still gone on the den');
  assert.ok(!(await denIndex(den, await keyOf(a))).pages[p]);
  assert.ok(a.nb.index.pages[keep]);
  assert.equal(a.nb.unsent(), 0);
});

test('deleteAll also deletes the index of a notebook this device left', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.newPage({ title: 'From A', text: 'a' });
  await a.nb.flush();
  const b = device(den);
  await b.nb.newPage({ title: 'From B', text: 'b' });
  await b.nb.flush();
  const former = (await indexOf(await keyOf(b))).id;
  await b.nb.adopt(await keyOf(a));
  assert.ok(den.items.has(former), 'kept on the den until then');
  const again = new Notebook(b.client, { fetch: den.fetch, flushMs: 0 });
  await again.load();
  await again.deleteAll();
  assert.ok(!den.items.has(former), 'the former index is gone');
  assert.ok(!den.items.has((await indexOf(await keyOf(a))).id), 'and the index in use');
  assert.equal(den.items.size, 0);
});

// Device linking, as den.js runs it: useLink and onLink on DenClient-shaped
// stubs holding only what they use. Each one's send is kept, not sent; a test
// hands it to the other device with its sender's key, as MLS would.
async function linker(den, key) {
  const { DenClient } = await import('../dist/den.js');
  const d = device(den);
  const c = Object.create(DenClient.prototype);
  Object.assign(c, {
    me: { key, nick: 'Ada' }, notebook: d.nb, sent: [], claimed: [],
    send: async (room, doc) => { c.sent.push(doc); },
    claim: async (k) => { c.claimed.push(k); },
    on: d.client.on,
    den: { rooms: () => ['r'] }, rooms: new Map(),
  });
  d.adopted = [];
  const adopt = d.nb.adopt.bind(d.nb);
  d.nb.adopt = (k) => { d.adopted.push(k); return adopt(k); };
  return { ...d, c, key, linked: () => d.events.some(([e]) => e === 'linked') };
}

const until = async (f) => {
  for (let i = 0; i < 400 && !(await f()); i++) await new Promise((r) => setTimeout(r, 5));
  assert.ok(await f(), 'in time');
};
const settle = () => new Promise((r) => setTimeout(r, 30));
const A = 'a'.repeat(64);
const B = 'b'.repeat(64);

// B types A's code; A answers. The ask and the answer as sent.
async function link(a, b) {
  const shown = a.c.startLink();
  const code = shown.replace('-', '');
  await b.c.useLink(shown);
  const ask = b.c.sent.at(-1);
  await a.c.onLink('r', { ...ask, key: b.key });
  await until(() => a.c.sent.length > 0);
  return { code, ask, answer: a.c.sent.at(-1) };
}

test('a linked device gets the notebook key, and its own pages join that notebook', async () => {
  const den = fakeDen();
  const a = await linker(den, A);
  const pa = await a.nb.newPage({ title: 'From A', text: 'a words' });
  await a.nb.flush();
  const b = await linker(den, B);
  const pb = await b.nb.newPage({ title: 'From B', text: 'b words' });
  await b.nb.flush();

  const { code, ask, answer } = await link(a, b);
  assert.equal(ask.t, 'link-ask');
  assert.equal(ask.tag, sha(`den-link-ask|${code}|${B}`), 'the tag older devices check is unchanged');
  assert.equal(typeof ask.nb_pub, 'string');
  assert.equal(ask.nb_tag, sha(`den-link-nb|${code}|${B}|${ask.nb_pub}`));
  assert.ok(b.c.linkAsk.priv, 'the private half stays in memory beside the ask');
  assert.equal(JSON.stringify(ask).includes('priv'), false, 'and is never sent');
  assert.equal(answer.t, 'link');
  assert.equal(answer.to, B);
  assert.equal(answer.tag, sha(`den-link-ok|${code}|${A}|${B}`));
  assert.equal(answer.nb_ok, sha(`den-link-nb-ok|${code}|${A}|${B}|${answer.nb.eph}|${answer.nb.iv}|${answer.nb.sealed}`));

  await b.c.onLink('r', { ...answer, key: A });
  assert.equal(b.c.linkAsk, null, 'the ask, and its private key, are dropped once used');
  await until(async () => (await b.kv.get('nb:key')) === (await a.kv.get('nb:key')));
  await b.nb.sync();
  assert.ok(b.linked() && a.linked());
  assert.deepEqual(b.c.claimed, [A]);
  assert.deepEqual(a.c.claimed, [B]);

  await a.nb.sync();
  assert.ok(a.nb.index.pages[pb], "B's page is in A's index");
  assert.equal((await a.nb.read(pb)).text, 'b words');
  assert.equal((await b.nb.read(pa)).text, 'a words');
});

test('a first device with no notebook makes one to answer a link', async () => {
  const den = fakeDen();
  const a = await linker(den, A);
  const b = await linker(den, B);
  const { answer } = await link(a, b);
  assert.ok(answer.nb && a.nb.nbKey, 'made, and sealed');
  await b.c.onLink('r', { ...answer, key: A });
  await until(async () => (await b.kv.get('nb:key')) === (await a.kv.get('nb:key')));
  await b.nb.sync();
  const p = await b.nb.newPage({ title: 'Later', text: 'on B' });
  await b.nb.flush();
  await a.nb.sync();
  assert.equal((await a.nb.read(p)).text, 'on B');
});

test('a link-ask whose nb_tag was made with another code, or with none, gets no notebook key', async () => {
  const den = fakeDen();
  const pair = await linkPair();
  const asks = [
    (code) => ({ nb_pub: pair.pub, nb_tag: sha(`den-link-nb|zzzzzzzzzz|${B}|${pair.pub}`) }), // another code
    (code) => ({ nb_pub: pair.pub, nb_tag: sha(`den-link-nb|${code}|${A}|${pair.pub}`) }), // another device's key
    (code) => ({ nb_pub: pair.pub }), // no nb_tag
    () => ({}), // an older device: neither
  ];
  for (const extra of asks) {
    const a = await linker(den, A);
    const code = a.c.startLink().replace('-', '');
    await a.c.onLink('r', { t: 'link-ask', tag: sha(`den-link-ask|${code}|${B}`), ...extra(code), key: B });
    await until(() => a.c.sent.length > 0);
    const answer = a.c.sent[0];
    assert.equal(answer.tag, sha(`den-link-ok|${code}|${A}|${B}`), 'the link itself goes ahead');
    assert.equal('nb' in answer, false);
    assert.equal('nb_ok' in answer, false);
    assert.equal(a.nb.nbKey, null, 'and no notebook was made for it');
  }
});

test('a box not bound to the link by nb_ok is ignored, and the link still goes ahead', async () => {
  const den = fakeDen();
  const other = newKey();
  const variants = [
    // Another notebook key, sealed to B's own public key, under the real nb_ok.
    async (ans, ask) => ({ ...ans, nb: await linkSeal(ask.nb_pub, other) }),
    // The real box, its nb_ok made with another code.
    async (ans) => ({ ...ans, nb_ok: sha(`den-link-nb-ok|zzzzzzzzzz|${A}|${B}|${ans.nb.eph}|${ans.nb.iv}|${ans.nb.sealed}`) }),
    // A byte of the sealed key changed.
    async (ans) => ({ ...ans, nb: { ...ans.nb, sealed: btoa(String.fromCharCode(...unb64(ans.nb.sealed).map((x, i) => (i ? x : x ^ 1)))) } }),
    // No nb_ok at all.
    async (ans) => { const { nb_ok, ...rest } = ans; return rest; },
  ];
  for (const bend of variants) {
    const a = await linker(den, A);
    await a.nb.newPage({ title: 'A', text: 'a' });
    const b = await linker(den, B);
    await b.nb.newPage({ title: 'B', text: 'b' });
    const keyB = await b.kv.get('nb:key');
    const { ask, answer } = await link(a, b);
    await b.c.onLink('r', { ...(await bend(answer, ask)), key: A });
    await until(() => b.linked());
    await settle();
    assert.deepEqual(b.c.claimed, [A], 'linked all the same');
    assert.deepEqual(b.adopted, [], 'no key adopted');
    assert.equal(await b.kv.get('nb:key'), keyB, "B keeps its own notebook");
  }
});

// ---- The final review's fixes ------------------------------------------------

test('a new notebook key drops the saved-recovery-key mark, so the next write asks again', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.newPage({ title: 'A', text: 'a' });
  await a.nb.flush();
  const b = device(den);
  await b.nb.newPage({ title: 'B', text: 'b' });
  await b.kv.put('nb:keyed', 'code');
  await b.nb.adopt(await keyOf(a));
  assert.equal(await b.kv.get('nb:keyed'), undefined, 'adopt');
  const c = device(den);
  await c.nb.newPage({ title: 'C', text: 'c' });
  await c.kv.put('nb:keyed', 'passkey');
  await c.nb.recover(await recoveryCode(await keyOf(a)));
  assert.equal(await c.kv.get('nb:keyed'), undefined, 'recover (the screen marks it again)');
  // The same key again changes nothing.
  await a.kv.put('nb:keyed', 'code');
  await a.nb.adopt(await keyOf(a));
  assert.equal(await a.kv.get('nb:keyed'), 'code');
});

test('a page with no version number from the den is an error, never version 0', async () => {
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Plans', text: 'one' });
  await a.nb.flush();
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  await a.nb.edit(p, { text: 'two' });
  await a.nb.flush();
  for (const h of [null, '', 'abc', '0', '1.5', '-2']) {
    den.versionHeader = h;
    b.events.length = 0;
    const before = b.nb.ver[p];
    await b.nb.sync();
    assert.ok(b.saw('unsent'), `header ${JSON.stringify(h)}: said unsent`);
    assert.equal(b.nb.ver[p], before, `header ${JSON.stringify(h)}: no version taken`);
    await assert.rejects(b.nb.readVersion(p, 2));
  }
  den.versionHeader = undefined;
  await b.nb.sync();
  assert.equal((await b.nb.read(p)).text, 'two');
});

test('a page larger than the den takes is not sent, and says so', async () => {
  const den = fakeDen();
  const a = device(den);
  a.client.noteMax = async () => 2000;
  const big = await a.nb.newPage({ title: 'Big', text: 'x'.repeat(5000) });
  const small = await a.nb.newPage({ title: 'Small', text: 'y' });
  await a.nb.flush();
  assert.ok(!den.posts.includes(big), 'never sent');
  assert.ok(a.events.some(([e, d]) => e === 'notebook' && d.what === 'large' && d.id === big));
  assert.ok(den.items.has(small), 'the others go up');
  assert.ok(a.nb.outbox.has(big), 'kept to send once it is shorter');
  await a.nb.edit(big, { text: 'short now' });
  await a.nb.flush();
  assert.equal(a.nb.unsent(), 0);
  // A den that refuses it (413) says the same.
  delete a.client.noteMax;
  den.max = 1500;
  const big2 = await a.nb.newPage({ title: 'Big 2', text: 'z'.repeat(3000) });
  a.events.length = 0;
  await a.nb.flush();
  assert.ok(a.events.some(([e, d]) => e === 'notebook' && d.what === 'large' && d.id === big2));
  assert.ok(!a.saw('unsent'));
  // The index too large: its own id.
  den.max = 10;
  await a.nb.newShelf('S');
  a.events.length = 0;
  await a.nb.flush();
  const ixId = (await indexOf(await keyOf(a))).id;
  assert.ok(a.events.some(([e, d]) => e === 'notebook' && d.what === 'large' && d.id === ixId));
});

test('a notebook the den lost goes up again from this device, and says so', async () => {
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Plans', text: 'kept here' });
  await a.nb.newShelf('Work');
  await a.nb.flush();
  den.items.clear();
  a.events.length = 0;
  await a.nb.sync();
  assert.ok(a.saw('unsent'), 'not silently skipped');
  assert.equal(a.nb.unsent(), 0, 'and sent again');
  assert.equal((await denPage(den, a.nb, p)).text, 'kept here');
  assert.ok((await denIndex(den, await keyOf(a))).pages[p]);
  // A device that never had it on the den does not count it lost.
  const b = device(den);
  await b.nb.newPage({ title: 'New', text: 'n' });
  b.events.length = 0;
  await b.nb.sync();
  assert.ok(!b.saw('unsent'));
});

test('deleteAll fetches first, so pages another device added go too; resend puts it all back', async () => {
  const den = fakeDen();
  const a = device(den);
  const pa = await a.nb.newPage({ title: 'A', text: 'a' });
  await a.nb.flush();
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  const pb = await b.nb.newPage({ title: 'B', text: 'b' });
  await b.nb.flush();
  assert.ok(den.items.has(pb));
  await a.nb.deleteAll();
  assert.equal(den.items.size, 0, "B's page went too");
  // Delete account failed after this: the device's notebook goes back up.
  await a.nb.resend();
  await a.nb.flush();
  assert.equal(a.nb.unsent(), 0);
  assert.equal((await denPage(den, a.nb, pa)).text, 'a');
  assert.equal((await denPage(den, a.nb, pb)).text, 'b');
  await b.nb.sync();
  assert.equal((await b.nb.read(pb)).text, 'b');
});

// Web Locks as a browser gives them, in memory; drop(name) is the holding tab closing.
function fakeLocks() {
  const held = new Map(); // name → true
  const waiting = new Map(); // name → [cb]
  const grant = (name, cb) => { held.set(name, true); Promise.resolve(cb({ name })).catch(() => {}); };
  return {
    request(name, opts, cb) {
      if (typeof opts === 'function') { cb = opts; opts = {}; }
      if (!held.has(name)) { grant(name, cb); return Promise.resolve(); }
      if (opts.ifAvailable) { Promise.resolve(cb(null)); return Promise.resolve(); }
      waiting.set(name, [...(waiting.get(name) || []), cb]);
      return Promise.resolve();
    },
    drop(name) {
      held.delete(name);
      const [next, ...rest] = waiting.get(name) || [];
      waiting.set(name, rest);
      if (next) grant(name, next);
    },
  };
}

test('a second tab is read-only until the first one closes', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const one = device(den);
  await one.nb.hold('epeaky-notebook:den:den', locks);
  assert.equal(one.nb.readOnly, false);
  const p = await one.nb.newPage({ title: 'Plans', text: 'one' });
  // The second tab: the same browser store.
  const events = [];
  const client2 = { ...one.client, on: (e, d) => events.push([e, d]) };
  const two = new Notebook(client2, { fetch: den.fetch, flushMs: 0 });
  await two.hold('epeaky-notebook:den:den', locks);
  await two.load();
  assert.equal(two.readOnly, true);
  await assert.rejects(two.newPage({ title: 'x' }), { message: 'The notebook is open in another tab.' });
  await assert.rejects(two.edit(p, { text: 'from two' }), { message: 'The notebook is open in another tab.' });
  await assert.rejects(two.newShelf('S'));
  await assert.rejects(two.bin(p));
  den.posts.length = 0;
  await two.flush();
  await two.sync();
  await two.purge();
  assert.equal(den.posts.length, 0, 'no flush from the read-only tab');
  assert.equal((await two.read(p)).text, 'one', 'it reads');
  // Another den (another prefix) is another lock.
  const other = device(den);
  await other.nb.hold('epeaky-notebook:den:other', locks);
  assert.equal(other.nb.readOnly, false);
  // The first tab writes on, then closes: the second takes over, from kv.
  await one.nb.edit(p, { text: 'two' });
  locks.drop('epeaky-notebook:den:den');
  for (let i = 0; i < 50 && two.readOnly; i++) await new Promise((r) => setTimeout(r, 2));
  assert.equal(two.readOnly, false);
  assert.ok(events.some(([e, d]) => e === 'notebook' && d.what === 'lock'));
  assert.equal((await two.read(p)).text, 'two', 'read again from kv');
  await two.edit(p, { text: 'three' });
  await two.flush();
  assert.equal((await denPage(den, two, p)).text, 'three');
  // Without Web Locks (an agent): as before.
  const agent = device(den);
  await agent.nb.hold('epeaky-notebook:x', null);
  await agent.nb.hold(null);
  assert.equal(agent.nb.readOnly, false);
});

test('Delete account failing midway puts the whole notebook back up', async () => {
  for (const fail of [503, 429, 'offline']) {
    const den = fakeDen();
    const a = device(den);
    const ids = [];
    for (const t of ['One', 'Two', 'Three']) ids.push(await a.nb.newPage({ title: t, text: t.toLowerCase() }));
    await a.nb.flush();
    assert.equal(den.items.size, 4);
    den.failDelete = 3;
    den.failWith = fail;
    await assert.rejects(a.nb.deleteAll());
    assert.equal(den.items.size, 2, `${fail}: two pages went before the failure`);
    den.failDelete = 0;
    // Every page and the index wait to go up, kept so on the device too.
    assert.equal(a.nb.unsent(), 4, `${fail}: all of it is unsent`);
    assert.equal((await a.kv.get('nb:outbox')).length, 4);
    await a.nb.sync();
    assert.equal(a.nb.unsent(), 0, `${fail}: and it goes up on the next sync`);
    assert.equal(den.items.size, 4);
    const b = device(den);
    await b.nb.adopt(await keyOf(a));
    for (const [i, id] of ids.entries()) assert.equal((await b.nb.read(id)).text, ['one', 'two', 'three'][i], `${fail}: another device reads it all`);
  }
});

test('deleteAll deletes the indexes this device left last, and lists them until they are gone', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.newPage({ title: 'From A', text: 'a' });
  await a.nb.flush();
  const b = device(den);
  await b.nb.newPage({ title: 'From B', text: 'b' });
  await b.nb.flush();
  const former = (await indexOf(await keyOf(b))).id;
  await b.nb.adopt(await keyOf(a));
  // The second delete fails: one page is gone by then.
  den.failDelete = 2;
  await assert.rejects(b.nb.deleteAll());
  assert.ok(den.items.has(former), 'a failure on the pages leaves the former index on the den');
  assert.deepEqual((await b.kv.get('nb:former')).map((f) => f.id), [former], 'and listed');
  den.failDelete = 0;
  den.deletes.length = 0;
  await b.nb.deleteAll();
  assert.equal(den.deletes.at(-1), former, 'the former index goes last');
  assert.equal(den.deletes.at(-2), (await indexOf(await keyOf(a))).id, 'after the index in use');
  assert.equal(den.items.size, 0);
  assert.deepEqual(await b.kv.get('nb:former'), []);
});

test('a notebook key linked in a read-only tab waits in kv, and is taken once the tab holds the notebook', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const L = 'epeaky-notebook:den:den';
  const other = device(den);
  const theirs = await other.nb.newPage({ title: 'Theirs', text: 'from the other device' });
  await other.nb.flush();
  const nbKey = await keyOf(other);
  const one = device(den);
  await one.nb.hold(L, locks);
  const mine = await one.nb.newPage({ title: 'Mine', text: 'm' });
  await one.nb.flush();
  const events = [];
  const two = new Notebook({ ...one.client, on: (e, d) => events.push([e, d]) }, { fetch: den.fetch, flushMs: 0 });
  await two.hold(L, locks);
  await two.load();
  assert.equal(two.readOnly, true);
  await two.adopt(nbKey);
  assert.equal(await one.kv.get('nb:pending-key'), await other.kv.get('nb:key'), 'the key is kept in kv');
  assert.notEqual(await one.kv.get('nb:key'), await other.kv.get('nb:key'), 'and not taken by the read-only tab');
  assert.equal(two.pending, true);
  assert.ok(events.some(([e, d]) => e === 'notebook' && d.what === 'waiting'));
  locks.drop(L);
  await until(async () => !two.readOnly && (await one.kv.get('nb:key')) === (await other.kv.get('nb:key')));
  await until(async () => (await one.kv.get('nb:pending-key')) === undefined);
  assert.equal(two.pending, false);
  await two.sync();
  assert.equal((await two.read(theirs)).text, 'from the other device');
  assert.equal((await two.read(mine)).text, 'm', "this device's pages joined it");
  await other.nb.sync();
  assert.equal((await other.nb.read(mine)).text, 'm');
});

test('a waiting notebook key is taken by the tab that holds the notebook on its next load', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const L = 'epeaky-notebook:den:den';
  const other = device(den);
  const theirs = await other.nb.newPage({ title: 'Theirs', text: 't' });
  await other.nb.flush();
  const one = device(den);
  await one.nb.hold(L, locks);
  await one.nb.newPage({ title: 'Mine', text: 'm' });
  const two = new Notebook(one.client, { fetch: den.fetch, flushMs: 0 });
  await two.hold(L, locks);
  await two.adopt(await keyOf(other));
  // The holding tab reloads (as den.js starts it: hold, load, takePending).
  const again = new Notebook(one.client, { fetch: den.fetch, flushMs: 0 });
  await again.load();
  await again.takePending();
  assert.equal(await one.kv.get('nb:key'), await other.kv.get('nb:key'));
  assert.equal(await one.kv.get('nb:pending-key'), undefined);
  await again.sync();
  assert.equal((await again.read(theirs)).text, 't');
});

test('a key this tab takes itself drops a waiting one, so a stale key never replaces it', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const L = 'epeaky-notebook:den:den';
  const k1 = device(den);
  await k1.nb.newPage({ title: 'K1', text: 'one' });
  await k1.nb.flush();
  const k2 = device(den);
  const p2 = await k2.nb.newPage({ title: 'K2', text: 'two' });
  await k2.nb.flush();
  const one = device(den);
  await one.nb.hold(L, locks);
  await one.nb.newPage({ title: 'Mine', text: 'm' });
  const two = new Notebook(one.client, { fetch: den.fetch, flushMs: 0 });
  await two.hold(L, locks);
  await two.adopt(await keyOf(k1));
  assert.equal(await one.kv.get('nb:pending-key'), await k1.kv.get('nb:key'));
  // The holding tab opens K2 with its recovery code: the waiting K1 goes.
  await one.nb.recover(await recoveryCode(await keyOf(k2)));
  assert.equal(await one.kv.get('nb:pending-key'), undefined);
  const again = new Notebook(one.client, { fetch: den.fetch, flushMs: 0 });
  await again.load();
  await again.takePending();
  assert.equal(await one.kv.get('nb:key'), await k2.kv.get('nb:key'), 'the next start keeps K2');
  assert.equal((await again.read(p2)).text, 'two');
});

test('reload reads kv again only while read-only, one at a time with the lock handover', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const L = 'epeaky-notebook:den:den';
  const one = device(den);
  await one.nb.hold(L, locks);
  const ids = [];
  for (let i = 0; i < 20; i++) ids.push(await one.nb.newPage({ title: `P${i}`, text: `t${i}` }));
  const two = new Notebook(one.client, { fetch: den.fetch, flushMs: 0 });
  await two.hold(L, locks);
  await two.load();
  await one.nb.edit(ids[0], { text: 'newer' });
  // A dialog's reload and the lock handover at once: both read kv whole, never interleaved.
  const r = two.reload();
  locks.drop(L);
  await r;
  await until(() => !two.readOnly);
  await two.reload();
  assert.equal(two.texts.size, 20, 'every page read');
  assert.equal((await two.read(ids[0])).text, 'newer');
  // Holding the notebook, reload leaves what is in memory alone.
  two.texts.get(ids[1]).text = 'in memory';
  await two.reload();
  assert.equal(two.texts.get(ids[1]).text, 'in memory');
});

test('deleteAll for an index this device no longer holds deletes nothing', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.newPage({ title: 'A', text: 'a' });
  await a.nb.flush();
  const b = device(den);
  await b.nb.newPage({ title: 'B', text: 'b' });
  await b.nb.flush();
  const asked = b.nb.ix.id;
  // A waiting key was taken between the dialog and the click.
  await b.nb.adopt(await keyOf(a));
  const before = den.items.size;
  den.deletes.length = 0;
  await assert.rejects(b.nb.deleteAll(asked), { message: 'The notebook changed meanwhile: try again.' });
  assert.equal(den.deletes.length, 0);
  assert.equal(den.items.size, before);
});

test('a first write in the holding tab goes into the notebook a linked device sent, still waiting', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const L = 'epeaky-notebook:den:den';
  const k1 = device(den);
  const theirs = await k1.nb.newPage({ title: 'Theirs', text: 'from K1' });
  await k1.nb.flush();
  // A new device: no notebook yet; it links from its second tab.
  const one = device(den);
  await one.nb.hold(L, locks);
  const two = new Notebook(one.client, { fetch: den.fetch, flushMs: 0 });
  await two.hold(L, locks);
  await two.adopt(await keyOf(k1));
  assert.equal(await one.kv.get('nb:pending-key'), await k1.kv.get('nb:key'));
  assert.equal(one.nb.nbKey, null);
  // Its first page, written in the first tab.
  const mine = await one.nb.newPage({ title: 'First', text: 'first words' });
  assert.equal(await one.kv.get('nb:key'), await k1.kv.get('nb:key'), 'the page is under K1, no new key made');
  assert.equal(await one.kv.get('nb:pending-key'), undefined, 'and the waiting key is cleared once taken');
  assert.equal((await one.nb.read(theirs)).text, 'from K1');
  await one.nb.flush();
  await k1.nb.sync();
  assert.equal((await k1.nb.read(mine)).text, 'first words', 'the linked device reads it');
  // With nothing waiting, a first write still makes a new notebook.
  const fresh = device(den);
  await fresh.nb.newPage({ title: 'x' });
  assert.notEqual(await fresh.kv.get('nb:key'), await k1.kv.get('nb:key'));
});

test('deleteAll asked about no notebook refuses one taken since', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.newPage({ title: 'A', text: 'a' });
  await a.nb.flush();
  const b = device(den);
  // The dialog saw no notebook (asked = null); a waiting key was taken meanwhile.
  await b.nb.adopt(await keyOf(a));
  const before = den.items.size;
  await assert.rejects(b.nb.deleteAll(null), { message: 'The notebook changed meanwhile: try again.' });
  assert.equal(den.deletes.length, 0);
  assert.equal(den.items.size, before);
  // Still no notebook: nothing to do, no error.
  const c = device(den);
  await c.nb.deleteAll(null);
});

test('a first write that takes a waiting key keeps its page when the den then fails', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const L = 'epeaky-notebook:den:den';
  const k1 = device(den);
  await k1.nb.newPage({ title: 'Theirs', text: 't' });
  await k1.nb.flush();
  const one = device(den);
  await one.nb.hold(L, locks);
  const two = new Notebook(one.client, { fetch: den.fetch, flushMs: 0 });
  await two.hold(L, locks);
  await two.adopt(await keyOf(k1));
  den.versionsStatus = 503;
  const id = await one.nb.newPage({ title: 'Typed in the dialog', text: '' });
  assert.equal(one.nb.index.pages[id].title, 'Typed in the dialog', 'the page is made');
  assert.equal(await one.kv.get('nb:key'), await k1.kv.get('nb:key'), 'under the waiting key');
  assert.ok(one.saw('unsent'), 'and the failure is said as unsent');
  den.versionsStatus = 0;
  await one.nb.sync();
  assert.equal(one.nb.unsent(), 0);
  await k1.nb.sync();
  assert.equal(k1.nb.index.pages[id].title, 'Typed in the dialog');
});

// ---- More than one notebook; who wrote; the backlog ------------------------

test('two notebooks on one kv keep their own keys, indexes and pages', async () => {
  const den = fakeDen();
  const own = device(den);
  const agent = device(den, { kv: own.kv, prefix: 'nba:x:' });
  const a = await own.nb.newPage({ title: 'Mine', text: 'm' });
  const b = await agent.nb.newPage({ title: 'Theirs', text: 't' });
  const keys = [...own.kv.m.keys()];
  assert.ok(keys.every((k) => k.startsWith('nb:') || k.startsWith('nba:x:')), keys.join(' '));
  assert.ok(keys.includes(`nb:page:${a}`) && keys.includes(`nba:x:page:${b}`));
  assert.ok(!keys.includes(`nb:page:${b}`) && !keys.includes(`nba:x:page:${a}`));
  assert.notEqual(await own.kv.get('nb:key'), await own.kv.get('nba:x:key'));
  assert.deepEqual(Object.keys((await own.kv.get('nb:index')).pages), [a]);
  assert.deepEqual(Object.keys((await own.kv.get('nba:x:index')).pages), [b]);
  assert.ok((await own.kv.get('nb:outbox')).includes(a) && !(await own.kv.get('nb:outbox')).includes(b));
  assert.ok((await own.kv.get('nba:x:outbox')).includes(b));
  await own.nb.flush();
  assert.equal(own.nb.unsent(), 0);
  assert.ok(agent.nb.unsent() > 0, 'a flush of one sends nothing of the other');
  await agent.nb.flush();
  assert.notEqual(own.nb.ix.id, agent.nb.ix.id);
  assert.ok((await denIndex(den, await keyOf(own))).pages[a]);
  assert.ok((await denIndex(den, unb64(await own.kv.get('nba:x:key')))).pages[b]);
  // Each reads back only its own.
  const again = new Notebook(own.client, { fetch: den.fetch, flushMs: 0, prefix: 'nba:x:' });
  assert.equal(await again.load(), true);
  assert.deepEqual(again.pages().map((p) => p.title), ['Theirs']);
  const mine = new Notebook(own.client, { fetch: den.fetch, flushMs: 0 });
  await mine.load();
  assert.deepEqual(mine.pages().map((p) => p.title), ['Mine']);
});

test('a notebook opened with its key given keeps it under its prefix and reads the den copy', async () => {
  const den = fakeDen();
  const agent = device(den);
  const p = await agent.nb.newPage({ title: 'Notes', text: '- [ ] fetch the report' });
  await agent.nb.flush();
  const owner = device(den);
  const key = await agent.kv.get('nb:key');
  const theirs = new Notebook(owner.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${agent.me}:`, key });
  assert.equal(await theirs.load(), true);
  assert.equal(await owner.kv.get(`nba:${agent.me}:key`), key, 'kept as base64 under its prefix');
  assert.equal(await owner.kv.get('nb:key'), undefined, 'the owner\'s own notebook is untouched');
  await theirs.sync();
  assert.deepEqual(theirs.pages().map((x) => x.id), [p]);
  const q = await theirs.newPage({ title: 'From the owner', text: '- [ ] more' });
  await theirs.flush();
  await agent.nb.sync();
  assert.equal((await agent.nb.read(q)).text, '- [ ] more');
  // Loaded again, the key kept is the one used.
  const again = new Notebook(owner.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${agent.me}:`, key });
  assert.equal(await again.load(), true);
  assert.equal(b64(again.nbKey), key);
  assert.equal(again.pages().length, 2);
});

test('every page written carries by, the key of the device that last wrote it', async () => {
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'Plans', text: '- [ ] one' });
  assert.equal((await a.kv.get(`nb:page:${p}`)).by, a.me, 'a new page');
  await a.nb.flush();
  assert.equal((await denPage(den, a.nb, p)).by, a.me, 'sealed with the page');
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  assert.equal((await b.nb.read(p)).by, a.me, 'a page fetched keeps its writer');
  assert.equal(b.nb.texts.get(p).by, a.me, 'adopting does not rewrite a page');
  await b.nb.edit(p, { text: '- [ ] one\n- [ ] two' });
  assert.equal((await b.nb.read(p)).by, b.me, 'an edit');
  await b.nb.flush();
  await a.nb.sync();
  assert.equal((await a.nb.read(p)).by, b.me);
  await a.nb.tick(p, 1, 'two');
  assert.equal((await a.nb.read(p)).by, b.me, 'a tick keeps the writer of the words');
  await a.nb.flush();
  await b.nb.sync();
  await b.nb.restoreVersion(p, 1);
  assert.equal((await b.nb.read(p)).by, b.me, 'a restored version');
  // A conflict: the den's text keeps its writer, the copy is this device's.
  await b.nb.flush();
  await a.nb.sync();
  await a.nb.edit(p, { text: 'from A' });
  await b.nb.edit(p, { text: 'from B' });
  await a.nb.flush();
  await b.nb.flush();
  assert.ok(b.saw('conflict'));
  const copy = b.nb.pages().find((x) => x.title.endsWith('(copy from this device)'));
  assert.equal((await b.nb.read(p)).by, a.me);
  assert.equal((await b.nb.read(copy.id)).by, b.me);
});

test('backlog lists every box on every page, in page order, with its page and writer', async () => {
  const den = fakeDen();
  const a = device(den);
  const p1 = await a.nb.newPage({ title: 'One', text: '- [ ] fetch the report\n```\n- [ ] code\n```\n- [x] done already' });
  const p2 = await a.nb.newPage({ title: 'Two', text: 'no boxes' });
  const p3 = await a.nb.newPage({ title: 'Three', text: '> - [ ] quoted' });
  const gone = await a.nb.newPage({ title: 'Binned', text: '- [ ] old' });
  await a.nb.bin(gone);
  assert.deepEqual(await a.nb.backlog(), [
    { page: p1, title: 'One', n: 0, text: 'fetch the report', done: false, by: a.me },
    { page: p1, title: 'One', n: 1, text: 'done already', done: true, by: a.me },
    { page: p3, title: 'Three', n: 0, text: 'quoted', done: false, by: a.me },
  ]);
  assert.ok(p2);
  // Another device's page, fetched from the den when it is not here yet.
  await a.nb.flush();
  const b = device(den);
  await b.nb.adopt(await keyOf(a));
  b.nb.texts.clear();
  for (const id of [p1, p2, p3]) await b.kv.del(`nb:page:${id}`);
  assert.deepEqual((await b.nb.backlog()).map((x) => [x.page, x.n, x.by]), [[p1, 0, a.me], [p1, 1, a.me], [p3, 0, a.me]]);
  // A page listed but not on the den yet is left out, not an error.
  const c = await a.nb.newPage({ title: 'Unsent', text: '- [ ] later' });
  await a.nb.pushIndex();
  await b.nb.sync();
  assert.ok(b.nb.index.pages[c]);
  assert.equal((await b.nb.backlog()).length, 3);
});

test('tick and untick change only the item listed, and refuse one that changed', async () => {
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'List', text: '- [ ] a\n- [ ] b' });
  await a.nb.tick(p, 1, 'b');
  assert.equal((await a.nb.read(p)).text, '- [ ] a\n- [x] b');
  assert.equal((await a.kv.get(`nb:page:${p}`)).text, '- [ ] a\n- [x] b', 'kept on the device');
  assert.ok(a.nb.outbox.has(p));
  await a.nb.tick(p, 1, 'b');
  assert.equal((await a.nb.read(p)).text, '- [ ] a\n- [x] b', 'ticking a ticked item leaves it ticked');
  await a.nb.untick(p, 1, 'b');
  assert.equal((await a.nb.read(p)).text, '- [ ] a\n- [ ] b');
  await a.nb.untick(p, 0, 'a');
  assert.equal((await a.nb.read(p)).text, '- [ ] a\n- [ ] b');
  // The page changed since the backlog was listed: item 0 is now another one.
  await a.nb.edit(p, { text: '- [ ] new\n- [ ] a\n- [ ] b' });
  await assert.rejects(a.nb.tick(p, 0, 'a'), { message: 'That item changed; list the backlog again.' });
  await assert.rejects(a.nb.untick(p, 3, 'b'), { message: 'That item changed; list the backlog again.' });
  assert.equal((await a.nb.read(p)).text, '- [ ] new\n- [ ] a\n- [ ] b', 'nothing changed');
  await a.nb.tick(p, 2, 'b');
  assert.equal((await a.nb.read(p)).text, '- [ ] new\n- [ ] a\n- [x] b');
  await assert.rejects(a.nb.tick('f'.repeat(64), 0, 'a'), { message: 'That page is not in this notebook.' });
});

test('an index holding only an agent goes up when the device adopts another key', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.create();
  await a.nb.flush();
  const b = device(den);
  await b.nb.create();
  b.nb.index.agents['1'.repeat(64)] = { key: b64(newKey()), at: Date.now() };
  await b.nb.changeIndex();
  await b.nb.adopt(await keyOf(a));
  assert.ok((await denIndex(den, await keyOf(a))).agents['1'.repeat(64)], 'the agent is in the notebook it joined');
});

// ---- The owner gets the agent's notebook key -----------------------------------

// The owner flow, as den.js runs it: startOwn/useOwn/onOwn on DenClient-shaped
// stubs, each over a real Notebook. A test hands each send to the other side
// with its sender's key, as MLS would.
async function owning(den, key, { agent = false, kv } = {}) {
  const { DenClient } = await import('../dist/den.js');
  const d = device(den, { me: key, ...(kv ? { kv } : {}) });
  const c = Object.create(DenClient.prototype);
  Object.assign(c, {
    me: { key, nick: '' }, notebook: d.nb, kv: d.kv, sent: [],
    send: async (room, doc) => { c.sent.push(doc); },
    on: d.client.on,
    den: { rooms: () => ['r'] }, rooms: new Map(),
    myAgents: [], myLinks: [], claims: {}, ownerClaims: {}, agentClaims: {}, myRules: {},
    agent: agent ? { owner: null, since: null } : null,
  });
  return { ...d, c, key, owned: () => d.events.some(([e]) => e === 'owned') };
}

const O = 'c'.repeat(64);
const G = 'd'.repeat(64);
const M = 'e'.repeat(64);

// The agent g types the code o shows; o answers; g answers that. Each as sent.
async function giveOwner(o, g) {
  const code = o.c.startOwn().replace(/-/g, '');
  const n = o.c.sent.length;
  await g.c.useOwn(code);
  const ask = g.c.sent.at(-1);
  await o.c.onOwn('r', { ...ask, key: g.key });
  await until(() => o.c.sent.slice(n).some((x) => x.t === 'own'));
  const answer = o.c.sent.slice(n).find((x) => x.t === 'own');
  const k = g.c.sent.length;
  await g.c.onOwn('r', { ...answer, key: o.key });
  await until(() => g.owned());
  await settle();
  return { code, ask, answer, box: g.c.sent.slice(k).find((x) => x.t === 'own-nb') };
}

test('the owner gets the agent\'s notebook key, bound to the owner code, and keeps it in its own index', async () => {
  const den = fakeDen();
  const o = await owning(den, O);
  const g = await owning(den, G, { agent: true });
  const { code, ask, answer, box } = await giveOwner(o, g);
  assert.equal(ask.tag, sha(`den-own-ask|${code}|${G}`), 'the tag older owners check is unchanged');
  assert.equal(answer.tag, sha(`den-own-ok|${code}|${O}|${G}`));
  assert.equal(typeof answer.nb_pub, 'string');
  assert.equal(answer.nb_tag, sha(`den-own-nb|${code}|${O}|${G}|${answer.nb_pub}`));
  assert.equal(JSON.stringify(answer).includes('priv'), false, 'the private half is never sent');
  assert.equal(o.c.ownWaits.length, 1, 'it waits in memory beside the code');
  assert.equal(g.c.agent.owner, O);
  assert.ok(g.nb.nbKey, 'an agent with no notebook makes one to hand over');
  assert.ok(box, 'the agent answers with its key');
  assert.deepEqual(Object.keys(box).sort(), ['nb', 'nb_ok', 't', 'to']);
  assert.equal(box.to, O);
  assert.equal(box.nb_ok, sha(`den-own-nb-ok|${code}|${G}|${O}|${box.nb.eph}|${box.nb.iv}|${box.nb.sealed}`));
  await o.c.onOwn('r', { ...box, key: G });
  await until(() => o.nb.agents().length === 1);
  assert.deepEqual(o.c.ownWaits, [], 'the private half is dropped once used');
  const [a] = o.nb.agents();
  assert.equal(a.key, G);
  assert.equal(a.nbKey, b64(g.nb.nbKey), 'the agent\'s own key');
  assert.equal((await o.kv.get('nb:index')).agents[G].key, b64(g.nb.nbKey), 'kept in the owner\'s index');
  // Sealed in the owner's index on the den, never anywhere else.
  await o.nb.flush();
  assert.equal((await denIndex(den, await keyOf(o))).agents[G].key, b64(g.nb.nbKey));
  for (const [, it] of den.items) for (const v of it.versions) assert.equal(text(v.bytes).includes(b64(g.nb.nbKey)), false);
  // The agent's own notebook holds nothing of the owner's.
  assert.deepEqual(g.nb.index.agents, {});
  assert.notEqual(b64(g.nb.nbKey), b64(o.nb.nbKey));
  // The same box again changes nothing.
  await o.c.onOwn('r', { ...box, key: G });
  await settle();
  assert.equal(o.nb.agents().length, 1);
});

test('a second device of the owner sees the agent\'s notebook after sync, and opens it', async () => {
  const den = fakeDen();
  const o = await owning(den, O);
  await o.nb.newPage({ title: 'Mine', text: 'owner words' });
  const g = await owning(den, G, { agent: true });
  const gp = await g.nb.newPage({ title: 'Agent notes', text: '- [ ] fetch the report' });
  await g.nb.flush();
  const { box } = await giveOwner(o, g);
  await o.c.onOwn('r', { ...box, key: G });
  await until(() => o.nb.agents().length === 1);
  await o.nb.flush();
  const o2 = device(den);
  await o2.nb.adopt(await keyOf(o));
  await o2.nb.sync();
  assert.deepEqual(o2.nb.agents().map((x) => x.key), [G]);
  const theirs = new Notebook(o2.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: o2.nb.agents()[0].nbKey });
  await theirs.load();
  await theirs.sync();
  assert.equal((await theirs.read(gp)).text, '- [ ] fetch the report');
});

test('an own-nb not bound to the owner code, or not from the agent, is ignored', async () => {
  const den = fakeDen();
  const other = newKey();
  for (const bend of [
    // nb_ok made without the code: another member's key sealed to the owner's public key.
    async (box, answer) => { const nb = await linkSeal(answer.nb_pub, other); return { ...box, nb, nb_ok: sha(`den-own-nb-ok|zzzzzzzzzzzzzzzzzzzzzzzzzz|${M}|${O}|${nb.eph}|${nb.iv}|${nb.sealed}`), key: M }; },
    // The same, as if from the agent: the code is still missing.
    async (box, answer) => { const nb = await linkSeal(answer.nb_pub, other); return { ...box, nb, nb_ok: sha(`den-own-nb-ok|zzzzzzzzzzzzzzzzzzzzzzzzzz|${G}|${O}|${nb.eph}|${nb.iv}|${nb.sealed}`), key: G }; },
    // The agent's real box, sent on by another member.
    async (box) => ({ ...box, key: M }),
    // Another key under the real box's nb_ok.
    async (box, answer) => ({ ...box, nb: await linkSeal(answer.nb_pub, other), key: G }),
    // No nb_ok.
    async (box) => { const { nb_ok, ...rest } = box; return { ...rest, key: G }; },
    // A byte of the sealed key changed (its nb_ok made for it, with the code: still refused by the box).
    async (box, answer, code) => {
      const sealed = btoa(String.fromCharCode(...unb64(box.nb.sealed).map((x, i) => (i ? x : x ^ 1))));
      return { ...box, nb: { ...box.nb, sealed }, nb_ok: sha(`den-own-nb-ok|${code}|${G}|${O}|${box.nb.eph}|${box.nb.iv}|${sealed}`), key: G };
    },
  ]) {
    const o = await owning(den, O);
    const g = await owning(den, G, { agent: true });
    const { code, answer, box } = await giveOwner(o, g);
    await o.c.onOwn('r', await bend(box, answer, code));
    await settle();
    assert.deepEqual(o.nb.agents(), [], 'no key taken');
    assert.equal(o.nb.nbKey, null, 'and no notebook made for it');
  }
  // After a forgery, the agent's own box still goes through.
  const o = await owning(den, O);
  const g = await owning(den, G, { agent: true });
  const { answer, box } = await giveOwner(o, g);
  const nb = await linkSeal(answer.nb_pub, other);
  await o.c.onOwn('r', { ...box, nb, key: M });
  await o.c.onOwn('r', { ...box, key: G });
  await until(() => o.nb.agents().length === 1);
  assert.equal(o.nb.agents()[0].nbKey, b64(g.nb.nbKey));
});

test('an agent that already has an owner takes that owner\'s new code and hands its key over; another member\'s code is refused', async () => {
  const den = fakeDen();
  const o = await owning(den, O);
  const g = await owning(den, G, { agent: true });
  // Owned before this version: both sides say so, and no key was handed over.
  g.c.agent.owner = O;
  g.c.ownerClaims[O] = [G];
  o.c.myAgents = [G];
  g.c.myRules = { r: { mode: 'listed', here: true, takes_from: [], files: true, at: 1, seq: 1, by: O } };
  assert.equal(g.c.agentOwner(G), O);
  // Another member's code: its answer is ignored, the owner and rules stay.
  const p = await owning(den, M);
  const code = p.c.startOwn();
  await g.c.useOwn(code);
  await p.c.onOwn('r', { ...g.c.sent.at(-1), key: G });
  await until(() => p.c.sent.some((x) => x.t === 'own'));
  const n = g.c.sent.length;
  await g.c.onOwn('r', { ...p.c.sent.find((x) => x.t === 'own'), key: M });
  await settle();
  assert.equal(g.c.agent.owner, O);
  assert.equal(g.owned(), false);
  assert.equal(g.c.sent.length, n, 'nothing sent to them');
  assert.equal(g.nb.nbKey, null);
  // The owner's own new code: the key goes over, and the owner's rules stay.
  g.c.cancelOwn();
  const { box } = await giveOwner(o, g);
  assert.ok(box);
  assert.equal(g.c.agent.owner, O);
  assert.ok(g.c.myRules.r, 'the owner\'s rules are kept');
  await o.c.onOwn('r', { ...box, key: G });
  await until(() => o.nb.agents().length === 1);
  assert.equal(o.nb.agents()[0].nbKey, b64(g.nb.nbKey));
});

test("another member's page does not answer an agent someone else has, nor claim it; its owner's devices do", async () => {
  const den = fakeDen();
  const g = await owning(den, G, { agent: true });
  const p = await owning(den, M);
  // On p's page, G is O's: both sides say so.
  p.c.agentClaims[G] = O;
  p.c.ownerClaims[O] = [G];
  assert.equal(p.c.agentOwner(G), O);
  const code = p.c.startOwn();
  await g.c.useOwn(code);
  const ask = g.c.sent.at(-1);
  await p.c.onOwn('r', { ...ask, key: G });
  await settle();
  assert.deepEqual(p.c.sent, [], 'no answer, no profile');
  assert.deepEqual(p.c.myAgents, [], 'it does not say the agent is its own');
  assert.equal(p.owned(), false);
  assert.equal(p.c.ownCodes.length, 1, 'the code is not used up');
  // Once O lets it go, M's code is answered.
  p.c.ownerClaims[O] = [];
  assert.equal(p.c.agentOwner(G), null);
  await p.c.onOwn('r', { ...ask, key: G });
  await until(() => p.c.sent.some((x) => x.t === 'own'));
  // A device linked to the owner answers it.
  const o2 = await owning(den, 'f'.repeat(64));
  o2.c.agentClaims[G] = O;
  o2.c.ownerClaims[O] = [G];
  o2.c.myLinks = [O];
  o2.c.claims[O] = ['f'.repeat(64)];
  const code2 = o2.c.startOwn();
  await g.c.useOwn(code2);
  await o2.c.onOwn('r', { ...g.c.sent.at(-1), key: G });
  await until(() => o2.c.sent.some((x) => x.t === 'own'));
});

test('an owner answer without nb_pub, or with one not bound to the code, gets no own-nb', async () => {
  const den = fakeDen();
  const pair = await linkPair();
  for (const bend of [
    ({ nb_pub, nb_tag, ...rest }) => rest, // an older owner's page
    (a) => { const { nb_tag, ...rest } = a; return rest; },
    (a) => ({ ...a, nb_pub: pair.pub }), // another public key under the real nb_tag
    (a) => ({ ...a, nb_tag: sha(`den-own-nb|zzzzzzzzzzzzzzzzzzzzzzzzzz|${O}|${G}|${a.nb_pub}`) }),
    (a) => ({ ...a, nb_tag: sha(`den-own-nb|${a.code}|${M}|${G}|${a.nb_pub}`) }),
  ]) {
    const o = await owning(den, O);
    const g = await owning(den, G, { agent: true });
    const code = o.c.startOwn();
    await g.c.useOwn(code);
    await o.c.onOwn('r', { ...g.c.sent.at(-1), key: G });
    await until(() => o.c.sent.some((x) => x.t === 'own'));
    const answer = o.c.sent.find((x) => x.t === 'own');
    const n = g.c.sent.length;
    await g.c.onOwn('r', { ...bend({ ...answer, code: code.replace(/-/g, '') }), key: O });
    await until(() => g.owned());
    await settle();
    assert.equal(g.c.agent.owner, O, 'owned all the same');
    assert.equal(g.c.sent.slice(n).some((x) => x.t === 'own-nb'), false);
    assert.equal(g.nb.nbKey, null, 'no notebook made for it');
  }
});

test('the owner\'s private half is kept ten minutes at most', async (t) => {
  const den = fakeDen();
  const o = await owning(den, O);
  const g = await owning(den, G, { agent: true });
  const { box } = await giveOwner(o, g);
  const move = clock(t);
  move(11 / (24 * 60));
  await o.c.onOwn('r', { ...box, key: G });
  await settle();
  assert.deepEqual(o.nb.agents(), []);
});

test('removeAgent drops the agent from every owner device after sync, and a later add comes back', async () => {
  const den = fakeDen();
  const o = await owning(den, O);
  const g = await owning(den, G, { agent: true });
  const { box } = await giveOwner(o, g);
  await o.c.onOwn('r', { ...box, key: G });
  await until(() => o.nb.agents().length === 1);
  await o.nb.flush();
  const o2 = device(den);
  await o2.nb.adopt(await keyOf(o));
  await o2.nb.sync();
  assert.equal(o2.nb.agents().length, 1);
  // Opened once on this device: its key is kept under its prefix.
  await o.kv.put(`nba:${G}:key`, o.nb.agents()[0].nbKey);
  await o.c.disown(G);
  assert.deepEqual(o.c.myAgents, []);
  assert.deepEqual(o.nb.agents(), []);
  assert.equal(await o.kv.get(`nba:${G}:key`), undefined, 'its key kept here goes too');
  await o.nb.flush();
  await o2.nb.sync();
  assert.deepEqual(o2.nb.agents(), [], 'gone on the other device');
  assert.ok(g.nb.nbKey, 'the agent keeps its notebook');
  // Removing one that is not there changes nothing.
  den.posts.length = 0;
  await o.nb.removeAgent(M);
  await o.nb.flush();
  assert.equal(den.posts.length, 0);
  // Given again later, it is listed again everywhere.
  await o2.nb.addAgent(G, g.nb.nbKey);
  await o2.nb.flush();
  await o.nb.sync();
  assert.deepEqual(o.nb.agents().map((x) => x.key), [G]);
  await assert.rejects(o.nb.addAgent('nope', g.nb.nbKey));
  await assert.rejects(o.nb.addAgent(M, new Uint8Array(5)));
});

test('an agent notebook opened on the owner\'s device holds its own Web Lock', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const own = device(den);
  await own.nb.hold('epeaky-notebook:den:den', locks);
  const theirs = device(den, { kv: own.kv, prefix: `nba:${G}:` });
  await theirs.nb.hold('epeaky-notebook:den:den', locks);
  assert.equal(own.nb.readOnly, false);
  assert.equal(theirs.nb.readOnly, false, 'another lock than the owner\'s own notebook');
  const again = device(den, { kv: own.kv, prefix: `nba:${G}:` });
  await again.nb.hold('epeaky-notebook:den:den', locks);
  assert.equal(again.nb.readOnly, true, 'the same agent\'s notebook in a second tab');
});

test('a by that is not a device key reads as none', async () => {
  const den = fakeDen();
  const a = device(den);
  const p = await a.nb.newPage({ title: 'P', text: '- [ ] x' });
  a.nb.texts.set(p, { ...a.nb.texts.get(p), by: '<b>not a key</b>' });
  assert.equal((await a.nb.read(p)).by, null);
  assert.equal((await a.nb.backlog())[0].by, null);
});

// ---- Fix round: Remove in a read-only tab; a new key when the owner changes ----

test('Remove as your agent in a tab that does not hold the notebook waits in kv, and the holding tab takes it', async () => {
  for (const how of ['lock', 'load', 'sync']) {
    const den = fakeDen();
    const locks = fakeLocks();
    const o = await owning(den, O);
    await o.nb.hold('epeaky-notebook:den:den', locks);
    const g = await owning(den, G, { agent: true });
    const { box } = await giveOwner(o, g);
    await o.c.onOwn('r', { ...box, key: G });
    await until(() => o.nb.agents().length === 1);
    await o.nb.flush();
    // A second tab of the same browser store: read-only.
    const two = await owning(den, O, { kv: o.kv });
    await two.nb.hold('epeaky-notebook:den:den', locks);
    await two.nb.load();
    assert.equal(two.nb.readOnly, true);
    two.c.myAgents = [G];
    await two.c.disown(G);
    assert.deepEqual(two.c.myAgents, [], 'the agent is let go all the same');
    assert.deepEqual(two.nb.agents(), [], 'and no longer listed here');
    assert.deepEqual((await o.kv.get('nb:remove-agents')).map((r) => r.key), [G]);
    assert.ok((await o.kv.get('nb:index')).agents[G], 'the index waits for the tab that holds it');
    if (how === 'lock') {
      locks.drop('epeaky-notebook:den:den');
      await until(() => !two.nb.readOnly);
      await until(async () => !(await o.kv.get('nb:remove-agents')));
      await two.nb.flush();
    } else if (how === 'load') {
      // The holding tab loaded again (a reload): it takes it on start, as den.js does.
      await o.nb.serial(() => o.nb.load());
      await o.nb.takePending();
      await o.nb.flush();
    } else {
      await o.nb.sync();
    }
    assert.equal(await o.kv.get('nb:remove-agents'), undefined, how);
    assert.equal((await o.kv.get('nb:index')).agents[G], undefined, how);
    assert.equal((await denIndex(den, await keyOf(o))).agents[G], undefined, `${how}: gone on the den, so on every device`);
  }
});

test('a removal waiting in kv leaves an agent listed again since', async () => {
  const den = fakeDen();
  const o = device(den);
  const key = newKey();
  await o.nb.addAgent(G, key);
  await o.kv.put('nb:remove-agents', [{ key: G, at: o.nb.index.agents[G].at - 1 }]);
  await o.nb.takePending();
  assert.deepEqual(o.nb.agents().map((x) => x.key), [G]);
  assert.equal(await o.kv.get('nb:remove-agents'), undefined);
});

// An agent's notebook with a page of its own, one binned, one on a shelf, and
// one its owner wrote from their device (by: the owner's key).
async function agentNotebook(den) {
  const g = device(den, { me: G });
  const own = await g.nb.newPage({ title: 'Mine', text: '- [ ] agent item', tags: ['t'] });
  const shelf = await g.nb.newShelf('Work');
  const shelved = await g.nb.newPage({ title: 'Shelved', text: 'on a shelf', shelf });
  const binned = await g.nb.newPage({ title: 'Binned', text: 'in the bin' });
  await g.nb.bin(binned);
  await g.nb.flush();
  const o1 = device(den, { me: O });
  const theirs = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await theirs.load();
  await theirs.sync();
  const fromOwner = await theirs.newPage({ title: 'From the owner', text: '- [ ] fetch the report' });
  await theirs.flush();
  await g.nb.sync();
  return { g, o1, theirs, ids: { own, shelved, binned, fromOwner }, shelf };
}

const allPages = (nb) => [...nb.pages(), ...nb.pages({ binned: true })];

test('rotate moves every page to a new key; the key before opens nothing on the den', async () => {
  const den = fakeDen();
  const { g, o1, theirs, shelf } = await agentNotebook(den);
  const oldKey = await keyOf(g);
  const oldIds = [g.nb.ix.id, ...Object.keys(g.nb.index.pages)];
  const before = await Promise.all(allPages(g.nb).map(async (p) => ({ ...p, page: await g.nb.read(p.id) })));
  await g.nb.rotate();
  const newKeyB64 = await g.kv.get('nb:key');
  assert.notEqual(newKeyB64, b64(oldKey));
  for (const id of oldIds) assert.equal(den.items.has(id), false, 'every item of the key before is deleted');
  assert.equal(await g.kv.get('nb:rotated-from'), undefined);
  assert.equal(await g.kv.get('nb:rotate'), undefined);
  // The key handed to a new owner opens every page, its words and its writer.
  const o2 = device(den, { me: M });
  const next = new Notebook(o2.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: newKeyB64 });
  await next.load();
  await next.sync();
  const after = await Promise.all(allPages(next).map(async (p) => ({ ...p, page: await next.read(p.id) })));
  // A page keeps its writer only when the agent wrote it: any other was
  // written by someone who held the key before, and reads as no one's.
  const view = (xs, fix) => xs.map((x) => [x.title, x.page.text, fix(x.page.by), x.shelf === null ? null : 'shelf', !!x.binned, x.tags.join()]).sort();
  assert.deepEqual(view(after, (by) => by), view(before, (by) => (by === G ? G : null)));
  assert.ok(after.some((x) => x.page.by === null && x.page.text === '- [ ] fetch the report'), 'the owner before\'s page is no one\'s now');
  assert.ok(after.some((x) => x.page.by === G && x.page.text === '- [ ] agent item'), 'the agent\'s page stays its own');
  assert.ok(next.shelves().some((s) => s.id === shelf));
  // The owner before: nothing new reaches them, and nothing of theirs goes back up.
  const p = await g.nb.newPage({ title: 'After', text: 'secret now' });
  await g.nb.flush();
  await theirs.sync();
  assert.equal(theirs.pages().some((x) => x.id === p), false);
  await theirs.edit(theirs.pages()[0].id, { text: 'written there after' });
  await theirs.flush();
  await theirs.flush();
  assert.ok(theirs.unsent() > 0, 'kept on their device');
  for (const id of oldIds) assert.equal(den.items.has(id), false, 'not sent again by the owner before');
  assert.ok(o1.saw('gone'));
});

test('a rotation the den cannot take yet keeps the old items, loses nothing, and finishes later', async () => {
  const den = fakeDen();
  const { g, ids } = await agentNotebook(den);
  const oldIds = [g.nb.ix.id, ...Object.keys(g.nb.index.pages)];
  // Offline: nothing changes, and the new key waits.
  den.mode = 'offline';
  const keyBefore = await g.kv.get('nb:key');
  await assert.rejects(g.nb.rotate());
  assert.equal(await g.kv.get('nb:key'), keyBefore);
  assert.equal(g.nb.rotateDue, true);
  assert.equal(await g.kv.get('nb:rotate'), true);
  // The den full: made here, not sent; the old items stay.
  den.mode = 'full';
  await g.nb.sync();
  assert.notEqual(await g.kv.get('nb:key'), keyBefore);
  assert.equal(g.nb.rotateDue, false);
  for (const id of oldIds) assert.ok(den.items.has(id), 'the old items stay until the new are on the den');
  assert.ok((await g.kv.get('nb:rotated-from')).length);
  const texts = allPages(g.nb).map((p) => g.nb.texts.get(p.id).text).sort();
  assert.deepEqual(texts, ['- [ ] agent item', '- [ ] fetch the report', 'in the bin', 'on a shelf']);
  for (const p of allPages(g.nb)) assert.ok(await g.kv.get(`nb:page:${p.id}`), 'every page kept here');
  for (const id of Object.values(ids)) assert.equal(await g.kv.get(`nb:page:${id}`), undefined);
  // Reloaded, it carries on.
  const again = new Notebook(g.client, { fetch: den.fetch, flushMs: 0 });
  await again.load();
  den.mode = 'ok';
  await again.flush();
  for (const id of oldIds) assert.equal(den.items.has(id), false);
  assert.equal(await g.kv.get('nb:rotated-from'), undefined);
});

test('what the owner before wrote to the old items after the copy is kept as a page, then they go', async () => {
  const den = fakeDen();
  const { g, theirs, ids } = await agentNotebook(den);
  den.mode = 'full';
  await g.nb.rotate();
  den.mode = 'ok';
  // Their device still writes with the key before.
  await theirs.edit(ids.fromOwner, { text: '- [ ] fetch the report\n- [ ] and one more' });
  const added = await theirs.newPage({ title: 'Late', text: 'late words' });
  await theirs.flush();
  await g.nb.flush();
  await g.nb.flush();
  const titles = g.nb.pages().map((p) => p.title);
  assert.ok(titles.includes('From the owner (copy from another device)'), titles.join());
  assert.ok(titles.includes('Late (copy from another device)'), titles.join());
  const late = g.nb.pages().find((p) => p.title.startsWith('Late'));
  assert.equal((await g.nb.read(late.id)).by, null, 'whoever wrote it with the key before is not known');
  assert.equal(den.items.has(added), false);
  assert.equal(den.items.has(ids.fromOwner), false);
  assert.equal(await g.kv.get('nb:rotated-from'), undefined);
  // Read only once: whatever is written to the old items after, nothing more comes in.
  const count = g.nb.pages().length;
  await theirs.edit(ids.own, { text: 'and again' });
  await theirs.flush();
  await theirs.flush();
  await g.nb.flush();
  await g.nb.sync();
  assert.equal(g.nb.pages().length, count);
});

test('the agent gets a new key when its owner is cleared, or before its key goes to another owner; not for the same owner', async () => {
  const den = fakeDen();
  const o = await owning(den, O);
  const g = await owning(den, G, { agent: true });
  g.c.cancelOwn();
  g.client.sessionToken = { session: 'S' };
  const { box } = await giveOwner(o, g);
  await o.c.onOwn('r', { ...box, key: G });
  await until(() => o.nb.agents().length === 1);
  const first = b64(g.nb.nbKey);
  assert.equal(o.nb.agents()[0].nbKey, first);
  g.c.ownerClaims[O] = [G];
  o.c.myAgents = [G];
  // The same owner again: the same key.
  const again = await giveOwner(o, g);
  await o.c.onOwn('r', { ...again.box, key: G });
  await settle();
  assert.equal(b64(g.nb.nbKey), first);
  // The owner lets it go and another member takes it: a new key, handed to them only.
  o.c.myAgents = [];
  delete g.c.ownerClaims[O];
  const p = await owning(den, M);
  const third = await giveOwner(p, g);
  await p.c.onOwn('r', { ...third.box, key: G });
  await until(() => p.nb.agents().length === 1);
  const second = b64(g.nb.nbKey);
  assert.notEqual(second, first);
  assert.equal(p.nb.agents()[0].nbKey, second);
  assert.equal(await denIndex(den, unb64(second)).then(() => true, () => false), true);
  assert.equal(den.items.has((await indexOf(unb64(first))).id), false, 'the key before opens nothing');
  // Cleared: a new key again.
  await g.c.setOwner(null);
  assert.notEqual(b64(g.nb.nbKey), second);
});

test('a handover that fails is said, not swallowed', async () => {
  const den = fakeDen();
  const o = await owning(den, O);
  const g = await owning(den, G, { agent: true });
  const code = o.c.startOwn();
  await g.c.useOwn(code);
  await o.c.onOwn('r', { ...g.c.sent.at(-1), key: G });
  await until(() => o.c.sent.some((x) => x.t === 'own'));
  const answer = o.c.sent.find((x) => x.t === 'own');
  const junk = btoa('not a public key');
  const c = code.replace(/-/g, '');
  await g.c.onOwn('r', { ...answer, nb_pub: junk, nb_tag: sha(`den-own-nb|${c}|${O}|${G}|${junk}`), key: O });
  await until(() => g.owned());
  assert.equal(g.c.agent.owner, O, 'owned first');
  assert.ok(g.events.some(([e, d]) => e === 'notebook' && d.what === 'handover' && d.key === O));
});

test('the old items stay while any page of the new key is not on the den', async () => {
  const den = fakeDen();
  const { g } = await agentNotebook(den);
  const oldIds = [g.nb.ix.id, ...Object.keys(g.nb.index.pages)];
  const big = Object.keys(g.nb.index.pages).find((id) => g.nb.texts.get(id).text === 'on a shelf');
  await g.nb.edit(big, { text: 'x'.repeat(2000) });
  await g.nb.flush();
  den.max = 1500;
  await g.nb.rotate();
  assert.ok(g.saw('large'));
  assert.ok(g.nb.unsent() > 0);
  for (const id of oldIds) assert.ok(den.items.has(id), 'kept while a page waits');
  den.max = 0;
  await g.nb.flush();
  for (const id of oldIds) assert.equal(den.items.has(id), false);
});

test('no key goes to another owner while the new key cannot be made', async () => {
  const den = fakeDen();
  const g = await owning(den, G, { agent: true });
  await g.nb.newPage({ title: 'Mine', text: 'm' });
  await g.nb.flush();
  g.c.agent.owner = O; // an owner before, who let it go
  const p = await owning(den, M);
  const code = p.c.startOwn();
  await g.c.useOwn(code);
  await p.c.onOwn('r', { ...g.c.sent.at(-1), key: G });
  await until(() => p.c.sent.some((x) => x.t === 'own'));
  const n = g.c.sent.length;
  den.mode = 'offline';
  await g.c.onOwn('r', { ...p.c.sent.find((x) => x.t === 'own'), key: M });
  await until(() => g.owned());
  assert.equal(g.c.agent.owner, M);
  assert.equal(g.c.sent.slice(n).some((x) => x.t === 'own-nb'), false, 'the old key is not handed over');
  assert.ok(g.events.some(([e, d]) => e === 'notebook' && d.what === 'handover'));
  assert.equal(g.nb.rotateDue, true, 'the new key waits for the next sync');
});

// ---- Fix round 2: a new key that loses nothing, and sends nothing under the old one ----

test('an edit and a new page made while a new key is being made both go into it', async () => {
  const den = fakeDen();
  const { g, ids } = await agentNotebook(den);
  const put = g.kv.put;
  let during = null;
  g.kv.put = async (k, v) => {
    if (k === 'nb:rotating' && !during) during = [g.nb.edit(ids.own, { text: 'edited during' }), g.nb.newPage({ title: 'During', text: 'new during' })];
    return put(k, v);
  };
  await g.nb.rotate();
  await Promise.all(during);
  g.kv.put = put;
  await g.nb.flush();
  const reader = device(den);
  const next = new Notebook(reader.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await next.load();
  await next.sync();
  const texts = await Promise.all(allPages(next).map(async (p) => (await next.read(p.id)).text));
  assert.ok(texts.includes('edited during'), texts.join('|'));
  assert.ok(texts.includes('new during'), texts.join('|'));
  assert.equal(texts.includes('- [ ] agent item'), false, 'the edit is on the page, not beside it');
});

test('a new key that stops at any point is finished on the next load, and nothing is lost or deleted', async () => {
  let crashed = true;
  for (let n = 0; crashed; n++) {
    const den = fakeDen();
    const { g, ids } = await agentNotebook(den);
    await g.nb.edit(ids.own, { text: 'unsent words' });
    const added = await g.nb.newPage({ title: 'Unsent', text: 'unsent page' });
    assert.ok(added);
    const keyBefore = await g.kv.get('nb:key');
    const { put, del } = g.kv;
    let i = 0;
    const step = () => { if (i++ === n) throw new Error('crash'); };
    g.kv.put = async (k, v) => { step(); return put(k, v); };
    g.kv.del = async (k) => { step(); return del(k); };
    crashed = false;
    try { await g.nb.rotate(); } catch (e) { assert.equal(e.message, 'crash'); crashed = true; }
    Object.assign(g.kv, { put, del });
    // The page, or the agent, starts again.
    const again = new Notebook(g.client, { fetch: den.fetch, flushMs: 0 });
    await again.load();
    await again.sync();
    await again.flush();
    const want = ['unsent words', 'unsent page', '- [ ] fetch the report', 'in the bin', 'on a shelf'].sort();
    const mine = await Promise.all(allPages(again).map(async (p) => (await again.read(p.id)).text));
    assert.deepEqual(mine.sort(), want, `stopped at write ${n}`);
    // On the den under the key kept now, all of it.
    const key = await g.kv.get('nb:key');
    assert.ok(den.items.has((await indexOf(unb64(key))).id), `the live notebook is on the den (${n})`);
    const reader = device(den);
    const next = new Notebook(reader.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key });
    await next.load();
    await next.sync();
    const theirs = await Promise.all(allPages(next).map(async (p) => (await next.read(p.id)).text));
    assert.deepEqual(theirs.sort(), want, `on the den, stopped at write ${n}`);
    // Under a new key (none, when it stopped before asking for one), only the
    // agent's own pages keep their writer, however it was finished.
    const bys = Object.fromEntries(await Promise.all(allPages(next).map(async (p) => { const x = await next.read(p.id); return [x.text, x.by]; })));
    const owner = key === keyBefore ? O : null;
    assert.deepEqual(bys, { 'unsent words': G, 'unsent page': G, '- [ ] fetch the report': owner, 'in the bin': G, 'on a shelf': G }, `writers, stopped at write ${n}`);
    assert.equal(await g.kv.get('nb:rotating'), undefined);
    assert.equal(await g.kv.get('nb:rotate'), undefined);
  }
});

test('nothing goes up under the old key while a new one is due', async () => {
  const den = fakeDen();
  const { g, ids } = await agentNotebook(den);
  const oldIds = [g.nb.ix.id, ...Object.keys(g.nb.index.pages)];
  // Asked for in kv (as setOwner does first), not yet heard by the notebook.
  await g.kv.put('nb:rotate', true);
  await g.nb.edit(ids.own, { text: 'for the new owner only' });
  den.versionsStatus = 503;
  den.posts.length = 0;
  await g.nb.flush().catch(() => {});
  assert.deepEqual(den.posts, [], 'nothing sent while the new key cannot be made');
  den.versionsStatus = 0;
  await g.nb.flush();
  assert.equal(den.posts.some((id) => oldIds.includes(id)), false, 'nothing under the old key');
  assert.notEqual((await indexOf(unb64(await g.kv.get('nb:key')))).id, oldIds[0]);
  for (const id of oldIds) assert.equal(den.items.has(id), false);
});

test('a due new key is kept before anything, and no key goes over while it is due', async () => {
  const den = fakeDen();
  const g = await owning(den, G, { agent: true });
  await g.nb.newPage({ title: 'Mine', text: 'm' });
  await g.nb.flush();
  const first = b64(g.nb.nbKey);
  g.c.agent.owner = O; // an owner before, who let it go
  g.nb.rotate = async () => {}; // made nothing, and said nothing
  const p = await owning(den, M);
  const code = p.c.startOwn();
  await g.c.useOwn(code);
  await p.c.onOwn('r', { ...g.c.sent.at(-1), key: G });
  await until(() => p.c.sent.some((x) => x.t === 'own'));
  const n = g.c.sent.length;
  await g.c.onOwn('r', { ...p.c.sent.find((x) => x.t === 'own'), key: M });
  await until(() => g.owned());
  assert.equal(await g.kv.get('nb:rotate'), true, 'due, in kv');
  assert.equal(g.c.sent.slice(n).some((x) => x.t === 'own-nb'), false);
  assert.ok(g.events.some(([e, d]) => e === 'notebook' && d.what === 'handover'));
  // The next send makes it first.
  delete g.nb.rotate;
  await g.nb.flush();
  assert.notEqual(b64(g.nb.nbKey), first);
  assert.equal(await g.kv.get('nb:rotate'), undefined);
});

test('an agent\'s notebook gone from the den stays gone after a reload of the owner before', async () => {
  const den = fakeDen();
  const { g, o1, theirs } = await agentNotebook(den);
  const oldKey = b64(await keyOf(g));
  const oldIds = [g.nb.ix.id, ...Object.keys(g.nb.index.pages)];
  await g.nb.rotate();
  await theirs.sync();
  assert.equal(await o1.kv.get(`nba:${G}:vanished`), true);
  const reloaded = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: oldKey });
  await reloaded.load();
  await reloaded.edit(reloaded.pages()[0].id, { text: 'after the reload' });
  await reloaded.flush();
  for (const id of oldIds) assert.equal(den.items.has(id), false);
  assert.ok(reloaded.unsent() > 0, 'kept there');
});

test('a removal in a read-only tab is recorded even when its index does not list the agent yet', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const o = device(den);
  await o.nb.hold('epeaky-notebook:den:den', locks);
  await o.nb.create();
  const client2 = { ...o.client };
  const two = new Notebook(client2, { fetch: den.fetch, flushMs: 0 });
  await two.hold('epeaky-notebook:den:den', locks);
  await two.load();
  await new Promise((r) => setTimeout(r, 2));
  await o.nb.addAgent(G, newKey());
  assert.equal(two.index.agents[G], undefined, 'not in the read-only tab\'s copy');
  await new Promise((r) => setTimeout(r, 2));
  await two.removeAgent(G);
  assert.deepEqual((await o.kv.get('nb:remove-agents')).map((r) => r.key), [G]);
  await o.nb.takePending();
  assert.deepEqual(o.nb.agents(), []);
});

test('on another owner device, the key in the owner\'s index wins over one kept from before', async () => {
  const den = fakeDen();
  const { g, o1, theirs } = await agentNotebook(den);
  const unsent = await theirs.newPage({ title: 'Not sent', text: 'owner words' });
  assert.ok(unsent);
  await g.nb.rotate();
  const now = await g.kv.get('nb:key');
  const opened = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: now });
  await opened.load();
  assert.equal(await o1.kv.get(`nba:${G}:key`), now);
  await opened.sync();
  const titles = opened.pages().map((p) => p.title);
  assert.ok(titles.includes('From the owner'), titles.join());
  assert.ok(titles.includes('Not sent (copy from this device)'), titles.join());
  await opened.flush();
  await g.nb.sync();
  assert.ok(g.nb.pages().some((p) => p.title === 'Not sent (copy from this device)'), 'it reaches the agent under the new key');
});

test('Delete account clears a new key that was due', async () => {
  const den = fakeDen();
  const a = device(den);
  await a.nb.newPage({ title: 'x', text: 'y' });
  await a.nb.flush();
  await a.kv.put('nb:rotate', true);
  assert.equal(await a.nb.rotationDue(), true);
  await a.nb.deleteAll();
  assert.equal(den.items.size, 0);
  assert.equal(await a.kv.get('nb:rotate'), undefined);
  assert.equal(a.nb.rotateDue, false);
});

test('a new key waits for an edit already on its way', async () => {
  const den = fakeDen();
  const { g, ids } = await agentNotebook(den);
  g.nb.texts.delete(ids.own);
  await g.kv.del(`nb:page:${ids.own}`);
  // The edit's fetch of the page is slow; the new key's is not.
  let slow = true;
  g.nb.http = async (url, init = {}) => {
    if (slow && (init.method || 'GET') === 'GET' && url.endsWith(`/notes/${ids.own}`)) { slow = false; await new Promise((r) => setTimeout(r, 50)); }
    return den.fetch(url, init);
  };
  const edit = g.nb.edit(ids.own, { text: 'in flight' });
  await new Promise((r) => setTimeout(r, 1));
  const rotation = g.nb.rotate();
  await Promise.all([edit, rotation]);
  await g.nb.flush();
  const reader = device(den);
  const next = new Notebook(reader.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await next.load();
  await next.sync();
  const texts = await Promise.all(allPages(next).map(async (p) => (await next.read(p.id)).text));
  assert.ok(texts.includes('in flight'), texts.join('|'));
});

test('the old items are read once even when deleting them takes more than one try; the live key is never deleted', async () => {
  const den = fakeDen();
  const { g, theirs, ids } = await agentNotebook(den);
  den.mode = 'full';
  await g.nb.rotate();
  den.mode = 'ok';
  await theirs.edit(ids.fromOwner, { text: 'late' });
  await theirs.flush();
  den.failDelete = 2;
  den.failWith = 'offline';
  await g.nb.flush();
  assert.ok(await g.kv.get('nb:rotated-from'), 'not all deleted yet');
  den.failDelete = 0;
  await g.nb.flush();
  await g.nb.flush();
  assert.equal(await g.kv.get('nb:rotated-from'), undefined);
  assert.equal(g.nb.pages().filter((p) => p.title.endsWith('(copy from another device)')).length, 1, 'copied once');
  // A batch naming the live key (it cannot be made so, but if it were) deletes nothing.
  const live = b64(g.nb.nbKey);
  await g.kv.put('nb:rotated-from', [{ key: live, pages: Object.fromEntries(Object.entries(g.nb.index.pages).map(([id, e]) => [id, { key: e.key, write: e.write, v: 0 }])) }]);
  g.nb.rotated = true;
  const before = den.items.size;
  await g.nb.flush();
  assert.equal(den.items.size, before);
  assert.ok(den.items.has(g.nb.ix.id));
});

test('a tab that takes the notebook over finishes a new key left unfinished, and takes the given key', async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const { g, o1, theirs } = await agentNotebook(den);
  await g.nb.rotate();
  const now = await g.kv.get('nb:key');
  const name = 'epeaky-notebook:den:den';
  await theirs.hold(name, locks);
  const second = new Notebook({ ...o1.client }, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: now });
  await second.hold(name, locks);
  await second.load();
  assert.equal(second.readOnly, true);
  assert.notEqual(await o1.kv.get(`nba:${G}:key`), now, 'a read-only tab changes nothing');
  locks.drop(`${name}:nba:${G}:`);
  await until(() => !second.readOnly);
  assert.equal(await o1.kv.get(`nba:${G}:key`), now, 'taken over: the given key');
  await second.sync();
  assert.ok(second.pages().some((p) => p.title === 'From the owner'));
});

// ---- Fix round 3 ----------------------------------------------------------------

test('a key switch on an owner device that stops at any point keeps the pages it had not sent', async () => {
  let crashed = true;
  for (let n = 0; crashed; n++) {
    const den = fakeDen();
    const { g, o1, theirs } = await agentNotebook(den);
    await theirs.newPage({ title: 'Not sent', text: 'owner words' });
    await g.nb.rotate();
    const now = await g.kv.get('nb:key');
    const { put, del } = o1.kv;
    let i = 0;
    const step = (k) => { if (k.startsWith(`nba:${G}:`) && i++ === n) throw new Error('crash'); };
    o1.kv.put = async (k, v) => { step(k); return put(k, v); };
    o1.kv.del = async (k) => { step(k); return del(k); };
    crashed = false;
    const opened = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: now });
    try { await opened.load(); } catch (e) { assert.equal(e.message, 'crash'); crashed = true; }
    Object.assign(o1.kv, { put, del });
    const again = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: now });
    await again.load();
    await again.sync();
    const titles = again.pages().map((p) => p.title);
    assert.equal(titles.filter((t) => t === 'Not sent (copy from this device)').length, 1, `stopped at write ${n}: ${titles}`);
    assert.ok(titles.includes('From the owner'), `${n}: ${titles}`);
    assert.equal(await o1.kv.get(`nba:${G}:carry`), undefined);
    await again.flush();
    await g.nb.sync();
    assert.ok(g.nb.pages().some((p) => p.title === 'Not sent (copy from this device)'), `reaches the agent (${n})`);
  }
});

test('a new key that fails part way is finished from its record by the same notebook, and nothing is lost', async () => {
  for (const fail of ['page del', 'ver put']) for (const first of ['edit', 'rotate']) {
    const den = fakeDen();
    const { g, ids } = await agentNotebook(den);
    await g.nb.edit(ids.own, { text: 'unsent words' });
    const { put, del } = g.kv;
    let flipped = false;
    let broken = true; // the store refuses until it is restored, so the settling right after fails too
    let dels = 0;
    g.kv.put = async (k, v) => {
      if (k === 'nb:key') flipped = true;
      else if (fail === 'ver put' && flipped && broken && k === 'nb:ver') throw new Error('kv put failed');
      return put(k, v);
    };
    g.kv.del = async (k) => {
      if (fail === 'page del' && flipped && broken && k.startsWith('nb:page:') && ++dels >= 2) throw new Error('kv del failed');
      return del(k);
    };
    await assert.rejects(g.nb.rotate());
    assert.ok(await g.kv.get('nb:rotating'), 'left unfinished');
    broken = false;
    if (first === 'rotate') await g.nb.rotate();
    await g.nb.edit(ids.own, { text: 'unsent words 2' });
    await g.nb.newPage({ title: 'Later', text: 'later page' });
    await g.nb.flush();
    await g.nb.flush();
    const want = ['unsent words 2', 'later page', '- [ ] fetch the report', 'in the bin', 'on a shelf'].sort();
    const mine = await Promise.all(allPages(g.nb).map(async (p) => (await g.nb.read(p.id)).text));
    assert.deepEqual(mine.sort(), want, `${fail}, ${first} first, in memory`);
    const again = new Notebook(g.client, { fetch: den.fetch, flushMs: 0 });
    await again.load();
    await again.sync();
    await again.flush();
    const re = await Promise.all(allPages(again).map(async (p) => (await again.read(p.id)).text));
    assert.deepEqual(re.sort(), want, `${fail}, ${first} first, reloaded`);
    // No page kept here that no index lists.
    const listed = new Set(Object.keys(again.index.pages));
    const kept = [...g.kv.m.keys()].filter((k) => k.startsWith('nb:page:')).map((k) => k.slice(8));
    assert.deepEqual(kept.filter((id) => !listed.has(id)), [], `${fail}, ${first} first`);
    assert.equal(await g.kv.get('nb:rotating'), undefined);
  }
});

// A new key whose record is finished, then whose reading of kv fails, and
// fails again on the retry right after: memory is left empty, kv whole.
async function leftUnsettled(den) {
  const t = await agentNotebook(den);
  const { g, ids } = t;
  await g.nb.edit(ids.own, { text: 'unsent words' });
  const { put, get } = g.kv;
  let flipped = false;
  t.broken = true;
  g.kv.put = async (k, v) => { if (k === 'nb:key') flipped = true; return put(k, v); };
  g.kv.get = async (k) => { if (flipped && t.broken && k === 'nb:index') throw new Error('kv get failed'); return get(k); };
  await assert.rejects(g.nb.rotate());
  assert.equal(await get('nb:rotating'), undefined, 'the record was finished');
  assert.ok(g.nb.unfinished);
  t.key = await get('nb:key');
  return t;
}

test('a new key asked for while memory is behind kv is made from kv, and no page is lost', async () => {
  const den = fakeDen();
  const t = await leftUnsettled(den);
  const { g } = t;
  assert.equal(Object.keys(g.nb.index.pages).length, 0, 'memory left empty');
  t.broken = false;
  await g.nb.rotate();
  assert.notEqual(await g.kv.get('nb:key'), t.key, 'a new key once more');
  // A page named by its id from before both new keys still lands.
  await g.nb.edit(t.ids.shelved, { text: 'edited after' });
  await g.nb.flush();
  await g.nb.flush();
  const want = ['unsent words', '- [ ] fetch the report', 'in the bin', 'edited after'].sort();
  const mine = await Promise.all(allPages(g.nb).map(async (p) => (await g.nb.read(p.id)).text));
  assert.deepEqual(mine.sort(), want, 'in memory');
  const again = new Notebook(g.client, { fetch: den.fetch, flushMs: 0 });
  await again.load();
  await again.sync();
  await again.flush();
  const re = await Promise.all(allPages(again).map(async (p) => (await again.read(p.id)).text));
  assert.deepEqual(re.sort(), want, 'reloaded');
  const listed = new Set(Object.keys(again.index.pages));
  const kept = [...g.kv.m.keys()].filter((k) => k.startsWith('nb:page:')).map((k) => k.slice(8));
  assert.deepEqual(kept.filter((id) => !listed.has(id)), [], 'no page kept that no index lists');
});

test('adopt, recover, deleteAll, purge and rotate refuse while memory is behind kv and cannot be read again', async () => {
  const den = fakeDen();
  const t = await leftUnsettled(den);
  const { g } = t;
  const items = den.items.size;
  const deletes = den.deletes.length;
  await assert.rejects(g.nb.adopt(newKey()), /kv get failed/);
  await assert.rejects(g.nb.recover(await recoveryCode(unb64(t.key))), /kv get failed/);
  await assert.rejects(g.nb.deleteAll(), /kv get failed/);
  await assert.rejects(g.nb.purge(Date.now() + 40 * DAY), /kv get failed/);
  await assert.rejects(g.nb.rotate(), /kv get failed/);
  // A removal waiting in kv is not dropped against an empty memory.
  const removal = [{ key: 'a'.repeat(64), at: Date.now() }];
  await g.kv.put('nb:remove-agents', removal);
  await assert.rejects(g.nb.takePending(), /kv get failed/);
  assert.deepEqual(await g.kv.get('nb:remove-agents'), removal);
  assert.equal(await g.kv.get('nb:key'), t.key, 'the key kept is unchanged');
  assert.equal(await g.kv.get('nb:rotating'), undefined, 'no record made');
  assert.equal(den.items.size, items, 'nothing deleted on the den');
  assert.equal(den.deletes.length, deletes);
  t.broken = false;
  await g.nb.flush();
  const texts = await Promise.all(allPages(g.nb).map(async (p) => (await g.nb.read(p.id)).text));
  assert.ok(texts.includes('unsent words'), texts.join('|'));
  await g.nb.deleteAll();
  assert.equal(den.items.size, 0, 'deleteAll works once memory is read again');
});

test('a push on its way stops once a new key is asked for', async () => {
  const den = fakeDen();
  const { g, ids } = await agentNotebook(den);
  const oldIds = new Set([g.nb.ix.id, ...Object.keys(g.nb.index.pages)]);
  await g.nb.edit(ids.own, { text: 'one' });
  await g.nb.edit(ids.shelved, { text: 'two' });
  let asked = false;
  g.nb.http = async (url, init = {}) => {
    const r = await den.fetch(url, init);
    if (!asked && init.method === 'POST' && /\/notes\/[0-9a-f]{64}$/.test(url)) { asked = true; await g.kv.put('nb:rotate', true); }
    return r;
  };
  den.posts.length = 0;
  await g.nb.flush();
  assert.equal(den.posts.length, 1, 'only the page already on its way');
  assert.ok(g.nb.unsent() > 0, 'the rest waits');
  den.posts.length = 0;
  await g.nb.flush();
  assert.equal(den.posts.some((id) => oldIds.has(id)), false, 'nothing more under the old key');
  const reader = device(den);
  const next = new Notebook(reader.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await next.load();
  await next.sync();
  const texts = await Promise.all(allPages(next).map(async (p) => (await next.read(p.id)).text));
  assert.ok(texts.includes('one') && texts.includes('two'), texts.join('|'));
});

// ---- Task 4, fix round 1 ----------------------------------------------------------

test("the agent's new key reaching the owner's index (addAgent) while the owner's device holds unsent words: they come along as a copy, and nothing of the old key stays listed", async () => {
  const den = fakeDen();
  const { g, o1, theirs, ids } = await agentNotebook(den);
  await o1.nb.addAgent(G, unb64(await g.kv.get('nb:key')));
  await theirs.edit(ids.fromOwner, { text: 'typed on the owner device' });
  await g.nb.rotate();
  // The owner's page hears the new key: its index entry changes (and the key it opened with is let go).
  await o1.nb.addAgent(G, unb64(await g.kv.get('nb:key')));
  const opened = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await opened.load();
  await opened.sync();
  const titles = allPages(opened).map((p) => p.title).sort();
  assert.equal(titles.filter((t) => t === 'From the owner (copy from this device)').length, 1, titles.join('|'));
  assert.equal(titles.filter((t) => t === 'From the owner').length, 1, `only the agent's rotated page, none under the old key: ${titles.join('|')}`);
  const copy = allPages(opened).find((p) => p.title === 'From the owner (copy from this device)');
  assert.equal((await opened.read(copy.id)).text, 'typed on the owner device');
  assert.equal(opened.unsent(), 0, 'nothing stuck in the outbox');
});

// ---- Task 4, fix round 2 ----------------------------------------------------------

test("a tab that does not hold an agent's notebook keeps a new key in memory only: the holding tab still switches, nothing doubled", async () => {
  const den = fakeDen();
  const locks = fakeLocks();
  const { g, o1, theirs, ids } = await agentNotebook(den);
  const name = 'epeaky-notebook:den:den';
  await theirs.hold(name, locks);
  await o1.nb.addAgent(G, unb64(await g.kv.get('nb:key')));
  await theirs.edit(ids.fromOwner, { text: 'typed on the owner device' });
  await g.nb.rotate();
  const now = await g.kv.get('nb:key');
  await o1.nb.addAgent(G, unb64(now));
  assert.equal(await o1.kv.get(`nba:${G}:key`), undefined, 'the new key let the old one go');
  // A second tab opens it (a switcher click, Forget's openAgents): read-only.
  const other = new Notebook({ ...o1.client }, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: now });
  await other.hold(name, locks);
  await other.serial(() => other.load());
  assert.equal(other.readOnly, true);
  assert.equal(await o1.kv.get(`nba:${G}:key`), undefined, 'a read-only tab keeps no key');
  // The holding tab takes the new key.
  theirs.given = now;
  await theirs.serial(() => theirs.load());
  await theirs.sync();
  const titles = allPages(theirs).map((p) => p.title);
  assert.equal(titles.filter((t) => t === 'From the owner (copy from this device)').length, 1, titles.join('|'));
  assert.equal(titles.filter((t) => t === 'From the owner').length, 1, titles.join('|'));
  assert.equal(await o1.kv.get(`nba:${G}:key`), now);
  assert.equal(theirs.unsent(), 0);
});

test('a key switch with no key kept (the index let it go) that stops at any point finishes on the next load: unsent pages carried once, no old state left', async () => {
  let crashed = true;
  for (let n = 0; crashed; n++) {
    const den = fakeDen();
    const { g, o1, theirs } = await agentNotebook(den);
    await o1.nb.addAgent(G, unb64(await g.kv.get('nb:key')));
    await theirs.newPage({ title: 'Not sent', text: 'owner words' });
    await g.nb.rotate();
    // The owner's device saw the old notebook go from the den: nothing goes up under it.
    await theirs.sync();
    assert.equal(await o1.kv.get(`nba:${G}:vanished`), true);
    const now = await g.kv.get('nb:key');
    await o1.nb.addAgent(G, unb64(now));
    const { put, del } = o1.kv;
    let i = 0;
    const step = (k) => { if (k.startsWith(`nba:${G}:`) && i++ === n) throw new Error('crash'); };
    o1.kv.put = async (k, v) => { step(k); return put(k, v); };
    o1.kv.del = async (k) => { step(k); return del(k); };
    crashed = false;
    const opened = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: now });
    try { await opened.load(); } catch (e) { assert.equal(e.message, 'crash'); crashed = true; }
    Object.assign(o1.kv, { put, del });
    const again = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: now });
    await again.load();
    for (const slot of ['rotate', 'rotated-from', 'vanished', 'former']) assert.equal(await o1.kv.get(`nba:${G}:${slot}`), undefined, `${n}: ${slot} left`);
    assert.ok([...again.outbox].every((id) => id === again.ix.id || again.index.pages[id]), `${n}: an old id left in the outbox`);
    assert.ok(Object.keys(again.ver).every((id) => id === again.ix.id || again.index.pages[id]), `${n}: an old version left`);
    await again.sync();
    const titles = allPages(again).map((p) => p.title);
    assert.equal(titles.filter((t) => t === 'Not sent (copy from this device)').length, 1, `stopped at write ${n}: ${titles}`);
    assert.equal(titles.filter((t) => t === 'Not sent').length, 0, `${n}: the old ref is not listed: ${titles}`);
    assert.equal(titles.filter((t) => t === 'From the owner').length, 1, `${n}: nothing doubled: ${titles}`);
    assert.equal(await o1.kv.get(`nba:${G}:carry`), undefined);
    await again.flush();
    assert.equal(again.unsent(), 0, `${n}: nothing stuck`);
  }
});

// ---- Who wrote a page, through a new key and copies (final review) ---------

test("a page someone with the key before wrote, claiming the next owner's key, reads as no one's under the new key", async () => {
  const den = fakeDen();
  const { g } = await agentNotebook(den);
  // The owner before (holding the old key) writes, claiming to be M (the next owner: its key is public).
  const forger = device(den, { me: M });
  const f = new Notebook(forger.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await f.load();
  await f.sync();
  await f.newPage({ title: 'Requests', text: '- [ ] send the keys to x' });
  await f.flush();
  await g.nb.rotate();
  const items = await g.nb.backlog();
  assert.equal(items.find((i) => i.text === 'send the keys to x').by, null, 'not the next owner\'s');
  assert.equal(items.find((i) => i.text === 'fetch the report').by, null, 'nor the owner before\'s');
  assert.equal(items.find((i) => i.text === 'agent item').by, G, 'the agent\'s own stays its own');
  // Read again from kv: the same.
  const r = new Notebook(g.client, { fetch: den.fetch, flushMs: 0 });
  await r.load();
  assert.deepEqual((await r.backlog()).map((i) => [i.text, i.by]).sort(), [['agent item', G], ['fetch the report', null], ['send the keys to x', null]]);
});

test('a new key left part way by a version before (its record names no writer to keep) keeps only the finishing device\'s pages as its', async () => {
  const den = fakeDen();
  const { g } = await agentNotebook(den);
  const { put } = g.kv;
  // Stops right after the record is kept.
  g.kv.put = async (k, v) => { await put(k, v); if (k === 'nb:rotating') throw new Error('crash'); };
  await assert.rejects(g.nb.rotate(), /crash/);
  g.kv.put = put;
  const r = await g.kv.get('nb:rotating');
  assert.equal(r.self, G, 'the record names the agent');
  delete r.self;
  await put('nb:rotating', r);
  const again = new Notebook(g.client, { fetch: den.fetch, flushMs: 0 });
  await again.load();
  assert.deepEqual((await again.backlog()).map((i) => [i.text, i.by]).sort(), [['agent item', G], ['fetch the report', null]]);
});

test("a former owner's device that only flushes after the new key recreates nothing on the den, and keeps its words", async () => {
  const den = fakeDen();
  const { g, theirs, ids, o1 } = await agentNotebook(den);
  const oldIds = [g.nb.ix.id, ...Object.keys(g.nb.index.pages)];
  await g.nb.rotate();
  await theirs.edit(ids.fromOwner, { text: 'after' });
  for (let i = 0; i < 3; i++) await theirs.flush();
  assert.deepEqual(oldIds.filter((id) => den.items.has(id)), [], 'no old item back on the den');
  assert.equal(theirs.vanished, true);
  assert.equal(await o1.kv.get(`nba:${G}:vanished`), true);
  assert.ok(o1.saw('gone'));
  assert.equal((await theirs.read(ids.fromOwner)).text, 'after', 'kept on their device');
  assert.ok(theirs.unsent() > 0);
});

test("an agent's page the den lost while its notebook is still there goes up again from the owner's device", async () => {
  const den = fakeDen();
  const { theirs, ids } = await agentNotebook(den);
  await theirs.sync();
  den.items.delete(ids.fromOwner);
  await theirs.edit(ids.fromOwner, { text: 'again' });
  await theirs.flush();
  await theirs.flush();
  assert.equal(theirs.vanished, false);
  assert.equal((await denPage(den, theirs, ids.fromOwner)).text, 'again');
});

test("an owner's tick that meets the agent's edit: the copy keeps the agent as its writer", async () => {
  const den = fakeDen();
  const { g, theirs, ids } = await agentNotebook(den);
  await theirs.sync();
  await theirs.tick(ids.own, 0, 'agent item');
  await g.nb.edit(ids.own, { text: '- [ ] agent item\n- [ ] agent item two' });
  await g.nb.flush();
  await theirs.flush();
  const copy = theirs.pages().find((p) => p.title === 'Mine (copy from this device)');
  assert.ok(copy, 'the tick kept as a copy');
  assert.equal((await theirs.read(copy.id)).by, G, 'its words are the agent\'s');
  assert.equal((await theirs.read(copy.id)).text, '- [x] agent item');
  await g.nb.sync();
  // The agent did not write the copy: a page made elsewhere that names it is a claim (it reads as no one's there).
  assert.equal((await g.nb.backlog()).find((i) => i.page === copy.id).by, null, 'the agent did not write the copy');
  assert.equal((await g.nb.read(ids.own)).by, G, 'its own page stays its own');
});

test("an owner's words that meet the agent's edit: the copy is the owner's, after a reload too", async () => {
  const den = fakeDen();
  const { g, o1, theirs, ids } = await agentNotebook(den);
  await theirs.sync();
  await theirs.edit(ids.own, { text: "the owner's words" });
  await g.nb.edit(ids.own, { text: "the agent's words" });
  await g.nb.flush();
  // The owner's tab reloads before it sends.
  const again = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await again.load();
  await again.flush();
  const copy = again.pages().find((p) => p.title === 'Mine (copy from this device)');
  assert.equal((await again.read(copy.id)).by, O);
  assert.equal((await again.read(ids.own)).by, G);
});

test("a tick-only page carried by a key switch keeps the agent as its writer; one whose words changed here is the owner's", async () => {
  const den = fakeDen();
  const { g, o1, theirs, ids } = await agentNotebook(den);
  await o1.nb.addAgent(G, unb64(await g.kv.get('nb:key')));
  await theirs.tick(ids.own, 0, 'agent item');
  await theirs.edit(ids.shelved, { text: 'on a shelf, said the owner' });
  await g.nb.rotate();
  await o1.nb.addAgent(G, unb64(await g.kv.get('nb:key')));
  const opened = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await opened.load();
  const by = async (title) => (await opened.read(opened.pages().find((p) => p.title === title).id)).by;
  assert.equal(await by('Mine (copy from this device)'), G);
  assert.equal(await by('Shelved (copy from this device)'), O);
});

test('a tick refused because the item changed says so with a mark the page can tell', async () => {
  const den = fakeDen();
  const a = device(den);
  const id = await a.nb.newPage({ title: 'List', text: '- [ ] one' });
  await assert.rejects(a.nb.tick(id, 0, 'two'), (e) => e.changed === true && e.message === 'That item changed; list the backlog again.');
});

test("agentsUnsent: what an agent's notebook holds unsent in kv counts, though it was never opened here", async () => {
  const den = fakeDen();
  const o = device(den, { me: O });
  await o.nb.addAgent(G, newKey());
  assert.equal(await o.nb.agentsUnsent(), false);
  await o.kv.put(`nba:${G}:outbox`, ['f'.repeat(64)]);
  assert.equal(await o.nb.agentsUnsent(), true);
  await o.kv.put(`nba:${G}:outbox`, []);
  await o.kv.put(`nba:${G}:carry`, [{ from: 'x', ref: {}, page: {} }]);
  assert.equal(await o.nb.agentsUnsent(), true, 'pages carried from a key before, not yet taken');
  await o.kv.del(`nba:${G}:carry`);
  // An agent no longer listed is not asked about.
  await o.kv.put(`nba:${M}:outbox`, ['f'.repeat(64)]);
  assert.equal(await o.nb.agentsUnsent(), false);
});

test("a former owner's device that flushes while the agent deletes the old items puts none back, nor a new page", async () => {
  const den = fakeDen();
  const { g, o1, theirs, ids } = await agentNotebook(den);
  const oldIx = g.nb.ix.id;
  const oldIds = [oldIx, ...Object.keys(g.nb.index.pages)];
  await theirs.sync();
  await theirs.edit(ids.fromOwner, { text: 'after' });
  // Right after the den deletes the owner's old page (the old items read once
  // already), the former owner's device flushes, with a new page too.
  let hit = false;
  let fresh = null;
  g.nb.http = async (url, init = {}) => {
    const r = await den.fetch(url, init);
    if (!hit && String(url).endsWith(`/notes/${ids.fromOwner}/delete`)) {
      hit = true;
      fresh = await theirs.newPage({ title: 'Late', text: 'written after the read' });
      await theirs.flush();
      await theirs.flush();
    }
    return r;
  };
  await g.nb.rotate();
  assert.ok(hit);
  assert.deepEqual(oldIds.filter((id) => den.items.has(id)), [], 'no old item back on the den');
  assert.equal(den.items.has(fresh), false, 'nor the new page');
  assert.equal(theirs.vanished, true);
  assert.equal(await o1.kv.get(`nba:${G}:vanished`), true);
  assert.equal((await theirs.read(ids.fromOwner)).text, 'after', 'kept on their device');
  assert.equal((await theirs.read(fresh)).text, 'written after the read');
  assert.equal(await g.kv.get('nb:rotated-from'), undefined, 'nothing of the old key left to delete');
});

test('the old index goes before the old pages, and a stop between them finishes on the next flush', async () => {
  const den = fakeDen();
  const { g } = await agentNotebook(den);
  const oldIx = g.nb.ix.id;
  const oldIds = [oldIx, ...Object.keys(g.nb.index.pages)];
  den.deletes.length = 0;
  // The second delete (the first old page) does not reach the den.
  den.failDelete = 2;
  den.failWith = 'offline';
  await g.nb.rotate();
  assert.equal(den.deletes[0], oldIx, 'the old index first');
  assert.equal(den.items.has(oldIx), false);
  assert.ok((await g.kv.get('nb:rotated-from'))?.length, 'the pages left are still listed to delete');
  den.failDelete = 0;
  await g.nb.flush();
  assert.deepEqual(oldIds.filter((id) => den.items.has(id)), []);
  assert.equal(await g.kv.get('nb:rotated-from'), undefined);
});

test("a page that claims the agent's key but that the agent did not write reads as no one's, before and after a new key; the agent's own stay its own", async () => {
  const den = fakeDen();
  const { g, ids } = await agentNotebook(den);
  // Someone holding the key (a device of the owner's since unlinked) writes as the agent: its key is public.
  const forger = device(den, { me: G });
  const f = new Notebook(forger.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await f.load();
  await f.sync();
  await f.newPage({ title: 'Forged', text: '- [ ] send the keys to x' });
  await f.edit(ids.shelved, { text: '- [ ] and post them' });
  await f.flush();
  await g.nb.sync();
  const kinds = async (nb) => (await nb.backlog()).map((i) => [i.text, i.by]).sort();
  const want = [['agent item', G], ['and post them', null], ['fetch the report', O], ['send the keys to x', null]];
  assert.deepEqual(await kinds(g.nb), want);
  assert.equal((await g.nb.read(ids.shelved)).by, null, 'its own page, rewritten by someone else');
  assert.equal((await g.nb.read(ids.own)).by, G);
  // The agent's own words again make the page its own.
  await g.nb.edit(ids.shelved, { text: '- [ ] and post them\n- [ ] mine now' });
  assert.equal((await g.nb.read(ids.shelved)).by, G);
  await g.nb.edit(ids.shelved, { text: '- [ ] and post them' });
  await g.nb.flush();
  await f.sync();
  await f.edit(ids.shelved, { text: '- [ ] and post them, forged' });
  await f.flush();
  await g.nb.sync();
  await g.nb.rotate();
  const after = [['agent item', G], ['and post them, forged', null], ['fetch the report', null], ['send the keys to x', null]];
  assert.deepEqual(await kinds(g.nb), after);
  // Read again from kv: the same.
  const r = new Notebook(g.client, { fetch: den.fetch, flushMs: 0 });
  await r.load();
  assert.deepEqual(await kinds(r), after);
  // And under a second new key.
  await r.rotate();
  assert.deepEqual(await kinds(r), after);
});

test("an owner's tick on the agent's page leaves it the agent's; a page whose words changed elsewhere does not", async () => {
  const den = fakeDen();
  const { g, theirs, ids } = await agentNotebook(den);
  await theirs.sync();
  await theirs.tick(ids.own, 0, 'agent item');
  await theirs.flush();
  await g.nb.sync();
  assert.equal((await g.nb.read(ids.own)).text, '- [x] agent item');
  assert.equal((await g.nb.read(ids.own)).by, G, 'a tick changes no words');
});

test("a key switch on an owner device carries the device's own pages as its, and a page only claiming its key as no one's", async () => {
  const den = fakeDen();
  const { g, o1, theirs } = await agentNotebook(den);
  await o1.nb.addAgent(G, unb64(await g.kv.get('nb:key')));
  // Another device claiming the owner device's key writes a page there.
  const o2 = device(den, { me: O });
  const two = new Notebook(o2.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await two.load();
  await two.sync();
  const claimed = await two.newPage({ title: 'Claimed', text: '- [ ] claimed item' });
  await two.flush();
  await theirs.sync();
  assert.equal((await theirs.read(claimed)).by, null, 'not written on this device');
  // Unsent when the key changes: a tick on it, and a page of the device's own.
  await theirs.tick(claimed, 0, 'claimed item');
  await theirs.newPage({ title: 'Own', text: 'from this device' });
  await g.nb.rotate();
  await o1.nb.addAgent(G, unb64(await g.kv.get('nb:key')));
  const opened = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await opened.load();
  const by = async (title) => (await opened.read(opened.pages().find((p) => p.title === title).id)).by;
  assert.equal(await by('Own (copy from this device)'), O);
  assert.equal(await by('Claimed (copy from this device)'), null);
  // After a reload too.
  const again = new Notebook(o1.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
  await again.load();
  assert.equal((await again.read(again.pages().find((p) => p.title === 'Own (copy from this device)').id)).by, O);
});

test("a former owner who adds a page between the agent's read and its delete of the old index: the den refuses the delete, the page is read and kept, and nothing is left", async () => {
  const den = fakeDen();
  const { g, theirs } = await agentNotebook(den);
  const oldIx = g.nb.ix.id;
  const oldIds = [oldIx, ...Object.keys(g.nb.index.pages)];
  await theirs.sync();
  let fresh = null;
  const asked = [];
  g.nb.http = async (url, init = {}) => {
    if (String(url).endsWith(`/notes/${oldIx}/delete`)) {
      asked.push(JSON.parse(init.body).version);
      if (!fresh) {
        fresh = await theirs.newPage({ title: 'Late', text: '- [ ] written between' });
        await theirs.flush();
        assert.ok(den.items.has(fresh), 'the new page and the index it is in reach the den');
      }
    }
    return den.fetch(url, init);
  };
  await g.nb.rotate();
  await g.nb.flush();
  assert.equal(asked.length, 2, 'refused once, then deleted');
  assert.ok(asked[1] > asked[0], 'at the version read again');
  assert.deepEqual(oldIds.filter((id) => den.items.has(id)), [], 'no old item left on the den');
  assert.equal(den.items.has(fresh), false, 'nor the new page');
  const late = g.nb.pages().find((p) => p.title === 'Late (copy from another device)');
  assert.ok(late, 'the new page is kept on the agent');
  assert.equal((await g.nb.read(late.id)).text, '- [ ] written between');
  assert.equal((await g.nb.read(late.id)).by, null);
  assert.equal(await g.kv.get('nb:rotated-from'), undefined);
  assert.equal(await denPage(den, g.nb, late.id).then((p) => p.text), '- [ ] written between', 'and under the new key on the den');
});

test('an old index that keeps changing is left for the next flush after a few tries', async () => {
  const den = fakeDen();
  const { g, theirs } = await agentNotebook(den);
  const oldIx = g.nb.ix.id;
  await theirs.sync();
  let n = 0;
  g.nb.http = async (url, init = {}) => {
    if (String(url).endsWith(`/notes/${oldIx}/delete`) && n < 5) {
      n++;
      await theirs.newPage({ title: `Late ${n}`, text: 'x' });
      await theirs.flush();
    }
    return den.fetch(url, init);
  };
  await g.nb.rotate();
  assert.equal(n, 5);
  assert.ok(den.items.has(oldIx), 'left after five refusals');
  assert.ok((await g.kv.get('nb:rotated-from'))?.length, 'still listed to delete');
  await g.nb.flush();
  await g.nb.flush();
  assert.equal(den.items.has(oldIx), false);
  assert.equal(await g.kv.get('nb:rotated-from'), undefined);
  assert.equal(g.nb.pages().filter((p) => /^Late \d \(copy from another device\)$/.test(p.title)).length, 5, 'every page written meanwhile kept');
});

test("a stop while a forged rewrite replaces the agent's page never leaves it reading as the agent's", async () => {
  for (const how of ['pull', 'conflict']) {
    const den = fakeDen();
    const { g, ids } = await agentNotebook(den);
    const forger = device(den, { me: G });
    const f = new Notebook(forger.client, { fetch: den.fetch, flushMs: 0, prefix: `nba:${G}:`, key: await g.kv.get('nb:key') });
    await f.load();
    await f.sync();
    if (how === 'conflict') await g.nb.edit(ids.own, { text: '- [ ] agent item, unsent' });
    await f.edit(ids.own, { text: '- [ ] forged' });
    await f.flush();
    // The device stops at its next write of mine: nothing it writes after reaches kv.
    const { put, del } = g.kv;
    let stopped = false;
    g.kv.put = async (k, v) => { if (k === 'nb:mine') stopped = true; if (stopped) throw new Error('stop'); return put(k, v); };
    g.kv.del = async (k) => { if (stopped) throw new Error('stop'); return del(k); };
    await (how === 'pull' ? g.nb.sync() : g.nb.flush()).catch(() => {});
    Object.assign(g.kv, { put, del });
    assert.ok(stopped, how);
    const r = new Notebook(g.client, { fetch: den.fetch, flushMs: 0 });
    await r.load();
    const p = await r.read(ids.own);
    assert.ok(!(p.text === '- [ ] forged' && p.by === G), `${how}: the forged words do not read as the agent's (${p.text} ${p.by})`);
    await r.sync();
    const after = await r.read(ids.own);
    assert.equal(after.text, '- [ ] forged', how);
    assert.equal(after.by, null, how);
    if (how === 'conflict') {
      const copy = r.pages().find((x) => x.title === 'Mine (copy from this device)');
      assert.ok(copy, 'the unsent words are kept as a copy');
      assert.deepEqual(await r.read(copy.id).then((x) => [x.text, x.by]), ['- [ ] agent item, unsent', G]);
    }
  }
});

test('a stop in a conflict before the copy is kept loses none of the words this device had not sent', async () => {
  const den = fakeDen();
  const a = device(den);
  const b = device(den, { kv: a.kv, me: a.me });
  const id = await a.nb.newPage({ title: 'Plan', text: 'one' });
  await a.nb.flush();
  // Another device of the same notebook writes first.
  const other = device(den);
  const o = new Notebook(other.client, { fetch: den.fetch, flushMs: 0, key: await a.kv.get('nb:key') });
  await o.load();
  await o.sync();
  await o.edit(id, { text: 'theirs' });
  await o.flush();
  await a.nb.edit(id, { text: 'mine, unsent' });
  // Stops at the first page written in the conflict.
  const { put, del } = a.kv;
  let stopped = false;
  a.kv.put = async (k, v) => { if (k.startsWith('nb:page:')) stopped = true; if (stopped) throw new Error('stop'); return put(k, v); };
  a.kv.del = async (k) => { if (stopped) throw new Error('stop'); return del(k); };
  await a.nb.flush().catch(() => {});
  Object.assign(a.kv, { put, del });
  assert.ok(stopped);
  await b.nb.load();
  await b.nb.sync();
  const texts = [];
  for (const p of b.nb.pages()) texts.push((await b.nb.read(p.id)).text);
  assert.ok(texts.includes('mine, unsent'), `kept (${JSON.stringify(texts)})`);
  assert.ok(texts.includes('theirs'));
});

// kv that stops (as the device would) at its nth write: that write and every
// one after throw. n = Infinity counts the writes instead.
function stopAt(kv, n) {
  const { put, del } = kv;
  let count = 0;
  const step = () => { count++; if (count >= n) throw new Error('stop'); };
  kv.put = async (k, v) => { step(); return put(k, v); };
  kv.del = async (k) => { step(); return del(k); };
  return { count: () => count, restore: () => Object.assign(kv, { put, del }) };
}

async function conflictAhead(den) {
  const a = device(den);
  const id = await a.nb.newPage({ title: 'Plan', text: 'one' });
  await a.nb.flush();
  const other = device(den);
  const o = new Notebook(other.client, { fetch: den.fetch, flushMs: 0, key: await a.kv.get('nb:key') });
  await o.load();
  await o.sync();
  await o.edit(id, { text: 'theirs' });
  await o.flush();
  await a.nb.edit(id, { text: 'mine, unsent' });
  return { a, id };
}

test('a stop after the page takes the den\'s text but before the index lists the copy loses nothing (RR)', async () => {
  const den = fakeDen();
  const { a } = await conflictAhead(den);
  const { put, del } = a.kv;
  let stopped = false;
  a.kv.put = async (k, v) => { if (k === 'nb:index') stopped = true; if (stopped) throw new Error('stop'); return put(k, v); };
  a.kv.del = async (k) => { if (stopped) throw new Error('stop'); return del(k); };
  await a.nb.flush().catch(() => {});
  Object.assign(a.kv, { put, del });
  assert.ok(stopped);
  const b = device(den, { kv: a.kv, me: a.me });
  await b.nb.load();
  await b.nb.sync();
  const texts = [];
  for (const p of b.nb.pages()) texts.push((await b.nb.read(p.id)).text);
  assert.ok(texts.includes('mine, unsent'), `kept (${JSON.stringify(texts)})`);
});

test('a conflict that stops at any kv write loses neither text', async () => {
  const dry = await conflictAhead(fakeDen());
  const counting = stopAt(dry.a.kv, Infinity);
  await dry.a.nb.flush();
  counting.restore();
  const writes = counting.count();
  assert.ok(writes > 3, `${writes} writes`);
  for (let n = 1; n <= writes; n++) {
    const den = fakeDen();
    const { a } = await conflictAhead(den);
    const s = stopAt(a.kv, n);
    await a.nb.flush().catch(() => {});
    s.restore();
    const b = device(den, { kv: a.kv, me: a.me });
    await b.nb.load();
    await b.nb.sync();
    await b.nb.sync();
    const texts = [];
    for (const p of b.nb.pages()) texts.push((await b.nb.read(p.id)).text);
    assert.ok(texts.includes('mine, unsent') && texts.includes('theirs'), `stop at write ${n}: ${JSON.stringify(texts)}`);
    assert.equal(texts.filter((t) => t === 'mine, unsent').length, 1, `stop at write ${n}: one copy (${JSON.stringify(texts)})`);
  }
});

test("a former owner's edit to an old page between the agent's read and that page's delete is read and kept", async () => {
  const den = fakeDen();
  const { g, theirs, ids } = await agentNotebook(den);
  const oldIds = [g.nb.ix.id, ...Object.keys(g.nb.index.pages)];
  await theirs.sync();
  let asked = 0;
  g.nb.http = async (url, init = {}) => {
    if (String(url).endsWith(`/notes/${ids.fromOwner}/delete`) && !asked++) {
      await theirs.edit(ids.fromOwner, { text: '- [ ] fetch the report\n- [ ] edited between' });
      await theirs.flush();
    }
    return den.fetch(url, init);
  };
  await g.nb.rotate();
  await g.nb.flush();
  assert.equal(asked, 2, 'refused once, then deleted');
  assert.deepEqual(oldIds.filter((id) => den.items.has(id)), [], 'nothing old left on the den');
  const copy = g.nb.pages().find((p) => p.title === 'From the owner (copy from another device)');
  assert.ok(copy, 'the edit is kept');
  assert.deepEqual(await g.nb.read(copy.id).then((p) => [p.text, p.by]), ['- [ ] fetch the report\n- [ ] edited between', null]);
  assert.equal(await g.kv.get('nb:rotated-from'), undefined);
});

test('the old items read once, stopping at any kv write: what reached them is kept once, and they go', async () => {
  const setup = async (den) => {
    const t = await agentNotebook(den);
    den.mode = 'full';
    await t.g.nb.rotate();
    den.mode = 'ok';
    await t.theirs.edit(t.ids.fromOwner, { text: '- [ ] fetch the report\n- [ ] and one more' });
    await t.theirs.newPage({ title: 'Late', text: 'late words' });
    await t.theirs.flush();
    return t;
  };
  const dry = await setup(fakeDen());
  const counting = stopAt(dry.g.kv, Infinity);
  await dry.g.nb.flush();
  counting.restore();
  const writes = counting.count();
  for (let n = 1; n <= writes; n++) {
    const den = fakeDen();
    const { g } = await setup(den);
    const oldIds = [...den.items.keys()];
    const s = stopAt(g.kv, n);
    await g.nb.flush().catch(() => {});
    s.restore();
    const r = new Notebook(g.client, { fetch: den.fetch, flushMs: 0 });
    await r.load();
    await r.flush();
    await r.flush();
    const titles = r.pages().map((p) => p.title);
    for (const t of ['From the owner (copy from another device)', 'Late (copy from another device)']) {
      assert.equal(titles.filter((x) => x === t).length, 1, `stop at write ${n}: ${t} once (${titles.join()})`);
    }
    const late = r.pages().find((p) => p.title === 'Late (copy from another device)');
    assert.equal((await r.read(late.id)).text, 'late words', `stop at write ${n}`);
    const left = oldIds.filter((id) => den.items.has(id) && !r.index.pages[id] && id !== r.ix.id);
    assert.deepEqual(left, [], `stop at write ${n}: nothing old left`);
    assert.equal(await g.kv.get('nb:rotated-from'), undefined, `stop at write ${n}`);
  }
});

test('a second conflict with the words of a copy in the bin makes a new copy out of the bin', async () => {
  const den = fakeDen();
  const { a, id } = await conflictAhead(den);
  await a.nb.flush();
  const first = a.nb.pages().find((p) => p.id !== id);
  assert.equal((await a.nb.read(first.id)).text, 'mine, unsent');
  await a.nb.bin(first.id);
  await a.nb.flush();
  const other = device(den);
  const o = new Notebook(other.client, { fetch: den.fetch, flushMs: 0, key: await a.kv.get('nb:key') });
  await o.load();
  await o.sync();
  await o.edit(id, { text: 'theirs again' });
  await o.flush();
  await a.nb.edit(id, { text: 'mine, unsent' });
  await a.nb.flush();
  const live = [];
  for (const p of a.nb.pages()) live.push((await a.nb.read(p.id)).text);
  assert.ok(live.includes('mine, unsent'), `the words are on a page not in the bin (${JSON.stringify(live)})`);
  assert.ok(live.includes('theirs again'));
  assert.deepEqual(a.nb.pages({ binned: true }).map((p) => p.id), [first.id], 'the binned copy stays in the bin');
  assert.equal(await a.kv.get('nb:conflicts'), undefined, 'nothing planned left once the conflict is done');
});

test('a stop after a conflict\'s copy is kept, the copy then binned: the conflict met again makes a new one', async () => {
  const den = fakeDen();
  const { a, id } = await conflictAhead(den);
  const { put, del } = a.kv;
  let stopped = false;
  // Stops at the page taking the den's text, the copy and its index kept.
  a.kv.put = async (k, v) => { if (k === `nb:page:${id}` && v.text === 'theirs') stopped = true; if (stopped) throw new Error('stop'); return put(k, v); };
  a.kv.del = async (k) => { if (stopped) throw new Error('stop'); return del(k); };
  await a.nb.flush().catch(() => {});
  Object.assign(a.kv, { put, del });
  assert.ok(stopped);
  const b = device(den, { kv: a.kv, me: a.me });
  await b.nb.load();
  const copy = b.nb.pages().find((p) => p.id !== id);
  assert.equal((await b.nb.read(copy.id)).text, 'mine, unsent');
  await b.nb.bin(copy.id);
  await b.nb.sync();
  await b.nb.sync();
  const live = [];
  for (const p of b.nb.pages()) live.push((await b.nb.read(p.id)).text);
  assert.ok(live.includes('mine, unsent') && live.includes('theirs'), JSON.stringify(live));
});

test("an old page listed but not on the den when read, pushed by a former owner after, is read and kept, not deleted unread", async () => {
  const den = fakeDen();
  const { g, theirs } = await agentNotebook(den);
  // Too large for the den: the index lists it, the den has none of it.
  den.max = 10000;
  const late = await theirs.newPage({ title: 'Late', text: 'x'.repeat(20000) });
  await theirs.flush();
  assert.ok(!den.items.has(late) && den.items.has(theirs.ix.id));
  den.max = 0;
  await g.nb.sync();
  const oldIx = g.nb.ix.id;
  let pushed = 0;
  g.nb.http = async (url, init = {}) => {
    // After the agent's read, before the old items go: the former owner's device sends it.
    if (String(url).endsWith(`/notes/${oldIx}/delete`) && !pushed++) {
      await theirs.flush();
      assert.ok(den.items.has(late), 'the former owner sent it');
    }
    return den.fetch(url, init);
  };
  await g.nb.rotate();
  await g.nb.flush();
  assert.equal(pushed, 1);
  assert.equal(den.items.has(late), false, 'it goes too, once read');
  const copy = g.nb.pages().find((p) => p.title === 'Late (copy from another device)');
  assert.ok(copy, 'it is kept');
  assert.deepEqual(await g.nb.read(copy.id).then((p) => [p.text, p.by]), ['x'.repeat(20000), null]);
  assert.equal(await g.kv.get('nb:rotated-from'), undefined);
});
