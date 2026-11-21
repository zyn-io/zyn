// What the holder approves: an intent's typed fields (S13), read from the
// exact bytes Nap is about to sign.
//
// `typedIntent(bytes)` is `ObjectVm::typed_intent` (objectvm/src/typed.rs):
// the signing account, `program`, then every field in wire order; an amount
// whose asset the intent names is `Amount { asset, amount, decimals }`, one
// whose asset a named object fixes (a pool's side, a position) is `Units`;
// notes consumed are `Input[]`, notes created `Note { owner, value }`; last,
// `intentHash`, the SHA-256 of the bytes. A created note's nonce and sealed
// copy are the only parts not shown: they decide whether its owner can open
// it, not what it is. `ownNotesProblem` checks the ones Nap sends to itself.
//
// tests/typed-intent.test.mjs holds this to tests/typed-vectors.json, which
// Rust writes (zynzapd/tests/typed_vectors.rs): every field, the EIP-712 type
// string and struct hash, for every op Nap signs.
//
// Shown names follow DECISIONS §66.16: a name is a label anyone can launch
// under, so it is always shown beside the full address, and only an exact
// address from the official set is badged.

import { sha256 } from '@noble/hashes/sha2.js';
import { keccak_256 } from '@noble/hashes/sha3.js';

const te = new TextEncoder();
const hex = (b) => Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
const unhex = (s) => Uint8Array.from(s.match(/../g) || [], (h) => parseInt(h, 16));
const cat = (...ps) => { const o = new Uint8Array(ps.reduce((n, p) => n + p.length, 0)); let at = 0; for (const p of ps) { o.set(p, at); at += p.length; } return o; };
const u32 = (n) => { const b = new Uint8Array(4); new DataView(b.buffer).setUint32(0, n, false); return b; };
const leaf = (...ps) => sha256(cat(Uint8Array.of(0), ...ps));

export const FIXED_DECIMALS = 18;
const WAD = 10n ** 18n;

/// Program names `zyn-vm/src/program.rs` gives, for showing which rule an
/// intent names.
const PROGRAM_NAMES = [
  'private-transfer', 'amm-swap', 'add-liquidity', 'remove-liquidity', 'withdraw', 'settle-exit',
  'register-viewing-key', 'deposit', 'place-offer', 'cancel-offer', 'take-offer', 'claim',
  'launch-create', 'launch-commit', 'configure-fees', 'register-collection', 'mint-item',
  'redeem-item', 'sale-open', 'dao-configure', 'dao', 'sale-tickets', 'sale-close', 'sale-draw',
  'sale-claim', 'sale-open-mint', 'sale-mint', 'sale-vouchers', 'bridge-register', 'lend-list',
  'lend-prices', 'lend-supply', 'lend-withdraw', 'lend-open', 'lend-repay', 'lend-collateral',
  'lend-bid', 'lend-insure', 'curve-create', 'curve-trade', 'configure-curves', 'route',
  'pay-create', 'pay-manage', 'pay-once', 'pay-refund', 'pay-clock', 'pay-fund',
];
const PROGRAM_BY_ID = Object.fromEntries([...PROGRAM_NAMES, 'program-deploy', 'program-fund', 'program-admin'].map((n) => [hex(leaf(te.encode('zyn.program.named.v1'), u32(n.length), te.encode(n))), n]));

