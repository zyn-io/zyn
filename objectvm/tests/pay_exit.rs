//! Locks and vesting paid out through vault exits: `PayFund` on the wire.

use objectvm::pay::{Every, PayTerms, ScheduleExt, Stop};
use objectvm::{Limits, ObjectVm, Op, Receipt};
use zyn_vm::spec::MicrochainVm;
use zyn_vm::{program, Fixed};

fn fund_op(program: zyn_vm::program::ProgramId) -> Op {
    Op::PayFund {
        program,
        terms: PayTerms {
            payer: [0xA1; 32],
            asset: [0xB1; 32],
            amount: Fixed(10_000_000_000_000_000),
            every: Every::Days(30),
            first_due: 1_793_491_200,
            periods: Some(12),
            reference: [1; 32],
            nonce: [2; 32],
            ext: ScheduleExt { payout: [3; 32], refund: [4; 32], stop: Stop::Nobody, public: true },
        },
        gross: Fixed(120_000_000_000_000_000),
        external_ref: [5; 32],
    }
}

#[test]
fn pay_fund_round_trips_on_the_wire() {
    let op = fund_op(program::pay_fund());
    let wire = ObjectVm::encode_intent(&op);
    assert_eq!(wire[0], 75);
    let mut d = zyn_vm::read::Decoder::new(&wire);
    assert_eq!(ObjectVm::decode_intent(&mut d), Some(op));
}

#[test]
fn pay_fund_is_operator_only() {
    let op = fund_op(program::pay_fund());
    let clock = Op::PayClock { program: program::pay_clock(), at: 1 };
    assert!(ObjectVm::intent_authorities(&clock).is_empty());
    assert!(ObjectVm::intent_authorities(&op).is_empty());
}

#[test]
fn pay_fund_with_the_wrong_program_is_refused() {
    let mut vm = ObjectVm::genesis(212, Limits { max_io: 16 });
    let r = vm.apply(1, &fund_op(program::pay_clock()));
    assert_eq!(r.into_iter().next().unwrap(), Receipt::Refused("wrong program for a pay fund"));
}

#[test]
fn pay_fund_is_stubbed_until_it_has_a_body() {
    let mut vm = ObjectVm::genesis(212, Limits { max_io: 16 });
    let r = vm.apply(1, &fund_op(program::pay_fund()));
    assert_eq!(r.into_iter().next().unwrap(), Receipt::Refused("not yet"));
}
