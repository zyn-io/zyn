// The holder signs only what they were shown (S13): a site's request runs
// under a reviewer, and every intent Nap signs inside it is shown field by
// field first.
import test from 'node:test';
import assert from 'node:assert/strict';
import { x25519 } from '@noble/curves/ed25519.js';
import { deriveIdentity } from '../src/core.js';
import { signReviewer } from '../src/connect-ops.js';
import { refusalOf, submitIntent, withReviewer } from '../src/ledger.js';
import { hex, PROGRAM, sealNote, spendIntent } from '../src/object.js';
import { rowText } from '../src/typed-intent.js';

const WORDS = 'abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about';
const identity = deriveIdentity(WORDS);
const ZEC = 'e0'.repeat(32);
const FAKE = 'e1'.repeat(32);
const config = { id: 'test', chain: 7, rpcUrl: 'http://127.0.0.1:1/rpc', zecAsset: ZEC, epochCheckpoint: { epoch: '0', at: Date.now() - 3_600_000 } };

let submitted = 0;
globalThis.fetch = async (_url, init) => {
  const body = JSON.parse(init.body);
  const result = {
    zyn_status: { chain: 7, epoch: 50 },
    zyn_market: { curves: [{ token: FAKE, meta: null }] },
    zyn_bridged: [],
    zyn_submitSigned: { receipts: '[Spent { spent: [], created: [] }]', receipts_json: { version: 1, items: [{ type: 'Spent', spent: [], created: [] }] } },
  }[body.method];
  if (body.method === 'zyn_submitSigned') submitted++;
  return new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200, headers: { 'content-type': 'application/json' } });
};

const toSelf = (asset, nonceByte = 3, viewing = identity.viewing) => {
  const note = { asset: Uint8Array.from(Buffer.from(asset, 'hex')), amount: 10n ** 18n, owner: identity.account, nonce: new Uint8Array(32).fill(nonceByte) };
  return spendIntent(identity.account, PROGRAM.privateTransfer, [], [{ note, enc: sealNote(x25519.getPublicKey(viewing), new Uint8Array(32).fill(nonceByte + 1), note) }]);
};

test('every field of the exact intent is shown before Nap signs; declining signs and sends nothing', async () => {
  const cards = [];
  const review = await signReviewer({ config, identity }, async (card) => { cards.push(card); return false; });
  const before = submitted;
  await assert.rejects(withReviewer(review, () => submitIntent(config, identity, toSelf(ZEC))), (e) => e.code === 4001);
  assert.equal(submitted, before, 'nothing reached the node');
  const [card] = cards;
  assert.equal(card.title, 'Sign: Spend');
  const text = Object.fromEntries(card.text);
  assert.equal(text.spender, 'you');
  assert.equal(text.rule, 'private-transfer');
  assert.equal(text.outputs, `1 ${ZEC} [official] "ZEC.zy" to you`);
  assert.equal(text['valid until epoch'], '150');
  // The badge is its own field, from the official set.
  const out = card.rows.find((r) => r.label === 'outputs').parts.find((p) => p.id === ZEC);
  assert.deepEqual(out, { id: ZEC, you: false, official: true, name: 'ZEC.zy' });
});

test('approving signs it; a coin that is not official carries no badge', async () => {
  const cards = [];
  const review = await signReviewer({ config, identity }, async (card) => { cards.push(card); return true; });
  const before = submitted;
  await withReviewer(review, () => submitIntent(config, identity, toSelf(FAKE)));
  assert.equal(submitted, before + 1);
  const part = cards[0].rows.find((r) => r.label === 'outputs').parts.find((p) => p.id === FAKE);
  assert.equal(part.official, false);
  assert.doesNotMatch(rowText(cards[0].rows.find((r) => r.label === 'outputs')), /official/);
});

test('a retry with only a new nonce is not asked again; a changed field is', async () => {
  let asked = 0;
  const review = await signReviewer({ config, identity }, async () => { asked++; return true; });
  await review(toSelf(ZEC, 3), 150n);
  await review(toSelf(ZEC, 3), 150n);
  assert.equal(asked, 1, 'the same intent again');
  await review(toSelf(FAKE, 3), 150n);
  assert.equal(asked, 2, 'another asset is a new approval');
});

test('a note sent back to the holder that their key cannot open is refused before anyone is asked', async () => {
  let asked = 0;
  const review = await signReviewer({ config, identity }, async () => { asked++; return true; });
  await assert.rejects(review(toSelf(ZEC, 3, new Uint8Array(32).fill(9)), 150n), /does not open with your key/);
  assert.equal(asked, 0);
  await assert.rejects(review(Uint8Array.of(99, 1, 2), 150n), /Nap cannot read this intent/);
});

test('refusals are read from receipts_json first, the old text otherwise', () => {
  assert.equal(refusalOf({ receipts: '[Spent { spent: [] }]', receipts_json: { version: 1, items: [{ type: 'Refused', reason: 'no' }] } }), 'no');
  assert.equal(refusalOf({ receipts_json: { version: 1, items: [{ type: 'Spent', spent: [], created: [] }] } }), null);
  assert.equal(refusalOf({ receipts: '[Refused("old")]' }), 'old');
  assert.equal(refusalOf({}), null);
});
