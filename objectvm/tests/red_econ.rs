#![allow(dead_code)]
//! Red team (econ area): attacks on the Cave market sale-credit and
//! redemption-floor accounting.
//!
//! Each test ASSERTS THE SAFE OUTCOME and therefore FAILS on the current
//! code, so it becomes the regression test once fixed. Run with:
//!   CARGO_TARGET_DIR=/Users/tobiasd/Downloads/zyn-red-econ-wt/target \
//!   CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
//!   cargo test -q -p objectvm --test red_econ -- --include-ignored

use objectvm::market::{self, item_asset, redemption_source, ITEM_UNIT};
use objectvm::sale::{credit_key, voucher_commitment};
use objectvm::{Limits, ObjectVm, Op, Output, Receipt};
use zyn_vm::commit::{merkle_proof, merkle_root, Hash};
use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
use zyn_vm::object::{commitment, nullifier, Note};
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::{program, Fixed};
use objectvm::sale::open_leaf;

const ZEC: [u8; 32] = [0x10; 32];
const CAVE: [u8; 32] = [0xCA; 32];
const TREASURY: AccountId = [0x7E; 32];
const ALICE: AccountId = [0xA1; 32]; // honest ZEC buyer
const BOB: AccountId = [0xB0; 32]; // attacker, pays only a burn on another chain
const ZAT: i128 = 10_000_000_000;
const TICKET: Fixed = Fixed(1_000_000 * ZAT);
const CLAIM: Fixed = Fixed(500_000 * ZAT);
const OPEN: Fixed = Fixed(5_000_000 * ZAT); // 0.05 ZEC

struct Chain {
    vm: ObjectVm,
    seq: u64,
    salt: u64,
}

fn enc() -> zyn_vm::note_enc::EncryptedNote {
    seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap()
}

impl Chain {
    fn new() -> Chain {
        Chain::on(212)
    }

    /// Chain 7 takes the audit's rules from genesis (`hardening_from`); 212
    /// takes them at the epoch the operator sets after its journal scan.
    fn on(chain_id: u32) -> Chain {
        Chain { vm: ObjectVm::genesis(chain_id, Limits { max_io: 16 }), seq: 0, salt: 0 }
    }

    fn apply(&mut self, op: Op) -> Receipt {
        self.seq += 1;
        let r = self.vm.apply(self.seq, &op);
        // The attack keeps the books balanced the whole way: conservation
        // never trips, so the node never notices.
        assert_eq!(self.vm.conserved(), Ok(()), "after {op:?}");
        assert_eq!(self.vm.reconciled(), Ok(()));
        assert_eq!(ObjectVm::decode(&self.vm.encode()).as_ref(), Some(&self.vm), "state round-trips");
        r.into_iter().next().unwrap()
    }

    fn ok(&mut self, op: Op) -> Receipt {
        let r = self.apply(op);
        assert!(!ObjectVm::rejected(&r), "{r:?}");
        r
    }

    fn fresh(&mut self) -> Hash {
        self.salt += 1;
        let mut h = [0x3c; 32];
        h[..8].copy_from_slice(&self.salt.to_be_bytes());
        h
    }

    fn mint(&mut self, owner: AccountId, whole: i64) {
        let nonce = self.fresh();
        self.ok(Op::Mint { asset: ZEC, amount: Fixed::whole(whole), owner, nonce });
    }

    fn note(&mut self, owner: AccountId, asset: [u8; 32], amount: Fixed) -> Output {
        Output { note: Note { asset, amount, owner, nonce: self.fresh() }, enc: enc() }
    }

    fn zec_balance(&self, owner: AccountId) -> i128 {
        self.vm.live.values().filter(|n| n.owner == owner && n.asset == ZEC).map(|n| n.amount.0).sum()
    }

    fn floor(&self) -> i128 {
        self.vm.market.collections[&CAVE].floor.0
    }

    fn fund(&mut self, owner: AccountId, amount: i128) -> (Vec<(Hash, Hash)>, Vec<Output>) {
        if amount <= 0 {
            return (Vec::new(), Vec::new());
        }
        let mut picked = Vec::new();
        let mut sum = 0i128;
        let notes: Vec<(Hash, Note)> = self.vm.live.iter().map(|(c, n)| (*c, *n)).collect();
        for (c, n) in notes {
            if sum >= amount {
                break;
            }
            if n.owner == owner && n.asset == ZEC {
                picked.push((c, nullifier(&[owner[0]; 32], &c)));
                sum += n.amount.0;
            }
        }
        assert!(sum >= amount, "too little to fund that");
        let change = if sum > amount { vec![self.note(owner, ZEC, Fixed(sum - amount))] } else { Vec::new() };
        (picked, change)
    }
}

