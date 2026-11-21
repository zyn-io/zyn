// Offline payments: witnessed notes (objectvm::witness on the Rust side).
//
// A note locked to a witness (one key, or k of n, such as a shop's phones)
// can be paid with no connection. The witness countersigns each nullifier
// once, so one note cannot pay two people. The recipient checks the
// payment offline against a snapshot root they synced earlier, keeps the
// signed intent in a queue, and anyone submits it on reconnect. Until then
// it is not final: it settles when synced, and only before the lock expires.
//
// Every layout here is a wire format shared with Rust and held to
// `tests/offline-vectors.json`, which the Rust side builds from the VM.

import * as ed from '@noble/ed25519';
import { sha256 } from '@noble/hashes/sha2.js';
import {
  accountOf, commitment, concatBytes, hex, i128Bytes, leaf, nullifierOf, objectCall,
  openNote, rpcPost, sealNote, signingPayload, u32be, u64be, vmId,
} from './object.js';
import { decodeIntent, describe, typedIntent } from './typed-intent.js';
import { checkedUrl } from './secure-url.js';
import { verifyStrict } from './ed25519-strict.js';

const te = new TextEncoder();
const MAX_NOTE_CIPHERTEXT = 144;
/// `objectvm::witness::MAX_LOCK_EPOCHS`: the longest a lock (and so an
/// offline frame) may run.
export const MAX_LOCK_EPOCHS = 241_920n;
/// Epochs of lock and frame a received payment must have left, so there is
/// time to sync it.
export const MARGIN = 360n;

function h32(s, what = 'value') {
  if (typeof s !== 'string' || !/^[0-9a-f]{64}$/.test(s)) throw new Error(`${what} is not 32 hex bytes`);
  return unhexStrict(s);
}
function unhexStrict(s) {
  if (typeof s !== 'string' || s.length % 2 || /[^0-9a-f]/.test(s)) throw new Error('not hex');
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(s.slice(i * 2, i * 2 + 2), 16);
  return out;
}
const eq = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);
const u8 = (n) => new Uint8Array([n]);
const big = (v) => (typeof v === 'bigint' ? v : BigInt(v));

const named = (name) => hex(leaf(te.encode('zyn.program.named.v1'), u32be(name.length), te.encode(name)));
/// Program ids, pinned to `objectvm::witness`.
export const WITNESS_PROGRAM = {
  bond: named('witness-bond'),
  lock: named('witness-lock'),
  spend: named('witness-spend'),
  claim: named('witness-claim'),
};

/// `H("objectvm.witness.set.v1" ‖ k ‖ n ‖ keys)`. Keys sorted ascending.
export function witnessId(keys, threshold) {
  return leaf(te.encode('objectvm.witness.set.v1'), u8(threshold), u32be(keys.length), ...keys.map((k) => h32(k, 'a witness key')));
}

/// `Op::Lock`: encumber notes to a witness until an epoch, each declaring
/// the nullifier it will be spent under. Signed and submitted while online.
export function lockIntent({ owner, witness, expiresAt, notes }) {
  const parts = [u8(82), h32(owner), h32(WITNESS_PROGRAM.lock), h32(witness), u64be(expiresAt), u32be(notes.length)];
  for (const n of notes) parts.push(h32(n.commitment), h32(n.nullifier));
  return concatBytes(...parts);
}

/// `Op::Unlock`: the owner lifts a lock after it expires.
export function unlockIntent(owner, commitments) {
  return concatBytes(u8(83), h32(owner), h32(WITNESS_PROGRAM.lock), u32be(commitments.length), ...commitments.map((c) => h32(c)));
}

function noteBytes(n) {
  return concatBytes(h32(n.asset), i128Bytes(big(n.amount)), h32(n.owner), h32(n.nonce));
}

/// `witness::Body::encode`.
export function bodyBytes(body) {
  const parts = [h32(body.spender), h32(body.witness), u32be(body.inputs.length)];
  for (const [c, n] of body.inputs) parts.push(h32(c), h32(n));
  parts.push(u32be(body.outputs.length));
  for (const o of body.outputs) {
    const ct = unhexStrict(o.ciphertext);
    parts.push(noteBytes(o.note), h32(o.epk), u32be(ct.length), ct, h32(o.nullifier));
  }
  return concatBytes(...parts);
}

export const bodyDigest = (chain, body) => leaf(te.encode('objectvm.witness.body.v1'), u32be(chain), bodyBytes(body));

/// What every witness key signs: the nullifiers and the digest, nothing else.
export function cosignMessage(chain, witness, nullifiers, digest) {
  return leaf(te.encode('objectvm.witness.cosign.v1'), u32be(chain), h32(witness), u32be(nullifiers.length), ...nullifiers.map((n) => h32(n)), digest);
}

/// What the payer signs to ask a witness to countersign.
export const requestMessage = (chain, witness, digest) => leaf(te.encode('objectvm.witness.request.v1'), u32be(chain), h32(witness), digest);

function certBytes(cert) {
  return concatBytes(u32be(cert.length), ...cert.map((c) => concatBytes(u8(c.index), unhexStrict(c.signature))));
}

/// `Op::WitnessedSpend`: the body and the quorum's countersignatures.
export function witnessedSpendIntent(body, cert) {
  return concatBytes(u8(84), h32(WITNESS_PROGRAM.spend), bodyBytes(body), certBytes(cert));
}

// --- Lock proofs ------------------------------------------------------------

