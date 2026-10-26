import test from 'node:test';
import assert from 'node:assert/strict';
import { loadLock, intakeStatus, stateText, stop, canStop, scanLink } from '../src/view.js';
import { identityOf } from '../src/account.js';
import { SCAN_URL } from '../src/config.js';

const ID = 'ab'.repeat(32);
const row = (o = {}) => ({ id: ID, asset: 'aa', amount: '10000000000000000', every: { unit: 'days', count: 1 }, firstDue: 1900000000, nextDue: 1900000000, index: 0, remaining: 4, pot: '0', reference: '00', state: 'active', public: true, stop: 'payer', released: '0', exit: true, ...o });
const fakeRpc = (rows, seen = []) => async (url, body) => { seen.push({ url, body }); return rows; };

test('loadLock hides non-public schedules', async () => {
  assert.equal(await loadLock({ rpcUrl: '/rpc/testnet' }, ID, fakeRpc([row({ public: false })])), null);
});

test('loadLock returns a public row and asks by id', async () => {
  const seen = [];
  const s = await loadLock({ rpcUrl: '/rpc/testnet' }, ID, fakeRpc([row()], seen));
  assert.equal(s.id, ID);
  assert.equal(seen[0].body.ids, ID);
});

test('loadLock is null for an unknown id, a bad id, or another row', async () => {
  assert.equal(await loadLock({ rpcUrl: 'x' }, ID, fakeRpc([])), null);
  assert.equal(await loadLock({ rpcUrl: 'x' }, 'nothex', fakeRpc([row()])), null);
  assert.equal(await loadLock({ rpcUrl: 'x' }, ID, fakeRpc([row({ id: 'cd'.repeat(32) })])), null);
});

test('stateText covers waiting, active, ended, cancelled', () => {
  assert.equal(stateText(null, true), 'Waiting for payment');
  assert.equal(stateText(row({ state: 'unfunded' })), 'Waiting for payment');
  assert.equal(stateText(row()), 'Active');
  assert.equal(stateText(row({ state: 'ended' })), 'Finished');
  assert.equal(stateText(row({ state: 'cancelled' })), 'Stopped');
});

test('canStop only for a payer-stoppable active or unfunded grant', () => {
  assert.equal(canStop(row()), true);
  assert.equal(canStop(row({ state: 'unfunded' })), true);
  assert.equal(canStop(row({ stop: 'nobody' })), false);
  assert.equal(canStop(row({ stop: null })), false);
  assert.equal(canStop(row({ state: 'ended' })), false);
  assert.equal(canStop(row({ state: 'cancelled' })), false);
});

test('scanLink puts the id in the fragment', () => {
  const l = scanLink(ID);
  assert.equal(l, `${SCAN_URL}/?network=testnet#/lock/${ID}`);
  assert.ok(!l.split('#')[0].includes(ID));
});

test('stop signs PayCancel for the account from the entropy', async () => {
  const entropy = new Uint8Array(32).fill(9);
  const calls = [];
  await stop({ rpcUrl: 'x' }, entropy, ID, { submit: async (config, identity, intent) => { calls.push({ identity, intent }); return {}; } });
  assert.equal(calls.length, 1);
  const { intent } = calls[0];
  const account = identityOf(entropy).account;
  assert.equal(intent[0], 71);
  assert.deepEqual([...intent.slice(1, 33)], [...account]);
  assert.deepEqual([...intent.slice(-32)], [...Buffer.from(ID, 'hex')]);
  assert.deepEqual([...calls[0].identity.account], [...account]);
});

test('intakeStatus asks by intake and reads only the state', async () => {
  const seen = [];
  const rpc = (result) => async (url, method, fields) => { seen.push({ url, method, fields }); return result; };
  assert.equal(await intakeStatus({ rpcUrl: '/rpc/testnet' }, ID, rpc({ state: 'returned', paid: false })), 'returned');
  assert.deepEqual(seen[0], { url: '/rpc/testnet', method: 'zyn_payIntakeStatus', fields: { intake: ID } });
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, ID, rpc({ state: 'scheduled' })), 'scheduled');
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, ID, rpc({ state: 'waiting' })), 'waiting');
  // Anything else, a node without the method, or a bad id: waiting.
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, ID, rpc({ state: 'odd' })), 'waiting');
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, ID, async () => { throw new Error('unknown method'); }), 'waiting');
  const before = seen.length;
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, 'nothex', rpc({ state: 'returned' })), 'waiting');
  assert.equal(seen.length, before, 'a bad id is not sent');
});
