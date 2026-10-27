import test from 'node:test';
import assert from 'node:assert/strict';
import { loadLock, intakeStatus, stateText, stop, canStop, scanLink, findByStopKey, KEPT, returnedText } from '../src/view.js';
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
  assert.equal(stateText(row({ state: 'ended' })), 'Ended');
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

const hexOf = (u8) => Buffer.from(u8).toString('hex');

test('stop signs PayCancel for the account from the entropy', async () => {
  const entropy = new Uint8Array(32).fill(9);
  const calls = [];
  const payer = hexOf(identityOf(entropy).account);
  await stop({ rpcUrl: 'x' }, entropy, ID, { payer, submit: async (config, identity, intent) => { calls.push({ identity, intent }); return {}; } });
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
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, ID, rpc({ state: 'kept' })), 'kept');
  // Anything else, a node without the method, or a bad id: waiting.
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, ID, rpc({ state: 'odd' })), 'waiting');
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, ID, async () => { throw new Error('unknown method'); }), 'waiting');
  const before = seen.length;
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, 'nothex', rpc({ state: 'returned' })), 'waiting');
  assert.equal(seen.length, before, 'a bad id is not sent');
});

test('the kept state says where a dust payment went', () => {
  assert.equal(KEPT, 'The payment was below 0.001 ZEC, too small to send back, and went to the team treasury.');
});

test('stop refuses a key that is not this grant\'s, with nothing signed or sent', async () => {
  const mine = new Uint8Array(32).fill(9);
  const other = new Uint8Array(32).fill(4);
  const payer = hexOf(identityOf(mine).account);
  let sent = 0;
  const submit = async () => { sent++; return {}; };
  await assert.rejects(stop({ rpcUrl: 'x' }, other, ID, { payer, submit }), /^Error: These words are not this grant's stop key\.$/);
  await assert.rejects(stop({ rpcUrl: 'x' }, other, ID, { payer, submit, wrongKey: 'This passkey is not this grant\'s stop key.' }), /^Error: This passkey is not this grant's stop key\.$/);
  // The whole account is compared: a key matching only the first bytes is refused.
  await assert.rejects(stop({ rpcUrl: 'x' }, mine, ID, { payer: `${payer.slice(0, 62)}00`, submit }), /^Error: These words are not this grant's stop key\.$/);
  // A row that names no payer (a node from before the payer was served) cannot say whose key it is.
  for (const bad of [undefined, null, '', '0'.repeat(64), payer.slice(0, 8), payer.toUpperCase()]) {
    await assert.rejects(stop({ rpcUrl: 'x' }, mine, ID, { payer: bad, submit }), /^Error: This node does not say whose stop key this is\. Nothing was signed\.$/, String(bad));
  }
  assert.equal(sent, 0);
});

test('findByStopKey asks zyn_payByPayer for the hidden account and lists the grants as links', async () => {
  const entropy = new Uint8Array(32).fill(9);
  const account = hexOf(identityOf(entropy).account);
  const seen = [];
  const ids = ['ab'.repeat(32), 'cd'.repeat(32)];
  const rpc = (result) => async (url, method, fields) => { seen.push({ url, method, fields }); return result; };
  const links = await findByStopKey({ rpcUrl: '/rpc/testnet' }, entropy, rpc({ ids: [...ids, 'nothex', 7] }));
  assert.deepEqual(seen[0], { url: '/rpc/testnet', method: 'zyn_payByPayer', fields: { payer: account } });
  assert.deepEqual(links, ids.map((id) => `view.html#${id}`));
  assert.deepEqual(await findByStopKey({ rpcUrl: 'x' }, entropy, rpc({ ids: [] })), []);
  assert.deepEqual(await findByStopKey({ rpcUrl: 'x' }, entropy, rpc({})), []);
  await assert.rejects(findByStopKey({ rpcUrl: 'x' }, entropy, async () => { throw new Error('payer must be 64 hex characters'); }), /payer must be/);
});

test('a payment sent back names a lock or a grant, or both when the page cannot tell', () => {
  assert.equal(returnedText(), 'The payment did not set up this lock or grant and was sent back to the refund address.');
  assert.equal(returnedText('lock'), 'The payment did not set up this lock and was sent back to the refund address.');
  assert.equal(returnedText('grant'), 'The payment did not set up this grant and was sent back to the refund address.');
});

// The node's answers, exactly as zynzapd/src/bin/zyn-object-node.rs serves them
// (its tests: zyn_payIntakeStatus `{ "state": "kept" }`, zyn_payByPayer
// `{ "ids": [...] }`, a public extended zyn_paySchedules row with `payer` and
// `planned`, null when the node does not hold the intake). pages.e2e fakes the same shapes.
const NODE_ROW = {
  id: ID, asset: 'aa'.repeat(32), amount: '10000000000000000', every: { unit: 'months', count: 1 }, firstDue: 1900000000,
  nextDue: 1900000000, index: 0, remaining: 2, pot: '20000000000000000', reference: '00'.repeat(32), state: 'active',
  public: true, stop: 'payer', released: '0', exit: true, payer: 'a1'.repeat(32), planned: 4,
};

test('the pages read the node\'s real answer shapes', async () => {
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, ID, async () => ({ state: 'kept' })), 'kept');
  assert.equal(await intakeStatus({ rpcUrl: 'x' }, ID, async () => ({ state: 'returned', paid: true })), 'returned');
  const links = await findByStopKey({ rpcUrl: 'x' }, new Uint8Array(32).fill(1), async () => ({ ids: [ID] }));
  assert.deepEqual(links, [`view.html#${ID}`]);
  const s = await loadLock({ rpcUrl: 'x' }, ID, async () => [NODE_ROW]);
  assert.equal(s.payer, 'a1'.repeat(32));
  assert.equal(s.planned, 4);
});
