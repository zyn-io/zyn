import test from 'node:test';
import assert from 'node:assert/strict';
import { viewLink, readLink } from '../src/link.js';

const ID = 'ab'.repeat(32);

test('a lock or grant link is the id alone', () => {
  assert.equal(viewLink(ID), `view.html#${ID}`);
});

test('readLink takes the id and ignores anything after it (old grant links carried &n= and &payer=)', () => {
  assert.deepEqual(readLink(`#${ID}`), { id: ID });
  assert.deepEqual(readLink(ID), { id: ID });
  assert.deepEqual(readLink(`#${ID}&n=10&payer=00000000`), { id: ID });
  for (const bad of ['', '#', '#nothex', `#${ID}x`, `#${ID.toUpperCase()}`, `#n=4&${ID}`]) assert.equal(readLink(bad), null, bad);
});
