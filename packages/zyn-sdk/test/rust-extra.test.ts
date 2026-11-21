import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  build, encodeOp, decodeOp, hex, unhex, PROGRAM, PROGRAM_NAMES, signFrame, signingPayload, RawKeySigner, typedIntent, opaqueIntent, hashStruct, describeOp, describeText, itemAsset,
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

test('program ops and ids equal Rust\'s', async () => {
  const { PROGRAM_RULES, codeHash, callProgram, programAddress, programAsset, callSource, refundSource, payId, deployOp, callOp } = await import('../src/index.ts');
  const P = R.program_ops;
  const OWNER = fill(0xa1), ZEC = fill(0x0e), N = fill(0x6e);
  const code = unhex(P.code);
  assert.equal(hex(codeHash(code)), P.code_hash);
  assert.equal(hex(callProgram(codeHash(code))), P.call_program);
  const target = programAddress(OWNER, fill(0x5a));
  assert.equal(hex(target), P.program_address);
  assert.equal(hex(programAsset(target, ZEC)), P.program_asset);
  assert.equal(hex(callSource(OWNER, N)), P.call_source);
  assert.equal(hex(refundSource(OWNER, N)), P.refund_source);
  assert.equal(hex(payId(target, OWNER, fill(0x77))), P.pay_id);
  assert.deepEqual({ ...PROGRAM_RULES }, P.rules);
  const ins = [{ commitment: fill(0xc1), nullifier: fill(0xd1) }];
  assert.equal(hex(encodeOp(deployOp({ deployer: OWNER, code, salt: fill(0x5a), nonce: N, allowance: 4096, init: Uint8Array.of(1, 2), inputs: ins, change: [change] }))), P.deploy);
  assert.equal(hex(encodeOp(callOp({ caller: OWNER, target, code: codeHash(code), input: Uint8Array.of(0, 9, 9), attach: [{ asset: ZEC, amount: 2n * W }], nonce: N, maxCycles: 1_000_000, inputs: ins, change: [change] }))), P.call);
  assert.equal(hex(encodeOp(build.FundProgram({ funder: OWNER, target, bytes: 8192n, inputs: [], change: [] }))), P.fund);
  assert.equal(hex(encodeOp(build.Upgrade({ admin: OWNER, target, codeHash: codeHash(code), code: new Uint8Array(), newAdmin: null, inputs: [], change: [] }))), P.upgrade);
  assert.equal(hex(encodeOp(build.UploadCode({ uploader: OWNER, code, inputs: [], change: [] }))), P.upload);
  assert.throws(() => build.Call({ caller: OWNER, target, input: new Uint8Array(), attach: [], nonce: N, maxCycles: 1n, inputs: [], change: [] } as never), /names its program/);
  assert.throws(() => callOp({ caller: OWNER, target, code: codeHash(code), nonce: N, attach: [{ asset: ZEC, amount: 0n }] }), /above nothing/);
});

test('Zyn Pay ops equal Rust\'s', () => {
  const P = R.pay_ops;
  const OWNER = fill(0xa1), ZEC = fill(0x0e), ins = [{ commitment: fill(0xc1), nullifier: fill(0xd1) }];
  assert.equal(hex(encodeOp(build.PayCreate({ payer: OWNER, payee: fill(0x5e), asset: ZEC, amount: 2n * W, every: { months: 1 }, firstDue: 1_793_491_200n, periods: 12, fundPeriods: 3, reference: fill(0xef), nonce: fill(0x6e), inputs: ins, change: [change] }))), P.create);
  assert.equal(hex(encodeOp(build.PayCreate({ payer: OWNER, payee: fill(0x5e), asset: ZEC, amount: 2n * W, every: { days: 30 }, firstDue: 1_793_491_200n, periods: null, fundPeriods: 1, reference: fill(0xef), nonce: fill(0x6e), inputs: [], change: [] }))), P.create_open);
  assert.equal(hex(encodeOp(build.PayTopUp({ payer: OWNER, schedule: fill(0x5c), periods: 4, inputs: ins, change: [] }))), P.top_up);
  assert.equal(hex(encodeOp(build.PayCancel({ payer: OWNER, schedule: fill(0x5c) }))), P.cancel);
  assert.equal(hex(encodeOp(build.PayOnce({ payer: OWNER, payee: fill(0x5e), asset: ZEC, amount: 5n * W, reference: fill(0xee), nonce: fill(0x6f), inputs: ins, change: [change] }))), P.once);
  assert.equal(hex(encodeOp(build.PayRefund({ payee: OWNER, payment: fill(0x77), amount: W, inputs: ins, change: [] }))), P.refund);
  for (const k of Object.keys(P)) assert.equal(hex(encodeOp(decodeOp(unhex(P[k])))), P[k], `${k}: decode, re-encode`);
  assert.throws(() => build.PayCreate({ payer: OWNER, payee: fill(0x5e), asset: ZEC, amount: W, every: { weeks: 1 } as never, firstDue: 1n, periods: null, fundPeriods: 1, reference: fill(1), nonce: fill(2), inputs: [], change: [] }), /days\} or \{months/);
});

test('a signed swap: payload, frame, typed rendering and opaque digest equal Rust bit for bit', async () => {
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
  assert.deepEqual(opaqueIntent(op), { type: 'OpaqueIntent', fields: [{ name: 'intent', type: 'bytes32', value: S.typed_intent_digest }] });
  assert.equal(hex(hashStruct(typedIntent(op))), S.typed_struct_hash);
});

test('rerouting a swap or loosening its floor changes what is shown and signed', () => {
  const op = build.Swap({ trader: fill(1), pool: fill(2), sellA: true, amountIn: 5n * W, minOut: 4n * W + W / 2n, nonce: fill(3), inputs: [], change: [] });
  const rows = Object.fromEntries(describeText(describeOp(op)));
  assert.equal(rows['min out'], '4.5 (in the asset the named object fixes)');
  for (const other of [{ ...op, pool: fill(9) }, { ...op, minOut: 4n * W }]) {
    assert.notDeepEqual(describeText(describeOp(other)), describeText(describeOp(op)));
    assert.notEqual(hex(hashStruct(typedIntent(other))), hex(hashStruct(typedIntent(op))));
  }
  assert.notEqual(itemAsset(fill(1), 1).join(), itemAsset(fill(1), 2).join());
});
