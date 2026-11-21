import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  newKey, indexOf, newPageRef, seal, open, recoveryCode, fromRecoveryCode,
  emptyIndex, mergeIndex, linkSeal, linkOpen, linkPair,
} from '../notebook-core.js';

test('the index id, key and write come from the notebook key alone', async () => {
  const k = newKey();
  assert.deepEqual(await indexOf(k), await indexOf(k));
  assert.notEqual((await indexOf(k)).id, (await indexOf(newKey())).id);
  const ix = await indexOf(k);
  assert.match(ix.id, /^[0-9a-f]{64}$/);
  assert.match(ix.write, /^[0-9a-f]{64}$/);
  assert.equal(ix.key.length, 32);
  assert.notEqual(ix.id, ix.write);
});

test('a new page ref has a 64 hex id and write and a base64 32 byte key', () => {
  const r = newPageRef();
  assert.match(r.id, /^[0-9a-f]{64}$/);
  assert.match(r.write, /^[0-9a-f]{64}$/);
  assert.equal(Buffer.from(r.key, 'base64').length, 32);
  assert.notEqual(newPageRef().id, r.id);
});

test('sealed under one id does not open under another', async () => {
  const k = newKey(); const id = 'a'.repeat(64);
  const b = await seal(k, id, { t: 'x' });
  assert.deepEqual(await open(k, id, b), { t: 'x' });
  await assert.rejects(open(k, 'b'.repeat(64), b));
  await assert.rejects(open(newKey(), id, b));
  await assert.rejects(open(k, id, new Uint8Array(40)));
  await assert.rejects(open(k, id, new Uint8Array(3)));
});

test('recovery codes forgive typing, not wrong keys', async () => {
  const k = newKey(); const c = await recoveryCode(k);
  assert.match(c, /^([0-9A-HJKMNP-TV-Z]{5}-){10}[0-9A-HJKMNP-TV-Z]{5}$/);
  const sloppy = c.toLowerCase().replaceAll('-', ' ').replaceAll('0', 'o').replaceAll('1', 'l');
  assert.deepEqual(await fromRecoveryCode(sloppy), k);
  const wrong = (c[0] === 'A' ? 'B' : 'A') + c.slice(1);
  await assert.rejects(fromRecoveryCode(wrong), /That recovery key is not right: check each group\./);
  await assert.rejects(fromRecoveryCode(c.slice(0, -1)), /That recovery key is not right: check each group\./);
  await assert.rejects(fromRecoveryCode(''), /That recovery key is not right: check each group\./);
});

test('merge: newest entry wins, gone wins over older entries, nothing else is lost', () => {
  const pg = (title, at, extra = {}) => ({ key: 'k', write: 'w', title, shelf: null, tags: [], order: 0, at, binned: null, ...extra });
  const a = emptyIndex();
  a.pages.p1 = pg('old', 1);
  a.pages.p3 = pg('three', 4);
  a.shelves.s1 = { name: 'S', parent: null, order: 0, at: 1 };
  const b = emptyIndex();
  b.pages.p1 = pg('new', 2);
  b.pages.p2 = pg('two', 1);
  b.gone.p3 = 5;
  const snapA = JSON.stringify(a); const snapB = JSON.stringify(b);
  const m = mergeIndex(a, b, 10);
  assert.equal(m.pages.p1.title, 'new');
  assert.ok(m.pages.p2);
  assert.ok(m.shelves.s1);
  assert.equal(m.pages.p3, undefined);
  assert.equal(m.gone.p3, 5);
  assert.equal(JSON.stringify(a), snapA);
  assert.equal(JSON.stringify(b), snapB);
  assert.deepEqual(mergeIndex(b, a, 10), m);
  // an entry newer than its gone mark survives; gone keeps the max
  const c = emptyIndex(); c.pages.p3 = pg('back', 9); c.gone.p3 = 2;
  const m2 = mergeIndex(m, c, 10);
  assert.equal(m2.pages.p3.title, 'back');
  assert.equal(m2.gone.p3, 5);
});

