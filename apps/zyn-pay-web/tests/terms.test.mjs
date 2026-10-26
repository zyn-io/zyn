import test from 'node:test';
import assert from 'node:assert/strict';
import { lockParams, vestingParams, zatoshi, releaseRows, MIN_RELEASE_ZAT } from '../src/terms.js';

const A = 'u1payout', R = 'u1refund';
const PAYER = 'ab'.repeat(32);

test('lockParams makes one release that nobody can stop', () => {
  assert.deepEqual(lockParams({ amountZec: '1.5', unlockAt: 1800000000, payout: A, refund: R }), {
    amount: '150000000', every: 'd:1', first_due: '1800000000', periods: '1',
    stop: 'nobody', payer: '', payout_address: A, refund_address: R,
  });
});

test('vestingParams splits evenly or says why not', () => {
  const p = vestingParams({ totalZec: '1.2', releases: 12, step: 'm:1', firstAt: 1800000000, stoppable: true, payer: PAYER, payout: A, refund: R });
  assert.equal(p.amount, '10000000');
  assert.equal(p.every, 'm:1');
  assert.equal(p.periods, '12');
  assert.equal(p.stop, 'payer');
  assert.equal(p.payer, PAYER);
  const fixed = vestingParams({ totalZec: '1.2', releases: 12, step: 'd:7', firstAt: 1, stoppable: false, payer: PAYER, payout: A, refund: R });
  assert.equal(fixed.stop, 'nobody');
  assert.equal(fixed.payer, '');
  assert.throws(() => vestingParams({ totalZec: '1', releases: 3, step: 'd:1', firstAt: 1, stoppable: false, payout: A, refund: R }), /Pick a total that splits evenly into releases/);
  assert.throws(() => vestingParams({ totalZec: '1', releases: 200, step: 'd:1', firstAt: 1, stoppable: false, payout: A, refund: R }), /at least 0\.01/);
  assert.throws(() => vestingParams({ totalZec: '1', releases: 2, step: 'y:1', firstAt: 1, stoppable: false, payout: A, refund: R }));
  assert.throws(() => vestingParams({ totalZec: '1', releases: 2, step: 'd:1', firstAt: 1, stoppable: true, payout: A, refund: R }), /payer/);
});

test('lockParams refuses an amount under the minimum', () => {
  assert.throws(() => lockParams({ amountZec: '0.001', unlockAt: 1, payout: A, refund: R }), /at least 0\.01/);
  assert.equal(MIN_RELEASE_ZAT, 1_000_000n);
});

test('zatoshi refuses more than 8 decimals and negatives', () => {
  assert.equal(zatoshi('1'), 100000000n);
  assert.equal(zatoshi('0.00000001'), 1n);
  assert.equal(zatoshi(' 2.5 '), 250000000n);
  for (const bad of ['0.000000001', '-1', '1e3', '', '.', 'abc', '1.']) assert.throws(() => zatoshi(bad), undefined, bad);
});

test('releaseRows never mentions an address', () => {
  const s = {
    id: 'cd'.repeat(32), asset: 'ef'.repeat(32), amount: '10000000000000000', every: { unit: 'months', count: 1 },
    firstDue: 1800000000, nextDue: 1802592000, index: 2, remaining: 10, state: 'active', public: true, stop: 'payer',
    released: '20000000000000000', exit: true,
  };
  const rows = releaseRows(s, 1801000000);
  assert.deepEqual(rows.map((r) => r[0]), ['Amount', 'Releases', 'Next release', 'Released', 'Can be stopped', 'State']);
  assert.equal(rows[0][1], '0.01 ZEC');
  assert.equal(rows[1][1], '2 of 12');
  assert.equal(rows[3][1], '0.02 ZEC');
  assert.equal(rows[4][1], 'By the payer');
  const text = JSON.stringify(rows);
  assert.ok(!/u1|zs1|t1|address/i.test(text));
  const done = releaseRows({ ...s, state: 'ended', nextDue: null, remaining: 0, index: 12, stop: 'nobody', released: '120000000000000000' }, 1);
  assert.equal(done[2][1], 'None');
  assert.equal(done[4][1], 'No one');
});
