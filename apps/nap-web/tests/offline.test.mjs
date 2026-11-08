// Offline payments, held to the vectors the Rust VM builds
// (zynzapd/tests/offline_vectors.rs). Neither side can move alone.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import * as ed from '@noble/ed25519';

import { hex, unhex } from '../src/object.js';
import {
  WITNESS_PROGRAM, askWitnesses, bodyBytes, bodyDigest, buildBody, checkShape, cosignMessage, decodeResponse,
  lockIntent, offlineQueue, openReceived, parseFrame, paymentRequest, requestMessage, signPayment, signedRequest,
  syncQueue, unlockIntent, verifyLockProof, verifyPackage, witnessId, witnessedSpendIntent,
} from '../src/offline.js';

const here = dirname(fileURLToPath(import.meta.url));
const v = JSON.parse(readFileSync(join(here, 'offline-vectors.json'), 'utf8'));
const clone = (x) => JSON.parse(JSON.stringify(x));
const payer = await (async () => {
  const secretKey = unhex(v.payer.seed);
  return { secretKey, publicKey: await ed.getPublicKeyAsync(secretKey), accountHex: v.payer.account, nullifier: unhex(v.payer.nullifier_key) };
})();
const pkg = () => ({ proofs: [{ proof: clone(v.proof), note: clone(v.note) }], hops: [{ body: clone(v.body), cert: clone(v.cert), frame: v.frame }] });
const check = (p, over = {}) => verifyPackage({ chain: v.chain, pkg: p, roots: v.roots, expected: v.expected, now: BigInt(v.epoch), margin: BigInt(v.margin), maxIo: v.max_io, ...over });

test('program ids, the witness id and the lock intents match the VM', () => {
  assert.equal(WITNESS_PROGRAM.bond, v.programs.bond);
  assert.equal(WITNESS_PROGRAM.lock, v.programs.lock);
  assert.equal(WITNESS_PROGRAM.spend, v.programs.spend);
  assert.equal(WITNESS_PROGRAM.claim, v.programs.claim);
  assert.equal(hex(witnessId(v.witness.keys, v.witness.threshold)), v.witness.id);
  // The fixture locks two notes; read them back out of its bytes.
  const pairs = v.lock_intent.slice(109 * 2);
  const notes = [];
  for (let i = 0; i < pairs.length; i += 128) notes.push({ commitment: pairs.slice(i, i + 64), nullifier: pairs.slice(i + 64, i + 128) });
  assert.equal(notes[0].commitment, v.commitment);
  assert.equal(hex(lockIntent({ owner: v.payer.account, witness: v.witness.id, expiresAt: 10000, notes })), v.lock_intent);
  assert.equal(hex(unlockIntent(v.payer.account, [v.commitment])), v.unlock_intent);
});

test('the body, its digest and what the witness and the payer sign match the VM', async () => {
  assert.equal(hex(bodyBytes(v.body)), v.body_bytes);
  const digest = bodyDigest(v.chain, v.body);
  assert.equal(hex(digest), v.digest);
  assert.equal(hex(cosignMessage(v.chain, v.witness.id, v.body.inputs.map(([, n]) => n), digest)), v.cosign_message);
  assert.equal(hex(requestMessage(v.chain, v.witness.id, digest)), v.request_message);
  assert.equal(hex(witnessedSpendIntent(v.body, v.cert)), v.intent);
  // Ed25519 is deterministic: the same key and intent make the same frame.
  assert.equal(await signPayment({ chain: v.chain, identity: payer, body: v.body, cert: v.cert, validUntil: BigInt(v.valid_until) }), v.frame);
  const req = await signedRequest({ chain: v.chain, identity: payer, proofs: [{ proof: v.proof, note: v.note }], hops: [], body: v.body });
  assert.equal(hex(req), v.request);
});

test('a lock proof from the node holds, and a tampered one does not', () => {
  assert.equal(verifyLockProof(v.proof), null);
  const p = clone(v.proof);
  p.lock.expires_at_epoch = 99999;
  assert.match(verifyLockProof(p), /not in the snapshot/);
  const q = clone(v.proof);
  q.bond.remaining = '1';
  assert.match(verifyLockProof(q), /witness section/);
});

test('a recipient accepts the payment offline and opens the amount with their own key', async () => {
  const r = await check(pkg());
  assert.equal(r.ok, true, r.why);
  assert.equal(r.expiresAt, 10000n);
  assert.equal(r.witness, v.witness.id);
  const opened = openReceived(v.body.outputs[0], unhex(v.recipient.viewing_secret));
  assert.equal(opened.amount, v.expected.note.amount);
  assert.equal(openReceived(v.body.outputs[0], unhex(v.payer.nullifier_key)), null);
});