const node = (l, r) => sha256(concatBytes(u8(1), l, r));
function fold(leafHash, path) {
  let h = leafHash;
  for (const s of path) h = s.right ? node(h32(s.sibling), h) : node(h, h32(s.sibling));
  return h;
}
function merkleRoot(leaves) {
  if (!leaves.length) return new Uint8Array(32);
  let level = leaves;
  while (level.length > 1) {
    const next = [];
    for (let i = 0; i + 1 < level.length; i += 2) next.push(node(level[i], level[i + 1]));
    if (level.length % 2) next.push(level[level.length - 1]);
    level = next;
  }
  return level[0];
}

const lockLeaf = (c, l) => leaf(te.encode('objectvm.witness.lock.v1'), h32(c), h32(l.owner), h32(l.witness), u64be(l.expires_at_epoch), h32(l.nullifier));
function bondLeaf(id, b) {
  return leaf(te.encode('objectvm.witness.bond.v1'), h32(id), h32(b.operator), u8(b.threshold), u32be(b.keys.length), ...b.keys.map((k) => h32(k)), h32(b.asset), i128Bytes(big(b.remaining)), u64be(b.until_epoch));
}
const SECTION_WITNESS = 8;

/// A lock proof (`zyn_witnessProof`) holds up to its own root.
export function verifyLockProof(p) {
  if (!Array.isArray(p.sections) || p.sections.length <= SECTION_WITNESS) return 'too few sections';
  if (hex(witnessId(p.bond.keys, p.bond.threshold)) !== p.lock.witness) return 'the bond is not the lock\'s witness';
  if (hex(fold(lockLeaf(p.commitment, p.lock), p.lock_path)) !== p.locks_root) return 'the lock is not in the snapshot';
  const bondsRoot = fold(bondLeaf(p.lock.witness, p.bond), p.bond_path);
  const section = leaf(te.encode('objectvm.witness.v1'), h32(p.locks_root), bondsRoot, h32(p.retired_root), h32(p.claimed_root));
  if (hex(section) !== p.sections[SECTION_WITNESS]) return 'the witness section does not open';
  if (hex(merkleRoot(p.sections.map((s) => h32(s)))) !== p.root) return 'the sections do not open the root';
  return null;
}

// --- The checks the chain makes, offline -------------------------------------

const noteOf = (n) => ({ asset: h32(n.asset), amount: big(n.amount), nonce: h32(n.nonce) });
const commitOf = (n) => hex(commitment(noteOf(n), h32(n.owner)));
/// A note's commitment, as hex, from its opening.
export const noteCommitment = commitOf;

/// `witness::check_shape`, line for line: what the chain refuses for a
/// body's shape, a recipient refuses too. Returns the output commitments.
export function checkShape(body, maxIo, inAmount, asset) {
  if (!body.inputs.length || body.inputs.length > maxIo) throw new Error('a witnessed spend consumes between one and max_io notes');
  if (!body.outputs.length || body.outputs.length > maxIo) throw new Error('a witnessed spend creates between one and max_io notes');
  body.inputs.forEach(([c, n], i) => {
    if (body.inputs.slice(0, i).some(([x, y]) => x === c || y === n)) throw new Error('the same note or nullifier twice in one spend');
  });
  const made = [];
  const declared = [];
  let out = 0n;
  for (const o of body.outputs) {
    const ct = unhexStrict(o.ciphertext);
    if (!ct.length) throw new Error('an output needs an encrypted note');
    if (ct.length > MAX_NOTE_CIPHERTEXT) throw new Error('a note\'s ciphertext is at most 144 bytes');
    if (o.note.asset !== asset) throw new Error('a witnessed spend moves one asset');
    if (/^0+$/.test(o.note.nonce)) throw new Error('an output needs a nonce');
    if (big(o.note.amount) <= 0n) throw new Error('an output must be worth something');
    const c = commitOf(o.note);
    if (made.includes(c)) throw new Error('output already exists');
    if (/^0+$/.test(o.nullifier) || declared.includes(o.nullifier) || body.inputs.some(([, x]) => x === o.nullifier)) throw new Error('an output\'s nullifier is spent or declared');
    declared.push(o.nullifier);
    out += big(o.note.amount);
    made.push(c);
  }
  if (out !== inAmount) throw new Error('value not conserved');
  return made;
}

/// A quorum: `threshold` distinct valid signatures from `keys` over `msg`.
export async function quorum(keys, threshold, cert, msg) {
  if (cert.length > keys.length) return 'more countersignatures than witness keys';
  const seen = new Set();
  for (const c of cert) {
    if (!(c.index < keys.length)) return 'a countersignature names no witness key';
    if (seen.has(c.index)) return 'one witness key countersigned twice in one certificate';
    seen.add(c.index);
    let ok = false;
    // The chain's check (verify_strict), not noble's ZIP-215 default (WAL-1).
    try { ok = verifyStrict(unhexStrict(c.signature), msg, h32(keys[c.index])); } catch { ok = false; }
    if (!ok) return 'a countersignature does not verify';
  }
  return seen.size >= threshold ? null : 'too few witness countersignatures';
}

