// Ed25519 exactly as the chain checks it (WAL-1).
//
// The chain verifies holder frames, witness countersignatures and witness
// requests with ed25519-dalek's `verify_strict` (zyn-vm/src/verify.rs,
// objectvm/src/witness.rs). noble's `verify` defaults to ZIP-215: a
// cofactored equation that also takes non-canonical encodings. A payment
// that passes it can still be refused by the chain, so a recipient would be
// told "received" for money that never arrives. Even noble's
// `{ zip215: false }` stays cofactored.
//
// This is `verify_strict`, step for step:
// - s must be reduced (below L);
// - the key and R decode as dalek decodes them (y taken mod p, and x = 0
//   with the sign bit set allowed), so the same bytes fail in the same places;
// - neither the key nor R may be of small order;
// - the check is cofactorless: [s]B - [k]A, compressed, must be R's own
//   bytes, so a non-canonical or torsioned R never matches.
// With k = SHA-512(R ‖ A ‖ M) over the bytes as given.
//
// Held to the chain's verdicts by tests/ed25519-strict-vectors.json.

import { Point } from '@noble/ed25519';
import { sha512 } from '@noble/hashes/sha2.js';

const L = 2n ** 252n + 27742317777372353535851937790883648493n;
const le = (b) => { let x = 0n; for (let i = b.length - 1; i >= 0; i--) x = (x << 8n) | BigInt(b[i]); return x; };
const cat = (...ps) => { const o = new Uint8Array(ps.reduce((n, p) => n + p.length, 0)); let at = 0; for (const p of ps) { o.set(p, at); at += p.length; } return o; };
const isBytes = (v, n) => v instanceof Uint8Array && (n === undefined || v.length === n);

/// Whether the chain would accept `signature` over `message` by `publicKey`.
/// Never throws: anything malformed is false.
export function verifyStrict(signature, message, publicKey) {
  try {
    if (!isBytes(signature, 64) || !isBytes(publicKey, 32) || !isBytes(message)) return false;
    const rb = signature.slice(0, 32);
    const s = le(signature.subarray(32, 64));
    if (s >= L) return false;
    const A = Point.fromBytes(publicKey, true);
    const R = Point.fromBytes(rb, true);
    if (A.isSmallOrder() || R.isSmallOrder()) return false;
    const k = le(sha512(cat(rb, publicKey, message))) % L;
    const expected = Point.BASE.multiplyUnsafe(s).subtract(A.multiplyUnsafe(k)).toBytes();
    return expected.every((x, i) => x === rb[i]);
  } catch {
    return false;
  }
}

/// The same, for a caller that awaits (the check is synchronous).
export const verifyStrictAsync = async (signature, message, publicKey) => verifyStrict(signature, message, publicKey);
