import { lockParams, vestingParams } from './terms.js';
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

/// Build the terms, ask the node for an intake and return what the payer needs.
/// A stoppable grant's key (`form.entropy`) is saved first; if that fails nothing is created.
export async function create(kind, form, { saveKey = (e) => saveEntropy(e, 'Zyn stop key'), makeIntake = realMakeIntake, config } = {}) {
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
  const total = BigInt(params.amount) * BigInt(params.periods);
  return { uri: paymentUri(address, total), address, link: `view.html#${intake}` };
}