/// Read a holder's frame (`ZYNAUTH1`, one Ed25519 credential).
export function parseFrame(frame) {
  const f = typeof frame === 'string' ? unhexStrict(frame) : frame;
  if (f.length < 8 + 1 + 4 + 32 + 8 + 2 + 32 + 64 + 4) return null;
  if (!eq(f.subarray(0, 8), te.encode('ZYNAUTH1')) || f[8] !== 1) return null;
  const dv = new DataView(f.buffer, f.byteOffset, f.byteLength);
  const chain = dv.getUint32(9, false);
  const vm = f.subarray(13, 45);
  const validUntil = dv.getBigUint64(45, false);
  if (f[53] !== 1 || f[54] !== 1) return null;
  const key = f.subarray(55, 87);
  const signature = f.subarray(87, 151);
  const len = dv.getUint32(151, false);
  if (f.length !== 155 + len) return null;
  return { chain, vm, validUntil, key, signature, intent: f.subarray(155) };
}

/// Check a payment with no connection. `pkg` is what the payer hands over:
/// `{proofs: [{proof, note}], hops: [{body, cert, frame}]}`. `roots` are
/// the snapshot roots this wallet synced; `now` the latest epoch it knows.
/// Resolves to `{ok: true, expiresAt}` or `{ok: false, why}`.
export async function verifyPackage({ chain, pkg, roots, expected, now, margin = MARGIN, maxIo = 16 }) {
  try {
    return { ok: true, ...(await walk({ chain, proofs: pkg.proofs, steps: pkg.hops.map((h) => ({ body: h.body, hop: h })), roots, now, margin, maxIo, expected })) };
  } catch (e) {
    return { ok: false, why: e.message };
  }
}

async function walk({ chain, proofs, steps, roots, now, margin, maxIo, expected }) {
  now = big(now); margin = big(margin);
  const avail = new Map();
  const commitments = [];
  const nullifiers = [];
  let set = null;
  for (const { proof, note } of proofs || []) {
    if (!roots.includes(proof.root)) throw new Error('This payment is proven against a root this wallet has not synced. Sync once, then accept.');
    const bad = verifyLockProof(proof);
    if (bad) throw new Error(`The lock proof does not hold: ${bad}`);
    if (commitOf(note) !== proof.commitment) throw new Error('The note does not open the locked commitment');
    if (note.owner !== proof.lock.owner || note.asset !== proof.bond.asset) throw new Error('The note is not the lock owner\'s');
    if (set && set.id !== proof.lock.witness) throw new Error('The notes are locked to different witnesses');
    set ||= { id: proof.lock.witness, keys: proof.bond.keys, threshold: proof.bond.threshold, bond: proof.bond };
    if (commitments.includes(proof.commitment) || nullifiers.includes(proof.lock.nullifier)) throw new Error('the same note twice');
    commitments.push(proof.commitment); nullifiers.push(proof.lock.nullifier);
    avail.set(proof.commitment, { note, lock: proof.lock });
  }
  if (!set) throw new Error('No locked note is proven');
  if (!steps.length) throw new Error('Nothing is paid');
  const soon = now + margin;
  let last = [];
  let lastExpiry = 0n;
  for (const { body, hop, request } of steps) {
    if (body.witness !== set.id) throw new Error('A step names another witness');
    if (!body.inputs.length || body.inputs.length > maxIo) throw new Error('a witnessed spend consumes between one and max_io notes');
    let amount = 0n; let expiry = null; let asset = null;
    body.inputs.forEach(([c, n], i) => {
      if (body.inputs.slice(0, i).some(([x, y]) => x === c || y === n)) throw new Error('the same note or nullifier twice in one spend');
      const got = avail.get(c);
      if (!got) throw new Error('A step spends a note nobody proved');
      if (got.lock.owner !== body.spender) throw new Error('A step spends a note that is not the spender\'s');
      if (got.lock.nullifier !== n) throw new Error('A locked note is spent only under the nullifier it declared');
      amount += big(got.note.amount);
      const e = big(got.lock.expires_at_epoch);
      expiry = expiry === null || e < expiry ? e : expiry;
      asset = got.note.asset;
    });
    const made = checkShape(body, maxIo, amount, asset);
    made.forEach((c, i) => {
      if (commitments.includes(c)) throw new Error('output already exists');
      if (nullifiers.includes(body.outputs[i].nullifier)) throw new Error('an output\'s nullifier is spent or declared');
    });
    if (expiry < soon) throw new Error(`The lock expires at epoch ${expiry}: too soon to sync`);
    const digest = bodyDigest(chain, body);
    if (hop) {
      const f = parseFrame(hop.frame);
      if (!f || f.chain !== chain || !eq(f.vm, vmId())) throw new Error('The payer\'s signature is not for this chain');
      if (f.validUntil < soon) throw new Error(`The payer's signature expires at epoch ${f.validUntil}: too soon to sync`);
      if (f.validUntil + margin < expiry) throw new Error('The payer\'s signature closes well before the lock expires');
      if (f.validUntil > now + MAX_LOCK_EPOCHS) throw new Error('The payer\'s signature runs longer than the node takes');
      const bad = await quorum(set.keys, set.threshold, hop.cert, cosignMessage(chain, set.id, body.inputs.map(([, n]) => n), digest));
      if (bad) throw new Error(`The witness countersignature does not hold: ${bad}`);
      if (!eq(f.intent, witnessedSpendIntent(body, hop.cert))) throw new Error('The payer signed a different payment');
      const ok = verifyStrict(f.signature, signingPayload(chain, f.validUntil, f.intent), f.key);
      if (!ok || hex(accountOf(f.key)) !== body.spender) throw new Error('The payer\'s signature does not verify');
    } else if (request) {
      const ok = verifyStrict(request.signature, requestMessage(chain, set.id, digest), request.key);
      if (!ok || hex(accountOf(request.key)) !== body.spender) throw new Error('The request is not signed by the note\'s owner');
    }
    body.inputs.forEach(([c]) => avail.delete(c));
    last = [];
    made.forEach((c, i) => {
      const o = body.outputs[i];
      commitments.push(c); nullifiers.push(o.nullifier);
      avail.set(c, { note: o.note, lock: { owner: o.note.owner, witness: set.id, expires_at_epoch: expiry, nullifier: o.nullifier } });
      last.push(o);
    });
    lastExpiry = expiry;
  }
  if (expected) {
    const mine = last.find((o) => ['asset', 'amount', 'owner', 'nonce'].every((k) => String(o.note[k]) === String(expected.note[k])));
    if (!mine) throw new Error('This payment does not pay what was asked');
    if (mine.nullifier !== expected.nullifier) throw new Error('This payment changed the nullifier you asked for');
  }
  return { expiresAt: lastExpiry, witness: set.id, bond: set.bond, threshold: set.threshold, keys: set.keys.length };
}

