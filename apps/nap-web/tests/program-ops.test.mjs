// Programs in connect-ops.js (objectvm::programs, DECISIONS §197), against a
// stand-in chain: the call Nap builds is the bytes Rust builds, what the
// holder is shown, and what Nap refuses before asking.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const store = new Map();
globalThis.localStorage = { getItem: (k) => (store.has(k) ? store.get(k) : null), setItem: (k, v) => store.set(k, String(v)), removeItem: (k) => store.delete(k) };

const { METHODS } = await import('../src/connect-ops.js');
const mk = await import('../src/market.js');
const { typedIntent, describe, unknownProgram } = await import('../src/typed-intent.js');
const { deriveIdentity } = await import('../src/core.js');

const hex = (b) => Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
const unhex = (s) => Uint8Array.from(s.match(/../g) || [], (h) => parseInt(h, 16));
const fill = (b) => new Uint8Array(32).fill(b);

// The vectors Rust wrote for the SDK (zynzapd/tests/sdk_vectors.rs), copied
// here as Nap's other vectors are: the same call, built by Nap, must be the
// same bytes.
const R = JSON.parse(readFileSync(new URL('./program-vectors.json', import.meta.url), 'utf8')).program_ops;

test('a call Nap builds is the call Rust encodes, and its ids are Rust\'s', () => {
  const OWNER = fill(0xa1), ZEC = fill(0x0e), N = fill(0x6e);
  const code = unhex(R.code);
  assert.equal(hex(mk.programCodeHash(code)), R.code_hash);
  assert.equal(hex(mk.callProgram(mk.programCodeHash(code))), R.call_program);
  const target = mk.programAddress(OWNER, fill(0x5a));
  assert.equal(hex(target), R.program_address);
  assert.equal(hex(mk.programAsset(target, ZEC)), R.program_asset);
  assert.equal(hex(mk.callSource(OWNER, N)), R.call_source);
  assert.equal(hex(mk.callRefundSource(OWNER, N)), R.refund_source);
  assert.equal(hex(mk.payId(target, OWNER, fill(0x77))), R.pay_id);
  // Rust's change note: the market vectors' fixed one.
  const V = JSON.parse(readFileSync(new URL('./object-vectors.json', import.meta.url), 'utf8')).market;
  const change = { note: { asset: ZEC, amount: 2n * 10n ** 18n, owner: OWNER, nonce: fill(0x77) }, enc: { epk: unhex(V.change_epk), ciphertext: unhex(V.change_ciphertext) } };
  const bytes = mk.callIntent({
    caller: OWNER, codeHash: mk.programCodeHash(code), target, input: Uint8Array.of(0, 9, 9),
    attach: [{ asset: ZEC, amount: 2n * 10n ** 18n }], nonce: N, maxCycles: 1_000_000n,
    inputs: [{ commitment: fill(0xc1), nullifier: fill(0xd1) }], change: [change],
  });
  assert.equal(hex(bytes), R.call);
  // And the holder is shown it as a call, never as an unknown rule.
  const d = describe(typedIntent(bytes), { me: hex(OWNER) });
  assert.equal(d.title, 'Call');
  assert.equal(unknownProgram(d), false);
  const rows = Object.fromEntries(d.rows.map((r) => [r.label, r.parts.map((p) => p.text ?? p.id).join('')]));
  assert.match(rows.rule, /^the program's code/);
  assert.equal(rows.input, '3 bytes: 000909');
  assert.match(rows.attach, /^2 0e0e/);
});

const ZEC = '0e212262cb35bf6e88bc7d0a52b60a5cc70c2859b65966a2557229d2ea469201';
const PROGRAM = 'ab'.repeat(32);
const CODE = 'cd'.repeat(32);
const config = { id: 'testnet', chain: 212, rpcUrl: 'https://chain.test/', zecAsset: ZEC, collections: [], bridges: {} };
const identity = deriveIdentity('abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art');
const ctx = { config, identity };
let record;
let viewAnswer;
let terms = { fee_asset: ZEC, byte_price: '0', cycle_price: '0', max_cycles: 20000000 };
const asked = [];

globalThis.fetch = async (url, init) => {
  const body = JSON.parse(init.body);
  asked.push(body);
  const answer = (result) => new Response(JSON.stringify({ jsonrpc: '2.0', id: body.id, result }), { status: 200 });
  switch (body.method) {
    case 'zyn_program': return answer(body.program === PROGRAM ? record : null);
    case 'zyn_view': return answer(viewAnswer);
    case 'zyn_programTerms': return answer(terms);
    case 'zyn_market': return answer({ epoch: 5, pools: [], curves: [] });
    case 'zyn_bridged': return answer([]);
    default: return answer([]);
  }
};

const reset = () => {
  record = { program: PROGRAM, code: CODE, upgradable: false, balances: [], issued: [] };
  terms = { fee_asset: ZEC, byte_price: '0', cycle_price: '0', max_cycles: 20000000 };
};

test('a call with nothing attached can take nothing, and says so', async () => {
  reset();
  const plan = await METHODS.zyn_programCall.prepare(ctx, { program: PROGRAM, input: '0102', title: 'Count' });
  const rows = Object.fromEntries(plan.rows);
  assert.equal(plan.title, 'Run "Count" on a program');
  assert.equal(rows['You attach'], 'nothing');
  assert.equal(rows['Most this can take'], 'nothing');
  assert.equal(rows['Code can change'], 'no: it is fixed');
  assert.equal(rows.Input, '2 bytes');
  assert.equal(rows.Cycles, 'up to 5,000,000, free on this chain');
  assert.equal(rows.Code, CODE);
  assert.equal(plan.danger, false);
  // Nap read the record from the chain, by the address the site named.
  assert.ok(asked.some((b) => b.method === 'zyn_program' && b.program === PROGRAM));
});

test('a program whose admin can change its code says so', async () => {
  reset();
  record.upgradable = true;
  const rows = Object.fromEntries((await METHODS.zyn_programCall.prepare(ctx, { program: PROGRAM })).rows);
  assert.equal(rows['Code can change'], 'yes: its admin can replace it');
});

test('where cycles cost something, the budget is shown, and paying it is checked before asking', async () => {
  reset();
  terms.cycle_price = '1000000000'; // 1e-9 ZEC.zy a cycle
  // This wallet holds nothing: even a call that attaches nothing must pay its budget.
  await assert.rejects(METHODS.zyn_programCall.prepare(ctx, { program: PROGRAM, maxCycles: 2_000_000 }), /does not hold enough ZEC\.zy \(that needs 0\.002\)/);
  await assert.rejects(METHODS.zyn_programCall.prepare(ctx, { program: PROGRAM, maxCycles: 30_000_000 }), /above this chain's limit/);
  terms = null;
  await assert.rejects(METHODS.zyn_programCall.prepare(ctx, { program: PROGRAM }), /not open on this chain/);
});

test('what Nap refuses before asking', async () => {
  reset();
  const refuse = (p, re) => assert.rejects(METHODS.zyn_programCall.prepare(ctx, p), re);
  await refuse({ program: 'xyz' }, /64 hex/);
  await refuse({ program: 'cd'.repeat(32) }, /no program at that address/);
  await refuse({ program: PROGRAM, code: 'ee'.repeat(32) }, /not the code the site expected/);
  await refuse({ program: PROGRAM, input: 'ABCD' }, /lowercase hex/);
  await refuse({ program: PROGRAM, input: '0'.repeat(2 * 16 * 1024 + 2) }, /at most 16 KiB/);
  await refuse({ program: PROGRAM, attach: { asset: ZEC, amount: '1' } }, /a list/);
  await refuse({ program: PROGRAM, attach: [{ asset: ZEC, amount: '1' }, { asset: ZEC, amount: '2' }] }, /different asset/);
  await refuse({ program: PROGRAM, attach: [{ asset: ZEC, amount: '0' }] }, /greater than zero/);
  await refuse({ program: PROGRAM, attach: Array.from({ length: 9 }, (_, i) => ({ asset: String(i).repeat(64), amount: '1' })) }, /at most 8/);
  await refuse({ program: PROGRAM, maxCycles: 0 }, /maxCycles/);
  await refuse({ program: PROGRAM, maxCycles: 60_000_000 }, /maxCycles/);
  // Attaching what the wallet does not hold is refused, naming only what was asked.
  await assert.rejects(METHODS.zyn_programCall.prepare(ctx, { program: PROGRAM, attach: [{ asset: ZEC, amount: '5' }] }), /does not hold enough ZEC\.zy \(that needs 5\)/);
});

test('a view is public and its refusal is the program\'s own words, printable only', async () => {
  reset();
  viewAnswer = { output: '0300000000000000', cycles: 123 };
  assert.deepEqual(await METHODS.zyn_programView.run(ctx, { program: PROGRAM, input: '02' }), { output: '0300000000000000', cycles: 123 });
  assert.equal(METHODS.zyn_programView.kind, 'public');
  assert.equal(METHODS.zyn_programInfo.kind, 'public');
  viewAnswer = { failed: { program: PROGRAM, code: 1, message: hex(new TextEncoder().encode('no \u001b[31mway')) } };
  await assert.rejects(METHODS.zyn_programView.run(ctx, { program: PROGRAM }), /The program refused: no \?\[31mway/);
  // A view sends no caller: the node takes none.
  assert.ok(asked.filter((b) => b.method === 'zyn_view').every((b) => !('caller' in b)));
});

test('payments a program makes to this wallet are found from its nonces, like any claim', async () => {
  const { claimSources } = await import('../src/ledger.js');
  const ids = claimSources(identity, 1);
  const source = mk.callSource(identity.account, mk.marketNonce(identity.secretKey, 0));
  for (const id of mk.claimIds(source)) assert.ok(ids.includes(hex(id)), 'a call\'s claims are among the ones a restore looks for');
  for (const id of mk.refundIds(identity.account, mk.marketNonce(identity.secretKey, 0))) assert.ok(ids.includes(hex(id)), 'and its refunds');
});
