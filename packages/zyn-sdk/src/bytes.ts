// Byte helpers. Everything on the wire is big-endian.

const te = new TextEncoder();
export const utf8 = (s: string): Uint8Array => te.encode(s);

export type Bytes32Like = Uint8Array | string;

export function hex(b: Uint8Array): string {
  let s = '';
  for (const x of b) s += x.toString(16).padStart(2, '0');
  return s;
}

/// Strict hex: an even number of hex digits and nothing else. Throws
/// otherwise, so a mistyped id is an error rather than a silently shorter one.
export function unhex(s: string): Uint8Array {
  if (typeof s !== 'string' || s.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(s)) {
    throw new ZynInputError(`not hex: ${String(s).slice(0, 40)}`);
  }
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(s.slice(2 * i, 2 * i + 2), 16);
  return out;
}

/// A 32-byte value from hex or bytes.
export function h32(v: Bytes32Like, what = 'value'): Uint8Array {
  const b = typeof v === 'string' ? unhex(v) : v;
  if (!(b instanceof Uint8Array) || b.length !== 32) throw new ZynInputError(`${what} must be 32 bytes`);
  return b;
}

export function concat(...parts: Uint8Array[]): Uint8Array {
  let n = 0;
  for (const p of parts) n += p.length;
  const out = new Uint8Array(n);
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

export function u8(n: number): Uint8Array {
  if (!Number.isInteger(n) || n < 0 || n > 0xff) throw new ZynInputError(`u8 out of range: ${n}`);
  return Uint8Array.of(n);
}
export function u16be(n: number): Uint8Array {
  if (!Number.isInteger(n) || n < 0 || n > 0xffff) throw new ZynInputError(`u16 out of range: ${n}`);
  const b = new Uint8Array(2);
  new DataView(b.buffer).setUint16(0, n, false);
  return b;
}
function whole(n: unknown, what: string): bigint {
  if (typeof n === 'bigint') return n;
  if (typeof n === 'number' && Number.isSafeInteger(n)) return BigInt(n);
  throw new ZynInputError(`${what} must be a whole number`);
}

export function u32be(n: number | bigint): Uint8Array {
  const v = whole(n, 'u32');
  if (v < 0n || v > 0xffff_ffffn) throw new ZynInputError(`u32 out of range: ${n}`);
  const b = new Uint8Array(4);
  new DataView(b.buffer).setUint32(0, Number(v), false);
  return b;
}
export function u64be(n: number | bigint): Uint8Array {
  const v = whole(n, 'u64');
  if (v < 0n || v > 0xffff_ffff_ffff_ffffn) throw new ZynInputError(`u64 out of range: ${n}`);
  const b = new Uint8Array(8);
  new DataView(b.buffer).setBigUint64(0, v, false);
  return b;
}

/// Two's complement i128, refusing what does not fit: wrapping silently would
/// sign a different number from the one shown.
export function i128be(v: bigint): Uint8Array {
  if (typeof v !== 'bigint' || v >= 1n << 127n || v < -(1n << 127n)) {
    throw new ZynInputError('an amount is outside what the ledger can hold');
  }
  let u = v < 0n ? (1n << 128n) + v : v;
  const out = new Uint8Array(16);
  for (let i = 15; i >= 0; i--) {
    out[i] = Number(u & 0xffn);
    u >>= 8n;
  }
  return out;
}

export function readI128(b: Uint8Array): bigint {
  let v = 0n;
  for (const byte of b) v = (v << 8n) | BigInt(byte);
  return v >= 1n << 127n ? v - (1n << 128n) : v;
}

export const WAD = 10n ** 18n;

/// "1.5" -> 1_500_000_000_000_000_000n. At most 18 decimals; negative allowed.
export function parseAmount(s: string): bigint {
  const m = /^(-?)(\d+)(?:\.(\d{1,18}))?$/.exec(String(s).trim());
  if (!m) throw new ZynInputError(`not an amount: ${String(s).slice(0, 40)}`);
  const v = BigInt(m[2]) * WAD + BigInt((m[3] ?? '').padEnd(18, '0') || '0');
  return m[1] ? -v : v;
}

/// Inverse of parseAmount, trailing zeros trimmed.
export function formatAmount(v: bigint): string {
  const neg = v < 0n;
  const a = neg ? -v : v;
  const frac = (a % WAD).toString().padStart(18, '0').replace(/0+$/, '');
  return `${neg ? '-' : ''}${a / WAD}${frac ? '.' + frac : ''}`;
}

/// What the SDK throws for input it will not encode.
export class ZynInputError extends Error {
  override name = 'ZynInputError';
}
