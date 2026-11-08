// Holder keys, note sealing and opening, and balances.
//
// An object ledger holds commitments and nullifiers and nothing that says who
// owns what, so a balance is something the holder computes: fetch every
// published note, try to open each with the viewing key, drop the ones whose
// nullifier has appeared. There is no "signed account read" RPC; this is the
// holder's read. Pinned to `zyn-vm/src/{object,note_enc}.rs` and
// `zynzapd/src/object_keys.rs`, and held to the committed fixture.

import { x25519 } from '@noble/curves/ed25519.js';
import { chacha20poly1305 } from '@noble/ciphers/chacha.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { hkdf } from '@noble/hashes/hkdf.js';
import { concat, hex, i128be, readI128, u32be, u64be, unhex, utf8, h32, ZynInputError, type Bytes32Like } from './bytes.ts';
import { leaf } from './ids.ts';
import type { Input, Note, Output, SealedNote } from './ops.ts';

const PLAINTEXT_LEN = 128;
const NOTE_NONCE = utf8('zyn.note.v1\0');

function derive(seed: Uint8Array, salt: string, info: string, account: number): Uint8Array {
  return hkdf(sha256, seed, utf8(salt), concat(utf8(info), u32be(account)), 32);
}

/// The key that opens notes sent to this account. It never spends one.
export const viewingSecret = (seed: Uint8Array, account = 0) => derive(seed, 'nap.zyn.viewing.v1', 'viewing', account);
/// What to register (`Op::Register`) so others can pay this account.
export const viewingKey = (seed: Uint8Array, account = 0) => x25519.getPublicKey(viewingSecret(seed, account));
/// The key that recognises this account's own spends. It never spends.
export const nullifierKey = (seed: Uint8Array, account = 0) => derive(seed, 'nap.zyn.nullifier.v1', 'nullifier', account);

/// `commitment(note)`: what the chain publishes for a note.
export const commitment = (n: Note): Uint8Array =>
  leaf(utf8('zyn.object.v1'), h32(n.asset), i128be(n.amount), h32(n.owner), h32(n.nonce));
/// The nullifier that retires a commitment.
export const nullifierOf = (nkey: Uint8Array, commit: Bytes32Like): Uint8Array =>
  leaf(utf8('zyn.nullifier.v1'), nkey, h32(commit));

const noteKey = (shared: Uint8Array, epk: Uint8Array) => leaf(utf8('zyn.note.kdf.v1'), shared, epk);

/// Seal a note to a registered viewing key. `ephemeralSecret` must be fresh
/// for every note; reusing one links notes.
export function sealNote(toViewingKey: Bytes32Like, ephemeralSecret: Uint8Array, note: Note): { epk: Uint8Array; ciphertext: Uint8Array } {
  const body = concat(h32(note.asset), i128be(note.amount), h32(note.nonce));
  const padded = new Uint8Array(PLAINTEXT_LEN);
  new DataView(padded.buffer).setUint32(0, body.length, false);
  padded.set(body, 4);
  const to = h32(toViewingKey, 'viewing key');
  const shared = x25519.getSharedSecret(ephemeralSecret, to);
  const epk = x25519.getPublicKey(ephemeralSecret);
  return { epk, ciphertext: chacha20poly1305(noteKey(shared, epk), NOTE_NONCE).encrypt(padded) };
}

/// Open one published note, or `null`. Null covers "not ours" and "damaged"
/// alike, as on the Rust side.
export function openNote(secret: Uint8Array, epk: Uint8Array, ciphertext: Uint8Array) {
  let padded: Uint8Array;
  try {
    padded = chacha20poly1305(noteKey(x25519.getSharedSecret(secret, epk), epk), NOTE_NONCE).decrypt(ciphertext);
  } catch { return null; }
  if (padded.length !== PLAINTEXT_LEN) return null;
  const len = new DataView(padded.buffer, padded.byteOffset).getUint32(0, false);
  if (len !== 80) return null;
  const body = padded.subarray(4, 84);
  return { asset: body.slice(0, 32), amount: readI128(body.subarray(32, 48)), nonce: body.slice(48, 80) };
}

