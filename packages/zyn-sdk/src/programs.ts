// Programs (`objectvm::programs`): ids, the guest codec, and the node's reads.
//
// A program is an rv32im ELF deployed with `build.Deploy` and called with
// `build.Call`. What a call can lose is exactly what it attaches; payments
// back to the caller are claims under `claimId(callSource(caller, nonce), k)`
// and payments to anyone else are claims under `payId(program, account, ref)`.
// See docs/PROGRAMS.md.

import { concat, h32, hex, unhex, utf8, ZynInputError, type Bytes32Like } from './bytes.ts';
import { ZynProtocolError } from './errors.ts';
import { claimId, id, leaf } from './ids.ts';
import { build, type Attachment, type Input, type Op, type Output } from './ops.ts';
import type { ZynClient } from './client.ts';
import { sha256 } from '@noble/hashes/sha2.js';

const B = (v: Bytes32Like, what = 'id') => h32(v, what);

/// The id of some code: `id("objectvm.program.code.v1", code)`.
export const codeHash = (code: Uint8Array): Uint8Array => id('objectvm.program.code.v1', code);

/// The `program` a `Call` into code `codeHash` names (`program::of_code`).
export const callProgram = (code: Bytes32Like): Uint8Array => leaf(utf8('zyn.program.code.v1'), B(code, 'code'));

/// Where a deploy lands: from the deployer (an account, or a creating
/// program) and its salt.
export const programAddress = (creator: Bytes32Like, salt: Bytes32Like): Uint8Array => id('objectvm.program.v1', B(creator), B(salt));

/// The asset `program` issues under `tag`.
export const programAsset = (program: Bytes32Like, tag: Bytes32Like): Uint8Array => id('objectvm.program.asset.v1', B(program), B(tag));

/// Where a call's payments to its signer are claimable.
export const callSource = (caller: Bytes32Like, nonce: Bytes32Like): Uint8Array => id('objectvm.program.call.v1', B(caller), B(nonce));

/// The claims a call may have left its signer, in order: `k` 0..n.
export const callClaims = (caller: Bytes32Like, nonce: Bytes32Like, n = 4): Uint8Array[] =>
  Array.from({ length: n }, (_, k) => claimId(callSource(caller, nonce), k));

/// Where what a call paid and did not use comes back: the unused cycle
/// budget, and when it failed everything but the cycles it burned. Claim `k`
/// is the `k`-th asset in byte order, at most 9.
export const refundSource = (caller: Bytes32Like, nonce: Bytes32Like): Uint8Array => id('objectvm.program.refund.v1', B(caller), B(nonce));

/// The refund claims a call may have left its signer.
export const refundClaims = (caller: Bytes32Like, nonce: Bytes32Like, n = 9): Uint8Array[] =>
  Array.from({ length: n }, (_, k) => claimId(refundSource(caller, nonce), k));

/// What a cycle budget costs up front at the chain's cycle price.
export function callFee(cyclePrice: bigint, maxCycles: number): bigint {
  return BigInt(maxCycles) * cyclePrice;
}

/// Where a program's payment to `account` under `reference` is claimable.
export const payId = (program: Bytes32Like, account: Bytes32Like, reference: Bytes32Like): Uint8Array =>
  id('objectvm.program.pay.v1', B(program), B(account), B(reference));

/// `sha256(name)`: the topic a program's `topic("name")` emits under.
export const topicOf = (name: string): Uint8Array => sha256(utf8(name));

// ---- the guest codec (programs/zyn-program/src/codec.rs) -----------------------

