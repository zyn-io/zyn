//! S13 completeness, op by op: change any byte of an intent's encoding and
//! either what a wallet shows changes, or the byte is delivery data (a created
//! note's nonce or sealed copy) that decides nothing about who owns what.
//!
//! Every op has a sample with every list non-empty and every option present,
//! so every byte of every field is flipped. A flip that still decodes to a
//! different intent must change `typed::readable`, or leave the intent equal
//! once delivery data is blanked. `intentHash` must change either way.

use objectvm::typed::{self, readable, typed_intent};
use objectvm::{dao, route, witness, ObjectVm, Op, Output};
use zyn_vm::auth::{eip712_digest, eip712_digest_at, Authorization};
use zyn_vm::commit::ProofStep;
use zyn_vm::eip712::{TypedData, Value};
use zyn_vm::note_enc::EncryptedNote;
use zyn_vm::object::Note;
use zyn_vm::program::{self, ProgramId};
use zyn_vm::read::Decoder;
use zyn_vm::spec::MicrochainVm;
use zyn_vm::Fixed;

fn h(n: u8) -> [u8; 32] {
    let mut x = [n; 32];
    x[0] = 0xA0 ^ n;
    x
}

fn f(n: i128) -> Fixed {
    Fixed(n * 1_000_000_000_000_000 + 7)
}

fn out(n: u8) -> Output {
    Output {
        note: Note { asset: h(n), amount: f(n as i128), owner: h(n + 1), nonce: h(n + 2) },
        enc: EncryptedNote { epk: h(n + 3), ciphertext: vec![n, n + 1, n + 2] },
    }
}

fn enc(n: u8) -> EncryptedNote {
    EncryptedNote { epk: h(n), ciphertext: vec![n, 9] }
}

fn ins(n: u8) -> Vec<([u8; 32], [u8; 32])> {
    vec![(h(n), h(n + 1)), (h(n + 2), h(n + 3))]
}

fn pf() -> Vec<ProofStep> {
    vec![ProofStep { sibling: h(90), node_is_right: true }, ProofStep { sibling: h(91), node_is_right: false }]
}

fn body() -> witness::Body {
    witness::Body {
        spender: h(70),
        witness: h(71),
        inputs: ins(72),
        outputs: vec![witness::LockedOutput { output: out(76), nullifier: h(80) }],
    }
}

fn cert() -> Vec<witness::Cosig> {
    vec![witness::Cosig { index: 1, signature: [0x33; 64] }]
}

fn p() -> ProgramId {
    program::private_transfer()
}