test('a recipient refuses every payment the chain would refuse', async () => {
  const cases = {
    'unknown root': [pkg(), { roots: ['00'.repeat(32)] }],
    'too close to expiry': [pkg(), { now: 9950n }],
    'not what was asked': [pkg(), { expected: { ...v.expected, note: { ...v.expected.note, amount: '4000000000000000000' } } }],
    'another nullifier': [pkg(), { expected: { ...v.expected, nullifier: '07'.repeat(32) } }],
  };
  const mutate = (f) => { const p = pkg(); f(p); return [p, {}]; };
  Object.assign(cases, {
    'a different note opening': mutate((p) => { p.proofs[0].note.amount = '11000000000000000000'; }),
    'an empty ciphertext': mutate((p) => { p.hops[0].body.outputs[1].ciphertext = ''; }),
    'a long ciphertext': mutate((p) => { p.hops[0].body.outputs[1].ciphertext = '07'.repeat(145); }),
    'a zero output nullifier': mutate((p) => { p.hops[0].body.outputs[1].nullifier = '00'.repeat(32); }),
    'a repeated output nullifier': mutate((p) => { p.hops[0].body.outputs[1].nullifier = p.hops[0].body.outputs[0].nullifier; }),
    'value created': mutate((p) => { p.hops[0].body.outputs[1].note.amount = '8000000000000000000'; }),
    'one countersignature': mutate((p) => { p.hops[0].cert.pop(); }),
    'a forged countersignature': mutate((p) => { p.hops[0].cert[0].signature = '11'.repeat(64); }),
    'a frame over another body': mutate((p) => { p.hops[0].body.outputs[0].note.owner = 'cc'.repeat(32); }),
    'a broken payer signature': mutate((p) => { p.hops[0].frame = p.hops[0].frame.slice(0, 200) + (p.hops[0].frame[200] === '0' ? '1' : '0') + p.hops[0].frame.slice(201); }),
    'no proof': mutate((p) => { p.proofs = []; }),
  });
  for (const [name, [p, over]] of Object.entries(cases)) {
    const r = await check(p, over);
    assert.equal(r.ok, false, `${name} was accepted`);
  }
});

test('checkShape matches the chain on its own', () => {
  const amount = 10n * 10n ** 18n;
  assert.equal(checkShape(v.body, 16, amount, v.note.asset).length, 2);
  assert.throws(() => checkShape(v.body, 1, amount, v.note.asset), /max_io/);
  assert.throws(() => checkShape(v.body, 16, amount + 1n, v.note.asset), /conserved/);
  const zero = clone(v.body); zero.outputs[0].note.nonce = '00'.repeat(32);
  assert.throws(() => checkShape(zero, 16, amount, v.note.asset), /nonce/);
});

test('a payment request and the body built for it pay what was asked', async () => {
  const recipient = { accountHex: v.recipient.account, nullifier: unhex(v.recipient.nullifier_key) };
  const req = paymentRequest({ chain: v.chain, witness: v.witness.id, asset: v.note.asset, amount: 3n * 10n ** 18n, identity: recipient, viewing: unhex('11'.repeat(32)) });
  const coins = [{ note: v.note, lock: v.proof.lock }];
  const { body, picked } = buildBody({ identity: payer, ownViewing: unhex('22'.repeat(32)), coins, request: req });
  assert.equal(picked.length, 1);
  assert.equal(body.outputs[0].note.amount, req.note.amount);
  assert.equal(body.outputs[0].nullifier, req.nullifier);
  assert.equal(BigInt(body.outputs[1].note.amount), 7n * 10n ** 18n);
  assert.equal(checkShape(body, 16, 10n * 10n ** 18n, v.note.asset).length, 2);
  assert.throws(() => buildBody({ identity: payer, ownViewing: unhex('22'.repeat(32)), coins, request: { ...req, note: { ...req.note, amount: (11n * 10n ** 18n).toString() } } }), /Not enough/);
});

test('witness answers decode, and a quorum is gathered from local peers', async () => {
  const signed = new Uint8Array([...new TextEncoder().encode('ZYNWIT1\u0001'), 0, 2, ...new Uint8Array(64).fill(5)]);
  assert.deepEqual(decodeResponse(signed), { signed: { index: 2, signature: '05'.repeat(64) } });
  const conflict = new Uint8Array([...new TextEncoder().encode('ZYNWIT1\u0001'), 1, ...new Uint8Array(32).fill(4)]);
  assert.deepEqual(decodeResponse(conflict), { conflict: '04'.repeat(32) });
  assert.equal(decodeResponse(signed.subarray(0, 20)), null);
  const answers = { a: signed, b: new Uint8Array([...signed.subarray(0, 9), 0, ...signed.subarray(10)]) };
  const seen = [];
  const fetchImpl = async (url, init) => {
    seen.push(init.headers['content-type']);
    if (url.startsWith('http://down')) throw new Error('unreachable');
    return { arrayBuffer: async () => answers[url[7]].buffer.slice(0) };
  };
  const cert = await askWitnesses(['http://down', 'http://a', 'http://b'], new Uint8Array(3), 2, { fetchImpl });
  assert.deepEqual(cert.map((c) => c.index), [0, 2]);
  assert.ok(seen.every((t) => t === 'application/octet-stream'), 'a type browsers preflight');
  await assert.rejects(askWitnesses(['http://a'], new Uint8Array(3), 2, { fetchImpl }), /Only 1 of 2/);
  answers.c = conflict;
  await assert.rejects(askWitnesses(['http://c'], new Uint8Array(3), 1, { fetchImpl }), /already countersigned/);
});

