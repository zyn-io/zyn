//! Witnessed notes move no root a live chain already has.
//!
//! The same history, built only from ops that existed before witnessed
//! notes, reaches the roots `b8c44d8` (the `hardening` base) reached. The
//! constants below were printed by this file compiled against that commit.
//! A history on 212 or 26460 that sends a witness op gets a refusal, which
//! folds into the intent commitment like any other refusal (S3) and changes
//! no application state.

use objectvm::{ingress, Limits, ObjectVm, Op, Output};
use zyn_vm::commit::Hash;
use zyn_vm::note_enc::{seal, viewing_public, EncryptedNote, StaticSecret};
use zyn_vm::object::{commitment, nullifier, Note};
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::{program, Fixed};

const ZEC: [u8; 32] = [0x0e; 32];
const USD: [u8; 32] = [0x05; 32];
const ALICE: AccountId = [0xA1; 32];
const BOB: AccountId = [0xB0; 32];

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn enc() -> EncryptedNote {
    seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap()
}

struct H {
    vm: ObjectVm,
    seq: u64,
    n: u64,
    roots: Vec<Hash>,
}

impl H {
    fn nonce(&mut self) -> Hash {
        self.n += 1;
        let mut h = [0x5a; 32];
        h[..8].copy_from_slice(&self.n.to_be_bytes());
        h
    }
    fn apply(&mut self, op: Op) {
        self.seq += 1;
        let r = self.vm.apply(self.seq, &op);
        assert!(!r.iter().any(ObjectVm::rejected), "{op:?}: {r:?}");
        assert_eq!(self.vm.conserved(), Ok(()));
    }
    fn seal(&mut self) {
        self.apply(Op::Seal);
        self.roots.push(self.vm.state_root());
    }
    fn out(&mut self, owner: AccountId, asset: [u8; 32], amount: Fixed) -> Output {
        Output { note: Note { asset, amount, owner, nonce: self.nonce() }, enc: enc() }
    }
    fn held(&self, who: AccountId, asset: [u8; 32]) -> Vec<(Hash, Note)> {
        self.vm.live.iter().filter(|(_, n)| n.owner == who && n.asset == asset).map(|(c, n)| (*c, *n)).collect()
    }
}

/// Registrations, deposits, transfers, a pool, a swap, an offer and a take,
/// a withdrawal, across several seals.
fn history(chain: u32) -> Vec<Hash> {
    let mut h = H { vm: ObjectVm::genesis(chain, Limits { max_io: 16 }), seq: 0, n: 0, roots: Vec::new() };
    for who in [ALICE, BOB] {
        h.apply(Op::Register { account: who, program: program::register_viewing_key(), viewing: viewing_public(&StaticSecret::from([who[0]; 32])) });
    }
    for (who, asset, whole) in [(ALICE, ZEC, 50), (BOB, ZEC, 20), (ALICE, USD, 900), (BOB, USD, 100)] {
        let txid = h.nonce();
        let nonce = h.nonce();
        let op = ingress::credit(&h.vm, asset, Fixed::whole(whole), who, txid, nonce, StaticSecret::from([0x33; 32])).unwrap();
        h.apply(op);
    }
    h.seal();
    // Alice pays Bob 7 ZEC.
    let (c, note) = h.held(ALICE, ZEC)[0];
    let to_bob = h.out(BOB, ZEC, Fixed::whole(7));
    let back = h.out(ALICE, ZEC, Fixed(note.amount.0 - Fixed::whole(7).0));
    h.apply(Op::Spend { spender: ALICE, program: program::private_transfer(), inputs: vec![(c, nullifier(&[1; 32], &c))], outputs: vec![to_bob, back] });
    h.seal();
    // Alice opens a ZEC/USD pool.
    let (cz, nz) = h.held(ALICE, ZEC)[0];
    let (cu, nu) = h.held(ALICE, USD)[0];
    let ch_z = h.out(ALICE, ZEC, Fixed(nz.amount.0 - Fixed::whole(10).0));
    let ch_u = h.out(ALICE, USD, Fixed(nu.amount.0 - Fixed::whole(500).0));
    let nonce = h.nonce();
    h.apply(Op::CreatePool {
        provider: ALICE,
        program: program::add_liquidity(),
        asset_a: USD.min(ZEC),
        asset_b: USD.max(ZEC),
        amount_a: if USD < ZEC { Fixed::whole(500) } else { Fixed::whole(10) },
        amount_b: if USD < ZEC { Fixed::whole(10) } else { Fixed::whole(500) },
        fee_bps: 30,
        inputs: vec![(cz, nullifier(&[1; 32], &cz)), (cu, nullifier(&[1; 32], &cu))],
        change: vec![ch_z, ch_u],
        nonce,
    });
    h.seal();
    // Bob offers a note for USD; nobody takes it before it is cancelled.
    let (cb, _) = h.held(BOB, ZEC)[0];
    h.apply(Op::PlaceOffer { seller: BOB, program: program::place_offer(), item: cb, price_asset: USD, price_amount: Fixed::whole(3), expires_at_epoch: 99 });
    h.apply(Op::CancelOffer { seller: BOB, program: program::cancel_offer(), item: cb });
    // Bob withdraws 2 ZEC.
    let (cw, nw) = h.held(BOB, ZEC)[0];
    let back = h.out(BOB, ZEC, Fixed(nw.amount.0 - Fixed::whole(2).0));
    h.apply(Op::Withdraw {
        holder: BOB,
        program: program::withdraw(),
        inputs: vec![(cw, nullifier(&[2; 32], &cw))],
        asset: ZEC,
        amount: Fixed::whole(2),
        destination: [0xDE; 32],
        outputs: vec![back],
    });
    h.seal();
    let _ = commitment;
    h.roots
}

