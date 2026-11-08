import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  build, encodeOp, authorities, hex, OP_NAMES, ZynInputError, parseAmount, formatAmount, unhex, h32, i128be, u32be,
  type Op, type Output,
} from '../src/index.ts';
import { samples } from './sample-ops.ts';
import { here } from './helpers.ts';

const FIXTURE = join(here, 'fixtures', 'ts-ops.json');

test('one sample per user-facing op, written for Rust to decode (ZYN_SDK_REGEN=1 rewrites it)', () => {
  const all = samples();
  assert.equal(all.length, OP_NAMES.length);
  const json = JSON.stringify(all.map(({ value: _v, ...rest }) => rest), null, 2) + '\n';
  if (process.env.ZYN_SDK_REGEN === '1' || !existsSync(FIXTURE)) writeFileSync(FIXTURE, json);
  assert.equal(readFileSync(FIXTURE, 'utf8'), json, 'the committed fixture is stale: rerun with ZYN_SDK_REGEN=1 and commit it');
});

test('every op names its actor as the account whose signature the VM wants', () => {
  for (const s of samples()) {
    const a = authorities(s.value);
    assert.equal(a.length, 1);
    assert.equal(hex(a[0]), hex(h32((s.value as unknown as Record<string, Uint8Array>)[s.actor.replace(/_(\w)/g, (_, c) => c.toUpperCase())])));
  }
});

test('amounts parse and print as decimals without losing a wei', () => {
  assert.equal(parseAmount('1.5'), 1_500_000_000_000_000_000n);
  assert.equal(parseAmount('0.000000000000000001'), 1n);
  assert.equal(formatAmount(parseAmount('123.456')), '123.456');
  assert.equal(formatAmount(-5n * 10n ** 17n), '-0.5');
  for (const bad of ['', '1.', '.5', '1e3', '0x10', '1.0000000000000000001', 'abc', '--1']) assert.throws(() => parseAmount(bad), ZynInputError, bad);
});

const base = () => ({ trader: new Uint8Array(32).fill(1), pool: new Uint8Array(32).fill(2), sellA: true, amountIn: 1n, minOut: 1n, nonce: new Uint8Array(32).fill(3), inputs: [], change: [] as Output[] });

