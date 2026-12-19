// The post-quantum Zyn account (DECISIONS §200.5–200.9): an account owned by
// a Bonsai key (scheme 4) instead of Ed25519. It is an account of its own —
// its own ID, viewing key, nullifier key and notes — made from the same
// phrase, and nothing on the chain links it to the wallet's main account.
//
// It behaves like the main account everywhere a wallet signs: `submitIntent`
// (ledger.js) sees `scheme: 'bonsai'` and frames the intent with a Bonsai
// signature instead. The signature comes from the Zcash core (`core.sign`):
// the worker's copy in the page, the wasm itself in the tests.
import { x25519 } from '@noble/curves/ed25519.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { hkdf } from '@noble/hashes/hkdf.js';
import { accountOf, BONSAI_KEY_BYTES, bonsaiFrom, hex, objectCall, registerIntent, scan, SCHEME_BONSAI } from './object.js';
import { call, submitIntent } from './ledger.js';

export { bonsaiFrom };

/// Whether this network takes post-quantum accounts at all. Mainnet does not
/// (its activation is u64::MAX), so nothing about them is shown there.
export const pqOffered = (config) => bonsaiFrom(config?.chain) !== null;

/// The account's object-ledger keys, from its Bonsai secret by their own
/// salts: a restore finds the same notes, and neither key can sign.
const te = new TextEncoder();
const subkey = (secret, salt, info) => hkdf(sha256, secret, te.encode(salt), te.encode(info), 32);
export const PQ_DERIVATION = Object.freeze({
  viewing: ['nap.zyn.bonsai.viewing.v1', 'viewing'],
  nullifier: ['nap.zyn.bonsai.nullifier.v1', 'nullifier'],
});

/// The post-quantum account for `secret` (the identity's `zynBonsai`, 60
/// bytes). `core` is `{ publicKey(secret), sign(secret, payload) }`.
export async function pqIdentity(secret, core) {
  if (!(secret instanceof Uint8Array) || secret.length !== 60) throw new Error('This wallet has no post-quantum key');
  const publicKey = new Uint8Array(await core.publicKey(secret));
  if (publicKey.length !== BONSAI_KEY_BYTES) throw new Error('A Bonsai key is 40 bytes');
  const account = accountOf(publicKey, SCHEME_BONSAI);
  return {
    scheme: 'bonsai',
    publicKey,
    account,
    accountHex: hex(account),
    viewing: subkey(secret, ...PQ_DERIVATION.viewing),
    nullifier: subkey(secret, ...PQ_DERIVATION.nullifier),
    sign: async (payload) => new Uint8Array(await core.sign(secret, payload)),
  };
}

/// Whether the account has published where it is paid (it is "open").
export async function pqRegistered(config, pq) {
  const r = await objectCall(config.rpcUrl, 'zyn_viewingKey', { account: pq.accountHex })
    .catch((e) => { if (/has not registered/.test(String(e?.message))) return null; throw e; });
  return /^[0-9a-f]{64}$/.test(String(r?.viewing || ''));
}

/// Open the account: publish its viewing key, signed by its Bonsai key.
/// Nothing to do when it already has.
export async function openPq(config, pq) {
  if (await pqRegistered(config, pq)) return false;
  await submitIntent(config, pq, registerIntent(pq.account, x25519.getPublicKey(pq.viewing)));
  return true;
}

/// What the account holds: the notes it can open, unspent.
export async function loadPqHeld(config, pq) {
  const published = await call(config, 'zyn_published');
  return scan(published, { secret: pq.viewing, nkey: pq.nullifier, owner: pq.account }).held;
}

/// The held notes summed per asset, named by `nameOf` (the main pocket's).
export function pqCoins(held, nameOf = (a) => `${a.slice(0, 8)}…`) {
  const sums = new Map();
  for (const h of held) sums.set(h.asset, (sums.get(h.asset) || 0n) + h.amount);
  return [...sums].filter(([, v]) => v > 0n).map(([asset, amount]) => ({ asset, amount, symbol: nameOf(asset) }))
    .sort((a, b) => a.symbol.localeCompare(b.symbol));
}