test('queued payments submit in order on reconnect, and a refusal is kept with its reason', async () => {
  const store = new Map();
  const storage = { getItem: (k) => store.get(k) ?? null, setItem: (k, x) => store.set(k, x) };
  const q = offlineQueue(storage, 'q');
  q.add({ frame: 'aa', role: 'received' });
  q.add({ frame: 'bb', role: 'received', before: ['aa'] });
  q.add({ frame: 'cc', role: 'sent' });
  q.add({ frame: 'aa', role: 'received' });
  assert.equal(q.list().length, 3, 'one entry per frame');
  let online = false;
  const sent = [];
  const submit = async (_url, f) => {
    if (!online) throw new Error('Failed to fetch');
    sent.push(hex(f));
    if (hex(f) === 'cc') return { receipts: 'Refused("not locked")' };
    if (sent.filter((x) => x === hex(f)).length > 1) throw new Error('already applied: this exact authorization has been used');
    return { receipts: 'WitnessSpent' };
  };
  let r = await syncQueue(q, 'rpc', { submit });
  assert.equal(r[0].state, 'queued');
  assert.ok(q.list().every((e) => e.state === 'queued'), 'nothing changes offline');
  online = true;
  r = await syncQueue(q, 'rpc', { submit });
  assert.deepEqual(q.list().map((e) => e.state), ['synced', 'synced', 'refused']);
  assert.equal(q.list()[2].why, 'not locked');
  assert.deepEqual(sent.slice(0, 3), ['aa', 'aa', 'bb']);
});

test('a frame parses to its chain, expiry, key and intent', () => {
  const f = parseFrame(v.frame);
  assert.equal(f.chain, v.chain);
  assert.equal(f.validUntil, BigInt(v.valid_until));
  assert.equal(hex(f.intent), v.intent);
  assert.equal(parseFrame(v.frame.slice(0, 100)), null);
});

test('the view says plainly what a holder must know before acting, inline', async () => {
  const { offlineSection } = await import('../src/offline-view.js');
  const html = offlineSection();
  for (const label of ['Offline payments', '>Pay <', '<span>Receive</span>', '<h2>Queued</h2>', '>Lock <', '>Sync<']) assert.ok(html.includes(label), label);
  // Finality and the witness are on the view itself, not behind a tip.
  const risk = /<p class="notice show" id="off-risk">([^<]*)<\/p>/.exec(html)?.[1] || '';
  assert.match(risk, /final only once synced/);
  assert.match(risk, /witness/);
  assert.ok(!html.includes('data-tip'), 'nothing a holder must know is hidden in a tip');
});

test('WAL-1: a payer frame the chain refuses (torsioned or non-canonical R) is not "received"', async () => {
  // Built by the Rust side, which checks decode_authorized refuses each.
  assert.equal(v.refused_frames.length, 2);
  for (const { name, frame } of v.refused_frames) {
    const p = pkg(); p.hops[0].frame = frame;
    const r = await check(p);
    assert.equal(r.ok, false, `${name} was accepted`);
    assert.match(r.why, /signature does not verify/);
  }
  // The reviewer's PoC, built here from the payer's seed: R + T, T of order 2.
  const L = 2n ** 252n + 27742317777372353535851937790883648493n;
  const le = (b) => { let x = 0n; for (let i = b.length - 1; i >= 0; i--) x = (x << 8n) | BigInt(b[i]); return x; };
  const le32 = (x) => { const o = new Uint8Array(32); for (let i = 0; i < 32; i++) { o[i] = Number(x & 0xffn); x >>= 8n; } return o; };
  const { sha512 } = await import('@noble/hashes/sha2.js');
  const { signingPayload } = await import('../src/object.js');
  const e = await ed.utils.getExtendedPublicKeyAsync(unhex(v.payer.seed));
  const T = ed.Point.fromHex('ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f', true);
  const msg = signingPayload(v.chain, BigInt(v.valid_until), unhex(v.intent));
  const r = 123456789n;
  const Rb = ed.Point.BASE.multiply(r).add(T).toBytes();
  const k = le(sha512(new Uint8Array([...Rb, ...e.pointBytes, ...msg]))) % L;
  const sig = new Uint8Array([...Rb, ...le32((r + k * e.scalar) % L)]);
  assert.equal(await ed.verifyAsync(sig, msg, e.pointBytes), true, 'noble\'s default takes it');
  const frame = v.frame.slice(0, 87 * 2) + hex(sig) + v.frame.slice(151 * 2);
  const p = pkg(); p.hops[0].frame = frame;
  assert.equal((await check(p)).ok, false);
  // The honest frame still passes.
  assert.equal((await check(pkg())).ok, true);
});
