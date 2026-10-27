import { rpcPost } from '../../nap-web/src/object.js';
import { paymentRequest } from '../../nap-web/src/zip321.js';

const hex = (u8) => [...u8].map((x) => x.toString(16).padStart(2, '0')).join('');

/// Ask the node for an intake: { intake, address, payout }. A random nonce is added when `params` has none.
/// Asked once: after a network error the node may already have made an intake,
/// and a silent retry would make a second one.
export async function makeIntake(config, params) {
  const nonce = params.nonce || hex(crypto.getRandomValues(new Uint8Array(32)));
  const id = crypto.randomUUID();
  let response;
  try {
    response = await rpcPost(config.rpcUrl, { jsonrpc: '2.0', id, method: 'zyn_payIntake', params: [], ...params, nonce }, { attempts: 1 });
  } catch (e) {
    if (e?.name === 'TypeError') throw new Error('The node could not be reached. Try again.');
    throw e;
  }
  if (!response.ok) throw new Error(`The chain answered HTTP ${response.status}`);
  const body = await response.json();
  if (body.id !== id) throw new Error('The chain answered a different question');
  if (body.error) throw new Error(body.error.message || 'The chain refused');
  return body.result;
}

/// The ZIP-321 request any Zcash wallet can pay.
export const paymentUri = (address, zatoshi) => paymentRequest({ address, zatoshi });
