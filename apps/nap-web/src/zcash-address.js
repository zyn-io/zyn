// A Zcash withdrawal's destination, read and committed to in the browser.
//
// The chain records only `keccak(kind ‖ receiver ‖ salt)` for a ZEC exit, and
// the custodians pay whoever reveals an address and salt that match it. So
// the commitment the holder signs must be computed here, from the address
// the holder sees: if the node computed it, whoever controls the node's reply
// could hand back a commitment to its own address and be paid the holder's
// withdrawal (NAP-1). This is `zyn_custody::payout::parse_destination` and
// `zynzapd::settle::zcash_commitment` in JavaScript, held to the same bytes by
// `tests/zcash-address.test.mjs` and the Rust side's pinned vectors.

import { blake2b } from '@noble/hashes/blake2.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { keccak_256 } from '@noble/hashes/sha3.js';
import { b58decode } from './solana.js';

const te = new TextEncoder();

// Version bytes before a transparent address's 20-byte hash.
const PREFIX = {
  mainnet: { p2pkh: [0x1c, 0xb8], p2sh: [0x1c, 0xbd] },
  testnet: { p2pkh: [0x1d, 0x25], p2sh: [0x1c, 0xba] },
};
const UA_HRP = { mainnet: 'u', testnet: 'utest' };
const ORCHARD = 0x03;

const same = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);

/// `t1…`/`t3…` (mainnet) or `tm…`/`t2…` (testnet): `{kind: 0|1, bytes}`, or
/// null. Base58check: the checksum is not optional, a typo pays someone else.
function transparent(s, network) {
  let raw;
  try { raw = b58decode(s); } catch { return null; }
  if (raw.length !== 26) return null;
  const body = raw.slice(0, 22);
  if (!same([...sha256(sha256(body)).slice(0, 4)], [...raw.slice(22)])) return null;
  const p = PREFIX[network];
  const head = [...body.slice(0, 2)];
  if (same(head, p.p2pkh)) return { kind: 0, bytes: body.slice(2) };
  if (same(head, p.p2sh)) return { kind: 1, bytes: body.slice(2) };
  return null;
}

// ---- bech32m without the 90-character limit (a unified address is longer) ----
const CHARSET = 'qpzry9x8gf2tvdw0s3jn54khce6mua7l';
const GEN = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
function polymod(values) {
  let chk = 1;
  for (const v of values) {
    const b = chk >>> 25;
    chk = ((chk & 0x1ffffff) << 5) ^ v;
    for (let i = 0; i < 5; i++) if ((b >>> i) & 1) chk ^= GEN[i];
  }
  return chk >>> 0;
}
const hrpExpand = (hrp) => [...hrp].map((c) => c.charCodeAt(0) >> 5).concat([0], [...hrp].map((c) => c.charCodeAt(0) & 31));

function bech32m(s, hrp) {
  if (s !== s.toLowerCase() && s !== s.toUpperCase()) return null;
  const low = s.toLowerCase();
  const pos = low.lastIndexOf('1');
  if (pos < 1 || pos + 7 > low.length || low.slice(0, pos) !== hrp) return null;
  const data = [...low.slice(pos + 1)].map((c) => CHARSET.indexOf(c));
  if (data.includes(-1)) return null;
  if (polymod([...hrpExpand(hrp), ...data]) !== 0x2bc830a3) return null;
  // Five bits to eight, with no padding left over.
  let acc = 0, bits = 0;
  const out = [];
  for (const v of data.slice(0, -6)) {
    acc = ((acc << 5) | v) & 0xfff; bits += 5;
    if (bits >= 8) { bits -= 8; out.push((acc >> bits) & 0xff); }
  }
  if (bits >= 5 || (acc & ((1 << bits) - 1))) return null;
  return Uint8Array.from(out);
}

