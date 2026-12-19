// The post-quantum Zyn account in Nap (§200.5–200.9): offered only where the
// chain takes Bonsai, opened by a Bonsai-signed Register, and used like the
// main account — its sends go out in Bonsai frames through submitIntent.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { registerHooks } from 'node:module';
import { x25519 } from '@noble/curves/ed25519.js';
import { initSync, zynBonsaiPublicKey, zynBonsaiSign } from '../src/zec-pkg/nap_zec.js';
import { accountOf, bonsaiSignedFrame, commitment, registerIntent, sealNote, SCHEME_BONSAI, vmId } from '../src/object.js';
import { deriveIdentity, hex } from '../src/core.js';
import { loadPqHeld, openPq, pqCoins, pqIdentity, pqOffered, pqRegistered } from '../src/pq-account.js';
import { submitIntent } from '../src/ledger.js';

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
const { payOnZyn } = await import('../src/pocket.js');

initSync({ module: readFileSync(new URL('../src/zec-pkg/nap_zec_bg.wasm', import.meta.url)) });
const core = { publicKey: async (s) => zynBonsaiPublicKey(s), sign: async (s, p) => zynBonsaiSign(s, p) };
const WORDS = 'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art';
const unhex = (s) => new Uint8Array(Buffer.from(s, 'hex'));
const ASSET = 'ab'.repeat(32);
const testnet = { chain: 212, network: 'Zyn testnet', rpcUrl: 'https://node.test/rpc' };

// A node: status, published notes, viewing keys, and the frames it is handed.
const node = { chain: 212, epoch: 360_000, outputs: [], registered: new Map(), frames: [] };
globalThis.fetch = async (url, init) => {
  const body = JSON.parse(init.body);
  const answer = (result) => new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200 });
  const refuse = (message) => new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, error: { code: -32000, message } }), { status: 200 });
  switch (body.method) {
    case 'zyn_status': return answer({ chain: node.chain, epoch: node.epoch });
    case 'zyn_published': return answer({ outputs: node.outputs, nullifiers: [] });
    case 'zyn_viewingKey': return node.registered.has(body.account) ? answer({ viewing: node.registered.get(body.account) }) : refuse('that account has not registered where to be paid, so nothing can be sent to it yet');
    case 'zyn_submitSigned': node.frames.push(unhex(body.frame)); return answer({ receipts_json: { version: 1, items: [{ type: 'Applied' }] } });
    default: return answer([]);
  }
};

/// A signed frame's parts, as zyn-vm/src/verify.rs reads them.
function readFrame(f) {
  const dv = new DataView(f.buffer, f.byteOffset);
  let at = 0;
  const take = (n) => { const out = f.subarray(at, at + n); at += n; return out; };
  const magic = new TextDecoder().decode(take(8));
  const kind = take(1)[0];
  const chain = dv.getUint32(at); at += 4;
  const vm = take(32);
  const validUntil = dv.getBigUint64(at); at += 8;
  const [count, scheme] = take(2);
  const key = take(scheme === SCHEME_BONSAI ? 40 : 32);
  const signature = take(scheme === SCHEME_BONSAI ? 7812 : 64);
  const len = dv.getUint32(at); at += 4;
  const intent = take(len);
  return { magic, kind, chain, vm, validUntil, count, scheme, key, signature, intent, rest: f.length - at };
}

test('offered only where the chain takes Bonsai: testnet 212 and devnet 7, never mainnet', () => {
  assert.equal(pqOffered({ chain: 212 }), true);
  assert.equal(pqOffered({ chain: 7 }), true);
  assert.equal(pqOffered({ chain: 26460 }), false);
  assert.equal(pqOffered({ chain: 1 }), false);
  assert.equal(pqOffered(undefined), false);
});

test('the account comes from the phrase, apart from the main account', async () => {
  const id = deriveIdentity(WORDS);
  const a = await pqIdentity(id.zynBonsai, core);
  const b = await pqIdentity(deriveIdentity(WORDS).zynBonsai, core);
  assert.equal(a.scheme, 'bonsai');
  assert.equal(a.publicKey.length, 40);
  assert.equal(a.accountHex, hex(accountOf(a.publicKey, SCHEME_BONSAI)));
  assert.equal(a.accountHex, b.accountHex, 'a restore finds the same account');
  assert.deepEqual(a.viewing, b.viewing);
  assert.deepEqual(a.nullifier, b.nullifier);
  assert.notEqual(a.accountHex, id.accountHex);
  assert.notEqual(hex(a.viewing), hex(id.viewing), 'its own viewing key: nothing links the two accounts');
  assert.notEqual(hex(a.nullifier), hex(id.nullifier));
  assert.notEqual(hex(a.viewing), hex(a.nullifier));
  await assert.rejects(pqIdentity(new Uint8Array(32), core), /no post-quantum key/);
  await assert.rejects(pqIdentity(undefined, core), /no post-quantum key/);
});

