/// 0.01 ZEC, the least a single release can be.
export const MIN_RELEASE_ZAT = 1_000_000n;

const ZAT = 100_000_000n;
const STEPS = /^(d|m):[1-9][0-9]{0,3}$/;
const HEX32 = /^[0-9a-f]{64}$/;

/// A strict decimal ZEC amount (at most 8 places) in zatoshi.
export function zatoshi(zecText) {
  const m = /^(\d+)(?:\.(\d{1,8}))?$/.exec(String(zecText).trim());
  if (!m) throw new Error('Enter an amount in ZEC with at most 8 decimals.');
  return BigInt(m[1]) * ZAT + BigInt((m[2] || '').padEnd(8, '0'));
}

/// `1.5 ZEC` for 150000000n zatoshi.
export const zecText = (zat) => {
  const frac = (zat % ZAT).toString().padStart(8, '0').replace(/0+$/, '');
  return `${zat / ZAT}${frac ? `.${frac}` : ''} ZEC`;
};

function checkRelease(zat) {
  if (zat < MIN_RELEASE_ZAT) throw new Error('Each release is at least 0.01 ZEC.');
}

const secs = (t) => {
  const n = Number(t);
  if (!Number.isSafeInteger(n) || n <= 0) throw new Error('Pick a date.');
  return String(n);
};

/// One release, on one day, that nobody can stop.
export function lockParams({ amountZec, unlockAt, payout, refund }) {
  const amount = zatoshi(amountZec);
  checkRelease(amount);
  return { amount: String(amount), every: 'd:1', first_due: secs(unlockAt), periods: '1', stop: 'nobody', payer: '', payout_address: payout, refund_address: refund };
}

/// Equal releases every `step`. A stoppable grant names the `payer` account (64 hex).
export function vestingParams({ totalZec, releases, step, firstAt, stoppable, payer, payout, refund }) {
  const n = Number(releases);
  if (!Number.isSafeInteger(n) || n < 1) throw new Error('Pick the number of releases.');
  if (!STEPS.test(step)) throw new Error('Pick how often it releases.');
  const total = zatoshi(totalZec);
  if (total % BigInt(n) !== 0n) throw new Error('Pick a total that splits evenly into releases');
  const amount = total / BigInt(n);
  checkRelease(amount);
  if (stoppable && !HEX32.test(payer || '')) throw new Error('A stoppable grant needs the payer account.');
  return { amount: String(amount), every: step, first_due: secs(firstAt), periods: String(n), stop: stoppable ? 'payer' : 'nobody', payer: stoppable ? payer : '', payout_address: payout, refund_address: refund };
}

const when = (t) => new Date(t * 1000).toISOString().slice(0, 16).replace('T', ' ') + ' UTC';
const STATES = { active: 'Active', unfunded: 'Waiting for payment', ended: 'Complete', cancelled: 'Stopped' };

/// The lock page's rows from a public `zyn_paySchedules` row. Never an address or id.
export function releaseRows(s, nowSecs) {
  const zat = (fixed) => BigInt(fixed) / 10_000_000_000n; // the chain counts 1e18 to a ZEC
  const done = Number(s.index);
  const total = s.remaining == null ? null : done + Number(s.remaining);
  const ended = s.state === 'ended' || s.state === 'cancelled';
  const next = s.nextDue == null || ended ? 'None' : `${when(s.nextDue)}${s.nextDue <= nowSecs ? ' (due)' : ''}`;
  return [
    ['Amount', zecText(zat(s.amount))],
    ['Releases', total == null ? `${done} so far` : `${done} of ${total}`],
    ['Next release', next],
    ['Released', zecText(zat(s.released))],
    ['Can be stopped', s.stop === 'payer' && !ended ? 'By the payer' : 'No one'],
    ['State', STATES[s.state] || s.state],
  ];
}
