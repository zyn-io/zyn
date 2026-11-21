// The SDK against bytes Rust produced.
//
// `apps/nap-web/tests/object-vectors.json` is printed by `zyn-object-vectors`
// and pinned by `zynzapd/tests/object_vectors_are_pinned.rs`. Every intent
// below is rebuilt from the same fixed inputs `zynzapd/src/market_vectors.rs`
// uses, and must equal Rust's `encode_intent` byte for byte.

import test from 'node:test';
import assert from 'node:assert/strict';
import { ed25519 } from '@noble/curves/ed25519.js';
import {
  build, encodeOp, hex, unhex, PROGRAM, vmId, accountOf, signingPayload, signFrame, RawKeySigner,
  poolId, lpAsset, orderId, claimId, tokenOf, commitId, liquidityId, itemAsset, lendSource,
  viewingKey, viewingSecret, nullifierKey, commitment, id, nullifierOf, openNote, sealNote, scan, type Output, type Input, type ProofStep, type Op,
} from '../src/index.ts';
import { rustVectors as V, fill } from './helpers.ts';

const M = V.market;
const ZEC = fill(0x0e), TOKEN = fill(0xe0), OWNER = fill(0xa1), NONCE = fill(0x6e);
const change: Output = {
  note: { asset: ZEC, amount: 2n * 10n ** 18n, owner: OWNER, nonce: fill(0x77) },
  enc: { epk: unhex(M.change_epk), ciphertext: unhex(M.change_ciphertext) },
};
const inputs: Input[] = [{ commitment: fill(0xc1), nullifier: fill(0xd1) }, { commitment: fill(0xc2), nullifier: fill(0xd2) }];
const W = 10n ** 18n;
const pool = poolId(ZEC, TOKEN);
const proof: ProofStep[] = (M.draw_proof as string).split(',').map((s) => ({ sibling: unhex(s.slice(0, 64)), nodeIsRight: s[64] === '1' }));
const itemOut = (serial: number): Output => ({ note: { ...change.note, asset: itemAsset(TOKEN, serial), amount: W }, enc: change.enc });
const position = lendSource(OWNER, NONCE);
const lotSource = id('objectvm.lend-lot.v1', position);

test('program ids equal the ones Rust printed', () => {
  const pairs: [keyof typeof PROGRAM, string][] = [
    ['amm-swap', 'program_amm_swap'], ['add-liquidity', 'program_add_liquidity'], ['remove-liquidity', 'program_remove_liquidity'],
    ['claim', 'program_claim'], ['launch-create', 'program_launch_create'], ['launch-commit', 'program_launch_commit'],
    ['withdraw', 'program_withdraw'], ['dao', 'program_dao'], ['route', 'program_route'], ['curve-create', 'program_curve_create'],
    ['curve-trade', 'program_curve_trade'], ['sale-tickets', 'program_sale_tickets'], ['sale-claim', 'program_sale_claim'],
    ['sale-mint', 'program_sale_mint'], ['lend-supply', 'program_lend_supply'], ['lend-withdraw', 'program_lend_withdraw'],
    ['lend-open', 'program_lend_open'], ['lend-repay', 'program_lend_repay'], ['lend-collateral', 'program_lend_collateral'],
    ['lend-bid', 'program_lend_bid'],
  ];
  for (const [name, key] of pairs) assert.equal(PROGRAM[name], M[key], name);
  assert.equal(PROGRAM['register-viewing-key'], V.programs.register_viewing_key);
  assert.equal(PROGRAM['private-transfer'], V.programs.private_transfer);
  assert.equal(PROGRAM['place-offer'], V.programs.place_offer);
  assert.equal(PROGRAM['take-offer'], V.programs.take_offer);
});

test('derived ids equal the ones Rust printed', () => {
  assert.equal(hex(pool), M.pool_id);
  assert.equal(hex(lpAsset(pool)), M.lp_asset);
  assert.equal(hex(tokenOf(OWNER, NONCE)), M.token_of);
  assert.equal(hex(orderId(OWNER, NONCE)), M.order_id);
  assert.equal(hex(commitId(OWNER, NONCE)), M.commit_id);
  assert.equal(hex(liquidityId(OWNER, NONCE)), M.liquidity_id);
  assert.equal(hex(claimId(orderId(OWNER, NONCE), 0)), M.claim_id_order_0);
  assert.equal(hex(itemAsset(TOKEN, 7)), M.item_asset_serial_7);
  assert.equal(hex(position), M.lend_source);
});