// --- The clock offline (WAL-5) ------------------------------------------------

/// The shortest an epoch can take, in milliseconds. An epoch seals after 10 s
/// or as soon as 64 intents fill it, so time since a sync is counted at this,
/// the fastest rate: the chain can be no further on than that.
export const MIN_EPOCH_MS = 1_000;
/// The nominal epoch, for showing a local time.
export const EPOCH_MS = 10_000;
/// Roots synced longer ago than this are too old to judge a payment by: the
/// margin, at the fastest rate, so the worst-case advance stays inside it.
export const MAX_ROOTS_AGE_MS = Number(MARGIN) * MIN_EPOCH_MS;

/// The latest epoch the chain can be at now, offline: its epoch at the last
/// sync (the node's own, not the newest root's) plus the time since at the
/// fastest rate. `{ now }`, or `{ stale }` with why the holder must sync
/// first: never synced, synced too long ago, or a clock behind the sync.
export function offlineNow(synced, nowMs = Date.now(), { maxAgeMs = MAX_ROOTS_AGE_MS, minEpochMs = MIN_EPOCH_MS } = {}) {
  const epoch = Number(synced?.epoch);
  const at = Number(synced?.at);
  if (!Array.isArray(synced?.roots) || !synced.roots.length || !Number.isSafeInteger(epoch) || epoch < 0 || !Number.isFinite(at)) {
    return { stale: 'This wallet has not synced. Sync first.' };
  }
  const age = nowMs - at;
  if (age < 0) return { stale: 'This device\'s clock is behind its last sync. Check the clock, then sync first.' };
  if (age > maxAgeMs) return { stale: `Last synced ${Math.round(age / 60_000)} min ago; a payment is checked against a sync from the last ${Math.round(maxAgeMs / 60_000)} min. Sync first.` };
  return { now: BigInt(epoch) + BigInt(Math.ceil((age + 1000) / minEpochMs)) };
}

/// About when epoch `e` falls, on this device's clock, from the last sync at
/// the nominal rate (it may come sooner). A Date, or null.
export function epochTime(synced, e, epochMs = EPOCH_MS) {
  const epoch = Number(synced?.epoch);
  const at = Number(synced?.at);
  if (!Number.isFinite(epoch) || !Number.isFinite(at)) return null;
  return new Date(at + (Number(e) - epoch) * epochMs);
}

// --- Paying -------------------------------------------------------------------

/// What a recipient shows to be paid: the note they want, the nullifier
/// they will spend it under, and where to seal it. The nonce is fresh.
export function paymentRequest({ chain, witness, asset, amount, identity, viewing }) {
  const owner = identity.accountHex;
  const nonce = hex(crypto.getRandomValues(new Uint8Array(32)));
  const note = { asset, amount: big(amount).toString(), owner, nonce };
  const nullifier = hex(nullifierOf(identity.nullifier, h32(commitOf(note))));
  return { v: 1, chain, witness, note, nullifier, viewing: hex(viewing) };
}

/// Seal `note` to a viewing key, as a body output.
function sealed(note, viewing, nullifier) {
  const enc = sealNote(h32(viewing), crypto.getRandomValues(new Uint8Array(32)), noteOf(note));
  return { note, epk: hex(enc.epk), ciphertext: hex(enc.ciphertext), nullifier };
}

/// The payer's half, offline: spend locked notes (`coins`, each `{note,
/// lock, proof?, hops?}`) into the request and change back, locked again.
export function buildBody({ identity, ownViewing, coins, request }) {
  const want = big(request.note.amount);
  const picked = [];
  let have = 0n;
  for (const c of coins) {
    if (c.lock.witness !== request.witness || c.note.asset !== request.note.asset) continue;
    picked.push(c); have += big(c.note.amount);
    if (have >= want) break;
  }
  if (have < want) throw new Error('Not enough locked to this witness');
  const outputs = [sealed(request.note, request.viewing, request.nullifier)];
  if (have > want) {
    const change = { asset: request.note.asset, amount: (have - want).toString(), owner: identity.accountHex, nonce: hex(crypto.getRandomValues(new Uint8Array(32))) };
    outputs.push(sealed(change, hex(ownViewing), hex(nullifierOf(identity.nullifier, h32(commitOf(change))))));
  }
  const body = { spender: identity.accountHex, witness: request.witness, inputs: picked.map((c) => [commitOf(c.note), c.lock.nullifier]), outputs };
  return { body, picked };
}

