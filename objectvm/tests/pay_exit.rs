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

// The wire bytes of fund_op(pay_fund()) as phase 1 shipped. A recorded
// PayFund must replay, so they must never change.
const PAY_FUND_WIRE_HEX: &str = "4b2a61e65def5983a1736ca167fa71bf2af0891232139cdac6a9339eeca1203815a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b10000000000000000002386f26fc10000000000001e000000006ae68100010000000c01010101010101010101010101010101010101010101010101010101010101010202020202020202020202020202020202020202020202020202020202020202030303030303030303030303030303030303030303030303030303030303030304040404040404040404040404040404040404040404040404040404040404040101000000000000000001aa535d3d0c00000505050505050505050505050505050505050505050505050505050505050505";

#[test]
fn pay_fund_wire_is_pinned() {
    let wire = ObjectVm::encode_intent(&fund_op(program::pay_fund()));
    let hex: String = wire.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(hex, PAY_FUND_WIRE_HEX);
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

// PayFund with a body (Task 4).

fn terms(amount: Fixed, periods: u32) -> PayTerms {
    PayTerms {
        payer: P,
        asset: ZEC,
        amount,
        every: Every::Days(1),
        first_due: NOV1,
        periods: Some(periods),
        reference: [4; 32],
        nonce: [2; 32],
        ext: ScheduleExt { payout: PAYOUT, refund: REFUND, stop: Stop::Payer, public: true },
    }
}

fn fund(c: &mut Chain, t: &PayTerms, gross: Fixed, txid: Hash) -> Receipt {
    c.apply(Op::PayFund { program: program::pay_fund(), terms: *t, gross, external_ref: txid })
}

/// Everything a refused fund must leave alone.
fn watched(c: &Chain) -> (std::collections::BTreeSet<Hash>, Vec<(Hash, i128)>, Vec<PendingExit>, usize, Vec<(Hash, i128)>, u64) {
    (
        c.vm.deposits.clone(),
        c.vm.issued.iter().map(|(k, v)| (*k, v.0)).collect(),
        c.vm.exits.clone(),
        c.vm.market.pay.schedules.len(),
        c.vm.market.pol.iter().map(|(k, v)| (*k, v.0)).collect(),
        c.vm.market.pay.time,
    )
}

fn sched(c: &Chain, t: &PayTerms) -> Option<Schedule> {
    c.vm.market.pay.schedules.get(&pay::intake_id(t)).copied()
}

#[test]
fn fund_creates_a_lock_from_a_deposit() {
    let mut c = Chain::new();
    let t = terms(zec(1000), 1);
    let r = fund(&mut c, &t, zec(1000), [7; 32]);
    assert_eq!(r, Receipt::Paid { id: pay::intake_id(&t) });
    let s = sched(&c, &t).unwrap();
    assert_eq!((s.pot, s.state, s.remaining, s.index), (zec(1000), ScheduleState::Active, Some(1), 0));
    assert_eq!((s.payer, s.payee, s.ext), (P, [0; 32], Some(t.ext)));
    assert_eq!(c.issued(), zec(1000).0);
    assert!(c.vm.deposits.contains(&[7; 32]));
    assert!(c.vm.exits.is_empty());
}

#[test]
fn fund_takes_whole_releases_and_returns_the_rest() {
    let mut c = Chain::new();
    let t = terms(zec(500), 2);
    fund(&mut c, &t, Fixed(1_234_500_000_000_000_000), [7; 32]);
    assert_eq!(sched(&c, &t).unwrap().pot, zec(1000));
    assert_eq!(c.vm.exits.len(), 1);
    assert_eq!((c.vm.exits[0].destination, c.vm.exits[0].amount), (REFUND, Fixed(234_500_000_000_000_000)));
    assert_eq!(c.issued(), zec(1000).0);
}

#[test]
fn fund_after_first_due_pays_next_tick() {
    let mut c = Chain::new();
    let mut t = terms(zec(500), 2);
    t.first_due = START - 1;
    fund(&mut c, &t, zec(1000), [7; 32]);
    assert_eq!(sched(&c, &t).unwrap().state, ScheduleState::Active);
    assert!(c.vm.exits.is_empty());
    c.clock_to(START + 1);
    let s = sched(&c, &t).unwrap();
    assert_eq!((s.index, s.pot), (1, zec(500)));
    assert_eq!(c.vm.exits.len(), 1);
    assert_eq!(c.vm.exits[0].destination, PAYOUT);
}

#[test]
fn second_payment_to_a_public_schedule_is_returned() {
    let mut c = Chain::new();
    let t = terms(zec(500), 2);
    fund(&mut c, &t, zec(1000), [7; 32]);
    let issued = c.issued();
    fund(&mut c, &t, zec(1000), [8; 32]);
    assert_eq!(sched(&c, &t).unwrap().pot, zec(1000));
    assert_eq!(c.vm.exits.len(), 1);
    assert_eq!((c.vm.exits[0].destination, c.vm.exits[0].amount), (REFUND, zec(1000)));
    assert_eq!(c.issued(), issued);
    assert!(c.vm.deposits.contains(&[8; 32]));
}

#[test]
fn fund_is_credited_once_per_txid() {
    let mut c = Chain::new();
    let t = terms(zec(500), 2);
    fund(&mut c, &t, zec(1000), [7; 32]);
    let before = watched(&c);
    let r = fund(&mut c, &t, zec(1000), [7; 32]);
    assert_eq!(refusal(r), "that deposit is already credited");
    assert_eq!(watched(&c), before);
}

#[test]
fn fund_below_one_release_is_returned() {
    let mut c = Chain::new();
    let t = terms(zec(500), 2);
    fund(&mut c, &t, zec(300), [7; 32]);
    assert!(sched(&c, &t).is_none());
    assert_eq!(c.vm.exits.len(), 1);
    assert_eq!((c.vm.exits[0].destination, c.vm.exits[0].amount), (REFUND, zec(300)));
    assert_eq!(c.issued(), 0);
}

#[test]
fn fund_with_bad_terms_is_returned_not_lost() {
    let mut c = Chain::new();
    let t = terms(zec(1), 2);
    fund(&mut c, &t, zec(1000), [7; 32]);
    assert!(sched(&c, &t).is_none());
    assert_eq!(c.vm.exits.len(), 1);
    assert_eq!((c.vm.exits[0].destination, c.vm.exits[0].amount), (REFUND, zec(1000)));
}

// Audit, 27 Oct 2026: terms whose last release overflows the calendar used
// to panic the VM; they are bad terms, so the deposit goes back.
#[test]
fn fund_with_a_huge_month_count_is_returned_not_a_panic() {
    let mut c = Chain::new();
    let mut t = terms(zec(500), 80_000_001);
    t.every = Every::Months(u32::MAX);
    let r = fund(&mut c, &t, zec(1000), [7; 32]);
    assert_eq!(r, Receipt::Paid { id: pay::intake_id(&t) });
    assert!(sched(&c, &t).is_none());
    assert_eq!(c.vm.exits.len(), 1);
    assert_eq!((c.vm.exits[0].destination, c.vm.exits[0].amount), (REFUND, zec(1000)));
    assert_eq!(c.issued(), 0);
}

#[test]
fn fund_before_the_clock_started_is_returned() {
    let mut vm = ObjectVm::genesis(212, Limits { max_io: 16 });
    let t = terms(zec(500), 2);
    let r = vm.apply(1, &Op::PayFund { program: program::pay_fund(), terms: t, gross: zec(1000), external_ref: [7; 32] });
    assert!(!ObjectVm::rejected(&r[0]), "{r:?}");
    assert_eq!(vm.conserved(), Ok(()));
    assert!(vm.market.pay.schedules.is_empty());
    assert_eq!((vm.exits.len(), vm.exits[0].destination, vm.exits[0].amount), (1, REFUND, zec(1000)));
}

#[test]
fn a_partly_funded_grant_ends_after_what_was_paid() {
    let mut c = Chain::new();
    let t = terms(zec(500), 3);
    fund(&mut c, &t, zec(1000), [7; 32]);
    let s = sched(&c, &t).unwrap();
    assert_eq!((s.remaining, s.pot), (Some(2), zec(1000)));
    c.clock_to(NOV1 + DAY);
    let s = sched(&c, &t).unwrap();
    assert_eq!((s.state, s.pot), (ScheduleState::Ended, Fixed::ZERO));
    assert_eq!(c.vm.exits.len(), 2);
    assert!(c.vm.exits.iter().all(|e| e.destination == PAYOUT));
}

#[test]
fn fund_refusals_write_nothing() {
    let mut c = Chain::new();
    let t = terms(zec(500), 2);
    let before = watched(&c);
    assert!(matches!(fund(&mut c, &t, Fixed::ZERO, [7; 32]), Receipt::Refused(_)));
    assert!(matches!(fund(&mut c, &t, zec(1000), [0; 32]), Receipt::Refused(_)));
    let mut no_refund = t;
    no_refund.ext.refund = [0; 32];
    assert!(matches!(fund(&mut c, &no_refund, zec(1000), [7; 32]), Receipt::Refused(_)));
    assert_eq!(watched(&c), before);
}

#[test]
fn fund_tops_up_an_existing_private_schedule_up_to_remaining() {
    let mut c = Chain::new();
    let mut t = terms(zec(500), 3);
    t.ext.public = false;
    fund(&mut c, &t, zec(500), [7; 32]);
    assert_eq!(sched(&c, &t).unwrap().pot, zec(500));
    fund(&mut c, &t, zec(3000), [8; 32]);
    let s = sched(&c, &t).unwrap();
    assert_eq!(s.pot, zec(1500));
    assert_eq!(c.vm.exits.len(), 1);
    assert_eq!((c.vm.exits[0].destination, c.vm.exits[0].amount), (REFUND, zec(2000)));
    assert_eq!(c.issued(), zec(1500).0);
}

// Audit, 27 Oct 2026: reviving a schedule that ran dry skips the periods
// missed while unfunded, as PayTopUp does; it used to pay them all at once.
#[test]
fn fund_reviving_an_unfunded_schedule_skips_the_missed_periods() {
    let mut c = Chain::new();
    let mut t = terms(zec(500), 20);
    t.ext.public = false;
    fund(&mut c, &t, zec(500), [7; 32]);
    c.clock_to(NOV1 + DAY);
    let s = sched(&c, &t).unwrap();
    assert_eq!((s.state, s.index, s.remaining, s.pot), (ScheduleState::Unfunded, 1, Some(19), Fixed::ZERO));
    assert_eq!(c.vm.exits.len(), 1);
    // Ten daily releases (1 to 10) fall due while it is dry.
    c.clock_to(NOV1 + 10 * DAY);
    fund(&mut c, &t, zec(5000), [8; 32]);
    let s = sched(&c, &t).unwrap();
    // It resumes at the period due now; 1 to 9 count against the term.
    assert_eq!((s.state, s.index, s.remaining, s.pot), (ScheduleState::Active, 10, Some(10), zec(5000)));
    assert_eq!(c.vm.exits.len(), 1);
    c.clock_to(NOV1 + 10 * DAY + 1);
    let s = sched(&c, &t).unwrap();
    assert_eq!((s.index, s.remaining, s.pot), (11, Some(9), zec(4500)));
    assert_eq!(c.vm.exits.len(), 2);
    assert_eq!(c.vm.exits[1].destination, PAYOUT);
}

#[test]
fn a_private_extended_schedule_cannot_be_topped_up() {
    let mut c = Chain::new();
    c.seed(P, zec(500), 4, zec(1000), Stop::Payer, false);
    let r = c.apply(Op::PayTopUp { payer: P, program: program::pay_manage(), schedule: ID, periods: 1, inputs: Vec::new(), change: Vec::new() });
    assert_eq!(refusal(r), "top up a scheduled ZEC payment by paying its address");
}

// A stop pays what is already due first (final review F6).

fn stop(c: &mut Chain, payer: AccountId, t: &PayTerms) -> Receipt {
    c.apply(Op::PayCancel { payer, program: program::pay_manage(), schedule: pay::intake_id(t) })
}

#[test]
fn a_stop_pays_a_release_already_due_before_returning_the_rest() {
    let mut c = Chain::new();
    // Funded after its first date: the release is due, and the clock has not
    // posted since, so it is still unpaid.
    let mut t = terms(zec(500), 3);
    t.first_due = START - 1;
    fund(&mut c, &t, zec(1500), [7; 32]);
    assert!(c.vm.exits.is_empty());
    let (issued, pol) = (c.issued(), c.pol());
    assert_eq!(refusal(stop(&mut c, Q, &t)), "not your schedule");
    let r = stop(&mut c, P, &t);
    assert!(!ObjectVm::rejected(&r), "{r:?}");
    let fee = fee_of_exit(zec(500));
    let net = Fixed(zec(500).0 - fee.0);
    let got: Vec<(Hash, Fixed)> = c.vm.exits.iter().map(|e| (e.destination, e.amount)).collect();
    assert_eq!(got, vec![(PAYOUT, net), (REFUND, zec(1000))]);
    let s = sched(&c, &t).unwrap();
    assert_eq!((s.state, s.pot, s.index), (ScheduleState::Cancelled, Fixed::ZERO, 1));
    assert!(c.vm.market.pay.payments.contains_key(&pay::pay_payment_id(&pay::intake_id(&t), 0)));
    assert_eq!(c.pol(), pol + fee.0);
    assert_eq!(c.issued(), issued - net.0 - zec(1000).0);
    assert_eq!(c.vm.conserved(), Ok(()));
}

#[test]
fn a_stop_after_every_release_fell_due_pays_them_all_and_returns_nothing() {
    let mut c = Chain::new();
    let mut t = terms(zec(500), 2);
    t.first_due = START - 2 * DAY;
    fund(&mut c, &t, zec(1000), [7; 32]);
    let r = stop(&mut c, P, &t);
    assert!(!ObjectVm::rejected(&r), "{r:?}");
    assert_eq!(c.vm.exits.len(), 2);
    assert!(c.vm.exits.iter().all(|e| e.destination == PAYOUT));
    let s = sched(&c, &t).unwrap();
    assert_eq!((s.state, s.pot, s.index), (ScheduleState::Ended, Fixed::ZERO, 2));
    assert_eq!(c.vm.conserved(), Ok(()));
}

#[test]
fn a_stop_with_nothing_due_returns_the_whole_pot() {
    let mut c = Chain::new();
    let t = terms(zec(500), 2);
    fund(&mut c, &t, zec(1000), [7; 32]);
    let r = stop(&mut c, P, &t);
    assert!(!ObjectVm::rejected(&r), "{r:?}");
    let got: Vec<(Hash, Fixed)> = c.vm.exits.iter().map(|e| (e.destination, e.amount)).collect();
    assert_eq!(got, vec![(REFUND, zec(1000))]);
    assert_eq!(sched(&c, &t).unwrap().state, ScheduleState::Cancelled);
}

#[test]
fn a_stop_refused_for_fee_headroom_writes_nothing() {
    let mut c = Chain::new();
    let mut t = terms(zec(500), 3);
    t.first_due = START - 1;
    fund(&mut c, &t, zec(1500), [7; 32]);
    // A pot so full the release's fee cannot be added (state no ledger
    // reaches, so conservation is not checked here).
    c.vm.market.pol.insert(ZEC, Fixed(i128::MAX));
    let before = watched(&c);
    let s_before = sched(&c, &t);
    let r = c.vm.apply(c.seq + 1, &Op::PayCancel { payer: P, program: program::pay_manage(), schedule: pay::intake_id(&t) });
    assert_eq!(r.into_iter().next().unwrap(), Receipt::Refused("fee overflow"));
    assert_eq!(watched(&c), before);
    assert_eq!(sched(&c, &t), s_before);
}

#[test]
fn a_stop_with_more_releases_due_than_one_op_pays_is_refused_and_writes_nothing() {
    let mut c = Chain::new();
    // 310 daily releases, 300 of them due by the clock's time.
    let mut t = terms(pay::MIN_EXIT_PAY, 310);
    t.first_due = START - 299 * DAY;
    fund(&mut c, &t, Fixed(pay::MIN_EXIT_PAY.0 * 310), [7; 32]);
    let s_before = sched(&c, &t).unwrap();
    assert_eq!((s_before.index, s_before.remaining), (0, Some(310)));
    let before = watched(&c);
    let payments = c.vm.market.pay.payments.len();
    assert_eq!(refusal(stop(&mut c, P, &t)), "too many releases are due; try again after the next pay clock");
    assert_eq!(watched(&c), before);
    assert_eq!(sched(&c, &t), Some(s_before));
    assert_eq!(c.vm.market.pay.payments.len(), payments);
    // The clock pays the backlog (256, then 44); the stop then goes through
    // and only the ten releases not yet due go back.
    c.apply(Op::PayClock { program: program::pay_clock(), at: START + 1 });
    c.apply(Op::PayClock { program: program::pay_clock(), at: START + 2 });
    assert_eq!(sched(&c, &t).unwrap().index, 300);
    let r = stop(&mut c, P, &t);
    assert!(!ObjectVm::rejected(&r), "{r:?}");
    assert_eq!(c.vm.exits.iter().filter(|e| e.destination == PAYOUT).count(), 300);
    let back: Vec<Fixed> = c.vm.exits.iter().filter(|e| e.destination == REFUND).map(|e| e.amount).collect();
    assert_eq!(back, vec![Fixed(pay::MIN_EXIT_PAY.0 * 10)]);
    assert_eq!(sched(&c, &t).unwrap().state, ScheduleState::Cancelled);
    assert_eq!(c.vm.conserved(), Ok(()));
}
