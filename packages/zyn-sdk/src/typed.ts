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
  PayCreate: { amount: 'asset' },
  PayOnce: { amount: 'asset' },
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
    // Programs: code and inputs as bytes, an optional admin as none or one
    // id, what a call attaches as amounts.
    case 'code': case 'data': return { type: 'bytes', value: hex(v as Uint8Array) };
    case 'optAcct': return list('bytes32', v === null ? [] : [b32(v as Bytes32Like)]);
    case 'attach': return list('Amount', (v as { asset: Bytes32Like; amount: bigint }[]).map((a) => amount(a.asset, a.amount)));
    case 'every': {
      const e = v as { days?: number; months?: number };
      const [unit, count] = e.days !== undefined ? ['days', e.days] : ['months', e.months as number];
      return struct('Every', [field('unit', { type: 'string', value: unit }), field('count', uint(count))]);
    }
    case 'optU32': return list('uint256', v === null ? [] : [uint(v as number)]);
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

/// Zyn Pay's own EIP-712 struct for the five ops a payer or payee signs:
/// `objectvm::typed::pay_rendering`. What EVM frames sign for them before
/// `typed_from` (testnet's signatures cover it); `null` for any other op.
export function payRendering(op: Op | Uint8Array): TypedStruct | null {
  const bytes = op instanceof Uint8Array ? op : encodeOp(op);
  const o = decodeOp(bytes) as unknown as Record<string, unknown>;
  const w = (k: string): TypedField => field(k, b32(o[k] as Bytes32Like));
  const int = (k: string, v: unknown): TypedField => field(k, { type: 'int256', value: String(v) });
  const n = (k: string, v: unknown): TypedField => field(k, uint(v as number | bigint));
  const intent = field('intent', { type: 'bytes32', value: hex(sha256(bytes)) });
  switch (o.op) {
    case 'PayCreate': {
      const e = o.every as { days?: number; months?: number };
      const [unit, count] = e.days !== undefined ? ['days', e.days] : ['months', e.months];
      return { type: 'ZynPayCreate', fields: [w('payer'), w('payee'), w('asset'), int('amountPerPeriod', o.amount), field('everyUnit', { type: 'string', value: unit as string }), n('everyCount', count), n('firstDue', o.firstDue), n('periods', o.periods ?? 0), n('fundPeriods', o.fundPeriods), w('reference'), w('nonce'), intent] };
    }
    case 'PayTopUp': return { type: 'ZynPayTopUp', fields: [w('payer'), w('schedule'), n('addPeriods', o.periods), intent] };
    case 'PayCancel': return { type: 'ZynPayCancel', fields: [w('payer'), w('schedule'), intent] };
    case 'PayOnce': return { type: 'ZynPayOnce', fields: [w('payer'), w('payee'), w('asset'), int('amount', o.amount), w('reference'), w('nonce'), intent] };
    case 'PayRefund': return { type: 'ZynPayRefund', fields: [w('payee'), w('payment'), int('amount', o.amount), intent] };
    default: return null;
  }
}

/// The rendering `chain` checks EVM signatures against at `epoch`: the typed
/// one from `typed_from`; before it, Pay's own struct for a Pay op and the
/// opaque default for everything else.
export function signedRendering(chain: number, epoch: bigint | number, op: Op | Uint8Array): TypedStruct {
  if (BigInt(epoch) >= typedFrom(chain)) return typedIntent(op);
  return payRendering(op) ?? opaqueIntent(op);
}

/// The digest an EVM wallet signs for `op` on `chain`, applied at `epoch`,
/// valid until `validUntilEpoch`: `zyn_vm::auth::eip712_digest_at`. The SDK
/// itself signs Ed25519 frames; this is for checking an EVM wallet's prompt.
export function evmDigest(chain: number, epoch: bigint | number, validUntilEpoch: bigint | number, op: Op | Uint8Array): Uint8Array {
  return eip712Digest(chain, validUntilEpoch, signedRendering(chain, epoch, op));
}

// ---- showing it -----------------------------------------------------------
//
// `describe` returns structured rows: plain text parts, and id parts that
// carry the id, whether it is the holder, whether it is an exact official
// address, and the label an app knows for it. A UI draws the badge as its own
// element from `official`, never from the label: a label is anyone's to
// choose (launches are permissionless, DECISIONS §66.16), and one can be
// written to look like a badge. `rowText` is the text form for terminals and
// logs: the id and the badge first, the label last, quoted and cleaned
// (`safeName`: an ASCII allowlist after NFKC, else no label).

export interface DescribeOptions {
  /// The holder's account: shown as "you".
  me?: Bytes32Like;
  /// A label for an asset or object id (hex), if the app knows one. Shown
  /// after the full id, never instead of it.
  name?: (idHex: string) => string | undefined;
  /// Whether an id is in the protocol's official address set. Only an exact
  /// match is badged; a label never earns the badge.
  official?: (idHex: string) => boolean;
  /// The frame's last valid epoch, shown with the fields.
  validUntilEpoch?: bigint | number;
  /// Addresses the app hashed into a withdrawal's `destination` itself, by
  /// that commitment's hex. Shown beside the commitment; never take one from
  /// a server.
  destinations?: Record<string, string>;
}

/// One piece of a row: text the SDK wrote, or an id.
export type Part =
  | { text: string }
  | { id: string; you: boolean; official: boolean; name: string | null };

