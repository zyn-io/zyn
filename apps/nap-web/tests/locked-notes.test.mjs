// WAL-10: a note locked to a witness is never picked as a Connect input.
import test from 'node:test';
import assert from 'node:assert/strict';
import { x25519 } from '@noble/curves/ed25519.js';
import { deriveIdentity } from '../src/core.js';
import { loadHoldings } from '../src/ledger.js';
import { commitment, hex, sealNote } from '../src/object.js';
import { offlineKey } from '../src/offline.js';

const store = new Map();
globalThis.localStorage = { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, String(v)), removeItem: (k) => store.delete(k) };
const identity = deriveIdentity('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about');
const ZEC = 'e0'.repeat(32);
const config = { id: 't', chain: 7, rpcUrl: 'https://chain.test/rpc', zecAsset: ZEC };
const note = (b, amount) => ({ asset: Uint8Array.from(Buffer.from(ZEC, 'hex')), amount, owner: identity.account, nonce: new Uint8Array(32).fill(b) });
const notes = [note(1, 5n * 10n ** 18n), note(2, 3n * 10n ** 18n)];
const outputs = notes.map((n, i) => {
  const enc = sealNote(x25519.getPublicKey(identity.viewing), new Uint8Array(32).fill(9 + i), n);
  return { commitment: hex(commitment(n, identity.account)), epk: hex(enc.epk), ciphertext: hex(enc.ciphertext) };
});
globalThis.fetch = async (_u, init) => {
  const body = JSON.parse(init.body);
  const result = body.method === 'zyn_published' ? { outputs, nullifiers: [] } : [];
  return new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200 });
};

test('Connect\'s holdings leave out notes the wallet locked for offline use', async () => {
  let h = await loadHoldings(config, identity, []);
  assert.equal(h.held.length, 2);
  store.set(offlineKey(7, identity.accountHex), JSON.stringify({ coins: [{ commitment: outputs[0].commitment }] }));
  h = await loadHoldings(config, identity, []);
  assert.deepEqual(h.held.map((x) => x.commitment), [outputs[1].commitment]);
  assert.equal(h.balances.get(ZEC), 3n * 10n ** 18n, 'nor counted as spendable');
  // Junk in the store locks nothing and breaks nothing.
  store.set(offlineKey(7, identity.accountHex), '{not json');
  assert.equal((await loadHoldings(config, identity, [])).held.length, 2);
});