// ---- F4Jumble⁻¹ (ZIP 316) ----
const pers = (tag, a, b, c) => { const p = new Uint8Array(16); p.set(te.encode(tag)); p[13] = a; p[14] = b; p[15] = c; return p; };
const xor = (a, b) => a.map((x, i) => x ^ b[i]);
const H = (i, u, len) => blake2b(u, { dkLen: len, personalization: pers('UA_F4Jumble_H', i, 0, 0) });
function G(i, u, len) {
  const out = new Uint8Array(Math.ceil(len / 64) * 64);
  for (let j = 0; j * 64 < len; j++) out.set(blake2b(u, { dkLen: 64, personalization: pers('UA_F4Jumble_G', i, j & 0xff, j >> 8) }), j * 64);
  return out.slice(0, len);
}
function unjumble(m) {
  if (m.length < 48 || m.length > 4194368) return null;
  const l = Math.min(64, m.length >> 1);
  const c = m.slice(0, l), d = m.slice(l);
  const y = xor(c, H(1, d, l));
  const x = xor(d, G(1, y, d.length));
  const a = xor(y, H(0, x, l));
  const b = xor(x, G(0, a, x.length));
  const out = new Uint8Array(m.length);
  out.set(a); out.set(b, l);
  return out;
}

function compactSize(buf, at) {
  if (at >= buf.length) return null;
  const first = buf[at];
  if (first < 0xfd) return [first, at + 1];
  const n = first === 0xfd ? 2 : first === 0xfe ? 4 : 8;
  if (at + 1 + n > buf.length || n === 8) return null;
  let v = 0;
  for (let k = n - 1; k >= 0; k--) v = v * 256 + buf[at + 1 + k];
  // Canonical only: the smallest encoding that holds the value.
  if ((n === 2 && v < 0xfd) || (n === 4 && v < 0x10000)) return null;
  return [v, at + 1 + n];
}

/// A unified address's Orchard receiver (43 bytes), or null.
function orchardReceiver(s, network) {
  const hrp = UA_HRP[network];
  const raw = bech32m(s, hrp);
  if (!raw) return null;
  const m = unjumble(raw);
  if (!m) return null;
  // The last 16 bytes are the HRP, zero padded: what ties the bytes to this network.
  const pad = new Uint8Array(16); pad.set(te.encode(hrp));
  if (!same([...m.slice(-16)], [...pad])) return null;
  const items = m.slice(0, -16);
  let at = 0, last = -1, found = null;
  while (at < items.length) {
    const t = compactSize(items, at); if (!t) return null;
    const n = compactSize(items, t[1]); if (!n) return null;
    const [type] = t, [len, start] = n;
    if (start + len > items.length || type <= last) return null; // ascending, no repeats
    if (type === ORCHARD) {
      if (len !== 43) return null;
      found = items.slice(start, start + len);
    }
    last = type; at = start + len;
  }
  return found;
}

/// What a Zcash exit to `address` commits to: `{kind, bytes}` where kind 0 is
/// P2PKH and 1 P2SH (20 bytes), 2 an Orchard/Ironwood receiver (43 bytes) —
/// or null for anything the vault cannot pay on `network` ('mainnet' or
/// 'testnet').
export function zcashDestination(address, network) {
  const s = String(address || '').trim();
  if (!PREFIX[network]) return null;
  const t = transparent(s, network);
  if (t) return t;
  const o = orchardReceiver(s, network);
  return o ? { kind: 2, bytes: o } : null;
}

/// `keccak(kind ‖ receiver ‖ salt)`, the destination a ZEC withdrawal signs.
export function zcashExitCommitment(address, salt, network) {
  const d = zcashDestination(address, network);
  if (!d) throw new Error(`That is not a Zcash address the vault can pay on ${network}`);
  if (!(salt instanceof Uint8Array) || salt.length !== 32) throw new Error('The salt must be 32 bytes');
  const msg = new Uint8Array(1 + d.bytes.length + 32);
  msg[0] = d.kind; msg.set(d.bytes, 1); msg.set(salt, 1 + d.bytes.length);
  return keccak_256(msg);
}