// Every op Nap signs, in wire order after `tag, actor, program` (`split`: the
// last two lists are written as two counts, then both bodies). Kinds as the
// SDK's OP_DEFS, plus the witness ops' own.
const A = 'acct', H = 'hash', F = 'fixed', IN = 'inputs', OUT = 'outputs';
export const OPS = {
  2: ['Spend', 'spender', { inputs: IN, outputs: OUT }, true],
  3: ['PlaceOffer', 'seller', { item: H, priceAsset: H, priceAmount: F, expiresAtEpoch: 'u64' }],
  4: ['CancelOffer', 'seller', { item: H }],
  5: ['TakeOffer', 'buyer', { item: H, itemNullifier: H, payment: IN, outputs: OUT }, true],
  7: ['Withdraw', 'holder', { asset: H, amount: F, destination: H, inputs: IN, outputs: OUT }, true],
  8: ['Register', 'account', { viewing: H }],
  10: ['CreatePool', 'provider', { assetA: H, assetB: H, amountA: F, amountB: F, feeBps: 'u32', nonce: H, inputs: IN, change: OUT }],
  11: ['AddLiquidity', 'provider', { pool: H, amountA: F, amountB: F, minShares: F, nonce: H, inputs: IN, change: OUT }],
  12: ['RemoveLiquidity', 'provider', { pool: H, shares: F, minA: F, minB: F, nonce: H, inputs: IN, change: OUT }],
  13: ['Swap', 'trader', { pool: H, sellA: 'bool', amountIn: F, minOut: F, nonce: H, inputs: IN, change: OUT }],
  14: ['Claim', 'owner', { claims: 'hashes', outputs: OUT }],
  15: ['CreateLaunch', 'creator', { nonce: H, quote: H, totalSupply: F, saleSupply: F, poolSupply: F, softCap: F, hardCap: F, poolBps: 'u32', feeBps: 'u32', closesAtEpoch: 'u64', meta: H }],
  16: ['Commit', 'buyer', { launch: H, amount: F, nonce: H, inputs: IN, change: OUT }],
  20: ['Redeem', 'holder', { asset: H, inputs: IN }],
  21: ['List', 'seller', { item: H, itemNullifier: H, priceAsset: H, priceAmount: F, expiresAtEpoch: 'u64', nonce: H }],
  23: ['CreateCurve', 'creator', { nonce: H, quote: H, meta: H, inputs: IN, change: OUT }],
  24: ['CurveTrade', 'trader', { token: H, buy: 'bool', amountIn: F, minOut: F, nonce: H, inputs: IN, change: OUT }],
  53: ['Route', 'trader', { hops: 'hops', amountIn: F, minOut: F, nonce: H, inputs: IN, change: OUT }],
  27: ['BuyTickets', 'buyer', { collection: H, count: 'u32', nonce: H, inputs: IN, change: OUT }],
  30: ['ClaimItems', 'buyer', { collection: H, nonce: H, k: 'u32', serials: 'serials', proof: 'proof', items: OUT, inputs: IN, change: OUT }],
  35: ['ClaimVoucherItems', 'buyer', { collection: H, secret: H, k: 'u32', serials: 'serials', proof: 'proof', items: OUT, inputs: IN, change: OUT }],
  32: ['MintOpen', 'buyer', { collection: H, serial: 'u32', proof: 'proof', item: 'output', nonce: H, inputs: IN, change: OUT }],
  65: ['FundSaleCredit', 'funder', { collection: H, amount: F, nonce: H, inputs: IN, change: OUT }],
  67: ['RedeemCredit', 'buyer', { collection: H, secret: H }],
  38: ['ClaimDeposit', 'owner', { secret: H, asset: H, output: 'output' }],
  57: ['MemberPass', 'holder', { collection: H, item: H, pass: H }],
  58: ['Propose', 'proposer', { collection: H, item: H, text: H, pay: 'pay' }],
  59: ['Vote', 'voter', { collection: H, proposal: 'u32', choice: 'u8', items: 'hashes' }],
  63: ['ProposeZyn', 'proposer', { collection: H, item: H, text: H }],
  64: ['TeamVote', 'team', { collection: H, proposal: 'u32', choice: 'u8' }],
  41: ['LendSupply', 'lender', { asset: H, amount: F, nonce: H, inputs: IN, change: OUT }],
  42: ['LendWithdraw', 'lender', { asset: H, shares: F, nonce: H, inputs: IN, change: OUT }],
  43: ['LendOpen', 'borrower', { collateralAsset: H, collateral: F, borrowAsset: H, amount: F, nonce: H, inputs: IN, change: OUT }],
  44: ['LendRepay', 'borrower', { position: H, amount: F, nonce: H, inputs: IN, change: OUT }],
  45: ['LendAddCollateral', 'borrower', { position: H, amount: F, inputs: IN, change: OUT }],
  46: ['LendRemoveCollateral', 'borrower', { position: H, amount: F, nonce: H }],
  47: ['LendBid', 'bidder', { lot: H, pay: F, nonce: H, inputs: IN, change: OUT }],
  51: ['LendInsure', 'donor', { asset: H, amount: F, inputs: IN, change: OUT }],
  80: ['WitnessBond', 'operator', { threshold: 'u8', keys: 'hashes', asset: H, amount: F, untilEpoch: 'u64', inputs: IN, change: OUT }],
  81: ['ReleaseBond', 'operator', { witness: H, payout: 'bareOutput' }],
  82: ['Lock', 'owner', { witness: H, expiresAtEpoch: 'u64', notes: IN }],
  83: ['Unlock', 'owner', { notes: 'hashes' }],
  // The body's spender signs; it comes after the program on the wire.
  84: ['WitnessedSpend', null, { body: 'body', cert: 'cert' }],
  // In the bond's term a claim posts a deposit; collecting after it posts none.
  85: ['ClaimEquivocation', 'claimant', { body: 'body', cert: 'cert', payout: 'bareOutput', depositInputs: IN, depositChange: OUT }],
  // Anyone burns a forfeit bond's remainder after its collection window.
  86: ['CloseBond', 'closer', { witness: H }],
  // Programs (objectvm::programs). Nap signs calls; it reads the others so
  // any of them can be shown.
  91: ['Deploy', 'deployer', { codeHash: H, code: 'code', salt: H, admin: 'optAcct', allowance: 'u64', init: 'data', nonce: H, maxCycles: 'u64', inputs: IN, change: OUT }],
  92: ['Call', 'caller', { target: H, input: 'data', attach: 'attach', nonce: H, maxCycles: 'u64', inputs: IN, change: OUT }],
  93: ['FundProgram', 'funder', { target: H, bytes: 'u64', inputs: IN, change: OUT }],
  94: ['Upgrade', 'admin', { target: H, codeHash: H, code: 'code', newAdmin: 'optAcct', inputs: IN, change: OUT }],
  95: ['UploadCode', 'uploader', { code: 'code', inputs: IN, change: OUT }],
  // Zyn Pay: the five ops a payer or payee signs. `periods` empty pays until
  // cancelled; a top-up's `periods` adds to the pot.
  69: ['PayCreate', 'payer', { payee: H, asset: H, amount: F, every: 'every', firstDue: 'u64', periods: 'optU32', fundPeriods: 'u32', reference: H, nonce: H, inputs: IN, change: OUT }],
  70: ['PayTopUp', 'payer', { schedule: H, periods: 'u32', inputs: IN, change: OUT }],
  71: ['PayCancel', 'payer', { schedule: H }],
  72: ['PayOnce', 'payer', { payee: H, asset: H, amount: F, reference: H, nonce: H, inputs: IN, change: OUT }],
  73: ['PayRefund', 'payee', { payment: H, amount: F, inputs: IN, change: OUT }],
};