export interface Row { label: string; parts: Part[] }

export interface Described {
  /// The op's name: `Swap`, `LendOpen`.
  title: string;
  /// One row per field, in the rendering's order, lists one row per item
  /// (`change 1`, `change 2`).
  rows: Row[];
}

/// A label fit to show beside an id, or null when only the id is shown:
/// after NFKC it may hold only ASCII letters, digits, spaces and `._-`, at
/// most 32 of them, and neither 64 hex characters (an id of its own) nor the
/// word "official", however it is split.
export function safeName(name: string | undefined | null): string | null {
  if (typeof name !== 'string') return null;
  const n = name.normalize('NFKC').trim().replace(/ +/g, ' ');
  // An allowlist, not a denylist: anything outside it (a look-alike letter,
  // a combining mark, a bracket from another script) and no name is shown.
  if (!/^[A-Za-z0-9 ._-]{1,32}$/.test(n)) return null;
  // Checked with every separator gone, so neither can be split up.
  const squashed = n.replace(/[^A-Za-z0-9]/g, '');
  if (/official/i.test(squashed) || /[0-9a-f]{64}/i.test(squashed)) return null;
  return n;
}

/// A part as text: `you`, or `<id> [official] "<label>"`.
export function partText(p: Part): string {
  if ('text' in p) return p.text;
  if (p.you) return 'you';
  return [p.id, p.official ? '[official]' : '', p.name ? `"${p.name}"` : ''].filter(Boolean).join(' ');
}

/// A row as one line of text.
export const rowText = (r: Row): string => r.parts.map(partText).join('');

/// `[label, text]` for every row.
export const describeText = (d: Described): [string, string][] => d.rows.map((r) => [r.label, rowText(r)]);

const words = (s: string) => s.replace(/([A-Z])/g, ' $1').toLowerCase().trim();
const PROGRAM_BY_ID: Record<string, string> = Object.fromEntries(Object.entries(PROGRAM).map(([n, id]) => [id, n]));

/// Every field of a rendering, for an approval screen. Ids, assets included,
/// appear in full (a shortened id can be ground to look like another).
export function describe(rendering: TypedStruct, opts: DescribeOptions = {}): Described {
  const me = opts.me === undefined ? null : hex(h32(opts.me));
  const id = (h: string): Part => ({ id: h, you: !!me && h === me, official: opts.official?.(h) === true, name: safeName(opts.name?.(h)) });
  const t = (text: string): Part => ({ text });
  const get = (fs: TypedField[], n: string) => fs.find((f) => f.name === n)?.value;
  const money = (fs: TypedField[]): Part[] => [t(`${formatAmount(BigInt(get(fs, 'amount') as string))} `), id(get(fs, 'asset') as string)];
  const parts = (v: TypedValue): Part[] => {
    const fs = v.value as TypedField[];
    switch (v.type) {
      case 'bytes32': return [id(v.value as string)];
      case 'Amount': return money(fs);
      case 'Units': return [t(`${formatAmount(BigInt(get(fs, 'amount') as string))} (in the asset the named object fixes)`)];
      case 'Note': return [...money(get(fs, 'value') as TypedField[]), t(' to '), id(get(fs, 'owner') as string)];
      case 'Input': return [t(`note ${get(fs, 'commitment')}`)];
      case 'Hop': return [t(`${get(fs, 'venue')} `), id(get(fs, 'id') as string), t(get(fs, 'venue') === 'pool' ? (get(fs, 'sellA') ? ', selling A' : ', selling B') : '')];
      case 'Every': { const n = Number(get(fs, 'count')), u = String(get(fs, 'unit')); return [t(`${n} ${n === 1 ? u.replace(/s$/, '') : u}`)]; }
      case 'Payment': return [...money(get(fs, 'value') as TypedField[]), t(' to '), id(get(fs, 'to') as string)];
      case 'ProofStep': return [t(`${get(fs, 'sibling')} (${get(fs, 'nodeIsRight') ? 'right' : 'left'})`)];
      case 'bool': return [t(v.value ? 'yes' : 'no')];
      default: return [t(String(v.value))];
    }
  };
  const rows: Row[] = [];
  const row = (label: string, p: Part[]) => rows.push({ label, parts: p.filter((x) => !('text' in x) || x.text !== '') });
  for (const f of rendering.fields) {
    const label = words(f.name);
    if (f.name === 'program') {
      row('rule', [t(PROGRAM_BY_ID[f.value as string] ?? `unknown program ${f.value}`)]);
    } else if (f.type.endsWith('[]')) {
      const items = f.value as TypedValue[];
      if (!items.length) row(label, [t('none')]);
      items.forEach((it, i) => row(items.length > 1 ? `${label} ${i + 1}` : label, parts(it)));
    } else if (f.name === 'destination' && opts.destinations?.[f.value as string]) {
      row(label, [t(`${opts.destinations[f.value as string]} (commitment ${f.value})`)]);
    } else {
      row(label, parts(f));
    }
  }
  if (opts.validUntilEpoch !== undefined) row('valid until epoch', [t(String(opts.validUntilEpoch))]);
  return { title: rendering.type, rows };
}

/// `describe(typedIntent(op), opts)`.
export function describeOp(op: Op | Uint8Array, opts: DescribeOptions = {}): Described {
  return describe(typedIntent(op), opts);
}