/// One of every op, with every field distinct.
fn sample(name: &str) -> Op {
    let p = p();
    match name {
        "Mint" => Op::Mint { asset: h(1), amount: f(2), owner: h(3), nonce: h(4) },
        "Spend" => Op::Spend { spender: h(1), program: p, inputs: ins(2), outputs: vec![out(10), out(20)] },
        "SettleExit" => Op::SettleExit { program: p, index: 7, txid: h(2) },
        "Register" => Op::Register { account: h(1), program: p, viewing: h(2) },
        "Withdraw" => Op::Withdraw { holder: h(1), program: p, inputs: ins(2), asset: h(6), amount: f(3), destination: h(7), outputs: vec![out(10)] },
        "Deposit" => Op::Deposit { program: p, asset: h(1), amount: f(2), owner: h(3), nonce: h(4), enc: enc(5), external_ref: h(6) },
        "PlaceOffer" => Op::PlaceOffer { seller: h(1), program: p, item: h(2), price_asset: h(3), price_amount: f(4), expires_at_epoch: 500 },
        "CancelOffer" => Op::CancelOffer { seller: h(1), program: p, item: h(2) },
        "TakeOffer" => Op::TakeOffer { buyer: h(1), program: p, item: h(2), item_nullifier: h(3), payment: ins(4), outputs: vec![out(10), out(20)] },
        "CreatePool" => Op::CreatePool { provider: h(1), program: p, asset_a: h(2), asset_b: h(3), amount_a: f(4), amount_b: f(5), fee_bps: 30, inputs: ins(6), change: vec![out(10)], nonce: h(9) },
        "AddLiquidity" => Op::AddLiquidity { provider: h(1), program: p, pool: h(2), amount_a: f(3), amount_b: f(4), min_shares: f(5), inputs: ins(6), change: vec![out(10)], nonce: h(9) },
        "RemoveLiquidity" => Op::RemoveLiquidity { provider: h(1), program: p, pool: h(2), shares: f(3), min_a: f(4), min_b: f(5), inputs: ins(6), change: vec![out(10)], nonce: h(9) },
        "Swap" => Op::Swap { trader: h(1), program: p, pool: h(2), sell_a: true, amount_in: f(3), min_out: f(4), inputs: ins(5), change: vec![out(10)], nonce: h(9) },
        "Claim" => Op::Claim { owner: h(1), program: p, claims: vec![h(2), h(3)], outputs: vec![out(10)] },
        "CreateLaunch" => Op::CreateLaunch {
            creator: h(1),
            program: p,
            nonce: h(2),
            quote: h(3),
            total_supply: f(4),
            sale_supply: f(5),
            pool_supply: f(6),
            soft_cap: f(7),
            hard_cap: f(8),
            pool_bps: 2000,
            fee_bps: 100,
            closes_at_epoch: 900,
            meta: h(9),
        },
        "Commit" => Op::Commit { buyer: h(1), program: p, launch: h(2), amount: f(3), inputs: ins(4), change: vec![out(10)], nonce: h(9) },
        "SetFees" => Op::SetFees { program: p, bridge_bps: 50 },
        "RegisterCollection" => Op::RegisterCollection { program: p, asset: h(1), creator: h(2), quote: h(3), fee_bps: 500, cap: 4444 },
        "DepositWithFee" => Op::DepositWithFee { program: p, asset: h(1), gross: f(2), amount: f(3), owner: h(4), nonce: h(5), enc: enc(6), external_ref: h(7) },
        "Redeem" => Op::Redeem { holder: h(1), program: p, asset: h(2), inputs: ins(3) },
        "List" => Op::List { seller: h(1), program: p, item: h(2), item_nullifier: h(3), price_asset: h(4), price_amount: f(5), expires_at_epoch: 600, nonce: h(6) },
        "MintItem" => Op::MintItem { program: p, collection: h(1), serial: 12, owner: h(2), nonce: h(3), enc: enc(4) },
        "CreateCurve" => Op::CreateCurve { creator: h(1), program: p, nonce: h(2), quote: h(3), meta: h(4), inputs: ins(5), change: vec![out(10)] },
        "CurveTrade" => Op::CurveTrade { trader: h(1), program: p, token: h(2), buy: true, amount_in: f(3), min_out: f(4), inputs: ins(5), change: vec![out(10)], nonce: h(9) },
        "SetCurveTerms" => Op::SetCurveTerms { program: p, fee_bps: 100, bond: f(2) },
        "Route" => Op::Route {
            trader: h(1),
            program: p,
            hops: vec![route::Hop::CurveSell { token: h(2) }, route::Hop::Pool { pool: h(3), sell_a: true }, route::Hop::CurveBuy { token: h(4) }],
            amount_in: f(5),
            min_out: f(6),
            inputs: ins(7),
            change: vec![out(10)],
            nonce: h(9),
        },
        "GateSale" => Op::GateSale { program: p, collection: h(1), base: 3 },
        "AllowBuyers" => Op::AllowBuyers { program: p, collection: h(1), keys: vec![h(2), h(3)] },
        "SetDao" => Op::SetDao { program: p, collection: h(1), backers: 5, voting_epochs: 100, quorum_bps: 2000 },
        "DaoClock" => Op::DaoClock { program: p, height: 3_000_000, hash: h(2) },
        "SetDaoTerms" => Op::SetDaoTerms { program: p, collection: h(1), backers: 5, window_blocks: 1152, quorum_bps: 2000 },
        "MemberPass" => Op::MemberPass { holder: h(1), program: p, collection: h(2), item: h(3), pass: h(4) },
        "Propose" => Op::Propose { proposer: h(1), program: p, collection: h(2), item: h(3), text: h(4), pay: Some(dao::Payment { asset: h(5), amount: f(6), to: h(7) }) },
        "Vote" => Op::Vote { voter: h(1), program: p, collection: h(2), proposal: 3, items: vec![h(4), h(5)], choice: 1 },
        "SetZynTrack" => Op::SetZynTrack { program: p, collection: h(1), team: h(2), rule: 1, share_bps: 3000 },
        "ProposeZyn" => Op::ProposeZyn { proposer: h(1), program: p, collection: h(2), item: h(3), text: h(4) },
        "TeamVote" => Op::TeamVote { team: h(1), program: p, collection: h(2), proposal: 3, choice: 2 },
        "SetCurveQuote" => Op::SetCurveQuote { program: p, quote: h(1), graduation_mc: f(2), bond: f(3) },
        "SetSale" => Op::SetSale { program: p, collection: h(1), ticket_price: f(2), claim_price: f(3), open_price: f(4), treasury_bps: 1000 },
        "BuyTickets" => Op::BuyTickets { buyer: h(1), program: p, collection: h(2), count: 3, nonce: h(4), inputs: ins(5), change: vec![out(10)] },
        "CloseSale" => Op::CloseSale { program: p, collection: h(1), zcash_height: 3_100_000, zcash_hash: h(2) },
        "PostDraw" => Op::PostDraw { program: p, collection: h(1), root: h(2) },
        "ClaimItems" => Op::ClaimItems { buyer: h(1), program: p, collection: h(2), nonce: h(3), k: 4, serials: vec![5, 6], proof: pf(), items: vec![out(10)], inputs: ins(30), change: vec![out(20)] },
        "PostOpenMint" => Op::PostOpenMint { program: p, collection: h(1), root: h(2), count: 4000 },
        "SetOpenTerms" => Op::SetOpenTerms { program: p, collection: h(1), listed_price: f(2), cap: 20, unbacked_credit: true },
        "MintOpen" => Op::MintOpen { buyer: h(1), program: p, collection: h(2), serial: 3, proof: pf(), item: out(10), nonce: h(4), inputs: ins(30), change: vec![out(20)] },
        "SetVoucherCap" => Op::SetVoucherCap { program: p, collection: h(1), cap: 100 },
        "FundSaleCredit" => Op::FundSaleCredit { funder: h(1), program: p, collection: h(2), amount: f(3), nonce: h(4), inputs: ins(5), change: vec![out(10)] },
        "PostCredit" => Op::PostCredit { program: p, collection: h(1), burn: h(2), commitment: h(3), amount: f(4) },
        "RedeemCredit" => Op::RedeemCredit { buyer: h(1), program: p, collection: h(2), secret: h(3) },
        "PostVoucher" => Op::PostVoucher { program: p, collection: h(1), burn: h(2), commitment: h(3), count: 4 },
        "ClaimVoucherItems" => Op::ClaimVoucherItems { buyer: h(1), program: p, collection: h(2), secret: h(3), k: 4, serials: vec![5, 6], proof: pf(), items: vec![out(10)], inputs: ins(30), change: vec![out(20)] },
        "RegisterBridged" => Op::RegisterBridged { program: p, network: b"solana".to_vec(), origin: vec![1, 2, 3, 4], decimals: 9 },
        "DepositCommitted" => Op::DepositCommitted { program: p, asset: h(1), gross: f(2), external_ref: h(3), commitment: h(4) },
        "ClaimDeposit" => Op::ClaimDeposit { owner: h(1), program: p, secret: h(2), asset: h(3), output: out(10) },
        "LendList" => Op::LendList { program: p, asset: h(1), max_ltv_bps: 7000, liquidation_bps: 8000, penalty_bps: 500 },
        "LendPrices" => Op::LendPrices { program: p, at: 1_700_000_000, prices: vec![(h(1), f(2)), (h(3), f(4))] },
        "LendSupply" => Op::LendSupply { lender: h(1), program: p, asset: h(2), amount: f(3), nonce: h(4), inputs: ins(5), change: vec![out(10)] },
        "LendWithdraw" => Op::LendWithdraw { lender: h(1), program: p, asset: h(2), shares: f(3), nonce: h(4), inputs: ins(5), change: vec![out(10)] },
        "LendOpen" => Op::LendOpen { borrower: h(1), program: p, collateral_asset: h(2), collateral: f(3), borrow_asset: h(4), amount: f(5), nonce: h(6), inputs: ins(7), change: vec![out(10)] },
        "LendRepay" => Op::LendRepay { borrower: h(1), program: p, position: h(2), amount: f(3), nonce: h(4), inputs: ins(5), change: vec![out(10)] },
        "LendAddCollateral" => Op::LendAddCollateral { borrower: h(1), program: p, position: h(2), amount: f(3), inputs: ins(5), change: vec![out(10)] },
        "LendRemoveCollateral" => Op::LendRemoveCollateral { borrower: h(1), program: p, position: h(2), amount: f(3), nonce: h(4) },
        "LendLimits" => Op::LendLimits { program: p, asset: h(1), collateral_cap: f(2), borrow_cap: f(3), min_borrow_usd: f(4) },
        "LendBid" => Op::LendBid { bidder: h(1), program: p, lot: h(2), pay: f(3), nonce: h(4), inputs: ins(5), change: vec![out(10)] },
        "LendRules" => Op::LendRules { program: p, version: 2 },
        "LendTime" => Op::LendTime { program: p, at: 1_700_000_000 },
        "LendInsure" => Op::LendInsure { donor: h(1), program: p, asset: h(2), amount: f(3), inputs: ins(5), change: vec![out(10)] },
        "WitnessBond" => Op::WitnessBond { operator: h(1), program: p, keys: vec![h(2), h(3), h(4)], threshold: 2, asset: h(5), amount: f(6), until_epoch: 300_000, inputs: ins(7), change: vec![out(10)] },
        "ReleaseBond" => Op::ReleaseBond { operator: h(1), program: p, witness: h(2), payout: out(10) },
        "Lock" => Op::Lock { owner: h(1), program: p, witness: h(2), expires_at_epoch: 5000, notes: ins(3) },
        "Unlock" => Op::Unlock { owner: h(1), program: p, notes: vec![h(2), h(3)] },
        "WitnessedSpend" => Op::WitnessedSpend { program: p, body: body(), cert: cert() },
        "CloseBond" => Op::CloseBond { closer: h(1), program: p, witness: h(2) },
        "ClaimEquivocation" => Op::ClaimEquivocation { claimant: h(1), program: p, body: body(), cert: cert(), payout: out(10), deposit_inputs: ins(20), deposit_change: vec![out(30)] },
        "SetProgramTerms" => Op::SetProgramTerms { program: p, fee_asset: h(1), byte_price: f(2), cycle_price: f(3), max_cycles: 9_000_000 },
        "Deploy" => Op::Deploy { deployer: h(1), program: p, code_hash: h(2), code: vec![1, 2, 3], salt: h(3), admin: Some(h(4)), allowance: 4096, init: vec![5, 6], nonce: h(5), max_cycles: 1_000_000, inputs: ins(6), change: vec![out(10)] },
        "Call" => Op::Call { caller: h(1), program: p, target: h(2), input: vec![7, 8, 9], attach: vec![(h(3), f(4)), (h(5), f(6))], nonce: h(7), max_cycles: 2_000_000, inputs: ins(8), change: vec![out(20)] },
        "FundProgram" => Op::FundProgram { funder: h(1), program: p, target: h(2), bytes: 8192, inputs: ins(3), change: vec![out(10)] },
        "Upgrade" => Op::Upgrade { admin: h(1), program: p, target: h(2), code_hash: h(3), code: vec![4, 5], new_admin: Some(h(6)), inputs: ins(7), change: vec![out(10)] },
        "UploadCode" => Op::UploadCode { uploader: h(1), program: p, code: vec![1, 2, 3, 4], inputs: ins(5), change: vec![out(10)] },
        "PayCreate" => Op::PayCreate {
            payer: h(1), program: p, payee: h(2), asset: h(3), amount: f(4), every: objectvm::pay::Every::Months(2),
            first_due: 1_793_491_200, periods: Some(12), fund_periods: 3, reference: h(5), nonce: h(6), inputs: ins(7), change: vec![out(10)],
        },
        "PayTopUp" => Op::PayTopUp { payer: h(1), program: p, schedule: h(2), periods: 4, inputs: ins(5), change: vec![out(10)] },
        "PayCancel" => Op::PayCancel { payer: h(1), program: p, schedule: h(2) },
        "PayOnce" => Op::PayOnce { payer: h(1), program: p, payee: h(2), asset: h(3), amount: f(4), reference: h(5), nonce: h(6), inputs: ins(7), change: vec![out(10)] },
        "PayRefund" => Op::PayRefund { payee: h(1), program: p, payment: h(2), amount: f(3), inputs: ins(5), change: vec![out(10)] },
        "PayClock" => Op::PayClock { program: p, at: 1_793_491_200 },
        "PayFund" => Op::PayFund {
            program: p,
            terms: objectvm::pay::PayTerms {
                payer: h(1), asset: h(2), amount: f(3), every: objectvm::pay::Every::Days(30), first_due: 1_793_491_200, periods: Some(6),
                reference: h(4), nonce: h(5),
                ext: objectvm::pay::ScheduleExt { payout: h(6), refund: h(7), stop: objectvm::pay::Stop::Payer, public: true },
            },
            gross: f(8),
            external_ref: h(9),
        },
        "Seal" => Op::Seal,
        other => panic!("no sample for {other}: add one"),
    }
}

