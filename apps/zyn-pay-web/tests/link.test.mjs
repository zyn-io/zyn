import test from 'node:test';
import assert from 'node:assert/strict';
import { viewLink, readLink } from '../src/link.js';

const ID = 'ab'.repeat(32);

test('a lock link is the id alone; a grant adds its releases and its stop key check', () => {
  assert.equal(viewLink(ID), `view.html#${ID}`);
  assert.equal(viewLink(ID, { planned: '4' }), `view.html#${ID}&n=4`);
  assert.equal(viewLink(ID, { planned: 4, payer: '3fa0c1d2'.repeat(8) }), `view.html#${ID}&n=4&payer=3fa0c1d2`);
});

test('readLink takes the id, the planned releases and the payer check, and nothing odd', () => {
  assert.deepEqual(readLink(`#${ID}`), { id: ID, planned: null, payer: null });
  assert.deepEqual(readLink(`${ID}&n=4&payer=3fa0c1d2`), { id: ID, planned: 4, payer: '3fa0c1d2' });
  assert.deepEqual(readLink(`#${ID}&n=0&payer=XYZ`), { id: ID, planned: null, payer: null });
  assert.deepEqual(readLink(`#${ID}&n=4.5&payer=3fa0c1d2ff`), { id: ID, planned: null, payer: null });
  for (const bad of ['', '#', '#nothex', `#${ID}x`, `#${ID.toUpperCase()}`, `#n=4&${ID}`]) assert.equal(readLink(bad), null, bad);
});