test('opening publishes the viewing key in one Bonsai frame, once', async () => {
  node.frames.length = 0;
  const pq = await pqIdentity(deriveIdentity(WORDS).zynBonsai, core);
  assert.equal(await pqRegistered(testnet, pq), false);
  assert.equal(await openPq(testnet, pq), true);
  assert.equal(node.frames.length, 1);
  const f = readFrame(node.frames[0]);
  assert.equal(f.magic, 'ZYNAUTH1');
  assert.equal(f.chain, 212);
  assert.deepEqual(f.vm, vmId());
  assert.equal(f.count, 1);
  assert.equal(f.scheme, SCHEME_BONSAI);
  assert.deepEqual(f.key, pq.publicKey);
  assert.equal(f.rest, 0);
  const intent = registerIntent(pq.account, x25519.getPublicKey(pq.viewing));
  assert.deepEqual(f.intent, intent);
  assert.equal(f.validUntil, 360_100n, 'the usual validity window');
  // Byte for byte the frame bonsaiSignedFrame builds (held to Rust by bonsai-zyn.test.mjs).
  assert.deepEqual(node.frames[0], await bonsaiSignedFrame(pq.publicKey, pq.sign, 212, 360_100, intent));
  node.registered.set(pq.accountHex, hex(x25519.getPublicKey(pq.viewing)));
  assert.equal(await openPq(testnet, pq), false, 'already open: nothing signed');
  assert.equal(node.frames.length, 1);
});

test('its notes are found with its own keys, and it sends in a Bonsai frame', async () => {
  node.frames.length = 0;
  const main = deriveIdentity(WORDS);
  const pq = await pqIdentity(main.zynBonsai, core);
  node.registered.set(main.accountHex, hex(x25519.getPublicKey(main.viewing)));
  node.registered.set(pq.accountHex, hex(x25519.getPublicKey(pq.viewing)));
  // 5 coins sealed to the post-quantum account, 2 to the main one.
  const pay = (owner, viewing, amount, n) => {
    const note = { asset: unhex(ASSET), amount, owner, nonce: new Uint8Array(32).fill(n) };
    const enc = sealNote(x25519.getPublicKey(viewing), new Uint8Array(32).fill(n + 100), note);
    return { commitment: hex(commitment(note, owner)), epk: hex(enc.epk), ciphertext: hex(enc.ciphertext) };
  };
  const WAD = 10n ** 18n;
  node.outputs = [pay(pq.account, pq.viewing, 3n * WAD, 1), pay(pq.account, pq.viewing, 2n * WAD, 2), pay(main.account, main.viewing, 2n * WAD, 3)];
  const held = await loadPqHeld(testnet, pq);
  assert.equal(held.length, 2, 'only the post-quantum account\'s notes');
  assert.deepEqual(pqCoins(held, () => 'TOK.zy'), [{ asset: ASSET, amount: 5n * WAD, symbol: 'TOK.zy' }]);

  await payOnZyn(testnet, pq, held, ASSET, 4n * WAD, main.accountHex);
  assert.equal(node.frames.length, 1);
  const f = readFrame(node.frames[0]);
  assert.equal(f.scheme, SCHEME_BONSAI);
  assert.deepEqual(f.key, pq.publicKey);
  assert.equal(f.intent[0], 2, 'a Spend');
  assert.deepEqual(f.intent.subarray(1, 33), pq.account, 'spent by the post-quantum account');
  assert.ok(node.frames[0].length > 7_900, `an ~8 KB frame (${node.frames[0].length} bytes)`);
});

test('refused before signing where the chain does not take Bonsai', async () => {
  node.frames.length = 0;
  const pq = await pqIdentity(deriveIdentity(WORDS).zynBonsai, core);
  const intent = registerIntent(pq.account, x25519.getPublicKey(pq.viewing));
  node.chain = 26460; node.epoch = 1_000;
  await assert.rejects(submitIntent({ chain: 26460, network: 'Zyn mainnet', rpcUrl: testnet.rpcUrl }, pq, intent), /Zyn mainnet does not take post-quantum accounts/);
  node.chain = 212; node.epoch = 359_199;
  await assert.rejects(submitIntent(testnet, pq, intent), /does not take post-quantum accounts/);
  assert.equal(node.frames.length, 0, 'nothing was signed or sent');
  node.epoch = 360_000;
});
