import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  decodeOp, describeOp, encodeOp, encodeType, evmDigest, hashStruct, hex, OP_NAMES, opaqueIntent, signedRendering, typedIntent, unhex,
  ZynInputError, build, PROGRAM,
} from '../src/index.ts';
import { here, fill } from './helpers.ts';

const T = JSON.parse(readFileSync(join(here, 'fixtures', 'typed-vectors.json'), 'utf8'));
const WITNESS = new Set(['WitnessBond', 'ReleaseBond', 'Lock', 'Unlock', 'WitnessedSpend', 'ClaimEquivocation']);
const ours = T.vectors.filter((v: { op: string }) => !WITNESS.has(v.op));

test('the fixture covers every op the SDK builds', () => {
  assert.deepEqual([...new Set(ours.map((v: { op: string }) => v.op))].sort(), [...OP_NAMES].sort());
});

test('typedIntent equals ObjectVm::typed_intent field for field, from the bytes alone', () => {
  for (const v of ours) {
    const bytes = unhex(v.hex);
    const op = decodeOp(bytes);
    assert.equal(hex(encodeOp(op)), v.hex, `${v.op}: decode, re-encode`);
    const r = typedIntent(bytes);
    assert.deepEqual(r, v.typed, v.op);
    assert.equal(encodeType(r), v.encodeType, `${v.op}: encodeType`);
    assert.equal(hex(hashStruct(r)), v.structHash, `${v.op}: struct hash`);
  }
});

test('the EIP-712 digest an EVM wallet signs equals Rust\'s, typed on 7 and opaque on 212', () => {
  for (const v of ours) {
    const bytes = unhex(v.hex);
    assert.equal(hex(evmDigest(7, v.eip712.epoch, v.eip712.validUntilEpoch, bytes)), v.eip712.chain7, `${v.op} on 7`);
    assert.equal(hex(evmDigest(212, v.eip712.epoch, v.eip712.validUntilEpoch, bytes)), v.eip712.chain212, `${v.op} on 212`);
    assert.deepEqual(signedRendering(212, 10n ** 9n, bytes), opaqueIntent(bytes));
  }
});

test('every truncation and every trailing byte is refused as input, never thrown as anything else', () => {
  for (const v of ours) {
    const bytes = unhex(v.hex);
    for (let n = 0; n < bytes.length; n++) assert.throws(() => typedIntent(bytes.subarray(0, n)), ZynInputError, `${v.op} cut at ${n}`);
    assert.throws(() => decodeOp(Uint8Array.of(...bytes, 0)), ZynInputError);
  }
  assert.throws(() => decodeOp(Uint8Array.of(0xff)), ZynInputError);
  assert.throws(() => decodeOp(Uint8Array.of(84, ...new Uint8Array(64))), ZynInputError, 'a witness op is not one the SDK builds');
  // A count far larger than the bytes is refused before anything is allocated.
  assert.throws(() => decodeOp(Uint8Array.of(2, ...fill(1), ...unhex(PROGRAM['private-transfer']), 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0)), ZynInputError);
});

test('describeOp shows every field, the holder as you, assets by name, ids in full, and the window', () => {
  const W = 10n ** 18n;
  const me = fill(1), pool = fill(2), zec = fill(0x0e);
  const op = build.Swap({
    trader: me, pool, sellA: true, amountIn: 5n * W, minOut: 4n * W + W / 2n, nonce: fill(3),
    inputs: [{ commitment: fill(4), nullifier: fill(5) }],
    change: [{ note: { asset: zec, amount: W, owner: me, nonce: fill(6) }, enc: { epk: fill(7), ciphertext: new Uint8Array(3) } }],
  });
  const d = describeOp(op, { me, name: (h) => (h === hex(zec) ? 'ZEC.zy' : undefined), validUntilEpoch: 4242 });
  assert.equal(d.title, 'Swap');
  const rows = Object.fromEntries(d.rows);
  assert.equal(rows.trader, 'you');
  assert.equal(rows.rule, 'amm-swap');
  assert.equal(rows.pool, hex(pool));
  assert.equal(rows['sell a'], 'yes');
  assert.match(rows['amount in'], /^5 /);
  assert.match(rows['min out'], /^4\.5 /);
  assert.equal(rows.change, `1 ZEC.zy (${hex(zec)}) to you`);
  assert.equal(rows.inputs, `note ${hex(fill(4))}`);
  assert.equal(rows['valid until epoch'], '4242');
  assert.equal(rows['intent hash'].length, 64);
  // Rerouting the trade or loosening the floor changes what is shown.
  const rerouted = describeOp({ ...op, pool: fill(9) }, { me });
  assert.notDeepEqual(rerouted.rows, describeOp(op, { me }).rows);
  // A program the SDK does not know is named as such.
  const odd = describeOp({ ...op, program: fill(0x99) });
  assert.match(Object.fromEntries(odd.rows).rule, /^unknown program /);
});

test('a withdrawal shows the address the app hashed, beside the commitment', () => {
  const W = 10n ** 18n;
  const dest = fill(0x44);
  const op = build.Withdraw({ holder: fill(1), asset: fill(0x0e), amount: W, destination: dest, inputs: [], outputs: [] });
  const rows = Object.fromEntries(describeOp(op, { destinations: { [hex(dest)]: 't1example' } }).rows);
  assert.equal(rows.destination, `t1example (commitment ${hex(dest)})`);
  assert.equal(rows.amount, `1 ${hex(fill(0x0e))}`);
  assert.equal(Object.fromEntries(describeOp(op).rows).destination, hex(dest));
});

test('a look-alike asset with the official name is told apart from the official one by its address and badge', () => {
  const W = 10n ** 18n;
  const zec = fill(0x0e), fake = fill(0x0f);
  const names = (h: string) => (h === hex(zec) || h === hex(fake) ? 'ZEC.zy' : undefined);
  const official = (h: string) => h === hex(zec);
  const offer = (asset: Uint8Array) => build.PlaceOffer({ seller: fill(1), item: fill(2), priceAsset: asset, priceAmount: 2n * W, expiresAtEpoch: 9 });
  const real = Object.fromEntries(describeOp(offer(zec), { name: names, official }).rows)['price amount'];
  const look = Object.fromEntries(describeOp(offer(fake), { name: names, official }).rows)['price amount'];
  assert.equal(real, `2 ZEC.zy (${hex(zec)}, official)`);
  assert.equal(look, `2 ZEC.zy (${hex(fake)})`);
  assert.notEqual(real, look);
  // With no official set, nothing is badged, and the address still shows.
  assert.equal(Object.fromEntries(describeOp(offer(fake), { name: names }).rows)['price amount'], `2 ZEC.zy (${hex(fake)})`);
});