/// Delivery data blanked: a created note's nonce and sealed copy, and an
/// operator deposit's or mint's sealed copy.
fn without_delivery(op: &Op) -> Op {
    let mut op = op.clone();
    fn blank(o: &mut Output) {
        o.note.nonce = [0; 32];
        o.enc = EncryptedNote { epk: [0; 32], ciphertext: Vec::new() };
    }
    let blank_enc = |e: &mut EncryptedNote| *e = EncryptedNote { epk: [0; 32], ciphertext: Vec::new() };
    match &mut op {
        Op::Spend { outputs, .. } | Op::Withdraw { outputs, .. } | Op::TakeOffer { outputs, .. } | Op::Claim { outputs, .. } => outputs.iter_mut().for_each(blank),
        Op::CreatePool { change, .. }
        | Op::AddLiquidity { change, .. }
        | Op::RemoveLiquidity { change, .. }
        | Op::Swap { change, .. }
        | Op::Route { change, .. }
        | Op::CreateCurve { change, .. }
        | Op::CurveTrade { change, .. }
        | Op::BuyTickets { change, .. }
        | Op::FundSaleCredit { change, .. }
        | Op::LendSupply { change, .. }
        | Op::LendWithdraw { change, .. }
        | Op::LendOpen { change, .. }
        | Op::LendRepay { change, .. }
        | Op::LendAddCollateral { change, .. }
        | Op::LendInsure { change, .. }
        | Op::LendBid { change, .. }
        | Op::WitnessBond { change, .. }
        | Op::PayCreate { change, .. }
        | Op::PayTopUp { change, .. }
        | Op::PayOnce { change, .. }
        | Op::PayRefund { change, .. }
        | Op::Deploy { change, .. }
        | Op::Call { change, .. }
        | Op::FundProgram { change, .. }
        | Op::Upgrade { change, .. }
        | Op::UploadCode { change, .. }
        | Op::Commit { change, .. } => change.iter_mut().for_each(blank),
        Op::ClaimItems { change, items, .. } | Op::ClaimVoucherItems { change, items, .. } => change.iter_mut().chain(items.iter_mut()).for_each(blank),
        Op::MintOpen { change, item, .. } => {
            change.iter_mut().for_each(blank);
            blank(item);
        }
        Op::ClaimDeposit { output, .. } => blank(output),
        Op::ReleaseBond { payout, .. } => blank(payout),
        Op::WitnessedSpend { body, .. } => body.outputs.iter_mut().for_each(|o| blank(&mut o.output)),
        Op::ClaimEquivocation { body, payout, deposit_change, .. } => {
            body.outputs.iter_mut().for_each(|o| blank(&mut o.output));
            blank(payout);
            deposit_change.iter_mut().for_each(blank);
        }
        Op::Deposit { enc, .. } | Op::DepositWithFee { enc, .. } | Op::MintItem { enc, .. } => blank_enc(enc),
        _ => {}
    }
    op
}