export interface Published {
  outputs: { commitment: string; epk: string; ciphertext: string }[];
  nullifiers: string[];
}
export interface Held { commitment: string; asset: string; amount: bigint }

/// What this account holds, from a `zyn_published` feed. A note counts only if
/// it opens AND its recomputed commitment matches the published one (a mirror
/// could pair a ciphertext with somebody else's commitment).
export function scan(published: Published, keys: { viewingSecret: Uint8Array; nullifierKey: Uint8Array; owner: Bytes32Like }) {
  const spent = new Set(published.nullifiers);
  const held: Held[] = [];
  const balances = new Map<string, bigint>();
  for (const o of published.outputs) {
    let epk: Uint8Array, ct: Uint8Array;
    try { epk = unhex(o.epk); ct = unhex(o.ciphertext); } catch { continue; }
    if (epk.length !== 32) continue;
    const note = openNote(keys.viewingSecret, epk, ct);
    if (!note) continue;
    const c = commitment({ ...note, owner: keys.owner });
    if (hex(c) !== o.commitment) continue;
    if (spent.has(hex(nullifierOf(keys.nullifierKey, c)))) continue;
    const asset = hex(note.asset);
    held.push({ commitment: hex(c), asset, amount: note.amount });
    balances.set(asset, (balances.get(asset) ?? 0n) + note.amount);
  }
  return { held, balances };
}

export type Random = (n: number) => Uint8Array;
export const systemRandom: Random = (n) => globalThis.crypto.getRandomValues(new Uint8Array(n));

/// A note to yourself, sealed to your own viewing key. Fresh ephemeral key and
/// nonce every time.
export function selfNote(
  keys: { owner: Bytes32Like; viewingSecret: Uint8Array }, asset: Bytes32Like, amount: bigint, random: Random = systemRandom,
): Output {
  const note: Note = { asset, amount, owner: keys.owner, nonce: random(32) };
  return { note, enc: sealNote(x25519.getPublicKey(keys.viewingSecret), random(32), note) };
}

/// Choose held notes of `asset` covering `amount` (largest first) and the
/// change note for the rest. `taken` collects commitments already used by
/// another input of the same intent.
export function fund(
  keys: { owner: Bytes32Like; viewingSecret: Uint8Array; nullifierKey: Uint8Array },
  held: Held[], asset: Bytes32Like, amount: bigint, opts: { taken?: Set<string>; random?: Random; maxInputs?: number } = {},
): { inputs: Input[]; change: Output[] } {
  if (amount <= 0n) throw new ZynInputError('amount must be positive');
  const taken = opts.taken ?? new Set<string>();
  const a = hex(h32(asset));
  const mine = held.filter((h) => h.asset === a && !taken.has(h.commitment)).sort((p, q) => (q.amount > p.amount ? 1 : q.amount < p.amount ? -1 : 0));
  const picked: Held[] = [];
  let sum = 0n;
  for (const h of mine) {
    if (sum >= amount) break;
    picked.push(h);
    sum += h.amount;
  }
  if (sum < amount) throw new ZynInputError('not enough to cover that');
  if (picked.length > (opts.maxInputs ?? 16)) throw new ZynInputError('that needs too many notes at once; merge some first');
  for (const h of picked) taken.add(h.commitment);
  const inputs = picked.map((h) => ({ commitment: unhex(h.commitment), nullifier: nullifierOf(keys.nullifierKey, h.commitment) }));
  const change = sum > amount ? [selfNote(keys, asset, sum - amount, opts.random)] : [];
  return { inputs, change };
}

/// The `counter`th nonce for this key, derived rather than random so a wallet
/// restored from its secret can walk the counter and find its claims again.
export const deriveNonce = (secretKey: Uint8Array, counter: number | bigint): Uint8Array =>
  sha256(concat(utf8('nap.market.nonce.v1'), secretKey, u64be(counter)));
