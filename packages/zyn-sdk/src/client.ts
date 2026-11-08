// A client for one node's JSON-RPC.
//
// The node reads its parameters from the top level of the request body
// (`{"jsonrpc":"2.0","id":..,"method":"zyn_claims","ids":"ab..,cd.."}`), not
// from `params`; `call` sends them that way. See docs/RPC.md.

import { hex, h32, ZynInputError, type Bytes32Like } from './bytes.ts';
import { accountOfSigner, signFrameBytes, type Signer } from './auth.ts';
import { ZynProtocolError, ZynRejected, ZynRpcError, ZynTransportError } from './errors.ts';
import { checkpointCeiling, EPOCH_CHECKPOINTS } from './checkpoints.ts';
import { DOOR_LIMITS, decodeOp, doorProblem, encodeOp, type Op } from './ops.ts';
import { assertAccepted, receiptsOf, type Receipt } from './receipts.ts';
import { claimId, orderId } from './ids.ts';
import type { Published } from './notes.ts';
import { describe, typedIntent, type Described, type TypedStruct } from './typed.ts';

export type FetchLike = (url: string, init: { method: string; headers: Record<string, string>; body: string; signal: AbortSignal; cache?: string; credentials?: string; referrerPolicy?: string }) => Promise<{ ok: boolean; status: number; headers: { get(n: string): string | null }; text(): Promise<string> }>;

export interface ClientOptions {
  /// The node's JSON-RPC URL, e.g. `http://127.0.0.1:8399`.
  url: string;
  /// The chain id you expect. Required: it is what gets signed, never what the
  /// node reports, and every `status()` is checked against it.
  chain: number;
  /// Largest epoch advance accepted between two observations of the node
  /// (default 10,000, about two days at 15-second epochs). A bigger jump is
  /// refused as implausible rather than signed over.
  maxEpochJump?: number;
  /// An epoch the chain cannot have passed yet, if you know one (for example
  /// from a block explorer). No epoch above it is ever accepted.
  epochCeiling?: number;
  /// A trusted reading of the chain's clock from outside the node: an epoch
  /// and the time (ms since the Unix epoch) it was true. When given, the
  /// ceiling grows from it rather than from the node's own first answer.
  trustedAnchor?: { epoch: number; atMs: number };
  /// Seconds an epoch takes at most (the node's `ZYN_EPOCH_SECS`; its default
  /// is 10, the runbook uses 15). Epochs can come faster than this when a
  /// burst of intents seals one early, which `epochSlack` absorbs. Default 10.
  epochSeconds?: number;
  /// Epochs allowed above the time-based ceiling. Default 2,000.
  epochSlack?: number;
  /// A checkpoint of the chain's clock (WAL-8): an epoch the chain had not
  /// passed at `atMs`. It can only tighten the bound: the one shipped for
  /// `chain` (`EPOCH_CHECKPOINTS`) always applies too. For a chain the SDK
  /// does not ship, it is the bound.
  checkpoint?: { epoch: string; atMs: number };
  /// Sign with no checkpoint, anchor or ceiling, trusting the node's first
  /// epoch. Only for a local devnet; without it `submit` refuses.
  trustFirstEpoch?: boolean;
  /// Clock for the ceiling; tests replace it.
  now?: () => number;
  timeoutMs?: number;
  /// Epochs a signature stays valid after the current one. Default 100.
  validityEpochs?: number;
  fetch?: FetchLike;
}

export interface Status {
  chain: number;
  epoch: number;
  seq: number;
  accounts: number;
  commitments: number;
  live: number;
  nullifiers: number;
  reconciled: boolean;
  state_root: string;
  [more: string]: unknown;
}

export interface SubmitResult {
  receipts: Receipt[];
  /// The intent's bytes as signed, hex (for correlating with a journal).
  intent: string;
  validUntilEpoch: bigint;
}

const RETRY_STATUS = new Set([429, 503]);
const isObj = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);

export class ZynClient {
  readonly url: string;
  readonly chain: number;
  readonly #maxJump: number;
  readonly #ceiling: number | undefined;
  #highest = -1;
  readonly #epochSecs: number;
  readonly #slack: number;
  readonly #now: () => number;
  readonly #anchor: { epoch: number; atMs: number } | undefined;
  readonly #checkpoints: { epoch: string; atMs: number }[];
  readonly #trustFirst: boolean;
  #first: { epoch: number; atMs: number } | undefined;
  readonly #timeout: number;
  readonly #validity: number;
  readonly #fetch: FetchLike;
  #seq = 0;