const cases: [string, string, () => Op][] = [
  ['create_pool', 'CreatePool', () => build.CreatePool({ provider: OWNER, assetA: ZEC, assetB: TOKEN, amountA: 10n * W, amountB: 40n * W, feeBps: 30, nonce: NONCE, inputs, change: [change] })],
  ['add_liquidity', 'AddLiquidity', () => build.AddLiquidity({ provider: OWNER, pool, amountA: W, amountB: 4n * W, minShares: 12345n, nonce: NONCE, inputs, change: [change] })],
  ['remove_liquidity', 'RemoveLiquidity', () => build.RemoveLiquidity({ provider: OWNER, pool, shares: 3n * W, minA: 1n, minB: 2n, nonce: NONCE, inputs, change: [change] })],
  ['swap', 'Swap', () => build.Swap({ trader: OWNER, pool, sellA: true, amountIn: 5n * W, minOut: 4_900_000_000_000_000_000n, nonce: NONCE, inputs, change: [change] })],
  ['member_pass', 'MemberPass', () => build.MemberPass({ holder: OWNER, collection: TOKEN, item: fill(0xc1), pass: unhex(M.dao_pass) })],
  ['propose', 'Propose', () => build.Propose({ proposer: OWNER, collection: TOKEN, item: fill(0xc1), text: fill(0x7a), pay: { asset: ZEC, amount: 3n * W, to: fill(0xb0) } })],
  ['propose_no_pay', 'Propose', () => build.Propose({ proposer: OWNER, collection: TOKEN, item: fill(0xc1), text: fill(0x7a), pay: null })],
  ['propose_zyn', 'ProposeZyn', () => build.ProposeZyn({ proposer: OWNER, collection: TOKEN, item: fill(0xc1), text: fill(0x7a) })],
  ['vote', 'Vote', () => build.Vote({ voter: OWNER, collection: TOKEN, proposal: 7, choice: 1, items: [fill(0xc1), fill(0xc2)] })],
  ['route', 'Route', () => build.Route({
    trader: OWNER, hops: [{ kind: 'curveSell', token: TOKEN }, { kind: 'pool', pool, sellA: false }, { kind: 'curveBuy', token: fill(0xe1) }],
    amountIn: 125_000n * W, minOut: 4_900_000_000_000_000_000n, nonce: NONCE, inputs, change: [change],
  })],
  ['claim', 'Claim', () => build.Claim({ owner: OWNER, claims: [claimId(orderId(OWNER, NONCE), 0), claimId(orderId(OWNER, NONCE), 1)], outputs: [change] })],
  ['create_launch', 'CreateLaunch', () => build.CreateLaunch({
    creator: OWNER, nonce: NONCE, quote: ZEC, totalSupply: 1_000_000n * W, saleSupply: 600_000n * W, poolSupply: 200_000n * W,
    softCap: 10n * W, hardCap: 100n * W, poolBps: 5000, feeBps: 30, closesAtEpoch: 4321, meta: fill(0x4d),
  })],
  ['redeem', 'Redeem', () => build.Redeem({ holder: OWNER, asset: TOKEN, inputs })],
  ['list', 'List', () => build.List({ seller: OWNER, item: fill(0xc1), itemNullifier: fill(0xd1), priceAsset: ZEC, priceAmount: 2n * W, expiresAtEpoch: 99_999, nonce: NONCE })],
  ['cancel_offer', 'CancelOffer', () => build.CancelOffer({ seller: OWNER, item: fill(0xc1) })],
  ['take_offer', 'TakeOffer', () => build.TakeOffer({ buyer: OWNER, item: fill(0xc1), itemNullifier: fill(0xd1), payment: inputs, outputs: [change] })],
  ['withdraw', 'Withdraw', () => build.Withdraw({ holder: OWNER, inputs, asset: ZEC, amount: 3n * W, destination: fill(0xde), outputs: [change] })],
  ['commit', 'Commit', () => build.Commit({ buyer: OWNER, launch: TOKEN, amount: 7n * W, nonce: NONCE, inputs, change: [change] })],
  ['create_curve', 'CreateCurve', () => build.CreateCurve({ creator: OWNER, nonce: NONCE, quote: ZEC, meta: fill(0x4d), inputs, change: [change] })],
  ['curve_trade', 'CurveTrade', () => build.CurveTrade({ trader: OWNER, token: TOKEN, buy: true, amountIn: W, minOut: 12_500n * W /* objectvm::curve::LOT */, nonce: NONCE, inputs, change: [change] })],
  ['buy_tickets', 'BuyTickets', () => build.BuyTickets({ buyer: OWNER, collection: TOKEN, count: 3, nonce: NONCE, inputs, change: [change] })],
  ['claim_items', 'ClaimItems', () => build.ClaimItems({ buyer: OWNER, collection: TOKEN, nonce: NONCE, k: 1, serials: [7, 1], proof, items: [itemOut(7), itemOut(1)], inputs, change: [change] })],
  ['claim_voucher_items', 'ClaimVoucherItems', () => build.ClaimVoucherItems({ buyer: OWNER, collection: TOKEN, secret: NONCE, k: 2, serials: [7, 1], proof, items: [itemOut(7), itemOut(1)], inputs, change: [change] })],
  ['fund_sale_credit', 'FundSaleCredit', () => build.FundSaleCredit({ funder: OWNER, collection: TOKEN, amount: 3n * W, nonce: NONCE, inputs, change: [change] })],
  ['redeem_credit', 'RedeemCredit', () => build.RedeemCredit({ buyer: OWNER, collection: TOKEN, secret: NONCE })],
  ['mint_open', 'MintOpen', () => build.MintOpen({ buyer: OWNER, collection: TOKEN, serial: 11, proof, item: itemOut(11), nonce: NONCE, inputs, change: [change] })],
  ['claim_deposit', 'ClaimDeposit', () => build.ClaimDeposit({ owner: OWNER, secret: NONCE, asset: unhex(M.bridged_sol_devnet), output: { note: { ...change.note, asset: unhex(M.bridged_sol_devnet) }, enc: change.enc } })],
  ['lend_supply', 'LendSupply', () => build.LendSupply({ lender: OWNER, asset: ZEC, amount: 3n * W, nonce: NONCE, inputs, change: [change] })],
  ['lend_withdraw', 'LendWithdraw', () => build.LendWithdraw({ lender: OWNER, asset: ZEC, shares: 3n * W, nonce: NONCE, inputs, change: [change] })],
  ['lend_open', 'LendOpen', () => build.LendOpen({ borrower: OWNER, collateralAsset: ZEC, collateral: 5n * W, borrowAsset: TOKEN, amount: W, nonce: NONCE, inputs, change: [change] })],
  ['lend_repay', 'LendRepay', () => build.LendRepay({ borrower: OWNER, position, amount: W, nonce: NONCE, inputs, change: [change] })],
  ['lend_add_collateral', 'LendAddCollateral', () => build.LendAddCollateral({ borrower: OWNER, position, amount: W, inputs, change: [change] })],
  ['lend_remove_collateral', 'LendRemoveCollateral', () => build.LendRemoveCollateral({ borrower: OWNER, position, amount: W, nonce: NONCE })],
  ['lend_bid', 'LendBid', () => build.LendBid({ bidder: OWNER, lot: lotSource, pay: W, nonce: NONCE, inputs, change: [change] })],
];

