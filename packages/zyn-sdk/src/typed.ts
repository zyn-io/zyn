// S13: an intent describes itself to a wallet.
//
// `typedIntent` is `ObjectVm::typed_intent` (objectvm/src/typed.rs), byte for
// byte: every field that changes the outcome, named and typed, then
// `intentHash`. It is built from the encoded bytes (`decodeOp`), so what an
// app shows is what is signed. test/typed.test.ts holds it to
// `fixtures/typed-vectors.json`, which Rust writes.
//
// The field names are fixed by objectvm/src/typed.rs: the signing account,
// `program`, then every field in wire order; an amount whose asset the
// intent names is an `Amount { asset, amount, decimals }` with the asset
// folded in, one whose asset a named object fixes is `Units { amount,
// decimals }`; notes consumed are `Input[]`, notes created `Note { owner,
// value }`. A created note's nonce and sealed copy are not shown: they decide
// whether the owner can open the note, not what it is, and `intentHash`
// binds them.
//
// Ed25519 frames (what the SDK and Nap sign) cover the encoding, so this is
// what to show. EVM frames sign the EIP-712 digest of the rendering in force:
// the opaque default on 26460 and 212 until objectvm's `typed_from`.

import { sha256 } from '@noble/hashes/sha2.js';
import { formatAmount, h32, hex, type Bytes32Like } from './bytes.ts';
import { PROGRAM } from './ids.ts';
import { decodeOp, encodeOp, OP_DEFS, type Op, type OpName } from './ops.ts';
import { eip712Digest, type TypedField, type TypedStruct, type TypedValue } from './eip712.ts';

export type { TypedField, TypedStruct, TypedValue } from './eip712.ts';
export { encodeType, hashStruct, eip712Digest, domain, zynIntent, STRUCT_TYPES } from './eip712.ts';

/// The scale of every amount: 18-decimal fixed point.
export const FIXED_DECIMALS = 18;

/// First epoch at which a chain checks EVM signatures against the typed
/// rendering: `objectvm::typed::typed_from`. 26460 and 212 have not set one.
export const TYPED_FROM: Readonly<Record<number, bigint>> = Object.freeze({ 26460: 2n ** 64n - 1n, 212: 2n ** 64n - 1n });
export const typedFrom = (chain: number): bigint => TYPED_FROM[chain] ?? 0n;

/// Which asset field each amount is denominated in, where the intent names
/// it. Those asset fields are folded into the amount and not shown alone.
export const FOLD: Partial<Record<OpName, Record<string, string>>> = {
  PlaceOffer: { priceAmount: 'priceAsset' },
  List: { priceAmount: 'priceAsset' },
  Withdraw: { amount: 'asset' },
  CreatePool: { amountA: 'assetA', amountB: 'assetB' },
  CreateLaunch: { softCap: 'quote', hardCap: 'quote' },
  LendSupply: { amount: 'asset' },
  LendOpen: { collateral: 'collateralAsset', amount: 'borrowAsset' },
  LendInsure: { amount: 'asset' },
};

const b32 = (v: Bytes32Like): TypedValue => ({ type: 'bytes32', value: hex(h32(v)) });
const uint = (v: number | bigint): TypedValue => ({ type: 'uint256', value: String(v) });
const field = (name: string, v: TypedValue): TypedField => ({ name, ...v });
const amount = (asset: Bytes32Like, v: bigint): TypedValue => ({
  type: 'Amount', value: [field('asset', b32(asset)), field('amount', { type: 'int256', value: String(v) }), field('decimals', uint(FIXED_DECIMALS))],
});
const units = (v: bigint): TypedValue => ({ type: 'Units', value: [field('amount', { type: 'int256', value: String(v) }), field('decimals', uint(FIXED_DECIMALS))] });
const struct = (type: string, fields: TypedField[]): TypedValue => ({ type, value: fields });
const list = (elem: string, items: TypedValue[]): TypedValue => ({ type: `${elem}[]`, value: items });

type In = { commitment: Bytes32Like; nullifier: Bytes32Like };
type Out = { note: { asset: Bytes32Like; amount: bigint; owner: Bytes32Like } };
const input = (i: In) => struct('Input', [field('commitment', b32(i.commitment)), field('nullifier', b32(i.nullifier))]);
const note = (o: Out) => struct('Note', [field('owner', b32(o.note.owner)), field('value', amount(o.note.asset, o.note.amount))]);

