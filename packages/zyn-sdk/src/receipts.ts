// Receipts.
//
// The node answers a transition with both forms (`zyn_submitSigned` ->
// `{ receipts, receipts_json }`):
// - `receipts_json`, version 1 (zynzapd/src/object_receipts.rs): `{ version:
//   1, items: [{ type: 'Spent', spent: ['<hex>'], created: [...] }] }`, keys
//   the Rust field names, amounts raw WAD integers as decimal strings. Read by
//   `parseReceiptsJson`, checked against `RECEIPT_V1`.
// - `receipts`, the Rust `Debug` text of `Vec<objectvm::Receipt>`: deprecated,
//   kept for nodes from before `receipts_json`. Read by `parseReceipts`, a
//   small, strict parser with size and depth limits.
// `receiptsOf(result)` takes the JSON when it is there and falls back to the
// text. Both give the same `Receipt` objects (test/receipts-json.test.ts holds
// them to `fixtures/receipts-v1.json`, which Rust writes). Anything either
// parser does not understand is a `ZynProtocolError`, never a guess.
//
// Conventions in the parsed form: a list of exactly 32 bytes becomes a 64-char
// hex string (a `Hash`); a decimal like `3.0` (`Fixed`'s `Debug`) becomes a
// `bigint` in WAD units; `Some(x)` becomes `x` and `None` becomes `null`.

import { ZynProtocolError, ZynRejected } from './errors.ts';
import { hex, WAD } from './bytes.ts';

export type ReceiptValue = string | number | bigint | boolean | null | ReceiptValue[] | Receipt;
export interface Receipt {
  /// The Rust variant or struct name: `Spent`, `Pooled`, `Refused`, `Checkpoint`.
  variant: string;
  /// Named fields; a tuple variant's fields are named `0`, `1`, ...
  fields: Record<string, ReceiptValue>;
}

const MAX_LEN = 4 * 1024 * 1024;
const MAX_DEPTH = 48;

class Parser {
  i = 0;
  readonly s: string;
  constructor(s: string) { this.s = s; }

  private fail(why: string): never {
    throw new ZynProtocolError(`receipts did not parse (${why} at ${this.i}): ${this.s.slice(Math.max(0, this.i - 20), this.i + 20)}`);
  }
  private ws() { while (this.i < this.s.length && /\s/.test(this.s[this.i])) this.i++; }
  private peek() { this.ws(); return this.s[this.i]; }
  private eat(c: string) { if (this.peek() !== c) this.fail(`expected ${c}`); this.i++; }

  end() { this.ws(); if (this.i !== this.s.length) this.fail('trailing text'); }

  value(depth: number): ReceiptValue {
    if (depth > MAX_DEPTH) this.fail('nested too deep');
    const c = this.peek();
    if (c === undefined) this.fail('unexpected end');
    if (c === '[') return this.list(depth);
    if (c === '(') return this.tuple(depth);
    if (c === '"') return this.string();
    if (c === '-' || (c >= '0' && c <= '9')) return this.number();
    if (/[A-Za-z_]/.test(c)) return this.named(depth);
    return this.fail(`unexpected ${c}`);
  }

  private number(): ReceiptValue {
    const m = /^-?\d+(?:\.\d+)?/.exec(this.s.slice(this.i, this.i + 80));
    if (!m) this.fail('bad number');
    this.i += m[0].length;
    const t = m[0];
    if (t.includes('.')) {
      const neg = t.startsWith('-');
      const [a, b] = t.replace('-', '').split('.');
      if (b.length > 18) this.fail('too many decimals');
      const v = BigInt(a) * WAD + BigInt(b.padEnd(18, '0'));
      return neg ? -v : v;
    }
    const n = BigInt(t);
    return n >= BigInt(Number.MIN_SAFE_INTEGER) && n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : n;
  }

  private string(): string {
    this.i++; // opening quote
    let out = '';
    for (;;) {
      if (this.i >= this.s.length) this.fail('unterminated string');
      const c = this.s[this.i++];
      if (c === '"') return out;
      if (c !== '\\') { out += c; continue; }
      const e = this.s[this.i++];
      switch (e) {
        case 'n': out += '\n'; break;
        case 'r': out += '\r'; break;
        case 't': out += '\t'; break;
        case '0': out += '\0'; break;
        case '\\': case '"': case "'": out += e; break;
        case 'u': {
          const m = /^\{([0-9a-fA-F]{1,6})\}/.exec(this.s.slice(this.i, this.i + 10));
          if (!m) this.fail('bad unicode escape');
          this.i += m[0].length;
          const cp = parseInt(m[1], 16);
          if (cp > 0x10ffff) this.fail('bad code point');
          out += String.fromCodePoint(cp);
          break;
        }
        default: this.fail('bad escape');
      }
    }
  }