/// Amount fields and the asset field each is denominated in.
const FOLD = {
  PlaceOffer: { priceAmount: 'priceAsset' }, List: { priceAmount: 'priceAsset' }, Withdraw: { amount: 'asset' },
  CreatePool: { amountA: 'assetA', amountB: 'assetB' }, CreateLaunch: { softCap: 'quote', hardCap: 'quote' },
  LendSupply: { amount: 'asset' }, LendOpen: { collateral: 'collateralAsset', amount: 'borrowAsset' },
  LendInsure: { amount: 'asset' }, WitnessBond: { amount: 'asset' },
  PayCreate: { amount: 'asset' }, PayOnce: { amount: 'asset' },
};

function reader(bytes) {
  let at = 0;
  const fail = (why) => { throw new Error(`Nap cannot read this intent: ${why}`); };
  const take = (n) => { if (at + n > bytes.length) fail('it is cut short'); const o = bytes.subarray(at, at + n); at += n; return o; };
  const r = {
    get at() { return at; },
    fail,
    u8: () => take(1)[0],
    u32: () => new DataView(take(4).slice().buffer).getUint32(0, false),
    u64: () => new DataView(take(8).slice().buffer).getBigUint64(0, false),
    h: () => hex(take(32)),
    fixed: () => { let v = 0n; for (const b of take(16)) v = (v << 8n) | BigInt(b); return v >= 1n << 127n ? v - (1n << 128n) : v; },
    flag: () => { const b = r.u8(); if (b > 1) fail('a flag is 0 or 1'); return b === 1; },
    count: (unit) => { const c = r.u32(); if (c * unit > bytes.length - at) fail('a list is longer than the intent'); return c; },
    times: (c, f) => Array.from({ length: c }, f),
    input: () => ({ commitment: r.h(), nullifier: r.h() }),
    output: () => {
      const note = { asset: r.h(), amount: r.fixed(), owner: r.h(), nonce: r.h() };
      const epk = take(32).slice();
      const ciphertext = take(r.count(1)).slice();
      return { note, enc: { epk, ciphertext } };
    },
    bytes: (n) => take(n).slice(),
  };
  return r;
}

