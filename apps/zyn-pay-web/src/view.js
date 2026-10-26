import { objectCall } from '../../nap-web/src/object.js';
import { submitIntent } from '../../nap-web/src/ledger.js';
import { payCancelIntent } from '../../nap-web/src/market.js';
import { identityOf } from './account.js';
import { SCAN_URL } from './config.js';

const HEX32 = /^[0-9a-f]{64}$/;
const unhex = (h) => Uint8Array.from(h.match(/../g), (b) => parseInt(b, 16));

const ask = (url, fields) => objectCall(url, 'zyn_paySchedules', fields);

/// The public row for `id`, or null: unknown, not yet paid, or not public. A
/// schedule that is not public is never shown.
export async function loadLock(config, id, rpc = ask) {
  if (!HEX32.test(id || '')) return null;
  const rows = await rpc(config.rpcUrl, { ids: id });
  const s = Array.isArray(rows) ? rows.find((r) => r && r.id === id) : null;
  return s && s.public === true ? s : null;
}

/// Where an intake stands when it has no public schedule: `waiting`, `scheduled`
/// or `returned` (the payment did not set up the lock and goes back to the refund
/// address). A node that does not answer reads as waiting.
export async function intakeStatus(config, id, rpc = objectCall) {
  if (!HEX32.test(id || '')) return 'waiting';
  try {
    const r = await rpc(config.rpcUrl, 'zyn_payIntakeStatus', { intake: id });
    return ['waiting', 'scheduled', 'returned'].includes(r?.state) ? r.state : 'waiting';
  } catch {
    return 'waiting';
  }
}

export const RETURNED = 'The payment did not set up this lock and was sent back to the refund address.';

/// "Waiting for payment", "Active", "Finished" or "Stopped".
export function stateText(s, waitingForPayment = false) {
  if (waitingForPayment || !s) return 'Waiting for payment';
  return { unfunded: 'Waiting for payment', active: 'Active', ended: 'Finished', cancelled: 'Stopped' }[s.state] || s.state;
}

/// Whether the Stop vesting control shows.
export const canStop = (s) => s.stop === 'payer' && (s.state === 'active' || s.state === 'unfunded');

/// The lock on ZynScan; the id stays in the fragment.
export const scanLink = (id) => `${SCAN_URL}/?network=testnet#/lock/${id}`;

/// Stop a vesting grant as its payer: the unreleased ZEC goes to the refund address.
export async function stop(config, entropy, id, { submit = submitIntent } = {}) {
  const identity = identityOf(entropy);
  return submit(config, identity, payCancelIntent({ payer: identity.account, schedule: unhex(id) }));
}
