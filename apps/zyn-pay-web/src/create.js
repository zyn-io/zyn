import { lockParams, vestingParams, zatoshi, zecText, scheduleRows, stopText } from './terms.js';
import { viewLink } from './link.js';
import { makeIntake as realMakeIntake, paymentUri } from './intake.js';
import { identityOf } from './account.js';
import { saveEntropy } from './passkey.js';

const hex = (u8) => [...u8].map((x) => x.toString(16).padStart(2, '0')).join('');

/// The pages in order: a stoppable grant keeps its stop key before it is paid.
export function steps(kind, { stoppable, passkeysAvailable } = {}) {
  if (kind === 'vesting' && stoppable) return ['details', passkeysAvailable ? 'key' : 'words', 'pay'];
  return ['details', 'pay'];
}

/// Throws the plain-sentence error if the terms are not acceptable; run before any key is saved.
export function checkTerms(kind, form) {
  if (kind === 'lock') return lockParams(form);
  return vestingParams({ ...form, payer: '0'.repeat(64) });
}

const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

/// The name a stop key is saved under, one per grant:
/// `Stop key · 1 ZEC vesting · 26 Oct 2026 · 3fa0c1` (total, first release in UTC, the hidden account's first 6 hex).
export function stopKeyLabel({ totalZec, firstAt, entropy }) {
  const d = new Date(Number(firstAt) * 1000);
  const day = Number.isFinite(d.getTime()) ? `${d.getUTCDate()} ${MONTHS[d.getUTCMonth()]} ${d.getUTCFullYear()}` : 'no date';
  return `Stop key · ${zecText(zatoshi(totalZec))} vesting · ${day} · ${hex(identityOf(entropy).account).slice(0, 6)}`;
}

export const UNEXPECTED = 'The node gave an unexpected answer. Nothing was created on your side; try again.';

/// Build the terms, ask the node for an intake and return what the payer needs.
/// A stoppable grant's key (`form.entropy`) is saved first; if that fails nothing is created.
export async function create(kind, form, { saveKey = (e) => saveEntropy(e, stopKeyLabel({ ...form, entropy: e })), makeIntake = realMakeIntake, config } = {}) {
  let params;
  if (kind === 'lock') {
    params = lockParams(form);
  } else {
    let payer = '';
    if (form.stoppable) {
      if (!(form.entropy instanceof Uint8Array)) throw new Error('Save the stop key first.');
      await saveKey(form.entropy);
      payer = hex(identityOf(form.entropy).account);
    }
    params = vestingParams({ ...form, payer });
  }
  const { intake, address } = await makeIntake(config, params);
  // The id becomes the only handle to what is paid: never show a link the node did not make.
  if (typeof intake !== 'string' || !/^[0-9a-f]{64}$/.test(intake)) throw new Error(UNEXPECTED);
  const total = BigInt(params.amount) * BigInt(params.periods);
  const link = kind === 'lock' ? viewLink(intake) : viewLink(intake, { planned: params.periods, payer: params.payer });
  return { uri: paymentUri(address, total), address, link, total };
}

/// `1.5` for 150000000n zatoshi: what to type into a wallet.
export const exactZec = (zat) => zecText(zat).replace(/ ZEC$/, '');

const shortAddress = (a) => (a.length > 20 ? `${a.slice(0, 10)}…${a.slice(-6)}` : a);

/// What the pay step repeats next to the QR: the amount, the beneficiary, the
/// unlock date or release schedule, and who can stop it. Terms already checked.
export function paySummary(kind, form) {
  if (kind === 'lock') {
    return [
      ['Amount', zecText(zatoshi(form.amountZec))],
      ['Beneficiary', shortAddress(form.payout)],
      ...scheduleRows({ unlockAt: form.unlockAt }),
      ['Stop', stopText(false)],
    ];
  }
  const total = zatoshi(form.totalZec);
  return [
    ['Amount', zecText(total)],
    ['Beneficiary', shortAddress(form.payout)],
    ['Per release', zecText(total / BigInt(Number(form.releases)))],
    ...scheduleRows({ firstAt: form.firstAt, step: form.step, releases: form.releases }),
    ['Stop', stopText(!!form.stoppable)],
  ];
}
