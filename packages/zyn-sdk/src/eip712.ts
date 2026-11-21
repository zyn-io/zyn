// EIP-712 hashing for objectvm's typed renderings: `zyn-vm/src/eip712.rs`
// and `zyn_vm::auth::typed_data`, reproduced. Held to Rust by
// test/typed.test.ts through `fixtures/typed-vectors.json`.
//
// A rendering is plain data, the same shape the fixture carries:
//   { type: 'Swap', fields: [{ name: 'trader', type: 'bytes32', value: '<hex>' }, ...] }
// A scalar's value is a string (decimal for integers, lowercase hex for
// bytes) or a boolean; a struct's value is its field list; an array's value
// is its items, each `{ type, value }`.

import { keccak_256 } from '@noble/hashes/sha3.js';
import { sha256 } from '@noble/hashes/sha2.js';
import { concat, h32, u32be, unhex, utf8, ZynInputError } from './bytes.ts';
import { vmId } from './ids.ts';

export interface TypedValue {
  type: string;
  value: string | boolean | TypedField[] | TypedValue[];
}
export interface TypedField extends TypedValue { name: string }
export interface TypedStruct { type: string; fields: TypedField[] }

/// Every struct type objectvm's renderings reference, as `encodeType` lists
/// them. An op's own struct is not here: its fields come with it.
export const STRUCT_TYPES: Record<string, [string, string][]> = {
  Amount: [['asset', 'bytes32'], ['amount', 'int256'], ['decimals', 'uint256']],
  Units: [['amount', 'int256'], ['decimals', 'uint256']],
  Input: [['commitment', 'bytes32'], ['nullifier', 'bytes32']],
  Note: [['owner', 'bytes32'], ['value', 'Amount']],
  LockedNote: [['owner', 'bytes32'], ['value', 'Amount'], ['nullifier', 'bytes32']],
  ProofStep: [['sibling', 'bytes32'], ['nodeIsRight', 'bool']],
  Hop: [['venue', 'string'], ['id', 'bytes32'], ['sellA', 'bool']],
  Every: [['unit', 'string'], ['count', 'uint256']],
  Payment: [['to', 'bytes32'], ['value', 'Amount']],
  Price: [['asset', 'bytes32'], ['usd', 'int256'], ['decimals', 'uint256']],
  Cosig: [['index', 'uint256'], ['signature', 'bytes']],
};

const keccak = (...parts: Uint8Array[]) => keccak_256(concat(...parts));
const base = (t: string) => (t.endsWith('[]') ? t.slice(0, -2) : t);
const fragment = (name: string, fields: [string, string][]) => `${name}(${fields.map(([n, t]) => `${t} ${n}`).join(',')})`;

function deps(fields: [string, string][], out: Set<string>) {
  for (const [, t] of fields) {
    const b = base(t);
    if (STRUCT_TYPES[b] && !out.has(b)) {
      out.add(b);
      deps(STRUCT_TYPES[b], out);
    }
  }
}

/// `encodeType`: the struct, then every struct it references, sorted by name.
export function encodeType(s: TypedStruct): string {
  const own: [string, string][] = s.fields.map((f) => [f.name, f.type]);
  const refs = new Set<string>();
  deps(own, refs);
  refs.delete(s.type);
  return fragment(s.type, own) + [...refs].sort().map((r) => fragment(r, STRUCT_TYPES[r])).join('');
}

function word(v: bigint, signed: boolean): Uint8Array {
  const top = 1n << 256n;
  if (signed ? v < -(1n << 255n) || v >= 1n << 255n : v < 0n || v >= top) throw new ZynInputError('integer out of range');
  let u = v < 0n ? top + v : v;
  const out = new Uint8Array(32);
  for (let i = 31; i >= 0; i--) { out[i] = Number(u & 0xffn); u >>= 8n; }
  return out;
}

function encodeValue(type: string, value: TypedValue['value']): Uint8Array {
  if (type.endsWith('[]')) {
    const elem = type.slice(0, -2);
    return keccak(...(value as TypedValue[]).map((i) => encodeValue(elem, i.value)));
  }
  if (STRUCT_TYPES[type]) return hashStruct({ type, fields: value as TypedField[] });
  switch (type) {
    case 'bytes32': return h32(value as string);
    case 'uint256': return word(BigInt(value as string), false);
    case 'int256': return word(BigInt(value as string), true);
    case 'bool': return word(value ? 1n : 0n, false);
    case 'string': return keccak(utf8(value as string));
    case 'bytes': return keccak(unhex(value as string));
    default: throw new ZynInputError(`no EIP-712 encoding for ${type}`);
  }
}

/// `hashStruct`. For a referenced struct type, its fields must be the ones
/// `STRUCT_TYPES` names, in order.
export function hashStruct(s: TypedStruct): Uint8Array {
  const known = STRUCT_TYPES[s.type];
  if (known && (known.length !== s.fields.length || known.some(([n, t], i) => s.fields[i].name !== n || s.fields[i].type !== t))) {
    throw new ZynInputError(`${s.type} does not have the fields EIP-712 declares for it`);
  }
  return keccak(keccak(utf8(encodeType(s))), ...s.fields.map((f) => encodeValue(f.type, f.value)));
}

/// The domain an EVM wallet signs objectvm intents under: name and version
/// of the VM, and `salt` binding the chain and the VM id. No `chainId` (a Zyn
/// chain id is not an EVM network id).
export function domain(chain: number): TypedStruct {
  const salt = sha256(concat(utf8('zyn.domain.v1'), u32be(chain), vmId()));
  return {
    type: 'EIP712Domain',
    fields: [
      { name: 'name', type: 'string', value: 'objectvm' },
      { name: 'version', type: 'string', value: '1' },
      { name: 'salt', type: 'bytes32', value: Array.from(salt, (b) => b.toString(16).padStart(2, '0')).join('') },
    ],
  };
}

/// The message an EVM wallet signs: the rendering, and the frame's expiry.
export function zynIntent(rendering: TypedStruct, validUntilEpoch: bigint | number): TypedStruct {
  return {
    type: 'ZynIntent',
    fields: [
      { name: 'intent', type: rendering.type, value: rendering.fields },
      { name: 'validUntilEpoch', type: 'uint256', value: String(validUntilEpoch) },
    ],
  };
}

/// `keccak(0x19 0x01 || domainSeparator || hashStruct(message))`.
export function eip712Digest(chain: number, validUntilEpoch: bigint | number, rendering: TypedStruct): Uint8Array {
  // The op's struct is referenced by ZynIntent but is not a fixed type, so it
  // joins the sorted list of referenced types with its own fields.
  const own: [string, string][] = rendering.fields.map((f) => [f.name, f.type]);
  const refs = new Set<string>();
  deps(own, refs);
  const frags = new Map<string, string>([...refs].map((r) => [r, fragment(r, STRUCT_TYPES[r])]));
  frags.set(rendering.type, fragment(rendering.type, own));
  const type = `ZynIntent(${rendering.type} intent,uint256 validUntilEpoch)` + [...frags.keys()].sort().map((k) => frags.get(k)).join('');
  const structHash = keccak(keccak(utf8(type)), hashStruct(rendering), encodeValue('uint256', String(validUntilEpoch)));
  return keccak(Uint8Array.of(0x19, 0x01), hashStruct(domain(chain)), structHash);
}