/// R-econ-1 (defeats nothing — VM-7 was left unfixed; this proves it is a
/// live theft of real ZEC, not merely dilution).
///
/// Worked numbers (treasury 0, so the floor keeps every ZEC paid):
///   - Alice open-mints one item for 0.05 ZEC in notes. floor = 0.05, outstanding = 1.
///   - Bob posts UNBACKED credit worth 0.05 ZEC — no team budget, nothing paid
///     in; the "burn on another chain" cost him a worthless promo token.
///   - Bob open-mints one item paying with that credit: floor unchanged (0.05),
///     outstanding = 2.
///   - Bob redeems his item: floor * 1/2 = 0.025 ZEC, collected into a real
///     ZEC note.
///
/// Bob funded the redemption floor with nothing yet walks away with 0.025 ZEC
/// of Alice's money; Alice, who paid 0.05, can now redeem only 0.025.
#[test]
fn an_unbacked_credit_holder_redeems_no_real_zec() {
    let mut c = Chain::on(7);
    c.mint(ALICE, 1); // 1 ZEC, enough for one 0.05 open mint
    // Collection with NO resale fee and NO treasury cut, so the floor keeps
    // exactly what buyers pay — keeps the arithmetic unambiguous.
    c.ok(Op::RegisterCollection { program: program::register_collection(), asset: CAVE, creator: TREASURY, quote: ZEC, fee_bps: 0, cap: 12 });
    c.ok(Op::SetSale { program: program::sale_open(), collection: CAVE, ticket_price: TICKET, claim_price: CLAIM, open_price: OPEN, treasury_bps: 0 });
    c.ok(Op::CloseSale { program: program::sale_close(), collection: CAVE, zcash_height: 10, zcash_hash: [7; 32] });
    // Unbacked credit mode (§187.10): a burn becomes credit with nothing behind it.
    c.ok(Op::SetOpenTerms { program: program::sale_open_mint(), collection: CAVE, listed_price: OPEN, cap: 20, unbacked_credit: true });

    // Bob's burn on another chain becomes 0.05 ZEC of credit, out of thin air.
    let secret = [0x5b; 32];
    c.ok(Op::PostCredit { program: program::sale_vouchers(), collection: CAVE, burn: [1; 32], commitment: voucher_commitment(&BOB, &secret), amount: OPEN });
    c.ok(Op::RedeemCredit { buyer: BOB, program: program::sale_claim(), collection: CAVE, secret });
    assert!(c.vm.market.credits.budgets.is_empty(), "no team money was ever put up");

    // The open mint: serials 0 (Alice) and 1 (Bob).
    let order = [0u32, 1];
    let open: Vec<Hash> = order.iter().enumerate().map(|(i, s)| open_leaf(i as u32, *s)).collect();
    c.ok(Op::PostOpenMint { program: program::sale_open_mint(), collection: CAVE, root: merkle_root(&open), count: 2 });

    // Alice pays real ZEC — the floor grows by the whole price.
    let alice_item = c.note(ALICE, item_asset(&CAVE, 0), ITEM_UNIT);
    let (inputs, change) = c.fund(ALICE, OPEN.0);
    let nonce = c.fresh();
    c.ok(Op::MintOpen { buyer: ALICE, program: program::sale_mint(), collection: CAVE, serial: 0, proof: merkle_proof(&open, 0), item: alice_item, nonce, inputs, change });
    assert_eq!(c.floor(), OPEN.0, "Alice's ZEC funded the floor");

    // Bob pays with credit alone: no notes, no ZEC into the floor, +1 outstanding.
    let bob_item = c.note(BOB, item_asset(&CAVE, 1), ITEM_UNIT);
    let bob_c = commitment(&bob_item.note).unwrap();
    let nonce = c.fresh();
    c.ok(Op::MintOpen { buyer: BOB, program: program::sale_mint(), collection: CAVE, serial: 1, proof: merkle_proof(&open, 1), item: bob_item, nonce, inputs: vec![], change: vec![] });
    assert_eq!(c.floor(), OPEN.0, "Bob added no ZEC");
    // Bob's item is an item like any other (it counts in `outstanding`, which
    // DAOs count), but not one the floor is shared between (R-econ-1): it
    // redeems for the real ZEC it brought, which is none.
    assert_eq!(c.vm.market.collections[&CAVE].outstanding, 2);
    assert_eq!(c.vm.market.credit_items.get(&item_asset(&CAVE, 1)), Some(&Fixed::ZERO));
    assert!(!c.vm.market.credits.held.contains_key(&credit_key(&CAVE, &BOB)), "credit spent");

    let bob_before = c.zec_balance(BOB);

    // Bob burns his item for its share of the floor.
    let r = c.ok(Op::Redeem { holder: BOB, program: program::redeem_item(), asset: CAVE, inputs: vec![(bob_c, nullifier(&[BOB[0]; 32], &bob_c))] });
    let Receipt::Redeemed { paid, source } = r else { panic!("{r:?}") };
    assert_eq!(source, redemption_source(&bob_c));

    // Bob collects the redemption claim into a spendable ZEC note.
    if paid.0 > 0 {
        let out = c.note(BOB, ZEC, paid);
        c.ok(Op::Claim { owner: BOB, program: program::claim(), claims: vec![market::claim_id(&source, 0)], outputs: vec![out] });
    }
    let bob_gained = c.zec_balance(BOB) - bob_before;

    // SAFE BEHAVIOUR: a holder who funded the redemption floor with nothing
    // real (an unbacked-credit mint) must not be able to redeem real ZEC that
    // honest buyers paid in. On the current code Bob walks away with 0.025 ZEC.
    assert_eq!(
        bob_gained, 0,
        "RED R-econ-1: an unbacked-credit holder drained {} ledger units (= {} ZEC) of real ZEC from the floor for free",
        bob_gained,
        bob_gained as f64 / 1e18
    );

    // And Alice, who paid 0.05 ZEC, can still take all of it back.
    let alice_c = c.vm.live.iter().find(|(_, n)| n.owner == ALICE && n.asset == item_asset(&CAVE, 0)).map(|(c, _)| *c).unwrap();
    let r = c.ok(Op::Redeem { holder: ALICE, program: program::redeem_item(), asset: CAVE, inputs: vec![(alice_c, nullifier(&[ALICE[0]; 32], &alice_c))] });
    let Receipt::Redeemed { paid, .. } = r else { panic!("{r:?}") };
    assert_eq!(paid, OPEN, "the honest buyer's floor share is whole");
    assert_eq!(c.floor(), 0);
}

