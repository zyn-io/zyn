//! Zyn Pay: scheduled payments funded at approval, one-off payments, and
//! refunds that go back to the payer without the payee learning who paid
//! (spec 2026-10-23-zyn-scheduled-payments-design.md).
//!
//! Value on this ledger lives in notes, and spending a note needs a nullifier
//! only its owner can derive. So the ledger cannot take money from a payer
//! later: approval moves the funded periods out of the payer's notes into the
//! schedule's pot, and the pay clock pays out of the pot.

use std::collections::BTreeMap;

use zyn_vm::commit::{Encoder, Hash};
use zyn_vm::derive::Address;
use zyn_vm::spec::AccountId;
use zyn_vm::Fixed;

use crate::{ObjectVm, Output, Receipt};

/// 0.5% of each payment, from the payee's side, to the ZYN pot.
pub const PAY_FEE_BPS: i128 = 50;
/// Most payouts one `PayClock` makes; the rest wait for the next (S5).
pub const MAX_DUE_PER_TICK: usize = 256;
/// One post moves the pay clock at most an hour (as lending's, §179.6).
pub const MAX_PAY_CLOCK_STEP_SECS: u64 = 3600;
/// The least a scheduled period or a one-off payment may be: 0.001 of a
/// token with 18 decimals. Each schedule and payment is a record kept for
/// good, so dust amounts would grow state for nothing. Refunds have no floor.
pub const MIN_PAY_AMOUNT: Fixed = Fixed(1_000_000_000_000_000);

/// The least one release of a lock or vesting grant may be: 0.01 ZEC, so the
/// settler's network fee stays small against it.
pub const MIN_EXIT_PAY: Fixed = Fixed(10_000_000_000_000_000);
/// Any amount owed back below this goes to the ZYN pot instead of an exit,
/// because the settler takes the network fee from the payout: 0.001 ZEC.
pub const MIN_EXIT_REMAINDER: Fixed = Fixed(1_000_000_000_000_000);
/// One zatoshi in `Fixed` (18 decimals against ZEC's 8).
const ZATOSHI: i128 = 10_000_000_000;

