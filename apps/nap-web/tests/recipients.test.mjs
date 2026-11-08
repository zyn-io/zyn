// Where ZEC goes in and out by a Zcash address, when the node is the one who
// says (NAP-2).
//
// Until the custodians sign the deposit addresses they issue, the node's word
// is all Nap has for "this is your deposit address" and "this address is a
// Zyn account". What Nap can do without them: hold a deposit address to the
// first one it saw for the account (the vault derives it by a fixed rule, so
// it never changes), and show which account an address resolved to, with the
// choice to pay the address on Zcash instead.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';

// pocket.js reads its build mode through origin.js (import.meta.env, set by
// Vite); here it is the plain web build.
registerHooks({
  load(url, context, nextLoad) {
    const r = nextLoad(url, context);
    if (!url.endsWith('/src/origin.js')) return r;
    return { ...r, format: 'module', source: String(r.source).replace(/import\.meta\.env/g, '({})') };
  },
});
globalThis.location = { origin: 'https://nap.zyn-network.com', search: '' };

const store = new Map();
globalThis.localStorage = { getItem: (k) => (store.has(k) ? store.get(k) : null), setItem: (k, v) => store.set(k, String(v)), removeItem: (k) => store.delete(k) };

const { depositAddress, resolveRecipient } = await import('../src/pocket.js');
const { METHODS } = await import('../src/connect-ops.js');
const { deriveIdentity } = await import('../src/core.js');

const v = JSON.parse(readFileSync(new URL('./object-vectors.json', import.meta.url), 'utf8')).market;
const [U1] = v.exit_zcash_u1.split(' ');
const [T1] = v.exit_zcash_t1.split(' ');
const [UTEST] = v.exit_zcash_utest.split(' ');

const identity = deriveIdentity('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art');
const config = { chain: 26460, zcash: 'ZEC mainnet', zcashPrefix: 'u1', rpcUrl: 'https://chain.test/' };

let deposit = U1;
let resolves = null;
const asked = [];
globalThis.fetch = async (url, init) => {
  const body = JSON.parse(init.body);
  asked.push(body.method);
  const reply = (result) => new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200 });
  switch (body.method) {
    case 'zyn_depositAddress': return reply({ address: deposit, registered: true });
    case 'zyn_resolveAddress': return reply({ account: resolves });
    default: return reply(null);
  }
};

test('a deposit address that is not an Orchard address on this network is refused', async () => {
  store.clear();
  for (const wrong of [T1, UTEST, `u1${'q'.repeat(100)}`]) {
    deposit = wrong;
    await assert.rejects(depositAddress(config, identity), /not a ZEC mainnet deposit address/, wrong);
  }
});

test('depositAddress keeps the first address it saw and refuses a different one later', async () => {
  store.clear();
  deposit = U1;
  assert.equal(await depositAddress(config, identity), U1);
  assert.equal(await depositAddress(config, identity), U1, 'the same address again is fine');
  // A node that now answers with another (valid) address.
  deposit = await anotherMainnetAddress();
  assert.notEqual(deposit, U1);
  await assert.rejects(depositAddress(config, identity), /different deposit address/);
  // Nap Connect's deposit read is held to the same pin.
  const ctx = { config, identity };
  await assert.rejects(METHODS.zyn_bridgeDeposit.run(ctx, { key: 'zec' }), /different deposit address/);
  deposit = U1;
  assert.deepEqual(await METHODS.zyn_bridgeDeposit.run(ctx, { key: 'zec' }), { key: 'zec', address: U1 });
});

test('a Zcash address the node resolves comes back with the address beside the account', async () => {
  resolves = 'ab'.repeat(32);
  assert.deepEqual(await resolveRecipient(config, identity, U1, { isZec: true, isItem: false }), { to: resolves, external: null, via: U1 });
  assert.deepEqual(await resolveRecipient(config, identity, resolves, { isZec: true, isItem: false }), { to: resolves, external: null, via: null });
});

test('the holder can pay a resolved address on Zcash instead, without asking the node', async () => {
  resolves = 'ab'.repeat(32);
  asked.length = 0;
  assert.deepEqual(await resolveRecipient(config, identity, U1, { isZec: true, isItem: false, onZcash: true }), { to: null, external: U1, via: null });
  assert.deepEqual(asked, []);
  await assert.rejects(resolveRecipient(config, identity, U1, { isZec: false, isItem: true, onZcash: true }), /item cannot leave Zyn/);
});

/// A second well-formed mainnet unified address: U1's Orchard receiver with
/// a P2PKH item beside it.
async function anotherMainnetAddress() {
  const { zcashDestination } = await import('../src/zcash-address.js');
  const orchard = zcashDestination(U1, 'mainnet').bytes;
  return encodeUnified('u', [[0x00, new Uint8Array(20).fill(0x11)], [0x03, orchard]]);
}

// ZIP 316 encoding, for the test only: items, HRP padding, F4Jumble, bech32m.
async function encodeUnified(hrp, items) {
  const { blake2b } = await import('@noble/hashes/blake2.js');
  const te = new TextEncoder();
  const body = [];
  for (const [t, b] of items) body.push(t, b.length, ...b);
  const pad = new Uint8Array(16); pad.set(te.encode(hrp));
  const m = Uint8Array.from([...body, ...pad]);
  const pers = (tag, a, b, c) => { const p = new Uint8Array(16); p.set(te.encode(tag)); p[13] = a; p[14] = b; p[15] = c; return p; };
  const xor = (a, b) => a.map((x, i) => x ^ b[i]);
  const H = (i, u, len) => blake2b(u, { dkLen: len, personalization: pers('UA_F4Jumble_H', i, 0, 0) });
  const G = (i, u, len) => { const out = new Uint8Array(Math.ceil(len / 64) * 64); for (let j = 0; j * 64 < len; j++) out.set(blake2b(u, { dkLen: 64, personalization: pers('UA_F4Jumble_G', i, j & 0xff, j >> 8) }), j * 64); return out.slice(0, len); };
  const l = Math.min(64, m.length >> 1);
  const a = m.slice(0, l), b = m.slice(l);
  const x = xor(b, G(0, a, b.length));
  const y = xor(a, H(0, x, l));
  const d = xor(x, G(1, y, x.length));
  const c = xor(y, H(1, d, l));
  const jumbled = Uint8Array.from([...c, ...d]);
  const CHARSET = 'qpzry9x8gf2tvdw0s3jn54khce6mua7l';
  const GEN = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
  const polymod = (vals) => { let chk = 1; for (const v of vals) { const top = chk >>> 25; chk = ((chk & 0x1ffffff) << 5) ^ v; for (let i = 0; i < 5; i++) if ((top >>> i) & 1) chk ^= GEN[i]; } return chk >>> 0; };
  const expand = [...hrp].map((ch) => ch.charCodeAt(0) >> 5).concat([0], [...hrp].map((ch) => ch.charCodeAt(0) & 31));
  const data = []; let acc = 0, bits = 0;
  for (const byte of jumbled) { acc = ((acc << 8) | byte) & 0xffff; bits += 8; while (bits >= 5) { bits -= 5; data.push((acc >> bits) & 31); } }
  if (bits) data.push((acc << (5 - bits)) & 31);
  const mod = polymod([...expand, ...data, 0, 0, 0, 0, 0, 0]) ^ 0x2bc830a3;
  const check = Array.from({ length: 6 }, (_, i) => (mod >> (5 * (5 - i))) & 31);
  return `${hrp}1${[...data, ...check].map((k) => CHARSET[k]).join('')}`;
}
