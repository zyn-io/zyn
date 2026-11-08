// What a holder signs, and how a signature is handed to the node.
// Pinned to `zyn-vm/src/auth.rs` (S12) and `zyn-vm/src/verify.rs`.

import { ed25519 } from '@noble/curves/ed25519.js';
import { concat, u32be, u64be, u8, utf8, ZynInputError } from './bytes.ts';
import { accountOf, vmId } from './ids.ts';
import { encodeOp, decodeOp, authorities, type Op } from './ops.ts';

const AUTH_DOMAIN = utf8('zyn.auth.v1');
const FRAME_MAGIC = utf8('ZYNAUTH1');
const FRAME_SIGNED = 1;
const SCHEME_ED25519 = 1;

/// The envelope around an intent: where and until when it is valid.
export interface Envelope {
  chain: number;
  /// Last epoch in which the intent may be applied, inclusive. `2^64-1` means
  /// never expires, which should be rare and deliberate.
  validUntilEpoch: bigint | number;
}

/// The exact bytes a holder signs: `zyn_vm::auth::signing_payload::<ObjectVm>`.
/// Every field is length-prefixed in the Rust encoder, so no regrouping of the
/// same bytes yields the same payload.
export function signingPayload(envelope: Envelope, intent: Uint8Array | Op): Uint8Array {
  const bytes = intent instanceof Uint8Array ? intent : encodeOp(intent);
  return concat(
    AUTH_DOMAIN, u8(SCHEME_ED25519), u32be(envelope.chain), vmId(), u64be(envelope.validUntilEpoch),
    u32be(bytes.length), bytes,
  );
}

/// Signs a payload. The one place a key is touched.
///
/// The SDK never hand-rolls crypto the Rust side does differently: the only
/// scheme implemented is Ed25519 over `signingPayload` (scheme tag 1), which
/// is what `zyn_submitSigned` verifies. EIP-712 (MetaMask) and Solana
/// `signMessage` accounts exist in the VM (S13) and are not implemented here.
export interface Signer {
  /// 32-byte Ed25519 public key.
  publicKey(): Uint8Array | Promise<Uint8Array>;
  sign(payload: Uint8Array): Uint8Array | Promise<Uint8Array>;
}

/// A signer over a raw 32-byte secret key. For tests, scripts and servers
/// that own their key. A browser app should not hold a user's key; it should
/// ask Nap (see `NapConnect`).
export class RawKeySigner implements Signer {
  readonly #secret: Uint8Array;
  readonly #pub: Uint8Array;
  constructor(secret: Uint8Array) {
    if (!(secret instanceof Uint8Array) || secret.length !== 32) throw new ZynInputError('a secret key is 32 bytes');
    this.#secret = Uint8Array.from(secret);
    this.#pub = ed25519.getPublicKey(this.#secret);
  }
  publicKey() { return this.#pub; }
  sign(payload: Uint8Array) { return ed25519.sign(payload, this.#secret); }
  /// The account this key controls.
  get account(): Uint8Array { return accountOf(this.#pub); }
}

export async function accountOfSigner(s: Signer): Promise<Uint8Array> {
  return accountOf(await s.publicKey());
}

/// A frame as `zyn_submitSigned` takes it: magic, envelope, one Ed25519
/// credential, the intent. Ed25519 is deterministic, so the same key and
/// intent give the same frame.
export async function signFrame(signer: Signer, envelope: Envelope, intent: Op): Promise<Uint8Array> {
  return signFrameBytes(signer, envelope, encodeOp(intent));
}

/// `signFrame` over an intent already encoded: these exact bytes are signed
/// and sent, so what a holder reviewed (`typedIntent(bytes)`) is what is
/// signed (WAL-11). The bytes must be a canonical encoding (`decodeOp`).
export async function signFrameBytes(signer: Signer, envelope: Envelope, intentBytes: Uint8Array): Promise<Uint8Array> {
  const bytes = Uint8Array.from(intentBytes);
  const intent = decodeOp(bytes);
  const pub = await signer.publicKey();
  if (pub.length !== 32) throw new ZynInputError('signer returned a public key that is not 32 bytes');
  const account = accountOf(pub);
  const need = authorities(intent);
  if (!need.every((a) => a.length === account.length && a.every((x, i) => x === account[i]))) {
    // The node would refuse this (S14: signing is not entitlement). Say so now.
    throw new ZynInputError('this intent acts for a different account than the signer controls');
  }
  const sig = await signer.sign(signingPayload(envelope, bytes));
  if (sig.length !== 64) throw new ZynInputError('signer returned a signature that is not 64 bytes');
  return concat(
    FRAME_MAGIC, u8(FRAME_SIGNED), u32be(envelope.chain), vmId(), u64be(envelope.validUntilEpoch),
    u8(1), u8(SCHEME_ED25519), pub, sig, u32be(bytes.length), bytes,
  );
}

