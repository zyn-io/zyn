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

const DAY = 86400;

/// `2027-01-31 10:00 UTC`.
export const when = (t) => new Date(t * 1000).toISOString().slice(0, 16).replace('T', ' ') + ' UTC';

/// A `datetime-local` value (`2027-03-01T10:00`) read as UTC, in seconds; 0 if it is not one.
export function utcInput(v) {
  const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})(?::(\d{2}))?$/.exec(String(v));
  if (!m) return 0;
  const [y, mo, d, h, mi, sec] = m.slice(1).map((x) => Number(x || 0));
  const t = Date.UTC(y, mo - 1, d, h, mi, sec);
  const back = new Date(t);
  if (back.getUTCMonth() !== mo - 1 || back.getUTCDate() !== d || h > 23 || mi > 59 || sec > 59) return 0;
  return t / 1000;
}

/// `d:7` or the node's `{ unit: 'days', count: 7 }` as [unit letter, count].
function stepOf(step) {
  if (typeof step === 'object' && step) return [step.unit === 'months' ? 'm' : 'd', Number(step.count)];
  const [u, n] = String(step).split(':');
  return [u, Number(n)];
}

/// When release `k` (from 0) is due, as the ledger works it out (objectvm pay.rs
/// `due_at`): days add k x N x 86400 s; months move the first date's UTC day
/// k x N months on, clamped to that month's length, at the same time of day.
export function dueAt(firstDue, step, k) {
  const [u, n] = stepOf(step);
  if (u === 'd') return firstDue + n * k * DAY;
  const tod = firstDue % DAY;
  const start = new Date((firstDue - tod) * 1000);
  const months = start.getUTCMonth() + n * k;
  const y = start.getUTCFullYear() + Math.floor(months / 12);
  const m = ((months % 12) + 12) % 12;
  const len = new Date(Date.UTC(y, m + 1, 0)).getUTCDate();
  return Date.UTC(y, m, Math.min(start.getUTCDate(), len)) / 1000 + tod;
}

const STEP_NAMES = { 'd:1': 'daily', 'd:7': 'weekly', 'm:1': 'monthly' };

/// `monthly`, or `every 3 days` for a step no menu item names.
export function stepText(step) {
  const [u, n] = stepOf(step);
  return STEP_NAMES[`${u}:${n}`] || `every ${n} ${u === 'm' ? 'months' : 'days'}`;
}

/// The release dates, in UTC, as rows: a lock's unlock date, or a grant's
/// count, first, second and last (the end). Nothing until the date and count are set.
export function scheduleRows({ unlockAt, firstAt, step, releases }) {
  if (unlockAt !== undefined) return unlockAt > 0 ? [['Unlocks', when(unlockAt)]] : [];
  const n = Number(releases);
  if (!(firstAt > 0) || !Number.isSafeInteger(n) || n < 1 || !STEPS.test(step)) return [];
  try {
    if (n === 1) return [['Release on', when(firstAt)]];
    return [
      ['Releases', `${n}, ${stepText(step)}`],
      ['First release', when(firstAt)],
      ...(n > 2 ? [['Second release', when(dueAt(firstAt, step, 1))]] : []),
      ['Last release (end)', when(dueAt(firstAt, step, n - 1))],
    ];
  } catch {
    return []; // a date past what JavaScript can hold; the node refuses such terms
  }
}

function checkAddresses(payout, refund, refundMissing) {
  if (!String(payout || '').trim()) throw new Error('Add the beneficiary address.');
  if (!String(refund || '').trim()) throw new Error(refundMissing);
}

/// One release, on one day, that nobody can stop.
export function lockParams({ amountZec, unlockAt, payout, refund }) {
  const amount = zatoshi(amountZec);
  checkRelease(amount);
  checkAddresses(payout, refund, 'Add the refund address.');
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
  checkAddresses(payout, refund, 'Add your refund address.');
  if (stoppable && !HEX32.test(payer || '')) throw new Error('A stoppable grant needs the payer account.');
  return { amount: String(amount), every: step, first_due: secs(firstAt), periods: String(n), stop: stoppable ? 'payer' : 'nobody', payer: stoppable ? payer : '', payout_address: payout, refund_address: refund };
}

/// The state words ZynScan uses too.
export const STATES = { active: 'Active', unfunded: 'Waiting for payment', ended: 'Ended', cancelled: 'Stopped' };

const cap = (t) => t[0].toUpperCase() + t.slice(1);

/// What the lock page makes (lockParams): one daily release that nobody can stop.
export const isLock = (s) => s.stop === 'nobody' && s.every?.unit === 'days' && Number(s.every?.count) === 1
  && s.remaining != null && Number(s.index) + Number(s.remaining) === 1;

/// The same stop words as the forms and ZynScan.
export const stopText = (canStop) => (canStop ? 'Grantor can stop it' : 'No one can stop it');

/// The lock page's rows from a public `zyn_paySchedules` row. Never an address or id.
export function releaseRows(s, nowSecs) {
  const zat = (fixed) => BigInt(fixed) / 10_000_000_000n; // the chain counts 1e18 to a ZEC
  const done = Number(s.index);
  const total = s.remaining == null ? null : done + Number(s.remaining);
  const ended = s.state === 'ended' || s.state === 'cancelled';
  const next = s.nextDue == null || ended ? 'None' : `${when(s.nextDue)}${s.nextDue <= nowSecs ? ' (due)' : ''}`;
  // A stop is the end: no release comes after it.
  const stopped = s.state === 'cancelled';
  const end = stopped ? [['End', 'Stopped']] : total == null ? [] : [['Last release', when(dueAt(s.firstDue, s.every, total - 1))]];
  let schedule;
  if (total === 1 && isLock(s)) schedule = [['Unlocks', when(s.firstDue)]];
  else if (total === 1) schedule = stopped ? end : [['Release on', when(s.firstDue)]];
  else schedule = [['First release', when(s.firstDue)], ['Step', cap(stepText(s.every))], ...end];
  // After a stop the releases made are all there will be.
  const releases = stopped ? `${done}` : total == null ? `${done} so far` : `${done} of ${total}`;
  return [
    ['Per release', zecText(zat(s.amount))],
    ...schedule,
    ['Releases', releases],
    ['Next release', next],
    ['Released', zecText(zat(s.released))],
    ['Stop', stopText(s.stop === 'payer' && !ended)],
    ['State', STATES[s.state] || s.state],
  ];
}

/// For a grant paid for fewer releases than its terms planned (the node's
/// `planned`; null when the node does not hold the intake, and then nothing is
/// said): the rest of the payment went back to the refund address.
export function fundedNote(s) {
  if (s.planned == null || s.remaining == null) return null;
  const funded = Number(s.index) + Number(s.remaining);
  const planned = Number(s.planned);
  return funded < planned ? `Funded ${funded} of ${planned} releases; the rest was sent back.` : null;
}
