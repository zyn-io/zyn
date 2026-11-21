import test from 'node:test';
import assert from 'node:assert/strict';
import { rpId, saveEntropy, entropyFromPasskey, stopKeyHost, backupEligible } from '../src/passkey.js';

test('rpId is the pay host itself, so no other Zyn site can read a stop key', () => {
  assert.equal(rpId('pay.zyn-network.com'), 'pay.zyn-network.com');
  assert.equal(rpId('localhost'), 'localhost');
  assert.equal(rpId('127.0.0.1'), '127.0.0.1');
});

test('saveEntropy puts the entropy in user.id with the right rp', async () => {
  globalThis.location = { hostname: 'pay.zyn-network.com' };
  let seen;
  const entropy = new Uint8Array(32).fill(7);
  await saveEntropy(entropy, 'Vesting grant', { create: async (o) => { seen = o; return { response: {} }; } });
  const pk = seen.publicKey;
  assert.deepEqual(pk.rp, { id: 'pay.zyn-network.com', name: 'Zyn' });
  assert.deepEqual(pk.user.id, entropy);
  assert.equal(pk.user.name, 'Vesting grant');
  assert.equal(pk.authenticatorSelection.residentKey, 'required');
  assert.equal(pk.authenticatorSelection.userVerification, 'required');
  await assert.rejects(saveEntropy(new Uint8Array(5), 'x', { create: async () => {} }));
});

test('saveEntropy says a cancel quietly', async () => {
  globalThis.location = { hostname: 'localhost' };
  const cancel = { create: async () => { throw Object.assign(new Error('x'), { name: 'NotAllowedError' }); } };
  await assert.rejects(saveEntropy(new Uint8Array(32), 'x', cancel), (e) => e.quiet === true);
});

test('entropyFromPasskey returns userHandle and refuses a wrong length', async () => {
  globalThis.location = { hostname: 'pay.zyn-network.com' };
  let seen;
  const handle = new Uint8Array(32).fill(9);
  const ok = { get: async (o) => { seen = o; return { response: { userHandle: handle.buffer } }; } };
  assert.deepEqual(await entropyFromPasskey(ok), handle);
  assert.equal(seen.publicKey.rpId, 'pay.zyn-network.com');
  const short = { get: async () => ({ response: { userHandle: new Uint8Array(16).buffer } }) };
  await assert.rejects(entropyFromPasskey(short), /holds no/);
  const none = { get: async () => ({ response: {} }) };
  await assert.rejects(entropyFromPasskey(none));
  const cancel = { get: async () => { throw Object.assign(new Error('x'), { name: 'AbortError' }); } };
  await assert.rejects(entropyFromPasskey(cancel), (e) => e.quiet === true);
});

test('stop keys are saved only on pay.zyn-network.com or a local build', async () => {
  for (const h of ['pay.zyn-network.com', 'localhost', '127.0.0.1']) assert.equal(stopKeyHost(h), true, h);
  for (const h of ['zyn-network.com', 'jade.zyn-network.com', 'lend.zyn-network.com', 'evil-zyn-network.com', 'evilzyn-network.com', 'zyn-network.com.evil.com', 'pay.zyn-network.com.evil.com', 'zyn-pay.pages.dev', 'example.com', '']) assert.equal(stopKeyHost(h), false, h);
  for (const h of ['zyn-network.com', 'jade.zyn-network.com', 'evil-zyn-network.com', 'zyn-network.com.evil.com']) {
    globalThis.location = { hostname: h };
    await assert.rejects(saveEntropy(new Uint8Array(32), 'x', { create: async () => { throw new Error('reached create'); } }), /^Error: Open this page at pay\.zyn-network\.com to save a stop key\.$/, h);
  }
  globalThis.location = { hostname: 'zyn-pay.pages.dev' };
  let called = false;
  await assert.rejects(saveEntropy(new Uint8Array(32), 'x', { create: async () => { called = true; } }), /^Error: Open this page at pay\.zyn-network\.com to save a stop key\.$/);
  assert.equal(called, false);
});

// authenticatorData: 32 bytes of rp id hash, one flags byte, a 4-byte counter.
const authData = (flags) => { const b = new Uint8Array(37); b[32] = flags; return b.buffer; };
const cred = (flags) => ({ response: { getAuthenticatorData: () => authData(flags) } });

test('backupEligible reads the BE flag (0x08) of the authenticator data', () => {
  assert.equal(backupEligible(cred(0x08 | 0x01 | 0x04)), true); // BE, UP, UV
  assert.equal(backupEligible(cred(0x08 | 0x10 | 0x45)), true); // BE and BS, AT
  assert.equal(backupEligible(cred(0x10 | 0x45)), false); // BS alone is not BE
  assert.equal(backupEligible(cred(0x45)), false); // a security key: no BE
  assert.equal(backupEligible(null), false);
  assert.equal(backupEligible(undefined), false);
  assert.equal(backupEligible({ response: {} }), false); // no getAuthenticatorData
  assert.equal(backupEligible({ response: { getAuthenticatorData: () => new Uint8Array(10).buffer } }), false); // too short
  assert.equal(backupEligible({ response: { getAuthenticatorData: () => { throw new Error('x'); } } }), false);
});

test('saveEntropy says whether the passkey syncs; no BE means device only, null is not saved', async () => {
  globalThis.location = { hostname: 'localhost' };
  const e = new Uint8Array(32).fill(3);
  assert.deepEqual(await saveEntropy(e, 'x', { create: async () => cred(0x4d) }), { synced: true });
  assert.deepEqual(await saveEntropy(e, 'x', { create: async () => cred(0x45) }), { synced: false });
  // A create() that resolves to nothing saved nothing.
  await assert.rejects(saveEntropy(e, 'x', { create: async () => null }), (x) => x.quiet === true && x.message === 'Not saved.');
  assert.deepEqual(await saveEntropy(e, 'x', { create: async () => ({ response: {} }) }), { synced: false });
});
