import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import {
  decodeOp, describeOp, encodeOp, encodeType, evmDigest, hashStruct, hex, OP_NAMES, opaqueIntent, payRendering, signedRendering, typedIntent, unhex,
  ZynInputError, build, PROGRAM, describeText, safeName, type Row,
} from '../src/index.ts';
import { here, fill } from './helpers.ts';

const T = JSON.parse(readFileSync(join(here, 'fixtures', 'typed-vectors.json'), 'utf8'));
const WITNESS = new Set(['WitnessBond', 'ReleaseBond', 'Lock', 'Unlock', 'WitnessedSpend', 'ClaimEquivocation', 'CloseBond']);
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

test('the EIP-712 digest an EVM wallet signs equals Rust\'s, typed on 7, and on 212 opaque or Pay\'s own', () => {
  for (const v of ours) {
    const bytes = unhex(v.hex);
    assert.equal(hex(evmDigest(7, v.eip712.epoch, v.eip712.validUntilEpoch, bytes)), v.eip712.chain7, `${v.op} on 7`);
    assert.equal(hex(evmDigest(212, v.eip712.epoch, v.eip712.validUntilEpoch, bytes)), v.eip712.chain212, `${v.op} on 212`);
    assert.deepEqual(signedRendering(212, 10n ** 9n, bytes), payRendering(bytes) ?? opaqueIntent(bytes));
    assert.equal(payRendering(bytes) !== null, v.op.startsWith('Pay'), v.op);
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
  const rows = Object.fromEntries(describeText(d));
  assert.equal(rows.trader, 'you');
  assert.equal(rows.rule, 'amm-swap');
  assert.equal(rows.pool, hex(pool));
  assert.equal(rows['sell a'], 'yes');
  assert.match(rows['amount in'], /^5 /);
  assert.match(rows['min out'], /^4\.5 /);
  assert.equal(rows.change, `1 ${hex(zec)} "ZEC.zy" to you`);
  assert.equal(rows.inputs, `note ${hex(fill(4))}`);
  assert.equal(rows['valid until epoch'], '4242');
  assert.equal(rows['intent hash'].length, 64);
  // Rerouting the trade or loosening the floor changes what is shown.
  const rerouted = describeOp({ ...op, pool: fill(9) }, { me });
  assert.notDeepEqual(describeText(rerouted), describeText(describeOp(op, { me })));
  // A program the SDK does not know is named as such.
  const odd = describeOp({ ...op, program: fill(0x99) });
  assert.match(Object.fromEntries(describeText(odd)).rule, /^unknown program /);
});

test('a withdrawal shows the address the app hashed, beside the commitment', () => {
  const W = 10n ** 18n;
  const dest = fill(0x44);
  const op = build.Withdraw({ holder: fill(1), asset: fill(0x0e), amount: W, destination: dest, inputs: [], outputs: [] });
  const rows = Object.fromEntries(describeText(describeOp(op, { destinations: { [hex(dest)]: 't1example' } })));
  assert.equal(rows.destination, `t1example (commitment ${hex(dest)})`);
  assert.equal(rows.amount, `1 ${hex(fill(0x0e))}`);
  assert.equal(Object.fromEntries(describeText(describeOp(op))).destination, hex(dest));
});

const textOf = (r: Row[], label: string) => describeText({ title: '', rows: r }).find(([l]) => l === label)![1];
const partsOf = (r: Row[], label: string) => r.find((x) => x.label === label)!.parts;

test('a look-alike asset with the official name is told apart by its address and a badge it cannot write', () => {
  const W = 10n ** 18n;
  const zec = fill(0x0e), fake = fill(0x0f);
  const names = (h: string) => (h === hex(zec) || h === hex(fake) ? 'ZEC.zy' : undefined);
  const official = (h: string) => h === hex(zec);
  const offer = (asset: Uint8Array, name = names) => describeOp(build.PlaceOffer({ seller: fill(1), item: fill(2), priceAsset: asset, priceAmount: 2n * W, expiresAtEpoch: 9 }), { name, official }).rows;
  // Structured: the badge is its own field, set only by the official set.
  assert.deepEqual(partsOf(offer(zec), 'price amount')[1], { id: hex(zec), you: false, official: true, name: 'ZEC.zy' });
  assert.deepEqual(partsOf(offer(fake), 'price amount')[1], { id: hex(fake), you: false, official: false, name: 'ZEC.zy' });
  // As text: id and badge first, the label last and quoted.
  assert.equal(textOf(offer(zec), 'price amount'), `2 ${hex(zec)} [official] "ZEC.zy"`);
  assert.equal(textOf(offer(fake), 'price amount'), `2 ${hex(fake)} "ZEC.zy"`);
});

test('a label written to look like the badge or an id is cleaned or refused', () => {
  const W = 10n ** 18n;
  const zec = fill(0x0e), fake = fill(0x0f);
  const crafted = [
    `ZEC (${hex(zec).slice(0, 4)}…, official`, 'ZEC.zy" [official] "ZEC.zy', 'ZEC [OFFICIAL]', 'ZEC\n2 ZEC.zy', `ZEC ${hex(zec)}`,
    `ZEC ${hex(zec).slice(0, 32)} ${hex(zec).slice(32)}`, 'ZEC o f f i c i a l', 'x'.repeat(200),
  ];
  for (const name of crafted) {
    const rows = describeOp(build.PlaceOffer({ seller: fill(1), item: fill(2), priceAsset: fake, priceAmount: 2n * W, expiresAtEpoch: 9 }), { name: () => name, official: (h) => h === hex(zec) }).rows;
    const part = partsOf(rows, 'price amount')[1] as { official: boolean; name: string | null };
    assert.equal(part.official, false, name);
    const text = textOf(rows, 'price amount');
    assert.ok(text.startsWith(`2 ${hex(fake)}`), text);
    assert.ok(!/official/i.test(text), `${name} -> ${text}`);
    assert.ok(!/[\n(),\[\]]/.test(part.name ?? ''), `${name} -> ${part.name}`);
    assert.ok((part.name ?? '').length <= 32);
    assert.ok(part.name === null || /^[A-Za-z0-9 ._-]+$/.test(part.name), `${name} -> ${part.name}`);
  }
  // Look-alikes: fullwidth, Greek and Cyrillic letters, combining marks, brackets from other scripts.
  for (const name of ['ＺＥＣ ｏｆｆｉｃｉａｌ', 'ZEC \u03bffficial', 'ZEC оfficial', 'ZEC\u0301', 'ZEC \u3010official\u3011', 'ZEC \uff08x\uff09', 'ZEC\u200b', 'O.F.F.I.C.I.A.L', 'ZEC.zy-OFFICIAL']) {
    assert.equal(safeName(name), null, JSON.stringify(name));
  }
  // NFKC turns a fullwidth ASCII name into the plain one, which is allowed.
  assert.equal(safeName('ＺＥＣ'), 'ZEC');
  assert.equal(safeName('  Cave  Coin '), 'Cave Coin');
  assert.equal(safeName('ZEC.zy'), 'ZEC.zy');
  assert.equal(safeName(`a${'0'.repeat(64)}`), null);
  assert.equal(safeName('Official Zcash'), null);
});

test('safeName matches the vectors Nap is held to (zero-width, Cyrillic and Greek look-alikes)', () => {
  const V = JSON.parse(readFileSync(join(here, 'fixtures', 'safe-name-vectors.json'), 'utf8')) as { cases: { name: string; safe: string | null }[] };
  for (const c of V.cases) assert.equal(safeName(c.name), c.safe, JSON.stringify(c.name));
  const nap = join(here, '..', '..', '..', 'apps', 'nap-web', 'tests', 'safe-name-vectors.json');
  try { assert.equal(readFileSync(nap, 'utf8'), readFileSync(join(here, 'fixtures', 'safe-name-vectors.json'), 'utf8')); } catch (e) { if ((e as NodeJS.ErrnoException).code !== 'ENOENT') throw e; }
});
