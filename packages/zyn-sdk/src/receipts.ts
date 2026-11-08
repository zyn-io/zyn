// Receipts.
//
// The node returns a transition's receipts as the Rust `Debug` rendering of
// `Vec<objectvm::Receipt>` inside a JSON string (`zyn_submitSigned` ->
// `{"receipts": "[Spent { spent: [[12, 3, ...]], created: [...] }]"}`). There
// is no structured form on the wire today, so this file parses `Debug`. It is
// deliberately a small, strict parser with size and depth limits, because it
// reads text from a server: anything it does not understand is a
// `ZynProtocolError`, never a guess.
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
  return v as Receipt[];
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
  'DepositWaiting', 'Lent', 'Refused', 'Sealed',
] as const;
