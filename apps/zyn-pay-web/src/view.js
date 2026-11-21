import { objectCall } from '../../nap-web/src/object.js';
import { submitIntent } from '../../nap-web/src/ledger.js';
import { payCancelIntent } from '../../nap-web/src/market.js';
import { identityOf } from './account.js';
import { STATES } from './terms.js';
import { SCAN_URL } from './config.js';
import { viewLink } from './link.js';

const HEX32 = /^[0-9a-f]{64}$/;
const unhex = (h) => Uint8Array.from(h.match(/../g), (b) => parseInt(b, 16));
const hex = (u8) => [...u8].map((x) => x.toString(16).padStart(2, '0')).join('');

const ask = (url, fields) => objectCall(url, 'zyn_paySchedules', fields);

/// The public row for `id`, or null: unknown, not yet paid, or not public. A
/// schedule that is not public is never shown.
export async function loadLock(config, id, rpc = ask) {
  if (!HEX32.test(id || '')) return null;
  const rows = await rpc(config.rpcUrl, { ids: id });
  const s = Array.isArray(rows) ? rows.find((r) => r && r.id === id) : null;
  return s && s.public === true ? s : null;
}

/// Where an intake stands when it has no public schedule: `waiting`, `scheduled`,
/// `returned` (the payment did not set up the lock and goes back to the refund
/// address) or `kept` (too small to send back). A node that does not answer reads as waiting.
export async function intakeStatus(config, id, rpc = objectCall) {
  if (!HEX32.test(id || '')) return 'waiting';
  try {
    const r = await rpc(config.rpcUrl, 'zyn_payIntakeStatus', { intake: id });
    return ['waiting', 'scheduled', 'returned', 'kept'].includes(r?.state) ? r.state : 'waiting';
  } catch {
    return 'waiting';
  }
}

/// `noun` is `lock` or `grant`; without a schedule the page cannot tell which.
export const returnedText = (noun = 'lock or grant') => `The payment did not set up this ${noun} and was sent back to the refund address.`;
export const KEPT = 'The payment was below 0.001 ZEC, too small to send back, and went to the team treasury.';

/// "Waiting for payment", "Active", "Ended" or "Stopped", as on ZynScan.
export function stateText(s, waitingForPayment = false) {
  if (waitingForPayment || !s) return 'Waiting for payment';
  return STATES[s.state] || s.state;
}

/// Whether the Stop vesting control shows.
export const canStop = (s) => s.stop === 'payer' && (s.state === 'active' || s.state === 'unfunded');

/// The lock on ZynScan; the id stays in the fragment.
export const scanLink = (id) => `${SCAN_URL}/?network=testnet#/lock/${id}`;

export const WRONG_WORDS = "These words are not this grant's stop key.";
export const WRONG_PASSKEY = "This passkey is not this grant's stop key.";

/// Stop a vesting grant as its payer: the unreleased ZEC goes to the refund address.
/// `payer` is the account the node's row names (64 hex). A key whose account is
/// not it is refused here, so nothing is signed or sent for it.
export async function stop(config, entropy, id, { payer, wrongKey = WRONG_WORDS, submit = submitIntent } = {}) {
  if (typeof payer !== 'string' || !HEX32.test(payer) || /^0+$/.test(payer)) throw new Error('This node does not say whose stop key this is. Nothing was signed.');
  const identity = identityOf(entropy);
  if (hex(identity.account) !== payer) throw new Error(wrongKey);
  return submit(config, identity, payCancelIntent({ payer: identity.account, schedule: unhex(id) }));
}

/// The public grants a stop key can stop, newest first, as view links (`zyn_payByPayer`).
export async function findByStopKey(config, entropy, rpc = objectCall) {
  const payer = hex(identityOf(entropy).account);
  const r = await rpc(config.rpcUrl, 'zyn_payByPayer', { payer });
  const ids = Array.isArray(r?.ids) ? r.ids.filter((i) => typeof i === 'string' && HEX32.test(i)) : [];
  return ids.map((i) => viewLink(i));
}