/// R-econ-1, part paid: an item paid partly with unbacked credit and partly
/// in ZEC redeems for exactly the ZEC it paid, and the unbacked credit's flag
/// cannot be turned off afterwards to let such credit share the floor.
#[test]
fn a_part_credit_item_redeems_exactly_the_zec_it_paid() {
    let mut c = Chain::on(7);
    c.mint(ALICE, 1);
    c.mint(BOB, 1);
    c.ok(Op::RegisterCollection { program: program::register_collection(), asset: CAVE, creator: TREASURY, quote: ZEC, fee_bps: 0, cap: 12 });
    c.ok(Op::SetSale { program: program::sale_open(), collection: CAVE, ticket_price: TICKET, claim_price: CLAIM, open_price: OPEN, treasury_bps: 0 });
    c.ok(Op::CloseSale { program: program::sale_close(), collection: CAVE, zcash_height: 10, zcash_hash: [7; 32] });
    c.ok(Op::SetOpenTerms { program: program::sale_open_mint(), collection: CAVE, listed_price: OPEN, cap: 20, unbacked_credit: true });
    let r = c.apply(Op::SetOpenTerms { program: program::sale_open_mint(), collection: CAVE, listed_price: OPEN, cap: 20, unbacked_credit: false });
    assert_eq!(r, Receipt::Refused("a sale's credit, once unbacked, stays unbacked"));

    // Bob holds 0.02 of unbacked credit and pays the other 0.03 in ZEC.
    let secret = [0x5c; 32];
    let credit = Fixed(2_000_000 * ZAT);
    c.ok(Op::PostCredit { program: program::sale_vouchers(), collection: CAVE, burn: [2; 32], commitment: voucher_commitment(&BOB, &secret), amount: credit });
    c.ok(Op::RedeemCredit { buyer: BOB, program: program::sale_claim(), collection: CAVE, secret });
    let order = [0u32, 1];
    let open: Vec<Hash> = order.iter().enumerate().map(|(i, s)| open_leaf(i as u32, *s)).collect();
    c.ok(Op::PostOpenMint { program: program::sale_open_mint(), collection: CAVE, root: merkle_root(&open), count: 2 });

    let alice_item = c.note(ALICE, item_asset(&CAVE, 0), ITEM_UNIT);
    let (inputs, change) = c.fund(ALICE, OPEN.0);
    let nonce = c.fresh();
    c.ok(Op::MintOpen { buyer: ALICE, program: program::sale_mint(), collection: CAVE, serial: 0, proof: merkle_proof(&open, 0), item: alice_item, nonce, inputs, change });

    let paid_zec = OPEN.0 - credit.0;
    let bob_item = c.note(BOB, item_asset(&CAVE, 1), ITEM_UNIT);
    let bob_c = commitment(&bob_item.note).unwrap();
    let (inputs, change) = c.fund(BOB, paid_zec);
    let nonce = c.fresh();
    c.ok(Op::MintOpen { buyer: BOB, program: program::sale_mint(), collection: CAVE, serial: 1, proof: merkle_proof(&open, 1), item: bob_item, nonce, inputs, change });
    assert_eq!(c.floor(), OPEN.0 + paid_zec);

    let r = c.ok(Op::Redeem { holder: BOB, program: program::redeem_item(), asset: CAVE, inputs: vec![(bob_c, nullifier(&[BOB[0]; 32], &bob_c))] });
    let Receipt::Redeemed { paid, .. } = r else { panic!("{r:?}") };
    assert_eq!(paid.0, paid_zec, "the ZEC Bob paid, and none of Alice's");
    assert_eq!(c.floor(), OPEN.0, "Alice's whole payment stays for her");
    assert!(c.vm.market.credit_items.is_empty());
}