/// Builds a program's input: little-endian integers, 32-byte ids, and
/// u32-length-prefixed bytes, as `zyn_program::codec::Reader` reads them.
export class ProgramWriter {
  #parts: Uint8Array[] = [];
  u8(v: number): this { this.#parts.push(Uint8Array.of(v & 0xff)); return this; }
  u32(v: number): this { const b = new Uint8Array(4); new DataView(b.buffer).setUint32(0, v, true); this.#parts.push(b); return this; }
  u64(v: bigint | number): this { const b = new Uint8Array(8); new DataView(b.buffer).setBigUint64(0, BigInt(v), true); this.#parts.push(b); return this; }
  i128(v: bigint): this {
    if (v < -(1n << 127n) || v >= 1n << 127n) throw new ZynInputError('out of i128 range');
    const b = new Uint8Array(16);
    let x = BigInt.asUintN(128, v);
    for (let i = 0; i < 16; i++) { b[i] = Number(x & 0xffn); x >>= 8n; }
    this.#parts.push(b);
    return this;
  }
  hash(v: Bytes32Like): this { this.#parts.push(B(v)); return this; }
  raw(v: Uint8Array): this { this.#parts.push(v); return this; }
  bytes(v: Uint8Array): this { return this.u32(v.length).raw(v); }
  finish(): Uint8Array { return concat(...this.#parts); }
}

/// Reads a program's output the same way.
export class ProgramReader {
  #b: Uint8Array;
  #at = 0;
  constructor(b: Uint8Array) { this.#b = b; }
  get remaining(): number { return this.#b.length - this.#at; }
  take(n: number): Uint8Array {
    if (n < 0 || this.#at + n > this.#b.length) throw new ZynProtocolError('the program output is too short');
    const s = this.#b.subarray(this.#at, this.#at + n);
    this.#at += n;
    return s;
  }
  u8(): number { return this.take(1)[0]; }
  u32(): number { return new DataView(this.take(4).slice().buffer).getUint32(0, true); }
  u64(): bigint { return new DataView(this.take(8).slice().buffer).getBigUint64(0, true); }
  i128(): bigint {
    const s = this.take(16);
    let x = 0n;
    for (let i = 15; i >= 0; i--) x = (x << 8n) | BigInt(s[i]);
    return BigInt.asIntN(128, x);
  }
  hash(): Uint8Array { return Uint8Array.from(this.take(32)); }
  bytes(): Uint8Array { return Uint8Array.from(this.take(this.u32())); }
}

// ---- building ---------------------------------------------------------------------

export interface DeployArgs {
  deployer: Bytes32Like;
  code: Uint8Array;
  salt: Bytes32Like;
  nonce: Bytes32Like;
  /// Who may change the code; `null` makes it immutable from the start.
  /// Defaults to the deployer. It is an account in the program's record:
  /// the node does not serve it, but the operator and replicas read it.
  admin?: Bytes32Like | null;
  /// Storage bytes to buy (paid at the chain's byte price).
  allowance?: number;
  init?: Uint8Array;
  maxCycles?: number;
  /// When the chain charges: notes paying exactly `deployFee(...)`, and change.
  inputs?: Input[];
  change?: Output[];
  /// Send no bytes: the code is already uploaded under its hash.
  uploaded?: boolean;
}

export function deployOp(a: DeployArgs): Op<'Deploy'> {
  return build.Deploy({
    deployer: a.deployer,
    codeHash: codeHash(a.code),
    code: a.uploaded ? new Uint8Array() : a.code,
    salt: a.salt,
    admin: a.admin === undefined ? a.deployer : a.admin,
    allowance: BigInt(a.allowance ?? 16 * 1024),
    init: a.init ?? new Uint8Array(),
    nonce: a.nonce,
    maxCycles: BigInt(a.maxCycles ?? 5_000_000),
    inputs: a.inputs ?? [],
    change: a.change ?? [],
  });
}

/// What a deploy's bytes cost: code (when new), the allowance and the
/// record, at the chain's byte price, in WAD of the fee asset. Add
/// `callFee(cyclePrice, maxCycles)` for its init's cycle budget.
export function deployFee(byteprice: bigint, codeBytes: number, allowance: number, overhead = 256): bigint {
  return BigInt(codeBytes + allowance + overhead) * byteprice;
}

export interface CallArgs {
  caller: Bytes32Like;
  target: Bytes32Like;
  /// The code the target runs (`zyn_program`'s `code`): the call is signed for it.
  code: Bytes32Like;
  input?: Uint8Array;
  nonce: Bytes32Like;
  attach?: Attachment[];
  inputs?: Input[];
  change?: Output[];
  maxCycles?: number;
}

export function callOp(a: CallArgs): Op<'Call'> {
  return build.Call({
    caller: a.caller,
    program: callProgram(a.code),
    target: a.target,
    input: a.input ?? new Uint8Array(),
    attach: a.attach ?? [],
    nonce: a.nonce,
    maxCycles: BigInt(a.maxCycles ?? 5_000_000),
    inputs: a.inputs ?? [],
    change: a.change ?? [],
  });
}

// ---- reading ----------------------------------------------------------------------

export interface ProgramRecord {
  program: string;
  code: string;
  callProgram: string;
  /// Whether an admin can replace the code. The admin is not named.
  upgradable: boolean;
  createdByProgram: string | null;
  allowance: number;
  used: number;
  entries: number;
  balances: { asset: string; amount: bigint }[];
  issued: { asset: string; tag: string; supply: bigint }[];
}

export interface ProgramTerms {
  feeAsset: string;
  bytePrice: bigint;
  /// What one cycle costs: a call pays `maxCycles × cyclePrice` up front and
  /// gets the unused part back (`refundClaims`). Zero on a free devnet.
  cyclePrice: bigint;
  maxCycles: number;
  programOverhead: number;
  entryOverhead: number;
  maxCode: number;
  maxInput: number;
}

export interface ViewResult {
  output: Uint8Array;
  cycles: number;
}

export interface ProgramEvent {
  seq: number;
  epoch: number;
  program: string;
  topic: string;
  data: Uint8Array;
}

/// The program view failed: the program's status and what it said.
export class ProgramFailed extends Error {
  program: string;
  code: number;
  constructor(program: string, code: number, message: string) {
    super(message);
    this.name = 'ProgramFailed';
    this.program = program;
    this.code = code;
  }
}

const isObj = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);
const str = (v: unknown, what: string): string => {
  if (typeof v !== 'string') throw new ZynProtocolError(`${what}: not a string`);
  return v;
};
const num = (v: unknown, what: string): number => {
  if (typeof v !== 'number' || !Number.isSafeInteger(v)) throw new ZynProtocolError(`${what}: not a number`);
  return v;
};
const big = (v: unknown, what: string): bigint => {
  if (typeof v !== 'string' || !/^-?\d+$/.test(v)) throw new ZynProtocolError(`${what}: not a decimal`);
  return BigInt(v);
};

/// The node's program methods, checked.
export class Programs {
  private client: ZynClient;
  constructor(client: ZynClient) {
    this.client = client;
  }

  /// A program's public record, or `null` if there is none at `address`.
  async get(address: Bytes32Like): Promise<ProgramRecord | null> {
    const r = await this.client.call<unknown>('zyn_program', { program: hex(B(address, 'program')) });
    if (r === null) return null;
    if (!isObj(r)) throw new ZynProtocolError('zyn_program: not an object');
    const list = (v: unknown) => (Array.isArray(v) ? v : []);
    return {
      program: str(r.program, 'program'),
      code: str(r.code, 'code'),
      callProgram: str(r.call_program, 'call_program'),
      upgradable: (() => { if (typeof r.upgradable !== 'boolean') throw new ZynProtocolError('upgradable: not a flag'); return r.upgradable; })(),
      createdByProgram: r.created_by_program === null ? null : str(r.created_by_program, 'created_by_program'),
      allowance: num(r.allowance, 'allowance'),
      used: num(r.used, 'used'),
      entries: num(r.entries, 'entries'),
      balances: list(r.balances).map((b) => ({ asset: str((b as Record<string, unknown>).asset, 'asset'), amount: big((b as Record<string, unknown>).amount, 'amount') })),
      issued: list(r.issued).map((b) => {
        const o = b as Record<string, unknown>;
        return { asset: str(o.asset, 'asset'), tag: str(o.tag, 'tag'), supply: big(o.supply, 'supply') };
      }),
    };
  }

  /// The code at `hash`, so it can be checked against a build.
  async code(hash: Bytes32Like): Promise<Uint8Array | null> {
    const r = await this.client.call<unknown>('zyn_code', { code: hex(B(hash, 'code')) });
    if (r === null) return null;
    if (!isObj(r)) throw new ZynProtocolError('zyn_code: not an object');
    const bytes = unhex(str(r.bytes, 'bytes'));
    if (hex(codeHash(bytes)) !== hex(B(hash))) throw new ZynProtocolError('zyn_code: the bytes do not hash to the id asked for');
    return bytes;
  }

  /// What deploying costs, or `null` where programs are closed.
  async terms(): Promise<ProgramTerms | null> {
    const r = await this.client.call<unknown>('zyn_programTerms');
    if (r === null) return null;
    if (!isObj(r)) throw new ZynProtocolError('zyn_programTerms: not an object');
    return {
      feeAsset: str(r.fee_asset, 'fee_asset'),
      bytePrice: big(r.byte_price, 'byte_price'),
      cyclePrice: big(r.cycle_price, 'cycle_price'),
      maxCycles: num(r.max_cycles, 'max_cycles'),
      programOverhead: num(r.program_overhead, 'program_overhead'),
      entryOverhead: num(r.entry_overhead, 'entry_overhead'),
      maxCode: num(r.max_code, 'max_code'),
      maxInput: num(r.max_input, 'max_input'),
    };
  }

  /// Run a program read-only. Throws `ProgramFailed` if it fails.
  /// A view has no caller: the program sees the zero account.
  async view(address: Bytes32Like, input: Uint8Array = new Uint8Array(), opts: { maxCycles?: number } = {}): Promise<ViewResult> {
    const fields: Record<string, string> = { program: hex(B(address, 'program')), input: hex(input) };
    if (opts.maxCycles) fields.max_cycles = String(opts.maxCycles);
    const r = await this.client.call<unknown>('zyn_view', fields);
    if (!isObj(r)) throw new ZynProtocolError('zyn_view: not an object');
    if (isObj(r.failed)) throw new ProgramFailed(str(r.failed.program, 'program'), num(r.failed.code, 'code'), str(r.failed.message, 'message'));
    return { output: unhex(str(r.output, 'output')), cycles: num(r.cycles, 'cycles') };
  }

  /// A program's events after `afterSeq`, oldest first.
  async events(address: Bytes32Like, opts: { afterSeq?: number; topic?: Bytes32Like; limit?: number } = {}): Promise<ProgramEvent[]> {
    const fields: Record<string, string> = { program: hex(B(address, 'program')) };
    if (opts.afterSeq !== undefined) fields.after_seq = String(opts.afterSeq);
    if (opts.topic !== undefined) fields.topic = hex(B(opts.topic, 'topic'));
    if (opts.limit !== undefined) fields.limit = String(opts.limit);
    const r = await this.client.call<unknown>('zyn_programEvents', fields);
    if (!isObj(r) || !Array.isArray(r.events)) throw new ZynProtocolError('zyn_programEvents: no events list');
    return r.events.map((e) => {
      if (!isObj(e)) throw new ZynProtocolError('zyn_programEvents: a row is malformed');
      return { seq: num(e.seq, 'seq'), epoch: num(e.epoch, 'epoch'), program: str(e.program, 'program'), topic: str(e.topic, 'topic'), data: unhex(str(e.data, 'data')) };
    });
  }
}
