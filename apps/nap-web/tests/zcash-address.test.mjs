// A ZEC withdrawal's destination commitment is the browser's own (NAP-1).
//
// The custodians pay whoever reveals an address and salt matching the
// commitment the holder signed. When the node computed that commitment, a
// node that lied could have the holder sign a commitment to the attacker's
// address while the card showed the holder's own. Now Nap computes it from
// the address on the card, and a node answer that differs stops the
// withdrawal before anything is signed.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

import { zcashDestination, zcashExitCommitment } from '../src/zcash-address.js';

const store = new Map();
globalThis.localStorage = { getItem: (k) => (store.has(k) ? store.get(k) : null), setItem: (k, v) => store.set(k, String(v)), removeItem: (k) => store.delete(k) };
const { withdrawZec } = await import('../src/bridges.js');
const { deriveIdentity } = await import('../src/core.js');

const hex = (b) => Buffer.from(b).toString('hex');
const v = JSON.parse(readFileSync(new URL('./object-vectors.json', import.meta.url), 'utf8')).market;
const NONCE = new Uint8Array(32).fill(0x6e);
const exits = [['exit_zcash_t1', 'mainnet'], ['exit_zcash_t3', 'mainnet'], ['exit_zcash_u1', 'mainnet'], ['exit_zcash_tm', 'testnet'], ['exit_zcash_utest', 'testnet']];

test('the browser commits to each kind of Zcash address exactly as the custodians do', () => {
  for (const [name, network] of exits) {
    const [address, want] = v[name].split(' ');
    assert.equal(hex(zcashExitCommitment(address, NONCE, network)), want, name);
  }
  assert.deepEqual(exits.map(([name, n]) => zcashDestination(v[name].split(' ')[0], n).kind), [0, 1, 2, 0, 2]);
});

test('an address the vault cannot pay on this network is refused, not committed to', () => {
  const [u1] = v.exit_zcash_u1.split(' ');
  const [t1] = v.exit_zcash_t1.split(' ');
  assert.equal(zcashDestination(u1, 'testnet'), null, 'a mainnet address on testnet');
  assert.equal(zcashDestination(t1, 'testnet'), null);
  assert.equal(zcashDestination(`${u1.slice(0, -1)}${u1.endsWith('q') ? 'p' : 'q'}`, 'mainnet'), null, 'a typo fails the checksum');
  assert.equal(zcashDestination(`${t1.slice(0, -1)}${t1.endsWith('1') ? '2' : '1'}`, 'mainnet'), null);
  assert.equal(zcashDestination('zs1notanaddress', 'mainnet'), null);
  assert.equal(zcashDestination('', 'mainnet'), null);
  assert.equal(zcashDestination(u1, 'regtest'), null);
  assert.throws(() => zcashExitCommitment(u1, NONCE, 'testnet'), /not a Zcash address/);
});

// ---- withdrawZec against a node that answers with someone else's commitment ----

const identity = deriveIdentity('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art');
const config = { chain: 26460, zcashPrefix: 'u1', rpcUrl: 'https://chain.test/', zecAsset: '11'.repeat(32) };
let commitmentReply = null; // (address, salt) -> what zyn_exitCommitment answers
const asked = [];
globalThis.fetch = async (url, init) => {
  const body = JSON.parse(init.body);
  asked.push(body.method);
  const reply = (result) => new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200 });
  switch (body.method) {
    case 'zyn_exitCommitment': return reply({ destination: commitmentReply(body.address, body.salt) });
    case 'zyn_market': return reply({ fees: { bridge_bps: 0 } });
    default: return reply(null);
  }
};

test('withdrawZec refuses a commitment it did not compute', async () => {
  const [u1] = v.exit_zcash_u1.split(' ');
  commitmentReply = () => hex(crypto.getRandomValues(new Uint8Array(32)));
  asked.length = 0;
  await assert.rejects(withdrawZec(config, identity, [], u1, '1', 0n), /does not match/);
  assert.ok(!asked.includes('zyn_submitSigned') && !asked.includes('zyn_status'), 'nothing was signed or sent');
  assert.equal(store.get(`nap.exits.${config.chain}.${identity.accountHex}`) ?? null, null, 'no exit is kept to reveal');
});

test('withdrawZec goes on to fund the exit when the node agrees with the browser', async () => {
  const [u1] = v.exit_zcash_u1.split(' ');
  commitmentReply = (address, salt) => hex(zcashExitCommitment(address, Uint8Array.from(Buffer.from(salt, 'hex')), 'mainnet'));
  // No notes held: it gets as far as funding, past the check.
  await assert.rejects(withdrawZec(config, identity, [], u1, '1', 0n), (e) => !/does not match/.test(e.message));
});

test('withdrawZec refuses an address the browser cannot read before asking the node', async () => {
  asked.length = 0;
  await assert.rejects(withdrawZec(config, identity, [], 'utest1h6sfz7alnztp0vst6u0s8sxj9zhzrv5s7qjy5897qcdse75epp43x4uus90naxaea973q22nshuggyywujdj5zulckj2vppz85x2t407', '1', 0n), /not a Zcash address/);
  assert.deepEqual(asked, []);
});
