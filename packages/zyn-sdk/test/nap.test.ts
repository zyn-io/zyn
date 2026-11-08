import test from 'node:test';
import assert from 'node:assert/strict';
import { NapConnect, parseSession } from '../src/index.ts';

const session = { account: 'ab'.repeat(32), network: 'testnet', chain: 212, zcash: null };

test('connect asks Nap and returns a validated session', async () => {
  const calls: unknown[] = [];
  const nap = new NapConnect({ request: async (a) => { calls.push(a); return session; } });
  assert.deepEqual(await nap.connect('testnet'), session);
  assert.deepEqual(calls[0], { method: 'nap_connect', params: { network: 'testnet' } });
  assert.equal(nap.session?.chain, 212);
});

test('a session that is not {account, network, chain} is refused', () => {
  for (const bad of [null, undefined, 5, {}, { ...session, account: 'xyz' }, { ...session, account: 'AB'.repeat(32) }, { ...session, chain: '212' }, { ...session, network: 4 }]) {
    assert.throws(() => parseSession(bad), TypeError, JSON.stringify(bad));
  }
});

test('swap passes the params to Nap and insists on an order id', async () => {
  const nap = new NapConnect({ request: async ({ method }) => (method === 'zyn_swap' ? { order: 'cd'.repeat(32) } : {}) });
  assert.deepEqual(await nap.swap({ pool: 'ee'.repeat(32), sellA: true, amount: '1.5' }), { order: 'cd'.repeat(32) });
  const lying = new NapConnect({ request: async () => ({ order: 5 }) });
  await assert.rejects(lying.swap({ pool: 'ee'.repeat(32), sellA: true, amount: '1' }), TypeError);
  assert.throws(() => new NapConnect(null as never), TypeError);
});

test('Nap\'s refusal reaches the app as the error Nap raised', async () => {
  const nap = new NapConnect({ request: async () => { throw Object.assign(new Error('The holder said no'), { code: 4001 }); } });
  await assert.rejects(nap.request('zyn_swap', {}), (e: Error & { code?: number }) => e.code === 4001);
});