  constructor(o: ClientOptions) {
    let u: URL;
    try { u = new URL(o.url); } catch { throw new ZynInputError(`not a URL: ${String(o.url).slice(0, 80)}`); }
    if (u.protocol !== 'http:' && u.protocol !== 'https:') throw new ZynInputError('the node URL must be http or https');
    this.url = u.toString();
    if (!Number.isSafeInteger(o.chain) || o.chain < 0 || o.chain > 0xffff_ffff) throw new ZynInputError('chain is required: the chain id to sign for');
    this.chain = o.chain;
    const nonNeg = (v: number | undefined, what: string) => {
      if (v !== undefined && (!Number.isSafeInteger(v) || v < 0)) throw new ZynInputError(`${what} must be a non-negative safe integer`);
    };
    nonNeg(o.maxEpochJump, 'maxEpochJump');
    nonNeg(o.epochCeiling, 'epochCeiling');
    nonNeg(o.epochSlack, 'epochSlack');
    if (o.epochSeconds !== undefined && (!Number.isSafeInteger(o.epochSeconds) || o.epochSeconds < 1)) throw new ZynInputError('epochSeconds must be a positive integer');
    if (o.trustedAnchor) { nonNeg(o.trustedAnchor.epoch, 'trustedAnchor.epoch'); nonNeg(o.trustedAnchor.atMs, 'trustedAnchor.atMs'); }
    this.#maxJump = o.maxEpochJump ?? 10_000;
    this.#ceiling = o.epochCeiling;
    this.#epochSecs = o.epochSeconds ?? 10;
    this.#slack = o.epochSlack ?? 2_000;
    this.#now = o.now ?? Date.now;
    this.#anchor = o.trustedAnchor;
    this.#checkpoints = [EPOCH_CHECKPOINTS[o.chain], o.checkpoint].filter((c): c is { epoch: string; atMs: number } => c !== undefined);
    for (const c of this.#checkpoints) {
      try { checkpointCeiling(c, 0); } catch (e) { throw new ZynInputError((e as Error).message); }
    }
    this.#trustFirst = o.trustFirstEpoch === true;
    this.#timeout = o.timeoutMs ?? 15_000;
    this.#validity = o.validityEpochs ?? 100;
    if (!Number.isInteger(this.#validity) || this.#validity < 1 || this.#validity > DOOR_LIMITS.maxFrameWindowEpochs) {
      throw new ZynInputError(`validityEpochs must be 1 to ${DOOR_LIMITS.maxFrameWindowEpochs}`);
    }
    this.#fetch = o.fetch ?? (globalThis.fetch as unknown as FetchLike);
    if (typeof this.#fetch !== 'function') throw new ZynInputError('no fetch available; pass options.fetch');
  }

  /// One JSON-RPC call. `fields` go at the top level of the request, as the
  /// node reads them. Returns `result`; throws `ZynRpcError` for an `error`,
  /// `ZynProtocolError` for a malformed answer, `ZynTransportError` otherwise.
  async call<T = unknown>(method: string, fields: Record<string, unknown> = {}, opts: { write?: boolean } = {}): Promise<T> {
    const id = `zyn-sdk-${++this.#seq}-${Math.random().toString(36).slice(2, 10)}`;
    const body = JSON.stringify({ jsonrpc: '2.0', id, method, params: [], ...fields });
    let text = '';
    for (let attempt = 1; ; attempt++) {
      let res;
      try {
        res = await this.#fetch(this.url, {
          method: 'POST', headers: { 'content-type': 'text/plain;charset=UTF-8' }, body,
          signal: AbortSignal.timeout(this.#timeout), cache: 'no-store', credentials: 'omit', referrerPolicy: 'no-referrer',
        });
      } catch (e) {
        const timedOut = (e as Error)?.name === 'TimeoutError' || (e as Error)?.name === 'AbortError';
        throw new ZynTransportError(
          timedOut ? `no answer from ${method} in ${this.#timeout} ms${opts.write ? '; it may have been applied: check before resending' : ''}` : `could not reach the node: ${(e as Error)?.message ?? e}`,
          !!opts.write && timedOut,
        );
      }
      // The gateway turned the request away before the chain saw it: safe to resend, even a write.
      if (RETRY_STATUS.has(res.status) && attempt < 4) {
        const after = Number(res.headers.get('retry-after'));
        await new Promise((r) => setTimeout(r, after > 0 ? Math.min(after, 10) * 1000 : 250 * 2 ** (attempt - 1)));
        continue;
      }
      if (!res.ok) throw new ZynTransportError(`the node answered HTTP ${res.status}`);
      text = await res.text();
      break;
    }
    let json: unknown;
    try { json = JSON.parse(text); } catch { throw new ZynProtocolError(`${method}: the answer is not JSON`); }
    if (!isObj(json)) throw new ZynProtocolError(`${method}: the answer is not an object`);
    if (json.id !== id) throw new ZynProtocolError(`${method}: the node answered a different question`);
    if (json.error !== undefined) {
      const e = json.error;
      throw new ZynRpcError(isObj(e) && typeof e.message === 'string' ? e.message : `${method} was refused`, isObj(e) && typeof e.code === 'number' ? e.code : undefined);
    }
    if (!('result' in json)) throw new ZynProtocolError(`${method}: the answer has neither result nor error`);
    return json.result as T;
  }

  /// The highest epoch the chain can plausibly be at now, from wall-clock time:
  /// the trusted anchor (or the first epoch this client accepted) plus the
  /// epochs that time allows, plus slack, and never above `epochCeiling`.
  /// Undefined only before the first reading, with no anchor and no ceiling.
  #epochCeilingNow(): number | undefined {
    const from = this.#anchor ?? this.#first;
    const limits: number[] = [];
    if (this.#ceiling !== undefined) limits.push(this.#ceiling);
    if (from) limits.push(from.epoch + Math.floor(Math.max(0, this.#now() - from.atMs) / 1000 / this.#epochSecs) + this.#slack);
    for (const cp of this.#checkpoints) {
      const c = checkpointCeiling(cp, this.#now());
      limits.push(c > BigInt(Number.MAX_SAFE_INTEGER) ? Number.MAX_SAFE_INTEGER : Number(c));
    }
    return limits.length ? Math.min(...limits) : undefined;
  }

  // ---- public reads --------------------------------------------------------

  async status(): Promise<Status> {
    const s = await this.call<unknown>('zyn_status');
    if (!isObj(s) || !Number.isSafeInteger(s.chain) || !Number.isSafeInteger(s.epoch) || (s.epoch as number) < 0) {
      throw new ZynProtocolError('zyn_status: chain and epoch are not integers');
    }
    if (s.chain !== this.chain) {
      throw new ZynProtocolError(`wrong chain: expected ${this.chain}, the node is on ${String(s.chain)}`);
    }
    const epoch = s.epoch as number;
    const ceiling = this.#epochCeilingNow();
    if (ceiling !== undefined && epoch > ceiling) {
      throw new ZynProtocolError(`the node reports epoch ${epoch}, past what the clock allows (${ceiling}); refusing to trust it`);
    }
    if (this.#highest >= 0 && epoch > this.#highest + this.#maxJump) {
      throw new ZynProtocolError(`the node's epoch jumped from ${this.#highest} to ${epoch}; refusing to trust it`);
    }
    if (!this.#first) this.#first = { epoch, atMs: this.#now() };
    if (epoch > this.#highest) this.#highest = epoch;
    return s as unknown as Status;
  }

  /// Pools, curves, sales, fees: `zyn_market`. Shape is the node's; see docs/RPC.md.
  market<T = Record<string, unknown>>(): Promise<T> { return this.call<T>('zyn_market'); }

  /// Every published note and every nullifier: what a holder scans.
  async published(): Promise<Published> {
    const p = await this.call<unknown>('zyn_published');
    if (!isObj(p) || !Array.isArray(p.outputs) || !Array.isArray(p.nullifiers)) throw new ZynProtocolError('zyn_published: outputs and nullifiers are lists');
    for (const o of p.outputs) {
      if (!isObj(o) || typeof o.commitment !== 'string' || typeof o.epk !== 'string' || typeof o.ciphertext !== 'string') throw new ZynProtocolError('zyn_published: an output is malformed');
    }
    if (!p.nullifiers.every((n) => typeof n === 'string')) throw new ZynProtocolError('zyn_published: a nullifier is not a string');
    return p as unknown as Published;
  }

  /// The viewing key an account registered, or `null` if it has not (the node
  /// answers that with an error, which this turns into null).
  async viewingKey(account: Bytes32Like): Promise<Uint8Array | null> {
    try {
      const r = await this.call<unknown>('zyn_viewingKey', { account: hex(h32(account, 'account')) });
      if (!isObj(r) || typeof r.viewing !== 'string') throw new ZynProtocolError('zyn_viewingKey: no viewing key in the answer');
      return h32(r.viewing, 'viewing key');
    } catch (e) {
      if (e instanceof ZynRpcError && /not registered/.test(e.message)) return null;
      throw e;
    }
  }

  /// Claims by id (`claimId(source, k)`). Ids derive from a nonce only the
  /// owner holds, so there is no "claims for this account" query.
  async claims(ids: Bytes32Like[]): Promise<{ id: string; asset: string; amount: bigint }[]> {
    if (ids.length > 256) throw new ZynInputError('at most 256 ids per call');
    const rows = await this.call<unknown>('zyn_claims', { ids: ids.map((i) => hex(h32(i, 'id'))).join(',') });
    if (!Array.isArray(rows)) throw new ZynProtocolError('zyn_claims: not a list');
    return rows.map((r) => {
      if (!isObj(r) || typeof r.id !== 'string' || typeof r.asset !== 'string' || typeof r.amount !== 'string' || !/^-?\d+$/.test(r.amount)) {
        throw new ZynProtocolError('zyn_claims: a row is malformed');
      }
      return { id: r.id, asset: r.asset, amount: BigInt(r.amount) };
    });
  }

  // ---- writes --------------------------------------------------------------

  /// Sign `intent` with `signer` for the node's current epoch and submit it to
  /// the holders' door (`zyn_submitSigned`). Returns the receipts. A refusal
  /// by the VM throws `ZynRejected`; pass `{ throwOnRefusal: false }` to get
  /// the receipts instead. The chain id signed is the one you configured; the
  /// window counts from the highest epoch seen; `validUntilEpoch` overrides it.
  ///
  /// `review`, if given, is shown the intent's typed fields (S13: `typedIntent`,
  /// every field that changes the outcome, and the frame's expiry) just
  /// before signing; anything but `true` stops it with `ZynRejected` and
  /// nothing is signed.
  async submit(
    signer: Signer,
    intent: Op,
    o: { throwOnRefusal?: boolean; validUntilEpoch?: bigint | number; review?: (shown: Described, typed: TypedStruct) => boolean | Promise<boolean> } = {},
  ): Promise<SubmitResult> {
    // Encoded once, here: the review shows these bytes and these bytes are
    // signed, so nothing the caller holds can change between the two (WAL-11).
    const bytes = encodeOp(intent);
    // Nothing is signed over an epoch nothing outside the node bounds.
    if (!this.#checkpoints.length && !this.#anchor && this.#ceiling === undefined && !this.#trustFirst) {
      throw new ZynInputError(`no epoch checkpoint for chain ${this.chain}: pass checkpoint, trustedAnchor or epochCeiling (or trustFirstEpoch on a local devnet)`);
    }
    const problem = doorProblem(decodeOp(bytes));
    if (problem) throw new ZynInputError(`the node would refuse this: ${problem}`);
    const status = await this.status();
    // The window counts from the highest epoch seen, but never past the
    // clock's ceiling plus what the door takes: a node cannot walk it up.
    const ceiling = BigInt(this.#epochCeilingNow() ?? this.#highest);
    const base = BigInt(this.#highest) < ceiling ? BigInt(this.#highest) : ceiling;
    const latest = ceiling + BigInt(DOOR_LIMITS.maxFrameWindowEpochs);
    const validUntilEpoch = o.validUntilEpoch === undefined ? base + BigInt(this.#validity) : BigInt(o.validUntilEpoch);
    if (validUntilEpoch < BigInt(status.epoch) || validUntilEpoch > latest) {
      throw new ZynInputError(`validUntilEpoch must be between ${status.epoch} and ${latest}`);
    }
    if (o.review) {
      const typed = typedIntent(bytes.slice());
      const shown = describe(typed, { me: await accountOfSigner(signer), validUntilEpoch });
      if ((await o.review(shown, typed)) !== true) throw new ZynRejected('the holder did not approve the intent; nothing was signed');
    }
    const frame = await signFrameBytes(signer, { chain: this.chain, validUntilEpoch }, bytes);
    const result = await this.submitFrame(frame);
    if (o.throwOnRefusal !== false) assertAccepted(result);
    return { receipts: result, intent: hex(bytes), validUntilEpoch };
  }

  /// Submit an already signed frame. The node applies it synchronously, so the
  /// receipts come back in the same answer.
  async submitFrame(frame: Uint8Array): Promise<Receipt[]> {
    const r = await this.call<unknown>('zyn_submitSigned', { frame: hex(frame) }, { write: true });
    if (!isObj(r)) throw new ZynProtocolError('zyn_submitSigned: the result is not an object');
    return receiptsOf(r);
  }

  /// Poll `zyn_claims` until every id exists (an order's proceeds appear when
  /// its batch seals) or `timeoutMs` passes. Returns the claims found.
  async waitForClaims(ids: Bytes32Like[], o: { timeoutMs?: number; intervalMs?: number } = {}) {
    const deadline = Date.now() + (o.timeoutMs ?? 60_000);
    for (;;) {
      const rows = await this.claims(ids);
      if (rows.length >= ids.length || Date.now() >= deadline) return rows;
      await new Promise((r) => setTimeout(r, o.intervalMs ?? 1000));
    }
  }

  /// The claims an order will leave once its batch seals: `claimId(order, 0..2)`.
  static orderClaimIds(trader: Bytes32Like, nonce: Bytes32Like): Uint8Array[] {
    const order = orderId(trader, nonce);
    return [0, 1, 2].map((k) => claimId(order, k));
  }
}

