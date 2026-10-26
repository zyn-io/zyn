import test from 'node:test';
import assert from 'node:assert/strict';
import { steps, create } from '../src/create.js';

const ID = 'ab'.repeat(32);
const fakeIntake = (seen) => async (config, params) => {
  seen.push({ config, params });
  return { intake: ID, address: 'u1pay', payout: 'cc' };
};

test('a lock needs no key step', () => assert.deepEqual(steps('lock', {}), ['details', 'pay']));
test('an unstoppable grant needs no key step', () => assert.deepEqual(steps('vesting', { stoppable: false }), ['details', 'pay']));
test('a stoppable grant saves a key before payment', () => assert.deepEqual(steps('vesting', { stoppable: true, passkeysAvailable: true }), ['details', 'key', 'pay']));
test('without passkeys the key step is the words', () => assert.deepEqual(steps('vesting', { stoppable: true, passkeysAvailable: false }), ['details', 'words', 'pay']));

test('create returns the zcash: uri and a fragment link', async () => {
  const seen = [];
  const out = await create('lock', { amountZec: '1.5', unlockAt: 1900000000, payout: 'u1b', refund: 'u1r' }, { makeIntake: fakeIntake(seen) });
  assert.match(out.uri, /^zcash:u1pay\?amount=1\.5$/);
  assert.equal(out.address, 'u1pay');
  assert.equal(out.link, `view.html#${ID}`);
  assert.equal(seen[0].params.periods, '1');
});

test('a vesting grant pays the whole total', async () => {
  const seen = [];
  const out = await create('vesting', { totalZec: '1', releases: 4, step: 'm:1', firstAt: 1900000000, stoppable: false, payout: 'u1b', refund: 'u1r' }, { makeIntake: fakeIntake(seen) });
  assert.match(out.uri, /amount=1$/);
  assert.equal(seen[0].params.stop, 'nobody');
});

test('a stoppable grant saves the key first and stops if that fails', async () => {
  const seen = [];
  const form = { totalZec: '1', releases: 4, step: 'd:1', firstAt: 1900000000, stoppable: true, entropy: new Uint8Array(32).fill(7), payout: 'u1b', refund: 'u1r' };
  await assert.rejects(create('vesting', form, { saveKey: async () => { throw new Error('Not saved.'); }, makeIntake: fakeIntake(seen) }), /Not saved\./);
  assert.equal(seen.length, 0);
  let saved = 0;
  const out = await create('vesting', form, { saveKey: async () => { saved++; }, makeIntake: fakeIntake(seen) });
  assert.equal(saved, 1);
  assert.equal(seen[0].params.stop, 'payer');
  assert.match(seen[0].params.payer, /^[0-9a-f]{64}$/);
  assert.equal(out.link, `view.html#${ID}`);
});
