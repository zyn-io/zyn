// WAL-8: Nap signs over the node's epoch only as far as a checkpoint
// shipped with Nap and this device's clock allow. Nothing the node says moves
// the bound, the first reading is bounded too, and nothing is kept on the
// device to be corrupted.
import test from 'node:test';
import assert from 'node:assert/strict';
import { EPOCH_CHECKPOINTS, clockedEpoch, deriveIdentity, epochCeiling } from '../src/core.js';
import { submitIntent } from '../src/ledger.js';
import { registerIntent } from '../src/object.js';

const cp = { epoch: '1000', at: 0 };

test('the ceiling is the checkpoint plus the time since at the seal floor, capped by drift', () => {
  // A minute on: at most 60 epochs (one a second) plus 360 slack.
  assert.equal(epochCeiling(cp, 60_000), 1_420n);
  assert.equal(clockedEpoch({ chain: 7, epoch: 1_420 }, 7, { now: 60_000, checkpoint: cp }), 1_420n);
  assert.throws(() => clockedEpoch({ chain: 7, epoch: 1_421 }, 7, { now: 60_000, checkpoint: cp }), /clock allows/);
  // A year on: the nominal rate (one per 10 s) plus 8,640, not one a second.
  const year = 365 * 86_400_000;
  assert.equal(epochCeiling(cp, year), 1_000n + BigInt(365 * 8_640) + 8_640n + 360n);
  assert.throws(() => clockedEpoch({ chain: 8, epoch: 1_000 }, 7, { now: 0, checkpoint: cp }), /Wrong chain/);
});

test('ratchet: a node raising its epoch step by step never raises the bound', () => {
  let now = 0;
  let accepted = 0n;
  for (let i = 0; i < 48; i++) {
    now += 3_600_000;
    const ceiling = epochCeiling(cp, now);
    accepted = clockedEpoch({ chain: 7, epoch: Number(ceiling) }, 7, { now, checkpoint: cp });
    assert.throws(() => clockedEpoch({ chain: 7, epoch: Number(ceiling + 1n) }, 7, { now, checkpoint: cp }), /clock allows/);
  }
  // Two days of readings at the ceiling: the bound is still the checkpoint's.
  assert.equal(accepted, epochCeiling(cp, now));
});

test('first use: the very first reading is bounded, and with no checkpoint nothing is signed', () => {
  for (const chain of [26460, 212]) {
    const shipped = EPOCH_CHECKPOINTS[chain];
    assert.match(shipped.epoch, /^\d+$/);
    assert.throws(() => clockedEpoch({ chain, epoch: Number(epochCeiling(shipped) + 10n) }, chain), /clock allows/);
  }
  assert.throws(() => clockedEpoch({ chain: 99, epoch: 5 }, 99), /no trusted epoch/);
  // Malformed checkpoints refuse rather than fall back to trusting the node.
  for (const bad of [{ epoch: 1000, at: 0 }, { epoch: '01', at: 0 }, { epoch: '1e3', at: 0 }, { epoch: '1000', at: '0' }, { epoch: '-1', at: 0 }, null]) {
    assert.throws(() => clockedEpoch({ chain: 7, epoch: 5 }, 7, { now: 0, checkpoint: bad }), /no trusted epoch/, JSON.stringify(bad));
  }
  // An epoch past 2^53 in the checkpoint is exact, not junk.
  assert.equal(epochCeiling({ epoch: '18446744073709550000', at: 0 }, 0), 18446744073709550360n);
});

test('persistence: nothing about the epoch is kept on the device', () => {
  const store = new Map();
  globalThis.localStorage = { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, v), removeItem: (k) => store.delete(k) };
  try {
    clockedEpoch({ chain: 7, epoch: 1_000 }, 7, { now: 0, checkpoint: cp });
    assert.equal(store.size, 0);
  } finally { delete globalThis.localStorage; }
});

test('submitIntent refuses to sign when the node reports an epoch past the bound', async () => {
  const identity = deriveIdentity('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about');
  const config = { id: 't', chain: 7, rpcUrl: 'https://chain.test/rpc', zecAsset: 'e0'.repeat(32), epochCheckpoint: { epoch: '0', at: Date.now() - 60_000 } };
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
