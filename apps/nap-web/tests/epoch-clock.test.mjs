// WAL-8: Nap signs over the node's epoch only as far as this device's clock
// allows, so a node cannot hand out frames valid far ahead.
import test from 'node:test';
import assert from 'node:assert/strict';
import { clockedEpoch, deriveIdentity } from '../src/core.js';
import { submitIntent } from '../src/ledger.js';
import { registerIntent } from '../src/object.js';

const memory = () => { const m = new Map(); return { get: (c) => m.get(c) || null, set: (c, v) => m.set(c, v) }; };

test('the epoch is trusted up to the first reading plus the time since at the seal floor', () => {
  const store = memory();
  assert.equal(clockedEpoch({ chain: 7, epoch: 1_000 }, 7, { now: 0, store }), 1_000n);
  // A minute later: at most 60 epochs (one a second) plus 360 slack.
  assert.equal(clockedEpoch({ chain: 7, epoch: 1_420 }, 7, { now: 60_000, store }), 1_420n);
  assert.throws(() => clockedEpoch({ chain: 7, epoch: 1_421 }, 7, { now: 60_000, store }), /clock allows/);
  assert.throws(() => clockedEpoch({ chain: 7, epoch: 11_000 }, 7, { now: 60_000, store }), /Nothing was signed/);
  // The wrong chain still fails first.
  assert.throws(() => clockedEpoch({ chain: 8, epoch: 1_000 }, 7, { now: 60_000, store }), /Wrong chain/);
  // An hour on, a reading inside the bound becomes the new anchor.
  assert.equal(clockedEpoch({ chain: 7, epoch: 2_000 }, 7, { now: 3_700_000, store }), 2_000n);
  assert.equal(store.get(7).epoch, 2_000);
});

test('submitIntent refuses to sign when the node jumps the epoch ahead of the clock', async () => {
  const identity = deriveIdentity('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about');
  const config = { id: 't', chain: 7, rpcUrl: 'https://chain.test/rpc', zecAsset: 'e0'.repeat(32) };
  let epoch = 50;
  let submitted = 0;
  globalThis.fetch = async (_u, init) => {
    const body = JSON.parse(init.body);
    if (body.method === 'zyn_submitSigned') submitted++;
    const result = body.method === 'zyn_status' ? { chain: 7, epoch } : { receipts_json: { version: 1, items: [{ type: 'Registered' }] } };
    return new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200 });
  };
  const intent = registerIntent(identity.account, new Uint8Array(32).fill(1));
  await submitIntent(config, identity, intent);
  assert.equal(submitted, 1);
  epoch = 50 + 10_000;
  await assert.rejects(submitIntent(config, identity, intent), /clock allows/);
  assert.equal(submitted, 1, 'nothing was signed or sent');
});