  private list(depth: number): ReceiptValue {
    this.eat('[');
    const items: ReceiptValue[] = [];
    while (this.peek() !== ']') {
      items.push(this.value(depth + 1));
      if (this.peek() === ',') this.i++; else if (this.peek() !== ']') this.fail('expected , or ]');
    }
    this.i++;
    if (items.length === 32 && items.every((x) => typeof x === 'number' && x >= 0 && x <= 255)) {
      return hex(Uint8Array.from(items as number[]));
    }
    return items;
  }

  private tuple(depth: number): ReceiptValue {
    this.eat('(');
    const items: ReceiptValue[] = [];
    while (this.peek() !== ')') {
      items.push(this.value(depth + 1));
      if (this.peek() === ',') this.i++; else if (this.peek() !== ')') this.fail('expected , or )');
    }
    this.i++;
    return items;
  }

  private named(depth: number): ReceiptValue {
    const m = /^[A-Za-z_][A-Za-z0-9_]*/.exec(this.s.slice(this.i, this.i + 80));
    if (!m) this.fail('bad name');
    const name = m[0];
    this.i += name.length;
    if (name === 'true') return true;
    if (name === 'false') return false;
    if (name === 'None') return null;
    const next = this.peek();
    if (next === '{') {
      this.i++;
      const fields: Record<string, ReceiptValue> = {};
      while (this.peek() !== '}') {
        const f = /^[A-Za-z_][A-Za-z0-9_]*/.exec(this.s.slice(this.i, this.i + 80));
        if (!f) this.fail('expected a field name');
        this.i += f[0].length;
        this.eat(':');
        if (Object.hasOwn(fields, f[0])) this.fail('duplicate field');
        fields[f[0]] = this.value(depth + 1);
        if (this.peek() === ',') this.i++; else if (this.peek() !== '}') this.fail('expected , or }');
      }
      this.i++;
      return { variant: name, fields };
    }
    if (next === '(') {
      const items = this.tuple(depth + 1) as ReceiptValue[];
      if (name === 'Some' && items.length === 1) return items[0];
      return { variant: name, fields: Object.fromEntries(items.map((v, k) => [String(k), v])) };
    }
    return { variant: name, fields: {} };
  }
}

/// Parse the node's receipts string into receipts. Throws `ZynProtocolError`
/// on anything that is not a list of named values.
export function parseReceipts(text: unknown): Receipt[] {
  if (typeof text !== 'string') throw new ZynProtocolError('receipts is not a string');
  if (text.length > MAX_LEN) throw new ZynProtocolError('receipts are larger than the SDK will read');
  const p = new Parser(text);
  const v = p.value(0);
  p.end();
  if (!Array.isArray(v)) throw new ZynProtocolError('receipts is not a list');
  for (const r of v) {
    if (r === null || typeof r !== 'object' || Array.isArray(r) || typeof (r as Receipt).variant !== 'string') {
      throw new ZynProtocolError('a receipt is not a named value');
    }
  }
  return (v as Receipt[]).map(normalizeBytes);
}

/// The VM's refusals among these receipts.
export function refusals(receipts: Receipt[]): string[] {
  return receipts.filter((r) => r.variant === 'Refused').map((r) => String(r.fields['0']));
}

/// Throws `ZynRejected` if any receipt is a refusal; returns the receipts otherwise.
export function assertAccepted(receipts: Receipt[]): Receipt[] {
  const why = refusals(receipts);
  if (why.length) throw new ZynRejected(why.join('; '));
  return receipts;
}

/// Receipt variants the SDK knows by name: `objectvm::Receipt`. A test checks
/// this list against the Rust enum.
export const RECEIPT_VARIANTS = [
  'Minted', 'Spent', 'Deposited', 'Withdrawing', 'Registered', 'Settled', 'Listed', 'Delisted', 'Taken',
  'Pooled', 'Unpooled', 'Ordered', 'Claimed', 'Launched', 'Committed', 'FeesSet', 'CollectionRegistered',
  'Redeemed', 'CurveCreated', 'CurveTermsSet', 'CurveQuoteSet', 'SaleGated', 'DaoSet', 'DaoClock', 'PassSet',
  'Proposed', 'Voted', 'ZynTrackSet', 'TeamVoted', 'BuyersAllowed', 'SaleOpened', 'TicketsBought',
  'SaleClosed', 'DrawPosted', 'ItemsClaimed', 'OpenMintPosted', 'OpenTermsSet', 'VoucherCapSet',
  'VoucherPosted', 'SaleCreditFunded', 'CreditPosted', 'CreditRedeemed', 'BridgedRegistered',
  'DepositWaiting', 'Lent', 'WitnessBonded', 'BondReleased', 'Locked', 'Unlocked', 'WitnessSpent',
  'EquivocationClaimed', 'EquivocationPaid', 'BondBurned',
  'ProgramTermsSet', 'Deployed', 'Called', 'ProgramEvent', 'ProgramFailed', 'CallFailed', 'ProgramCharged', 'ProgramFunded',
  'ProgramUpgraded', 'CodeUploaded', 'Paid',
  'Refused', 'Sealed',
] as const;

