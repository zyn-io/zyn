import test from 'node:test';
import assert from 'node:assert/strict';
import { steps, create, stopKeyLabel, paySummary, exactZec } from '../src/create.js';
import { identityOf } from '../src/account.js';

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
  assert.equal(out.link, `view.html#${ID}&n=4`);
  assert.equal(out.total, 100000000n);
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
  // The grant link carries its 4 releases and the stop key's first 8 hex.
  assert.equal(out.link, `view.html#${ID}&n=4&payer=${seen[0].params.payer.slice(0, 8)}`);
});

test('each stop key is saved under its own plain label', () => {
  const entropy = new Uint8Array(32).fill(7);
  const acct = [...identityOf(entropy).account].map((x) => x.toString(16).padStart(2, '0')).join('').slice(0, 6);
  // 2026-10-26 09:00 UTC
  const label = stopKeyLabel({ totalZec: '1.50', firstAt: 1793005200, entropy });
  assert.equal(label, `Stop key · 1.5 ZEC vesting · 26 Oct 2026 · ${acct}`);
  // Another grant, another label.
  const other = stopKeyLabel({ totalZec: '2', firstAt: 1793005200 + 86400 * 31, entropy: new Uint8Array(32).fill(8) });
  assert.match(other, /^Stop key · 2 ZEC vesting · 26 Nov 2026 · [0-9a-f]{6}$/);
  assert.notEqual(other, label);
});

test('exactZec is the amount to type into a wallet', () => {
  assert.equal(exactZec(150000000n), '1.5');
  assert.equal(exactZec(100000000n), '1');
  assert.equal(exactZec(1234567n), '0.01234567');
});

const BEN = 'utest1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqzzzzzz';

test('paySummary: amount, beneficiary short form, the date or schedule, who can stop', () => {
  const t = Date.UTC(2030, 0, 1, 10) / 1000;
  assert.deepEqual(paySummary('lock', { amountZec: '1.5', unlockAt: t, payout: BEN }), [
    ['Amount', '1.5 ZEC'],
    ['Beneficiary', 'utest1qqqq…zzzzzz'],
    ['Unlocks', '2030-01-01 10:00 UTC'],
    ['Stop', 'No one can stop it'],
  ]);
  const grant = { totalZec: '0.04', releases: '4', step: 'm:1', firstAt: Date.UTC(2030, 0, 31, 10) / 1000, payout: BEN, stoppable: true };
  assert.deepEqual(paySummary('vesting', grant), [
    ['Amount', '0.04 ZEC'],
    ['Beneficiary', 'utest1qqqq…zzzzzz'],
    ['Per release', '0.01 ZEC'],
    ['Releases', '4, monthly'],
    ['First release', '2030-01-31 10:00 UTC'],
    ['Second release', '2030-02-28 10:00 UTC'],
    ['Last release (end)', '2030-04-30 10:00 UTC'],
    ['Stop', 'Grantor can stop it'],
  ]);
  assert.deepEqual(paySummary('vesting', { ...grant, stoppable: false }).at(-1), ['Stop', 'No one can stop it']);
});

test('an intake id that is not 64 lowercase hex is refused and nothing is returned', async () => {
  for (const intake of ['AB'.repeat(32), 'ab'.repeat(31), 'zz'.repeat(32), '', null, 7, `${'ab'.repeat(32)}&n=1`]) {
    await assert.rejects(
      create('lock', { amountZec: '1', unlockAt: 1900000000, payout: 'u1b', refund: 'u1r' }, { makeIntake: async () => ({ intake, address: 'u1pay' }) }),
      /^Error: The node gave an unexpected answer\. Nothing was created on your side; try again\.$/,
      String(intake),
    );
  }
});