/// `witness::CosignRequest::encode`.
export function cosignRequestBytes({ chain, proofs, hops, body, key, signature }) {
  const parts = [te.encode('ZYNWIT1\u0002'), u32be(chain), u32be(proofs.length)];
  for (const { proof: p, note } of proofs) {
    parts.push(u64be(p.epoch), h32(p.root), u32be(p.sections.length), ...p.sections.map((s) => h32(s)));
    parts.push(h32(p.commitment), h32(p.lock.owner), h32(p.lock.witness), u64be(p.lock.expires_at_epoch), h32(p.lock.nullifier));
    parts.push(u32be(p.lock_path.length), ...p.lock_path.map((s) => concatBytes(h32(s.sibling), u8(s.right ? 1 : 0))));
    parts.push(h32(p.lock.witness), h32(p.bond.operator), u8(p.bond.threshold), u32be(p.bond.keys.length), ...p.bond.keys.map((k) => h32(k)), h32(p.bond.asset), i128Bytes(big(p.bond.remaining)), u64be(p.bond.until_epoch));
    parts.push(u32be(p.bond_path.length), ...p.bond_path.map((s) => concatBytes(h32(s.sibling), u8(s.right ? 1 : 0))));
    parts.push(h32(p.locks_root), h32(p.retired_root), h32(p.claimed_root), noteBytes(note));
  }
  parts.push(u32be(hops.length));
  for (const h of hops) {
    const f = parseFrame(h.frame);
    if (!f) throw new Error('A hop carries no frame');
    parts.push(bodyBytes(h.body), certBytes(h.cert), u64be(f.validUntil), f.key, f.signature);
  }
  parts.push(bodyBytes(body), key, signature);
  return concatBytes(...parts);
}

/// Sign a request for the witness. The witness records the nullifiers only
/// for a request it can check: this one names the proofs and the hops.
export async function signedRequest({ chain, identity, proofs, hops, body }) {
  const digest = bodyDigest(chain, body);
  const signature = await ed.signAsync(requestMessage(chain, body.witness, digest), identity.secretKey);
  return cosignRequestBytes({ chain, proofs, hops, body, key: identity.publicKey, signature });
}

/// `zynzapd::witness::Response`.
export function decodeResponse(b) {
  const magic = te.encode('ZYNWIT1\u0001');
  if (!(b instanceof Uint8Array) || b.length < 9 || !eq(b.subarray(0, 8), magic)) return null;
  const r = b.subarray(8);
  if (r[0] === 0 && r.length === 66) return { signed: { index: r[1], signature: hex(r.subarray(2, 66)) } };
  if (r[0] === 1 && r.length === 33) return { conflict: hex(r.subarray(1)) };
  if (r[0] === 2 && r.length >= 5) {
    const n = new DataView(r.buffer, r.byteOffset).getUint32(1, false);
    if (r.length === 5 + n) return { refused: new TextDecoder().decode(r.subarray(5)) };
  }
  return null;
}

/// Ask witness peers (local addresses, a shop's phones) for a quorum.
export async function askWitnesses(urls, requestBytes, threshold, { fetchImpl = fetch } = {}) {
  const cert = [];
  const why = [];
  for (const url of urls) {
    let r = null;
    try {
      // The request carries each note's opening: never over plain http to
      // another machine (WAL-12).
      checkedUrl(url, 'A witness address');
      const res = await fetchImpl(`${url.replace(/\/$/, '')}/cosign`, { method: 'POST', headers: { 'content-type': 'application/octet-stream' }, body: requestBytes, signal: AbortSignal.timeout(5000) });
      r = decodeResponse(new Uint8Array(await res.arrayBuffer()));
    } catch (e) { why.push(`${url}: ${e.message}`); continue; }
    if (r?.conflict) throw new Error('The witness already countersigned this note for another payment');
    if (r?.signed && !cert.some((c) => c.index === r.signed.index)) cert.push(r.signed);
    else if (r?.refused) why.push(r.refused);
    if (cert.length >= threshold) break;
  }
  if (cert.length < threshold) throw new Error(`Only ${cert.length} of ${threshold} witness signatures: ${why.join('; ') || 'no answer'}`);
  return cert.sort((a, b) => a.index - b.index);
}

/// Sign the full intent once the certificate is in: a normal frame.
export async function signPayment({ chain, identity, body, cert, validUntil }) {
  const intent = witnessedSpendIntent(body, cert);
  const payload = signingPayload(chain, validUntil, intent);
  const signature = await ed.signAsync(payload, identity.secretKey);
  return hex(concatBytes(te.encode('ZYNAUTH1'), u8(1), u32be(chain), vmId(), u64be(validUntil), u8(1), u8(1), identity.publicKey, signature, u32be(intent.length), intent));
}

/// A pasted payment request, checked before anything is built from it
/// (WAL-3): this chain, the witness set here, ZEC, an amount above zero and
/// well-formed ids. Returns it, or throws a plain sentence.
export function checkRequest(req, { chain, zecAsset, witness }) {
  const h = (x) => typeof x === 'string' && /^[0-9a-f]{64}$/.test(x);
  if (!req || typeof req !== 'object' || req.v !== 1) throw new Error('That is not a payment request.');
  if (req.chain !== chain) throw new Error('That request is for another chain.');
  if (req.witness !== witness) throw new Error('That request names another witness.');
  const n = req.note;
  if (!n || typeof n !== 'object' || ![n.asset, n.owner, n.nonce, req.nullifier, req.viewing].every(h)) throw new Error('That request is malformed.');
  if (n.asset !== zecAsset) throw new Error('That request asks for an asset other than ZEC.');
  if (typeof n.amount !== 'string' || !/^[1-9]\d{0,37}$/.test(n.amount)) throw new Error('That request\'s amount is not above zero.');
  if (/^0+$/.test(n.nonce)) throw new Error('That request is malformed.');
  return req;
}

