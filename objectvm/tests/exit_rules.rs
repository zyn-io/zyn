//! What may leave for another chain (VM-2, BR-15).
//!
//! An exit the settler cannot pay — a fraction of a zatoshi, or less than its
//! share of the network fee — used to be accepted here, burned, and then
//! either wait forever or stop every exit behind it. From
//! `exit_rules_from(chain)` it is refused before anything is burned.

use objectvm::{ingress, Limits, ObjectVm, Op, Output, Receipt};
use zyn_vm::commit::Hash;
use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
use zyn_vm::object::{nullifier, Note};
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::{program, Fixed};

const ZEC: [u8; 32] = [0x0e; 32];
const ALICE: AccountId = [0xA1; 32];
const ZAT: i128 = 10_000_000_000;

fn enc() -> zyn_vm::note_enc::EncryptedNote {
    seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap()
}

/// A chain with Alice holding 1 ZEC, and the note it is in.
fn chain(id: u32) -> (ObjectVm, Hash) {
    let mut vm = ObjectVm::genesis(id, Limits { max_io: 8 });
    vm.apply(
        1,
        &Op::Register {
            account: ALICE,
            program: program::register_viewing_key(),
            viewing: viewing_public(&StaticSecret::from([0xA1; 32])),
        },
    );
    let op = ingress::credit(&vm, ZEC, Fixed::whole(1), ALICE, [0x77; 32], [0x55; 32], StaticSecret::from([0x33; 32])).unwrap();
    assert!(!ObjectVm::rejected(&vm.apply(2, &op)[0]));
    let c = *vm.live.iter().find(|(_, n)| n.owner == ALICE).unwrap().0;
    (vm, c)
}

fn withdraw(vm: &mut ObjectVm, note: Hash, amount: Fixed) -> Receipt {
    let change = Output {
        note: Note { asset: ZEC, amount: Fixed(Fixed::whole(1).0 - amount.0), owner: ALICE, nonce: [0x66; 32] },
        enc: enc(),
    };
    let r = vm.apply(
        3,
        &Op::Withdraw {
            holder: ALICE,
            program: program::withdraw(),
            inputs: vec![(note, nullifier(&[1; 32], &note))],
            asset: ZEC,
            amount,
            destination: [0xDE; 32],
            outputs: vec![change],
        },
    );
    assert_eq!(vm.conserved(), Ok(()));
    r.into_iter().next().unwrap()
}

#[test]
fn withdraw_of_fractional_zatoshi_is_refused() {
    let (mut vm, c) = chain(7);
    let r = withdraw(&mut vm, c, Fixed(100_000 * ZAT + 1));
    assert_eq!(r, Receipt::Refused("a ZEC exit must be a whole number of zatoshi"));
    assert!(vm.exits.is_empty(), "nothing was burned");
}

#[test]
fn withdraw_below_min_exit_is_refused() {
    let (mut vm, c) = chain(7);
    let r = withdraw(&mut vm, c, Fixed(10_000 * ZAT));
    assert_eq!(r, Receipt::Refused("a ZEC exit must be at least 0.0005 ZEC"));
}

#[test]
fn withdraw_at_the_minimum_is_accepted() {
    let (mut vm, c) = chain(7);
    let r = withdraw(&mut vm, c, Fixed(objectvm::MIN_ZEC_EXIT_ZAT * ZAT));
    assert!(!ObjectVm::rejected(&r), "{r:?}");
    assert_eq!(vm.exits.len(), 1);
}

/// On the live chains the rule waits for its epoch: a journal there may hold
/// a withdrawal it would refuse, and refusing it on replay would move a root.
#[test]
fn the_rule_waits_for_its_epoch_on_live_chains() {
    assert_eq!(objectvm::exit_rules_from(26460), objectvm::MAINNET_EXIT_RULES_FROM);
    assert_eq!(objectvm::exit_rules_from(212), objectvm::TESTNET_EXIT_RULES_FROM);
    let (mut vm, c) = chain(212);
    if vm.epoch < objectvm::exit_rules_from(212) {
        let r = withdraw(&mut vm, c, Fixed(10_000 * ZAT + 1));
        assert!(!ObjectVm::rejected(&r), "before its epoch the old rule stands: {r:?}");
    }
}

/// A bridged asset leaves in whole units of its origin: a lamport for SOL.
#[test]
fn a_bridged_exit_must_be_whole_units_of_its_origin() {
    let (mut vm, _) = chain(7);
    let r = vm.apply(
        3,
        &Op::RegisterBridged { program: program::bridge_register(), network: b"solana".to_vec(), origin: Vec::new(), decimals: 9 },
    );
    let Receipt::BridgedRegistered { asset } = r[0] else { panic!("{r:?}") };
    let lamport = 1_000_000_000i128;
    assert_eq!(vm.exit_refusal(&asset, Fixed(3 * lamport)), None, "no minimum for bridged assets here");
    assert!(vm.exit_refusal(&asset, Fixed(3 * lamport + 1)).is_some());
}
