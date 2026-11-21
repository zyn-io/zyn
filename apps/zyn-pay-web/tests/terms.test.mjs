import test from 'node:test';
import assert from 'node:assert/strict';
import { lockParams, vestingParams, zatoshi, releaseRows, MIN_RELEASE_ZAT, dueAt, utcInput, scheduleRows, fundedNote, isLock } from '../src/terms.js';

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
    firstDue: Date.UTC(2027, 0, 15, 8) / 1000, nextDue: Date.UTC(2027, 2, 15, 8) / 1000, index: 2, remaining: 10, state: 'active', public: true, stop: 'payer',
    released: '20000000000000000', exit: true,
  };
  const rows = releaseRows(s, 1801000000);
  assert.deepEqual(rows.map((r) => r[0]), ['Per release', 'First release', 'Step', 'Last release', 'Releases', 'Next release', 'Released', 'Stop', 'State']);
  const v = Object.fromEntries(rows);
  assert.equal(v['Per release'], '0.01 ZEC');
  assert.equal(v['First release'], '2027-01-15 08:00 UTC');
  assert.equal(v.Step, 'Monthly');
  assert.equal(v['Last release'], '2027-12-15 08:00 UTC');
  assert.equal(v.Releases, '2 of 12');
  assert.equal(v.Released, '0.02 ZEC');
  assert.equal(v.Stop, 'Grantor can stop it');
  assert.equal(v.State, 'Active');
  const text = JSON.stringify(rows);
  assert.ok(!/u1|zs1|t1|address/i.test(text));
  const done = Object.fromEntries(releaseRows({ ...s, state: 'ended', nextDue: null, remaining: 0, index: 12, stop: 'nobody', released: '120000000000000000' }, 1));
  assert.equal(done['Next release'], 'None');
  assert.equal(done.Stop, 'No one can stop it');
  assert.equal(done.State, 'Ended');
  assert.equal(done.Releases, '12 of 12');
  // A stop: the releases made are all there will be.
  const stopped = Object.fromEntries(releaseRows({ ...s, state: 'cancelled', nextDue: null, released: '20000000000000000' }, 1));
  assert.equal(stopped.Releases, '2');
  assert.equal(stopped.State, 'Stopped');
  // The stop is the end, not the last release it was set up for.
  assert.equal(stopped.End, 'Stopped');
  assert.ok(!('Last release' in stopped));
  assert.equal(stopped['First release'], '2027-01-15 08:00 UTC');
});

test('a one-release grant is a release, not an unlock, unless it is a lock', () => {
  const one = { amount: '1000000000000000000', every: { unit: 'months', count: 1 }, firstDue: Date.UTC(2030, 0, 1, 10) / 1000, nextDue: null, index: 0, remaining: 1, state: 'active', stop: 'payer', released: '0' };
  const v = Object.fromEntries(releaseRows(one, 1));
  assert.equal(v['Release on'], '2030-01-01 10:00 UTC');
  assert.ok(!('Unlocks' in v));
  assert.equal(Object.fromEntries(releaseRows({ ...one, stop: 'nobody' }, 1))['Release on'], '2030-01-01 10:00 UTC');
  // Stopped before its one release: the stop is the end.
  const stopped = Object.fromEntries(releaseRows({ ...one, state: 'cancelled' }, 1));
  assert.equal(stopped.End, 'Stopped');
  assert.ok(!('Release on' in stopped));
  // A lock is what the lock page makes: one daily release that nobody can stop.
  assert.equal(isLock({ ...one, every: { unit: 'days', count: 1 }, stop: 'nobody' }), true);
  assert.equal(isLock({ ...one, every: { unit: 'days', count: 1 } }), false);
  assert.equal(isLock({ ...one, stop: 'nobody' }), false);
  assert.equal(isLock({ ...one, every: { unit: 'days', count: 1 }, stop: 'nobody', remaining: 2 }), false);
});

test('releaseRows shows a lock\'s unlock date, and an open-ended schedule has no last release', () => {
  const lock = { amount: '1500000000000000000', every: { unit: 'days', count: 1 }, firstDue: Date.UTC(2030, 0, 1, 10) / 1000, nextDue: null, index: 0, remaining: 1, state: 'unfunded', stop: 'nobody', released: '0' };
  const v = Object.fromEntries(releaseRows(lock, 1));
  assert.equal(v['Per release'], '1.5 ZEC');
  assert.equal(v.Unlocks, '2030-01-01 10:00 UTC');
  assert.equal(v.State, 'Waiting for payment');
  assert.ok(!('Step' in v) && !('First release' in v));
  const open = Object.fromEntries(releaseRows({ ...lock, every: { unit: 'days', count: 3 }, remaining: null }, 1));
  assert.equal(open.Step, 'Every 3 days');
  assert.ok(!('Last release' in open));
});

