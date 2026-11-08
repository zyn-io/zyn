// WAL-1: Nap checks Ed25519 exactly as the chain does (ed25519-dalek
// `verify_strict`), held to the chain's own verdicts
// (zyn-vm/tests/ed25519_strict_vectors.rs builds them; this is a copy).

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import * as ed from '@noble/ed25519';

import { unhex } from '../src/object.js';
import { verifyStrict } from '../src/ed25519-strict.js';
import { quorum } from '../src/offline.js';
import { verifyContentProof } from '../src/object.js';

const here = dirname(fileURLToPath(import.meta.url));
const raw = readFileSync(join(here, 'ed25519-strict-vectors.json'), 'utf8');
const { cases } = JSON.parse(raw);
const b = (s) => (s ? unhex(s) : new Uint8Array(0));

test('the copy is the chain\'s file, byte for byte, where both are checked out', () => {
  const rust = join(here, '../../../zyn-vm/tests/data/ed25519-strict-vectors.json');
  if (existsSync(rust)) assert.equal(raw, readFileSync(rust, 'utf8'));
  assert.ok(cases.length >= 20);
  // The file disagrees with a lenient check where it should, or it tests nothing.
  assert.ok(cases.some((c) => c.chain_accepts) && cases.some((c) => !c.chain_accepts));
});

test('Nap accepts exactly the signatures the chain accepts', () => {
  for (const c of cases) {
    assert.equal(verifyStrict(b(c.sig), b(c.msg), b(c.key)), c.chain_accepts, c.name);
  }
});

test('a lenient check would disagree: these are the cases that matter', async () => {
  let differs = 0;
  for (const c of cases) {
    const lenient = await ed.verifyAsync(b(c.sig), b(c.msg), b(c.key)).catch(() => false);
    if (lenient !== c.chain_accepts) differs++;
  }
  assert.ok(differs >= 5, `only ${differs} cases separate ZIP-215 from the chain`);
});

test('witness countersignatures are checked the chain\'s way too', async () => {
  for (const c of cases) {
    if (!/^[0-9a-f]{64}$/.test(c.key)) continue;
    const bad = await quorum([c.key], 1, [{ index: 0, signature: c.sig }], b(c.msg));
    assert.equal(bad === null, c.chain_accepts, c.name);
  }
});

test('malformed input is refused, never thrown', () => {
  for (const [s, m, k] of [[new Uint8Array(63), new Uint8Array(0), new Uint8Array(32)], [new Uint8Array(64), new Uint8Array(0), new Uint8Array(31)], ['00', new Uint8Array(0), new Uint8Array(32)], [null, null, null]]) {
    assert.equal(verifyStrict(s, m, k), false);
  }
});

test('a content proof signed with a torsioned R is refused', async () => {
  const { contentProof, leaf, accountOf } = await import('../src/object.js');
  const { sha512 } = await import('@noble/hashes/sha2.js');
  const secretKey = new Uint8Array(32).fill(0x42);
  const e = await ed.utils.getExtendedPublicKeyAsync(secretKey);
  const nonce = new Uint8Array(32).fill(3);
  const te = new TextEncoder();
  const token = leaf(te.encode('objectvm.token.v1'), accountOf(e.pointBytes), nonce);
  const hash = new Uint8Array(32).fill(9);
  const proof = await contentProof(secretKey, nonce, token, hash, 7);
  assert.equal(await verifyContentProof(token, hash, proof, 7), true, 'an honest proof holds');
  // The same proof with R + T (T of order 2): ZIP-215 accepts it.
  const c = new Uint8Array(4); new DataView(c.buffer).setUint32(0, 7, false);
  const msg = new Uint8Array([...te.encode('zyn.jade.content.v2'), ...c, ...token, ...hash]);
  const L = 2n ** 252n + 27742317777372353535851937790883648493n;
  const le = (x) => { let n = 0n; for (let i = x.length - 1; i >= 0; i--) n = (n << 8n) | BigInt(x[i]); return n; };
  const le32 = (n) => { const o = new Uint8Array(32); for (let i = 0; i < 32; i++) { o[i] = Number(n & 0xffn); n >>= 8n; } return o; };
  const T = ed.Point.fromHex('ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f', true);
  const r = 987654321n;
  const R = ed.Point.BASE.multiply(r).add(T).toBytes();
  const k = le(sha512(new Uint8Array([...R, ...e.pointBytes, ...msg]))) % L;
  const sig = new Uint8Array([...R, ...le32((r + k * e.scalar) % L)]);
  assert.equal(await ed.verifyAsync(sig, msg, e.pointBytes), true, 'ZIP-215 takes it');
  const hexOf = (x) => Array.from(x, (v) => v.toString(16).padStart(2, '0')).join('');
  assert.equal(await verifyContentProof(token, hash, { ...proof, signature: hexOf(sig) }, 7), false);
});