function read(r, kind) {
  switch (kind) {
    case 'acct': case 'hash': return r.h();
    case 'fixed': return r.fixed();
    case 'u8': return r.u8();
    case 'u32': return r.u32();
    case 'u64': return r.u64();
    case 'bool': return r.flag();
    case 'inputs': return r.times(r.count(64), r.input);
    case 'outputs': return r.times(r.count(148), r.output);
    case 'output': if (r.u32() !== 1) r.fail('one output'); return r.output();
    case 'bareOutput': return r.output();
    case 'hashes': return r.times(r.count(32), r.h);
    case 'serials': return r.times(r.count(4), r.u32);
    case 'proof': { const c = r.count(33); if (c > 32) r.fail('proof too long'); return r.times(c, () => ({ sibling: r.h(), nodeIsRight: r.flag() })); }
    case 'hops': {
      const c = r.u8();
      if (c < 1 || c > 4) r.fail('a route has 1 to 4 hops');
      return r.times(c, () => {
        const t = r.u8();
        if (t === 0) return { kind: 'pool', id: r.h(), sellA: r.flag() };
        if (t === 1) return { kind: 'curveSell', id: r.h(), sellA: false };
        if (t === 2) return { kind: 'curveBuy', id: r.h(), sellA: false };
        return r.fail('unknown hop');
      });
    }
    case 'pay': { const t = r.u8(); if (t === 0) return null; if (t !== 1) r.fail('bad payment'); return { asset: r.h(), amount: r.fixed(), to: r.h() }; }
    case 'body': {
      const spender = r.h(), witness = r.h();
      const inputs = r.times(r.count(64), r.input);
      const outputs = r.times(r.count(180), () => ({ output: r.output(), nullifier: r.h() }));
      return { spender, witness, inputs, outputs };
    }
    case 'cert': { const c = r.count(65); if (c > 7) r.fail('too many countersignatures'); return r.times(c, () => ({ index: r.u8(), signature: r.bytes(64) })); }
    case 'code': { const c = r.count(1); if (c > 96 * 1024) r.fail('code too long'); return r.bytes(c); }
    case 'data': { const c = r.count(1); if (c > 16 * 1024) r.fail('input too long'); return r.bytes(c); }
    case 'optAcct': { const t = r.u8(); const v = r.h(); if (t > 1 || (t === 0 && v !== '00'.repeat(32))) r.fail('a presence byte is 0 or 1'); return t === 1 ? v : null; }
    case 'attach': { const c = r.count(48); if (c > 8) r.fail('too many attachments'); return r.times(c, () => ({ asset: r.h(), amount: r.fixed() })); }
    case 'every': { const t = r.u8(); const c = r.u32(); if (t > 1) r.fail('every is days or months'); return t === 0 ? { unit: 'days', count: c } : { unit: 'months', count: c }; }
    case 'optU32': { const t = r.u8(); if (t > 1) r.fail('a presence byte is 0 or 1'); return t === 1 ? r.u32() : null; }
    default: return r.fail(`no reader for ${kind}`);
  }
}

/// The op in `bytes`, decoded: `{ name, actor, fields }`, every field as read.
export function decodeIntent(bytes) {
  if (!(bytes instanceof Uint8Array)) throw new Error('Nap cannot read this intent: it is not bytes');
  const r = reader(bytes);
  const def = OPS[r.u8()];
  if (!def) r.fail('Nap does not sign that kind of intent');
  const [name, actor, kinds, split] = def;
  const o = {};
  if (actor) o[actor] = r.h();
  o.program = r.h();
  const names = Object.keys(kinds);
  const body = split ? names.slice(0, -2) : names;
  for (const f of body) o[f] = read(r, kinds[f]);
  if (split) {
    const [a, b] = names.slice(-2);
    const na = r.count(0), nb = r.count(0);
    if (na * 64 + nb * 148 > bytes.length - r.at) r.fail('a list is longer than the intent');
    o[a] = r.times(na, r.input);
    o[b] = r.times(nb, r.output);
  }
  if (r.at !== bytes.length) r.fail('bytes left over');
  return { name, actor, fields: o, kinds };
}

// ---- rendering --------------------------------------------------------------