test('malformed input is refused with ZynInputError, never encoded and never a crash', () => {
  const bad: [string, () => unknown][] = [
    ['short account', () => build.Swap({ ...base(), trader: new Uint8Array(31) })],
    ['hex that is not hex', () => build.Swap({ ...base(), pool: 'zz'.repeat(32) })],
    ['hex of the wrong length', () => build.Swap({ ...base(), pool: 'ab'.repeat(31) })],
    ['odd hex', () => build.Swap({ ...base(), pool: 'a'.repeat(63) })],
    ['amount over i128', () => build.Swap({ ...base(), amountIn: 1n << 127n })],
    ['a number where an amount goes', () => build.Swap({ ...base(), amountIn: 5 as unknown as bigint })],
    ['flag that is not boolean', () => build.Swap({ ...base(), sellA: 'false' as unknown as boolean })],
    ['inputs that are not a list', () => build.Swap({ ...base(), inputs: null as unknown as [] })],
    ['an output without a note', () => build.Swap({ ...base(), change: [{} as Output] })],
    ['ciphertext that is not bytes', () => build.Swap({ ...base(), change: [{ note: { asset: new Uint8Array(32), amount: 1n, owner: new Uint8Array(32), nonce: new Uint8Array(32) }, enc: { epk: new Uint8Array(32), ciphertext: 'ab' as unknown as Uint8Array } }] })],
    ['u32 out of range', () => build.BuyTickets({ buyer: new Uint8Array(32), collection: new Uint8Array(32), count: -1, nonce: new Uint8Array(32), inputs: [], change: [] })],
    ['u32 above range', () => build.BuyTickets({ buyer: new Uint8Array(32), collection: new Uint8Array(32), count: 2 ** 32, nonce: new Uint8Array(32), inputs: [], change: [] })],
    ['fraction as u32', () => build.BuyTickets({ buyer: new Uint8Array(32), collection: new Uint8Array(32), count: 1.5, nonce: new Uint8Array(32), inputs: [], change: [] })],
    ['u8 out of range', () => build.Vote({ voter: new Uint8Array(32), collection: new Uint8Array(32), proposal: 1, choice: 256, items: [] })],
    ['route with no hops', () => build.Route({ trader: new Uint8Array(32), hops: [], amountIn: 1n, minOut: 1n, nonce: new Uint8Array(32), inputs: [], change: [] })],
    ['route with five hops', () => build.Route({ trader: new Uint8Array(32), hops: Array(5).fill({ kind: 'curveBuy', token: new Uint8Array(32) }), amountIn: 1n, minOut: 1n, nonce: new Uint8Array(32), inputs: [], change: [] })],
    ['an unknown hop', () => build.Route({ trader: new Uint8Array(32), hops: [{ kind: 'nope' } as never], amountIn: 1n, minOut: 1n, nonce: new Uint8Array(32), inputs: [], change: [] })],
    ['a proof longer than the VM reads', () => build.MintOpen({ buyer: new Uint8Array(32), collection: new Uint8Array(32), serial: 1, proof: Array(33).fill({ sibling: new Uint8Array(32), nodeIsRight: false }), item: { note: { asset: new Uint8Array(32), amount: 1n, owner: new Uint8Array(32), nonce: new Uint8Array(32) }, enc: { epk: new Uint8Array(32), ciphertext: new Uint8Array(1) } }, nonce: new Uint8Array(32), inputs: [], change: [] })],
  ];
  for (const [what, f] of bad) assert.throws(f, ZynInputError, what);
  assert.throws(() => encodeOp({ op: 'Seal' } as unknown as Op), ZynInputError, 'an operator op is not buildable');
  assert.throws(() => encodeOp({ op: 'Nope' } as unknown as Op), ZynInputError);
  assert.throws(() => encodeOp(null as unknown as Op), ZynInputError);
  assert.throws(() => encodeOp({ ...build.Swap(base()), surprise: 1 } as unknown as Op), /no field surprise/);
  const { pool: _drop, ...missing } = base();
  assert.throws(() => build.Swap(missing as never), /needs pool/);
});

test('the primitive encoders agree with Rust on the edges', () => {
  assert.equal(hex(i128be(-1n)), 'ff'.repeat(16));
  assert.equal(hex(i128be((1n << 127n) - 1n)), '7f' + 'ff'.repeat(15));
  assert.equal(hex(i128be(-(1n << 127n))), '80' + '00'.repeat(15));
  assert.equal(hex(u32be(0xdeadbeef)), 'deadbeef');
  assert.throws(() => unhex('abc'), ZynInputError);
});

test('doorProblem sees what the holder door would refuse, before anything is signed', async () => {
  const { doorProblem, DOOR_LIMITS, ZynClient, RawKeySigner } = await import('../src/index.ts');
  const mk = (len: number) => build.Swap({ ...base(), change: [{ note: { asset: new Uint8Array(32), amount: 1n, owner: new Uint8Array(32), nonce: new Uint8Array(32) }, enc: { epk: new Uint8Array(32), ciphertext: new Uint8Array(len) } }] });
  assert.equal(doorProblem(mk(144)), null);
  assert.match(doorProblem(mk(145))!, /144 bytes/);
  const list = (price: bigint) => build.List({ seller: new Uint8Array(32), item: new Uint8Array(32), itemNullifier: new Uint8Array(32), priceAsset: new Uint8Array(32), priceAmount: price, expiresAtEpoch: 1, nonce: new Uint8Array(32) });
  assert.equal(doorProblem(list(DOOR_LIMITS.maxListingPrice)), null);
  assert.match(doorProblem(list(DOOR_LIMITS.maxListingPrice + 1n))!, /price/);
  await assert.rejects(new ZynClient({ chain: 212, url: 'http://127.0.0.1:1' }).submit(new RawKeySigner(new Uint8Array(32).fill(1)), mk(200)), /would refuse/);
  assert.throws(() => new ZynClient({ chain: 212, url: 'http://127.0.0.1:1', validityEpochs: 1441 }), ZynInputError);
  assert.throws(() => new ZynClient({ chain: 212, url: 'http://127.0.0.1:1', validityEpochs: 0 }), ZynInputError);
});
