// The holder approves the typed fields of the bytes Nap signs (S13), held to
// what Rust renders: tests/typed-vectors.json is a copy of
// packages/zyn-sdk/test/fixtures/typed-vectors.json, which
// zynzapd/tests/typed_vectors.rs writes.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { x25519 } from '@noble/curves/ed25519.js';
import { decodeIntent, describe, encodeType, hashStruct, ownNotesProblem, rowText, safeName, typedIntent, withoutNonce } from '../src/typed-intent.js';
import { openNote, PROGRAM, sealNote, spendIntent, hex, unhex } from '../src/object.js';

const T = JSON.parse(readFileSync(new URL('./typed-vectors.json', import.meta.url), 'utf8'));
const text = (d, label) => rowText(d.rows.find((r) => r.label === label));

test('every op Nap signs renders as Rust renders it, field for field, type string and struct hash', () => {
  assert.ok(T.vectors.length >= 44);
  for (const v of T.vectors) {
    const r = typedIntent(unhex(v.hex));
    assert.deepEqual(r, v.typed, v.op);
    assert.equal(encodeType(r), v.encodeType, `${v.op}: encodeType`);
    assert.equal(hex(hashStruct(r)), v.structHash, `${v.op}: struct hash`);
  }
});

test('a cut-short, padded or unknown intent is refused with a message, never shown', () => {
  for (const v of T.vectors) {
    const b = unhex(v.hex);
    for (let n = 0; n < b.length; n += Math.max(1, Math.floor(b.length / 40))) assert.throws(() => typedIntent(b.subarray(0, n)), /Nap cannot read this intent/, `${v.op} at ${n}`);
    assert.throws(() => typedIntent(Uint8Array.of(...b, 0)), /bytes left over/);
  }
  assert.throws(() => typedIntent(Uint8Array.of(1, 2, 3)), /does not sign that kind/);
  assert.throws(() => typedIntent(Uint8Array.of(2, ...new Uint8Array(64), 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0)), /longer than the intent/);
});

test('describe shows the holder as you, assets beside their full address, and the badge only from the official set', () => {
  const swap = T.vectors.find((v) => v.op === 'Swap');
  const d = typedIntent(unhex(swap.hex));
  const trader = d.fields[0].value;
  const change = d.fields.find((f) => f.name === 'change').value[0].value;
  const asset = change[1].value[0].value;
  const shown = describe(d, { me: trader, name: (h) => (h === asset ? 'ZEC.zy' : undefined), official: (h) => h === asset, validUntilEpoch: 77 });
  assert.equal(text(shown, 'trader'), 'you');
  assert.equal(text(shown, 'rule'), 'amm-swap');
  assert.match(text(shown, 'change'), new RegExp(`^\\S+ ${asset} \\[official\\] "ZEC.zy" to `));
  assert.equal(text(shown, 'valid until epoch'), '77');
  const look = describe(d, { me: trader, name: () => 'ZEC.zy', official: () => false });
  assert.doesNotMatch(text(look, 'change'), /official/);
});

test('a name crafted to look like the badge or an id is cleaned or refused', () => {
  for (const n of ['ZEC (8f3a…, official', 'ZEC" [official] "', 'ZEC\n2 ZEC.zy', `ZEC ${'ab'.repeat(32)}`, 'O F F I C I A L']) {
    const s = safeName(n);
    assert.ok(s === null || (!/official/i.test(s) && !/[\n(),[\]"]/.test(s) && s.length <= 32), `${n} -> ${s}`);
  }
  for (const n of ['ＺＥＣ ｏｆｆｉｃｉａｌ', 'ZEC \u03bffficial', 'ZEC оfficial', 'ZEC\u0301', 'ZEC \u3010official\u3011', 'ZEC \uff08x\uff09', 'ZEC\u200b', 'O.F.F.I.C.I.A.L']) {
    assert.equal(safeName(n), null, JSON.stringify(n));
  }
  assert.equal(safeName('ＺＥＣ'), 'ZEC');
  assert.equal(safeName('ZEC.zy'), 'ZEC.zy');
});

test('a retry that took the next nonce is the same approval; any other change is not', () => {
  const swap = T.vectors.find((v) => v.op === 'Swap');
  const b = unhex(swap.hex);
  const d = typedIntent(b);
  const nonceAt = 1 + 32 + 32 + 32 + 1 + 16 + 16;
  const next = b.slice(); next[nonceAt] ^= 1;
  assert.equal(withoutNonce(typedIntent(next)), withoutNonce(d));
  const floor = b.slice(); floor[nonceAt - 1] ^= 1;
  assert.notEqual(withoutNonce(typedIntent(floor)), withoutNonce(d));
});

test('a note sent back to the holder must open with their key', () => {
  const viewing = new Uint8Array(32).fill(5);
  const me = new Uint8Array(32).fill(9);
  const note = { asset: new Uint8Array(32).fill(1), amount: 10n ** 18n, owner: me, nonce: new Uint8Array(32).fill(3) };
  const good = sealNote(x25519.getPublicKey(viewing), new Uint8Array(32).fill(7), note);
  const intent = (enc) => spendIntent(me, PROGRAM.privateTransfer, [], [{ note, enc }]);
  assert.equal(ownNotesProblem(intent(good), hex(me), viewing, openNote), null);
  const other = sealNote(x25519.getPublicKey(new Uint8Array(32).fill(6)), new Uint8Array(32).fill(7), note);
  assert.match(ownNotesProblem(intent(other), hex(me), viewing, openNote), /does not open with your key/);
  assert.equal(decodeIntent(intent(good)).name, 'Spend');
});
