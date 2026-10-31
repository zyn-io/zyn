//! The 31 Oct 2026 audit's VM findings, each as the attack it describes.
//!
//! Chain 212 runs the history it already has: what changed there is only a
//! panic turned into a refusal. Chain 7 stands for every chain that takes the
//! audit's new refusals from genesis (`hardening_from`).

use objectvm::market;
use objectvm::{ingress, Limits, ObjectVm, Op, Output, Receipt};
use zyn_vm::commit::Hash;
use zyn_vm::note_enc::{seal, viewing_public, EncryptedNote, StaticSecret};
use zyn_vm::object::{commitment, nullifier, Note};
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::{program, Fixed};

const ZEC: [u8; 32] = [0x0e; 32];
const CAVE: [u8; 32] = [0xCA; 32];
const ALICE: AccountId = [0xA1; 32];
const BOB: AccountId = [0xB0; 32];
const MALLORY: AccountId = [0x3A; 32];
const TREASURY: AccountId = [0x7E; 32];

struct Chain {
    vm: ObjectVm,
    seq: u64,
    n: u64,
}

fn enc() -> EncryptedNote {
    seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap()
}

impl Chain {
    fn new(chain_id: u32) -> Chain {
        let mut c = Chain { vm: ObjectVm::genesis(chain_id, Limits { max_io: 16 }), seq: 0, n: 0 };
        for who in [ALICE, BOB, MALLORY] {
            c.ok(Op::Register {
                account: who,
                program: program::register_viewing_key(),
                viewing: viewing_public(&StaticSecret::from([who[0]; 32])),
            });
        }
        c
    }

