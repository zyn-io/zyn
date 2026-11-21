// Every user-facing `objectvm::Op`, as a typed object and as the exact bytes
// `ObjectVm::encode_intent` produces.
//
// The table below is the wire format: fields are listed in the order the Rust
// encoder writes them, and every intent starts `tag, actor, program`. It is
// held to Rust three ways (see test/): the committed `object-vectors.json`
// that `zynzapd` pins, `test/fixtures/rust-extra.json` produced by
// `zynzapd/tests/sdk_vectors.rs`, and a decode/re-encode round trip in Rust of
// one intent per op written by this file.
//
// Operator-only ops (SetFees, SetSale, Seal, the Lend* configuration ops and
// the like) are deliberately absent: no holder signature can authorise them.

import {
  concat, h32, i128be, readI128, u32be, u64be, u8, ZynInputError, type Bytes32Like,
} from './bytes.ts';
import { RULE, type ProgramName, type ProgramRuleName } from './ids.ts';

// ---- value shapes -----------------------------------------------------------

export interface Input { commitment: Bytes32Like; nullifier: Bytes32Like }
export interface Note { asset: Bytes32Like; amount: bigint; owner: Bytes32Like; nonce: Bytes32Like }
export interface SealedNote { epk: Bytes32Like; ciphertext: Uint8Array }
export interface Output { note: Note; enc: SealedNote }
export interface ProofStep { sibling: Bytes32Like; nodeIsRight: boolean }
export type Hop =
  | { kind: 'pool'; pool: Bytes32Like; sellA: boolean }
  | { kind: 'curveSell'; token: Bytes32Like }
  | { kind: 'curveBuy'; token: Bytes32Like };
export interface Payment { asset: Bytes32Like; amount: bigint; to: Bytes32Like }
/// How often a Zyn Pay schedule pays: every `n` days or every `n` calendar months.
export type Every = { days: number } | { months: number };
/// Value a `Call` brings to a program: one asset, once, above nothing.
export interface Attachment { asset: Bytes32Like; amount: bigint }

/// The most code one intent carries, and the most input one call takes
/// (`objectvm::programs::MAX_CODE`, `MAX_INPUT`).
export const MAX_CODE = 96 * 1024;
export const MAX_INPUT = 16 * 1024;
export const MAX_ATTACH = 8;

interface KindTypes {
  acct: Bytes32Like; hash: Bytes32Like; fixed: bigint; u8: number; u32: number;
  u64: bigint | number; bool: boolean; inputs: Input[]; outputs: Output[]; output: Output;
  hashes: Bytes32Like[]; serials: number[]; proof: ProofStep[]; hops: Hop[]; pay: Payment | null;
  code: Uint8Array; data: Uint8Array; optAcct: Bytes32Like | null; attach: Attachment[];
  every: Every; optU32: number | null;
}
type Kind = keyof KindTypes;

interface OpDef {
  tag: number;
  /// The rule it names by default; `call` has none (`callProgram(code)`).
  program: ProgramName | ProgramRuleName | 'call';
  /// The first field: the account whose signature `intent_authorities` demands.
  actor: string;
  /// After `tag, actor, program`, in wire order.
  fields: Record<string, Kind>;
  /// The last two fields are written as two u32 counts, then both bodies.
  split?: [string, string];
}

const A = 'acct', H = 'hash', F = 'fixed', IN = 'inputs', OUT = 'outputs';

