// Offline payments, held to the vectors the Rust VM builds
// (zynzapd/tests/offline_vectors.rs). Neither side can move alone.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import * as ed from '@noble/ed25519';

import { hex, unhex } from '../src/object.js';
import { checkedUrl } from '../src/secure-url.js';
import {
  OfflineError, RefusedError, WITNESS_PROGRAM, askWitnesses, bodyBytes, bodyDigest, buildBody, checkShape, cosignMessage, decodeResponse,
  lockIntent, noteCommitment, offlineQueue, openReceived, parseFrame, paymentRequest, requestMessage, settleCoins, signPayment, signedRequest,
  MARGIN, checkRequest, lockPlan, offlineNow, payOffline, submitQueued, syncQueue, unlockIntent, verifyLockProof, verifyPackage, witnessId, witnessedSpendIntent,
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
    if (url.startsWith('https://down')) throw new Error('unreachable');
    return { arrayBuffer: async () => answers[url[8]].buffer.slice(0) };
  };
  const cert = await askWitnesses(['https://down', 'https://a', 'https://b'], new Uint8Array(3), 2, { fetchImpl });
  assert.deepEqual(cert.map((c) => c.index), [0, 2]);
  assert.ok(seen.every((t) => t === 'application/octet-stream'), 'a type browsers preflight');
  await assert.rejects(askWitnesses(['https://a'], new Uint8Array(3), 2, { fetchImpl }), /Only 1 of 2/);
  answers.c = conflict;
  await assert.rejects(askWitnesses(['https://c'], new Uint8Array(3), 1, { fetchImpl }), /already countersigned/);
});

// Distinct real frames over the fixture's body, and the receipt the chain
// gives when one applies.
const frames = await Promise.all([10000n, 9999n, 9998n].map((validUntil) => signPayment({ chain: v.chain, identity: payer, body: v.body, cert: v.cert, validUntil })));
const applied = { receipts_json: { version: 1, items: [{ type: 'WitnessSpent', spent: [v.nullifier], created: v.body.outputs.map((o) => noteCommitment(o.note)) }] } };
const memStore = () => { const m = new Map(); return { getItem: (k) => m.get(k) ?? null, setItem: (k, x) => m.set(k, x) }; };

test('WAL-2: one frame the chain refuses does not stall the payments queued after it', async () => {
  // The reviewer's PoC: a refused head of the queue (a torsioned signature,
  // an expired frame) used to be retried first forever.
  const q = offlineQueue(memStore(), 'q');
  q.add({ frame: frames[0], role: 'received' });
  q.add({ frame: frames[1], role: 'received' });
  const sent = [];
  const submit = async (_u, f) => {
    sent.push(hex(f));
    if (hex(f) === frames[0]) throw new RefusedError('refused: BadSignature');
    return applied;
  };
  for (let i = 0; i < 5; i++) await syncQueue(q, 'rpc', { submit });
  assert.deepEqual([...new Set(sent)], [frames[0], frames[1]], 'the second payment is sent');
  assert.equal(sent.filter((f) => f === frames[0]).length, 1, 'a refusal is not retried');
  assert.deepEqual(q.list().map((e) => e.state), ['refused', 'synced']);
  assert.equal(q.list()[0].why, 'refused: BadSignature');
  // The holder can remove it.
  q.remove(frames[0]);
  assert.deepEqual(q.list().map((e) => e.frame), [frames[1]]);
});