/// Printed by `cargo test -p objectvm --test witness_replay -- --nocapture`
/// at b8c44d8, before witnessed notes existed.
const GOLDEN_212: &[&str] = &[
    "600b64c8a5b21c116ece9623665590833cf7db7dfe3b9209fd8b537c2753fa5c",
    "438338eae1fa3ab49af685a2380ba0241248f2225357400be2e546bc44b28c6d",
    "4d087645bbd0aee71760f3b2436e9eb9fa3ae7c329911b9f07b396ebf878b78e",
    "93dbbf5936e42521bc564897b0ec4ca20e27ec6bb2b87b3725b11500164aff5d",
];
const GOLDEN_26460: &[&str] = &[
    "f44855d2d058b017576930748344965bedcc96d73e1b292f3568ac36a61ce283",
    "c182c74c7a1b3214fca95bb8e1337ae120b48997e30ed59d51d84b1e06de5658",
    "d74001a3dbdca33f1d31f68e6b8be23ca798875df9e65fdf95a527867553b667",
    "cdcd76ceb1ff307df5269b71ceff122a1cbca9aef141827c8dbe4cea16aec98d",
];
const GOLDEN_7: &[&str] = &[
    "b649c7f2b5fd84d7c4352329020e90b2a1a43a07a34b77db45f8d735a70690aa",
    "3d7a3db8bf05f73ba37d89c820d0fb70b9c5ee564b87bc98da13d22991791af5",
    "a5bd4335d3d4bcee189b725bc60a91b86c043809cdd836202edc6b19577bfa92",
    "045cdde4cc28efed18ab0a9cc25a30528e928cf81cbc34820c3f4ae794e8c021",
];

#[test]
fn an_old_history_reaches_the_roots_it_always_did() {
    let all: Vec<(u32, Vec<String>, &[&str])> = [(212u32, GOLDEN_212), (26460, GOLDEN_26460), (7, GOLDEN_7)]
        .into_iter()
        .map(|(chain, golden)| (chain, history(chain).iter().map(|r| hex(r)).collect(), golden))
        .collect();
    for (chain, roots, _) in &all {
        println!("chain {chain}: {roots:?}");
    }
    for (chain, roots, golden) in all {
        assert_eq!(roots, golden, "chain {chain}");
    }
}
