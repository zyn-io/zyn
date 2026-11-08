//! The activation scan's probe (`objectvm::probe`): it forces one gated rule
//! on, on one thread, and nothing else. Outside a scan every gate is exactly
//! its activation epoch, so no replay moves.

use objectvm::probe::{self, Gate};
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

fn registered(id: u32) -> ObjectVm {
    let mut vm = ObjectVm::genesis(id, Limits { max_io: 8 });
    vm.apply(
        1,
        &Op::Register { account: ALICE, program: program::register_viewing_key(), viewing: viewing_public(&StaticSecret::from([0xA1; 32])) },
    );
    vm
}

/// A deposit whose note ciphertext is longer than any honest wallet writes.
fn long_deposit(vm: &ObjectVm) -> Op {
    let mut op = ingress::credit(vm, ZEC, Fixed::whole(1), ALICE, [0x77; 32], [0x55; 32], StaticSecret::from([0x33; 32])).unwrap();
    let mut grown = false;
    if let Op::Deposit { enc, .. } | Op::DepositWithFee { enc, .. } = &mut op {
        enc.ciphertext.extend_from_slice(&[0u8; 64]);
        grown = true;
    }
    assert!(grown, "credit makes a Deposit: {op:?}");
    assert!(ObjectVm::carries_long_ciphertext(&op));
    op
}

fn funded(id: u32) -> (ObjectVm, Hash) {
    let mut vm = registered(id);
    let op = ingress::credit(&vm, ZEC, Fixed::whole(1), ALICE, [0x77; 32], [0x55; 32], StaticSecret::from([0x33; 32])).unwrap();
    assert!(!ObjectVm::rejected(&vm.apply(2, &op)[0]));
    let c = *vm.live.iter().find(|(_, n)| n.owner == ALICE).unwrap().0;
    (vm, c)
}

fn dust_withdraw(c: Hash) -> Op {
    let amount = Fixed(10_000 * ZAT + 1);
    Op::Withdraw {
        holder: ALICE,
        program: program::withdraw(),
        inputs: vec![(c, nullifier(&[1; 32], &c))],
        asset: ZEC,
        amount,
        destination: [0xDE; 32],
        outputs: vec![Output {
            note: Note { asset: ZEC, amount: Fixed(Fixed::whole(1).0 - amount.0), owner: ALICE, nonce: [0x66; 32] },
            enc: enc(),
        }],
    }
}

#[test]
fn nothing_is_forced_outside_a_scan() {
    assert!(!probe::any_forced());
    for id in [212, 26460] {
        let vm = registered(id);
        let op = long_deposit(&vm);
        let mut a = vm.clone();
        assert!(!ObjectVm::rejected(&a.apply(2, &op)[0]), "chain {id}: the rule waits for its epoch");
    }
}

#[test]
fn forcing_the_ciphertext_rule_refuses_what_the_live_rule_took_and_the_guard_puts_it_back() {
    let vm = registered(212);
    let op = long_deposit(&vm);
    {
        let _g = probe::force(&[Gate::Ciphertext]);
        let mut a = vm.clone();
        assert_eq!(a.apply(2, &op), vec![Receipt::Refused("a note's ciphertext is at most 144 bytes")]);
    }
    assert!(!probe::any_forced());
    let mut b = vm.clone();
    assert!(!ObjectVm::rejected(&b.apply(2, &op)[0]));
}

#[test]
fn forcing_one_gate_leaves_the_others_alone() {
    let vm = registered(212);
    let op = long_deposit(&vm);
    let _g = probe::force(&[Gate::ExitRules, Gate::ListingPrice, Gate::Witness]);
    let mut a = vm.clone();
    assert!(!ObjectVm::rejected(&a.apply(2, &op)[0]), "the ciphertext rule was not forced");
}

#[test]
fn forcing_the_exit_rules_refuses_a_dust_exit() {
    let (vm, c) = funded(26460);
    let op = dust_withdraw(c);
    let mut live = vm.clone();
    assert!(!ObjectVm::rejected(&live.apply(3, &op)[0]));
    let _g = probe::force(&[Gate::ExitRules]);
    let mut probed = vm.clone();
    assert!(ObjectVm::rejected(&probed.apply(3, &op)[0]));
    assert!(probed.exits.is_empty());
}

#[test]
fn a_forced_gate_is_this_threads_only() {
    let vm = registered(212);
    let op = long_deposit(&vm);
    let _g = probe::force(&Gate::ALL);
    let (vm2, op2) = (vm.clone(), op.clone());
    let other = std::thread::spawn(move || {
        let mut a = vm2;
        (probe::any_forced(), ObjectVm::rejected(&a.apply(2, &op2)[0]))
    })
    .join()
    .unwrap();
    assert_eq!(other, (false, false), "another thread sees nothing forced");
}

#[test]
fn nested_guards_restore_in_order() {
    let a = probe::force(&[Gate::Ciphertext]);
    {
        let _b = probe::force(&[Gate::ExitRules]);
        assert!(probe::any_forced());
    }
    assert!(probe::any_forced(), "the outer guard still holds");
    drop(a);
    assert!(!probe::any_forced());
}

#[test]
fn every_gate_names_its_constant() {
    for g in Gate::ALL {
        assert!(g.constant(26460).contains("MAINNET"));
        assert!(g.constant(212).contains("TESTNET"));
        assert!(!g.name().is_empty());
    }
}