// ---- receipts_json, version 1 ----------------------------------------------

type Kind1 = 'hash' | 'hashes' | 'amount' | 'int' | 'number' | 'bool' | 'string' | 'checkpoint' | 'bytes' | 'optHash';
const H = 'hash', HS = 'hashes', A = 'amount', N = 'number';

/// Every version-1 receipt's keys and what each holds. A test checks it
/// against `fixtures/receipts-v1.json`, and that against the Rust enum.
export const RECEIPT_V1: Readonly<Record<(typeof RECEIPT_VARIANTS)[number], Record<string, Kind1>>> = {
  Minted: { commitment: H, position: N }, Spent: { spent: HS, created: HS }, Deposited: { commitment: H, position: N },
  Withdrawing: { amount: A, destination: H }, Registered: { account: H }, Settled: { index: N, txid: H },
  Listed: { item: H }, Delisted: { item: H }, Taken: { item: H, created: HS },
  Pooled: { pool: H, shares: A, source: H }, Unpooled: { pool: H, source: H }, Ordered: { order: H },
  Claimed: { created: HS }, Launched: { token: H }, Committed: { commit: H }, FeesSet: { bridge_bps: N },
  CollectionRegistered: { asset: H }, Redeemed: { paid: A, source: H }, CurveCreated: { token: H },
  CurveTermsSet: { fee_bps: N, bond: A }, CurveQuoteSet: { quote: H, unit: 'int', bond: A },
  SaleGated: { collection: H, base: N }, DaoSet: { collection: H }, DaoClock: { height: N }, PassSet: { collection: H },
  Proposed: { collection: H, id: N }, Voted: { collection: H, id: N, items: N }, ZynTrackSet: { collection: H },
  TeamVoted: { collection: H, id: N, choice: N }, BuyersAllowed: { collection: H, added: N }, SaleOpened: { collection: H },
  TicketsBought: { first: H, count: N }, SaleClosed: { collection: H, tickets: N }, DrawPosted: { collection: H },
  ItemsClaimed: { created: HS }, OpenMintPosted: { collection: H, count: N },
  OpenTermsSet: { collection: H, listed_price: A, cap: N, unbacked_credit: 'bool' },
  VoucherCapSet: { collection: H, cap: N }, VoucherPosted: { first: H, count: N },
  SaleCreditFunded: { collection: H, budget: A }, CreditPosted: { key: H, amount: A }, CreditRedeemed: { amount: A },
  BridgedRegistered: { asset: H }, DepositWaiting: { key: H, amount: A }, Lent: { id: H },
  WitnessBonded: { witness: H, bond: A }, BondReleased: { witness: H }, Locked: { witness: H, notes: N },
  Unlocked: { notes: N }, WitnessSpent: { spent: HS, created: HS },
  EquivocationClaimed: { witness: H, claimed: A }, EquivocationPaid: { witness: H, paid: A },
  BondBurned: { witness: H, burned: A },
  ProgramTermsSet: { fee_asset: H, byte_price: A, cycle_price: A, max_cycles: N }, Deployed: { program: H, code: H },
  Called: { program: H, cycles: N, output: 'bytes', claims: HS }, ProgramEvent: { program: H, topic: H, data: 'bytes' },
  ProgramFailed: { program: H, code: N, message: 'bytes' }, CallFailed: { program: H, code: N, message: 'bytes' },
  ProgramCharged: { cycles: N, fee: A, refunds: HS }, ProgramFunded: { program: H, allowance: N },
  ProgramUpgraded: { program: H, code: H, admin: 'optHash' }, CodeUploaded: { code: H }, Paid: { id: H },
  Refused: { reason: 'string' }, Sealed: { checkpoint: 'checkpoint' },
};

const CHECKPOINT: Record<string, Kind1> = {
  chain_id: N, epoch: N, parent_root: H, state_root: H, intent_root: H, seq: N, intents: N, gross_volume: A,
};

const MAX_ITEMS = 4096;
const isHex32 = (v: unknown): v is string => typeof v === 'string' && /^[0-9a-f]{64}$/.test(v);
const isObj = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);
const bad = (why: string): never => { throw new ZynProtocolError(`receipts_json: ${why}`); };