/// The S13 card for an offline payment: every field of the witnessed spend
/// it will sign (`typedIntent`, the countersignatures still to come), and the
/// facts a holder decides on, in full.
export function payCard({ identity, body, validUntil, labels = {}, wadText = String, synced }) {
  const bytes = witnessedSpendIntent(body, []);
  const shown = describe(typedIntent(bytes), { me: identity.accountHex, ...labels, validUntilEpoch: validUntil });
  const [to, change] = body.outputs;
  const when = epochTime(synced, validUntil);
  return {
    title: 'Pay offline',
    facts: [
      ['Amount', `${wadText(BigInt(to.note.amount))} ZEC`],
      ['To Zyn account', to.note.owner],
      ['Witness', body.witness],
      ['Change back to you', change ? `${wadText(BigInt(change.note.amount))} ZEC, locked to the same witness` : 'none'],
      ['Valid until', `epoch ${validUntil}${when ? ` (about ${when.toLocaleString()})` : ''}`],
    ],
    rows: shown.rows,
    note: 'Once the witness countersigns, this payment cannot be taken back. It is final once anyone syncs it before it expires.',
    body: bodyBytes(body),
  };
}

/// Pay a request offline (WAL-3, WAL-11): build the body, show the holder
/// `payCard` through `review`, and only if it answers true sign the request,
/// gather the witness quorum and sign the final frame, over exactly the body
/// shown. Returns `{ frame, pkg, body, picked, validUntil }`.
export async function payOffline({ chain, identity, ownViewing, coins, request, witnessUrls, review, labels, wadText, synced, fetchImpl }) {
  const { body, picked } = buildBody({ identity, ownViewing, coins, request });
  const validUntil = BigInt(Math.min(...picked.map((c) => Number(c.lock.expires_at_epoch))));
  const card = payCard({ identity, body, validUntil, labels, wadText, synced });
  if ((await review(card)) !== true) throw new Error('Not paid. Nothing was signed.');
  if (hex(bodyBytes(body)) !== hex(card.body)) throw new Error('The payment changed after you reviewed it. Nothing was signed.');
  const proofs = [];
  const hops = [];
  for (const c of picked) {
    if (c.proof) proofs.push({ proof: c.proof, note: c.note });
    for (const p of c.origin?.proofs || []) if (!proofs.some((x) => x.proof.commitment === p.proof.commitment)) proofs.push(p);
    for (const h of c.origin?.hops || []) if (!hops.some((x) => x.frame === h.frame)) hops.push(h);
  }
  const threshold = (proofs[0]?.proof?.bond?.threshold) || 1;
  const signed = await signedRequest({ chain, identity, proofs, hops, body });
  const cert = await askWitnesses(witnessUrls, signed, threshold, fetchImpl ? { fetchImpl } : {});
  const frame = await signPayment({ chain, identity, body, cert, validUntil });
  if (hex(parseFrame(frame).intent) !== hex(witnessedSpendIntent(body, cert))) throw new Error('The signed payment is not the one reviewed.');
  return { frame, pkg: { proofs, hops: [...hops, { body, cert, frame }] }, body, picked, validUntil };
}

/// Which notes to lock for `want` (WAL-7): exactly `want` when some notes add
/// up to it (fewest notes first), else the smallest total above it. Returns
/// `{ picked, sum, exact }`, or null when the notes do not reach `want`.
export function lockPlan(held, want, { maxNotes = 16, budget = 20_000 } = {}) {
  want = big(want);
  if (want <= 0n) return null;
  const notes = [...held].filter((h) => big(h.amount) > 0n).sort((a, b) => (big(b.amount) > big(a.amount) ? 1 : big(b.amount) < big(a.amount) ? -1 : 0));
  const total = notes.reduce((t, h) => t + big(h.amount), 0n);
  if (total < want) return null;
  const single = notes.filter((h) => big(h.amount) === want);
  if (single.length) return { picked: [single[0]], sum: want, exact: true };
  // A bounded search for an exact sum, fewest notes first.
  let steps = 0;
  let found = null;
  const search = (from, left, chosen, size) => {
    if (found || ++steps > budget) return;
    if (left === 0n) { found = [...chosen]; return; }
    if (chosen.length >= size) return;
    for (let i = from; i < notes.length && !found; i++) {
      const a = big(notes[i].amount);
      if (a > left) continue;
      chosen.push(notes[i]); search(i + 1, left - a, chosen, size); chosen.pop();
    }
  };
  for (let size = 2; size <= Math.min(maxNotes, notes.length) && !found && steps <= budget; size++) search(0, want, [], size);
  if (found) return { picked: found, sum: want, exact: true };
  // No exact sum: the smallest single note above, else the largest first.
  const above = notes.filter((h) => big(h.amount) > want);
  if (above.length) { const h = above[above.length - 1]; return { picked: [h], sum: big(h.amount), exact: false }; }
  const picked = [];
  let sum = 0n;
  for (const h of notes) { if (sum >= want || picked.length >= maxNotes) break; picked.push(h); sum += big(h.amount); }
  return sum >= want ? { picked, sum, exact: false } : null;
}

// --- What is locked, for every page of this wallet (WAL-10) ---------------------