    fn apply(&mut self, op: Op) -> Receipt {
        self.seq += 1;
        let r = self.vm.apply(self.seq, &op);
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

    fn seal(&mut self) {
        self.ok(Op::Seal);
    }

    fn nonce(&mut self) -> Hash {
        self.n += 1;
        let mut h = [0x5a; 32];
        h[..8].copy_from_slice(&self.n.to_be_bytes());
        h
    }

    fn out(&mut self, owner: AccountId, asset: [u8; 32], amount: Fixed) -> Output {
        Output { note: Note { asset, amount, owner, nonce: self.nonce() }, enc: enc() }
    }

    fn deposit(&mut self, who: AccountId, whole: i64) {
        let txid = self.nonce();
        let nonce = self.nonce();
        let op = ingress::credit(&self.vm, ZEC, Fixed::whole(whole), who, txid, nonce, StaticSecret::from([0x33; 32])).unwrap();
        self.ok(op);
    }

    fn held(&self, who: AccountId, asset: [u8; 32]) -> Vec<(Hash, Note)> {
        self.vm.live.iter().filter(|(_, n)| n.owner == who && n.asset == asset).map(|(c, n)| (*c, *n)).collect()
    }

    /// Cave at 100 bps a side, one item minted to Alice.
    fn item(&mut self) -> Hash {
        self.ok(Op::RegisterCollection {
            program: program::register_collection(),
            asset: CAVE,
            creator: TREASURY,
            quote: ZEC,
            fee_bps: 100,
            cap: 3,
        });
        let nonce = self.nonce();
        let op = objectvm::primary::mint_item(&self.vm, CAVE, 0, ALICE, nonce, StaticSecret::from([0x44; 32])).unwrap();
        self.ok(op);
        commitment(&Note { asset: market::item_asset(&CAVE, 0), amount: market::ITEM_UNIT, owner: ALICE, nonce }).unwrap()
    }

    fn list(&mut self, item: Hash, price: Fixed) -> Receipt {
        self.apply(Op::List {
            seller: ALICE,
            program: program::place_offer(),
            item,
            item_nullifier: nullifier(&[1; 32], &item),
            price_asset: ZEC,
            price_amount: price,
            expires_at_epoch: u64::MAX,
            nonce: [0x77; 32],
        })
    }

    /// Mallory spends a note of her own under `n`.
    fn spend_under(&mut self, n: Hash) -> Receipt {
        let (c, note) = self.held(MALLORY, ZEC)[0];
        let back = self.out(MALLORY, ZEC, note.amount);
        self.apply(Op::Spend { spender: MALLORY, program: program::private_transfer(), inputs: vec![(c, n)], outputs: vec![back] })
    }
}

/// VM-1: a listing at `i128::MAX`, taken with no payment at all, made the
/// buyer's fee sum overflow and panic under the node lock. It is refused, and
/// the listing and the item stay as they were.
#[test]
fn a_take_of_a_listing_at_the_largest_price_is_refused_not_a_panic() {
    let mut c = Chain::new(212);
    let item = c.item();
    assert!(!ObjectVm::rejected(&c.list(item, Fixed(i128::MAX))), "chain 212 still takes it: no cap there yet");
    let asset = market::item_asset(&CAVE, 0);
    let to_mallory = c.out(MALLORY, asset, market::ITEM_UNIT);
    let listing = c.vm.market.listings[&item];
    let before = c.vm.clone();
    let r = c.apply(Op::TakeOffer {
        buyer: MALLORY,
        program: program::take_offer(),
        item,
        item_nullifier: listing.nullifier,
        payment: vec![],
        outputs: vec![to_mallory],
    });
    assert!(ObjectVm::rejected(&r), "{r:?}");
    assert_eq!((&c.vm.live, &c.vm.offers, &c.vm.market), (&before.live, &before.offers, &before.market));
}

/// VM-3: the nullifier a listing publishes is the listed item's alone. A
/// stranger spending her own note under it is refused, so the item can still
/// be bought; on chain 212, which has not taken the rule yet, it goes through
/// as it always did.
#[test]
fn a_listed_nullifier_cannot_retire_anyone_elses_note() {
    let mut c = Chain::new(7);
    c.deposit(MALLORY, 1);
    c.deposit(BOB, 20);
    let item = c.item();
    assert!(!ObjectVm::rejected(&c.list(item, Fixed::whole(10))));
    let n = c.vm.market.listings[&item].nullifier;
    assert_eq!(c.spend_under(n), Receipt::Refused("a listed item's nullifier retires only that item"));

    // Bob still buys it, under that nullifier.
    let (bob_c, bob_note) = c.held(BOB, ZEC)[0];
    let pay = Fixed(10_100_000_000_000_000_000);
    let outputs = vec![c.out(BOB, market::item_asset(&CAVE, 0), market::ITEM_UNIT), c.out(BOB, ZEC, Fixed(bob_note.amount.0 - pay.0))];
    let r = c.apply(Op::TakeOffer {
        buyer: BOB,
        program: program::take_offer(),
        item,
        item_nullifier: n,
        payment: vec![(bob_c, nullifier(&[2; 32], &bob_c))],
        outputs,
    });
    assert!(matches!(r, Receipt::Taken { .. }), "{r:?}");

    let mut old = Chain::new(212);
    old.deposit(MALLORY, 1);
    let item = old.item();
    old.list(item, Fixed::whole(10));
    let n = old.vm.market.listings[&item].nullifier;
    assert!(!ObjectVm::rejected(&old.spend_under(n)), "212 replays its history unchanged");
}

/// VM-3, after a cancel: the reservation stays with the item until the item
/// itself moves, because the nullifier was public from the moment it was
/// listed. Its owner spends it under that nullifier as before; nobody else
/// can, and once it has moved the record goes at the next seal.
#[test]
fn a_cancelled_listing_keeps_its_nullifier_for_its_item_until_the_item_moves() {
    let mut c = Chain::new(7);
    c.deposit(MALLORY, 1);
    let item = c.item();
    c.list(item, Fixed::whole(10));
    let n = c.vm.market.listings[&item].nullifier;
    c.ok(Op::CancelOffer { seller: ALICE, program: program::cancel_offer(), item });
    assert!(c.vm.offers.is_empty());
    assert_eq!(c.spend_under(n), Receipt::Refused("a listed item's nullifier retires only that item"));
    c.seal();
    assert_eq!(c.spend_under(n), Receipt::Refused("a listed item's nullifier retires only that item"), "a seal does not drop it while the item is live");

    let to_bob = c.out(BOB, market::item_asset(&CAVE, 0), market::ITEM_UNIT);
    c.ok(Op::Spend { spender: ALICE, program: program::private_transfer(), inputs: vec![(item, n)], outputs: vec![to_bob] });
    c.seal();
    assert!(c.vm.market.listings.is_empty(), "the item moved, so its record is gone");
}

/// VM-1's cap: a chain under the audit's rules refuses a listing above
/// `MAX_LISTING_PRICE`, and takes one at it.
#[test]
fn a_listing_above_the_price_cap_is_refused() {
    let mut c = Chain::new(7);
    let item = c.item();
    assert_eq!(c.list(item, Fixed(objectvm::MAX_LISTING_PRICE + 1)), Receipt::Refused("a listing's price is at most 10^15 whole units"));
    assert_eq!(c.list(item, Fixed(i128::MAX)), Receipt::Refused("a listing's price is at most 10^15 whole units"));
    assert!(!ObjectVm::rejected(&c.list(item, Fixed(objectvm::MAX_LISTING_PRICE))));
}

/// VM-3: an object a cancelled `List` published the nullifier of goes back
/// on sale through `List`, under that nullifier, not as a bare offer.
#[test]
fn a_cancelled_listing_is_relisted_with_list_not_an_offer() {
    let mut c = Chain::new(7);
    c.deposit(ALICE, 3);
    let (note, _) = c.held(ALICE, ZEC)[0];
    let n = nullifier(&[1; 32], &note);
    let list = |c: &mut Chain, nonce| {
        c.apply(Op::List {
            seller: ALICE,
            program: program::place_offer(),
            item: note,
            item_nullifier: n,
            price_asset: CAVE,
            price_amount: Fixed::whole(1),
            expires_at_epoch: 100,
            nonce,
        })
    };
    assert!(!ObjectVm::rejected(&list(&mut c, [1; 32])));
    c.ok(Op::CancelOffer { seller: ALICE, program: program::cancel_offer(), item: note });
    let r = c.apply(Op::PlaceOffer { seller: ALICE, program: program::place_offer(), item: note, price_asset: CAVE, price_amount: Fixed::whole(1), expires_at_epoch: 100 });
    assert_eq!(r, Receipt::Refused("that object was listed with List; list it with List again"));
    assert!(!ObjectVm::rejected(&list(&mut c, [1; 32])), "the same nonce again: its own record, not a clash");
}

/// RPC-2: an output's ciphertext is a sealed 128-byte note and its tag. One
/// longer than that is refused under the audit's rules, so nobody can make
/// the published log carry 120 KB per note; chain 212 keeps its history.
#[test]
fn a_note_ciphertext_longer_than_a_sealed_note_is_refused() {
    for (chain, refused) in [(7, true), (212, false)] {
        let mut c = Chain::new(chain);
        c.deposit(MALLORY, 1);
        let (note, n) = c.held(MALLORY, ZEC)[0];
        let mut back = c.out(MALLORY, ZEC, n.amount);
        assert_eq!(back.enc.ciphertext.len(), objectvm::MAX_NOTE_CIPHERTEXT, "an honest note is exactly the cap");
        back.enc.ciphertext = vec![7; objectvm::MAX_NOTE_CIPHERTEXT + 1];
        let r = c.apply(Op::Spend {
            spender: MALLORY,
            program: program::private_transfer(),
            inputs: vec![(note, nullifier(&[3; 32], &note))],
            outputs: vec![back],
        });
        assert_eq!(ObjectVm::rejected(&r), refused, "chain {chain}: {r:?}");
    }
}