test('WAL-4: "already applied" reads unconfirmed, never synced', async () => {
  // The node records a frame's replay key before it applies, so a frame
  // the chain refused answers "already applied" the next time.
  const q = offlineQueue(memStore(), 'q');
  q.add({ frame: frames[0], role: 'received', amount: '5' });
  const submit = async () => { throw new RefusedError('already applied: this exact authorization has been used'); };
  await syncQueue(q, 'rpc', { submit });
  assert.equal(q.list()[0].state, 'unconfirmed');
  // A receipt that does not name this exact frame's notes is no settlement either.
  for (const result of [{ receipts: 'WitnessSpent' }, { receipts_json: { version: 1, items: [{ type: 'WitnessSpent', spent: ['07'.repeat(32)], created: [] }] } }, { receipts_json: { version: 2, items: [] } }, {}]) {
    const r = offlineQueue(memStore(), 'q');
    r.add({ frame: frames[0], role: 'received' });
    await syncQueue(r, 'rpc', { submit: async () => result });
    assert.equal(r.list()[0].state, 'unconfirmed', JSON.stringify(result));
  }
  // Only the chain's receipt for this exact frame reads synced, in either form.
  const debug = (h) => `[${h.match(/../g).map((x) => parseInt(x, 16)).join(', ')}]`;
  const text = `[WitnessSpent { spent: [${debug(v.nullifier)}], created: [${v.body.outputs.map((o) => debug(noteCommitment(o.note))).join(', ')}] }]`;
  for (const result of [applied, { receipts: text }]) {
    const r = offlineQueue(memStore(), 'q');
    r.add({ frame: frames[0], role: 'received' });
    await syncQueue(r, 'rpc', { submit: async () => result });
    assert.equal(r.list()[0].state, 'synced');
  }
});

test('queued payments: offline stops the sync, a busy door waits, a refused hop refuses what builds on it', async () => {
  const q = offlineQueue(memStore(), 'q');
  q.add({ frame: frames[0], role: 'received' });
  q.add({ frame: frames[1], role: 'received', before: [frames[0]] });
  q.add({ frame: frames[2], role: 'sent' });
  q.add({ frame: frames[0], role: 'received' });
  assert.equal(q.list().length, 3, 'one entry per frame');
  let online = false;
  const sent = [];
  const submit = async (_url, f) => {
    if (!online) throw new Error('Failed to fetch');
    sent.push(hex(f));
    if (hex(f) === frames[0]) return { receipts: '[Refused("that note is not locked")]' };
    if (hex(f) === frames[2]) throw new RefusedError('this account has sent its share of this epoch\'s intents; try again next epoch');
    return applied;
  };
  let r = await syncQueue(q, 'rpc', { submit });
  assert.equal(r.length, 1, 'no answer stops at the first');
  assert.ok(q.list().every((e) => e.state === 'queued'), 'nothing changes offline');
  online = true;
  r = await syncQueue(q, 'rpc', { submit });
  assert.deepEqual(q.list().map((e) => e.state), ['refused', 'refused', 'queued']);
  assert.equal(q.list()[0].why, 'that note is not locked');
  assert.match(q.list()[1].why, /builds on was refused/);
  assert.match(q.list()[2].why, /try again/);
  assert.deepEqual(sent, [frames[0], frames[2]], 'what builds on a refused frame is not sent');
  // Junk in storage is refused, not a stall.
  const j = offlineQueue(memStore(), 'q');
  j.add({ frame: 'zz', role: 'received' }); j.add({ frame: frames[1], role: 'received' });
  await syncQueue(j, 'rpc', { submit: async () => applied });
  assert.deepEqual(j.list().map((e) => e.state), ['refused', 'synced']);
});

test('submitQueued tells no answer apart from a refusal', async () => {
  const f = unhex(frames[0]);
  const reply = (body, ok = true, status = 200) => async () => ({ ok, status, json: async () => body });
  await assert.rejects(submitQueued('rpc', f, { post: async () => { throw new TypeError('Failed to fetch'); } }), OfflineError);
  await assert.rejects(submitQueued('rpc', f, { post: reply({}, false, 503) }), OfflineError);
  await assert.rejects(submitQueued('rpc', f, { post: async () => ({ ok: true, json: async () => { throw new SyntaxError('x'); } }) }), OfflineError);
  await assert.rejects(submitQueued('rpc', f, { post: reply({ error: { message: 'refused: BadSignature' } }) }), (e) => e instanceof RefusedError && e.reason === 'refused: BadSignature');
  assert.deepEqual(await submitQueued('rpc', f, { post: reply({ result: applied }) }), applied);
});