for (const [key, name, make] of cases) {
  test(`${name} (${key}) encodes to the bytes Rust encoded`, () => {
    const op = make();
    assert.equal(op.op, name);
    assert.equal(hex(encodeOp(op)), M[key]);
  });
}

test('the fixture covers every user-facing op the SDK builds, except those Rust vectors do not (covered by rust-extra and the round trip)', async () => {
  const { OP_NAMES } = await import('../src/index.ts');
  const covered = new Set(cases.map((c) => c[1]).concat(['Spend', 'Register']));
  const missing = OP_NAMES.filter((n) => !covered.has(n));
  assert.deepEqual(missing.sort(), ['Call', 'Deploy', 'FundProgram', 'LendInsure', 'PayCancel', 'PayCreate', 'PayOnce', 'PayRefund', 'PayTopUp', 'PlaceOffer', 'TeamVote', 'Upgrade', 'UploadCode']);
});

test('Register and Spend equal the fixture', () => {
  const seed = new TextEncoder().encode(V.seed_utf8);
  assert.equal(hex(viewingKey(seed, 0)), V.viewing_key);
  assert.equal(hex(nullifierKey(seed, 0)), V.nullifier_key);
  const owner = unhex(V.owner);
  const reg = build.Register({ account: owner, viewing: viewingKey(seed, 0) });
  assert.equal(hex(encodeOp(reg)), V.register_intent);
  const note = { asset: unhex(V.note.asset), amount: BigInt(V.note.amount), owner, nonce: unhex(V.note.nonce) };
  const commit = commitment(note);
  assert.equal(hex(commit), V.commitment);
  assert.equal(hex(nullifierOf(nullifierKey(seed, 0), commit)), V.nullifier);
  const spend = build.Spend({
    spender: owner, inputs: [{ commitment: commit, nullifier: nullifierOf(nullifierKey(seed, 0), commit) }],
    outputs: [{ note: { asset: note.asset, amount: BigInt(V.spend.out_amount), owner: unhex(V.spend.out_owner), nonce: unhex(V.spend.out_nonce) }, enc: { epk: unhex(V.spend.out_epk), ciphertext: unhex(V.spend.out_ciphertext) } }],
  });
  assert.equal(hex(encodeOp(spend)), V.spend.intent);
});