const b32 = (v) => ({ type: 'bytes32', value: v });
const uint = (v) => ({ type: 'uint256', value: String(v) });
const fld = (name, v) => ({ name, ...v });
const amount = (asset, v) => ({ type: 'Amount', value: [fld('asset', b32(asset)), fld('amount', { type: 'int256', value: String(v) }), fld('decimals', uint(FIXED_DECIMALS))] });
const units = (v) => ({ type: 'Units', value: [fld('amount', { type: 'int256', value: String(v) }), fld('decimals', uint(FIXED_DECIMALS))] });
const struct = (type, fields) => ({ type, value: fields });
const list = (elem, items) => ({ type: `${elem}[]`, value: items });
const input = (i) => struct('Input', [fld('commitment', b32(i.commitment)), fld('nullifier', b32(i.nullifier))]);
const note = (o) => struct('Note', [fld('owner', b32(o.note.owner)), fld('value', amount(o.note.asset, o.note.amount))]);
const lockedNote = (o) => struct('LockedNote', [fld('owner', b32(o.output.note.owner)), fld('value', amount(o.output.note.asset, o.output.note.amount)), fld('nullifier', b32(o.nullifier))]);

function render(kind, v, asset) {
  switch (kind) {
    case 'acct': case 'hash': return b32(v);
    case 'fixed': return asset === undefined ? units(v) : amount(asset, v);
    case 'u8': case 'u32': case 'u64': return uint(v);
    case 'bool': return { type: 'bool', value: v };
    case 'inputs': return list('Input', v.map(input));
    case 'outputs': return list('Note', v.map(note));
    case 'output': case 'bareOutput': return note(v);
    case 'hashes': return list('bytes32', v.map(b32));
    case 'serials': return list('uint256', v.map(uint));
    case 'proof': return list('ProofStep', v.map((s) => struct('ProofStep', [fld('sibling', b32(s.sibling)), fld('nodeIsRight', { type: 'bool', value: s.nodeIsRight })])));
    case 'hops': return list('Hop', v.map((h) => struct('Hop', [fld('venue', { type: 'string', value: h.kind }), fld('id', b32(h.id)), fld('sellA', { type: 'bool', value: h.sellA })])));
    case 'pay': return list('Payment', v ? [struct('Payment', [fld('to', b32(v.to)), fld('value', amount(v.asset, v.amount))])] : []);
    case 'cert': return list('Cosig', v.map((c) => struct('Cosig', [fld('index', uint(c.index)), fld('signature', { type: 'bytes', value: hex(c.signature) })])));
    case 'code': case 'data': return { type: 'bytes', value: hex(v) };
    case 'optAcct': return list('bytes32', v === null ? [] : [b32(v)]);
    case 'attach': return list('Amount', v.map((a) => amount(a.asset, a.amount)));
    case 'every': return struct('Every', [fld('unit', { type: 'string', value: v.unit }), fld('count', uint(v.count))]);
    case 'optU32': return list('uint256', v === null ? [] : [uint(v)]);
    default: throw new Error(`no rendering for ${kind}`);
  }
}

/// `ObjectVm::typed_intent` for the intent in `bytes`.
export function typedIntent(bytes) {
  const { name, actor, fields: o, kinds } = decodeIntent(bytes);
  const fold = FOLD[name] || {};
  const folded = new Set(Object.values(fold));
  const out = [];
  if (actor) out.push(fld(actor, b32(o[actor])));
  const program = fld('program', b32(o.program));
  if (name === 'WitnessedSpend') out.push(fld('spender', b32(o.body.spender)));
  out.push(program);
  for (const [f, kind] of Object.entries(kinds)) {
    if (folded.has(f)) continue;
    if (kind === 'body') {
      if (name !== 'WitnessedSpend') out.push(fld('spender', b32(o.body.spender)));
      out.push(fld('witness', b32(o.body.witness)), fld('inputs', list('Input', o.body.inputs.map(input))), fld('outputs', list('LockedNote', o.body.outputs.map(lockedNote))));
      continue;
    }
    out.push(fld(f, render(kind, o[f], fold[f] === undefined ? undefined : o[fold[f]])));
  }
  out.push(fld('intentHash', b32(hex(sha256(bytes)))));
  return { type: name, fields: out };
}

// ---- EIP-712 (held to Rust by the vectors) ---------------------------------