function render(kind: string, v: unknown, asset: Bytes32Like | undefined): TypedValue {
  switch (kind) {
    case 'acct': case 'hash': return b32(v as Bytes32Like);
    case 'fixed': return asset === undefined ? units(v as bigint) : amount(asset, v as bigint);
    case 'u8': case 'u32': case 'u64': return uint(v as number | bigint);
    case 'bool': return { type: 'bool', value: v as boolean };
    case 'inputs': return list('Input', (v as In[]).map(input));
    case 'outputs': return list('Note', (v as Out[]).map(note));
    case 'output': return note(v as Out);
    case 'hashes': return list('bytes32', (v as Bytes32Like[]).map(b32));
    case 'serials': return list('uint256', (v as number[]).map(uint));
    case 'proof': return list('ProofStep', (v as { sibling: Bytes32Like; nodeIsRight: boolean }[]).map((s) => struct('ProofStep', [field('sibling', b32(s.sibling)), field('nodeIsRight', { type: 'bool', value: s.nodeIsRight })])));
    case 'hops': return list('Hop', (v as Record<string, unknown>[]).map((h) => {
      const id = (h.kind === 'pool' ? h.pool : h.token) as Bytes32Like;
      return struct('Hop', [field('venue', { type: 'string', value: String(h.kind) }), field('id', b32(id)), field('sellA', { type: 'bool', value: h.kind === 'pool' ? !!h.sellA : false })]);
    }));
    case 'pay': {
      const p = v as { asset: Bytes32Like; amount: bigint; to: Bytes32Like } | null;
      return list('Payment', p ? [struct('Payment', [field('to', b32(p.to)), field('value', amount(p.asset, p.amount))])] : []);
    }
    default: throw new Error(`no rendering for ${kind}`);
  }
}

/// `ObjectVm::typed_intent` for an op the SDK builds, from its bytes.
export function typedIntent(op: Op | Uint8Array): TypedStruct {
  const bytes = op instanceof Uint8Array ? op : encodeOp(op);
  const o = decodeOp(bytes) as unknown as Record<string, unknown>;
  const name = o.op as OpName;
  const def = OP_DEFS[name] as unknown as { actor: string; fields: Record<string, string> };
  const fold = FOLD[name] ?? {};
  const folded = new Set(Object.values(fold));
  const fields: TypedField[] = [field(def.actor, b32(o[def.actor] as Bytes32Like)), field('program', b32(o.program as Bytes32Like))];
  for (const [f, kind] of Object.entries(def.fields)) {
    if (folded.has(f)) continue;
    const asset = fold[f] === undefined ? undefined : (o[fold[f]] as Bytes32Like);
    fields.push(field(f, render(kind, o[f], asset)));
  }
  fields.push(field('intentHash', { type: 'bytes32', value: hex(sha256(bytes)) }));
  return { type: name, fields };
}

/// The trait's default rendering: what EVM frames sign on 26460 and 212
/// before `typed_from`.
export function opaqueIntent(op: Op | Uint8Array): TypedStruct {
  const bytes = op instanceof Uint8Array ? op : encodeOp(op);
  return { type: 'OpaqueIntent', fields: [{ name: 'intent', type: 'bytes32', value: hex(sha256(bytes)) }] };
}

/// The rendering `chain` checks EVM signatures against at `epoch`.
export function signedRendering(chain: number, epoch: bigint | number, op: Op | Uint8Array): TypedStruct {
  return BigInt(epoch) >= typedFrom(chain) ? typedIntent(op) : opaqueIntent(op);
}

/// The digest an EVM wallet signs for `op` on `chain`, applied at `epoch`,
/// valid until `validUntilEpoch`: `zyn_vm::auth::eip712_digest_at`. The SDK
/// itself signs Ed25519 frames; this is for checking an EVM wallet's prompt.
export function evmDigest(chain: number, epoch: bigint | number, validUntilEpoch: bigint | number, op: Op | Uint8Array): Uint8Array {
  return eip712Digest(chain, validUntilEpoch, signedRendering(chain, epoch, op));
}

// ---- showing it -----------------------------------------------------------