test('fundedNote says when a grant was paid for fewer releases than the node says it planned', () => {
  const s = { index: 0, remaining: 2, state: 'active', planned: 4 };
  assert.equal(fundedNote(s), 'Funded 2 of 4 releases; the rest was sent back.');
  assert.equal(fundedNote({ index: 1, remaining: 1, state: 'cancelled', planned: 4 }), 'Funded 2 of 4 releases; the rest was sent back.');
  assert.equal(fundedNote({ ...s, planned: 2 }), null);
  // Unknown on this node (null) or not served: nothing is said.
  assert.equal(fundedNote({ ...s, planned: null }), null);
  assert.equal(fundedNote({ index: 0, remaining: 2 }), null);
  assert.equal(fundedNote({ ...s, remaining: null }), null);
});

const utc = (y, m, d, h = 0, min = 0) => Date.UTC(y, m - 1, d, h, min) / 1000;
const day = (t) => new Date(t * 1000).toISOString().slice(0, 16);

test('dueAt follows the ledger: same UTC day each month, clamped to the month end, same time of day', () => {
  const jan31 = utc(2027, 1, 31, 10, 30);
  assert.deepEqual([0, 1, 2, 3].map((k) => day(dueAt(jan31, 'm:1', k))), ['2027-01-31T10:30', '2027-02-28T10:30', '2027-03-31T10:30', '2027-04-30T10:30']);
  assert.equal(day(dueAt(utc(2028, 1, 31, 10, 30), 'm:1', 1)), '2028-02-29T10:30');
  // The clamp is per period, from the first date's day, not carried forward.
  assert.equal(day(dueAt(jan31, 'm:1', 4)), '2027-05-31T10:30');
  assert.equal(day(dueAt(jan31, 'm:2', 1)), '2027-03-31T10:30');
  assert.equal(day(dueAt(utc(2027, 11, 30), 'm:3', 1)), '2028-02-29T00:00');
  assert.equal(day(dueAt(jan31, 'm:12', 1)), '2028-01-31T10:30');
  // Days add exactly N x 86400 s.
  const t = utc(2027, 3, 27, 23, 59);
  for (const [step, n] of [['d:1', 1], ['d:7', 7], ['d:30', 30]]) {
    for (const k of [0, 1, 5, 100]) assert.equal(dueAt(t, step, k), t + n * k * 86400, `${step} ${k}`);
  }
  // The steps the view page gets from the node, too.
  assert.equal(dueAt(jan31, { unit: 'months', count: 1 }, 1), dueAt(jan31, 'm:1', 1));
  assert.equal(dueAt(t, { unit: 'days', count: 7 }, 2), t + 14 * 86400);
});

test('utcInput reads a datetime-local value as UTC', () => {
  assert.equal(utcInput('2027-03-01T00:00'), utc(2027, 3, 1));
  assert.equal(utcInput('2030-01-01T10:00'), utc(2030, 1, 1, 10));
  for (const bad of ['', 'x', '2027-13-01T00:00']) assert.equal(utcInput(bad), 0, bad);
});

test('scheduleRows shows the release dates in UTC: count, first, second, last', () => {
  assert.deepEqual(scheduleRows({ firstAt: utc(2027, 1, 31, 10), step: 'm:1', releases: 4 }), [
    ['Releases', '4, monthly'],
    ['First release', '2027-01-31 10:00 UTC'],
    ['Second release', '2027-02-28 10:00 UTC'],
    ['Last release (end)', '2027-04-30 10:00 UTC'],
  ]);
  assert.deepEqual(scheduleRows({ firstAt: utc(2027, 1, 1), step: 'd:7', releases: 2 }), [
    ['Releases', '2, weekly'],
    ['First release', '2027-01-01 00:00 UTC'],
    ['Last release (end)', '2027-01-08 00:00 UTC'],
  ]);
  assert.deepEqual(scheduleRows({ firstAt: utc(2027, 1, 1), step: 'd:3', releases: 1 }), [['Release on', '2027-01-01 00:00 UTC']]);
  // Past what a date can hold: nothing, never a throw.
  assert.deepEqual(scheduleRows({ firstAt: utc(2027, 1, 1), step: 'd:9999', releases: 99999999 }), []);
  assert.deepEqual(scheduleRows({ unlockAt: utc(2030, 1, 1, 10) }), [['Unlocks', '2030-01-01 10:00 UTC']]);
  assert.deepEqual(scheduleRows({ firstAt: 0, step: 'm:1', releases: 4 }), []);
  assert.deepEqual(scheduleRows({ firstAt: utc(2027, 1, 1), step: 'm:1', releases: 'x' }), []);
});

test('vesting needs the grantor\'s own refund address; a lock needs one too', () => {
  const v = { totalZec: '1', releases: 4, step: 'm:1', firstAt: 1800000000, stoppable: false, payout: A };
  assert.throws(() => vestingParams({ ...v, refund: '' }), /^Error: Add your refund address\.$/);
  assert.throws(() => vestingParams({ ...v, refund: '  ' }), /^Error: Add your refund address\.$/);
  assert.throws(() => vestingParams({ ...v, payout: '', refund: R }), /^Error: Add the beneficiary address\.$/);
  assert.throws(() => lockParams({ amountZec: '1', unlockAt: 1800000000, payout: A, refund: '' }), /^Error: Add the refund address\.$/);
  assert.throws(() => lockParams({ amountZec: '1', unlockAt: 1800000000, payout: '', refund: R }), /^Error: Add the beneficiary address\.$/);
});
