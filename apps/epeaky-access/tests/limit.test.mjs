import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { DatabaseSync } from 'node:sqlite';
import { address, LIMITS, over, sweep } from '../lib/limit.mjs';

// D1's prepare/bind/first/run over node's SQLite, with the real schema.
function d1() {
  const db = new DatabaseSync(':memory:');
  db.exec(readFileSync(new URL('../schema.sql', import.meta.url), 'utf8'));
  return {
    sql: db,
    prepare: (q) => ({
      bind: (...a) => ({
        first: async () => db.prepare(q).get(...a) ?? null,
        run: async () => ({ meta: { changes: Number(db.prepare(q).run(...a).changes) } }),
      }),
    }),
  };
}
const T = Date.UTC(2026, 9, 20, 12, 0, 5);

test('an address gets the limit, then is refused for the rest of the minute', async () => {
  const db = d1();
  for (let i = 0; i < LIMITS.move; i++) assert.equal(await over(db, '203.0.113.7', 'move', T), false);
  assert.equal(await over(db, '203.0.113.7', 'move', T), true);
  assert.equal(await over(db, '203.0.113.7', 'move', T + 50_000), true);
  assert.equal(await over(db, '203.0.113.7', 'move', T + 60_000), false, 'a new minute');
});

test('addresses and endpoints are counted apart', async () => {
  const db = d1();
  for (let i = 0; i < LIMITS.move; i++) await over(db, '203.0.113.7', 'move', T);
  assert.equal(await over(db, '203.0.113.8', 'move', T), false);
  assert.equal(await over(db, '203.0.113.7', 'claim', T), false);
});

test('an IPv6 address counts as its /64, however it is written', () => {
  assert.equal(address('2001:db8:1:2:aaaa::1'), '2001:db8:1:2::/64');
  assert.equal(address('2001:0db8:0001:0002:ffff:0:0:9'), '2001:db8:1:2::/64');
  assert.equal(address('2001:db8::1'), '2001:db8:0:0::/64');
  assert.equal(address('::ffff:203.0.113.7'), '203.0.113.7');
  assert.equal(address('203.0.113.7'), '203.0.113.7');
  assert.equal(address(null), 'none');
  assert.equal(address('not an address'), 'none');
  assert.equal(address('1:2:3:4:5:6:7:8::9'), 'none', 'too many groups around a ::');
});

test('the claim limit covers a page waiting a full minute for its buy to land', () => {
  // access.js asks every 3 s, up to 20 times.
  assert.ok(LIMITS.claim >= 20 * 2);
});

test('a sweep drops only minutes that are over', async () => {
  const db = d1();
  await over(db, '203.0.113.7', 'quote', T);
  await over(db, '203.0.113.7', 'quote', T + 180_000);
  await sweep(db, T + 180_000);
  assert.equal(db.sql.prepare('SELECT count(*) AS n FROM hits').get().n, 1);
});