fn decode(bytes: &[u8]) -> Option<Op> {
    let mut d = Decoder::new(bytes);
    let op = ObjectVm::decode_intent(&mut d)?;
    (d.remaining() == 0).then_some(op)
}

/// Every non-delivery field must appear: a flip of any byte that still
/// decodes changes the readable rendering, or is delivery data. Every flip
/// changes `intentHash`, and so the EIP-712 struct hash.
fn complete(name: &str) {
    let op = sample(name);
    let bytes = ObjectVm::encode_intent(&op);
    assert_eq!(decode(&bytes).as_ref(), Some(&op), "{name}: the sample round-trips");
    let shown = readable(&op);
    assert_eq!(shown.name, name, "the struct is named after the op");
    let full = typed_intent(&op);
    assert_eq!(full.fields.last().map(|(n, _)| n.as_str()), Some("intentHash"));
    let (mut changed, mut delivery) = (0, 0);
    for i in 0..bytes.len() {
        for x in [0x01u8, 0x80] {
            let mut m = bytes.clone();
            m[i] ^= x;
            let Some(other) = decode(&m) else { continue };
            if other == op {
                continue;
            }
            assert_ne!(typed_intent(&other).struct_hash(), full.struct_hash(), "{name}: byte {i} ^ {x:#x} leaves the signed rendering unchanged");
            if readable(&other) != shown {
                changed += 1;
            } else {
                assert_eq!(
                    without_delivery(&other),
                    without_delivery(&op),
                    "{name}: byte {i} ^ {x:#x} changes the intent but not what a wallet shows"
                );
                delivery += 1;
            }
        }
    }
    assert!(changed > 0 || matches!(op, Op::Seal), "{name}: no flip reached a rendered field");
    // A note's nonce and sealed copy are the only unrendered bytes, so an op
    // that creates no note has none.
    if op.created().is_empty() && !matches!(op, Op::Deposit { .. } | Op::DepositWithFee { .. } | Op::MintItem { .. }) {
        assert_eq!(delivery, 0, "{name}: unrendered bytes in an op that creates no note");
    }
}

