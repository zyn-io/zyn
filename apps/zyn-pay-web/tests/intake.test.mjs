import test from 'node:test';
import assert from 'node:assert/strict';
import { makeIntake, paymentUri } from '../src/intake.js';

test('paymentUri is zcash:<address>?amount=<zec>', () => {
  assert.equal(paymentUri('u1abc', 150000000n), 'zcash:u1abc?amount=1.5');
  assert.equal(paymentUri('u1abc', 100000000n), 'zcash:u1abc?amount=1');
});

test('makeIntake posts zyn_payIntake with a nonce and returns the answer', async () => {
  const real = globalThis.fetch;
  let sent;
  globalThis.fetch = async (url, init) => {
    sent = { url, body: JSON.parse(init.body) };
    return { ok: true, status: 200, json: async () => ({ id: sent.body.id, result: { intake: 'aa', address: 'u1x', payout: 'bb' } }) };
  };
  try {
    const out = await makeIntake({ rpcUrl: 'http://node/rpc' }, { amount: '1' });
    assert.deepEqual(out, { intake: 'aa', address: 'u1x', payout: 'bb' });
    assert.equal(sent.url, 'http://node/rpc');
    assert.equal(sent.body.method, 'zyn_payIntake');
    assert.equal(sent.body.amount, '1');
    assert.match(sent.body.nonce, /^[0-9a-f]{64}$/);
    await makeIntake({ rpcUrl: 'http://node/rpc' }, { nonce: 'cc'.repeat(32) });
    assert.equal(sent.body.nonce, 'cc'.repeat(32));
  } finally { globalThis.fetch = real; }
});

test('makeIntake passes the node refusal on', async () => {
  const real = globalThis.fetch;
  globalThis.fetch = async (_u, init) => ({ ok: true, status: 200, json: async () => ({ id: JSON.parse(init.body).id, error: { message: 'no' } }) });
  try { await assert.rejects(makeIntake({ rpcUrl: 'http://n/rpc' }, {}), /no/); } finally { globalThis.fetch = real; }
});

test('makeIntake asks once: a network error is not retried', async () => {
  const real = globalThis.fetch;
  let calls = 0;
  globalThis.fetch = async () => { calls++; throw new TypeError('network down'); };
  try {
    await assert.rejects(makeIntake({ rpcUrl: 'http://n/rpc' }, {}), /could not be reached/);
    assert.equal(calls, 1);
  } finally { globalThis.fetch = real; }
});
