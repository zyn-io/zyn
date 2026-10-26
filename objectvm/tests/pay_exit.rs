//! Scheduled ZEC: `PayFund` on the wire, and a schedule with an extension
//! paying vault exits to its fixed destinations instead of a Zyn account. The
//! exit tests seed extended schedules straight into ledger state, because
//! `PayFund` has no body yet.

use objectvm::pay::{self, fee_of_exit, Every, PayTerms, Schedule, ScheduleExt, ScheduleState, Stop};
use objectvm::{Limits, ObjectVm, Op, PendingExit, Receipt};
use zyn_vm::commit::Hash;
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::{program, Fixed};

const ZEC: [u8; 32] = [0x2E; 32];
const P: AccountId = [0xA1; 32];
const Q: AccountId = [0xA2; 32];
const PAYOUT: Hash = [5; 32];
const REFUND: Hash = [6; 32];
const DAY: u64 = 86_400;
// 2026-11-01 00:00:00 UTC
const NOV1: u64 = 1_793_491_200;
const START: u64 = NOV1 - DAY;
const ID: Hash = [9; 32];

fn zec(thousandths: i128) -> Fixed {
    Fixed(thousandths * 1_000_000_000_000_000)
}

struct Chain {
    vm: ObjectVm,
    seq: u64,
}

impl Chain {
    fn new() -> Chain {
        let mut c = Chain { vm: ObjectVm::genesis(212, Limits { max_io: 16 }), seq: 0 };
        let r = c.apply(Op::PayClock { program: program::pay_clock(), at: START });
        assert!(!ObjectVm::rejected(&r), "{r:?}");
        c
    }

    fn apply(&mut self, op: Op) -> Receipt {
        self.seq += 1;
        let r = self.vm.apply(self.seq, &op);
        assert_eq!(self.vm.conserved(), Ok(()), "after {op:?}");
        r.into_iter().next().unwrap()
    }

    /// An extended schedule holding `pot`, backed by issued supply.
    fn seed(&mut self, payer: AccountId, amount: Fixed, periods: u32, pot: Fixed, stop: Stop, public: bool) {
        let s = Schedule {
            payer,
            payee: [0; 32],
            asset: ZEC,
            amount,
            every: Every::Days(1),
            first_due: NOV1,
            index: 0,
            remaining: Some(periods),
            pot,
            reference: [4; 32],
            state: ScheduleState::Active,
            ext: Some(ScheduleExt { payout: PAYOUT, refund: REFUND, stop, public }),
        };
        self.vm.market.pay.schedules.insert(ID, s);
        let supply = self.vm.issued.entry(ZEC).or_insert(Fixed::ZERO);
        supply.0 += pot.0;
        assert_eq!(self.vm.conserved(), Ok(()));
    }

    fn clock_to(&mut self, to: u64) {
        let mut at = self.vm.market.pay.time;
        while at < to {
            at = (at + pay::MAX_PAY_CLOCK_STEP_SECS).min(to);
            let r = self.apply(Op::PayClock { program: program::pay_clock(), at });
            assert!(!ObjectVm::rejected(&r), "{r:?}");
        }
    }

    fn cancel(&mut self, payer: AccountId) -> Receipt {
        self.apply(Op::PayCancel { payer, program: program::pay_manage(), schedule: ID })
    }

    fn pol(&self) -> i128 {
        self.vm.market.pol.get(&ZEC).map_or(0, |p| p.0)
    }

    fn issued(&self) -> i128 {
        self.vm.issued[&ZEC].0
    }
}