test('merge: a deletion is remembered for a year, then dropped from gone', () => {
  const DAY = 86_400_000;
  const now = 1000 * DAY;
  const a = emptyIndex(); a.gone.old = now - 366 * DAY; a.gone.year = now - 365 * DAY;
  const b = emptyIndex(); b.gone.new = now - 2 * DAY;
  b.pages.p = { key: 'k', write: 'w', title: 'kept', shelf: null, tags: [], order: 0, at: now - 400 * DAY, binned: null };
  b.gone.p = now - 300 * DAY;
  const m = mergeIndex(a, b, now);
  assert.deepEqual(Object.keys(m.gone).sort(), ['new', 'p', 'year']);
  assert.equal(m.pages.p, undefined, 'a deletion still remembered still wins over an older entry');
  // Merged by default at the device's own time: gone entries from 1970 are dropped.
  assert.deepEqual(mergeIndex(emptyIndex(), { ...emptyIndex(), gone: { x: 5 } }).gone, {});
});

test('merge: equal times pick the same entry on both devices', () => {
  const a = emptyIndex(); const b = emptyIndex();
  a.shelves.s = { name: 'A', parent: null, order: 0, at: 3 };
  b.shelves.s = { name: 'B', parent: null, order: 0, at: 3 };
  assert.deepEqual(mergeIndex(a, b), mergeIndex(b, a));
});

test('a notebook key sealed to a linked device opens only there', async () => {
  const bDevice = await linkPair(); const other = await linkPair(); const k = newKey();
  const box = await linkSeal(bDevice.pub, k);
  assert.deepEqual(await linkOpen(bDevice.priv, box), k);
  await assert.rejects(linkOpen(other.priv, box));
  for (const f of ['eph', 'iv', 'sealed']) assert.equal(typeof box[f], 'string');
});

test('a link box that opens to anything but a 32 byte key is refused', async () => {
  const b = await linkPair();
  for (const n of [0, 16, 31, 33, 64]) await assert.rejects(linkOpen(b.priv, await linkSeal(b.pub, new Uint8Array(n))), `${n} bytes`);
  assert.equal((await linkOpen(b.priv, await linkSeal(b.pub, newKey()))).length, 32);
});

test('merge: agents merge like shelves, and an index without agents still merges', () => {
  assert.deepEqual(emptyIndex().agents, {});
  const k1 = '1'.repeat(64); const k2 = '2'.repeat(64); const k3 = '3'.repeat(64);
  const a = emptyIndex(); const b = emptyIndex();
  a.agents[k1] = { key: 'old', at: 1 };
  b.agents[k1] = { key: 'new', at: 2 };
  a.agents[k2] = { key: 'two', at: 3 };
  b.gone[k2] = 4;
  b.agents[k3] = { key: 'three', at: 1 };
  const m = mergeIndex(a, b, 10);
  assert.deepEqual(m.agents, { [k1]: { key: 'new', at: 2 }, [k3]: { key: 'three', at: 1 } });
  assert.deepEqual(mergeIndex(b, a, 10), m);
  // An older device's index has no agents: what this one has is kept.
  const older = { v: 1, shelves: {}, pages: {}, gone: {} };
  assert.deepEqual(mergeIndex(older, a, 10).agents, a.agents);
  assert.deepEqual(mergeIndex(a, older, 10).agents, a.agents);
  assert.deepEqual(mergeIndex(older, older, 10).agents, {});
  // Equal times land on the same entry on both devices.
  const x = emptyIndex(); const y = emptyIndex();
  x.agents[k1] = { key: 'x', at: 5 }; y.agents[k1] = { key: 'y', at: 5 };
  assert.deepEqual(mergeIndex(x, y), mergeIndex(y, x));
});