const STRUCTS = {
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
const frag = (n, fs) => `${n}(${fs.map(([f, t]) => `${t} ${f}`).join(',')})`;
const base = (t) => t.replace(/\[\]$/, '');
function deps(fs, out) { for (const [, t] of fs) { const b = base(t); if (STRUCTS[b] && !out.has(b)) { out.add(b); deps(STRUCTS[b], out); } } }

export function encodeType(s) {
  const own = s.fields.map((f) => [f.name, f.type]);
  const refs = new Set();
  deps(own, refs);
  refs.delete(s.type);
  return frag(s.type, own) + [...refs].sort().map((r) => frag(r, STRUCTS[r])).join('');
}

const kk = (...ps) => keccak_256(cat(...ps));
function word(v) { const top = 1n << 256n; let u = v < 0n ? top + v : v; const o = new Uint8Array(32); for (let i = 31; i >= 0; i--) { o[i] = Number(u & 0xffn); u >>= 8n; } return o; }
function enc(type, value) {
  if (type.endsWith('[]')) return kk(...value.map((i) => enc(base(type), i.value)));
  if (STRUCTS[type]) return hashStruct({ type, fields: value });
  if (type === 'bytes32') return unhex(value);
  if (type === 'uint256' || type === 'int256') return word(BigInt(value));
  if (type === 'bool') return word(value ? 1n : 0n);
  if (type === 'string') return kk(te.encode(value));
  if (type === 'bytes') return kk(unhex(value));
  throw new Error(`no EIP-712 encoding for ${type}`);
}
export function hashStruct(s) {
  return kk(kk(te.encode(encodeType(s))), ...s.fields.map((f) => enc(f.type, f.value)));
}

// ---- showing it ---------------------------------------------------------------
//
// Rows are structured: text parts Nap wrote, and id parts `{ id, you,
// official, name }`. A screen draws the official badge as its own element
// from `official`, never from `name`: a name is anyone's to choose and can be
// written to look like a badge (DECISIONS §66.16). `rowText` is the text
// form, id and badge first, the name last and quoted.

/// A name fit to show beside an id, or null when only the id is shown: after
/// NFKC it may hold only ASCII letters, digits, spaces and `._-`, at most 32,
/// and neither 64 hex characters nor the word "official", however split. An
/// allowlist: a look-alike letter, a combining mark or another script's
/// bracket means no name at all.
export function safeName(name) {
  if (typeof name !== 'string') return null;
  const n = name.normalize('NFKC').trim().replace(/ +/g, ' ');
  if (!/^[A-Za-z0-9 ._-]{1,32}$/.test(n)) return null;
  const squashed = n.replace(/[^A-Za-z0-9]/g, '');
  if (/official/i.test(squashed) || /[0-9a-f]{64}/i.test(squashed)) return null;
  return n;
}

export const partText = (p) => ('text' in p ? p.text : p.you ? 'you' : [p.id, p.official ? '[official]' : '', p.name ? `"${p.name}"` : ''].filter(Boolean).join(' '));
export const rowText = (r) => r.parts.map(partText).join('');

/// A schedule's period, under the label `every`: "1 month", "3 months", "30 days".
const everyText = (unit, count) => `${count} ${count === 1 ? unit.replace(/s$/, '') : unit}`;

const words = (s) => s.replace(/([A-Z])/g, ' $1').toLowerCase().trim();
const wadText = (v) => { const neg = v < 0n; const a = neg ? -v : v; const f = (a % WAD).toString().padStart(18, '0').replace(/0+$/, ''); return `${neg ? '-' : ''}${a / WAD}${f ? `.${f}` : ''}`; };

/// Every field of a rendering as `{ label, parts }`, nothing left out but the
/// hash's parts. `me`: the holder's account hex; `name(hex)`: a label Nap
/// knows for an id; `official(hex)`: whether that exact address is in the
/// official set; `validUntilEpoch`: the frame's last epoch.
export function describe(rendering, { me = null, name = () => undefined, official = () => false, validUntilEpoch } = {}) {
  const id = (h) => ({ id: h, you: !!me && h === me, official: official(h) === true, name: safeName(name(h)) });
  const t = (text) => ({ text });
  const get = (fs, n) => fs.find((f) => f.name === n)?.value;
  const money = (fs) => [t(`${wadText(BigInt(get(fs, 'amount')))} `), id(get(fs, 'asset'))];
  const parts = (v) => {
    const fs = v.value;
    switch (v.type) {
      case 'bytes32': return [id(v.value)];
      case 'Amount': return money(fs);
      case 'Units': return [t(`${wadText(BigInt(get(fs, 'amount')))} (in the asset the named object fixes)`)];
      case 'Note': return [...money(get(fs, 'value')), t(' to '), id(get(fs, 'owner'))];
      case 'LockedNote': return [...money(get(fs, 'value')), t(' to '), id(get(fs, 'owner')), t(', locked to the same witness')];
      case 'Input': return [t(`note ${get(fs, 'commitment')}`)];
      case 'Hop': return [t(`${get(fs, 'venue')} `), id(get(fs, 'id')), t(get(fs, 'venue') === 'pool' ? (get(fs, 'sellA') ? ', selling A' : ', selling B') : '')];
      case 'Payment': return [...money(get(fs, 'value')), t(' to '), id(get(fs, 'to'))];
      case 'ProofStep': return [t(`${get(fs, 'sibling')} (${get(fs, 'nodeIsRight') ? 'right' : 'left'})`)];
      case 'Cosig': return [t(`key ${get(fs, 'index')}`)];
      case 'Every': return [t(everyText(get(fs, 'unit'), Number(get(fs, 'count'))))];
      case 'bool': return [t(v.value ? 'yes' : 'no')];
      default: return [t(String(v.value))];
    }
  };
  const rows = [];
  const row = (label, p) => rows.push({ label, parts: p.filter((x) => !('text' in x) || x.text !== '') });
  for (const f of rendering.fields) {
    const label = words(f.name);
    // A call names the code its target runs, which Nap read from the chain
    // and checked (`connect-ops` zyn_programCall): a program, not a rule.
    if (f.name === 'program' && rendering.type === 'Call') row('rule', [t(`the program's code (call id ${f.value})`)]);
    else if (f.name === 'program') row('rule', [t(PROGRAM_BY_ID[f.value] ?? `unknown program ${f.value}`)]);
    else if (f.type === 'bytes') row(label, [t(f.value.length ? `${f.value.length / 2} bytes: ${f.value.length > 128 ? `${f.value.slice(0, 128)}…` : f.value}` : 'none')]);
    else if (f.type.endsWith('[]')) {
      if (!f.value.length) row(label, [t('none')]);
      f.value.forEach((it, i) => row(f.value.length > 1 ? `${label} ${i + 1}` : label, parts(it)));
    } else row(label, parts(f));
  }
  if (validUntilEpoch !== undefined) row('valid until epoch', [t(String(validUntilEpoch))]);
  return { title: rendering.type, rows };
}

/// Whether any row names a program Nap does not know: the screen marks the
/// request as danger.
export const unknownProgram = (d) => d.rows.some((r) => r.label === 'rule' && r.parts.some((p) => 'text' in p && p.text.startsWith('unknown program')));

/// Every note in `bytes` that Nap sends to `me` must open with `viewing` to
/// exactly the note it claims (asset, amount, nonce): otherwise the holder
/// would approve change they can never find. Returns the problem, or null.
export function ownNotesProblem(bytes, me, viewing, openNote) {
  const { fields: o, kinds } = decodeIntent(bytes);
  const outs = [];
  for (const [f, kind] of Object.entries(kinds)) {
    if (kind === 'outputs') outs.push(...o[f]);
    else if (kind === 'output' || kind === 'bareOutput') outs.push(o[f]);
    else if (kind === 'body') outs.push(...o[f].outputs.map((x) => x.output));
  }
  for (const out of outs) {
    if (out.note.owner !== me) continue;
    const opened = viewing ? openNote(viewing, out.enc.epk, out.enc.ciphertext) : null;
    if (!opened || hex(opened.asset) !== out.note.asset || opened.amount !== out.note.amount || hex(opened.nonce) !== out.note.nonce) {
      return 'A note this intent sends back to you does not open with your key, so you could not use it. Nothing was signed.';
    }
  }
  return null;
}

/// What a reviewer shows for one intent, and what it may skip asking again:
/// the rendering with Nap's own nonce left out. A retry that took the next
/// nonce differs from what the holder approved only there.
export function withoutNonce(rendering) {
  return JSON.stringify(rendering.fields.filter((f) => f.name !== 'nonce' && f.name !== 'intentHash'));
}