/// Where this wallet's offline state lives: one key per chain and account,
/// read by the wallet page, Connect and the native browser alike (one origin).
export const offlineKey = (chain, account) => `nap.offline.${chain}.${account}`;

/// The commitments locked to a witness, from that store: never inputs to an
/// ordinary spend (the chain refuses them: "that note is locked to a witness").
export function lockedCommitmentsOf(storage, chain, account) {
  try {
    const s = JSON.parse(storage?.getItem(offlineKey(chain, account)) || '{}');
    return new Set((Array.isArray(s.coins) ? s.coins : []).map((c) => c?.commitment).filter((c) => typeof c === 'string'));
  } catch {
    return new Set();
  }
}

// --- The queue -----------------------------------------------------------------

/// Payments signed or received offline, waiting for a connection. Kept in
/// `storage` (localStorage in the app) so they survive a reload.
export function offlineQueue(storage, key) {
  const read = () => { try { return JSON.parse(storage.getItem(key) || '[]'); } catch { return []; } };
  const write = (v) => { try { storage.setItem(key, JSON.stringify(v)); } catch { /* full or private: kept for this tab */ } };
  return {
    list: read,
    add(entry) {
      const all = read();
      if (all.some((e) => e.frame === entry.frame)) return all;
      all.push({ at: Date.now(), state: 'queued', ...entry });
      write(all);
      return all;
    },
    set(frame, patch) { write(read().map((e) => (e.frame === frame ? { ...e, ...patch } : e))); },
    remove(frame) { write(read().filter((e) => e.frame !== frame)); },
  };
}

/// No answer from the chain: no connection, a gateway error, an unreadable
/// reply. The payment stays queued and is sent again on the next sync.
export class OfflineError extends Error {}
/// The chain answered and said no. `reason` is its words.
export class RefusedError extends Error {
  constructor(reason) { super(reason); this.reason = reason; }
}

/// Send one signed frame through the holders' door, telling "no answer"
/// (`OfflineError`) apart from "refused" (`RefusedError`). Resolves to the
/// node's result (`{ receipts_json, receipts }`).
export async function submitQueued(rpcUrl, frame, { post = rpcPost } = {}) {
  let response;
  try {
    response = await post(rpcUrl, { jsonrpc: '2.0', id: 1, method: 'zyn_submitSigned', frame: hex(frame) });
  } catch (e) {
    throw new OfflineError(e?.message || 'No connection');
  }
  if (!response?.ok) throw new OfflineError(`The chain answered HTTP ${response?.status}`);
  let body;
  try { body = await response.json(); } catch { throw new OfflineError('The chain sent an answer that is not JSON'); }
  if (body?.error) throw new RefusedError(String(body.error.message || 'refused'));
  if (!body || typeof body.result !== 'object' || body.result === null) throw new OfflineError('The chain sent no result');
  return body.result;
}

/// The node answered "already applied": it has taken this exact frame before
/// and keeps no receipt to read back, so whether it applied is not known here.
const REPLAYED = /^already applied/;
/// A door that will take it later: rate limits, a paused lending clock.
const BUSY = /try again/;
const isOffline = (err) => !(err instanceof RefusedError) && err?.refused !== true;
const reasonOf = (err) => String(err?.reason ?? err?.message ?? '');

/// The receipt items in a node's answer: `receipts_json` (version 1), else
/// the older Debug text, read for the two receipts a witnessed spend gives.
/// Null when neither can be read.
export function receiptItems(result) {
  const j = result?.receipts_json;
  if (j !== undefined) return j?.version === 1 && Array.isArray(j.items) ? j.items : null;
  const text = typeof result?.receipts === 'string' ? result.receipts : null;
  if (text === null) return null;
  const items = [];
  for (const m of text.matchAll(/Refused\("((?:[^"\\]|\\.)*)"\)/g)) items.push({ type: 'Refused', reason: m[1] });
  const list = (s) => [...s.matchAll(/\[([\d, ]+)\]/g)].map((g) => g[1].split(',').map((x) => Number(x.trim())))
    .filter((b) => b.length === 32 && b.every((x) => Number.isInteger(x) && x >= 0 && x < 256)).map((b) => hex(Uint8Array.from(b)));
  for (const m of text.matchAll(/WitnessSpent \{ spent: (\[(?:\[[\d, ]*\](?:, )?)*\]), created: (\[(?:\[[\d, ]*\](?:, )?)*\]) \}/g)) {
    items.push({ type: 'WitnessSpent', spent: list(m[1]), created: list(m[2]) });
  }
  return items;
}

/// What this frame's witnessed spend retires and creates, read from the
/// frame itself: the receipt that settles it must name exactly these.
export function frameEffects(frame) {
  const f = parseFrame(frame);
  if (!f) return null;
  try {
    const { name, fields } = decodeIntent(f.intent);
    if (name !== 'WitnessedSpend') return null;
    return {
      spent: fields.body.inputs.map((i) => i.nullifier),
      created: fields.body.outputs.map((o) => commitOf(o.output.note)),
    };
  } catch { return null; }
}

/// The chain's verdict on `frame` from its answer: refused (with why), synced
/// only when a WitnessSpent receipt names exactly this frame's nullifiers and
/// notes, else unconfirmed.
export function verdict(frame, result) {
  const items = receiptItems(result);
  if (!items) return { state: 'unconfirmed', why: 'the chain\'s answer carries no receipt Nap can read' };
  const refused = items.find((x) => x?.type === 'Refused');
  if (refused) return { state: 'refused', why: String(refused.reason ?? '') };
  const want = frameEffects(frame);
  const same = (a, b) => Array.isArray(a) && a.length === b.length && a.every((x, i) => x === b[i]);
  if (want && items.some((x) => x?.type === 'WitnessSpent' && same(x.spent, want.spent) && same(x.created, want.created))) return { state: 'synced' };
  return { state: 'unconfirmed', why: 'the receipt does not name this payment' };
}