fn refusal(r: Receipt) -> &'static str {
    match r {
        Receipt::Refused(why) => why,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_release_becomes_an_exit_to_the_payout() {
    let mut c = Chain::new();
    c.seed(P, zec(500), 2, zec(1000), Stop::Payer, true);
    let (issued, pol) = (c.issued(), c.pol());
    c.clock_to(NOV1);
    let fee = fee_of_exit(zec(500));
    let net = Fixed(zec(500).0 - fee.0);
    let epoch = c.vm.epoch;
    assert_eq!(c.vm.exits.last(), Some(&PendingExit { asset: ZEC, amount: net, destination: PAYOUT, since_epoch: epoch, paid_by: None }));
    assert_eq!(c.vm.exits.len(), 1);
    let s = c.vm.market.pay.schedules[&ID];
    assert_eq!(s.pot, zec(500));
    assert_eq!(s.index, 1);
    assert_eq!(s.state, ScheduleState::Active);
    assert_eq!(c.issued(), issued - net.0);
    assert_eq!(c.pol(), pol + fee.0);
    assert_eq!(c.vm.conserved(), Ok(()));
}

#[test]
fn the_last_release_ends_it_and_returns_nothing_when_nothing_is_left() {
    let mut c = Chain::new();
    c.seed(P, zec(500), 2, zec(1000), Stop::Payer, true);
    c.clock_to(NOV1 + DAY);
    let s = c.vm.market.pay.schedules[&ID];
    assert_eq!(s.state, ScheduleState::Ended);
    assert_eq!(s.pot, Fixed::ZERO);
    assert_eq!(c.vm.exits.len(), 2);
    assert!(c.vm.exits.iter().all(|e| e.destination == PAYOUT));
    assert_eq!(c.vm.conserved(), Ok(()));
}

#[test]
fn the_last_release_returns_a_leftover_to_the_refund() {
    let mut c = Chain::new();
    c.seed(P, zec(500), 1, zec(1200), Stop::Payer, true);
    c.clock_to(NOV1);
    assert_eq!(c.vm.market.pay.schedules[&ID].state, ScheduleState::Ended);
    assert_eq!(c.vm.exits.len(), 2);
    assert_eq!((c.vm.exits[1].destination, c.vm.exits[1].amount), (REFUND, zec(700)));
    assert_eq!(c.vm.conserved(), Ok(()));
}

#[test]
fn nobody_can_stop_a_lock() {
    let mut c = Chain::new();
    c.seed([0; 32], zec(500), 2, zec(1000), Stop::Nobody, true);
    assert_eq!(refusal(c.cancel([0; 32])), "this schedule cannot be stopped");
    assert_eq!(refusal(c.cancel(Q)), "this schedule cannot be stopped");
    assert_eq!(c.vm.market.pay.schedules[&ID].state, ScheduleState::Active);
    assert!(c.vm.exits.is_empty());
}

#[test]
fn stop_returns_to_the_refund_destination() {
    let mut c = Chain::new();
    c.seed(P, zec(500), 2, zec(1000), Stop::Payer, true);
    c.clock_to(NOV1);
    assert_eq!(refusal(c.cancel(Q)), "not your schedule");
    let issued = c.issued();
    let r = c.cancel(P);
    assert!(!ObjectVm::rejected(&r), "{r:?}");
    let last = c.vm.exits.last().unwrap();
    assert_eq!((last.destination, last.amount, last.asset), (REFUND, zec(500), ZEC));
    let s = c.vm.market.pay.schedules[&ID];
    assert_eq!((s.state, s.pot), (ScheduleState::Cancelled, Fixed::ZERO));
    assert_eq!(c.issued(), issued - zec(500).0);
    assert_eq!(c.vm.conserved(), Ok(()));
}

#[test]
fn a_public_schedule_cannot_be_topped_up() {
    let mut c = Chain::new();
    c.seed(P, zec(500), 4, zec(1000), Stop::Payer, true);
    let r = c.apply(Op::PayTopUp { payer: P, program: program::pay_manage(), schedule: ID, periods: 1, inputs: Vec::new(), change: Vec::new() });
    assert_eq!(refusal(r), "a lock or vesting grant cannot be topped up");
}

// PayFund on the wire (Task 2).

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

#[test]
fn a_private_extended_schedule_cannot_be_topped_up() {
    let mut c = Chain::new();
    c.seed(P, zec(500), 4, zec(1000), Stop::Payer, false);
    let r = c.apply(Op::PayTopUp { payer: P, program: program::pay_manage(), schedule: ID, periods: 1, inputs: Vec::new(), change: Vec::new() });
    assert_eq!(refusal(r), "top up a scheduled ZEC payment by paying its address");
}