macro_rules! per_op {
    ($($test:ident => $name:literal),* $(,)?) => {
        $( #[test] fn $test() { complete($name) } )*
        const COVERED: &[&str] = &[$($name),*];
    };
}

per_op! {
    mint => "Mint", spend => "Spend", settle_exit => "SettleExit", register => "Register",
    withdraw => "Withdraw", deposit => "Deposit", place_offer => "PlaceOffer", cancel_offer => "CancelOffer",
    take_offer => "TakeOffer", create_pool => "CreatePool", add_liquidity => "AddLiquidity",
    remove_liquidity => "RemoveLiquidity", swap => "Swap", claim => "Claim", create_launch => "CreateLaunch",
    commit => "Commit", set_fees => "SetFees", register_collection => "RegisterCollection",
    deposit_with_fee => "DepositWithFee", redeem => "Redeem", list => "List", mint_item => "MintItem",
    create_curve => "CreateCurve", curve_trade => "CurveTrade", set_curve_terms => "SetCurveTerms",
    route => "Route", gate_sale => "GateSale", allow_buyers => "AllowBuyers", set_dao => "SetDao",
    dao_clock => "DaoClock", set_dao_terms => "SetDaoTerms", member_pass => "MemberPass",
    propose => "Propose", vote => "Vote", set_zyn_track => "SetZynTrack", propose_zyn => "ProposeZyn",
    team_vote => "TeamVote", set_curve_quote => "SetCurveQuote", set_sale => "SetSale",
    buy_tickets => "BuyTickets", close_sale => "CloseSale", post_draw => "PostDraw",
    claim_items => "ClaimItems", post_open_mint => "PostOpenMint", set_open_terms => "SetOpenTerms",
    mint_open => "MintOpen", set_voucher_cap => "SetVoucherCap", fund_sale_credit => "FundSaleCredit",
    post_credit => "PostCredit", redeem_credit => "RedeemCredit", post_voucher => "PostVoucher",
    claim_voucher_items => "ClaimVoucherItems", register_bridged => "RegisterBridged",
    deposit_committed => "DepositCommitted", claim_deposit => "ClaimDeposit", lend_list => "LendList",
    lend_prices => "LendPrices", lend_supply => "LendSupply", lend_withdraw => "LendWithdraw",
    lend_open => "LendOpen", lend_repay => "LendRepay", lend_add_collateral => "LendAddCollateral",
    lend_remove_collateral => "LendRemoveCollateral", lend_limits => "LendLimits", lend_bid => "LendBid",
    lend_rules => "LendRules", lend_time => "LendTime", lend_insure => "LendInsure",
    witness_bond => "WitnessBond", release_bond => "ReleaseBond", lock => "Lock", unlock => "Unlock",
    witnessed_spend => "WitnessedSpend", claim_equivocation => "ClaimEquivocation", close_bond => "CloseBond",
    set_program_terms => "SetProgramTerms", deploy => "Deploy", call => "Call", fund_program => "FundProgram",
    upgrade => "Upgrade", upload_code => "UploadCode", pay_create => "PayCreate", pay_top_up => "PayTopUp",
    pay_cancel => "PayCancel", pay_once => "PayOnce", pay_refund => "PayRefund", pay_clock => "PayClock", pay_fund => "PayFund",
    seal => "Seal",
}

/// The variants of `enum Op`, read from the source, so a new op without a
/// rendering test fails here.
fn variants_in_source() -> Vec<String> {
    let src = include_str!("../src/lib.rs");
    let start = src.find("pub enum Op {").expect("enum Op");
    let end = start + src[start..].find("\n}\n").expect("end of enum Op");
    src[start..end]
        .lines()
        .filter_map(|l| {
            let t = l.strip_prefix("    ")?;
            if t.starts_with(' ') || t.starts_with('/') {
                return None;
            }
            let name: String = t.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
            (!name.is_empty() && name.chars().next().unwrap().is_ascii_uppercase()).then_some(name)
        })
        .collect()
}

#[test]
fn every_op_has_a_completeness_test() {
    let mut src = variants_in_source();
    let mut covered: Vec<String> = COVERED.iter().map(|s| s.to_string()).collect();
    src.sort();
    covered.sort();
    assert_eq!(src, covered);
    assert!(src.len() > 70, "read {} variants", src.len());
}

/// A rendering per op is a distinct EIP-712 type: two ops never share a
/// struct name, so a signature for one cannot be read as the other.
#[test]
fn every_op_renders_under_its_own_type() {
    let mut types: Vec<String> = COVERED.iter().map(|n| typed_intent(&sample(n)).encode_type()).collect();
    let n = types.len();
    types.sort();
    types.dedup();
    assert_eq!(types.len(), n);
}

fn field<'a>(td: &'a TypedData, name: &str) -> &'a Value {
    &td.fields.iter().find(|(n, _)| n == name).unwrap_or_else(|| panic!("{} has no {name}", td.name)).1
}

