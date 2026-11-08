import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  build, encodeOp, hex, unhex, PROGRAM, PROGRAM_NAMES, signFrame, signingPayload, RawKeySigner, typedIntent, describeOp, itemAsset,
  type Output,
} from '../src/index.ts';
import { here, fill, rustVectors as V } from './helpers.ts';

const R = JSON.parse(readFileSync(join(here, 'fixtures', 'rust-extra.json'), 'utf8'));
const W = 10n ** 18n;
const change: Output = {
  note: { asset: fill(0x0e), amount: 2n * W, owner: fill(0xa1), nonce: fill(0x77) },
  enc: { epk: unhex(V.market.change_epk), ciphertext: unhex(V.market.change_ciphertext) },
};

test('every named program id equals Rust\'s, and the SDK lists exactly the programs Rust names', () => {
  assert.deepEqual(Object.keys(R.programs).sort(), [...PROGRAM_NAMES].sort());
  for (const [name, h] of Object.entries(R.programs)) assert.equal(PROGRAM[name as keyof typeof PROGRAM], h, name);
});

test('the three ops object-vectors.json does not carry equal Rust\'s bytes', () => {
  assert.equal(hex(encodeOp(build.PlaceOffer({ seller: fill(0xa1), item: fill(0xc1), priceAsset: fill(0x0e), priceAmount: 2n * W, expiresAtEpoch: 99_999 }))), R.place_offer);
  assert.equal(hex(encodeOp(build.TeamVote({ team: fill(0xa1), collection: fill(0xe0), proposal: 7, choice: 1 }))), R.team_vote);
  assert.equal(hex(encodeOp(build.LendInsure({ donor: fill(0xa1), asset: fill(0x0e), amount: 3n * W, inputs: [{ commitment: fill(0xc1), nullifier: fill(0xd1) }, { commitment: fill(0xc2), nullifier: fill(0xd2) }], change: [change] }))), R.lend_insure);
});

test('a signed swap: payload, frame and typed_intent digest equal Rust bit for bit', async () => {
  const S = R.swap_signed;
  const signer = new RawKeySigner(unhex(S.seed));
  assert.equal(hex(signer.account), S.account);
  const pool = unhex(V.market.pool_id);
  const op = build.Swap({
    trader: signer.account, pool, sellA: false, amountIn: 5n * W, minOut: 4_900_000_000_000_000_000n, nonce: fill(0x6e),
    inputs: [{ commitment: fill(0xc1), nullifier: fill(0xd1) }], change: [change],
  });
  assert.equal(hex(encodeOp(op)), S.intent);
  const env = { chain: S.chain, validUntilEpoch: BigInt(S.valid_until_epoch) };
  assert.equal(hex(signingPayload(env, op)), S.payload);
  assert.equal(hex(await signFrame(signer, env, op)), S.frame);
  assert.deepEqual(typedIntent(op), { primaryType: 'OpaqueIntent', fields: [{ name: 'intent', type: 'bytes32', value: S.typed_intent_digest }] });
});

test('describeOp names every field that changes the outcome', () => {
  const op = build.Swap({ trader: fill(1), pool: fill(2), sellA: true, amountIn: 5n * W, minOut: 4n * W + W / 2n, nonce: fill(3), inputs: [], change: [] });
  const d = describeOp(op);
  assert.equal(d.title, 'swap');
  const rows = Object.fromEntries(d.rows);
  assert.equal(rows['amount in'], '5');
  assert.equal(rows['min out'], '4.5');
  assert.equal(rows['sell a'], 'true');
  assert.equal(rows['Rule'], 'amm-swap');
  assert.ok(rows['pool'].startsWith('02020202'));
  // rerouting the trade or loosening the floor changes what is signed
  const other = build.Swap({ trader: fill(1), pool: fill(9), sellA: true, amountIn: 5n * W, minOut: 4n * W + W / 2n, nonce: fill(3), inputs: [], change: [] });
  assert.notDeepEqual(typedIntent(op), typedIntent(other));
  assert.notEqual(itemAsset(fill(1), 1).join(), itemAsset(fill(1), 2).join());
});