test('a note opens with the viewing key it was sealed to, and not with another', () => {
  const seed = new TextEncoder().encode(V.seed_utf8);
  const sealed = { epk: unhex(V.epk), ciphertext: unhex(V.ciphertext) };
  const n = openNote(viewingSecret(seed, 0), sealed.epk, sealed.ciphertext);
  assert.ok(n);
  assert.equal(hex(n.asset), V.note.asset);
  assert.equal(n.amount, BigInt(V.note.amount));
  assert.equal(openNote(new Uint8Array(32).fill(5), sealed.epk, sealed.ciphertext), null);
});

test('signing payload and the whole signed frame equal Rust bit for bit (Ed25519 is deterministic)', async () => {
  const S = V.signed;
  const secret = unhex(S.seed);
  const signer = new RawKeySigner(secret);
  assert.equal(hex(signer.account), S.account);
  assert.equal(hex(vmId()), S.vm_id);
  const seed = new TextEncoder().encode(V.seed_utf8);
  const op = build.Register({ account: signer.account, viewing: viewingKey(seed, 0) });
  const env = { chain: S.chain, validUntilEpoch: BigInt(S.valid_until_epoch) };
  assert.equal(hex(signingPayload(env, op)), S.payload);
  assert.equal(hex(await signFrame(signer, env, op)), S.frame);
});

test('a frame is refused client-side when the signer is not the acting account (S14)', async () => {
  const signer = new RawKeySigner(fill(7));
  const op = build.Register({ account: fill(0x42), viewing: fill(1) });
  await assert.rejects(() => signFrame(signer, { chain: 212, validUntilEpoch: 10n }, op), /different account/);
});

test('every account id is a function of the scheme tag and key', () => {
  const pub = ed25519.getPublicKey(fill(7));
  assert.equal(hex(accountOf(pub)), V.signed.account);
});

test('sealed notes round trip and scan keeps only own, unspent, correctly paired notes', () => {
  const seed = new TextEncoder().encode('sdk test seed');
  const keys = { viewingSecret: viewingSecret(seed, 0), nullifierKey: nullifierKey(seed, 0), owner: fill(9) };
  const note = { asset: fill(1), amount: 5n * W, owner: keys.owner, nonce: fill(2) };
  const sealed = sealNote(viewingKey(seed, 0), fill(3), note);
  const c = commitment(note);
  const feed = { outputs: [{ commitment: hex(c), epk: hex(sealed.epk), ciphertext: hex(sealed.ciphertext) }], nullifiers: [] as string[] };
  assert.equal(scan(feed, keys).balances.get(hex(fill(1))), 5n * W);
  // spent
  assert.equal(scan({ ...feed, nullifiers: [hex(nullifierOf(keys.nullifierKey, c))] }, keys).held.length, 0);
  // a mirror pairing the ciphertext with someone else's commitment
  assert.equal(scan({ ...feed, outputs: [{ ...feed.outputs[0], commitment: hex(fill(7)) }] }, keys).held.length, 0);
  // garbage entries are skipped, not thrown on
  assert.equal(scan({ outputs: [{ commitment: 'zz', epk: 'zz', ciphertext: 'zz' }, { commitment: '', epk: '00', ciphertext: '' }], nullifiers: [] }, keys).held.length, 0);
});
