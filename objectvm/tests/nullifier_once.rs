//! One nullifier retires one object. An intent naming the same nullifier for
//! two of its inputs used to be applied — two objects left the live set under
//! one entry — and the next seal's `reconciled()` failed, halting the
//! sequencer for good. Every input path refuses it now, with nothing changed.

use objectvm::{Limits, ObjectVm, Op, Output, Receipt};
use zyn_vm::note_enc::EncryptedNote;
use zyn_vm::object::{commitment, Note};
use zyn_vm::program;
use zyn_vm::spec::MicrochainVm;
use zyn_vm::Fixed;

const A: [u8; 32] = [7; 32];
const USD: [u8; 32] = [1; 32];
const TOK: [u8; 32] = [2; 32];
const TWICE: Receipt = Receipt::Refused("the same nullifier twice in one intent");

fn out(owner: [u8; 32], asset: [u8; 32], amount: Fixed, n: u8) -> Output {
    Output {
        note: Note { asset, amount, owner, nonce: [n; 32] },
        enc: EncryptedNote { epk: [1; 32], ciphertext: vec![1, 2, 3] },
    }
}

/// A fresh chain where `A` holds two 1-unit objects of `asset`.
fn two_objects(asset: [u8; 32]) -> (ObjectVm, u64, [u8; 32], [u8; 32]) {
    let mut vm = ObjectVm::genesis(212, Limits { max_io: 16 });
    let mut seq = 0;
    let mut cs = [[0u8; 32]; 2];
    for (i, n) in [1u8, 2].into_iter().enumerate() {
        seq += 1;
        vm.apply(seq, &Op::Mint { asset, amount: Fixed::whole(1), owner: A, nonce: [n; 32] });
        cs[i] = commitment(&Note { asset, amount: Fixed::whole(1), owner: A, nonce: [n; 32] }).unwrap();
    }
    (vm, seq, cs[0], cs[1])
}

/// What a refusal must leave alone: the objects, the live set and the spent set.
fn books(vm: &ObjectVm) -> (zyn_vm::Hash, usize, usize) {
    (vm.commitments.root(), vm.live.len(), vm.nullifiers.len())
}

fn unchanged(vm: &ObjectVm, before: (zyn_vm::Hash, usize, usize)) {
    assert_eq!(books(vm), before, "a refusal leaves the books as they were");
    assert!(vm.reconciled().is_ok(), "and the books still reconcile");
}

#[test]
fn a_spend_naming_one_nullifier_twice_is_refused() {
    let (mut vm, seq, c1, c2) = two_objects(USD);
    let root = books(&vm);
    let n = [0x55; 32];
    let r = vm.apply(seq + 1, &Op::Spend {
        spender: A,
        program: program::private_transfer(),
        inputs: vec![(c1, n), (c2, n)],
        outputs: vec![out(A, USD, Fixed::whole(2), 3)],
    });
    assert_eq!(r, vec![TWICE]);
    unchanged(&vm, root);
}

#[test]
fn a_withdrawal_naming_one_nullifier_twice_is_refused() {
    let (mut vm, seq, c1, c2) = two_objects(USD);
    let root = books(&vm);
    let n = [0x56; 32];
    let r = vm.apply(seq + 1, &Op::Withdraw {
        holder: A,
        program: program::withdraw(),
        inputs: vec![(c1, n), (c2, n)],
        asset: USD,
        amount: Fixed::whole(2),
        destination: [0xDE; 32],
        outputs: vec![],
    });
    assert_eq!(r, vec![TWICE]);
    unchanged(&vm, root);
}

#[test]
fn funding_naming_one_nullifier_twice_is_refused() {
    let (mut vm, mut seq, u1, u2) = two_objects(USD);
    seq += 1;
    vm.apply(seq, &Op::Mint { asset: TOK, amount: Fixed::whole(2), owner: A, nonce: [3; 32] });
    let t = commitment(&Note { asset: TOK, amount: Fixed::whole(2), owner: A, nonce: [3; 32] }).unwrap();
    let root = books(&vm);
    let n = [0x57; 32];
    let r = vm.apply(seq + 1, &Op::CreatePool {
        provider: A,
        program: program::add_liquidity(),
        asset_a: USD,
        asset_b: TOK,
        amount_a: Fixed::whole(2),
        amount_b: Fixed::whole(2),
        fee_bps: 30,
        inputs: vec![(u1, n), (u2, n), (t, [0x58; 32])],
        change: vec![],
        nonce: [0x59; 32],
    });
    assert_eq!(r, vec![TWICE]);
    unchanged(&vm, root);
}

#[test]
fn distinct_nullifiers_still_spend() {
    let (mut vm, seq, c1, c2) = two_objects(USD);
    let r = vm.apply(seq + 1, &Op::Spend {
        spender: A,
        program: program::private_transfer(),
        inputs: vec![(c1, [0x61; 32]), (c2, [0x62; 32])],
        outputs: vec![out(A, USD, Fixed::whole(2), 3)],
    });
    assert!(matches!(r[0], Receipt::Spent { .. }), "{r:?}");
    assert!(vm.reconciled().is_ok());
}

// The same shape on the other side: two identical outputs are one commitment,
// appended to the tree twice and held once, and the books stop reconciling.

#[test]
fn a_spend_with_two_identical_outputs_is_refused() {
    let (mut vm, seq, c1, c2) = two_objects(USD);
    let before = books(&vm);
    let r = vm.apply(seq + 1, &Op::Spend {
        spender: A,
        program: program::private_transfer(),
        inputs: vec![(c1, [0x71; 32]), (c2, [0x72; 32])],
        outputs: vec![out(A, USD, Fixed::whole(1), 3), out(A, USD, Fixed::whole(1), 3)],
    });
    assert_eq!(r, vec![Receipt::Refused("output already exists")]);
    unchanged(&vm, before);
}

#[test]
fn a_withdrawal_with_two_identical_change_outputs_is_refused() {
    let (mut vm, seq, c1, c2) = two_objects(USD);
    let before = books(&vm);
    let r = vm.apply(seq + 1, &Op::Withdraw {
        holder: A,
        program: program::withdraw(),
        inputs: vec![(c1, [0x73; 32]), (c2, [0x74; 32])],
        asset: USD,
        amount: Fixed::whole(1),
        destination: [0xDE; 32],
        outputs: vec![out(A, USD, Fixed(Fixed::whole(1).0 / 2), 3), out(A, USD, Fixed(Fixed::whole(1).0 / 2), 3)],
    });
    assert_eq!(r, vec![Receipt::Refused("output already exists")]);
    unchanged(&vm, before);
}