/// R-econ-2 (VM-8, left unfixed): the open-mint per-wallet cap is keyed by
/// account, and accounts are free, so one party mints past the cap with fresh
/// accounts. Worked: cap = 1, yet one holder (funding both accounts from the
/// same ZEC) mints 2 items at the open price.
#[ignore = "red team: R-econ-2 — a per-account cap cannot bind a party while accounts are free; the decision is the user's (fix-vm.md, Round 2)"]
#[test]
fn the_open_mint_cap_binds_one_party() {
    // Two free accounts, both funded by the same party's ZEC.
    let party_a: AccountId = [0xD1; 32];
    let party_b: AccountId = [0xD2; 32];
    let mut c = Chain::new();
    c.mint(party_a, 1);
    c.mint(party_b, 1);
    c.ok(Op::RegisterCollection { program: program::register_collection(), asset: CAVE, creator: TREASURY, quote: ZEC, fee_bps: 0, cap: 12 });
    c.ok(Op::SetSale { program: program::sale_open(), collection: CAVE, ticket_price: TICKET, claim_price: CLAIM, open_price: OPEN, treasury_bps: 0 });
    c.ok(Op::CloseSale { program: program::sale_close(), collection: CAVE, zcash_height: 10, zcash_hash: [7; 32] });
    // "One item per wallet."
    c.ok(Op::SetOpenTerms { program: program::sale_open_mint(), collection: CAVE, listed_price: OPEN, cap: 1, unbacked_credit: false });

    let order = [0u32, 1];
    let open: Vec<Hash> = order.iter().enumerate().map(|(i, s)| open_leaf(i as u32, *s)).collect();
    c.ok(Op::PostOpenMint { program: program::sale_open_mint(), collection: CAVE, root: merkle_root(&open), count: 2 });

    let mut minted = 0u32;
    for (pos, party) in [(0usize, party_a), (1usize, party_b)] {
        let serial = order[pos];
        let item = c.note(party, item_asset(&CAVE, serial), ITEM_UNIT);
        let (inputs, change) = c.fund(party, OPEN.0);
        let nonce = c.fresh();
        let r = c.apply(Op::MintOpen { buyer: party, program: program::sale_mint(), collection: CAVE, serial, proof: merkle_proof(&open, pos), item, nonce, inputs, change });
        if matches!(r, Receipt::ItemsClaimed { .. }) {
            minted += 1;
        }
    }

    // SAFE BEHAVIOUR: a per-wallet cap of 1 should bound what one party mints
    // to 1. It does not, because a fresh account costs nothing.
    assert!(
        minted <= 1,
        "RED R-econ-2: a 1-per-wallet cap let one party mint {minted} items via free accounts"
    );
}