const DAY: u64 = 86_400;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Every {
    Days(u32),
    Months(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScheduleState {
    Active,
    Unfunded,
    Ended,
    Cancelled,
}

/// Who may stop a lock or vesting grant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stop {
    Payer,
    Nobody,
}

/// What makes a schedule pay out to a Zcash address through a vault exit
/// instead of to a Zyn account. Both destinations are fixed at creation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScheduleExt {
    /// Where each release is paid out (a hash of the destination).
    pub payout: Hash,
    /// Where a stop or a leftover goes.
    pub refund: Hash,
    pub stop: Stop,
    /// Its terms may be shown by id.
    pub public: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Schedule {
    pub payer: AccountId,
    pub payee: AccountId,
    pub asset: Address,
    /// Per period.
    pub amount: Fixed,
    pub every: Every,
    pub first_due: u64,
    /// Periods paid so far; the next due is `due_at(first_due, every, index)`.
    pub index: u32,
    /// Periods still to pay; `None` runs until cancelled.
    pub remaining: Option<u32>,
    /// Set aside and not yet paid.
    pub pot: Fixed,
    /// The payee's own id for this subscription.
    pub reference: Hash,
    pub state: ScheduleState,
    /// `None` for a schedule that pays a Zyn account.
    pub ext: Option<ScheduleExt>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PaymentRecord {
    pub payer: AccountId,
    pub payee: AccountId,
    pub asset: Address,
    /// What the payer paid, fee included.
    pub amount: Fixed,
    pub fee: Fixed,
    pub refunded: Fixed,
    pub refunds: u32,
    /// Pay-clock time it was made.
    pub at: u64,
    /// The payee's own id: a one-off's own reference, or its schedule's.
    pub reference: Hash,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Pay {
    pub time: u64,
    pub schedules: BTreeMap<Hash, Schedule>,
    pub payments: BTreeMap<Hash, PaymentRecord>,
}

impl Pay {
    pub fn is_empty(&self) -> bool {
        self.time == 0 && self.schedules.is_empty() && self.payments.is_empty()
    }
}

fn id(domain: &[u8], parts: &[&[u8]]) -> Hash {
    let mut e = Encoder::new();
    e.bytes(domain);
    for p in parts {
        e.bytes(p);
    }
    e.leaf()
}

pub fn schedule_id(payer: &AccountId, nonce: &Hash) -> Hash {
    id(b"objectvm.pay.schedule.v1", &[payer, nonce])
}

pub fn pay_payment_id(schedule: &Hash, period: u32) -> Hash {
    id(b"objectvm.pay.payment.v1", &[schedule, &period.to_be_bytes()])
}

pub fn pay_once_id(payer: &AccountId, nonce: &Hash) -> Hash {
    id(b"objectvm.pay.once.v1", &[payer, nonce])
}

pub fn refund_source(payment: &Hash, n: u32) -> Hash {
    id(b"objectvm.pay.refund.v1", &[payment, &n.to_be_bytes()])
}

pub fn cancel_source(schedule: &Hash) -> Hash {
    id(b"objectvm.pay.cancel.v1", &[schedule])
}

pub fn fee_of(amount: Fixed) -> Fixed {
    Fixed(amount.0.saturating_mul(PAY_FEE_BPS) / 10_000)
}

/// `fee_of`, rounded down to whole zatoshi, for a release that leaves as a
/// vault exit.
pub fn fee_of_exit(amount: Fixed) -> Fixed {
    let f = fee_of(amount).0;
    Fixed(f - f % ZATOSHI)
}

/// What a payer agrees to when they fund a lock or vesting grant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PayTerms {
    pub payer: AccountId,
    pub asset: Address,
    /// Per release.
    pub amount: Fixed,
    pub every: Every,
    pub first_due: u64,
    pub periods: Option<u32>,
    pub reference: Hash,
    pub nonce: Hash,
    pub ext: ScheduleExt,
}

fn encode_ext(e: &mut Encoder, x: &ScheduleExt) {
    e.bytes(&x.payout).bytes(&x.refund).u8(match x.stop {
        Stop::Payer => 0,
        Stop::Nobody => 1,
    });
    e.u8(x.public as u8);
}

fn decode_ext(d: &mut zyn_vm::read::Decoder) -> Option<ScheduleExt> {
    Some(ScheduleExt {
        payout: d.hash().ok()?,
        refund: d.hash().ok()?,
        stop: match d.u8().ok()? {
            0 => Stop::Payer,
            1 => Stop::Nobody,
            _ => return None,
        },
        public: match d.u8().ok()? {
            0 => false,
            1 => true,
            _ => return None,
        },
    })
}

pub fn encode_terms(e: &mut Encoder, t: &PayTerms) {
    e.bytes(&t.payer).bytes(&t.asset).fixed(t.amount);
    encode_every(e, t.every);
    e.u64(t.first_due);
    match t.periods {
        None => e.u8(0),
        Some(n) => e.u8(1).u32(n),
    };
    e.bytes(&t.reference).bytes(&t.nonce);
    encode_ext(e, &t.ext);
}

pub fn decode_terms(d: &mut zyn_vm::read::Decoder) -> Option<PayTerms> {
    Some(PayTerms {
        payer: d.account().ok()?,
        asset: d.hash().ok()?,
        amount: d.fixed().ok()?,
        every: decode_every(d)?,
        first_due: d.u64().ok()?,
        periods: match d.u8().ok()? {
            0 => None,
            1 => Some(d.u32().ok()?),
            _ => return None,
        },
        reference: d.hash().ok()?,
        nonce: d.hash().ok()?,
        ext: decode_ext(d)?,
    })
}

/// The id of a funding intake: binds every term, so a deposit made for one
/// set of terms cannot fund another.
pub fn intake_id(t: &PayTerms) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.pay.intake.v1");
    encode_terms(&mut e, t);
    e.leaf()
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's algorithm.
/// `None` where a step would overflow; every date that fits is unchanged.
pub(crate) fn civil_from_days(z: i64) -> Option<(i64, u32, u32)> {
    let z = z.checked_add(719_468)?;
    let era = if z >= 0 { z } else { z.checked_sub(146_096)? } / 146_097;
    let doe = z.checked_sub(era.checked_mul(146_097)?)? as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64).checked_add(era.checked_mul(400)?)?;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    Some((if m <= 2 { y.checked_add(1)? } else { y }, m, d))
}

/// (year, month, day) → days since 1970-01-01. `None` where a step would
/// overflow (audit, 27 Oct 2026: a huge month count panicked here). No year
/// cap: that could refuse terms an earlier op accepted.
pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> Option<i64> {
    let y = if m <= 2 { y.checked_sub(1)? } else { y };
    let era = if y >= 0 { y } else { y.checked_sub(399)? } / 400;
    let yoe = y.checked_sub(era.checked_mul(400)?)? as u64;
    let m = m as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?.checked_add(doe as i64)?.checked_sub(719_468)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// When period `k` (from 0) is due. `None` for a zero period or overflow.
pub fn due_at(first_due: u64, every: Every, k: u32) -> Option<u64> {
    match every {
        Every::Days(0) | Every::Months(0) => None,
        Every::Days(n) => first_due.checked_add((n as u64).checked_mul(k as u64)?.checked_mul(DAY)?),
        Every::Months(n) => {
            let (y, m, d) = civil_from_days((first_due / DAY) as i64)?;
            let months = (m as i64 - 1).checked_add((n as i64).checked_mul(k as i64)?)?;
            let ny = y.checked_add(months.div_euclid(12))?;
            let nm = (months.rem_euclid(12) + 1) as u32;
            let nd = d.min(days_in_month(ny, nm));
            let day = days_from_civil(ny, nm, nd)?;
            u64::try_from(day).ok()?.checked_mul(DAY)?.checked_add(first_due % DAY)
        }
    }
}

pub(crate) fn encode_every(e: &mut Encoder, every: Every) {
    match every {
        Every::Days(n) => e.u8(0).u32(n),
        Every::Months(n) => e.u8(1).u32(n),
    };
}

pub(crate) fn decode_every(d: &mut zyn_vm::read::Decoder) -> Option<Every> {
    match d.u8().ok()? {
        0 => Some(Every::Days(d.u32().ok()?)),
        1 => Some(Every::Months(d.u32().ok()?)),
        _ => None,
    }
}

impl Pay {
    /// Held for somebody: every schedule's pot. Payments already made are
    /// claims, counted by the market; records hold no value.
    pub fn holdings(&self, asset: &Address) -> Option<i128> {
        let mut t: i128 = 0;
        for s in self.schedules.values() {
            if &s.asset == asset {
                t = t.checked_add(s.pot.0)?;
            }
        }
        Some(t)
    }
}

/// Ids a pay op made, so no other intent reuses one as a claim source.
pub(crate) fn source_in_use(p: &Pay, source: &Hash) -> bool {
    p.schedules.contains_key(source) || p.payments.contains_key(source)
}

fn state_byte(s: ScheduleState) -> u8 {
    match s {
        ScheduleState::Active => 0,
        ScheduleState::Unfunded => 1,
        ScheduleState::Ended => 2,
        ScheduleState::Cancelled => 3,
    }
}

fn state_from(b: u8) -> Option<ScheduleState> {
    Some(match b {
        0 => ScheduleState::Active,
        1 => ScheduleState::Unfunded,
        2 => ScheduleState::Ended,
        3 => ScheduleState::Cancelled,
        _ => return None,
    })
}

fn schedule_bytes(e: &mut Encoder, id: &Hash, s: &Schedule) {
    e.bytes(id).bytes(&s.payer).bytes(&s.payee).bytes(&s.asset).fixed(s.amount);
    encode_every(e, s.every);
    e.u64(s.first_due).u32(s.index);
    match s.remaining {
        None => e.u8(0),
        Some(n) => e.u8(1).u32(n),
    };
    match &s.ext {
        // No extension: the bytes are what they were before it existed.
        None => e.fixed(s.pot).bytes(&s.reference).u8(state_byte(s.state)),
        Some(x) => {
            e.fixed(s.pot).bytes(&s.reference).u8(state_byte(s.state) | 0x80);
            encode_ext(e, x);
            e
        }
    };
}

fn payment_bytes(e: &mut Encoder, id: &Hash, p: &PaymentRecord) {
    e.bytes(id).bytes(&p.payer).bytes(&p.payee).bytes(&p.asset).fixed(p.amount).fixed(p.fee).fixed(p.refunded).u32(p.refunds).u64(p.at).bytes(&p.reference);
}

/// The pay section of the market leaf: the clock in the clear, schedules and
/// payments as Merkle roots of their leaves. Ids carry the payer's nonce, so
/// a leaf cannot be recomputed from a guess at who paid whom.
pub(crate) fn section(e: &mut Encoder, p: &Pay) {
    let leaf = |f: &dyn Fn(&mut Encoder)| {
        let mut x = Encoder::new();
        f(&mut x);
        x.leaf()
    };
    let s: Vec<Hash> = p
        .schedules
        .iter()
        .map(|(id, s)| {
            leaf(&|x| {
                x.bytes(b"objectvm.pay.schedule-leaf.v1");
                schedule_bytes(x, id, s)
            })
        })
        .collect();
    let r: Vec<Hash> = p
        .payments
        .iter()
        .map(|(id, r)| {
            leaf(&|x| {
                x.bytes(b"objectvm.pay.payment-leaf.v1");
                payment_bytes(x, id, r)
            })
        })
        .collect();
    e.bytes(b"objectvm.pay.v1")
        .u64(p.time)
        .u32(s.len() as u32)
        .bytes(&zyn_vm::commit::merkle_root(&s))
        .u32(r.len() as u32)
        .bytes(&zyn_vm::commit::merkle_root(&r));
}

pub(crate) fn encode(e: &mut Encoder, p: &Pay) {
    e.u64(p.time).u32(p.schedules.len() as u32);
    for (id, s) in &p.schedules {
        schedule_bytes(e, id, s);
    }
    e.u32(p.payments.len() as u32);
    for (id, r) in &p.payments {
        payment_bytes(e, id, r);
    }
}

pub(crate) fn decode(d: &mut zyn_vm::read::Decoder) -> Option<Pay> {
    let mut p = Pay { time: d.u64().ok()?, ..Pay::default() };
    for _ in 0..d.u32().ok()? {
        let id = d.hash().ok()?;
        let mut s = Schedule {
            payer: d.account().ok()?,
            payee: d.account().ok()?,
            asset: d.hash().ok()?,
            amount: d.fixed().ok()?,
            every: decode_every(d)?,
            first_due: d.u64().ok()?,
            index: d.u32().ok()?,
            remaining: match d.u8().ok()? {
                0 => None,
                1 => Some(d.u32().ok()?),
                _ => return None,
            },
            pot: d.fixed().ok()?,
            reference: d.hash().ok()?,
            state: ScheduleState::Active,
            ext: None,
        };
        let b = d.u8().ok()?;
        s.state = state_from(b & 0x7f)?;
        if b & 0x80 != 0 {
            s.ext = Some(decode_ext(d)?);
        }
        p.schedules.insert(id, s);
    }
    for _ in 0..d.u32().ok()? {
        let id = d.hash().ok()?;
        let r = PaymentRecord {
            payer: d.account().ok()?,
            payee: d.account().ok()?,
            asset: d.hash().ok()?,
            amount: d.fixed().ok()?,
            fee: d.fixed().ok()?,
            refunded: d.fixed().ok()?,
            refunds: d.u32().ok()?,
            at: d.u64().ok()?,
            reference: d.hash().ok()?,
        };
        p.payments.insert(id, r);
    }
    Some(p)
}

/// A scheduled period or a one-off payment must be at least the minimum.
fn check_amount(amount: Fixed) -> Result<(), &'static str> {
    if amount.0 <= 0 {
        return Err("an amount must be above nothing");
    }
    if amount.0 < MIN_PAY_AMOUNT.0 {
        return Err("an amount below the minimum");
    }
    Ok(())
}

/// Where a schedule resumes when it is funded again: the periods missed while
/// unfunded are skipped. They count against the term, so a fixed term keeps
/// its end date. An Active schedule resumes where it is.
fn resume_at(s: &Schedule, time: u64) -> (u32, Option<u32>) {
    let (mut index, mut remaining) = (s.index, s.remaining);
    if s.state == ScheduleState::Unfunded {
        while let Some(next) = index.checked_add(1) {
            if remaining.is_some_and(|r| r <= 1) || !due_at(s.first_due, s.every, next).is_some_and(|d| d <= time) {
                break;
            }
            index = next;
            remaining = remaining.map(|r| r - 1);
        }
    }
    (index, remaining)
}

impl ObjectVm {
    /// Whether terms may become a lock or vesting grant. The first due date is
    /// not checked against the clock: the money may arrive after the date.
    pub fn check_terms(&self, t: &PayTerms) -> Result<(), &'static str> {
        if t.amount.0 < MIN_EXIT_PAY.0 {
            return Err("a release below the minimum");
        }
        if t.amount.0 % ZATOSHI != 0 {
            return Err("a release must be whole zatoshi");
        }
        if matches!(t.every, Every::Days(0) | Every::Months(0)) {
            return Err("a schedule needs a period above nothing");
        }
        if t.ext.public && matches!(t.periods, None | Some(0)) {
            return Err("a lock or vesting grant needs a number of releases");
        }
        if t.ext.payout == [0; 32] || t.ext.refund == [0; 32] {
            return Err("a destination is missing");
        }
        if t.ext.stop == Stop::Payer && t.payer == [0; 32] {
            return Err("a stoppable grant needs a payer");
        }
        if self.market.is_derived(&t.asset) || self.market.items.contains_key(&t.asset) {
            return Err("only deposited coins can be scheduled to Zcash");
        }
        // The last release must have a date, or the grant could never finish.
        let last = t.periods.unwrap_or(1).saturating_sub(1);
        if due_at(t.first_due, t.every, last).is_none() {
            return Err("that schedule runs past the calendar");
        }
        Ok(())
    }

    /// Schedules and payments wait for the operator's first pay clock post:
    /// until then the clock reads 0, so a first due date cannot be checked
    /// against the present, a payment would be stamped at time 0, and the
    /// first post (which may jump any distance) could pay many periods of one
    /// schedule at once.
    fn pay_clock_started(&self) -> Result<(), &'static str> {
        if self.market.pay.time == 0 {
            return Err("the pay clock has not started");
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_pay_create(
        &mut self,
        payer: &AccountId,
        payee: &AccountId,
        asset: &Address,
        amount: Fixed,
        every: Every,
        first_due: u64,
        periods: Option<u32>,
        fund_periods: u32,
        reference: &Hash,
        nonce: &Hash,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Result<Receipt, &'static str> {
        if payer == payee {
            return Err("a schedule cannot pay its own payer");
        }
        if !self.viewing.contains_key(payee) {
            return Err("the payee has not registered where to be paid");
        }
        self.pay_clock_started()?;
        if self.market.items.contains_key(asset) {
            return Err("items cannot be paid by schedule");
        }
        check_amount(amount)?;
        if matches!(every, Every::Days(0) | Every::Months(0)) {
            return Err("a schedule needs a period above nothing");
        }
        if due_at(first_due, every, 1).is_none() {
            return Err("that schedule runs past the calendar");
        }
        if fund_periods == 0 {
            return Err("fund at least one period");
        }
        if periods == Some(0) || periods.is_some_and(|p| fund_periods > p) {
            return Err("fund no more periods than the schedule has");
        }
        if first_due < self.market.pay.time {
            return Err("the first payment is already past");
        }
        let id = schedule_id(payer, nonce);
        self.fresh_source(&id)?;
        let pot = amount.0.checked_mul(fund_periods as i128).ok_or("that schedule is too large")?;
        let f = self.plan_funding(payer, inputs, change, &[(*asset, Fixed(pot))])?;
        self.apply_funding(payer, inputs, f);
        self.market.pay.schedules.insert(
            id,
            Schedule {
                payer: *payer,
                payee: *payee,
                asset: *asset,
                amount,
                every,
                first_due,
                index: 0,
                remaining: periods,
                pot: Fixed(pot),
                reference: *reference,
                state: ScheduleState::Active,
                ext: None,
            },
        );
        Ok(Receipt::Paid { id })
    }

    pub(crate) fn apply_pay_top_up(
        &mut self,
        payer: &AccountId,
        schedule: &Hash,
        periods: u32,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Result<Receipt, &'static str> {
        let s = *self.market.pay.schedules.get(schedule).ok_or("no such schedule")?;
        if &s.payer != payer {
            return Err("not your schedule");
        }
        // Notes could fund it, and a stop would then pay them out of the vault
        // without the bridge fee; extended schedules grow only by deposit.
        if let Some(x) = s.ext {
            return Err(if x.public { "a lock or vesting grant cannot be topped up" } else { "top up a scheduled ZEC payment by paying its address" });
        }
        if matches!(s.state, ScheduleState::Ended | ScheduleState::Cancelled) {
            return Err("that schedule has ended");
        }
        if periods == 0 {
            return Err("fund at least one period");
        }
        // Worked out on copies.
        let (index, remaining) = resume_at(&s, self.market.pay.time);
        if remaining == Some(0) {
            return Err("nothing left to pay on that schedule");
        }
        let add = s.amount.0.checked_mul(periods as i128).ok_or("that schedule is too large")?;
        let pot = s.pot.0.checked_add(add).ok_or("that schedule is too large")?;
        if let Some(r) = remaining {
            if pot > s.amount.0.saturating_mul(r as i128) {
                return Err("fund no more periods than the schedule has");
            }
        }
        let f = self.plan_funding(payer, inputs, change, &[(s.asset, Fixed(add))])?;
        self.apply_funding(payer, inputs, f);
        let m = self.market.pay.schedules.get_mut(schedule).expect("checked above");
        m.pot = Fixed(pot);
        m.index = index;
        m.remaining = remaining;
        if m.state == ScheduleState::Unfunded {
            m.state = ScheduleState::Active;
        }
        Ok(Receipt::Paid { id: *schedule })
    }

    pub(crate) fn apply_pay_cancel(&mut self, payer: &AccountId, schedule: &Hash) -> Result<Receipt, &'static str> {
        let s = *self.market.pay.schedules.get(schedule).ok_or("no such schedule")?;
        if s.ext.is_some_and(|x| x.stop == Stop::Nobody) {
            return Err("this schedule cannot be stopped");
        }
        if &s.payer != payer {
            return Err("not your schedule");
        }
        if matches!(s.state, ScheduleState::Ended | ScheduleState::Cancelled) {
            return Err("that schedule has ended");
        }
        // A stop of a lock or vesting grant first pays every release already
        // due, as the clock would have: what has vested is the payee's, not
        // the payer's to take back. Worked out, and the fee headroom checked,
        // before the first write, as the clock does.
        let mut due: Vec<u64> = Vec::new();
        if s.ext.is_some() && s.state == ScheduleState::Active {
            let time = self.market.pay.time;
            let (mut k, mut left, mut pot) = (s.index, s.remaining, s.pot.0);
            while left != Some(0) && due.len() < MAX_DUE_PER_TICK && pot >= s.amount.0 {
                match due_at(s.first_due, s.every, k) {
                    Some(d) if d <= time => due.push(d),
                    _ => break,
                }
                k += 1;
                left = left.map(|r| r - 1);
                pot -= s.amount.0;
            }
            // More may be due than one op pays, and the rest of the pot would
            // then send due releases to the refund. The clock pays the
            // backlog first; the stop goes through after it.
            if due.len() >= MAX_DUE_PER_TICK {
                return Err("too many releases are due; try again after the next pay clock");
            }
            let fees = fee_of_exit(s.amount).0.checked_mul(due.len() as i128).ok_or("fee overflow")?;
            let held = self.market.pol.get(&s.asset).map_or(0, |p| p.0);
            held.checked_add(fees).ok_or("fee overflow")?;
        }
        // Nothing below may fail.
        for when in due {
            self.pay_one_period(schedule, when);
        }
        let s = self.market.pay.schedules[schedule];
        // The releases just paid were its last: it ended, nothing to return.
        if s.state == ScheduleState::Ended {
            return Ok(Receipt::Paid { id: *schedule });
        }
        match s.ext {
            Some(x) => self.pay_exit(s.asset, s.pot, x.refund),
            None => crate::market::Market::pay(&mut self.market, &cancel_source(schedule), 0, s.payer, s.asset, s.pot),
        }
        let m = self.market.pay.schedules.get_mut(schedule).expect("checked above");
        m.pot = Fixed::ZERO;
        m.state = ScheduleState::Cancelled;
        Ok(Receipt::Paid { id: *schedule })
    }

    /// Fund a lock or vesting grant from a vault deposit (operator only). The
    /// deposit is always credited; whatever the terms cannot take goes back to
    /// the refund destination as an exit, so a payment is never lost.
    pub(crate) fn apply_pay_fund(&mut self, terms: &PayTerms, gross: Fixed, external_ref: &Hash) -> Result<Receipt, &'static str> {
        if gross.0 <= 0 {
            return Err("a deposit must be above nothing");
        }
        if *external_ref == [0u8; 32] {
            return Err("a deposit names the transaction behind it");
        }
        if terms.ext.refund == [0u8; 32] {
            return Err("a refund destination is missing");
        }
        if self.deposits.contains(external_ref) {
            return Err("that deposit is already credited");
        }
        // Only a deposited coin has a vault behind it to pay a refund from.
        if self.market.is_derived(&terms.asset) || self.market.items.contains_key(&terms.asset) {
            return Err("only deposited coins can be scheduled to Zcash");
        }
        let held = self.issued.get(&terms.asset).map_or(0, |v| v.0);
        let credited = held.checked_add(gross.0).ok_or("supply overflow")?;
        let id = intake_id(terms);
        let existing = self.market.pay.schedules.get(&id).copied();
        // A schedule that ran dry resumes as PayTopUp resumes it, so the
        // periods missed meanwhile are not paid at the next tick (audit, 27
        // Oct 2026).
        let resumed = existing.map(|s| resume_at(&s, self.market.pay.time));
        // Worked out before the first write: how much the schedule takes.
        let take = if self.check_terms(terms).is_err() || self.pay_clock_started().is_err() {
            0
        } else {
            let whole = gross.0 / terms.amount.0;
            match existing {
                Some(s) if s.ext.is_some_and(|x| x.public) || matches!(s.state, ScheduleState::Ended | ScheduleState::Cancelled) => 0,
                Some(s) => {
                    // Phase 2's path: grow a schedule by whole periods, never
                    // past what it still has to pay.
                    let room = match resumed.and_then(|(_, r)| r) {
                        Some(r) => (s.amount.0.saturating_mul(r as i128).saturating_sub(s.pot.0) / s.amount.0).max(0),
                        None => whole,
                    };
                    whole.min(room)
                }
                None => match terms.periods {
                    Some(p) => whole.min(p as i128),
                    None => whole.min(u32::MAX as i128),
                },
            }
        };
        let add = terms.amount.0.checked_mul(take).ok_or("that schedule is too large")?;
        let pot = match existing {
            Some(s) if take > 0 => Some(s.pot.0.checked_add(add).ok_or("that schedule is too large")?),
            _ => None,
        };
        // Nothing below may fail.
        self.deposits.insert(*external_ref);
        self.issued.insert(terms.asset, Fixed(credited));
        if take > 0 {
            match existing {
                Some(_) => {
                    let m = self.market.pay.schedules.get_mut(&id).expect("checked above");
                    m.pot = Fixed(pot.expect("worked out with take"));
                    (m.index, m.remaining) = resumed.expect("worked out with existing");
                    if m.state == ScheduleState::Unfunded {
                        m.state = ScheduleState::Active;
                    }
                }
                None => {
                    self.market.pay.schedules.insert(
                        id,
                        Schedule {
                            payer: terms.payer,
                            payee: [0u8; 32],
                            asset: terms.asset,
                            amount: terms.amount,
                            every: terms.every,
                            first_due: terms.first_due,
                            index: 0,
                            // A public grant ends after the releases it was
                            // paid for: it can never be topped up.
                            remaining: if terms.ext.public { terms.periods.map(|_| take as u32) } else { terms.periods },
                            pot: Fixed(add),
                            reference: terms.reference,
                            state: ScheduleState::Active,
                            ext: Some(terms.ext),
                        },
                    );
                }
            }
        }
        self.pay_exit(terms.asset, Fixed(gross.0 - add), terms.ext.refund);
        Ok(Receipt::Paid { id })
    }

    /// The pay clock: pays every period due at or before `at`, oldest due
    /// first, at most `MAX_DUE_PER_TICK`; the rest at the next post.
    pub(crate) fn apply_pay_clock(&mut self, at: u64) -> Result<Receipt, &'static str> {
        let now = self.market.pay.time;
        if at < now {
            return Err("the pay clock cannot run backwards");
        }
        if now > 0 && at > now.saturating_add(MAX_PAY_CLOCK_STEP_SECS) {
            return Err("the pay clock moves at most an hour per post");
        }
        // Every (due, schedule) pair due by `at`, in due order. One schedule
        // may contribute more than one period: a top-up resumes at a period
        // already due, and the next may fall due within the hour this post
        // moves; a backlog held over by the cap can do the same. Never more
        // than a tick can pay.
        let mut due: Vec<(u64, Hash)> = Vec::new();
        for (id, s) in &self.market.pay.schedules {
            if s.state != ScheduleState::Active {
                continue;
            }
            let (mut k, mut left) = (s.index, s.remaining);
            let mut taken = 0;
            while left != Some(0) && taken < MAX_DUE_PER_TICK {
                match due_at(s.first_due, s.every, k) {
                    Some(d) if d <= at => due.push((d, *id)),
                    _ => break,
                }
                k += 1;
                taken += 1;
                left = left.map(|r| r - 1);
            }
        }
        due.sort();
        due.truncate(MAX_DUE_PER_TICK);
        // A refused op must leave state untouched, so every fee the tick could
        // take is checked against its pot before anything is written. Payouts
        // to one asset are summed; a period that ends up unfunded takes no
        // fee, so this only ever over-checks.
        let mut fees: std::collections::BTreeMap<Address, i128> = std::collections::BTreeMap::new();
        for (_, id) in &due {
            let s = &self.market.pay.schedules[id];
            let f = fees.entry(s.asset).or_insert(0);
            let fee = if s.ext.is_some() { fee_of_exit(s.amount) } else { fee_of(s.amount) };
            *f = f.checked_add(fee.0).ok_or("fee overflow")?;
        }
        for (asset, total) in &fees {
            let held = self.market.pol.get(asset).map_or(0, |p| p.0);
            held.checked_add(*total).ok_or("fee overflow")?;
        }
        self.market.pay.time = at;
        for (when, id) in due {
            self.pay_one_period(&id, when);
        }
        Ok(Receipt::Paid { id: [0u8; 32] })
    }

    /// Pays `amount` out of the vault to `destination`. Below
    /// `MIN_EXIT_REMAINDER` the settler's network fee would eat it, so it goes
    /// to the ZYN pot instead. Cannot fail: the value was already held by a
    /// schedule's pot, so supply can fall by it.
    pub(crate) fn pay_exit(&mut self, asset: Address, amount: Fixed, destination: Hash) {
        if amount.0 <= 0 {
            return;
        }
        // A fraction of a zatoshi cannot be paid on Zcash and would stall the
        // settler; it goes to the pot, and only whole zatoshi leave.
        let whole = Fixed(amount.0 - amount.0 % ZATOSHI);
        if whole.0 < MIN_EXIT_REMAINDER.0 {
            self.market.to_pol(asset, amount).expect("a remainder under a thousandth cannot overflow the pot");
            return;
        }
        if whole.0 != amount.0 {
            self.market.to_pol(asset, Fixed(amount.0 - whole.0)).expect("a fraction of a zatoshi cannot overflow the pot");
        }
        let amount = whole;
        // Supply must fall with it, as for a withdrawal.
        let supply = self.issued.get_mut(&asset).expect("a schedule's pot is issued supply");
        supply.0 = supply.0.checked_sub(amount.0).expect("the pot was part of issued supply");
        self.exits.push(crate::PendingExit { asset, amount, destination, since_epoch: self.epoch, paid_by: None });
    }

    /// Cannot fail: the caller has checked the fee headroom and the id comes
    /// from the schedule map.
    fn pay_one_period(&mut self, id: &Hash, when: u64) {
        let s = *self.market.pay.schedules.get(id).expect("ids come from the schedule map");
        // An earlier payout in this tick may have ended or emptied it.
        if s.state != ScheduleState::Active {
            return;
        }
        if s.pot.0 < s.amount.0 {
            self.market.pay.schedules.get_mut(id).expect("present").state = ScheduleState::Unfunded;
            return;
        }
        let payment = pay_payment_id(id, s.index);
        let fee = if s.ext.is_some() { fee_of_exit(s.amount) } else { fee_of(s.amount) };
        let net = Fixed(s.amount.0 - fee.0);
        self.market.to_pol(s.asset, fee).expect("fee headroom was checked");
        match s.ext {
            Some(x) => self.pay_exit(s.asset, net, x.payout),
            None => crate::market::Market::pay(&mut self.market, &payment, 0, s.payee, s.asset, net),
        }
        self.market.pay.payments.insert(
            payment,
            PaymentRecord { payer: s.payer, payee: s.payee, asset: s.asset, amount: s.amount, fee, refunded: Fixed::ZERO, refunds: 0, at: when, reference: s.reference },
        );
        let m = self.market.pay.schedules.get_mut(id).expect("present");
        m.pot = Fixed(m.pot.0 - m.amount.0);
        m.index += 1;
        if let Some(r) = m.remaining.as_mut() {
            *r -= 1;
            if *r == 0 {
                // Nothing more to pay; anything left in the pot goes back.
                let rest = m.pot;
                m.pot = Fixed::ZERO;
                m.state = ScheduleState::Ended;
                let (payer, asset, ext) = (m.payer, m.asset, m.ext);
                match ext {
                    Some(x) => self.pay_exit(asset, rest, x.refund),
                    None => crate::market::Market::pay(&mut self.market, &cancel_source(id), 0, payer, asset, rest),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_pay_once(
        &mut self,
        payer: &AccountId,
        payee: &AccountId,
        asset: &Address,
        amount: Fixed,
        reference: &Hash,
        nonce: &Hash,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Result<Receipt, &'static str> {
        if payer == payee {
            return Err("a payment cannot pay its own payer");
        }
        if !self.viewing.contains_key(payee) {
            return Err("the payee has not registered where to be paid");
        }
        self.pay_clock_started()?;
        if self.market.items.contains_key(asset) {
            return Err("items cannot be paid this way");
        }
        check_amount(amount)?;
        let id = pay_once_id(payer, nonce);
        self.fresh_source(&id)?;
        let f = self.plan_funding(payer, inputs, change, &[(*asset, amount)])?;
        let fee = fee_of(amount);
        let held = self.market.pol.get(asset).map_or(0, |p| p.0);
        held.checked_add(fee.0).ok_or("fee overflow")?;
        // Nothing below can fail.
        self.apply_funding(payer, inputs, f);
        self.market.to_pol(*asset, fee).expect("fee headroom was checked");
        crate::market::Market::pay(&mut self.market, &id, 0, *payee, *asset, Fixed(amount.0 - fee.0));
        let at = self.market.pay.time;
        self.market.pay.payments.insert(
            id,
            PaymentRecord { payer: *payer, payee: *payee, asset: *asset, amount, fee, refunded: Fixed::ZERO, refunds: 0, at, reference: *reference },
        );
        Ok(Receipt::Paid { id })
    }

    pub(crate) fn apply_pay_refund(
        &mut self,
        payee: &AccountId,
        payment: &Hash,
        amount: Fixed,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Result<Receipt, &'static str> {
        let r = *self.market.pay.payments.get(payment).ok_or("no such payment")?;
        if &r.payee != payee {
            return Err("only the payee refunds a payment");
        }
        if amount.0 <= 0 {
            return Err("an amount must be above nothing");
        }
        let after = r.refunded.0.checked_add(amount.0).ok_or("refund overflow")?;
        if after > r.amount.0 {
            return Err("more than is left to refund");
        }
        let f = self.plan_funding(payee, inputs, change, &[(r.asset, amount)])?;
        self.apply_funding(payee, inputs, f);
        crate::market::Market::pay(&mut self.market, &refund_source(payment, r.refunds), 0, r.payer, r.asset, amount);
        let m = self.market.pay.payments.get_mut(payment).expect("checked above");
        m.refunded = Fixed(after);
        m.refunds += 1;
        Ok(Receipt::Paid { id: *payment })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-01-31 12:00:00 UTC
    const JAN31: u64 = 1_769_860_800;

    fn ymd(secs: u64) -> (i64, u32, u32) {
        let days = (secs / 86_400) as i64;
        civil_from_days(days).unwrap()
    }

    #[test]
    fn month_schedule_clamps_without_drift() {
        let every = Every::Months(1);
        assert_eq!(ymd(due_at(JAN31, every, 0).unwrap()), (2026, 1, 31));
        assert_eq!(ymd(due_at(JAN31, every, 1).unwrap()), (2026, 2, 28));
        assert_eq!(ymd(due_at(JAN31, every, 2).unwrap()), (2026, 3, 31));
        assert_eq!(ymd(due_at(JAN31, every, 3).unwrap()), (2026, 4, 30));
        // 2028 is a leap year.
        assert_eq!(ymd(due_at(JAN31, every, 25).unwrap()), (2028, 2, 29));
        // Time of day is kept.
        assert_eq!(due_at(JAN31, every, 1).unwrap() % 86_400, JAN31 % 86_400);
    }

    #[test]
    fn day_schedule_steps_exactly() {
        assert_eq!(due_at(JAN31, Every::Days(7), 3), Some(JAN31 + 3 * 7 * 86_400));
    }

    #[test]
    fn zero_period_has_no_due_dates() {
        assert_eq!(due_at(JAN31, Every::Days(0), 1), None);
        assert_eq!(due_at(JAN31, Every::Months(0), 1), None);
    }

    #[test]
    fn fee_is_half_a_percent_rounded_down() {
        assert_eq!(fee_of(Fixed(10_000)), Fixed(50));
        assert_eq!(fee_of(Fixed(199)), Fixed(0));
        assert_eq!(fee_of(Fixed(0)), Fixed(0));
    }

    const ID: Hash = [9; 32];

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn plain() -> Schedule {
        Schedule {
            payer: [1; 32],
            payee: [2; 32],
            asset: [3; 32],
            amount: Fixed(10_000_000_000_000_000),
            every: Every::Months(1),
            first_due: JAN31,
            index: 2,
            remaining: Some(10),
            pot: Fixed(20_000_000_000_000_000),
            reference: [4; 32],
            state: ScheduleState::Active,
            ext: None,
        }
    }

    fn schedule_leaf(id: &Hash, s: &Schedule) -> Hash {
        let mut x = Encoder::new();
        x.bytes(b"objectvm.pay.schedule-leaf.v1");
        schedule_bytes(&mut x, id, s);
        x.leaf()
    }

    // The leaf of plain() under the schedule encoding before the extension existed.
    const PLAIN_LEAF_HEX: &str = "9bddfd7e4a1fb7d89c9458ba6e20de71a2c00b64764f01dd5ba650bfa448245b";

    const ZAT: i128 = 10_000_000_000;

    fn ext() -> ScheduleExt {
        ScheduleExt { payout: [5; 32], refund: [6; 32], stop: Stop::Payer, public: true }
    }

    fn terms() -> PayTerms {
        PayTerms {
            payer: [1; 32],
            asset: [3; 32],
            amount: MIN_EXIT_PAY,
            every: Every::Days(30),
            first_due: JAN31,
            periods: Some(12),
            reference: [4; 32],
            nonce: [7; 32],
            ext: ext(),
        }
    }

    fn vm() -> ObjectVm {
        use zyn_vm::spec::MicrochainVm;
        ObjectVm::genesis(212, crate::Limits { max_io: 16 })
    }

    #[test]
    fn a_schedule_without_ext_encodes_as_before() {
        assert_eq!(hex(&schedule_leaf(&ID, &plain())), PLAIN_LEAF_HEX);
    }

    #[test]
    fn ext_round_trips_through_encode_decode() {
        let mut p = Pay { time: 5, ..Pay::default() };
        p.schedules.insert(ID, plain());
        p.schedules.insert([8; 32], Schedule { ext: Some(ext()), ..plain() });
        p.schedules.insert([10; 32], Schedule { ext: Some(ScheduleExt { stop: Stop::Nobody, public: false, ..ext() }), ..plain() });
        let mut e = Encoder::new();
        encode(&mut e, &p);
        let mut d = zyn_vm::read::Decoder::new(e.finish());
        assert_eq!(decode(&mut d), Some(p.clone()));
        // The extension changes the leaf.
        assert_ne!(schedule_leaf(&ID, &p.schedules[&ID]), schedule_leaf(&ID, &p.schedules[&[8; 32]]));
    }

    #[test]
    fn terms_round_trip() {
        for t in [terms(), PayTerms { periods: None, ..terms() }] {
            let mut e = Encoder::new();
            encode_terms(&mut e, &t);
            let mut d = zyn_vm::read::Decoder::new(e.finish());
            assert_eq!(decode_terms(&mut d), Some(t));
        }
    }

    #[test]
    fn intake_id_binds_every_term() {
        let t = terms();
        let base = intake_id(&t);
        assert_eq!(base, intake_id(&terms()));
        let changed = [
            PayTerms { payer: [9; 32], ..terms() },
            PayTerms { asset: [9; 32], ..terms() },
            PayTerms { amount: Fixed(MIN_EXIT_PAY.0 + ZAT), ..terms() },
            PayTerms { every: Every::Days(31), ..terms() },
            PayTerms { every: Every::Months(30), ..terms() },
            PayTerms { first_due: JAN31 + 1, ..terms() },
            PayTerms { periods: Some(13), ..terms() },
            PayTerms { periods: None, ..terms() },
            PayTerms { reference: [9; 32], ..terms() },
            PayTerms { nonce: [9; 32], ..terms() },
            PayTerms { ext: ScheduleExt { payout: [9; 32], ..ext() }, ..terms() },
            PayTerms { ext: ScheduleExt { refund: [9; 32], ..ext() }, ..terms() },
            PayTerms { ext: ScheduleExt { stop: Stop::Nobody, ..ext() }, ..terms() },
            PayTerms { ext: ScheduleExt { public: false, ..ext() }, ..terms() },
        ];
        for (i, c) in changed.iter().enumerate() {
            assert_ne!(intake_id(c), base, "case {i}");
        }
    }

    // intake_id(&terms()) as the first intake addresses were cut. The id names
    // a deposit address, so it must never change.
    const INTAKE_ID_HEX: &str = "018ea445ea04224792e13f7f58198207b2e3145e52daa2c9b14dd85d5fe7e2db";

    #[test]
    fn intake_id_is_pinned() {
        assert_eq!(hex(&intake_id(&terms())), INTAKE_ID_HEX);
    }

    #[test]
    fn fee_of_exit_is_whole_zatoshi() {
        assert_eq!(fee_of_exit(Fixed(10_000_000_000_000_000)).0, 50_000_000_000_000);
        assert_eq!(fee_of_exit(Fixed(10_000_000_000_000_000 + 30_000_000_000)).0 % ZAT, 0);
    }

    #[test]
    fn check_terms_accepts_good_terms() {
        assert_eq!(vm().check_terms(&terms()), Ok(()));
    }

    #[test]
    fn check_terms_refuses() {
        let v = vm();
        let cases: Vec<(PayTerms, &str)> = vec![
            (PayTerms { amount: Fixed(MIN_EXIT_PAY.0 - ZAT), ..terms() }, "a release below the minimum"),
            (PayTerms { amount: Fixed(MIN_EXIT_PAY.0 + 1), ..terms() }, "a release must be whole zatoshi"),
            (PayTerms { every: Every::Days(0), ..terms() }, "a schedule needs a period above nothing"),
            (PayTerms { every: Every::Months(0), ..terms() }, "a schedule needs a period above nothing"),
            (PayTerms { periods: None, ..terms() }, "a lock or vesting grant needs a number of releases"),
            (PayTerms { periods: Some(0), ..terms() }, "a lock or vesting grant needs a number of releases"),
            (PayTerms { ext: ScheduleExt { payout: [0; 32], ..ext() }, ..terms() }, "a destination is missing"),
            (PayTerms { ext: ScheduleExt { refund: [0; 32], ..ext() }, ..terms() }, "a destination is missing"),
            (PayTerms { payer: [0; 32], ..terms() }, "a stoppable grant needs a payer"),
        ];
        for (t, msg) in cases {
            assert_eq!(v.check_terms(&t), Err(msg), "{t:?}");
        }
        // Without public, an open-ended schedule is allowed; Nobody needs no payer.
        let private = PayTerms { periods: None, ext: ScheduleExt { public: false, ..ext() }, ..terms() };
        assert_eq!(v.check_terms(&private), Ok(()));
        let nobody = PayTerms { payer: [0; 32], ext: ScheduleExt { stop: Stop::Nobody, ..ext() }, ..terms() };
        assert_eq!(v.check_terms(&nobody), Ok(()));
        // Items (and every other derived asset) are not deposited coins.
        let mut v = vm();
        v.market.items.insert([3; 32], crate::market::ItemInfo { collection: [1; 32], serial: 1 });
        assert_eq!(v.check_terms(&terms()), Err("only deposited coins can be scheduled to Zcash"));
        // A pool's share token is derived, though no item has its address.
        let (v, lp) = vm_with_lp();
        assert_eq!(v.check_terms(&PayTerms { asset: lp, ..terms() }), Err("only deposited coins can be scheduled to Zcash"));
    }

    /// A vm with one pool, and that pool's share token.
    fn vm_with_lp() -> (ObjectVm, Address) {
        let mut v = vm();
        let pool = [0x50; 32];
        v.market.pools.insert(
            pool,
            crate::market::Pool { a: [1; 32], b: [2; 32], reserve_a: Fixed(1), reserve_b: Fixed(1), shares: Fixed(1), locked: Fixed(0), fee_bps: 30 },
        );
        let lp = crate::market::lp_asset(&pool);
        assert!(v.market.is_derived(&lp) && !v.market.items.contains_key(&lp));
        (v, lp)
    }

    /// A deposit of anything but a deposited coin is refused before any
    /// write: it used to be credited as supply and then sent back.
    #[test]
    fn pay_fund_refuses_a_derived_asset_and_writes_nothing() {
        for item in [false, true] {
            let (mut v, lp) = vm_with_lp();
            v.market.pay.time = JAN31;
            let asset = if item {
                v.market.items.insert([3; 32], crate::market::ItemInfo { collection: [1; 32], serial: 1 });
                [3; 32]
            } else {
                lp
            };
            let t = PayTerms { asset, ..terms() };
            let before = (v.deposits.clone(), v.issued.clone(), v.exits.clone(), v.market.pay.clone(), v.market.pol.clone());
            assert_eq!(v.apply_pay_fund(&t, Fixed(MIN_EXIT_PAY.0 * 12), &[7; 32]), Err("only deposited coins can be scheduled to Zcash"));
            assert_eq!((v.deposits.clone(), v.issued.clone(), v.exits.clone(), v.market.pay.clone(), v.market.pol.clone()), before);
        }
    }

    #[test]
    fn check_terms_refuses_a_schedule_that_runs_past_the_calendar() {
        let v = vm();
        let far = PayTerms { first_due: u64::MAX - 1_000, every: Every::Days(30), periods: Some(2), ..terms() };
        assert_eq!(v.check_terms(&far), Err("that schedule runs past the calendar"));
        let months = PayTerms { first_due: u64::MAX - 1_000, every: Every::Months(1), periods: Some(2), ..terms() };
        assert_eq!(v.check_terms(&months), Err("that schedule runs past the calendar"));
        // One release is just the first due date.
        let one = PayTerms { first_due: 1_793_491_200, periods: Some(1), ..terms() };
        assert_eq!(v.check_terms(&one), Ok(()));
    }

    // Audit, 27 Oct 2026: a huge month count used to overflow the calendar
    // maths and panic, in release too (overflow-checks are on).
    #[test]
    fn a_huge_month_count_has_no_due_date() {
        assert_eq!(due_at(JAN31, Every::Months(u32::MAX), 80_000_000), None);
        let v = vm();
        let t = PayTerms { every: Every::Months(u32::MAX), periods: Some(80_000_001), ..terms() };
        assert_eq!(v.check_terms(&t), Err("that schedule runs past the calendar"));
    }

    #[test]
    fn the_calendar_never_panics_at_the_extremes() {
        let ns = [1, 2, 11, 12, 13, 1_000, 65_535, 1 << 20, u32::MAX / 12, u32::MAX / 2, u32::MAX - 1, u32::MAX];
        let ks = [0, 1, 2, 1_000, 80_000_000, 80_000_001, 1 << 30, u32::MAX - 1, u32::MAX];
        let firsts = [0, 1, DAY - 1, JAN31, i64::MAX as u64, u64::MAX / 2, u64::MAX - DAY, u64::MAX - 1, u64::MAX];
        let v = vm();
        for &n in &ns {
            for &k in &ks {
                for &first_due in &firsts {
                    for every in [Every::Months(n), Every::Days(n)] {
                        let _ = due_at(first_due, every, k);
                        let t = PayTerms { every, first_due, periods: Some(k.saturating_add(1)), ..terms() };
                        let _ = v.check_terms(&t);
                    }
                }
            }
        }
        for z in [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 719_468, i64::MAX] {
            let _ = civil_from_days(z);
        }
        for y in [i64::MIN, i64::MIN + 1, -1, 0, 1, i64::MAX - 1, i64::MAX] {
            for m in [1, 2, 3, 12] {
                let _ = days_from_civil(y, m, 28);
            }
        }
    }

    #[test]
    fn ids_are_distinct_per_domain() {
        let a = [1u8; 32];
        let n = [2u8; 32];
        assert_ne!(schedule_id(&a, &n), pay_once_id(&a, &n));
        assert_ne!(pay_payment_id(&schedule_id(&a, &n), 0), pay_payment_id(&schedule_id(&a, &n), 1));
    }

    #[test]
    fn a_fraction_of_a_zatoshi_goes_to_the_pot() {
        let mut vm = vm();
        let asset = [3; 32];
        vm.issued.insert(asset, Fixed(9_000_000_000_000_000));
        let whole = 2_000_000_000_000_000;
        vm.pay_exit(asset, Fixed(whole + 7), [6; 32]);
        assert_eq!(vm.exits.len(), 1);
        assert_eq!(vm.exits[0].amount, Fixed(whole));
        assert_eq!(vm.market.pol.get(&asset), Some(&Fixed(7)));
        assert_eq!(vm.issued[&asset], Fixed(9_000_000_000_000_000 - whole));
        // Whole part under the minimum: all of it goes to the pot.
        vm.pay_exit(asset, Fixed(MIN_EXIT_REMAINDER.0 - ZATOSHI + 3), [6; 32]);
        assert_eq!(vm.exits.len(), 1);
        assert_eq!(vm.market.pol.get(&asset), Some(&Fixed(7 + MIN_EXIT_REMAINDER.0 - ZATOSHI + 3)));
    }

    #[test]
    fn a_dust_remainder_goes_to_the_pot() {
        let mut vm = vm();
        let asset = [3; 32];
        vm.issued.insert(asset, Fixed(9_000_000_000_000_000));
        let dust = Fixed(MIN_EXIT_REMAINDER.0 - 1_000_000_000_000_000 / 10);
        vm.pay_exit(asset, dust, [6; 32]);
        assert!(vm.exits.is_empty());
        assert_eq!(vm.market.pol.get(&asset), Some(&dust));
        // Supply is untouched: the value stays on the ledger, in the pot.
        assert_eq!(vm.issued[&asset], Fixed(9_000_000_000_000_000));
        vm.pay_exit(asset, MIN_EXIT_REMAINDER, [6; 32]);
        assert_eq!(vm.exits.len(), 1);
        assert_eq!(vm.issued[&asset], Fixed(8_000_000_000_000_000));
    }
}
