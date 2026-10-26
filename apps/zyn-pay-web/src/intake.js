import { objectCall } from '../../nap-web/src/object.js';
import { paymentRequest } from '../../nap-web/src/zip321.js';

const hex = (u8) => [...u8].map((x) => x.toString(16).padStart(2, '0')).join('');

/// Ask the node for an intake: { intake, address, payout }. A random nonce is added when `params` has none.
export async function makeIntake(config, params) {
  const nonce = params.nonce || hex(crypto.getRandomValues(new Uint8Array(32)));
  return objectCall(config.rpcUrl, 'zyn_payIntake', { ...params, nonce });
}

/// The ZIP-321 request any Zcash wallet can pay.
export const paymentUri = (address, zatoshi) => paymentRequest({ address, zatoshi });