/// R-econ-1 and governance: an item credit paid for is a member like any
/// other (§172/§173: membership is holding an unspent item). It votes, and
/// a strict proposal's quorum base, the items outstanding when its vote
/// opens, counts it.
#[test]
fn a_credit_paid_item_votes_and_counts_in_the_quorum_base() {
    let mut c = Chain::on(7);
    c.mint(ALICE, 1);
    c.ok(Op::RegisterCollection { program: program::register_collection(), asset: CAVE, creator: TREASURY, quote: ZEC, fee_bps: 0, cap: 12 });
    c.ok(Op::SetSale { program: program::sale_open(), collection: CAVE, ticket_price: TICKET, claim_price: CLAIM, open_price: OPEN, treasury_bps: 0 });
    c.ok(Op::CloseSale { program: program::sale_close(), collection: CAVE, zcash_height: 10, zcash_hash: [7; 32] });
    c.ok(Op::SetOpenTerms { program: program::sale_open_mint(), collection: CAVE, listed_price: OPEN, cap: 20, unbacked_credit: true });
    let secret = [0x5d; 32];
    c.ok(Op::PostCredit { program: program::sale_vouchers(), collection: CAVE, burn: [3; 32], commitment: voucher_commitment(&BOB, &secret), amount: OPEN });
    c.ok(Op::RedeemCredit { buyer: BOB, program: program::sale_claim(), collection: CAVE, secret });
    let order = [0u32, 1];
    let open: Vec<Hash> = order.iter().enumerate().map(|(i, s)| open_leaf(i as u32, *s)).collect();
    c.ok(Op::PostOpenMint { program: program::sale_open_mint(), collection: CAVE, root: merkle_root(&open), count: 2 });
    let alice_item = c.note(ALICE, item_asset(&CAVE, 0), ITEM_UNIT);
    let alice_c = commitment(&alice_item.note).unwrap();
    let (inputs, change) = c.fund(ALICE, OPEN.0);
    let nonce = c.fresh();
    c.ok(Op::MintOpen { buyer: ALICE, program: program::sale_mint(), collection: CAVE, serial: 0, proof: merkle_proof(&open, 0), item: alice_item, nonce, inputs, change });
    let bob_item = c.note(BOB, item_asset(&CAVE, 1), ITEM_UNIT);
    let bob_c = commitment(&bob_item.note).unwrap();
    let nonce = c.fresh();
    c.ok(Op::MintOpen { buyer: BOB, program: program::sale_mint(), collection: CAVE, serial: 1, proof: merkle_proof(&open, 1), item: bob_item, nonce, inputs: vec![], change: vec![] });

    c.ok(Op::DaoClock { program: program::dao_configure(), height: 100, hash: [9; 32] });
    c.ok(Op::SetDaoTerms { program: program::dao_configure(), collection: CAVE, backers: 1, window_blocks: 10, quorum_bps: 10_000 });
    c.ok(Op::Propose { proposer: ALICE, program: program::dao(), collection: CAVE, item: alice_c, text: [4; 32], pay: None });
    let p = &c.vm.market.daos[&CAVE].proposals[&1];
    assert_eq!(p.terms.unwrap().base, 2, "both items are outstanding when the vote opens");
    c.ok(Op::Vote { voter: BOB, program: program::dao(), collection: CAVE, proposal: 1, items: vec![bob_c], choice: objectvm::dao::YES });
    assert_eq!(c.vm.market.daos[&CAVE].proposals[&1].yes.len(), 1, "the credit-paid item votes");
}