test('WAL-7: a refused payment gives its notes back, and a refused receipt takes its note away', () => {
  const coin = (c) => ({ commitment: c, note: {}, lock: {} });
  const { coins, settled } = settleCoins([coin('change'), coin('other'), coin('got')], [
    { frame: 'a', role: 'sent', state: 'refused', restore: [coin('spent1'), coin('spent2')], change: 'change' },
    { frame: 'b', role: 'received', state: 'refused', commitment: 'got' },
    { frame: 'c', role: 'sent', state: 'synced', restore: [coin('kept')], change: 'other' },
    { frame: 'd', role: 'sent', state: 'refused', settled: true, restore: [coin('again')] },
  ]);
  assert.deepEqual(coins.map((c) => c.commitment), ['other', 'spent1', 'spent2']);
  assert.deepEqual(settled, ['a', 'b']);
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

test('WAL-12: a witness or chain address on plain http is refused unless it is this device', async () => {
  const fetched = [];
  const fetchImpl = async (url) => { fetched.push(url); throw new Error('unreachable'); };
  await assert.rejects(askWitnesses(['http://192.168.1.20:8740', 'http://shop.local'], new Uint8Array(3), 1, { fetchImpl }), /https:\/\//);
  assert.deepEqual(fetched, [], 'nothing was sent');
  for (const ok of ['https://w.example', 'http://localhost:8740', 'http://127.0.0.1:8740', 'http://[::1]:8740']) assert.ok(checkedUrl(ok));
  for (const bad of ['http://10.0.0.2', 'ftp://w.example', 'javascript:alert(1)', 'https://u:p@w.example', 'not a url']) assert.throws(() => checkedUrl(bad), undefined, bad);
  const { rpcPost } = await import('../src/object.js');
  await assert.rejects(rpcPost('http://node.example/rpc', {}), /https:\/\//);
});

test('WAL-5: "now" offline is the chain\'s epoch at sync plus the time since at the fastest rate', () => {
  const at = 1_000_000;
  const synced = { epoch: 9_000, at, roots: ['00'.repeat(32)] };
  // 50 s after the sync: at 10 s an epoch that is 5, but full batches can
  // seal an epoch a second, so the chain may be 50 on.
  const { now } = offlineNow(synced, at + 50_000);
  assert.ok(now >= 9_050n, String(now));
  // Older than the margin at that rate (360 s), never synced, or a clock
  // behind the sync: sync first.
  assert.match(offlineNow(synced, at + (Number(MARGIN) + 1) * 1000).stale, /Sync first/);
  assert.match(offlineNow({ epoch: 0, roots: [] }, at).stale, /Sync first/);
  assert.match(offlineNow(synced, at - 1).stale, /clock/);
  assert.match(offlineNow({ ...synced, at: undefined }, at).stale, /Sync first/);
});

test('WAL-5: a payment checked against a stale "now" is refused where a fresh clock says so', async () => {
  // The fixture's lock ends at 10,000 and the margin is 100: with "now"
  // the synced epoch the payment passes; 60 fast epochs later it does not.
  const synced = { epoch: 9_850, at: 0, roots: v.roots };
  assert.equal((await check(pkg(), { now: 9_850n })).ok, true);
  const { now } = offlineNow(synced, 60_000);
  assert.equal((await check(pkg(), { now })).ok, false);
});

test('WAL-3: offline Pay shows the typed card and signs nothing until approved', async () => {
  const recipient = { accountHex: v.recipient.account, nullifier: unhex(v.recipient.nullifier_key) };
  const req = paymentRequest({ chain: v.chain, witness: v.witness.id, asset: v.note.asset, amount: 3n * 10n ** 18n, identity: recipient, viewing: unhex('11'.repeat(32)) });
  const coins = [{ note: v.note, lock: v.proof.lock, proof: v.proof }];
  const asked = [];
  const fetchImpl = async (url) => { asked.push(url); throw new Error('unreachable'); };
  let card = null;
  const args = { chain: v.chain, identity: payer, ownViewing: unhex('22'.repeat(32)), coins, request: req, witnessUrls: ['https://w.example'], fetchImpl, wadText: (x) => String(x / 10n ** 18n) };
  await assert.rejects(payOffline({ ...args, review: async (c) => { card = c; return false; } }), /Nothing was signed/);
  assert.deepEqual(asked, [], 'no request went to the witness');
  const facts = Object.fromEntries(card.facts);
  assert.equal(facts.Amount, '3 ZEC');
  assert.equal(facts['To Zyn account'], v.recipient.account, 'the recipient in full');
  assert.equal(facts.Witness, v.witness.id);
  assert.match(facts['Change back to you'], /^7 ZEC/);
  assert.match(facts['Valid until'], /epoch 10000/);
  // The typed rows are the witnessed spend's own S13 fields.
  const labels = card.rows.map((r) => r.label);
  for (const l of ['spender', 'rule', 'witness', 'inputs', 'outputs 1', 'outputs 2', 'valid until epoch']) assert.ok(labels.includes(l), l);
  // Approved, it goes on to the witness (unreachable here).
  await assert.rejects(payOffline({ ...args, review: async () => true }), /witness signatures/);
  assert.equal(asked.length, 1);
});

test('WAL-3: a request is checked before anything is built from it', () => {
  const ctx = { chain: v.chain, zecAsset: v.note.asset, witness: v.witness.id };
  const good = { v: 1, chain: v.chain, witness: v.witness.id, note: { ...v.expected.note }, nullifier: v.expected.nullifier, viewing: '11'.repeat(32) };
  assert.equal(checkRequest(good, ctx), good);
  const bad = {
    'another chain': { ...good, chain: 8 },
    'another witness': { ...good, witness: '00'.repeat(32) },
    'another asset': { ...good, note: { ...good.note, asset: '0d'.repeat(32) } },
    'zero': { ...good, note: { ...good.note, amount: '0' } },
    'negative': { ...good, note: { ...good.note, amount: '-5' } },
    'a number': { ...good, note: { ...good.note, amount: 5 } },
    'short owner': { ...good, note: { ...good.note, owner: 'ab' } },
    'upper-case nullifier': { ...good, nullifier: good.nullifier.toUpperCase() },
    'no viewing key': { ...good, viewing: undefined },
    'not a request': null,
  };
  for (const [name, r] of Object.entries(bad)) assert.throws(() => checkRequest(r, ctx), undefined, name);
});

test('WAL-7: Lock takes exactly the amount asked when the notes allow it, and says when they do not', () => {
  const n = (amount, c) => ({ amount: BigInt(amount), commitment: c });
  const held = [n(50, 'a'), n(3, 'b'), n(2, 'c'), n(5, 'd')];
  assert.deepEqual(lockPlan(held, 5n), { picked: [held[3]], sum: 5n, exact: true });
  const seven = lockPlan(held, 7n);
  assert.equal(seven.exact, true); assert.equal(seven.sum, 7n);
  assert.deepEqual(seven.picked.map((h) => h.commitment).sort(), ['c', 'd']);
  // 0.1 against one 50 note used to lock all 50 with no word.
  const over = lockPlan([n(50, 'a')], 1n);
  assert.deepEqual({ sum: over.sum, exact: over.exact }, { sum: 50n, exact: false });
  // Not exact: the smallest note above, not the largest.
  assert.equal(lockPlan(held, 4n).picked[0].commitment, 'd');
  assert.equal(lockPlan(held, 61n), null);
  assert.equal(lockPlan(held, 0n), null);
});

test('WAL-5: Nap counts at the seal floor the node holds (zynzapd::epoch_floor)', async () => {
  const { MIN_EPOCH_MS, MAX_ROOTS_AGE_MS } = await import('../src/offline.js');
  for (const chain of ['7', '212', '26460']) assert.equal(MIN_EPOCH_MS, v.min_epoch_ms[chain], chain);
  assert.equal(MAX_ROOTS_AGE_MS, Number(MARGIN) * MIN_EPOCH_MS);
});

test('the queue says what each state means, and the view asks for https witnesses', async () => {
  const { offlineSection, queueStateText } = await import('../src/offline-view.js');
  assert.match(queueStateText({ state: 'queued', expires: '10000' }), /sync before epoch 10000/);
  assert.equal(queueStateText({ state: 'synced' }), 'Synced');
  assert.match(queueStateText({ state: 'unconfirmed' }), /^Unconfirmed: .*cannot read whether it applied/);
  assert.equal(queueStateText({ state: 'refused', why: 'refused: BadSignature' }), 'Refused: refused: BadSignature');
  const html = offlineSection();
  assert.ok(html.includes('(https://…)') && !html.includes('(http://…)'));
  assert.match(html, /must use https:\/\//);
  assert.ok(html.includes('id="off-unlock"') && html.includes('id="off-card"'));
});