#[test]
fn an_amount_carries_its_asset_and_scale() {
    let td = readable(&sample("PlaceOffer"));
    let Value::Struct(a) = field(&td, "priceAmount") else { panic!() };
    assert_eq!(a.encode_type(), "Amount(bytes32 asset,int256 amount,uint256 decimals)");
    assert_eq!(field(a, "asset"), &Value::Bytes32(h(3)));
    assert_eq!(field(a, "amount"), &Value::int(f(4).0));
    assert_eq!(field(a, "decimals"), &Value::uint(18));
    // An amount whose asset a named object fixes says so by its type.
    let Value::Struct(u) = field(&readable(&sample("Swap")), "amountIn").clone() else { panic!() };
    assert_eq!(u.encode_type(), "Units(int256 amount,uint256 decimals)");
}

#[test]
fn a_withdrawal_shows_its_destination_and_a_note_its_owner() {
    let td = readable(&sample("Withdraw"));
    assert_eq!(field(&td, "destination"), &Value::Bytes32(h(7)));
    let Value::StructArray { items, .. } = field(&td, "outputs") else { panic!() };
    let n = &items[0];
    assert_eq!(n.encode_type(), "Note(bytes32 owner,Amount value)Amount(bytes32 asset,int256 amount,uint256 decimals)");
    assert_eq!(field(n, "owner"), &Value::Bytes32(out(10).note.owner));
}

