// src/bytes.ts
var te = new TextEncoder();
var utf8 = (s) => te.encode(s);
function hex(b) {
  let s = "";
  for (const x of b) s += x.toString(16).padStart(2, "0");
  return s;
}
function unhex(s) {
  if (typeof s !== "string" || s.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(s)) {
    throw new ZynInputError(`not hex: ${String(s).slice(0, 40)}`);
  }
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(s.slice(2 * i, 2 * i + 2), 16);
  return out;
}
function h32(v, what = "value") {
  const b = typeof v === "string" ? unhex(v) : v;
  if (!(b instanceof Uint8Array) || b.length !== 32) throw new ZynInputError(`${what} must be 32 bytes`);
  return b;
}
function concat(...parts) {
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
function u8(n) {
  if (!Number.isInteger(n) || n < 0 || n > 255) throw new ZynInputError(`u8 out of range: ${n}`);
  return Uint8Array.of(n);
}
function u16be(n) {
  if (!Number.isInteger(n) || n < 0 || n > 65535) throw new ZynInputError(`u16 out of range: ${n}`);
  const b = new Uint8Array(2);
  new DataView(b.buffer).setUint16(0, n, false);
  return b;
}
function whole(n, what) {
  if (typeof n === "bigint") return n;
  if (typeof n === "number" && Number.isSafeInteger(n)) return BigInt(n);
  throw new ZynInputError(`${what} must be a whole number`);
}
function u32be(n) {
  const v = whole(n, "u32");
  if (v < 0n || v > 0xffffffffn) throw new ZynInputError(`u32 out of range: ${n}`);
  const b = new Uint8Array(4);
  new DataView(b.buffer).setUint32(0, Number(v), false);
  return b;
}
function u64be(n) {
  const v = whole(n, "u64");
  if (v < 0n || v > 0xffffffffffffffffn) throw new ZynInputError(`u64 out of range: ${n}`);
  const b = new Uint8Array(8);
  new DataView(b.buffer).setBigUint64(0, v, false);
  return b;
}
function i128be(v) {
  if (typeof v !== "bigint" || v >= 1n << 127n || v < -(1n << 127n)) {
    throw new ZynInputError("an amount is outside what the ledger can hold");
  }
  let u = v < 0n ? (1n << 128n) + v : v;
  const out = new Uint8Array(16);
  for (let i = 15; i >= 0; i--) {
    out[i] = Number(u & 0xffn);
    u >>= 8n;
  }
  return out;
}
var WAD = 10n ** 18n;
function formatAmount(v) {
  const neg = v < 0n;
  const a = neg ? -v : v;
  const frac = (a % WAD).toString().padStart(18, "0").replace(/0+$/, "");
  return `${neg ? "-" : ""}${a / WAD}${frac ? "." + frac : ""}`;
}
var ZynInputError = class extends Error {
  name = "ZynInputError";
};

// node_modules/@noble/hashes/esm/utils.js
function isBytes(a) {
  return a instanceof Uint8Array || ArrayBuffer.isView(a) && a.constructor.name === "Uint8Array";
}
function abytes(b, ...lengths) {
  if (!isBytes(b))
    throw new Error("Uint8Array expected");
  if (lengths.length > 0 && !lengths.includes(b.length))
    throw new Error("Uint8Array expected of length " + lengths + ", got length=" + b.length);
}
function aexists(instance, checkFinished = true) {
  if (instance.destroyed)
    throw new Error("Hash instance has been destroyed");
  if (checkFinished && instance.finished)
    throw new Error("Hash#digest() has already been called");
}
function aoutput(out, instance) {
  abytes(out);
  const min = instance.outputLen;
  if (out.length < min) {
    throw new Error("digestInto() expects output buffer of length at least " + min);
  }
}
function clean(...arrays) {
  for (let i = 0; i < arrays.length; i++) {
    arrays[i].fill(0);
  }
}
function createView(arr) {
  return new DataView(arr.buffer, arr.byteOffset, arr.byteLength);
}
function rotr(word, shift) {
  return word << 32 - shift | word >>> shift;
}
function utf8ToBytes(str) {
  if (typeof str !== "string")
    throw new Error("string expected");
  return new Uint8Array(new TextEncoder().encode(str));
}
function toBytes(data) {
  if (typeof data === "string")
    data = utf8ToBytes(data);
  abytes(data);
  return data;
}
var Hash = class {
};
function createHasher(hashCons) {
  const hashC = (msg) => hashCons().update(toBytes(msg)).digest();
  const tmp = hashCons();
  hashC.outputLen = tmp.outputLen;
  hashC.blockLen = tmp.blockLen;
  hashC.create = () => hashCons();
  return hashC;
}

// node_modules/@noble/hashes/esm/_md.js
function setBigUint64(view, byteOffset, value, isLE) {
  if (typeof view.setBigUint64 === "function")
    return view.setBigUint64(byteOffset, value, isLE);
  const _32n = BigInt(32);
  const _u32_max = BigInt(4294967295);
  const wh = Number(value >> _32n & _u32_max);
  const wl = Number(value & _u32_max);
  const h = isLE ? 4 : 0;
  const l = isLE ? 0 : 4;
  view.setUint32(byteOffset + h, wh, isLE);
  view.setUint32(byteOffset + l, wl, isLE);
}
function Chi(a, b, c) {
  return a & b ^ ~a & c;
}
function Maj(a, b, c) {
  return a & b ^ a & c ^ b & c;
}
var HashMD = class extends Hash {
  constructor(blockLen, outputLen, padOffset, isLE) {
    super();
    this.finished = false;
    this.length = 0;
    this.pos = 0;
    this.destroyed = false;
    this.blockLen = blockLen;
    this.outputLen = outputLen;
    this.padOffset = padOffset;
    this.isLE = isLE;
    this.buffer = new Uint8Array(blockLen);
    this.view = createView(this.buffer);
  }
  update(data) {
    aexists(this);
    data = toBytes(data);
    abytes(data);
    const { view, buffer, blockLen } = this;
    const len = data.length;
    for (let pos = 0; pos < len; ) {
      const take = Math.min(blockLen - this.pos, len - pos);
      if (take === blockLen) {
        const dataView = createView(data);
        for (; blockLen <= len - pos; pos += blockLen)
          this.process(dataView, pos);
        continue;
      }
      buffer.set(data.subarray(pos, pos + take), this.pos);
      this.pos += take;
      pos += take;
      if (this.pos === blockLen) {
        this.process(view, 0);
        this.pos = 0;
      }
    }
    this.length += data.length;
    this.roundClean();
    return this;
  }
  digestInto(out) {
    aexists(this);
    aoutput(out, this);
    this.finished = true;
    const { buffer, view, blockLen, isLE } = this;
    let { pos } = this;
    buffer[pos++] = 128;
    clean(this.buffer.subarray(pos));
    if (this.padOffset > blockLen - pos) {
      this.process(view, 0);
      pos = 0;
    }
    for (let i = pos; i < blockLen; i++)
      buffer[i] = 0;
    setBigUint64(view, blockLen - 8, BigInt(this.length * 8), isLE);
    this.process(view, 0);
    const oview = createView(out);
    const len = this.outputLen;
    if (len % 4)
      throw new Error("_sha2: outputLen should be aligned to 32bit");
    const outLen = len / 4;
    const state = this.get();
    if (outLen > state.length)
      throw new Error("_sha2: outputLen bigger than state");
    for (let i = 0; i < outLen; i++)
      oview.setUint32(4 * i, state[i], isLE);
  }
  digest() {
    const { buffer, outputLen } = this;
    this.digestInto(buffer);
    const res = buffer.slice(0, outputLen);
    this.destroy();
    return res;
  }
  _cloneInto(to) {
    to || (to = new this.constructor());
    to.set(...this.get());
    const { blockLen, buffer, length, finished, destroyed, pos } = this;
    to.destroyed = destroyed;
    to.finished = finished;
    to.length = length;
    to.pos = pos;
    if (length % blockLen)
      to.buffer.set(buffer);
    return to;
  }
  clone() {
    return this._cloneInto();
  }
};
var SHA256_IV = /* @__PURE__ */ Uint32Array.from([
  1779033703,
  3144134277,
  1013904242,
  2773480762,
  1359893119,
  2600822924,
  528734635,
  1541459225
]);

// node_modules/@noble/hashes/esm/sha2.js
var SHA256_K = /* @__PURE__ */ Uint32Array.from([
  1116352408,
  1899447441,
  3049323471,
  3921009573,
  961987163,
  1508970993,
  2453635748,
  2870763221,
  3624381080,
  310598401,
  607225278,
  1426881987,
  1925078388,
  2162078206,
  2614888103,
  3248222580,
  3835390401,
  4022224774,
  264347078,
  604807628,
  770255983,
  1249150122,
  1555081692,
  1996064986,
  2554220882,
  2821834349,
  2952996808,
  3210313671,
  3336571891,
  3584528711,
  113926993,
  338241895,
  666307205,
  773529912,
  1294757372,
  1396182291,
  1695183700,
  1986661051,
  2177026350,
  2456956037,
  2730485921,
  2820302411,
  3259730800,
  3345764771,
  3516065817,
  3600352804,
  4094571909,
  275423344,
  430227734,
  506948616,
  659060556,
  883997877,
  958139571,
  1322822218,
  1537002063,
  1747873779,
  1955562222,
  2024104815,
  2227730452,
  2361852424,
  2428436474,
  2756734187,
  3204031479,
  3329325298
]);
var SHA256_W = /* @__PURE__ */ new Uint32Array(64);
var SHA256 = class extends HashMD {
  constructor(outputLen = 32) {
    super(64, outputLen, 8, false);
    this.A = SHA256_IV[0] | 0;
    this.B = SHA256_IV[1] | 0;
    this.C = SHA256_IV[2] | 0;
    this.D = SHA256_IV[3] | 0;
    this.E = SHA256_IV[4] | 0;
    this.F = SHA256_IV[5] | 0;
    this.G = SHA256_IV[6] | 0;
    this.H = SHA256_IV[7] | 0;
  }
  get() {
    const { A, B: B2, C, D, E, F: F2, G, H: H2 } = this;
    return [A, B2, C, D, E, F2, G, H2];
  }
  // prettier-ignore
  set(A, B2, C, D, E, F2, G, H2) {
    this.A = A | 0;
    this.B = B2 | 0;
    this.C = C | 0;
    this.D = D | 0;
    this.E = E | 0;
    this.F = F2 | 0;
    this.G = G | 0;
    this.H = H2 | 0;
  }
  process(view, offset) {
    for (let i = 0; i < 16; i++, offset += 4)
      SHA256_W[i] = view.getUint32(offset, false);
    for (let i = 16; i < 64; i++) {
      const W15 = SHA256_W[i - 15];
      const W2 = SHA256_W[i - 2];
      const s0 = rotr(W15, 7) ^ rotr(W15, 18) ^ W15 >>> 3;
      const s1 = rotr(W2, 17) ^ rotr(W2, 19) ^ W2 >>> 10;
      SHA256_W[i] = s1 + SHA256_W[i - 7] + s0 + SHA256_W[i - 16] | 0;
    }
    let { A, B: B2, C, D, E, F: F2, G, H: H2 } = this;
    for (let i = 0; i < 64; i++) {
      const sigma1 = rotr(E, 6) ^ rotr(E, 11) ^ rotr(E, 25);
      const T1 = H2 + sigma1 + Chi(E, F2, G) + SHA256_K[i] + SHA256_W[i] | 0;
      const sigma0 = rotr(A, 2) ^ rotr(A, 13) ^ rotr(A, 22);
      const T2 = sigma0 + Maj(A, B2, C) | 0;
      H2 = G;
      G = F2;
      F2 = E;
      E = D + T1 | 0;
      D = C;
      C = B2;
      B2 = A;
      A = T1 + T2 | 0;
    }
    A = A + this.A | 0;
    B2 = B2 + this.B | 0;
    C = C + this.C | 0;
    D = D + this.D | 0;
    E = E + this.E | 0;
    F2 = F2 + this.F | 0;
    G = G + this.G | 0;
    H2 = H2 + this.H | 0;
    this.set(A, B2, C, D, E, F2, G, H2);
  }
  roundClean() {
    clean(SHA256_W);
  }
  destroy() {
    this.set(0, 0, 0, 0, 0, 0, 0, 0);
    clean(this.buffer);
  }
};
var sha256 = /* @__PURE__ */ createHasher(() => new SHA256());

// src/ids.ts
function leaf(...parts) {
  return sha256(concat(Uint8Array.of(0), ...parts));
}
var id = (domain, ...parts) => leaf(utf8(domain), ...parts);
var VM_NAME = "objectvm";
var VM_VERSION = 1;
var vmId = (name = VM_NAME, version = VM_VERSION) => leaf(utf8("zyn.vm.v1"), utf8(name), u16be(version));
var namedProgram = (name) => leaf(utf8("zyn.program.named.v1"), u32be(name.length), utf8(name));
var PROGRAM_NAMES = [
  "private-transfer",
  "amm-swap",
  "add-liquidity",
  "remove-liquidity",
  "withdraw",
  "settle-exit",
  "register-viewing-key",
  "deposit",
  "place-offer",
  "cancel-offer",
  "take-offer",
  "claim",
  "launch-create",
  "launch-commit",
  "configure-fees",
  "register-collection",
  "mint-item",
  "redeem-item",
  "sale-open",
  "dao-configure",
  "dao",
  "sale-tickets",
  "sale-close",
  "sale-draw",
  "sale-claim",
  "sale-open-mint",
  "sale-mint",
  "sale-vouchers",
  "bridge-register",
  "lend-list",
  "lend-prices",
  "lend-supply",
  "lend-withdraw",
  "lend-open",
  "lend-repay",
  "lend-collateral",
  "lend-bid",
  "lend-insure",
  "curve-create",
  "curve-trade",
  "configure-curves",
  "route"
];
var PROGRAM = Object.freeze(
  Object.fromEntries(PROGRAM_NAMES.map((n) => [n, hex(namedProgram(n))]))
);
var ACCOUNT_DOMAIN = utf8("zyn.account.v1");
var accountOf = (publicKey) => sha256(concat(ACCOUNT_DOMAIN, Uint8Array.of(1), u32be(publicKey.length), publicKey));
var B = (v) => h32(v);
var orderId = (trader, nonce) => id("objectvm.order.v1", B(trader), B(nonce));
var claimId = (source, k) => id("objectvm.claim.v1", B(source), Uint8Array.of(k));
var DERIVE_DOMAIN = utf8("zyn.derive.v1");
var ADDRESS_SCOPE_V1 = concat(utf8("zynzap"), Uint8Array.of(0, 2));

// src/ops.ts
var H = "hash";
var F = "fixed";
var IN = "inputs";
var OUT = "outputs";
var OP_DEFS = {
  Spend: { tag: 2, program: "private-transfer", actor: "spender", fields: { inputs: IN, outputs: OUT }, split: ["inputs", "outputs"] },
  PlaceOffer: { tag: 3, program: "place-offer", actor: "seller", fields: { item: H, priceAsset: H, priceAmount: F, expiresAtEpoch: "u64" } },
  CancelOffer: { tag: 4, program: "cancel-offer", actor: "seller", fields: { item: H } },
  TakeOffer: { tag: 5, program: "take-offer", actor: "buyer", fields: { item: H, itemNullifier: H, payment: IN, outputs: OUT }, split: ["payment", "outputs"] },
  Withdraw: { tag: 7, program: "withdraw", actor: "holder", fields: { asset: H, amount: F, destination: H, inputs: IN, outputs: OUT }, split: ["inputs", "outputs"] },
  Register: { tag: 8, program: "register-viewing-key", actor: "account", fields: { viewing: H } },
  CreatePool: { tag: 10, program: "add-liquidity", actor: "provider", fields: { assetA: H, assetB: H, amountA: F, amountB: F, feeBps: "u32", nonce: H, inputs: IN, change: OUT } },
  AddLiquidity: { tag: 11, program: "add-liquidity", actor: "provider", fields: { pool: H, amountA: F, amountB: F, minShares: F, nonce: H, inputs: IN, change: OUT } },
  RemoveLiquidity: { tag: 12, program: "remove-liquidity", actor: "provider", fields: { pool: H, shares: F, minA: F, minB: F, nonce: H, inputs: IN, change: OUT } },
  Swap: { tag: 13, program: "amm-swap", actor: "trader", fields: { pool: H, sellA: "bool", amountIn: F, minOut: F, nonce: H, inputs: IN, change: OUT } },
  Claim: { tag: 14, program: "claim", actor: "owner", fields: { claims: "hashes", outputs: OUT } },
  CreateLaunch: { tag: 15, program: "launch-create", actor: "creator", fields: { nonce: H, quote: H, totalSupply: F, saleSupply: F, poolSupply: F, softCap: F, hardCap: F, poolBps: "u32", feeBps: "u32", closesAtEpoch: "u64", meta: H } },
  Commit: { tag: 16, program: "launch-commit", actor: "buyer", fields: { launch: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  Redeem: { tag: 20, program: "redeem-item", actor: "holder", fields: { asset: H, inputs: IN } },
  List: { tag: 21, program: "place-offer", actor: "seller", fields: { item: H, itemNullifier: H, priceAsset: H, priceAmount: F, expiresAtEpoch: "u64", nonce: H } },
  CreateCurve: { tag: 23, program: "curve-create", actor: "creator", fields: { nonce: H, quote: H, meta: H, inputs: IN, change: OUT } },
  CurveTrade: { tag: 24, program: "curve-trade", actor: "trader", fields: { token: H, buy: "bool", amountIn: F, minOut: F, nonce: H, inputs: IN, change: OUT } },
  Route: { tag: 53, program: "route", actor: "trader", fields: { hops: "hops", amountIn: F, minOut: F, nonce: H, inputs: IN, change: OUT } },
  BuyTickets: { tag: 27, program: "sale-tickets", actor: "buyer", fields: { collection: H, count: "u32", nonce: H, inputs: IN, change: OUT } },
  ClaimItems: { tag: 30, program: "sale-claim", actor: "buyer", fields: { collection: H, nonce: H, k: "u32", serials: "serials", proof: "proof", items: OUT, inputs: IN, change: OUT } },
  ClaimVoucherItems: { tag: 35, program: "sale-claim", actor: "buyer", fields: { collection: H, secret: H, k: "u32", serials: "serials", proof: "proof", items: OUT, inputs: IN, change: OUT } },
  MintOpen: { tag: 32, program: "sale-mint", actor: "buyer", fields: { collection: H, serial: "u32", proof: "proof", item: "output", nonce: H, inputs: IN, change: OUT } },
  FundSaleCredit: { tag: 65, program: "sale-tickets", actor: "funder", fields: { collection: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  RedeemCredit: { tag: 67, program: "sale-claim", actor: "buyer", fields: { collection: H, secret: H } },
  ClaimDeposit: { tag: 38, program: "claim", actor: "owner", fields: { secret: H, asset: H, output: "output" } },
  MemberPass: { tag: 57, program: "dao", actor: "holder", fields: { collection: H, item: H, pass: H } },
  Propose: { tag: 58, program: "dao", actor: "proposer", fields: { collection: H, item: H, text: H, pay: "pay" } },
  Vote: { tag: 59, program: "dao", actor: "voter", fields: { collection: H, proposal: "u32", choice: "u8", items: "hashes" } },
  ProposeZyn: { tag: 63, program: "dao", actor: "proposer", fields: { collection: H, item: H, text: H } },
  TeamVote: { tag: 64, program: "dao", actor: "team", fields: { collection: H, proposal: "u32", choice: "u8" } },
  LendSupply: { tag: 41, program: "lend-supply", actor: "lender", fields: { asset: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  LendWithdraw: { tag: 42, program: "lend-withdraw", actor: "lender", fields: { asset: H, shares: F, nonce: H, inputs: IN, change: OUT } },
  LendOpen: { tag: 43, program: "lend-open", actor: "borrower", fields: { collateralAsset: H, collateral: F, borrowAsset: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  LendRepay: { tag: 44, program: "lend-repay", actor: "borrower", fields: { position: H, amount: F, nonce: H, inputs: IN, change: OUT } },
  LendAddCollateral: { tag: 45, program: "lend-collateral", actor: "borrower", fields: { position: H, amount: F, inputs: IN, change: OUT } },
  LendRemoveCollateral: { tag: 46, program: "lend-collateral", actor: "borrower", fields: { position: H, amount: F, nonce: H } },
  LendBid: { tag: 47, program: "lend-bid", actor: "bidder", fields: { lot: H, pay: F, nonce: H, inputs: IN, change: OUT } },
  LendInsure: { tag: 51, program: "lend-insure", actor: "donor", fields: { asset: H, amount: F, inputs: IN, change: OUT } }
};
var OP_NAMES = Object.keys(OP_DEFS);
var build = Object.fromEntries(
  OP_NAMES.map((n) => [n, (fields) => {
    const op = { op: n, ...fields };
    encodeOp(op);
    return op;
  }])
);
var MAX_HOPS = 4;
var MAX_PROOF = 32;
function count(n, what) {
  if (n > 4294967295) throw new ZynInputError(`${what}: too many`);
  return u32be(n);
}
function encInput(i) {
  return concat(h32(i.commitment, "input commitment"), h32(i.nullifier, "input nullifier"));
}
function encOutput(o) {
  if (!o || !o.note || !o.enc) throw new ZynInputError("an output is {note, enc}");
  if (!(o.enc.ciphertext instanceof Uint8Array)) throw new ZynInputError("ciphertext must be bytes");
  return concat(
    h32(o.note.asset, "note asset"),
    i128be(o.note.amount),
    h32(o.note.owner, "note owner"),
    h32(o.note.nonce, "note nonce"),
    h32(o.enc.epk, "epk"),
    u32be(o.enc.ciphertext.length),
    o.enc.ciphertext
  );
}
function list(v, what) {
  if (!Array.isArray(v)) throw new ZynInputError(`${what} must be a list`);
  return v;
}
var encoders = {
  acct: (v, n) => h32(v, n),
  hash: (v, n) => h32(v, n),
  fixed: (v) => i128be(v),
  u8: (v) => u8(v),
  u32: (v) => u32be(v),
  u64: (v) => u64be(v),
  bool: (v) => {
    if (typeof v !== "boolean") throw new ZynInputError("a flag must be true or false");
    return u8(v ? 1 : 0);
  },
  inputs: (v, n) => {
    const l = list(v, n);
    return concat(count(l.length, n), ...l.map(encInput));
  },
  outputs: (v, n) => {
    const l = list(v, n);
    return concat(count(l.length, n), ...l.map(encOutput));
  },
  output: (v) => concat(u32be(1), encOutput(v)),
  hashes: (v, n) => {
    const l = list(v, n);
    return concat(count(l.length, n), ...l.map((x) => h32(x, n)));
  },
  serials: (v, n) => {
    const l = list(v, n);
    return concat(count(l.length, n), ...l.map((s) => u32be(s)));
  },
  proof: (v, n) => {
    const l = list(v, n);
    if (l.length > MAX_PROOF) throw new ZynInputError(`a proof has at most ${MAX_PROOF} steps`);
    return concat(count(l.length, n), ...l.map((s) => concat(h32(s.sibling, "sibling"), u8(s.nodeIsRight ? 1 : 0))));
  },
  hops: (v, n) => {
    const l = list(v, n);
    if (l.length < 1 || l.length > MAX_HOPS) throw new ZynInputError(`a route has 1 to ${MAX_HOPS} hops`);
    return concat(u8(l.length), ...l.map((h) => {
      switch (h?.kind) {
        case "pool":
          return concat(u8(0), h32(h.pool, "pool"), u8(h.sellA ? 1 : 0));
        case "curveSell":
          return concat(u8(1), h32(h.token, "token"));
        case "curveBuy":
          return concat(u8(2), h32(h.token, "token"));
        default:
          throw new ZynInputError("a hop is pool, curveSell or curveBuy");
      }
    }));
  },
  pay: (v) => v === null || v === void 0 ? u8(0) : concat(u8(1), h32(v.asset, "payment asset"), i128be(v.amount), h32(v.to, "payment recipient"))
};
function encodeOp(op) {
  const def = OP_DEFS[op?.op];
  if (!def) throw new ZynInputError(`not a user-facing op: ${String(op?.op)}`);
  const o = op;
  const program = o.program === void 0 ? PROGRAM[def.program] : o.program;
  const parts = [u8(def.tag), h32(o[def.actor], def.actor), h32(program, "program")];
  const names = Object.keys(def.fields);
  const known = /* @__PURE__ */ new Set(["op", "program", def.actor, ...names]);
  for (const k of Object.keys(o)) if (!known.has(k)) throw new ZynInputError(`${op.op} has no field ${k}`);
  const body = def.split ? names.slice(0, -2) : names;
  const enc = (name) => {
    if (!(name in o) || o[name] === void 0) throw new ZynInputError(`${op.op} needs ${name}`);
    return encoders[def.fields[name]](o[name], name);
  };
  for (const name of body) parts.push(enc(name));
  if (def.split) {
    const [a, b] = def.split;
    const la = list(o[a], a), lb = list(o[b], b);
    parts.push(count(la.length, a), count(lb.length, b));
    for (const x of la) parts.push(encInput(x));
    for (const x of lb) parts.push(encOutput(x));
  }
  return concat(...parts);
}
function authorities(op) {
  const def = OP_DEFS[op.op];
  if (!def) throw new ZynInputError("not a user-facing op");
  return [h32(op[def.actor], def.actor)];
}
var DOOR_LIMITS = Object.freeze({
  maxCiphertextBytes: 144,
  maxFrameWindowEpochs: 1440,
  intentsPerAccountPerEpoch: 12,
  maxListingPrice: 10n ** 15n * 10n ** 18n
});
function doorProblem(op) {
  const def = OP_DEFS[op.op];
  if (!def) return "not a user-facing op";
  const o = op;
  for (const [name, kind] of Object.entries(def.fields)) {
    const outs = kind === "outputs" ? o[name] : kind === "output" ? [o[name]] : [];
    for (const out of outs) {
      if (out?.enc?.ciphertext && out.enc.ciphertext.length > DOOR_LIMITS.maxCiphertextBytes) {
        return `a note's ciphertext is at most ${DOOR_LIMITS.maxCiphertextBytes} bytes`;
      }
    }
  }
  if ((op.op === "List" || op.op === "PlaceOffer") && o.priceAmount > DOOR_LIMITS.maxListingPrice) {
    return "a listing's price is at most 10^15 whole units";
  }
  return null;
}

// src/auth.ts
var AUTH_DOMAIN = utf8("zyn.auth.v1");
var FRAME_MAGIC = utf8("ZYNAUTH1");
var FRAME_SIGNED = 1;
var SCHEME_ED25519 = 1;
function signingPayload(envelope, intent) {
  const bytes = intent instanceof Uint8Array ? intent : encodeOp(intent);
  return concat(
    AUTH_DOMAIN,
    u8(SCHEME_ED25519),
    u32be(envelope.chain),
    vmId(),
    u64be(envelope.validUntilEpoch),
    u32be(bytes.length),
    bytes
  );
}
async function signFrame(signer, envelope, intent) {
  const bytes = encodeOp(intent);
  const pub = await signer.publicKey();
  if (pub.length !== 32) throw new ZynInputError("signer returned a public key that is not 32 bytes");
  const account = accountOf(pub);
  const need = authorities(intent);
  if (!need.every((a) => a.length === account.length && a.every((x, i) => x === account[i]))) {
    throw new ZynInputError("this intent acts for a different account than the signer controls");
  }
  const sig = await signer.sign(signingPayload(envelope, bytes));
  if (sig.length !== 64) throw new ZynInputError("signer returned a signature that is not 64 bytes");
  return concat(
    FRAME_MAGIC,
    u8(FRAME_SIGNED),
    u32be(envelope.chain),
    vmId(),
    u64be(envelope.validUntilEpoch),
    u8(1),
    u8(SCHEME_ED25519),
    pub,
    sig,
    u32be(bytes.length),
    bytes
  );
}

// src/errors.ts
var ZynError = class extends Error {
  name = "ZynError";
};
var ZynTransportError = class extends ZynError {
  name = "ZynTransportError";
  /// True when a write may still have reached the chain (a timeout). Do not
  /// resend without checking: the holder may trade twice.
  mayHaveApplied;
  constructor(message, mayHaveApplied = false) {
    super(message);
    this.mayHaveApplied = mayHaveApplied;
  }
};
var ZynProtocolError = class extends ZynError {
  name = "ZynProtocolError";
};
var ZynRpcError = class extends ZynError {
  name = "ZynRpcError";
  code;
  constructor(message, code) {
    super(message);
    this.code = code;
  }
};
var ZynRejected = class extends ZynError {
  name = "ZynRejected";
  reason;
  constructor(reason) {
    super(`the chain refused: ${reason}`);
    this.reason = reason;
  }
};

// src/receipts.ts
var MAX_LEN = 4 * 1024 * 1024;
var MAX_DEPTH = 48;
var Parser = class {
  i = 0;
  s;
  constructor(s) {
    this.s = s;
  }
  fail(why) {
    throw new ZynProtocolError(`receipts did not parse (${why} at ${this.i}): ${this.s.slice(Math.max(0, this.i - 20), this.i + 20)}`);
  }
  ws() {
    while (this.i < this.s.length && /\s/.test(this.s[this.i])) this.i++;
  }
  peek() {
    this.ws();
    return this.s[this.i];
  }
  eat(c) {
    if (this.peek() !== c) this.fail(`expected ${c}`);
    this.i++;
  }
  end() {
    this.ws();
    if (this.i !== this.s.length) this.fail("trailing text");
  }
  value(depth) {
    if (depth > MAX_DEPTH) this.fail("nested too deep");
    const c = this.peek();
    if (c === void 0) this.fail("unexpected end");
    if (c === "[") return this.list(depth);
    if (c === "(") return this.tuple(depth);
    if (c === '"') return this.string();
    if (c === "-" || c >= "0" && c <= "9") return this.number();
    if (/[A-Za-z_]/.test(c)) return this.named(depth);
    return this.fail(`unexpected ${c}`);
  }
  number() {
    const m = /^-?\d+(?:\.\d+)?/.exec(this.s.slice(this.i, this.i + 80));
    if (!m) this.fail("bad number");
    this.i += m[0].length;
    const t = m[0];
    if (t.includes(".")) {
      const neg = t.startsWith("-");
      const [a, b] = t.replace("-", "").split(".");
      if (b.length > 18) this.fail("too many decimals");
      const v = BigInt(a) * WAD + BigInt(b.padEnd(18, "0"));
      return neg ? -v : v;
    }
    const n = BigInt(t);
    return n >= BigInt(Number.MIN_SAFE_INTEGER) && n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : n;
  }
  string() {
    this.i++;
    let out = "";
    for (; ; ) {
      if (this.i >= this.s.length) this.fail("unterminated string");
      const c = this.s[this.i++];
      if (c === '"') return out;
      if (c !== "\\") {
        out += c;
        continue;
      }
      const e = this.s[this.i++];
      switch (e) {
        case "n":
          out += "\n";
          break;
        case "r":
          out += "\r";
          break;
        case "t":
          out += "	";
          break;
        case "0":
          out += "\0";
          break;
        case "\\":
        case '"':
        case "'":
          out += e;
          break;
        case "u": {
          const m = /^\{([0-9a-fA-F]{1,6})\}/.exec(this.s.slice(this.i, this.i + 10));
          if (!m) this.fail("bad unicode escape");
          this.i += m[0].length;
          const cp = parseInt(m[1], 16);
          if (cp > 1114111) this.fail("bad code point");
          out += String.fromCodePoint(cp);
          break;
        }
        default:
          this.fail("bad escape");
      }
    }
  }
  list(depth) {
    this.eat("[");
    const items = [];
    while (this.peek() !== "]") {
      items.push(this.value(depth + 1));
      if (this.peek() === ",") this.i++;
      else if (this.peek() !== "]") this.fail("expected , or ]");
    }
    this.i++;
    if (items.length === 32 && items.every((x) => typeof x === "number" && x >= 0 && x <= 255)) {
      return hex(Uint8Array.from(items));
    }
    return items;
  }
  tuple(depth) {
    this.eat("(");
    const items = [];
    while (this.peek() !== ")") {
      items.push(this.value(depth + 1));
      if (this.peek() === ",") this.i++;
      else if (this.peek() !== ")") this.fail("expected , or )");
    }
    this.i++;
    return items;
  }
  named(depth) {
    const m = /^[A-Za-z_][A-Za-z0-9_]*/.exec(this.s.slice(this.i, this.i + 80));
    if (!m) this.fail("bad name");
    const name = m[0];
    this.i += name.length;
    if (name === "true") return true;
    if (name === "false") return false;
    if (name === "None") return null;
    const next = this.peek();
    if (next === "{") {
      this.i++;
      const fields = {};
      while (this.peek() !== "}") {
        const f = /^[A-Za-z_][A-Za-z0-9_]*/.exec(this.s.slice(this.i, this.i + 80));
        if (!f) this.fail("expected a field name");
        this.i += f[0].length;
        this.eat(":");
        if (Object.hasOwn(fields, f[0])) this.fail("duplicate field");
        fields[f[0]] = this.value(depth + 1);
        if (this.peek() === ",") this.i++;
        else if (this.peek() !== "}") this.fail("expected , or }");
      }
      this.i++;
      return { variant: name, fields };
    }
    if (next === "(") {
      const items = this.tuple(depth + 1);
      if (name === "Some" && items.length === 1) return items[0];
      return { variant: name, fields: Object.fromEntries(items.map((v, k) => [String(k), v])) };
    }
    return { variant: name, fields: {} };
  }
};
function parseReceipts(text) {
  if (typeof text !== "string") throw new ZynProtocolError("receipts is not a string");
  if (text.length > MAX_LEN) throw new ZynProtocolError("receipts are larger than the SDK will read");
  const p = new Parser(text);
  const v = p.value(0);
  p.end();
  if (!Array.isArray(v)) throw new ZynProtocolError("receipts is not a list");
  for (const r of v) {
    if (r === null || typeof r !== "object" || Array.isArray(r) || typeof r.variant !== "string") {
      throw new ZynProtocolError("a receipt is not a named value");
    }
  }
  return v;
}
function refusals(receipts) {
  return receipts.filter((r) => r.variant === "Refused").map((r) => String(r.fields["0"]));
}
function assertAccepted(receipts) {
  const why = refusals(receipts);
  if (why.length) throw new ZynRejected(why.join("; "));
  return receipts;
}

// src/notes.ts
var NOTE_NONCE = utf8("zyn.note.v1\0");

// src/client.ts
var RETRY_STATUS = /* @__PURE__ */ new Set([429, 503]);
var isObj = (v) => typeof v === "object" && v !== null && !Array.isArray(v);
var ZynClient = class {
  url;
  chain;
  #maxJump;
  #ceiling;
  #highest = -1;
  #timeout;
  #validity;
  #fetch;
  #seq = 0;
  constructor(o) {
    let u;
    try {
      u = new URL(o.url);
    } catch {
      throw new ZynInputError(`not a URL: ${String(o.url).slice(0, 80)}`);
    }
    if (u.protocol !== "http:" && u.protocol !== "https:") throw new ZynInputError("the node URL must be http or https");
    this.url = u.toString();
    if (!Number.isSafeInteger(o.chain) || o.chain < 0 || o.chain > 4294967295) throw new ZynInputError("chain is required: the chain id to sign for");
    this.chain = o.chain;
    this.#maxJump = o.maxEpochJump ?? 1e4;
    this.#ceiling = o.epochCeiling;
    this.#timeout = o.timeoutMs ?? 15e3;
    this.#validity = o.validityEpochs ?? 100;
    if (!Number.isInteger(this.#validity) || this.#validity < 1 || this.#validity > DOOR_LIMITS.maxFrameWindowEpochs) {
      throw new ZynInputError(`validityEpochs must be 1 to ${DOOR_LIMITS.maxFrameWindowEpochs}`);
    }
    this.#fetch = o.fetch ?? globalThis.fetch;
    if (typeof this.#fetch !== "function") throw new ZynInputError("no fetch available; pass options.fetch");
  }
  /// One JSON-RPC call. `fields` go at the top level of the request, as the
  /// node reads them. Returns `result`; throws `ZynRpcError` for an `error`,
  /// `ZynProtocolError` for a malformed answer, `ZynTransportError` otherwise.
  async call(method, fields = {}, opts = {}) {
    const id2 = `zyn-sdk-${++this.#seq}-${Math.random().toString(36).slice(2, 10)}`;
    const body = JSON.stringify({ jsonrpc: "2.0", id: id2, method, params: [], ...fields });
    let text = "";
    for (let attempt = 1; ; attempt++) {
      let res;
      try {
        res = await this.#fetch(this.url, {
          method: "POST",
          headers: { "content-type": "text/plain;charset=UTF-8" },
          body,
          signal: AbortSignal.timeout(this.#timeout),
          cache: "no-store",
          credentials: "omit",
          referrerPolicy: "no-referrer"
        });
      } catch (e) {
        const timedOut = e?.name === "TimeoutError" || e?.name === "AbortError";
        throw new ZynTransportError(
          timedOut ? `no answer from ${method} in ${this.#timeout} ms${opts.write ? "; it may have been applied: check before resending" : ""}` : `could not reach the node: ${e?.message ?? e}`,
          !!opts.write && timedOut
        );
      }
      if (RETRY_STATUS.has(res.status) && attempt < 4) {
        const after = Number(res.headers.get("retry-after"));
        await new Promise((r) => setTimeout(r, after > 0 ? Math.min(after, 10) * 1e3 : 250 * 2 ** (attempt - 1)));
        continue;
      }
      if (!res.ok) throw new ZynTransportError(`the node answered HTTP ${res.status}`);
      text = await res.text();
      break;
    }
    let json;
    try {
      json = JSON.parse(text);
    } catch {
      throw new ZynProtocolError(`${method}: the answer is not JSON`);
    }
    if (!isObj(json)) throw new ZynProtocolError(`${method}: the answer is not an object`);
    if (json.id !== id2) throw new ZynProtocolError(`${method}: the node answered a different question`);
    if (json.error !== void 0) {
      const e = json.error;
      throw new ZynRpcError(isObj(e) && typeof e.message === "string" ? e.message : `${method} was refused`, isObj(e) && typeof e.code === "number" ? e.code : void 0);
    }
    if (!("result" in json)) throw new ZynProtocolError(`${method}: the answer has neither result nor error`);
    return json.result;
  }
  // ---- public reads --------------------------------------------------------
  async status() {
    const s = await this.call("zyn_status");
    if (!isObj(s) || !Number.isSafeInteger(s.chain) || !Number.isSafeInteger(s.epoch) || s.epoch < 0) {
      throw new ZynProtocolError("zyn_status: chain and epoch are not integers");
    }
    if (s.chain !== this.chain) {
      throw new ZynProtocolError(`wrong chain: expected ${this.chain}, the node is on ${String(s.chain)}`);
    }
    const epoch = s.epoch;
    if (this.#highest < 0 && this.#ceiling !== void 0 && epoch > this.#ceiling) {
      throw new ZynProtocolError(`the node reports epoch ${epoch}, past the ceiling ${this.#ceiling}`);
    }
    if (this.#highest >= 0 && epoch > this.#highest + this.#maxJump) {
      throw new ZynProtocolError(`the node's epoch jumped from ${this.#highest} to ${epoch}; refusing to trust it`);
    }
    if (epoch > this.#highest) this.#highest = epoch;
    return s;
  }
  /// Pools, curves, sales, fees: `zyn_market`. Shape is the node's; see docs/RPC.md.
  market() {
    return this.call("zyn_market");
  }
  /// Every published note and every nullifier: what a holder scans.
  async published() {
    const p = await this.call("zyn_published");
    if (!isObj(p) || !Array.isArray(p.outputs) || !Array.isArray(p.nullifiers)) throw new ZynProtocolError("zyn_published: outputs and nullifiers are lists");
    for (const o of p.outputs) {
      if (!isObj(o) || typeof o.commitment !== "string" || typeof o.epk !== "string" || typeof o.ciphertext !== "string") throw new ZynProtocolError("zyn_published: an output is malformed");
    }
    if (!p.nullifiers.every((n) => typeof n === "string")) throw new ZynProtocolError("zyn_published: a nullifier is not a string");
    return p;
  }
  /// The viewing key an account registered, or `null` if it has not (the node
  /// answers that with an error, which this turns into null).
  async viewingKey(account) {
    try {
      const r = await this.call("zyn_viewingKey", { account: hex(h32(account, "account")) });
      if (!isObj(r) || typeof r.viewing !== "string") throw new ZynProtocolError("zyn_viewingKey: no viewing key in the answer");
      return h32(r.viewing, "viewing key");
    } catch (e) {
      if (e instanceof ZynRpcError && /not registered/.test(e.message)) return null;
      throw e;
    }
  }
  /// Claims by id (`claimId(source, k)`). Ids derive from a nonce only the
  /// owner holds, so there is no "claims for this account" query.
  async claims(ids2) {
    if (ids2.length > 256) throw new ZynInputError("at most 256 ids per call");
    const rows = await this.call("zyn_claims", { ids: ids2.map((i) => hex(h32(i, "id"))).join(",") });
    if (!Array.isArray(rows)) throw new ZynProtocolError("zyn_claims: not a list");
    return rows.map((r) => {
      if (!isObj(r) || typeof r.id !== "string" || typeof r.asset !== "string" || typeof r.amount !== "string" || !/^-?\d+$/.test(r.amount)) {
        throw new ZynProtocolError("zyn_claims: a row is malformed");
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
  async submit(signer, intent, o = {}) {
    const problem = doorProblem(intent);
    if (problem) throw new ZynInputError(`the node would refuse this: ${problem}`);
    const status = await this.status();
    const base = BigInt(this.#highest);
    const latest = base + BigInt(DOOR_LIMITS.maxFrameWindowEpochs);
    const validUntilEpoch = o.validUntilEpoch === void 0 ? base + BigInt(this.#validity) : BigInt(o.validUntilEpoch);
    if (validUntilEpoch < BigInt(status.epoch) || validUntilEpoch > latest) {
      throw new ZynInputError(`validUntilEpoch must be between ${status.epoch} and ${latest}`);
    }
    const frame = await signFrame(signer, { chain: this.chain, validUntilEpoch }, intent);
    const result = await this.submitFrame(frame);
    if (o.throwOnRefusal !== false) assertAccepted(result);
    return { receipts: result, intent: hex(encodeOp(intent)), validUntilEpoch };
  }
  /// Submit an already signed frame. The node applies it synchronously, so the
  /// receipts come back in the same answer.
  async submitFrame(frame) {
    const r = await this.call("zyn_submitSigned", { frame: hex(frame) }, { write: true });
    if (!isObj(r)) throw new ZynProtocolError("zyn_submitSigned: the result is not an object");
    return parseReceipts(r.receipts);
  }
  /// Poll `zyn_claims` until every id exists (an order's proceeds appear when
  /// its batch seals) or `timeoutMs` passes. Returns the claims found.
  async waitForClaims(ids2, o = {}) {
    const deadline = Date.now() + (o.timeoutMs ?? 6e4);
    for (; ; ) {
      const rows = await this.claims(ids2);
      if (rows.length >= ids2.length || Date.now() >= deadline) return rows;
      await new Promise((r) => setTimeout(r, o.intervalMs ?? 1e3));
    }
  }
  /// The claims an order will leave once its batch seals: `claimId(order, 0..2)`.
  static orderClaimIds(trader, nonce) {
    const order = orderId(trader, nonce);
    return [0, 1, 2].map((k) => claimId(order, k));
  }
};

// src/nap.ts
var NapConnect = class {
  provider;
  session = null;
  constructor(provider) {
    if (!provider || typeof provider.request !== "function") throw new TypeError("not a Nap provider");
    this.provider = provider;
  }
  /// Must be called from a click: Nap's window is a popup.
  async connect(network) {
    const s = await this.provider.request({ method: "nap_connect", params: network ? { network } : {} });
    this.session = parseSession(s);
    return this.session;
  }
  request(method, params = {}) {
    return this.provider.request({ method, params });
  }
  /// Swap through a pool. Returns the order id; proceeds arrive as claims once
  /// the batch seals. `amount` is a decimal string in the asset's units.
  async swap(p) {
    const r = await this.request("zyn_swap", p);
    if (typeof r?.order !== "string") throw new TypeError("Nap answered a swap without an order id");
    return { order: r.order };
  }
};
function parseSession(s) {
  const o = s;
  if (!o || typeof o.account !== "string" || !/^[0-9a-f]{64}$/.test(o.account) || typeof o.network !== "string" || !Number.isSafeInteger(o.chain)) {
    throw new TypeError("Nap answered a session that is not {account, network, chain}");
  }
  return { account: o.account, network: o.network, chain: o.chain, zcash: o.zcash ?? null };
}

// src/rpc-methods.ts
var ids = (n) => `Comma-separated 32-byte hex ids, at most ${n}.`;
var RPC_METHODS = {
  zyn_status: { door: "public", summary: "Chain id, epoch, sequence, counts, reconciliation, anchoring and the state root.", params: {}, result: "Object: `chain`, `epoch`, `seq`, `accounts`, `commitments`, `live`, `nullifiers`, `reconciled`, `offers`, `exits`, `anchored_epoch`, `anchored_height`, `anchor_txid`, `issued`, `deposits_credited`, `owed_zatoshi`, `synced_to`, `sync_target`, `sync_error`, `state_root`, `anchoring`.", sdk: "client.status()" },
  zyn_anchors: { door: "public", summary: "The last ten epoch-to-Zcash anchors: whether roots are still landing.", params: {}, result: "List of `{ epoch, height, txid, root }`." },
  zyn_offers: { door: "public", summary: "Resting listings. The seller is not named.", params: {}, result: "Object `{ total, offers }`; each offer `{ item, asset, collection, serial, price_asset, price, price_raw, fee_raw, pay_raw, nullifier, expires_at_epoch }` (first 1000)." },
  zyn_items: { door: "public", summary: "Which collection and serial each item asset is.", params: { assets: ids(512) }, result: "List of `{ asset, collection, serial }` for the ones that are items." },
  zyn_mintItem: { door: "operator", summary: "The primary sale's delivery: mint one item to a buyer, sealed to the viewing key they registered.", params: { token: "The operator token.", collection: "32-byte hex.", owner: "32-byte hex account.", serial: "Decimal serial." }, result: "Object `{ receipts }` (the `Debug` string; see receipts)." },
  zyn_history: { door: "public", summary: "A launchpad token's price points, for its chart and fill feed.", params: { token: "The token's 64-hex address (required).", since: "Only points after this (decimal, default 0)." }, result: "List of price points (at most 5000)." },
  zyn_curveStats: { door: "public", summary: "Per curve token: first seen, last moved, price an hour and a day ago, a day's volume. Cached ten seconds.", params: {}, result: "List of per-token objects." },
  zyn_lendMarkets: { door: "public", summary: "Zyn Lend: pools, rates, posted prices and open auction lots, as of the last seal.", params: {}, result: "Object of public lending figures. Errors until the node has sealed once." },
  zyn_lendPositions: { door: "public", summary: "Lending positions by id. An id is `lendSource(owner, nonce)`, which only its owner can derive.", params: { ids: ids(240) }, result: "List of position rows." },
  zyn_market: { door: "public", summary: "Pools (reserves, shares, fee), curves, launches, sales, fees: the market's public face.", params: {}, result: "Object; fields include `pools`, `fees` (`fees.bridge_bps`). The shape is the node's and grows.", sdk: "client.market()" },
  zyn_viewingKey: { door: "public", summary: "Where to pay an account: the viewing key it registered.", params: { account: "32-byte hex account id." }, result: "`{ viewing }` (32-byte hex). Error if the account has not registered.", sdk: "client.viewingKey(account)" },
  zyn_saleAllow: { door: "public", summary: "An account's place on a gated sale's list, by its blinded key, and tickets bought so far.", params: { collection: "32-byte hex.", key: "`saleAllowKey(collection, account)`, 32-byte hex." }, result: "Object with the listing and count." },
  zyn_saleCredit: { door: "public", summary: "Sale credit (\xA7182) by blinded keys only the wallet can derive.", params: { collection: "32-byte hex.", key: "The credit key.", pending: "Pending keys, comma-separated, at most 64." }, result: "Object with the credit held and pending." },
  zyn_dao: { door: "public", summary: "A collection's DAO: terms, treasury, live passes, proposals and tallies.", params: { collection: "32-byte hex." }, result: "Object." },
  zyn_memberPass: { door: "public", summary: "Whether a pass hash is a live member pass.", params: { collection: "32-byte hex.", pass: "The pass hash, 32-byte hex." }, result: "Object with the answer." },
  zyn_tickets: { door: "public", summary: "A sale's tickets: by `collection` all of them in draw order (ids only); by `ids` just those.", params: { collection: "32-byte hex (all tickets).", ids: ids(512) }, result: "List of `{ ticket, collection, index, epoch, claimed }`." },
  zyn_saleDraw: { door: "public", summary: "The posted draw and open-mint order as written beside the chain. Convenience only: check it against the posted roots.", params: { collection: "32-byte hex.", kind: "Which file." }, result: "The file's JSON." },
  zyn_waiting: { door: "public", summary: "Committed deposits waiting to be claimed, by key.", params: { ids: ids(512) }, result: "List of `{ key, asset, amount }`." },
  zyn_bridged: { door: "public", summary: "Assets bridged from other chains beside ZEC: what each is, from public facts.", params: {}, result: "List of `{ asset, network, origin, decimals, issued }`." },
  zyn_poolInfo: { door: "forwarded", summary: "The private channel relayers' pool info, forwarded as it came.", params: { chain: "`eip155:<id>` for an EVM chain; omitted for Solana." }, result: "The relayer's answer." },
  zyn_poolLeaves: { door: "forwarded", summary: "The private channel pools' notes, forwarded.", params: { chain: "As `zyn_poolInfo`." }, result: "The relayer's answer." },
  zyn_poolRelay: { door: "forwarded", summary: "A spend relayed so no wallet of the holder's pays for it, forwarded.", params: { chain: "As `zyn_poolInfo`." }, result: "The relayer's answer." },
  zyn_receiptInfo: { door: "forwarded", summary: "Deposit receipts service, forwarded.", params: {}, result: "The service's answer." },
  zyn_receiptMint: { door: "forwarded", summary: "Deposit receipts service, forwarded.", params: {}, result: "The service's answer." },
  zyn_keyringGet: { door: "forwarded", summary: "The keyring (an account's key sealed for each linked wallet), forwarded.", params: {}, result: "The service's answer." },
  zyn_keyringPut: { door: "forwarded", summary: "The keyring, forwarded.", params: {}, result: "The service's answer." },
  zyn_keyringDelete: { door: "forwarded", summary: "The keyring, forwarded.", params: {}, result: "The service's answer." },
  zyn_bridgeReveal: { door: "public", summary: "A holder says where their exit of a bridged asset goes: `keccak(address || salt)` must equal what their withdrawal committed to, or nothing is written.", params: { address: "Destination address on the other chain.", asset: "32-byte hex bridged asset.", salt: "The holder's salt, hex." }, result: "Object." },
  zyn_depositWatch: { door: "public", summary: "Register a deposit code for a bridge to watch. A code names no account. Bounded, remembered on disk.", params: { commitment: "The deposit commitment, 32-byte hex.", network: "Network name." }, result: "Object." },
  zyn_depositWatched: { door: "operator", summary: "The deposit codes a bridge should watch.", params: { token: "The operator token.", network: "Network name." }, result: "List." },
  zyn_bridgeExits: { door: "operator", summary: "The unpaid exits of one bridged asset, with where each goes when its holder has said.", params: { token: "The operator token.", asset: "32-byte hex." }, result: "List." },
  zyn_claims: { door: "public", summary: 'What the ledger owes, by claim id. Ids derive from a nonce only the owner holds: there is no "claims for this account".', params: { ids: ids(256) }, result: "List of `{ id, asset, amount }` (amount a decimal string in WAD units) for the ids that exist.", sdk: "client.claims(ids)" },
  zyn_published: { door: "public", summary: "Everything a wallet needs to rebuild itself: every published note and every nullifier.", params: {}, result: "`{ outputs: [{ commitment, epk, ciphertext }], nullifiers: [...] }`, all hex.", sdk: "client.published()" },
  zyn_submit: { door: "operator", summary: "Apply an intent as the operator's. For devnet consoles and bridges; closed to apps. On mainnet it issues nothing.", params: { token: "The operator token.", intent: "The intent as `encodeOp` / `encode_intent` produced it, hex." }, result: "Object `{ receipts }`." },
  zyn_depositAddress: { door: "public", summary: "Where to send Zcash so it becomes an object for this account. One address per account; no memo.", params: { account: "32-byte hex account id." }, result: "`{ address, registered, note }`." },
  zyn_resolveAddress: { door: "public", summary: "Which Zyn account a deposit address belongs to, if the vault handed it out.", params: { address: "A Zcash address." }, result: "`{ account }`." },
  zyn_exitCommitment: { door: "public", summary: "The commitment a withdrawal names for an address and a salt (a pure function).", params: { address: "A Zcash address.", salt: "Salt, hex." }, result: "`{ destination }`." },
  zyn_exitReveal: { door: "public", summary: "Alias of `zyn_exitCommitment`.", params: { address: "A Zcash address.", salt: "Salt, hex." }, result: "`{ destination }`." },
  zyn_submitSigned: { door: "holder", summary: "The holders' door. A frame is a signed envelope around one intent; the node checks chain, program, expiry, signatures and entitlement, then applies it.", params: { frame: "The signed frame, hex (`signFrame`)." }, result: "`{ receipts }`: the `Debug` rendering of the transition's receipts (`parseReceipts`). The frame can be accepted and the intent refused: look for `Refused(..)`.", sdk: "client.submit(signer, op)" }
};

// template/nap-connect.js
var NAP_WEB = "https://nap.zyn-network.com";
var WEB_RDNS = "win.cavebro.nap.web";
var LEGACY_RDNS = "win.cavebro.nap.extension";
function discover({ timeout = 400, web = NAP_WEB } = {}) {
  return new Promise((resolve) => {
    const found = /* @__PURE__ */ new Map();
    const onAnnounce = (ev) => {
      const d = ev.detail;
      if (!d || !d.info || typeof d.info.uuid !== "string" || typeof d.provider?.request !== "function") return;
      found.set(d.info.uuid, { info: Object.freeze({ ...d.info }), provider: d.provider });
    };
    window.addEventListener("nap:announceProvider", onAnnounce);
    window.dispatchEvent(new Event("nap:requestProvider"));
    setTimeout(() => {
      window.removeEventListener("nap:announceProvider", onAnnounce);
      const list2 = [...found.values()];
      if (!list2.length && typeof window.zyn?.request === "function") {
        list2.push({ info: Object.freeze({ uuid: "legacy-window-zyn", name: "Nap Wallet", detail: "Extension", rdns: LEGACY_RDNS, icon: "" }), provider: window.zyn });
      }
      if (web) {
        list2.push({
          info: Object.freeze({ uuid: "nap-web", name: "Nap in the browser", detail: new URL(web).host, rdns: WEB_RDNS, icon: `${new URL(web).origin}/nap-mark.png` }),
          provider: webWallet({ url: web })
        });
      }
      resolve(list2);
    }, timeout);
  });
}
var NapError = class extends Error {
  constructor(code, message) {
    super(message);
    this.code = code;
  }
};
function windowName() {
  try {
    let n = sessionStorage.getItem("nap.window");
    if (!n) {
      n = `nap-connect-${Math.random().toString(36).slice(2, 10)}`;
      sessionStorage.setItem("nap.window", n);
    }
    return n;
  } catch {
    return "nap-connect";
  }
}
function webWallet({ url = NAP_WEB, width = 440, height = 680 } = {}) {
  const origin = new URL(url).origin;
  let popup = null;
  let ready = null;
  let markReady = null;
  let watch = 0;
  let seq = 0;
  const pending = /* @__PURE__ */ new Map();
  const listeners = /* @__PURE__ */ new Map();
  const emit = (name, value) => (listeners.get(name) || []).forEach((fn) => {
    try {
      fn(value);
    } catch {
    }
  });
  function failPending(message) {
    for (const p of pending.values()) {
      p.reject(new NapError(4900, p.approved ? `${message} after you approved. Check your wallet before trying again.` : `${message}. Nothing was approved.`));
    }
    pending.clear();
  }
  function closed() {
    clearInterval(watch);
    popup = null;
    ready = null;
    failPending("Nap's window was closed");
    emit("disconnect", new NapError(4900, "Nap's window was closed"));
  }
  window.addEventListener("message", (ev) => {
    if (ev.origin !== origin || !popup || ev.source !== popup) return;
    const d = ev.data;
    if (!d || typeof d !== "object") return;
    if (d.nap === "ready") {
      if (!markReady) failPending("Nap's window reloaded");
      markReady?.();
      markReady = null;
      return;
    }
    if (d.nap === "error") {
      failPending(String(d.message || "Nap could not open"));
      return;
    }
    if (d.nap === "attention") {
      try {
        popup.focus();
      } catch {
      }
      return;
    }
    if (d.nap === "progress") {
      const p2 = pending.get(d.id);
      if (p2) p2.approved = true;
      return;
    }
    if (d.nap !== "response") return;
    const p = pending.get(d.id);
    if (!p) return;
    pending.delete(d.id);
    if (d.error) p.reject(new NapError(Number(d.error.code) || -32603, String(d.error.message || "Nap refused")));
    else p.resolve(d.result);
  });
  function open() {
    if (popup && !popup.closed) return;
    const left = Math.max(0, (window.screenX || 0) + (window.outerWidth || width) - width - 24);
    const top = Math.max(0, (window.screenY || 0) + 64);
    const w = window.open("", windowName(), `popup,width=${width},height=${height},left=${left},top=${top}`);
    if (!w) throw new NapError(4900, "The browser blocked Nap's window. Allow pop-ups for this site, then try again.");
    let blank = true;
    try {
      blank = w.location.href === "about:blank";
    } catch {
      blank = false;
    }
    let isReady = false;
    popup = w;
    ready = new Promise((resolve) => {
      markReady = () => {
        isReady = true;
        markReady = null;
        resolve();
      };
    });
    const load = () => {
      try {
        w.location.href = `${origin}/connect.html`;
      } catch {
      }
    };
    if (blank) load();
    else {
      w.postMessage({ nap: "hello" }, origin);
      setTimeout(() => {
        if (popup === w && !isReady) load();
      }, 1500);
    }
    clearInterval(watch);
    watch = setInterval(() => {
      if (!popup || popup.closed) closed();
    }, 500);
  }
  return Object.freeze({
    isNapWeb: true,
    /// Whether Nap's window is open. A read can only go through an open
    /// window without a click; a site checks this before asking unprompted.
    isOpen: () => !!popup && !popup.closed,
    /// Must be called from a click (or other user gesture) whenever Nap's
    /// window may need opening: the window is opened before anything waits.
    request({ method, params } = {}) {
      if (typeof method !== "string") return Promise.reject(new NapError(-32602, "method is required"));
      if (method === "nap_session" && (!popup || popup.closed)) return Promise.resolve(null);
      try {
        open();
      } catch (e) {
        return Promise.reject(e);
      }
      const id2 = ++seq;
      return new Promise((resolve, reject) => {
        pending.set(id2, { resolve, reject });
        ready.then(() => {
          if (!popup || popup.closed) return;
          popup.postMessage({ nap: "request", id: id2, method, params: params || {} }, origin);
        });
      });
    },
    on(name, fn) {
      listeners.set(name, [...listeners.get(name) || [], fn]);
    },
    close() {
      try {
        popup?.close();
      } catch {
      }
      closed();
    }
  });
}
async function connect(entry, { network } = {}) {
  let session;
  try {
    session = await entry.provider.request({ method: "nap_connect", params: network ? { network } : {} });
  } catch (e) {
    if (!/unknown method/i.test(e.message)) throw e;
    const a = await entry.provider.request({ method: "zyn_account" });
    session = { account: a.account, network: a.network, chain: a.chain, zcash: a.address ? { network: a.network, address: a.address } : null };
  }
  return { ...entry, session };
}

// template/app.ts
var $ = (id2) => document.getElementById(id2);
var client = null;
var nap = null;
var pools = [];
var say = (id2, text) => {
  $(id2).textContent = text;
};
var fail = (id2, e) => say(id2, `Error: ${e.message}`);
$("load").addEventListener("click", async () => {
  try {
    const chain = Number($("chain").value);
    client = new ZynClient({ url: $("node").value, chain });
    const status = await client.status();
    pools = (await client.market()).pools;
    say("status", `Chain ${status.chain}, epoch ${status.epoch}, ${pools.length} pool(s)`);
    $("pool").replaceChildren(...pools.map((p) => new Option(`${p.id.slice(0, 8)}\u2026 (${formatAmount(BigInt(p.reserve_a))} / ${formatAmount(BigInt(p.reserve_b))})`, p.id)));
  } catch (e) {
    fail("status", e);
  }
});
$("connect").addEventListener("click", async () => {
  try {
    const found = await discover();
    const entry = found[0];
    const connected = await connect(entry);
    nap = new NapConnect(connected.provider);
    nap.session = connected.session;
    say("session", `Account ${connected.session.account.slice(0, 12)}\u2026 on ${connected.session.network}`);
    $("swap").disabled = false;
  } catch (e) {
    fail("session", e);
  }
});
$("swap").addEventListener("click", async () => {
  try {
    if (!nap || !client) throw new Error("Load pools and connect Nap first.");
    const sellA = $("dir").value === "a";
    const { order } = await nap.swap({ pool: $("pool").value, sellA, amount: $("amount").value });
    say("result", `Order ${order.slice(0, 12)}\u2026 placed. Waiting for the batch to seal.`);
    const ids2 = [0, 1, 2].map((k) => claimId(unhex(order), k));
    const claims = await client.waitForClaims(ids2.slice(0, 1), { timeoutMs: 9e4 });
    say("result", claims.length ? `Settled: ${claims.length} claim(s) waiting. Collect them in Nap.` : "Not settled yet. Check Nap.");
  } catch (e) {
    fail("result", e);
  }
});
/*! Bundled license information:

@noble/hashes/esm/utils.js:
  (*! noble-hashes - MIT License (c) 2022 Paul Miller (paulmillr.com) *)
*/