/// R-econ-1 across the gate: items minted before `hardening_from`, credit-
/// paid or not, are ordinary items in the state (nothing recorded which were
/// credit-paid), so the gate opening moves no holder's floor share; only a
/// credit mint after it is held to the real ZEC it brought.
///
/// The gate is crossed by moving the same state from chain 212 (gate not
/// yet set) to chain 7 (gate from genesis): `hardened()` flips and nothing
/// else in the state changes.
#[test]
fn crossing_the_gate_moves_no_holders_floor_share() {
    let mut c = Chain::on(212);
    c.mint(ALICE, 1);
    c.ok(Op::RegisterCollection { program: program::register_collection(), asset: CAVE, creator: TREASURY, quote: ZEC, fee_bps: 0, cap: 12 });
    c.ok(Op::SetSale { program: program::sale_open(), collection: CAVE, ticket_price: TICKET, claim_price: CLAIM, open_price: OPEN, treasury_bps: 0 });
    c.ok(Op::CloseSale { program: program::sale_close(), collection: CAVE, zcash_height: 10, zcash_hash: [7; 32] });
    c.ok(Op::SetOpenTerms { program: program::sale_open_mint(), collection: CAVE, listed_price: OPEN, cap: 20, unbacked_credit: true });
    for (burn, secret) in [([5; 32], [0x61; 32]), ([6; 32], [0x62; 32])] {
        c.ok(Op::PostCredit { program: program::sale_vouchers(), collection: CAVE, burn, commitment: voucher_commitment(&BOB, &secret), amount: OPEN });
        c.ok(Op::RedeemCredit { buyer: BOB, program: program::sale_claim(), collection: CAVE, secret });
    }
    let order = [0u32, 1, 2];
    let open: Vec<Hash> = order.iter().enumerate().map(|(i, s)| open_leaf(i as u32, *s)).collect();
    c.ok(Op::PostOpenMint { program: program::sale_open_mint(), collection: CAVE, root: merkle_root(&open), count: 3 });
    // Before the gate: Alice in ZEC, Bob with credit.
    let alice_item = c.note(ALICE, item_asset(&CAVE, 0), ITEM_UNIT);
    let alice_c = commitment(&alice_item.note).unwrap();
    let (inputs, change) = c.fund(ALICE, OPEN.0);
    let nonce = c.fresh();
    c.ok(Op::MintOpen { buyer: ALICE, program: program::sale_mint(), collection: CAVE, serial: 0, proof: merkle_proof(&open, 0), item: alice_item, nonce, inputs, change });
    let bob_item = c.note(BOB, item_asset(&CAVE, 1), ITEM_UNIT);
    let bob_c = commitment(&bob_item.note).unwrap();
    let nonce = c.fresh();
    c.ok(Op::MintOpen { buyer: BOB, program: program::sale_mint(), collection: CAVE, serial: 1, proof: merkle_proof(&open, 1), item: bob_item, nonce, inputs: vec![], change: vec![] });
    assert!(c.vm.market.credit_items.is_empty(), "nothing is recorded before the gate");

    let redeem = |c: &mut Chain, who: AccountId, item: Hash| -> i128 {
        let r = c.ok(Op::Redeem { holder: who, program: program::redeem_item(), asset: CAVE, inputs: vec![(item, nullifier(&[who[0]; 32], &item))] });
        let Receipt::Redeemed { paid, .. } = r else { panic!("{r:?}") };
        paid.0
    };
    let mut before = Chain { vm: c.vm.clone(), seq: c.seq, salt: c.salt };
    let share_alice = redeem(&mut before.clone_chain(), ALICE, alice_c);
    let share_bob = redeem(&mut before, BOB, bob_c);

    // The gate opens.
    c.vm.chain_id = 7;
    assert!(c.vm.hardened());
    assert_eq!(redeem(&mut c.clone_chain(), ALICE, alice_c), share_alice, "Alice's share is what it was");
    assert_eq!(redeem(&mut c.clone_chain(), BOB, bob_c), share_bob, "and so is Bob's pre-gate item's");
    assert_eq!(share_alice, OPEN.0 / 2);

    // A credit mint after the gate is held to its real ZEC (none), and the
    // pre-gate holders' shares do not move for it.
    let late = c.note(BOB, item_asset(&CAVE, 2), ITEM_UNIT);
    let late_c = commitment(&late.note).unwrap();
    let nonce = c.fresh();
    c.ok(Op::MintOpen { buyer: BOB, program: program::sale_mint(), collection: CAVE, serial: 2, proof: merkle_proof(&open, 2), item: late, nonce, inputs: vec![], change: vec![] });
    assert_eq!(c.vm.market.collections[&CAVE].outstanding, 3);
    assert_eq!(redeem(&mut c.clone_chain(), ALICE, alice_c), share_alice, "the late credit item takes nothing from Alice");
    assert_eq!(redeem(&mut c, BOB, late_c), 0);
}

impl Chain {
    fn clone_chain(&self) -> Chain {
        Chain { vm: self.vm.clone(), seq: self.seq, salt: self.salt }
    }
}