#[test]
fn the_signing_account_and_program_come_first() {
    for name in COVERED {
        let op = sample(name);
        let td = readable(&op);
        let authorities = ObjectVm::intent_authorities(&op);
        if let [actor] = authorities.as_slice() {
            assert_eq!(td.fields[0].1, Value::Bytes32(*actor), "{name}");
            assert_eq!(td.fields[1].0, "program", "{name}");
        }
    }
}

/// 26460 and 212 keep checking EVM signatures against the opaque default
/// until activation, so no signature in their journals stops verifying. So
/// does every other chain id but the opted-in devnet (C-8): a staging chain,
/// the retired chain 11, a partner's deployment. Only chain 7, the devnet the
/// suites run on, uses the typed rendering from genesis. The epoch-less API
/// (`eip712_digest`, `typed_data`, `signer_of`) is the rendering at epoch 0,
/// so on the live chains it is still what their wallets sign.
#[test]
fn evm_signatures_on_the_live_chains_keep_the_opaque_rendering_until_activation() {
    assert_eq!(objectvm::NEW_RULES_FROM_GENESIS, &[7]);
    for name in COVERED {
        let op = sample(name);
        for chain in [26460u32, 212, 11, 99, 0] {
            assert_eq!(typed::typed_from(chain), u64::MAX);
            for epoch in [0, 34_000, u64::MAX - 1] {
                let r = ObjectVm::signed_typed_intent(chain, epoch, &op);
                // The five Pay ops a payer or payee signs keep Pay's own
                // rendering until then, which testnet's signatures cover.
                if let Some(pay) = typed::pay_rendering(&op) {
                    assert_eq!(r, pay, "{name} on {chain}");
                    continue;
                }
                assert_eq!(r, typed::opaque(&op), "{name} on {chain}");
                // Byte for byte the trait's default.
                let digest: [u8; 32] = {
                    use sha2::{Digest, Sha256};
                    Sha256::digest(ObjectVm::encode_intent(&op)).into()
                };
                let want = TypedData::new("OpaqueIntent").field("intent", Value::Bytes32(digest));
                assert_eq!(r.struct_hash(), want.struct_hash());
            }
            let auth = Authorization { chain_id: chain, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: 99 };
            assert_eq!(eip712_digest_at::<ObjectVm>(&auth, 10, &op), eip712_digest::<ObjectVm>(&auth, &op), "{name}");
            assert_ne!(eip712_digest_at::<ObjectVm>(&auth, u64::MAX, &op), eip712_digest::<ObjectVm>(&auth, &op), "{name}");
        }
        assert_eq!(typed::typed_from(7), 0);
        assert_eq!(ObjectVm::signed_typed_intent(7, 0, &op), typed_intent(&op));
    }
}

/// An EVM wallet's signature verifies against the rendering in force where
/// and when it is applied: the opaque one on 212 before activation, the typed
/// one on a chain that has it. A signature over the other one authorises
/// nothing.
#[test]
fn an_evm_signature_is_checked_against_the_rendering_in_force() {
    use k256::ecdsa::SigningKey;
    use objectvm::Limits;
    use zyn_vm::auth::{account_of, Scheme};
    use zyn_vm::eip712::keccak;
    use zyn_vm::verify::{authorize_intent, Credential};

    let key = SigningKey::from_slice(&[0x42; 32]).unwrap();
    let point = key.verifying_key().to_encoded_point(false);
    let account = account_of(Scheme::Secp256k1Eip712, &keccak(&[&point.as_bytes()[1..]])[12..]);
    let sign = |digest: [u8; 32]| {
        let (sig, rid) = key.sign_prehash_recoverable(&digest).unwrap();
        let mut signature = [0u8; 65];
        signature[..64].copy_from_slice(&sig.to_bytes());
        signature[64] = 27 + rid.to_byte();
        Credential::Evm { signature }
    };
    let op = Op::Spend { spender: account, program: program::private_transfer(), inputs: ins(2), outputs: vec![out(10)] };
    for (chain, typed_ok) in [(212u32, false), (26460, false), (99, false), (7, true)] {
        let vm = ObjectVm::genesis(chain, Limits { max_io: 16 });
        let auth = Authorization::for_vm::<ObjectVm>(chain, vm.epoch, 10);
        // The typed rendering's digest: in force at u64::MAX on every chain.
        let typed_sig = sign(eip712_digest_at::<ObjectVm>(&auth, u64::MAX, &op));
        let opaque_sig = sign({
            let (domain, _) = zyn_vm::auth::typed_data::<ObjectVm>(&auth, &op);
            let msg = TypedData::new("ZynIntent")
                .field("intent", Value::Struct(typed::opaque(&op)))
                .field("validUntilEpoch", Value::uint(auth.valid_until_epoch));
            zyn_vm::eip712::digest(&domain, &msg)
        });
        let typed_res = authorize_intent::<ObjectVm>(&[typed_sig], &auth, op.clone(), &vm);
        let opaque_res = authorize_intent::<ObjectVm>(&[opaque_sig], &auth, op.clone(), &vm);
        assert_eq!(typed_res.is_ok(), typed_ok, "typed on {chain}");
        assert_eq!(opaque_res.is_ok(), !typed_ok, "opaque on {chain}");
    }
}