function read1(kind: Kind1, v: unknown, where: string): ReceiptValue {
  switch (kind) {
    case 'hash': return isHex32(v) ? v : bad(`${where} is not a 32-byte hex id`);
    case 'hashes':
      if (!Array.isArray(v) || v.length > MAX_ITEMS || !v.every(isHex32)) bad(`${where} is not a list of ids`);
      return v as string[];
    case 'amount': case 'int': {
      if (typeof v !== 'string' || !/^-?\d{1,40}$/.test(v)) bad(`${where} is not an integer string`);
      const n = BigInt(v as string);
      // The Debug parser reads a Fixed as a bigint and any other integer as a
      // number when it is safe; the same here, so both forms agree.
      return kind === 'amount' ? n : n >= BigInt(Number.MIN_SAFE_INTEGER) && n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : n;
    }
    case 'number': return typeof v === 'number' && Number.isSafeInteger(v) && v >= 0 ? v : bad(`${where} is not a count`);
    case 'bool': return typeof v === 'boolean' ? v : bad(`${where} is not true or false`);
    case 'string': return typeof v === 'string' && v.length <= 4096 ? v : bad(`${where} is not a string`);
    case 'checkpoint': return { variant: 'Checkpoint', fields: fields1(CHECKPOINT, v, where) };
    // Bytes of any length as hex, and an optional id: the shapes a program's
    // receipts add. `parseReceipts` reads the Debug text into the same.
    case 'bytes': return typeof v === 'string' && v.length % 2 === 0 && v.length <= 2 * 64 * 1024 && /^[0-9a-f]*$/.test(v) ? v : bad(`${where} is not hex bytes`);
    case 'optHash': return v === null ? null : isHex32(v) ? v : bad(`${where} is not an id or null`);
  }
}

/// The Debug text prints bytes as a list of numbers (a 32-long one reads as
/// an id): give the `bytes` fields of the schema the JSON form's hex.
function normalizeBytes(r: Receipt): Receipt {
  const schema = (RECEIPT_V1 as Record<string, Record<string, Kind1>>)[r.variant];
  if (!schema || !Object.hasOwn(RECEIPT_V1, r.variant)) return r;
  for (const [k, kind] of Object.entries(schema)) {
    if (kind !== 'bytes') continue;
    const v = r.fields[k];
    if (Array.isArray(v) && v.every((x) => typeof x === 'number' && x >= 0 && x <= 255)) r.fields[k] = hex(Uint8Array.from(v as number[]));
  }
  return r;
}

function fields1(schema: Record<string, Kind1>, v: unknown, where: string): Record<string, ReceiptValue> {
  if (!isObj(v)) bad(`${where} is not an object`);
  const o = v as Record<string, unknown>;
  const keys = Object.keys(o).filter((k) => k !== 'type');
  if (keys.length !== Object.keys(schema).length || !keys.every((k) => k in schema)) bad(`${where} has keys ${keys.join(',')}`);
  const out: Record<string, ReceiptValue> = {};
  for (const [k, kind] of Object.entries(schema)) out[k] = read1(kind, o[k], `${where}.${k}`);
  return out;
}

/// Read `receipts_json`, version 1, into the same `Receipt` objects
/// `parseReceipts` gives for the `Debug` text: `Refused`'s reason and
/// `Sealed`'s checkpoint are field `0`, as in a tuple variant. A version or
/// a receipt type this SDK does not know is a `ZynProtocolError`.
export function parseReceiptsJson(value: unknown): Receipt[] {
  if (!isObj(value)) bad('not an object');
  const v = value as Record<string, unknown>;
  if (v.version !== 1) bad(`version ${String(v.version)} is not one this SDK reads`);
  if (!Array.isArray(v.items) || v.items.length > MAX_ITEMS) bad('items is not a list');
  return (v.items as unknown[]).map((item, i) => {
    if (!isObj(item) || typeof item.type !== 'string') return bad(`item ${i} has no type`);
    const schema = (RECEIPT_V1 as Record<string, Record<string, Kind1>>)[item.type];
    if (!schema || !Object.hasOwn(RECEIPT_V1, item.type)) return bad(`item ${i} is a ${item.type.slice(0, 40)}, which this SDK does not know`);
    const fields = fields1(schema, item, `item ${i}`);
    if (item.type === 'Refused') return { variant: 'Refused', fields: { 0: fields.reason } };
    if (item.type === 'Sealed') return { variant: 'Sealed', fields: { 0: fields.checkpoint } };
    return { variant: item.type, fields };
  });
}

/// A transition's receipts from a node's answer: `receipts_json` when the
/// node sends it, else the deprecated `Debug` text.
export function receiptsOf(result: unknown): Receipt[] {
  if (!isObj(result)) throw new ZynProtocolError('the result is not an object');
  if ('receipts_json' in result) return parseReceiptsJson(result.receipts_json);
  return parseReceipts(result.receipts);
}