export const OP_DEFS = {
  Spend: { tag: 2, program: 'private-transfer', actor: 'spender', fields: { inputs: IN, outputs: OUT }, split: ['inputs', 'outputs'] },
  PlaceOffer: { tag: 3, program: 'place-offer', actor: 'seller', fields: { item: H, priceAsset: H, priceAmount: F, expiresAtEpoch: 'u64' } },
  CancelOffer: { tag: 4, program: 'cancel-offer', actor: 'seller', fields: { item: H } },
  TakeOffer: { tag: 5, program: 'take-offer', actor: 'buyer', fields: { item: H, itemNullifier: H, payment: IN, outputs: OUT }, split: ['payment', 'outputs'] },
  Withdraw: { tag: 7, program: 'withdraw', actor: 'holder', fields: { asset: H, amount: F, destination: H, inputs: IN, outputs: OUT }, split: ['inputs', 'outputs'] },
  Register: { tag: 8, program: 'register-viewing-key', actor: 'account', fields: { viewing: H } },
  CreatePool: { tag: 10, program: 'add-liquidity', actor: 'provider', fields: { assetA: H, assetB: H, amountA: F, amountB: F, feeBps: 'u32', nonce: H, inputs: IN, change: OUT } },
  AddLiquidity: { tag: 11, program: 'add-liquidity', actor: 'provider', fields: { pool: H, amountA: F, amountB: F, minShares: F, nonce: H, inputs: IN, change: OUT } },
  RemoveLiquidity: { tag: 12, program: 'remove-liquidity', actor: 'provider', fields: { pool: H, shares: F, minA: F, minB: F, nonce: H, inputs: IN, change: OUT } },
  Swap: { tag: 13, program: 'amm-swap', actor: 'trader', fields: { pool: H, sellA: 'bool', amountIn: F, minOut: F, nonce: H, inputs: IN, change: OUT } },
  Claim: { tag: 14, program: 'claim', actor: 'owner', fields: { claims: 'hashes', outputs: OUT } },
  CreateLaunch: { tag: 15, program: 'launch-create', actor: 'creator', fields: { nonce: H, quote: H, totalSupply: F, saleSupply: F, poolSupply: F, softCap: F, hardCap: F, poolBps: 'u32', feeBps: 'u32', closesAtEpoch: 'u64', meta: H } },
  Commit: { tag: 16, program: 'launch-commit', actor: 'buyer', fields: { launch: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  Redeem: { tag: 20, program: 'redeem-item', actor: 'holder', fields: { asset: H, inputs: IN } },
  List: { tag: 21, program: 'place-offer', actor: 'seller', fields: { item: H, itemNullifier: H, priceAsset: H, priceAmount: F, expiresAtEpoch: 'u64', nonce: H } },
  CreateCurve: { tag: 23, program: 'curve-create', actor: 'creator', fields: { nonce: H, quote: H, meta: H, inputs: IN, change: OUT } },
  CurveTrade: { tag: 24, program: 'curve-trade', actor: 'trader', fields: { token: H, buy: 'bool', amountIn: F, minOut: F, nonce: H, inputs: IN, change: OUT } },
  Route: { tag: 53, program: 'route', actor: 'trader', fields: { hops: 'hops', amountIn: F, minOut: F, nonce: H, inputs: IN, change: OUT } },
  BuyTickets: { tag: 27, program: 'sale-tickets', actor: 'buyer', fields: { collection: H, count: 'u32', nonce: H, inputs: IN, change: OUT } },
  ClaimItems: { tag: 30, program: 'sale-claim', actor: 'buyer', fields: { collection: H, nonce: H, k: 'u32', serials: 'serials', proof: 'proof', items: OUT, inputs: IN, change: OUT } },
  ClaimVoucherItems: { tag: 35, program: 'sale-claim', actor: 'buyer', fields: { collection: H, secret: H, k: 'u32', serials: 'serials', proof: 'proof', items: OUT, inputs: IN, change: OUT } },
  MintOpen: { tag: 32, program: 'sale-mint', actor: 'buyer', fields: { collection: H, serial: 'u32', proof: 'proof', item: 'output', nonce: H, inputs: IN, change: OUT } },
  FundSaleCredit: { tag: 65, program: 'sale-tickets', actor: 'funder', fields: { collection: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  RedeemCredit: { tag: 67, program: 'sale-claim', actor: 'buyer', fields: { collection: H, secret: H } },
  ClaimDeposit: { tag: 38, program: 'claim', actor: 'owner', fields: { secret: H, asset: H, output: 'output' } },
  MemberPass: { tag: 57, program: 'dao', actor: 'holder', fields: { collection: H, item: H, pass: H } },
  Propose: { tag: 58, program: 'dao', actor: 'proposer', fields: { collection: H, item: H, text: H, pay: 'pay' } },
  Vote: { tag: 59, program: 'dao', actor: 'voter', fields: { collection: H, proposal: 'u32', choice: 'u8', items: 'hashes' } },
  ProposeZyn: { tag: 63, program: 'dao', actor: 'proposer', fields: { collection: H, item: H, text: H } },
  TeamVote: { tag: 64, program: 'dao', actor: 'team', fields: { collection: H, proposal: 'u32', choice: 'u8' } },
  LendSupply: { tag: 41, program: 'lend-supply', actor: 'lender', fields: { asset: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  LendWithdraw: { tag: 42, program: 'lend-withdraw', actor: 'lender', fields: { asset: H, shares: F, nonce: H, inputs: IN, change: OUT } },
  LendOpen: { tag: 43, program: 'lend-open', actor: 'borrower', fields: { collateralAsset: H, collateral: F, borrowAsset: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  LendRepay: { tag: 44, program: 'lend-repay', actor: 'borrower', fields: { position: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  LendAddCollateral: { tag: 45, program: 'lend-collateral', actor: 'borrower', fields: { position: H, amount: F, inputs: IN, change: OUT } },
  LendRemoveCollateral: { tag: 46, program: 'lend-collateral', actor: 'borrower', fields: { position: H, amount: F, nonce: H } },
  LendBid: { tag: 47, program: 'lend-bid', actor: 'bidder', fields: { lot: H, pay: F, nonce: H, inputs: IN, change: OUT } },
  LendInsure: { tag: 51, program: 'lend-insure', actor: 'donor', fields: { asset: H, amount: F, inputs: IN, change: OUT } },
  // Programs (`objectvm::programs`, `src/programs.ts`).
  Deploy: { tag: 91, program: 'program-deploy', actor: 'deployer', fields: { codeHash: H, code: 'code', salt: H, admin: 'optAcct', allowance: 'u64', init: 'data', nonce: H, maxCycles: 'u64', inputs: IN, change: OUT } },
  Call: { tag: 92, program: 'call', actor: 'caller', fields: { target: H, input: 'data', attach: 'attach', nonce: H, maxCycles: 'u64', inputs: IN, change: OUT } },
  FundProgram: { tag: 93, program: 'program-fund', actor: 'funder', fields: { target: H, bytes: 'u64', inputs: IN, change: OUT } },
  Upgrade: { tag: 94, program: 'program-admin', actor: 'admin', fields: { target: H, codeHash: H, code: 'code', newAdmin: 'optAcct', inputs: IN, change: OUT } },
  UploadCode: { tag: 95, program: 'program-deploy', actor: 'uploader', fields: { code: 'code', inputs: IN, change: OUT } },
  // Zyn Pay (`objectvm::pay`): `periods` null pays until cancelled.
  PayCreate: { tag: 69, program: 'pay-create', actor: 'payer', fields: { payee: A, asset: H, amount: F, every: 'every', firstDue: 'u64', periods: 'optU32', fundPeriods: 'u32', reference: H, nonce: H, inputs: IN, change: OUT } },
  PayTopUp: { tag: 70, program: 'pay-manage', actor: 'payer', fields: { schedule: H, periods: 'u32', inputs: IN, change: OUT } },
  PayCancel: { tag: 71, program: 'pay-manage', actor: 'payer', fields: { schedule: H } },
  PayOnce: { tag: 72, program: 'pay-once', actor: 'payer', fields: { payee: A, asset: H, amount: F, reference: H, nonce: H, inputs: IN, change: OUT } },
  PayRefund: { tag: 73, program: 'pay-refund', actor: 'payee', fields: { payment: H, amount: F, inputs: IN, change: OUT } },
} as const satisfies Record<string, OpDef>;

export type OpName = keyof typeof OP_DEFS;
export const OP_NAMES = Object.keys(OP_DEFS) as OpName[];

type Def<N extends OpName> = (typeof OP_DEFS)[N];
type FieldsOf<N extends OpName> =
  { [K in Def<N>['actor']]: Bytes32Like } &
  { [K in keyof Def<N>['fields']]: KindTypes[Def<N>['fields'][K] & Kind] };

/// A typed intent: `{ op: 'Swap', trader, pool, ... }`. `program` defaults to
/// the rule objectvm requires for that op; override it only to test refusals.
export type Op<N extends OpName = OpName> = N extends N ? { op: N; program?: Bytes32Like } & FieldsOf<N> : never;

export type OpFields<N extends OpName> = Omit<Op<N>, 'op'>;

/// One builder per op: `build.Swap({ trader, pool, ... })`. A builder encodes
/// once, so a bad field throws here rather than at signing time.
export const build = Object.fromEntries(
  OP_NAMES.map((n) => [n, (fields: object) => {
    const op = { op: n, ...fields } as Op;
    encodeOp(op);
    return op;
  }]),
) as { [N in OpName]: (fields: OpFields<N>) => Op<N> };

// ---- encoding ---------------------------------------------------------------

const MAX_HOPS = 4;
const MAX_PROOF = 32;

function count(n: number, what: string): Uint8Array {
  if (n > 0xffff_ffff) throw new ZynInputError(`${what}: too many`);
  return u32be(n);
}

function encInput(i: Input): Uint8Array {
  return concat(h32(i.commitment, 'input commitment'), h32(i.nullifier, 'input nullifier'));
}

function encOutput(o: Output): Uint8Array {
  if (!o || !o.note || !o.enc) throw new ZynInputError('an output is {note, enc}');
  if (!(o.enc.ciphertext instanceof Uint8Array)) throw new ZynInputError('ciphertext must be bytes');
  return concat(
    h32(o.note.asset, 'note asset'), i128be(o.note.amount), h32(o.note.owner, 'note owner'),
    h32(o.note.nonce, 'note nonce'), h32(o.enc.epk, 'epk'), u32be(o.enc.ciphertext.length), o.enc.ciphertext,
  );
}

function list<T>(v: unknown, what: string): T[] {
  if (!Array.isArray(v)) throw new ZynInputError(`${what} must be a list`);
  return v as T[];
}

const encoders: { [K in Kind]: (v: KindTypes[K], name: string) => Uint8Array } = {
  acct: (v, n) => h32(v, n),
  hash: (v, n) => h32(v, n),
  fixed: (v) => i128be(v),
  u8: (v) => u8(v),
  u32: (v) => u32be(v),
  u64: (v) => u64be(v),
  bool: (v) => {
    if (typeof v !== 'boolean') throw new ZynInputError('a flag must be true or false');
    return u8(v ? 1 : 0);
  },
  inputs: (v, n) => { const l = list<Input>(v, n); return concat(count(l.length, n), ...l.map(encInput)); },
  outputs: (v, n) => { const l = list<Output>(v, n); return concat(count(l.length, n), ...l.map(encOutput)); },
  output: (v) => concat(u32be(1), encOutput(v)),
  hashes: (v, n) => { const l = list<Bytes32Like>(v, n); return concat(count(l.length, n), ...l.map((x) => h32(x, n))); },
  serials: (v, n) => { const l = list<number>(v, n); return concat(count(l.length, n), ...l.map((s) => u32be(s))); },
  proof: (v, n) => {
    const l = list<ProofStep>(v, n);
    if (l.length > MAX_PROOF) throw new ZynInputError(`a proof has at most ${MAX_PROOF} steps`);
    return concat(count(l.length, n), ...l.map((s) => concat(h32(s.sibling, 'sibling'), u8(s.nodeIsRight ? 1 : 0))));
  },
  hops: (v, n) => {
    const l = list<Hop>(v, n);
    if (l.length < 1 || l.length > MAX_HOPS) throw new ZynInputError(`a route has 1 to ${MAX_HOPS} hops`);
    return concat(u8(l.length), ...l.map((h) => {
      switch (h?.kind) {
        case 'pool': return concat(u8(0), h32(h.pool, 'pool'), u8(h.sellA ? 1 : 0));
        case 'curveSell': return concat(u8(1), h32(h.token, 'token'));
        case 'curveBuy': return concat(u8(2), h32(h.token, 'token'));
        default: throw new ZynInputError('a hop is pool, curveSell or curveBuy');
      }
    }));
  },
  pay: (v) => (v === null || v === undefined
    ? u8(0)
    : concat(u8(1), h32(v.asset, 'payment asset'), i128be(v.amount), h32(v.to, 'payment recipient'))),
  code: (v, n) => blob(v, n, MAX_CODE),
  data: (v, n) => blob(v, n, MAX_INPUT),
  optAcct: (v, n) => (v === null || v === undefined ? concat(u8(0), new Uint8Array(32)) : concat(u8(1), h32(v, n))),
  every: (v) => {
    const days = (v as { days?: number })?.days, months = (v as { months?: number })?.months;
    if (Number.isInteger(days) && months === undefined) return concat(u8(0), u32be(days as number));
    if (Number.isInteger(months) && days === undefined) return concat(u8(1), u32be(months as number));
    throw new ZynInputError('every is {days} or {months}, a whole number');
  },
  optU32: (v) => (v === null || v === undefined ? u8(0) : concat(u8(1), u32be(v))),
  attach: (v, n) => {
    const l = list<Attachment>(v, n);
    if (l.length > MAX_ATTACH) throw new ZynInputError(`at most ${MAX_ATTACH} attachments`);
    const seen = new Set<string>();
    for (const a of l) {
      const k = Array.from(h32(a.asset, 'attached asset')).join(',');
      if (typeof a.amount !== 'bigint' || a.amount <= 0n || seen.has(k)) throw new ZynInputError('an attachment is one asset, once, above nothing');
      seen.add(k);
    }
    return concat(count(l.length, n), ...l.map((a) => concat(h32(a.asset, 'attached asset'), i128be(a.amount))));
  },
};

function blob(v: Uint8Array, name: string, max: number): Uint8Array {
  if (!(v instanceof Uint8Array)) throw new ZynInputError(`${name} must be bytes`);
  if (v.length > max) throw new ZynInputError(`${name} is at most ${max} bytes`);
  return concat(u32be(v.length), v);
}

/// The canonical encoding the VM reads: `ObjectVm::encode_intent`.
export function encodeOp(op: Op): Uint8Array {
  const def = (OP_DEFS as Record<string, OpDef>)[(op as { op: string })?.op];
  if (!def) throw new ZynInputError(`not a user-facing op: ${String((op as { op?: unknown })?.op)}`);
  const o = op as unknown as Record<string, unknown>;
  if (o.program === undefined && def.program === 'call') throw new ZynInputError('a Call names its program: callProgram(the code the target runs)');
  const program = o.program === undefined ? RULE[def.program as Exclude<OpDef['program'], 'call'>] : o.program;
  const parts: Uint8Array[] = [u8(def.tag), h32(o[def.actor] as Bytes32Like, def.actor), h32(program as Bytes32Like, 'program')];
  const names = Object.keys(def.fields);
  const known = new Set<string>(['op', 'program', def.actor, ...names]);
  for (const k of Object.keys(o)) if (!known.has(k)) throw new ZynInputError(`${(op as { op: string }).op} has no field ${k}`);
  const body = def.split ? names.slice(0, -2) : names;
  const enc = (name: string) => {
    if (!(name in o) || o[name] === undefined) throw new ZynInputError(`${(op as { op: string }).op} needs ${name}`);
    return (encoders[def.fields[name] as Kind] as (v: unknown, n: string) => Uint8Array)(o[name], name);
  };
  for (const name of body) parts.push(enc(name));
  if (def.split) {
    const [a, b] = def.split;
    const la = list<unknown>(o[a], a), lb = list<unknown>(o[b], b);
    parts.push(count(la.length, a), count(lb.length, b));
    for (const x of la) parts.push(encInput(x as Input));
    for (const x of lb) parts.push(encOutput(x as Output));
  }
  return concat(...parts);
}

/// The account(s) whose signature the VM demands: `intent_authorities`.
export function authorities(op: Op): Uint8Array[] {
  const def = (OP_DEFS as Record<string, OpDef>)[(op as { op: string }).op];
  if (!def) throw new ZynInputError('not a user-facing op');
  return [h32((op as unknown as Record<string, Bytes32Like>)[def.actor], def.actor)];
}

/// Rust's field name for a camelCase one, for comparing against `Debug` output.
export const rustName = (camel: string) => camel.replace(/[A-Z]/g, (c) => `_${c.toLowerCase()}`);

/// What the node's holder door (`zyn_submitSigned`) refuses beyond what the VM
/// does. Inclusion rules, not consensus: values from `zyn-object-node.rs`
/// (`MAX_FRAME_WINDOW`, `PER_ACCOUNT_PER_EPOCH`, `door_refusal`).
export const DOOR_LIMITS = Object.freeze({
  maxCiphertextBytes: 144,
  maxFrameWindowEpochs: 1_440,
  intentsPerAccountPerEpoch: 12,
  maxListingPrice: 10n ** 15n * 10n ** 18n,
});

/// A reason the holder door will turn this intent away that can be seen without
/// asking it, or `null`. Checking first saves a signature and a round trip.
export function doorProblem(op: Op): string | null {
  const def = (OP_DEFS as Record<string, OpDef>)[(op as { op: string }).op];
  if (!def) return 'not a user-facing op';
  const o = op as unknown as Record<string, unknown>;
  for (const [name, kind] of Object.entries(def.fields)) {
    const outs = kind === 'outputs' ? (o[name] as Output[]) : kind === 'output' ? [o[name] as Output] : [];
    for (const out of outs) {
      if (out?.enc?.ciphertext && out.enc.ciphertext.length > DOOR_LIMITS.maxCiphertextBytes) {
        return `a note's ciphertext is at most ${DOOR_LIMITS.maxCiphertextBytes} bytes`;
      }
    }
  }
  if ((op.op === 'List' || op.op === 'PlaceOffer') && (o.priceAmount as bigint) > DOOR_LIMITS.maxListingPrice) {
    return "a listing's price is at most 10^15 whole units";
  }
  return null;
}

// ---- decoding ---------------------------------------------------------------

/// Reads the canonical encoding back, strictly: bounds-checked, no bytes
/// left over, and only what `encodeOp` would write (it re-encodes to the same
/// bytes or throws). For showing a holder what they are about to sign from the
/// bytes themselves, not from whatever built them.
export function decodeOp(bytes: Uint8Array): Op {
  if (!(bytes instanceof Uint8Array)) throw new ZynInputError('an intent is bytes');
  let at = 0;
  const take = (n: number) => {
    if (n < 0 || at + n > bytes.length) throw new ZynInputError('the intent is cut short');
    const out = bytes.subarray(at, at + n);
    at += n;
    return out;
  };
  const u8n = () => take(1)[0];
  const u32n = () => new DataView(take(4).slice().buffer).getUint32(0, false);
  const u64n = () => new DataView(take(8).slice().buffer).getBigUint64(0, false);
  const h = () => Uint8Array.from(take(32));
  const fixed = () => readI128(take(16));
  const flag = () => { const b = u8n(); if (b > 1) throw new ZynInputError('a flag is 0 or 1'); return b === 1; };
  // A count is refused before anything is allocated if its items, at their
  // smallest (`unit` bytes each), could not fit in what is left.
  const n = (what: string, unit: number) => { const c = u32n(); if (c * unit > bytes.length - at) throw new ZynInputError(`${what}: too many`); return c; };
  const input = (): Input => ({ commitment: h(), nullifier: h() });
  const output = (): Output => {
    const note = { asset: h(), amount: fixed(), owner: h(), nonce: h() };
    const epk = h();
    const len = n('ciphertext', 1);
    return { note, enc: { epk, ciphertext: Uint8Array.from(take(len)) } };
  };
  const times = <T>(c: number, f: () => T): T[] => Array.from({ length: c }, f);
  const readers: { [K in Kind]: () => KindTypes[K] } = {
    acct: h, hash: h, fixed, u8: u8n, u32: u32n, u64: u64n, bool: flag,
    inputs: () => times(n('inputs', 64), input),
    outputs: () => times(n('outputs', 148), output),
    output: () => { if (u32n() !== 1) throw new ZynInputError('one output'); return output(); },
    hashes: () => times(n('hashes', 32), h),
    serials: () => times(n('serials', 4), u32n),
    proof: () => { const c = n('proof', 33); if (c > MAX_PROOF) throw new ZynInputError('proof too long'); return times(c, () => ({ sibling: h(), nodeIsRight: flag() })); },
    hops: () => {
      const c = u8n();
      if (c < 1 || c > MAX_HOPS) throw new ZynInputError('a route has 1 to 4 hops');
      return times(c, (): Hop => {
        switch (u8n()) {
          case 0: return { kind: 'pool', pool: h(), sellA: flag() };
          case 1: return { kind: 'curveSell', token: h() };
          case 2: return { kind: 'curveBuy', token: h() };
          default: throw new ZynInputError('unknown hop');
        }
      });
    },
    pay: () => { const t = u8n(); if (t === 0) return null; if (t !== 1) throw new ZynInputError('bad payment tag'); return { asset: h(), amount: fixed(), to: h() }; },
    code: () => { const c = n('code', 1); if (c > MAX_CODE) throw new ZynInputError('code too long'); return Uint8Array.from(take(c)); },
    data: () => { const c = n('data', 1); if (c > MAX_INPUT) throw new ZynInputError('input too long'); return Uint8Array.from(take(c)); },
    optAcct: () => { const t = u8n(); const v = h(); if (t > 1) throw new ZynInputError('a presence byte is 0 or 1'); return t === 1 ? v : null; },
    every: () => { const t = u8n(); const c = u32n(); if (t === 0) return { days: c }; if (t === 1) return { months: c }; throw new ZynInputError('every is days (0) or months (1)'); },
    optU32: () => { const t = u8n(); if (t === 0) return null; if (t !== 1) throw new ZynInputError('a presence byte is 0 or 1'); return u32n(); },
    attach: () => { const c = n('attach', 48); if (c > MAX_ATTACH) throw new ZynInputError('too many attachments'); return times(c, () => ({ asset: h(), amount: fixed() })); },
  };
  const tag = u8n();
  const entry = Object.entries(OP_DEFS as Record<string, OpDef>).find(([, d]) => d.tag === tag);
  if (!entry) throw new ZynInputError(`not a user-facing op: tag ${tag}`);
  const [name, def] = entry;
  const o: Record<string, unknown> = { op: name };
  o[def.actor] = h();
  o.program = h();
  const names = Object.keys(def.fields);
  const body = def.split ? names.slice(0, -2) : names;
  for (const f of body) o[f] = (readers[def.fields[f] as Kind] as () => unknown)();
  if (def.split) {
    const [a, b] = def.split;
    const na = n(a, 0), nb = n(b, 0);
    if (na * 64 + nb * 148 > bytes.length - at) throw new ZynInputError(`${a}, ${b}: too many`);
    o[a] = times(na, input);
    o[b] = times(nb, output);
  }
  if (at !== bytes.length) throw new ZynInputError('bytes left over after the intent');
  const op = o as unknown as Op;
  const again = encodeOp(op);
  if (again.length !== bytes.length || again.some((x, i) => x !== bytes[i])) throw new ZynInputError('not the canonical encoding');
  return op;
}
