// WAL-9: two requests under reviewers never share one, and the first's end
// never leaves the second signing with none.
import test from 'node:test';
import assert from 'node:assert/strict';
import { deriveIdentity } from '../src/core.js';
import { submitIntent, withReviewer } from '../src/ledger.js';
import { hex, registerIntent } from '../src/object.js';

const identity = deriveIdentity('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about');
const config = { id: 't', chain: 7, rpcUrl: 'https://chain.test/rpc', zecAsset: 'e0'.repeat(32), epochCheckpoint: { epoch: '0', at: Date.now() - 3_600_000 } };
const signed = [];
globalThis.fetch = async (_u, init) => {
  const body = JSON.parse(init.body);
  if (body.method === 'zyn_submitSigned') signed.push(body.frame);
  const result = body.method === 'zyn_status' ? { chain: 7, epoch: 50 } : { receipts_json: { version: 1, items: [{ type: 'Registered' }] } };
  return new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200 });
};
const pause = (ms) => new Promise((r) => setTimeout(r, ms));
const intent = (b) => registerIntent(identity.account, new Uint8Array(32).fill(b));

test('a second request waits; every intent is reviewed by its own request\'s reviewer', async () => {
  const seen = [];
  const reviewer = (who) => async (bytes) => { seen.push([who, hex(bytes)]); };
  const a = withReviewer(reviewer('A'), async () => {
    await pause(20);
    await submitIntent(config, identity, intent(1));
    await pause(20);
    await submitIntent(config, identity, intent(2));
  });
  const b = withReviewer(reviewer('B'), async () => {
    await submitIntent(config, identity, intent(3));
    await pause(30);
    await submitIntent(config, identity, intent(4)); // used to run after A's finally: no reviewer at all
  });
  await Promise.all([a, b]);
  assert.deepEqual(seen.map(([w, h]) => [w, h.slice(-2)]), [['A', '01'], ['A', '02'], ['B', '03'], ['B', '04']]);
  assert.equal(signed.length, 4);
  // A request that fails does not hold up the next.
  await assert.rejects(withReviewer(async () => { throw new Error('declined'); }, () => submitIntent(config, identity, intent(5))), /declined/);
  await withReviewer(reviewer('C'), () => submitIntent(config, identity, intent(6)));
  assert.equal(seen.at(-1)[0], 'C');
});