/// Submit every queued payment, in the order it was queued: a hop that
/// spends a note an earlier hop made must follow it.
/// - No answer stops the sync; everything stays queued for the next one.
/// - A refusal is kept with the chain's reason and stops blocking: the next
///   payment is sent. A payment built on a refused one is refused with it.
/// - A busy door ("try again") leaves that one queued and goes on.
/// - "Synced" needs the chain's receipt for that exact frame. "Already
///   applied" has none, so it reads unconfirmed, never synced (WAL-2, WAL-4).
export async function syncQueue(queue, rpcUrl, { submit = submitQueued } = {}) {
  const done = [];
  const refusedFrames = new Set(queue.list().filter((e) => e.state === 'refused').map((e) => e.frame));
  const mark = (e, patch) => {
    queue.set(e.frame, patch);
    if (patch.state === 'refused') refusedFrames.add(e.frame);
    done.push({ frame: e.frame, ...patch });
  };
  const frameBytes = (f) => { try { return parseFrame(f) ? unhexStrict(f) : null; } catch { return null; } };
  for (const e of queue.list()) {
    if (e.state !== 'queued') continue;
    const main = frameBytes(e.frame);
    const before = (e.before || []).map(frameBytes);
    if (!main || before.some((b) => !b)) { mark(e, { state: 'refused', why: 'this is not a signed payment Nap can send' }); continue; }
    const dead = (e.before || []).find((f) => refusedFrames.has(f));
    if (dead) { mark(e, { state: 'refused', why: 'a payment it builds on was refused' }); continue; }
    try {
      // The hops this payment builds on go first. Each is someone's own
      // queued payment too, so one that already landed is no error here;
      // this payment's own receipt shows whether they did.
      let blocked = null;
      for (const f of before) {
        try {
          const v = verdict(hex(f), await submit(rpcUrl, f));
          if (v.state === 'refused') { blocked = { state: 'refused', why: `a payment it builds on was refused: ${v.why}` }; break; }
        } catch (err) {
          if (isOffline(err)) throw err;
          const why = reasonOf(err);
          if (REPLAYED.test(why)) continue;
          blocked = BUSY.test(why) ? { state: 'queued', why } : { state: 'refused', why: `a payment it builds on was refused: ${why}` };
          break;
        }
      }
      if (blocked) { mark(e, blocked); continue; }
      let result;
      try {
        result = await submit(rpcUrl, main);
      } catch (err) {
        if (isOffline(err)) throw err;
        const why = reasonOf(err);
        if (REPLAYED.test(why)) mark(e, { state: 'unconfirmed', why: 'the chain had already taken this payment and keeps no receipt to read back' });
        else if (BUSY.test(why)) mark(e, { state: 'queued', why });
        else mark(e, { state: 'refused', why });
        continue;
      }
      const v = verdict(e.frame, result);
      mark(e, v.state === 'synced' ? { state: 'synced', syncedAt: Date.now() } : v);
    } catch (err) {
      // No answer: this stays queued, and so does everything after it.
      done.push({ frame: e.frame, state: 'queued', why: err.message, offline: true });
      break;
    }
  }
  return done;
}

/// Bring the locked notes in line with what the queue learned (WAL-7). A
/// payment this wallet sent that the chain refused spent nothing: its notes
/// come back, and the change it would have made goes. A received payment the
/// chain refused made nothing: its note goes. Returns the new coin list and
/// the entries it settled (to mark, so it happens once).
export function settleCoins(coins, entries) {
  let out = [...(coins || [])];
  const settled = [];
  for (const e of entries || []) {
    if (e.state !== 'refused' || e.settled) continue;
    if (e.role === 'sent') {
      if (e.change) out = out.filter((c) => c.commitment !== e.change);
      for (const c of e.restore || []) if (!out.some((x) => x.commitment === c.commitment)) out.push(c);
    } else if (e.role === 'received' && e.commitment) {
      out = out.filter((c) => c.commitment !== e.commitment);
    }
    settled.push(e.frame);
  }
  return { coins: out, settled };
}

/// The snapshot roots to check payments against, synced while online.
export async function syncRoots(rpcUrl, storage, key) {
  const r = await objectCall(rpcUrl, 'zyn_witnessRoots');
  const kept = { epoch: r.epoch, active: r.active, roots: (r.roots || []).map((x) => x.root), at: Date.now() };
  try { storage.setItem(key, JSON.stringify(kept)); } catch { /* this tab only */ }
  return kept;
}

/// The lock proof for one of this wallet's notes, asked with its opening.
export async function fetchLockProof(rpcUrl, note) {
  return objectCall(rpcUrl, 'zyn_witnessProof', { asset: note.asset, amount: String(note.amount), owner: note.owner, nonce: note.nonce });
}

/// A received payment's note, opened with this wallet's viewing secret, so
/// the recipient sees the amount with their own key, not the payer's word.
export function openReceived(output, viewingSecret) {
  const n = openNote(viewingSecret, h32(output.epk), unhexStrict(output.ciphertext));
  if (!n) return null;
  return { asset: hex(n.asset), amount: n.amount.toString(), nonce: hex(n.nonce) };
}
