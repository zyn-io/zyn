//! An operator envelope vouches for intents nobody signs: seals, clocks,
//! credits. Around an intent that names a signer it is the sequencer signing
//! for a holder, and the ledger used to apply it — any holder's notes, spent
//! on the operator's word (LF-3). `decode_authorized` refuses that record; the
//! VM refuses it too, so no door into the sequencer can apply one.

use objectvm::{Limits, ObjectVm, Op, Receipt};
use zyn_vm::commit::Encoder;
use zyn_vm::spec::MicrochainVm;
use zyn_vm::verify::{encode_authorized, Authorized};
use zyn_vm::{program, Fixed};

const CHAIN: u32 = 212;
const A: [u8; 32] = [7; 32];
const REFUSED: Receipt = Receipt::Refused("an operator envelope cannot carry an intent a holder signs");

fn register(account: [u8; 32]) -> Op {
    Op::Register { account, program: program::register_viewing_key(), viewing: [0x42; 32] }
}

fn operator(op: &Op) -> Vec<u8> {
    encode_authorized::<ObjectVm>(&Authorized::operator(op.clone()))
}

/// A signed record's layout with one Ed25519 credential. The VM checks no
/// signatures (S1); that is `decode_authorized`'s job, so these bytes need not
/// verify to show the VM leaves a signed record alone.
fn signed(op: &Op) -> Vec<u8> {
    let mut e = Encoder::new();
    e.bytes(b"ZYNAUTH1").u8(1).u32(CHAIN).bytes(&[0u8; 32]).u64(1_000).u8(1).u8(0).bytes(&[1u8; 32]).bytes(&[2u8; 64]);
    let i = ObjectVm::encode_intent(op);
    e.u32(i.len() as u32).bytes(&i);
    e.finish().to_vec()
}

#[test]
fn an_operator_envelope_around_a_holders_intent_is_refused() {
    let mut vm = ObjectVm::genesis(CHAIN, Limits { max_io: 16 });
    let op = register(A);
    assert_eq!(vm.apply_committed(1, &op, &operator(&op)), vec![REFUSED]);
    assert!(vm.viewing.is_empty(), "nothing was registered");
    assert_eq!(vm.seq, 1, "the record still takes its place in the sequence");
}

#[test]
fn every_intent_a_holder_signs_is_refused_from_the_operator() {
    let mut vm = ObjectVm::genesis(CHAIN, Limits { max_io: 16 });
    let spend = Op::Spend { spender: A, program: program::private_transfer(), inputs: vec![([1; 32], [2; 32])], outputs: vec![] };
    let withdraw = Op::Withdraw {
        holder: A,
        program: program::withdraw(),
        inputs: vec![([1; 32], [2; 32])],
        asset: [3; 32],
        amount: Fixed::whole(1),
        destination: [4; 32],
        outputs: vec![],
    };
    for (seq, op) in [register(A), spend, withdraw].iter().enumerate() {
        assert!(!ObjectVm::intent_authorities(op).is_empty());
        assert_eq!(vm.apply_committed(seq as u64 + 1, op, &operator(op)), vec![REFUSED]);
    }
}

#[test]
fn the_operators_own_intents_still_apply() {
    let mut vm = ObjectVm::genesis(CHAIN, Limits { max_io: 16 });
    let mint = Op::Mint { asset: [3; 32], amount: Fixed::whole(1), owner: A, nonce: [5; 32] };
    let r = vm.apply_committed(1, &mint, &operator(&mint));
    assert!(matches!(r[0], Receipt::Minted { .. }), "{r:?}");
    let seal = ObjectVm::seal_intent();
    let r = vm.apply_committed(2, &seal, &operator(&seal));
    assert!(ObjectVm::sealed(&r).is_some(), "{r:?}");
}

#[test]
fn a_signed_record_is_left_to_the_verifier() {
    let mut vm = ObjectVm::genesis(CHAIN, Limits { max_io: 16 });
    let op = register(A);
    assert_eq!(vm.apply_committed(1, &op, &signed(&op)), vec![Receipt::Registered { account: A }]);
}