export interface DescribeOptions {
  /// The holder's account: shown as "you".
  me?: Bytes32Like;
  /// A name for an asset or object id (hex), if the app knows one. A name
  /// is a label anyone can take (launches are permissionless), so it is
  /// always shown beside the full id, never instead of it (DECISIONS §66.16).
  name?: (idHex: string) => string | undefined;
  /// Whether an id is in the protocol's official address set. Only an exact
  /// match is badged "official"; a name never earns the badge.
  official?: (idHex: string) => boolean;
  /// The frame's last valid epoch, shown with the fields.
  validUntilEpoch?: bigint | number;
  /// Addresses the app hashed into a withdrawal's `destination` itself, by
  /// that commitment's hex. Shown beside the commitment; never take one from
  /// a server.
  destinations?: Record<string, string>;
}

export interface Described {
  /// The op's name: `Swap`, `LendOpen`.
  title: string;
  /// One row per field, in the rendering's order, lists one row per item
  /// (`change 1`, `change 2`).
  rows: [label: string, value: string][];
}

const words = (s: string) => s.replace(/([A-Z])/g, ' $1').toLowerCase().trim();
const PROGRAM_BY_ID: Record<string, string> = Object.fromEntries(Object.entries(PROGRAM).map(([n, id]) => [id, n]));

/// Every field of a rendering as label and text, for an approval screen.
/// Ids, assets included, are shown in full (a shortened id can be ground to
/// look like another), with a name beside them when `name` knows one and the
/// official badge only for an exact address `official` names.
export function describe(rendering: TypedStruct, opts: DescribeOptions = {}): Described {
  const me = opts.me === undefined ? null : hex(h32(opts.me));
  const id = (h: string) => {
    if (me && h === me) return 'you';
    const n = opts.name?.(h);
    const badge = opts.official?.(h) === true ? ', official' : '';
    return n ? `${n} (${h}${badge})` : badge ? `${h} (official)` : h;
  };
  const get = (fs: TypedField[], n: string) => fs.find((f) => f.name === n)?.value;
  const money = (fs: TypedField[]) => {
    const a = get(fs, 'asset') as string;
    return `${formatAmount(BigInt(get(fs, 'amount') as string))} ${id(a)}`;
  };
  const text = (v: TypedValue): string => {
    const fs = v.value as TypedField[];
    switch (v.type) {
      case 'bytes32': return id(v.value as string);
      case 'Amount': return money(fs);
      case 'Units': return `${formatAmount(BigInt(get(fs, 'amount') as string))} (in the asset the named object fixes)`;
      case 'Note': return `${money(get(fs, 'value') as TypedField[])} to ${id(get(fs, 'owner') as string)}`;
      case 'Input': return `note ${get(fs, 'commitment')}`;
      case 'Hop': return `${get(fs, 'venue')} ${id(get(fs, 'id') as string)}${get(fs, 'venue') === 'pool' ? (get(fs, 'sellA') ? ', selling A' : ', selling B') : ''}`;
      case 'Payment': return `${money(get(fs, 'value') as TypedField[])} to ${id(get(fs, 'to') as string)}`;
      case 'ProofStep': return `${get(fs, 'sibling')} (${get(fs, 'nodeIsRight') ? 'right' : 'left'})`;
      case 'bool': return v.value ? 'yes' : 'no';
      default: return String(v.value);
    }
  };
  const rows: [string, string][] = [];
  for (const f of rendering.fields) {
    const label = words(f.name);
    if (f.name === 'program') {
      rows.push(['rule', PROGRAM_BY_ID[f.value as string] ?? `unknown program ${f.value}`]);
    } else if (f.type.endsWith('[]')) {
      const items = f.value as TypedValue[];
      if (!items.length) rows.push([label, 'none']);
      items.forEach((it, i) => rows.push([items.length > 1 ? `${label} ${i + 1}` : label, text(it)]));
    } else if (f.name === 'destination' && opts.destinations?.[f.value as string]) {
      rows.push([label, `${opts.destinations[f.value as string]} (commitment ${f.value})`]);
    } else {
      rows.push([label, text(f)]);
    }
  }
  if (opts.validUntilEpoch !== undefined) rows.push(['valid until epoch', String(opts.validUntilEpoch)]);
  return { title: rendering.type, rows };
}

/// `describe(typedIntent(op), opts)`.
export function describeOp(op: Op | Uint8Array, opts: DescribeOptions = {}): Described {
  return describe(typedIntent(op), opts);
}