/// A rendering's EIP-712 type is fixed by its op: empty lists and an absent
/// payment declare the same struct types as full ones, so a wallet that is
/// handed the type list hashes what the chain hashes.
#[test]
fn a_rendering_has_one_type_string_per_op() {
    let same = |a: Op, b: Op| assert_eq!(typed_intent(&a).encode_type(), typed_intent(&b).encode_type(), "{a:?}");
    let Op::Propose { proposer, program, collection, item, text, .. } = sample("Propose") else { panic!() };
    same(sample("Propose"), Op::Propose { proposer, program, collection, item, text, pay: None });
    same(sample("Spend"), Op::Spend { spender: h(1), program: p(), inputs: vec![], outputs: vec![] });
    let Op::Route { trader, program, amount_in, min_out, nonce, .. } = sample("Route") else { panic!() };
    same(sample("Route"), Op::Route { trader, program, hops: vec![], amount_in, min_out, inputs: vec![], change: vec![], nonce });
    same(sample("LendPrices"), Op::LendPrices { program: p(), at: 0, prices: vec![] });
    same(sample("WitnessedSpend"), Op::WitnessedSpend { program: p(), body: witness::Body { spender: h(1), witness: h(2), inputs: vec![], outputs: vec![] }, cert: vec![] });
    let Op::ClaimItems { buyer, program, collection, nonce, k, .. } = sample("ClaimItems") else { panic!() };
    same(sample("ClaimItems"), Op::ClaimItems { buyer, program, collection, nonce, k, serials: vec![], proof: vec![], items: vec![], inputs: vec![], change: vec![] });
}

/// C-9: what an EVM prompt cannot show is named op by op, and an app may hand
/// the frame to an EVM wallet only once it vouches for each: a destination
/// it computed itself, and every output to the signer built and opened.
#[test]
fn an_evm_prompt_names_what_it_cannot_show_and_needs_it_vouched_for() {
    let w = sample("Withdraw");
    let Op::Withdraw { holder, destination, outputs, .. } = &w else { panic!() };
    // `out(10)` belongs to someone else: only the destination is unshown.
    assert_eq!(typed::evm_unshown(&w, holder), vec![typed::Unshown::ExitDestination(*destination)]);
    assert_eq!(typed::evm_prompt_vouched(&w, holder, &[], &[]), Err(typed::Unshown::ExitDestination(*destination)));
    assert_eq!(typed::evm_prompt_vouched(&w, holder, &[*destination], &[]), Ok(()));
    // Change back to the holder: its delivery data must be the holder's own.
    let mut mine = outputs[0].clone();
    mine.note.owner = *holder;
    let c = zyn_vm::object::commitment(&mine.note).unwrap();
    let w2 = Op::Withdraw { holder: *holder, program: p(), inputs: ins(2), asset: h(6), amount: f(3), destination: *destination, outputs: vec![mine] };
    assert_eq!(typed::evm_unshown(&w2, holder), vec![typed::Unshown::ExitDestination(*destination), typed::Unshown::OwnOutput(c)]);
    assert_eq!(typed::evm_prompt_vouched(&w2, holder, &[*destination], &[]), Err(typed::Unshown::OwnOutput(c)));
    assert_eq!(typed::evm_prompt_vouched(&w2, holder, &[*destination], &[c]), Ok(()));
    // Every op: each output to the signer is listed, and nothing else is.
    for name in COVERED {
        let op = sample(name);
        for signer in [h(1), h(3), h(9)] {
            let own = op.created().iter().filter(|o| o.note.owner == signer).count();
            let dest = usize::from(matches!(op, Op::Withdraw { .. }));
            assert_eq!(typed::evm_unshown(&op, &signer).len(), own + dest, "{name}");
        }
    }
}
