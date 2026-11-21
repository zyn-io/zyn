//! Which exits on an object ledger can be paid, and to where.
//!
//! An object exit names a **commitment**, not an address: `H(address ‖ salt)`.
//! The chain never carries where anyone's money went, so the operator cannot
//! pay an exit until its holder reveals the preimage out of band. That is the
//! privacy property and it is also the reason this file exists — matching a
//! reveal to an exit is a check, and a check that lives inside a settler loop
//! is a check nothing tests.
//!
//! So the decision is separated from the payment: this module says what may be
//! paid and what is blocked, and the settler does the Zcash work. The AMM's
//! `ZcashSettler` answers the same question against `SwapState`, where an exit
//! belongs to an account and is paid to that account's bound address. Neither
//! half of that is true here, which is why this is a different module rather
//! than a generic parameter on that one.

use std::collections::{BTreeMap, BTreeSet};

use objectvm::ObjectVm;
use zyn_custody::payout::Destination;
use zyn_vm::commit::Hash;
use zyn_vm::Fixed;

/// Zatoshi, in `Fixed`'s units.
const ZAT: i128 = 10_000_000_000;

/// A holder saying where their exit should be paid.
///
/// Proof, not instruction: it is accepted only when it reproduces the
/// commitment the chain already committed to. A reveal naming an address the
/// exit never named is not a redirection, it is a stranger.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Reveal {
    pub address: Destination,
    pub salt: [u8; 32],
}

/// One exit that can be paid now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Payable {
    /// Index into the ledger's append-only `exits`, which is what
    /// `Op::SettleExit` names and what makes settlement checkable.
    pub index: u32,
    pub zatoshi: u64,
    pub to: Destination,
}

/// An exit that cannot be paid yet, and why.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Blocked {
    /// Nobody has said where to pay it. Normal, and not an error: the holder
    /// reveals when they are ready, and nothing expires.
    AwaitingReveal { index: u32 },
    /// The amount is not a whole number of zatoshi. Zcash cannot pay a
    /// fraction of one, and rounding somebody's exit is not this code's
    /// decision to make.
    NotWholeZatoshi { index: u32 },
    /// The amount is zero or negative. A chain that produced this is wrong,
    /// and paying it would move value the wrong way.
    NotPositive { index: u32 },
}

/// Split the ledger's unpaid exits into what can be paid and what cannot.
///
/// `reveals` is matched by recomputing the commitment, so the map is keyed by
/// what the chain committed to rather than by anything the revealer chose.
pub fn payable(
    vm: &ObjectVm,
    asset: &Hash,
    reveals: &[Reveal],
) -> (Vec<Payable>, Vec<Blocked>) {
    payable_from(&vm.exits, asset, reveals)
}

/// [`payable`] over the ledger's exits alone, so a caller can copy them out
/// under the node lock and decide — and pay — after letting go of it (A162).
pub fn payable_from(
    exits: &[objectvm::PendingExit],
    asset: &Hash,
    reveals: &[Reveal],
) -> (Vec<Payable>, Vec<Blocked>) {
    // Keyed by the commitment the reveal *reproduces*, not by anything it
    // claims. A reveal that matches no exit simply never matches.
    let by_commitment: BTreeMap<Hash, Destination> = reveals
        .iter()
        .map(|r| {
            (
                crate::settle::zcash_commitment(&r.address, &r.salt),
                r.address,
            )
        })
        .collect();

    let mut ready = Vec::new();
    let mut blocked = Vec::new();
    for (i, exit) in exits.iter().enumerate() {
        if exit.paid_by.is_some() || exit.asset != *asset {
            continue;
        }
        let index = i as u32;
        if exit.amount.0 <= 0 {
            blocked.push(Blocked::NotPositive { index });
            continue;
        }
        if exit.amount.0 % ZAT != 0 {
            blocked.push(Blocked::NotWholeZatoshi { index });
            continue;
        }
        match by_commitment.get(&exit.destination) {
            None => blocked.push(Blocked::AwaitingReveal { index }),
            Some(to) => ready.push(Payable {
                index,
                zatoshi: (exit.amount.0 / ZAT) as u64,
                to: *to,
            }),
        }
    }
    (ready, blocked)
}

/// What the ledger still owes, in zatoshi, whether or not it can be paid.
///
/// The figure that decides whether the vault can cover its exits at all. It
/// counts blocked exits too: an exit nobody has revealed is still a debt, and
/// a vault sized only for the revealed ones is a vault that runs out.
pub fn owed(vm: &ObjectVm, asset: &Hash) -> u64 {
    vm.exits
        .iter()
        .filter(|e| e.paid_by.is_none() && e.asset == *asset && e.amount.0 > 0)
        .map(|e| (e.amount.0 / ZAT) as u64)
        .sum()
}

/// Whether `to` is one of the vault's own addresses: an exit there can never
/// be paid (its payment is change), so its reveal is refused at the door and
/// it is never offered to a payment (review H1).
pub fn pays_the_vault(fvk: &orchard::keys::FullViewingKey, to: &Destination) -> bool {
    matches!(to, Destination::Shielded(a) if fvk.scope_for_address(a).is_some())
}

/// An exit set aside after the custodians refused it: not offered again until
/// `until`, so one bad exit never holds up an anchor or the exits beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parked {
    pub until: u64,
    pub reason: String,
    /// The next wait, doubling to a day.
    pub backoff: u64,
}

/// Exits the custodians refused, and those to try alone (review H1).
#[derive(Clone, Debug, Default)]
pub struct Parking {
    pub parked: BTreeMap<u32, Parked>,
    /// Exits refused together with others, the culprit unknown: each is
    /// tried alone, never as a rider, until it goes through or is parked.
    pub suspects: std::collections::BTreeSet<u32>,
}

impl Parking {
    /// The custodians refused a payment of the exits `offered` (index and
    /// destination; riding an anchor, or alone), saying `reason`.
    ///
    /// What a custodian says is one custodian's claim, so it only ever buys a
    /// time-limited backoff of the exit its structured tag names
    /// (`spend_policy::refusal_tags`), with an alert. An exit is set aside
    /// for good only when this node checks the claim itself: the one case is
    /// an exit to the vault's own address, which `offerable` also excludes.
    /// With no tag, a single exit backs off and several become suspects,
    /// each then tried alone.
    pub fn refused(&mut self, fvk: &orchard::keys::FullViewingKey, offered: &[(u32, Destination)], reason: &str, now: u64) {
        let indices: Vec<u32> = offered.iter().map(|(i, _)| *i).collect();
        let tagged: Vec<(zyn_custody::spend_policy::RefusalCode, u32)> =
            zyn_custody::spend_policy::refusal_tags(reason).into_iter().filter(|(_, i)| indices.contains(i)).collect();
        let park: Vec<(u32, bool)> = if !tagged.is_empty() {
            tagged
                .iter()
                .map(|(code, i)| {
                    let checked = *code == zyn_custody::spend_policy::RefusalCode::ExitToVault
                        && offered.iter().any(|(j, to)| j == i && pays_the_vault(fvk, to));
                    (*i, checked)
                })
                .collect()
        } else if indices.len() == 1 {
            vec![(indices[0], false)]
        } else {
            for i in &indices {
                self.suspects.insert(*i);
            }
            eprintln!("zyn-object-node: a payment of exits {indices:?} was refused ({reason}); each is tried alone");
            Vec::new()
        };
        for (i, forever) in park {
            self.suspects.remove(&i);
            let backoff = self.parked.get(&i).map(|p| (p.backoff * 2).min(PARK_MAX_SECS)).unwrap_or(PARK_SECS);
            let until = if forever { u64::MAX } else { now.saturating_add(backoff) };
            let why = format!(
                "exit {i} is set aside {}: {reason}",
                if forever { "for good (it pays the vault's own address, checked here)".to_string() } else { format!("for {backoff} s") }
            );
            eprintln!("zyn-object-node: {why}");
            crate::alert::raise("zcash exits", &why);
            self.parked.insert(i, Parked { until, reason: reason.to_string(), backoff });
        }
    }

    /// Whether exit `i` is held back now (as a rider, suspects are too).
    pub fn held(&self, i: u32, now: u64, riding: bool) -> bool {
        self.parked.get(&i).is_some_and(|p| p.until > now) || (riding && self.suspects.contains(&i))
    }

    /// A payment of `i` went through: forget its refusals.
    pub fn cleared(&mut self, i: u32) {
        self.suspects.remove(&i);
        self.parked.remove(&i);
    }
}

/// The first wait for a refused exit.
pub const PARK_SECS: u64 = 600;
/// The longest.
pub const PARK_MAX_SECS: u64 = 86_400;

/// The intent that records a payment on the ledger.
pub fn settled(index: u32, txid: Hash) -> objectvm::Op {
    objectvm::Op::SettleExit {
        program: zyn_vm::program::settle_exit(),
        index,
        txid,
    }
}

/// The most exits one Zcash payment carries, alone or riding an anchor. The
/// queue was unbounded: enough revealed exits made a transaction too large
/// to send, and a fee no exit could pay, and every exit waited (BR-3).
pub const MAX_EXITS_PER_PAYMENT: usize = 8;

/// The exits one payment takes: the oldest payable ones, at most
/// [`MAX_EXITS_PER_PAYMENT`], whose amounts together stay within `cap` —
/// the custodians' per-transaction cap (CU-1), so a payment never needs an
/// approval just for carrying many exits. An exit's fee share comes out of
/// its amount, so what leaves the vault is the sum of the amounts taken.
/// An exit larger than the cap is passed over while others fit; alone, it
/// goes by itself, and the custodians refuse it until it is approved.
pub fn next_batch(exits: &[objectvm::PendingExit], asset: &Hash, reveals: &[Reveal], cap: u64) -> Vec<Payable> {
    pick(&payable_from(exits, asset, reveals).0, &BTreeSet::new(), MAX_EXITS_PER_PAYMENT, cap)
}

/// [`next_batch`] over a list already found payable: the oldest at most
/// `most` (and never more than [`MAX_EXITS_PER_PAYMENT`]) within `cap`,
/// passing over `skip` and any exit no larger than [`ZIP317_MARGINAL_FEE`],
/// which can never carry its share of a fee. Passing over them is what keeps
/// exits too small to pay from holding the oldest places in every payment,
/// and the exits behind them from ever being paid.
pub fn pick(ready: &[Payable], skip: &BTreeSet<u32>, most: usize, cap: u64) -> Vec<Payable> {
    let most = most.min(MAX_EXITS_PER_PAYMENT);
    let ready: Vec<Payable> = ready.iter().filter(|r| r.zatoshi > ZIP317_MARGINAL_FEE && !skip.contains(&r.index)).copied().collect();
    let mut batch = Vec::new();
    let mut total: u64 = 0;
    for r in &ready {
        if batch.len() >= most {
            break;
        }
        if let Some(t) = total.checked_add(r.zatoshi).filter(|t| *t <= cap) {
            total = t;
            batch.push(*r);
        }
    }
    if batch.is_empty() && most > 0 {
        if let Some(first) = ready.into_iter().next() {
            eprintln!(
                "zyn-object-node: exit {} ({} zat) is above the custodians' per-transaction cap of {} zat ({}); it is sent alone and waits for an approval",
                first.index,
                first.zatoshi,
                cap,
                zyn_custody::spend_policy::ENV_MAX_TX
            );
            batch.push(first);
        }
    }
    batch
}

/// Split `fee` over the payments it pays for: `fee / n` each, the remainder
/// on the first — no exit pays for the others (VM-2). `Ok` is what each
/// payment sends after its share; `Err` lists the payments (by position)
/// that cannot cover their share, to be left out and the rest priced again.
pub fn share_fee(amounts: &[u64], fee: u64) -> Result<Vec<u64>, Vec<usize>> {
    let n = amounts.len() as u64;
    if n == 0 {
        return Ok(Vec::new());
    }
    let each = fee / n;
    let first = each + fee % n;
    let mut bad = Vec::new();
    let mut net = Vec::with_capacity(amounts.len());
    for (i, a) in amounts.iter().enumerate() {
        let share = if i == 0 { first } else { each };
        match a.checked_sub(share).filter(|v| *v > 0) {
            Some(v) => net.push(v),
            None => bad.push(i),
        }
    }
    if bad.is_empty() {
        Ok(net)
    } else {
        Err(bad)
    }
}

/// `Fixed` for a whole number of zatoshi.
pub fn from_zatoshi(z: u64) -> Fixed {
    Fixed(z as i128 * ZAT)
}

/// The exits offered to an anchor: [`pick`]ed, without those that cannot
/// cover their share of even the least such a transaction can cost — the
/// anchor's own output and the change, plus one output a rider — with the
/// places they leave filled from behind. Offered anyway, they would be
/// dropped by the anchor's build, the anchor would go alone, and while it
/// confirms no exit is paid: the same oldest exits, every anchor, and
/// nothing behind them ever paid (cold review, 21 Nov 2026).
pub fn rider_batch(ready: &[Payable], cap: u64) -> Vec<Payable> {
    let mut skip = BTreeSet::new();
    loop {
        let batch = pick(ready, &skip, MAX_EXITS_PER_PAYMENT, cap);
        if batch.is_empty() {
            return batch;
        }
        let transparent = batch.iter().filter(|r| matches!(r.to, Destination::Transparent(_))).count();
        let shielded = batch.len() - transparent;
        let least = zyn_custody::payout::zip317_fee(shielded + 2, transparent);
        // The most any one of them carries ([`share_fee`]: the remainder on the first).
        let share = least / batch.len() as u64 + least % batch.len() as u64;
        let short: Vec<u32> = batch.iter().filter(|r| r.zatoshi <= share).map(|r| r.index).collect();
        if short.is_empty() {
            return batch;
        }
        skip.extend(short);
    }
}

/// ZIP-317's marginal fee per action. Every exit a payment carries adds an
/// output to it, and the payment pays at least this per output, so no
/// exit's share is ever below it: an exit no larger can never be paid, and
/// waits without costing a build.
pub const ZIP317_MARGINAL_FEE: u64 = 5_000;

/// The most transaction builds (fee probes and final builds) one pass of
/// the exit settler makes in each pool, so a crowd of exits that cannot be
/// paid never keeps the settler's thread building, and one pool's crowd
/// never keeps the other from being tried.
pub const MAX_BUILDS_PER_PASS: usize = 16;

/// How many times a payment is priced again when its final build comes out
/// at a fee other than the one its shares were taken from.
pub const FEE_ROUNDS: usize = 3;

/// What pricing one pool's payment came to ([`price_payment`]).
#[derive(Debug)]
pub enum Priced<B> {
    /// Built at exactly the fee its shares were taken from: `net` is what
    /// each exit of `batch` receives. Exactly, not at most — the custodians
    /// take each share from the transaction's own fee
    /// (`exit_evidence::net_of_fee`) and refuse a payment whose outputs
    /// differ, and without them the vault would pay out other than what the
    /// ledger burned.
    ///
    /// `refused`: exits the builder would not take alone, while this
    /// payment built — so the refusal was theirs, and they go to the
    /// parking. A refusal with nothing built beside it may be the pool's
    /// (a note store briefly out of step) and parks no one.
    Ready { built: B, batch: Vec<Payable>, net: Vec<u64>, refused: Vec<(Payable, String)> },
    /// Nothing from this pool now: its notes cannot cover even the oldest
    /// exit, every exit was too small for its share (`left_out`, this pass
    /// only), the fee would not settle down to a single exit
    /// (`unsettled`), or the builder refused every exit it was offered alone
    /// (`builder`, its first reason).
    Nothing { left_out: Vec<u32>, unsettled: bool, builder: Option<String> },
    /// The pass's build budget ran out first. `refused`: as in `Ready`,
    /// not yet shown to be the exits' own doing.
    BudgetSpent { refused: Vec<(Payable, String)> },
}

/// Why one build did not come back.
enum Failed {
    Spent,
    Notes,
    Builder(String),
}

/// Choose, share and build one pool's payment from `queue` (payable exits,
/// oldest first).
///
/// The batch is [`pick`]ed, built once at full amounts to learn the fee,
/// shared ([`share_fee`]) and built again at the shared amounts. That build
/// can come out at another fee — fewer notes spent, a change output gained
/// or lost — and is then shared again at the fee it came to, up to
/// [`FEE_ROUNDS`] times, and then a smaller batch is tried. An exit that
/// cannot cover its share is left out for the pass and the batch is filled
/// again from behind it. When the notes cannot cover the batch, or the
/// builder refuses it, the first half is tried; a single exit the builder
/// still refuses is left out too, and named in the answer. Every build
/// counts against `budget`.
pub fn price_payment<B>(
    queue: &[Payable],
    cap: u64,
    budget: &mut usize,
    mut build: impl FnMut(&[Payable], &[u64]) -> Result<B, zyn_custody::payout::PayoutError>,
    fee_of: impl Fn(&B) -> u64,
) -> Priced<B> {
    let mut left_out = BTreeSet::new();
    let mut refused: Vec<(Payable, String)> = Vec::new();
    let mut most = MAX_EXITS_PER_PAYMENT;
    let mut unsettled = false;
    let mut try_build = |batch: &[Payable], amounts: &[u64]| -> Result<B, Failed> {
        if *budget == 0 {
            return Err(Failed::Spent);
        }
        *budget -= 1;
        build(batch, amounts).map_err(|e| match e {
            zyn_custody::payout::PayoutError::Notes(_) => Failed::Notes,
            e => Failed::Builder(e.to_string()),
        })
    };
    'size: loop {
        let batch = pick(queue, &left_out, most, cap);
        let nothing = |left_out: &BTreeSet<u32>, unsettled, refused: &[(Payable, String)]| Priced::Nothing {
            left_out: left_out.iter().copied().filter(|i| !refused.iter().any(|(r, _)| r.index == *i)).collect(),
            unsettled,
            builder: refused.first().map(|(_, why)| why.clone()),
        };
        if batch.is_empty() {
            return nothing(&left_out, unsettled, &refused);
        }
        // A build that failed: a smaller batch, or the end of this pool.
        macro_rules! failed {
            ($f:expr) => {
                match $f {
                    Failed::Spent => return Priced::BudgetSpent { refused },
                    Failed::Notes | Failed::Builder(_) if batch.len() > 1 => {
                        most = batch.len() / 2;
                        continue 'size;
                    }
                    Failed::Notes => return nothing(&left_out, unsettled, &refused),
                    // Alone and still refused: set aside for the pass, the
                    // rest tried at full size. Whether it was this exit's
                    // doing shows when another one builds.
                    Failed::Builder(why) => {
                        left_out.insert(batch[0].index);
                        refused.push((batch[0], why));
                        most = MAX_EXITS_PER_PAYMENT;
                        continue 'size;
                    }
                }
            };
        }
        let full: Vec<u64> = batch.iter().map(|p| p.zatoshi).collect();
        let mut fee = match try_build(&batch, &full) {
            Ok(b) => fee_of(&b),
            Err(f) => failed!(f),
        };
        for _ in 0..=FEE_ROUNDS {
            let net = match share_fee(&full, fee) {
                Ok(net) => net,
                Err(bad) => {
                    left_out.extend(bad.iter().map(|i| batch[*i].index));
                    continue 'size;
                }
            };
            let built = match try_build(&batch, &net) {
                Ok(b) => b,
                Err(f) => failed!(f),
            };
            if fee_of(&built) == fee {
                return Priced::Ready { built, batch, net, refused };
            }
            fee = fee_of(&built);
        }
        unsettled = true;
        if batch.len() > 1 {
            most = batch.len() / 2;
            continue 'size;
        }
        return nothing(&left_out, unsettled, &refused);
    }
}


// ---------------------------------------------------------------------------
// Paying them.
// ---------------------------------------------------------------------------

use std::path::{Path, PathBuf};

use orchard::keys::{FullViewingKey, Scope};
use orchard::ValuePool;
use zyn_custody::payout::{self, Payment};
use zyn_custody::shielded::PoolStores;
use orchard::bundle::BundleVersion;
use zcash_protocol::consensus::Network;
use zyn_custody::zebra::Zebra;

/// A payment that has been broadcast and is waiting for confirmations.
///
/// Persisted, because the window between "Zcash has the transaction" and "the
/// ledger has recorded it" is exactly where a restart loses money: the vault
/// has paid, the chain still says it owes, and a settler with no memory pays
/// again.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InFlight {
    pub txid: String,
    /// Ledger indices this transaction paid.
    pub covers: Vec<u32>,
    /// For a payment this settler sent itself: what it needs to send it again
    /// and to know when it can no longer land. `None` for a payment carried
    /// by an anchor, whose own ledger does both.
    pub sent: Option<Sent>,
}

/// A payment's own transaction, kept until it is settled.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Sent {
    /// The last height it can be mined at.
    pub expiry: u64,
    /// The signed transaction, hex.
    pub raw: String,
}

/// `<txid> <index>,<index>,… [<expiry> <raw hex>]` per line.
pub fn encode_inflight(v: &[InFlight]) -> String {
    v.iter()
        .map(|f| {
            let covers = f.covers.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
            match &f.sent {
                Some(s) => format!("{} {} {} {}\n", f.txid, covers, s.expiry, s.raw),
                None => format!("{} {}\n", f.txid, covers),
            }
        })
        .collect()
}

fn decode_inflight(s: &str) -> Vec<InFlight> {
    s.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let txid = f.next()?.to_string();
            let covers = f
                .next()?
                .split(',')
                .filter(|x| !x.is_empty())
                .map(|x| x.parse().ok())
                .collect::<Option<Vec<u32>>>()?;
            let sent = match (f.next(), f.next()) {
                (None, None) => None,
                (Some(e), Some(raw)) => Some(Sent { expiry: e.parse().ok()?, raw: raw.to_string() }),
                _ => return None,
            };
            Some(InFlight { txid, covers, sent })
        })
        .collect()
}

/// Pays an object ledger's exits out of the vault.
///
/// Returns the intents that record what Zcash has confirmed rather than
/// applying them itself: every intent this node accepts goes through one
/// journal path, and a settler writing its own record would be a second copy
/// of that path's accounting.
pub struct ExitSettler {
    zebra: Zebra,
    network: Network,
    public: zyn_custody::custody_net::ZcashPublicPackage,
    custodians: Vec<String>,
    threshold: u16,
    fvk: FullViewingKey,
    notes: PoolStores,
    reveals: Vec<Reveal>,
    asset: Hash,
    confirmations: u64,
    inflight: Vec<InFlight>,
    path: PathBuf,
    proving: Option<(BundleVersion, orchard::circuit::ProvingKey)>,
    warned: bool,
    /// `ZYN_CUSTODY_MAX_TX_ZAT`: each payment's outflow stays within it.
    tx_cap: u64,
    /// CU-1 round 2: the replicas' attestations. With spend requests on, only
    /// exits they attest are paid, and the attestations travel with the
    /// request.
    attest: Option<crate::exit_attest::Source>,
    chain: u32,
    /// Exits the custodians refused, waiting out their backoff (review H1).
    parking: Parking,
    /// The exits last said to be too small for their fee share, so a set
    /// that stays the same is said once, not every pass.
    warned_small: Vec<u32>,
    /// A pass ran out of builds, or a fee would not settle: said once until
    /// a payment goes out.
    warned_budget: bool,
    warned_unsettled: bool,
    /// Exits the builder refused alone in a pass that ran out of builds
    /// before anything built: held back from the next pass, and parked if
    /// that one builds without them (cold review: four of them at the head
    /// could spend every build of every pass).
    unproven: Vec<(Payable, String)>,
}

impl ExitSettler {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        zebra: Zebra,
        network: Network,
        public: zyn_custody::custody_net::ZcashPublicPackage,
        custodians: Vec<String>,
        threshold: u16,
        fvk: FullViewingKey,
        notes: PoolStores,
        reveals: Vec<Reveal>,
        asset: Hash,
        confirmations: u64,
        dir: &Path,
        chain_id: u32,
    ) -> ExitSettler {
        let path = dir.join(format!("chain-{chain_id}.exits-inflight"));
        let inflight = std::fs::read_to_string(&path)
            .ok()
            .map(|t| decode_inflight(&t))
            .unwrap_or_default();
        if !inflight.is_empty() {
            eprintln!(
                "zyn-object-node: {} exit payment(s) still confirming from a previous run",
                inflight.len()
            );
        }
        let tx_cap = zyn_custody::spend_policy::max_tx_from_env().unwrap_or_else(|e| {
            eprintln!(
                "zyn-object-node: {e}; batching exits under the default {} zat",
                zyn_custody::spend_policy::DEFAULT_MAX_TX_ZAT
            );
            zyn_custody::spend_policy::DEFAULT_MAX_TX_ZAT
        });
        ExitSettler {
            zebra,
            network,
            public,
            custodians,
            threshold,
            fvk,
            notes,
            reveals,
            asset,
            confirmations,
            inflight,
            path,
            proving: None,
            warned: false,
            tx_cap,
            attest: None,
            chain: chain_id,
            parking: Parking::default(),
            warned_small: Vec::new(),
            warned_budget: false,
            warned_unsettled: false,
            unproven: Vec::new(),
        }
    }

    fn now() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }

    /// The custodians refused a payment of the exits `offered`: see
    /// [`Parking::refused`].
    pub fn refused(&mut self, offered: &[(u32, Destination)], reason: &str, now: u64) {
        self.parking.refused(&self.fvk, offered, reason, now);
    }

    /// Exits waiting out a refusal.
    pub fn parked(&self) -> &BTreeMap<u32, Parked> {
        &self.parking.parked
    }

    /// A copy of `exits` with the ones not to offer now marked paid: parked
    /// and not yet due, to the vault's own address, or (for riders) suspect
    /// or above the per-transaction cap.
    fn offerable(&self, exits: &[objectvm::PendingExit], riding: bool, now: u64) -> Vec<objectvm::PendingExit> {
        let ready = payable_from(exits, &self.asset, &self.reveals).0;
        exits
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let mut e = *e;
                let i = i as u32;
                let to_vault = ready.iter().any(|p| p.index == i && pays_the_vault(&self.fvk, &p.to));
                let over = riding && ready.iter().any(|p| p.index == i && p.zatoshi > self.tx_cap);
                let held = self.parking.held(i, now, riding);
                if to_vault || over || held {
                    e.paid_by = Some([0xfe; 32]);
                }
                e
            })
            .collect()
    }

    /// Where the replicas' attestations come from.
    pub fn with_attestations(mut self, source: crate::exit_attest::Source) -> Self {
        self.attest = Some(source);
        self
    }

    /// With spend requests on (`ZYN_CUSTODY_SPEND_OPS=on`): the exits the
    /// replicas attest, and the attestations to carry. Off: every exit, none.
    /// Every payable one, oldest first: a payment [`pick`]s from them.
    fn attested(&self, exits: &[objectvm::PendingExit]) -> (Vec<Payable>, Vec<Vec<u8>>, Option<zyn_custody::exit_evidence::Attested>) {
        if !zyn_custody::spend_policy::spend_ops_from_env().unwrap_or(false) {
            return (payable_from(exits, &self.asset, &self.reveals).0, Vec::new(), None);
        }
        let Some(src) = &self.attest else {
            return (Vec::new(), Vec::new(), None);
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let (atts, attested) = src.now(now);
        // The attested ones only, so the cap holds over what is paid.
        let ok: Vec<u32> = crate::exit_attest::attested_only(src.chain, payable_from(exits, &self.asset, &self.reveals).0, exits, &self.reveals, &attested)
            .iter()
            .map(|p| p.index)
            .collect();
        let only: Vec<objectvm::PendingExit> = exits
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let mut e = *e;
                if !ok.contains(&(i as u32)) {
                    // Not attested yet: treated as not payable for now.
                    e.paid_by = Some([0xff; 32]);
                }
                e
            })
            .collect();
        (payable_from(&only, &self.asset, &self.reveals).0, atts, Some(attested))
    }

    /// Exits ready to pay, offered to the next anchor so one transaction
    /// carries both (§159). None while a payment of this settler's is still
    /// confirming: the next one waits on its change, as it would alone.
    pub fn riders(&self, exits: &[objectvm::PendingExit]) -> Vec<crate::anchor::Rider> {
        if !self.inflight.is_empty() {
            return Vec::new();
        }
        let exits = &self.offerable(exits, true, Self::now());
        rider_batch(&self.attested(exits).0, self.tx_cap)
            .into_iter()
            .filter_map(|r| {
                let c = crate::exit_attest::claim(&r, exits, &self.reveals)?;
                Some(crate::anchor::Rider { to: r.to, zatoshi: r.zatoshi, index: r.index, salt: c.salt })
            })
            .collect()
    }

    /// Whether a payment of this settler's is still confirming.
    pub fn paying(&self) -> bool {
        !self.inflight.is_empty()
    }

    /// An anchor transaction paid these exits: follow it as this settler's
    /// own payment, so the ledger records them once Zcash buries it.
    ///
    /// Called before the anchor is broadcast (final review I-2), and an error
    /// stops the broadcast: the entry is taken back out, so memory and disk
    /// say the same. The anchor's own ledger rebroadcasts it and says when it
    /// can no longer land ([`ExitSettler::dropped`]), so the expiry is not
    /// kept here.
    pub fn carried(&mut self, txid: &str, covers: &[u32], _expiry: u64) -> Result<(), String> {
        self.inflight.push(InFlight { txid: txid.to_string(), covers: covers.to_vec(), sent: None });
        if let Err(e) = self.save() {
            self.inflight.pop();
            return Err(e);
        }
        eprintln!("zyn-object-node: exit payment {txid} rides on the anchor, {} exit(s)", covers.len());
        Ok(())
    }

    /// Anchor transactions that can no longer land: exits one carried are
    /// payable again. Txids this settler does not follow are ignored.
    pub fn dropped(&mut self, txids: &[String]) {
        let before = self.inflight.len();
        self.inflight.retain(|f| !txids.contains(&f.txid));
        if self.inflight.len() != before {
            eprintln!("zyn-object-node: {} exit payment(s) were on an anchor that can no longer land; paying them again", before - self.inflight.len());
            if let Err(e) = self.save() {
                eprintln!("zyn-object-node: exit record not written: {e}");
            }
        }
    }

    pub fn add_reveal(&mut self, r: Reveal) {
        if !self.reveals.contains(&r) {
            self.reveals.push(r);
        }
    }

    /// Written whole and renamed into place, and an error is an error: a
    /// record that silently failed to save is a payment made twice (BR-11).
    fn save(&self) -> Result<(), String> {
        save_inflight(&self.path, &self.inflight)
    }

    /// One pass. Returns the intents to apply.
    /// `exits` is a copy of the ledger's, taken under the node lock and
    /// passed after it is released: paying reads the vault's note stores,
    /// which the note scan can hold for minutes (A162).
    /// `hold`: an anchor is on its way and will carry these exits once it
    /// lands, so this pass pays nothing alone.
    pub fn poll_once(&mut self, exits: &[objectvm::PendingExit], hold: bool) -> Result<Vec<objectvm::Op>, String> {
        let settled = self.follow_up(exits)?;
        // One payment in flight at a time, and "in flight" lasts until the
        // ledger has recorded it — not until Zcash buries it. `exits` is a
        // copy taken before this pass's settlements are applied, so a payment
        // that confirmed a moment ago still reads as owed in it: paying from
        // that copy paid the same exit again (testnet, 27 Sep and 1 Oct).
        if self.inflight.is_empty() && !hold {
            if let Err(e) = self.pay_next(exits) {
                // A failed payment must not take the settlements with it: they
                // record money Zcash has already moved.
                if settled.is_empty() {
                    return Err(e);
                }
                eprintln!("zyn-object-node: exit pass: {e}");
            }
        }
        Ok(settled)
    }

    /// Record what Zcash has buried deep enough to be believed.
    ///
    /// A payment stays in flight until the ledger shows every exit it covers
    /// as paid. Its settlements are offered on every pass until then — the
    /// ledger refuses a repeat as already settled — so a pass that failed or
    /// a restart in between never leaves an exit owed that Zcash has paid.
    fn follow_up(&mut self, exits: &[objectvm::PendingExit]) -> Result<Vec<objectvm::Op>, String> {
        let zebra = &self.zebra;
        let tip = zebra.block_count().map_err(|e| e.to_string())?;
        let f = follow(&self.inflight, exits, self.confirmations, tip, |txid| {
            zebra.confirmations(txid).map_err(|e| e.to_string())
        })?;
        for raw in &f.rebroadcast {
            // Refused is fine: already in the mempool, or never to land —
            // the expiry decides which, not this answer.
            let _ = zebra.send_raw_transaction(raw);
        }
        for txid in &f.released {
            eprintln!("zyn-object-node: exit payment {txid} expired unseen; its exits are payable again");
        }
        if f.keep.len() != self.inflight.len() {
            self.inflight = f.keep;
            self.save()?;
        }
        Ok(f.settle)
    }

    /// Build, sign and broadcast one payment covering what can be paid.
    fn pay_next(&mut self, exits: &[objectvm::PendingExit]) -> Result<(), String> {
        let (_, blocked) = payable_from(exits, &self.asset, &self.reveals);
        let offer = self.offerable(exits, false, Self::now());
        let (mut ready, attestations, attested) = self.attested(&offer);
        // A suspect goes alone: if it is the one the custodians refuse, it
        // is parked by itself and the others go on.
        if let Some(s) = ready.iter().find(|r| self.parking.suspects.contains(&r.index)).copied() {
            ready = vec![s];
        }
        if !blocked.is_empty() && !self.warned {
            eprintln!(
                "zyn-object-node: {} exit(s) cannot be paid yet: {:?}",
                blocked.len(),
                &blocked[..blocked.len().min(4)]
            );
            self.warned = true;
        }
        if ready.is_empty() {
            return Ok(());
        }

        // Checked against the branch the node says the next block is under:
        // across a network upgrade this build does not know, it stops here.
        let (_, env) = self.zebra.envelope(self.network)?;
        let change_to = self.fvk.address_at(0u32, Scope::External);
        let ovk = Some(self.fvk.to_ovk(Scope::External));

        // Ironwood first: it is the only pool that can pay a shielded address
        // (§17), so a shielded exit waits for Ironwood funds rather than being
        // silently dropped from an Orchard attempt.
        // Too small ever to carry a fee share: never built, said once.
        let mut small: BTreeSet<u32> = ready.iter().filter(|r| r.zatoshi <= ZIP317_MARGINAL_FEE).map(|r| r.index).collect();
        // Held back for this pass only; parked if this pass builds.
        let mut unproven = std::mem::take(&mut self.unproven);
        let mut attempt = None;
        let mut not_built: Option<String> = None;
        let mut spent = false;
        let chain = self.chain;
        for pool in [ValuePool::Ironwood, ValuePool::Orchard] {
            let mut budget = MAX_BUILDS_PER_PASS;
            let Ok(version) = env.bundle_version_for(pool) else {
                continue;
            };
            let queue: Vec<Payable> = ready
                .iter()
                .filter(|r| version.default_flags().cross_address_enabled() || matches!(r.to, Destination::Transparent(_)))
                .filter(|r| !unproven.iter().any(|(u, _)| u.index == r.index))
                .copied()
                .collect();
            if queue.is_empty() {
                continue;
            }
            // The fee comes out of the exits it pays for — each its own
            // share — so what leaves the vault equals what the ledger burned.
            // Charging it to the vault instead would drift the balance below
            // issuance, and the next solvency check would refuse. An exit
            // that cannot cover its share is left out and the payment filled
            // from behind it (VM-2, BR-3): one dust exit used to block every
            // exit and every anchor carrying them.
            let priced = {
                let store = self
                    .notes
                    .of(pool)
                    .lock()
                    .map_err(|_| "note store poisoned".to_string())?;
                let (fvk, ovk) = (&self.fvk, &ovk);
                price_payment(
                    &queue,
                    self.tx_cap,
                    &mut budget,
                    |batch, amounts| {
                        let pay: Vec<Payment> = batch.iter().zip(amounts).map(|(r, z)| Payment::new(r.to, *z)).collect();
                        let mut c: Vec<u32> = batch.iter().map(|r| r.index).collect();
                        c.sort();
                        c.dedup();
                        let memo = zyn_custody::memo::encode_exits(chain, &c);
                        payout::build_with_change_memo(&store, fvk, ovk.clone(), &pay, change_to, version, memo, rand::rngs::OsRng)
                    },
                    |b| b.fee,
                )
            };
            match priced {
                Priced::Ready { built, batch, refused, .. } => {
                    self.warned_budget = false;
                    self.warned_unsettled = false;
                    // Refused alone while this payment built: the refusal is
                    // the exit's, and a backoff and an alert answer it as a
                    // custodian's would.
                    for (exit, why) in refused.into_iter().chain(std::mem::take(&mut unproven)) {
                        self.refused(&[(exit.index, exit.to)], &format!("the transaction builder refused it: {why}"), Self::now());
                    }
                    attempt = Some((built, batch.iter().map(|r| r.index).collect::<Vec<u32>>(), version));
                    break;
                }
                Priced::Nothing { left_out, unsettled, builder } => {
                    small.extend(left_out);
                    if unsettled && !self.warned_unsettled {
                        eprintln!("zyn-object-node: an exit payment's fee would not settle down to a single exit in the {pool:?} pool; trying the next pool");
                        self.warned_unsettled = true;
                    }
                    if let Some(why) = builder {
                        not_built.get_or_insert(format!("the {pool:?} pool built no exit payment: {why}"));
                    }
                }
                Priced::BudgetSpent { refused } => {
                    spent = true;
                    for r in refused {
                        if !unproven.iter().any(|(u, _)| u.index == r.0.index) {
                            unproven.push(r);
                        }
                    }
                    if !self.warned_budget {
                        eprintln!("zyn-object-node: the exit pass used its {MAX_BUILDS_PER_PASS} builds in the {pool:?} pool without a payment; trying the next pool");
                        self.warned_budget = true;
                    }
                }
            }
        }
        let small: Vec<u32> = small.into_iter().collect();
        if !small.is_empty() && small != self.warned_small {
            eprintln!("zyn-object-node: exit(s) {small:?} cannot cover their share of the network fee; they wait, and the others are paid");
            self.warned_small = small;
        }
        // Out of builds with exits refused and nothing built: they wait out
        // the next pass, which shows whose the refusal was.
        if attempt.is_none() && spent {
            self.unproven = unproven;
        }
        let Some((mut built, covers, version)) = attempt else {
            // A suspect tried alone that no pool pays (too small for its
            // share alone, or the notes are short) is no longer singled out:
            // left a suspect, it would be tried alone every pass, and
            // nothing behind it would be paid.
            if let [only] = ready.as_slice() {
                self.parking.suspects.remove(&only.index);
            }
            // The builder refused everything, with nothing built beside it:
            // the pool's fault as likely as any exit's, so an error, as
            // before, and no exit is parked for it.
            if let Some(why) = not_built {
                return Err(why);
            }
            eprintln!(
                "zyn-object-node: no pool can cover {} exit(s) yet; waiting",
                ready.len()
            );
            return Ok(());
        };

        let sighash = built.sighash(&env).map_err(|e| e.to_string())?;
        built
            .finalize_io(sighash, rand::rngs::OsRng)
            .map_err(|e| e.to_string())?;
        if self.proving.as_ref().map(|(v, _)| *v != version).unwrap_or(true) {
            eprintln!("zyn-object-node: building the Orchard proving key for exits");
            self.proving = Some((version, payout::proving_key(version)));
        }
        built
            .prove(&self.proving.as_ref().unwrap().1, rand::rngs::OsRng)
            .map_err(|e| e.to_string())?;

        let group = *self.public.verifying_key();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut q = zyn_custody::custody_net::RemoteQuorum::for_vault(
            self.custodians.clone(),
            zyn_custody::custody_auth::vault_id(&self.public),
        );
        if zyn_custody::spend_policy::spend_ops_from_env()? {
            // CU-1: the custodians are sent the transaction, not a sighash.
            let claims = covers
                .iter()
                .map(|i| {
                    ready
                        .iter()
                        .find(|p| p.index == *i)
                        .and_then(|p| crate::exit_attest::claim(p, exits, &self.reveals))
                        .ok_or_else(|| format!("exit {i} has no reveal to show the custodians"))
                })
                .collect::<Result<Vec<_>, String>>()?;
            let proofs = attested.as_ref().map(|a| a.prove(self.chain, &claims)).unwrap_or_default();
            let evidence = zyn_custody::exit_evidence::Evidence { attestations, claims, proofs, anchor: None };
            let request = built
                .to_spend_request(&env, zyn_custody::spend_request::SpendKind::Exit, self.network, &evidence)
                .map_err(|e| e.to_string())?;
            if let Err(e) = payout::sign_spend_with(&mut built, &request, sighash, &mut q, self.threshold, &group, &self.public, now) {
                // Refused: set these exits aside, so the next pass pays the
                // others rather than asking again for the same refusal.
                let why = format!("{e}{}", q.refusals_said());
                let offered: Vec<(u32, Destination)> = covers.iter().filter_map(|i| ready.iter().find(|r| r.index == *i).map(|r| (*i, r.to))).collect();
                self.refused(&offered, &why, now);
                return Err(format!("exit payment refused: {why}"));
            }
            for i in &covers {
                self.parking.cleared(*i);
            }
        } else {
            payout::sign_all_with(
                &mut built, sighash, &mut q, self.threshold, &group, &self.public, now,
            )
            .map_err(|e| e.to_string())?;
        }

        let fee = built.fee;
        let sealed = built
            .extract(sighash, &env, rand::rngs::OsRng)
            .map_err(|e| e.to_string())?;
        let txid = sealed.txid_hex();

        // Written down **before** it is sent, with what it takes to send it
        // again: a broadcast this node forgets — a crash in between, a write
        // that failed — is a payment it will make twice (BR-11). Not written,
        // not sent.
        self.inflight.push(InFlight {
            txid: txid.clone(),
            covers: covers.clone(),
            sent: Some(Sent { expiry: u64::from(u32::from(env.expiry)), raw: sealed.hex() }),
        });
        if let Err(e) = self.save() {
            self.inflight.pop();
            return Err(format!("exit payment not sent: its record could not be written ({e})"));
        }
        if let Err(e) = self.zebra.send_raw_transaction(&sealed.hex()) {
            // Kept in flight: sent again each pass until it lands or expires.
            eprintln!("zyn-object-node: exit payment {txid} broadcast deferred: {e}");
        }
        eprintln!(
            "zyn-object-node: exit payment {txid} broadcast from {:?}, {} exit(s), fee {fee} zat",
            version.circuit_version(),
            covers.len()
        );
        Ok(())
    }
}

/// The temporary file `path` is written through before its rename: the
/// whole name plus `.tmp`. `with_extension("tmp")` sent
/// `chain-212.exits-inflight`, `chain-212.object-state` and
/// `chain-212.published` all to `chain-212.tmp`, so two writers could rename
/// one file's contents over the other.
pub fn temp_beside(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.tmp", path.display()))
}

/// Write the in-flight list to `path` atomically: a temporary file, synced,
/// renamed over the old one, and the directory synced. `fs::write` truncated
/// first, so a crash or a full disk could leave the file without the payment
/// that was just broadcast, and the next start would pay it again.
pub fn save_inflight(path: &Path, inflight: &[InFlight]) -> Result<(), String> {
    use std::io::Write as _;
    let fail = |e: std::io::Error| format!("could not save the exits in flight to {}: {e}", path.display());
    let tmp = temp_beside(path);
    let mut f = std::fs::File::create(&tmp).map_err(fail)?;
    f.write_all(encode_inflight(inflight).as_bytes()).map_err(fail)?;
    f.sync_all().map_err(fail)?;
    std::fs::rename(&tmp, path).map_err(fail)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::File::open(dir).and_then(|d| d.sync_all()).map_err(fail)?;
    }
    Ok(())
}

/// What one look at the payments in flight decided.
#[derive(Debug, Default)]
pub struct Followed {
    /// Still to follow.
    pub keep: Vec<InFlight>,
    /// Settlements to record.
    pub settle: Vec<objectvm::Op>,
    /// Transactions to send again: unseen, and still able to land.
    pub rebroadcast: Vec<String>,
    /// Payments released because they can no longer land; their exits are
    /// payable again.
    pub released: Vec<String>,
}

/// The payments still to follow, and the settlements to record: a payment
/// leaves only once the ledger shows every exit it covers as paid, and a
/// buried one offers its open exits' settlements on every pass until then.
/// One of this settler's own that Zcash has not seen is sent again while it
/// can land, and released once `tip` is past its expiry by the confirmation
/// depth — when no reorganisation can bring it back.
pub fn follow(
    inflight: &[InFlight],
    exits: &[objectvm::PendingExit],
    confirmations: u64,
    tip: u64,
    depth_of: impl Fn(&str) -> Result<Option<u64>, String>,
) -> Result<Followed, String> {
    let recorded = |i: &u32| exits.get(*i as usize).is_some_and(|e| e.paid_by.is_some());
    let open: Vec<InFlight> = inflight.iter().filter(|f| !f.covers.iter().all(recorded)).cloned().collect();
    let mut done = Followed::default();
    let out = &mut done.settle;
    for f in &open {
        match depth_of(&f.txid)? {
            Some(depth) if depth >= confirmations => {
                let Some(txid) = unhex32(&f.txid) else {
                    return Err(format!("broadcast txid {} is not 32 hex bytes", f.txid));
                };
                let open: Vec<u32> = f.covers.iter().copied().filter(|i| !recorded(i)).collect();
                for index in &open {
                    out.push(settled(*index, txid));
                }
                eprintln!("zyn-object-node: exit payment {} confirmed at depth {depth}, {} exit(s) to record", f.txid, open.len());
            }
            Some(_) => {} // seen, not deep enough
            None => match &f.sent {
                Some(sent) if tip > sent.expiry.saturating_add(confirmations) => {
                    done.released.push(f.txid.clone());
                    continue;
                }
                Some(sent) if tip <= sent.expiry => done.rebroadcast.push(sent.raw.clone()),
                // Carried by an anchor (its ledger releases it), or just past
                // expiry: wait.
                _ => {}
            },
        }
        done.keep.push(f.clone());
    }
    Ok(done)
}

fn unhex_bytes(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect()
}

fn unhex32(s: &str) -> Option<Hash> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}


/// Load the reveals an operator has been given, out of band.
///
/// `<address> <salt-hex>` per line, `#` comments allowed. No account column,
/// unlike the AMM's file: an object exit belongs to a commitment, not to an
/// account, and asking for an account here would invite writing down a link
/// the chain deliberately does not carry.
///
/// A line that does not parse is an error rather than a skip. A reveal the
/// operator believes they filed and that was silently dropped is an exit that
/// waits forever for a reason nobody can see.
pub fn load_reveals(path: &Path, network: Network) -> Result<Vec<Reveal>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    // The node appends whole lines, synced (audit N2); a crash can still
    // leave the last one unfinished. That one line is skipped, never any
    // other: a bad line in the middle is an error.
    let torn = !text.is_empty() && !text.ends_with('\n');
    let count = text.lines().count();
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        match reveal_line(line, network, n) {
            Ok(Some(r)) => out.push(r),
            Ok(None) => {}
            Err(_) if torn && n + 1 == count => eprintln!(
                "zyn-object-node: {} ends in an unfinished line {}; skipped",
                path.display(),
                n + 1
            ),
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

/// One line of the reveals file: a reveal, nothing (blank or a comment), or
/// why it does not parse.
fn reveal_line(line: &str, network: Network, n: usize) -> Result<Option<Reveal>, String> {
    let line = line.split('#').next().unwrap_or("").trim();
    if line.is_empty() {
        return Ok(None);
    }
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() != 2 {
        return Err(format!("line {}: expected `<address> <salt-hex>`", n + 1));
    }
    let address = crate::settle::parse_destination(f[0], network)
        .ok_or_else(|| format!("line {}: not a transparent or unified address for this network", n + 1))?;
    let salt: [u8; 32] = unhex_bytes(f[1])
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| format!("line {}: salt must be 64 hex characters", n + 1))?;
    Ok(Some(Reveal { address, salt }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use objectvm::{Limits, PendingExit};
    use zcash_transparent::address::TransparentAddress;
    use zyn_vm::spec::MicrochainVm;

    const ZEC: Hash = [0x7a; 32];
    const OTHER: Hash = [0xC0; 32];

    fn to(h: u8) -> Destination {
        Destination::Transparent(TransparentAddress::PublicKeyHash([h; 20]))
    }

    fn reveal(h: u8, salt: u8) -> Reveal {
        Reveal {
            address: to(h),
            salt: [salt; 32],
        }
    }

    fn vm_with(exits: Vec<PendingExit>) -> ObjectVm {
        let mut vm = ObjectVm::genesis(212, Limits { max_io: 8 });
        vm.exits = exits;
        vm
    }

    fn pending(asset: Hash, whole: i64, dest: Hash) -> PendingExit {
        PendingExit {
            asset,
            amount: Fixed(whole as i128 * ZAT),
            destination: dest,
            since_epoch: 1,
            paid_by: None,
        }
    }

    /// The ordinary path: a holder reveals the preimage, the exit becomes
    /// payable, and the amount converts to whole zatoshi.
    /// VM-2 / BR-3: the fee is shared, so a dust exit at the head of the
    /// queue is left out instead of failing the payment for everyone, and
    /// nobody pays for the others.
    fn fvk() -> orchard::keys::FullViewingKey {
        orchard::keys::FullViewingKey::from(&orchard::keys::SpendingKey::from_bytes([3; 32]).unwrap())
    }

    /// Coordinator review: a custodian's words alone never set an exit
    /// aside for good — a crafted refusal buys a backoff, and the exit is
    /// offered again when it ends.
    #[test]
    fn a_crafted_refusal_cannot_park_an_honest_exit_for_good() {
        let mut p = Parking::default();
        let honest = (5u32, to(9));
        let lie = format!("exit 5 pays the vault's own address {}", zyn_custody::spend_policy::refusal_tag(zyn_custody::spend_policy::RefusalCode::ExitToVault, 5));
        p.refused(&fvk(), &[honest], &lie, 1_000);
        assert_eq!(p.parked[&5].until, 1_000 + PARK_SECS, "a backoff, not for good");
        assert!(p.held(5, 1_000, false));
        assert!(!p.held(5, 1_000 + PARK_SECS, false), "offered again after it");
        // Again: the backoff doubles, capped at a day.
        for _ in 0..12 {
            p.refused(&fvk(), &[honest], &lie, 2_000);
        }
        assert_eq!(p.parked[&5].backoff, PARK_MAX_SECS);
        // A tag for an exit that was not in the payment changes nothing.
        let mut q = Parking::default();
        q.refused(&fvk(), &[(6, to(9)), (7, to(8))], &zyn_custody::spend_policy::refusal_tag(zyn_custody::spend_policy::RefusalCode::ExitPaid, 99), 0);
        assert!(q.parked.is_empty() && q.suspects.len() == 2, "untagged for these: each is tried alone");
    }

    #[test]
    fn an_exit_to_the_vaults_own_address_is_set_aside_for_good_only_when_checked_here() {
        let mut p = Parking::default();
        let own = Destination::Shielded(fvk().address_at(0u32, orchard::keys::Scope::External));
        assert!(pays_the_vault(&fvk(), &own) && !pays_the_vault(&fvk(), &to(9)));
        let said = format!("refused {}", zyn_custody::spend_policy::refusal_tag(zyn_custody::spend_policy::RefusalCode::ExitToVault, 4));
        p.refused(&fvk(), &[(4, own), (3, to(9))], &said, 10);
        assert_eq!(p.parked[&4].until, u64::MAX);
        assert!(!p.held(3, 10, true), "the other rider goes on");
    }

    #[test]
    fn a_dust_first_exit_does_not_block_the_batch() {
        // 10,000 zat then 1 ZEC, against a 15,000 zat fee: it used to fail
        // the payment ("the first exit cannot cover the network fee").
        assert_eq!(share_fee(&[10_000, 100_000_000], 15_000), Ok(vec![2_500, 99_992_500]));
        // 3,000 zat cannot cover even its share: it alone is left out.
        assert_eq!(share_fee(&[3_000, 100_000_000], 15_000), Err(vec![0]));
        // Priced again without it, the 1 ZEC exit pays its own fee.
        assert_eq!(share_fee(&[100_000_000], 10_000), Ok(vec![99_990_000]));
    }

    #[test]
    fn each_exit_pays_its_own_share_of_the_fee() {
        // 15,001 over three: 5,000 each, the odd zatoshi on the first.
        assert_eq!(share_fee(&[100_000, 100_000, 100_000], 15_001), Ok(vec![94_999, 95_000, 95_000]));
        // An exit that would be left with nothing cannot cover its share.
        assert_eq!(share_fee(&[5_000, 100_000], 10_000), Err(vec![0]));
        assert_eq!(share_fee(&[], 10_000), Ok(vec![]));
    }

    // ---- Pricing one pool's payment (ported from object-ledger's audit of
    // 27 Oct 2026, on this branch's share rule, which the custodians check).

    fn ex(i: u32, z: u64) -> Payable {
        Payable { index: i, zatoshi: z, to: to(i as u8) }
    }

    /// A stand-in builder: ZIP-317 at 5,000 zat an output plus one for
    /// change, and a pool holding `held` zat. Returns the fee it came to.
    fn zip317(held: u64) -> impl FnMut(&[Payable], &[u64]) -> Result<u64, payout::PayoutError> {
        move |_batch, amounts| {
            let needed: u64 = amounts.iter().sum::<u64>() + 5_000 * (amounts.len() as u64 + 1);
            if needed > held {
                return Err(payout::PayoutError::Notes(zyn_custody::notes::NoteError::Insufficient { held, needed }));
            }
            Ok(5_000 * (amounts.len() as u64 + 1).max(2))
        }
    }

    fn indices(b: &[Payable]) -> Vec<u32> {
        b.iter().map(|p| p.index).collect()
    }

    #[test]
    fn exits_too_small_for_their_share_do_not_hold_the_oldest_places() {
        // Eight exits of 6,000 zat first: a fee of 63,000 zat over eight is
        // 7,875 each, more than any of them holds. Before, they filled every
        // payment of eight and the 1 ZEC exits behind them were never paid.
        let mut queue: Vec<Payable> = (0..8).map(|i| ex(i, 6_000)).collect();
        queue.extend((8..11).map(|i| ex(i, 100_000_000)));
        let mut budget = MAX_BUILDS_PER_PASS;
        let fee = |_: &[Payable], a: &[u64]| -> Result<u64, payout::PayoutError> { Ok(7_000 * (a.len() as u64 + 1)) };
        match price_payment(&queue, u64::MAX, &mut budget, fee, |f| *f) {
            Priced::Ready { batch, net, .. } => {
                assert_eq!(indices(&batch), vec![8, 9, 10], "the 1 ZEC exits are paid");
                assert_eq!(net, share_fee(&[100_000_000; 3], 28_000).unwrap());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_exit_no_larger_than_the_marginal_fee_costs_no_build() {
        let queue = vec![ex(0, ZIP317_MARGINAL_FEE), ex(1, 1_000)];
        let mut budget = MAX_BUILDS_PER_PASS;
        let r = price_payment(&queue, u64::MAX, &mut budget, zip317(u64::MAX), |f| *f);
        assert!(matches!(r, Priced::Nothing { .. }));
        assert_eq!(budget, MAX_BUILDS_PER_PASS, "nothing was built");
        // Nor does one ride an anchor.
        assert!(pick(&queue, &BTreeSet::new(), MAX_EXITS_PER_PAYMENT, u64::MAX).is_empty());
    }

    #[test]
    fn a_final_build_at_another_fee_is_shared_again_at_it() {
        // At full amounts the notes match exactly and there is no change; at
        // the shared amounts there is, one action more. The custodians take
        // each share from the fee the transaction pays, so that is the one.
        let queue = vec![ex(0, 1_000_000), ex(1, 1_000_000)];
        let full = [1_000_000u64, 1_000_000];
        let mut budget = MAX_BUILDS_PER_PASS;
        let build = |_: &[Payable], a: &[u64]| -> Result<u64, payout::PayoutError> { Ok(if a == full { 10_000 } else { 15_000 }) };
        match price_payment(&queue, u64::MAX, &mut budget, build, |f| *f) {
            Priced::Ready { built, net, .. } => {
                assert_eq!(built, 15_000);
                assert_eq!(net, share_fee(&full, 15_000).unwrap());
                assert_eq!(zyn_custody::exit_evidence::net_of_fee(&full, built), Some(net), "what the custodians compute");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_fee_that_never_settles_pays_nothing_and_stays_in_budget() {
        let queue: Vec<Payable> = (0..4).map(|i| ex(i, 1_000_000)).collect();
        let mut budget = MAX_BUILDS_PER_PASS;
        let mut flip = false;
        let build = |_: &[Payable], _: &[u64]| -> Result<u64, payout::PayoutError> {
            flip = !flip;
            Ok(if flip { 20_000 } else { 25_000 })
        };
        let r = price_payment(&queue, u64::MAX, &mut budget, build, |f| *f);
        assert!(matches!(r, Priced::Nothing { unsettled: true, .. } | Priced::BudgetSpent { .. }), "{r:?}");
    }

    #[test]
    fn a_pool_short_of_notes_pays_a_smaller_batch() {
        // 2.5 ZEC held, four exits of 1 ZEC: the first two are paid.
        let queue: Vec<Payable> = (0..4).map(|i| ex(i, 100_000_000)).collect();
        let mut budget = MAX_BUILDS_PER_PASS;
        match price_payment(&queue, u64::MAX, &mut budget, zip317(250_000_000), |f| *f) {
            Priced::Ready { batch, .. } => assert_eq!(indices(&batch), vec![0, 1]),
            other => panic!("{other:?}"),
        }
        // Short of even one: nothing from this pool, and no error.
        let mut budget = MAX_BUILDS_PER_PASS;
        assert!(matches!(price_payment(&queue, u64::MAX, &mut budget, zip317(1_000), |f| *f), Priced::Nothing { .. }));
    }

    #[test]
    fn an_exit_the_builder_refuses_is_handed_back_alone() {
        // Exit 2 is one the builder will not take; it used to fail every
        // pass for every exit ("cannot build payout").
        let queue = vec![ex(2, 1_000_000), ex(3, 1_000_000), ex(4, 1_000_000)];
        let refuse = |b: &[Payable], a: &[u64]| -> Result<u64, payout::PayoutError> {
            if b.iter().any(|p| p.index == 2) {
                return Err(payout::PayoutError::Build("no".into()));
            }
            zip317(u64::MAX)(b, a)
        };
        let mut budget = MAX_BUILDS_PER_PASS;
        match price_payment(&queue, u64::MAX, &mut budget, refuse, |f| *f) {
            Priced::Ready { batch, refused, .. } => {
                assert_eq!(indices(&batch), vec![3, 4], "the others are paid in the same pass");
                assert_eq!(refused.iter().map(|(p, _)| p.index).collect::<Vec<_>>(), vec![2], "and exit 2 goes to the parking");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn refused_exits_are_handed_on_when_the_budget_runs_out() {
        // Refused exits at the head can cost every build of the pass (here
        // ten builds find three of them: 4 + 3 + 3). They come back with
        // BudgetSpent, so the next pass goes without them and builds.
        let queue: Vec<Payable> = (0..8).map(|i| ex(i, 1_000_000)).collect();
        let refuse = |b: &[Payable], a: &[u64]| -> Result<u64, payout::PayoutError> {
            if b.iter().any(|p| p.index < 4) {
                return Err(payout::PayoutError::Build("no".into()));
            }
            zip317(u64::MAX)(b, a)
        };
        let mut budget = 10;
        match price_payment(&queue, u64::MAX, &mut budget, refuse, |f| *f) {
            Priced::BudgetSpent { refused } => assert_eq!(refused.iter().map(|(p, _)| p.index).collect::<Vec<_>>(), vec![0, 1, 2]),
            other => panic!("{other:?}"),
        }
        let mut budget = 10;
        match price_payment(&queue[3..], u64::MAX, &mut budget, refuse, |f| *f) {
            Priced::Ready { batch, refused, .. } => {
                assert_eq!(indices(&batch), vec![4, 5, 6, 7]);
                assert_eq!(refused.iter().map(|(p, _)| p.index).collect::<Vec<_>>(), vec![3]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_builder_that_refuses_every_exit_parks_none_of_them() {
        // A note store out of step refuses everything: that is the pool, not
        // the oldest exit, and parking exits for it would keep them back for
        // hours after it recovers.
        let queue = vec![ex(2, 1_000_000), ex(3, 1_000_000)];
        let mut budget = MAX_BUILDS_PER_PASS;
        let broken = |_: &[Payable], _: &[u64]| -> Result<u64, payout::PayoutError> { Err(payout::PayoutError::Build("anchor mismatch".into())) };
        match price_payment(&queue, u64::MAX, &mut budget, broken, |f| *f) {
            Priced::Nothing { builder: Some(why), left_out, .. } => {
                assert!(why.contains("anchor mismatch"));
                assert!(left_out.is_empty(), "refused exits are not reported as too small");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn riders_that_cannot_cover_the_least_fee_give_their_places_away() {
        // Eight transparent riders of 6,000 zat: the least an anchor with
        // them costs is 5,000 x (8 + 2) = 50,000 zat, 6,250 each, more than
        // any of them holds. The exits of 1 ZEC behind them ride instead.
        let mut ready: Vec<Payable> = (0..8).map(|i| ex(i, 6_000)).collect();
        ready.extend((8..10).map(|i| ex(i, 100_000_000)));
        assert_eq!(indices(&rider_batch(&ready, u64::MAX)), vec![8, 9]);
        let only_small: Vec<Payable> = (0..3).map(|i| ex(i, 6_000)).collect();
        assert!(rider_batch(&only_small, u64::MAX).is_empty());
        let fine: Vec<Payable> = (0..8).map(|i| ex(i, 1_000_000)).collect();
        assert_eq!(rider_batch(&fine, u64::MAX).len(), 8);
    }

    #[test]
    fn the_build_budget_ends_the_pass() {
        let queue: Vec<Payable> = (0..8).map(|i| ex(i, 1_000_000)).collect();
        let mut budget = 1;
        let r = price_payment(&queue, u64::MAX, &mut budget, zip317(u64::MAX), |f| *f);
        assert!(matches!(r, Priced::BudgetSpent { .. }));
        assert_eq!(budget, 0);
    }

    /// The queue is unbounded; one payment is not.
    #[test]
    fn a_payment_carries_at_most_eight_exits() {
        let exits: Vec<PendingExit> = (0..20).map(|i| pending(ZEC, 100_000, [i as u8; 32])).collect();
        let reveals: Vec<Reveal> = (0..20u8).map(|i| reveal(i, i)).collect();
        let exits: Vec<PendingExit> = exits
            .into_iter()
            .zip(&reveals)
            .map(|(mut e, r)| {
                e.destination = crate::settle::zcash_commitment(&r.address, &r.salt);
                e
            })
            .collect();
        assert_eq!(payable_from(&exits, &ZEC, &reveals).0.len(), 20);
        let batch = next_batch(&exits, &ZEC, &reveals, u64::MAX);
        assert_eq!(batch.iter().map(|p| p.index).collect::<Vec<_>>(), (0..8).collect::<Vec<u32>>(), "the oldest eight");
    }

    /// CU-1: a batch over the custodians' per-transaction cap becomes two
    /// payments, and one exit above the cap goes alone.
    #[test]
    fn a_batch_over_the_cap_becomes_two_payouts() {
        let reveals: Vec<Reveal> = (0..4u8).map(|i| reveal(i, i)).collect();
        // 0.4, 0.4, 0.4 and 0.1 ZEC, under a 1 ZEC cap.
        let amounts = [40_000_000u64, 40_000_000, 40_000_000, 10_000_000];
        let mut exits: Vec<PendingExit> = amounts
            .iter()
            .zip(&reveals)
            .map(|(z, r)| {
                let mut e = pending(ZEC, 1, crate::settle::zcash_commitment(&r.address, &r.salt));
                e.amount = from_zatoshi(*z);
                e
            })
            .collect();
        let cap = 100_000_000;
        let first = next_batch(&exits, &ZEC, &reveals, cap);
        assert_eq!(first.iter().map(|p| p.index).collect::<Vec<_>>(), vec![0, 1, 3], "0.9 ZEC; the third 0.4 waits");
        assert!(first.iter().map(|p| p.zatoshi).sum::<u64>() <= cap);
        for p in &first {
            exits[p.index as usize].paid_by = Some([1u8; 32]);
        }
        let second = next_batch(&exits, &ZEC, &reveals, cap);
        assert_eq!(second.iter().map(|p| p.index).collect::<Vec<_>>(), vec![2]);
        // One exit above the cap is sent by itself (and waits for approval).
        let big = next_batch(&exits, &ZEC, &reveals, 10_000_000);
        assert_eq!(big.iter().map(|p| p.index).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn a_revealed_exit_is_payable() {
        let r = reveal(0xAA, 0x01);
        let commitment = crate::settle::zcash_commitment(&r.address, &r.salt);
        let vm = vm_with(vec![pending(ZEC, 3, commitment)]);
        let (ready, blocked) = payable(&vm, &ZEC, &[r]);
        assert_eq!(blocked, Vec::new());
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].index, 0);
        assert_eq!(ready[0].zatoshi, 3);
        assert_eq!(ready[0].to, to(0xAA));
    }

    /// The security property. A reveal is a proof, not an instruction: one
    /// that does not reproduce the chain's commitment must not redirect a
    /// payment, or anyone who can post a reveal can take anyone's exit.
    #[test]
    fn a_reveal_that_does_not_reproduce_the_commitment_pays_nobody() {
        let honest = reveal(0xAA, 0x01);
        let commitment = crate::settle::zcash_commitment(&honest.address, &honest.salt);
        let vm = vm_with(vec![pending(ZEC, 3, commitment)]);

        // A stranger's address, and the honest salt.
        let thief = reveal(0xBB, 0x01);
        let (ready, blocked) = payable(&vm, &ZEC, &[thief]);
        assert_eq!(ready, Vec::new(), "a forged reveal must pay nothing");
        assert_eq!(blocked, vec![Blocked::AwaitingReveal { index: 0 }]);

        // The right address with the wrong salt is equally not a match.
        let wrong_salt = reveal(0xAA, 0x02);
        let (ready, _) = payable(&vm, &ZEC, &[wrong_salt]);
        assert_eq!(ready, Vec::new());
    }

    /// An exit nobody has revealed is waiting, not broken. Nothing expires it.
    #[test]
    fn an_unrevealed_exit_waits() {
        let vm = vm_with(vec![pending(ZEC, 1, [0xFF; 32])]);
        let (ready, blocked) = payable(&vm, &ZEC, &[]);
        assert!(ready.is_empty());
        assert_eq!(blocked, vec![Blocked::AwaitingReveal { index: 0 }]);
    }

    /// Already paid, so it is not paid again — the check that stops a restart
    /// from double-spending the vault.
    #[test]
    fn an_exit_already_paid_is_not_payable_again() {
        let r = reveal(0xAA, 0x01);
        let c = crate::settle::zcash_commitment(&r.address, &r.salt);
        let mut e = pending(ZEC, 3, c);
        e.paid_by = Some([0xD1; 32]);
        let vm = vm_with(vec![e]);
        let (ready, blocked) = payable(&vm, &ZEC, &[r]);
        assert!(ready.is_empty() && blocked.is_empty());
    }

    /// Another asset's exit is not this settler's to pay.
    #[test]
    fn an_exit_in_another_asset_is_left_alone() {
        let r = reveal(0xAA, 0x01);
        let c = crate::settle::zcash_commitment(&r.address, &r.salt);
        let vm = vm_with(vec![pending(OTHER, 3, c)]);
        let (ready, blocked) = payable(&vm, &ZEC, &[r]);
        assert!(ready.is_empty() && blocked.is_empty());
    }

    /// Zcash cannot pay a fraction of a zatoshi, and rounding somebody's exit
    /// is not this code's decision.
    #[test]
    fn a_fractional_amount_is_blocked_not_rounded() {
        let r = reveal(0xAA, 0x01);
        let c = crate::settle::zcash_commitment(&r.address, &r.salt);
        let mut e = pending(ZEC, 3, c);
        e.amount = Fixed(e.amount.0 + 1); // one unit under a whole zatoshi
        let vm = vm_with(vec![e]);
        let (ready, blocked) = payable(&vm, &ZEC, &[r]);
        assert!(ready.is_empty());
        assert_eq!(blocked, vec![Blocked::NotWholeZatoshi { index: 0 }]);
    }

    /// A non-positive exit would move value the wrong way.
    #[test]
    fn a_non_positive_exit_is_refused() {
        let r = reveal(0xAA, 0x01);
        let c = crate::settle::zcash_commitment(&r.address, &r.salt);
        let mut e = pending(ZEC, 0, c);
        e.amount = Fixed(-ZAT);
        let vm = vm_with(vec![e]);
        let (_, blocked) = payable(&vm, &ZEC, &[r]);
        assert_eq!(blocked, vec![Blocked::NotPositive { index: 0 }]);
    }

    /// The index must be the ledger's own, because that is what `SettleExit`
    /// names — an index counted over the filtered list would settle the wrong
    /// exit the moment one is skipped.
    #[test]
    fn the_index_is_the_ledgers_not_the_filtered_lists() {
        let r = reveal(0xAA, 0x01);
        let c = crate::settle::zcash_commitment(&r.address, &r.salt);
        let mut paid = pending(ZEC, 1, c);
        paid.paid_by = Some([0xD1; 32]);
        // index 0 paid, index 1 another asset, index 2 the payable one.
        let vm = vm_with(vec![paid, pending(OTHER, 1, c), pending(ZEC, 5, c)]);
        let (ready, _) = payable(&vm, &ZEC, &[r]);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].index, 2, "the ledger's index, not the filtered one");
    }

    /// What the vault must be able to cover counts unrevealed exits too: an
    /// exit nobody has revealed is still a debt.
    #[test]
    fn owed_counts_exits_nobody_has_revealed() {
        let vm = vm_with(vec![
            pending(ZEC, 3, [0x01; 32]),
            pending(ZEC, 4, [0x02; 32]),
        ]);
        assert_eq!(owed(&vm, &ZEC), 7);
    }
}

#[cfg(test)]
mod inflight_tests {
    use super::*;

    /// The window a restart loses money in: Zcash has the transaction, the
    /// ledger does not yet say so. A settler that forgot would pay again.
    #[test]
    fn the_in_flight_record_round_trips() {
        let v = vec![
            InFlight {
                txid: "ab".repeat(32),
                covers: vec![0, 3, 7],
                sent: None,
            },
            InFlight {
                txid: "cd".repeat(32),
                covers: vec![11],
                sent: Some(Sent { expiry: 3_600_040, raw: "0500beef".into() }),
            },
        ];
        assert_eq!(decode_inflight(&encode_inflight(&v)), v);
        // A file written before BR-11 still reads.
        assert_eq!(decode_inflight(&format!("{} 0,3,7\n", "ab".repeat(32))), v[..1].to_vec());
    }

    /// BR-11: a payment of this settler's that Zcash never takes is sent
    /// again while it can still land, and released — its exits payable again
    /// — only once it can no longer land: past its expiry height, with the
    /// confirmation depth on top so no reorganisation can bring it back.
    /// It used to stay in flight for ever, and no exit and no anchor moved.
    #[test]
    fn an_expired_unseen_exit_payment_is_released() {
        let tx = "ab".repeat(32);
        let flight = vec![InFlight { txid: tx.clone(), covers: vec![0], sent: Some(Sent { expiry: 1_000, raw: "00ff".into() }) }];
        let owed = vec![objectvm::PendingExit { asset: [0x7a; 32], amount: from_zatoshi(3), destination: [1; 32], since_epoch: 1, paid_by: None }];
        let unseen = |_: &str| Ok(None);
        let f = follow(&flight, &owed, 3, 990, unseen).unwrap();
        assert_eq!(f.keep, flight, "still able to land: kept");
        assert_eq!(f.rebroadcast, vec!["00ff".to_string()], "and sent again");
        let f = follow(&flight, &owed, 3, 1_002, unseen).unwrap();
        assert_eq!(f.keep, flight, "just past expiry: a reorganisation could still bring it back");
        assert!(f.rebroadcast.is_empty());
        let f = follow(&flight, &owed, 3, 1_004, unseen).unwrap();
        assert!(f.keep.is_empty(), "gone for good: its exits are payable again");
        assert_eq!(f.released, vec![tx.clone()]);
        // Seen, however shallow, is never released.
        let f = follow(&flight, &owed, 3, 5_000, |_: &str| Ok(Some(1))).unwrap();
        assert_eq!(f.keep, flight);
        // A payment carried by an anchor has no expiry here: the anchor's own
        // ledger releases it (`dropped`), never this.
        let carried = vec![InFlight { txid: tx, covers: vec![0], sent: None }];
        assert_eq!(follow(&carried, &owed, 3, 5_000, unseen).unwrap().keep, carried);
    }

    /// A truncated or corrupt line is dropped rather than guessed: a half-read
    /// index list would settle the wrong exit.
    #[test]
    fn a_malformed_line_is_dropped_not_guessed() {
        assert!(decode_inflight("notatxid\n").is_empty());
        assert!(decode_inflight("ab 1,two,3\n").is_empty());
        // A record with no covers at all is not a payment worth remembering.
        assert!(decode_inflight("ab\n").is_empty());
    }

    /// An empty list is a valid state, not a parse failure — it is what a
    /// settler with nothing outstanding writes.
    #[test]
    fn nothing_in_flight_round_trips_as_nothing() {
        assert!(decode_inflight(&encode_inflight(&[])).is_empty());
    }

    /// A txid that is not 32 bytes must not become a settlement: the ledger
    /// would record a payment referencing a transaction that cannot exist.
    #[test]
    fn a_txid_that_is_not_32_bytes_is_refused() {
        assert!(unhex32("abc").is_none());
        assert!(unhex32(&"zz".repeat(32)).is_none());
        assert_eq!(unhex32(&"ab".repeat(32)), Some([0xAB; 32]));
    }

    /// The double payment of 27 Sep and 1 Oct: a payment that confirmed was
    /// forgotten before the ledger recorded it, so the exit — still owed in
    /// the copy being paid from — was paid again. A payment now stays in
    /// flight, offering its settlement every pass, until the ledger shows the
    /// exit paid; only then is the way clear for another.
    #[test]
    fn a_confirmed_payment_is_followed_until_the_ledger_records_it() {
        let tx = "ab".repeat(32);
        let flight = vec![InFlight { txid: tx.clone(), covers: vec![0], sent: None }];
        let owed = vec![objectvm::PendingExit { asset: [0x7a; 32], amount: from_zatoshi(3), destination: [1; 32], since_epoch: 1, paid_by: None }];
        let deep = |_: &str| Ok(Some(10));

        // Shallow: kept, nothing to record.
        let f = follow(&flight, &owed, 3, 100, |_: &str| Ok(Some(1))).unwrap();
        assert_eq!((f.keep.len(), f.settle.len()), (1, 0));
        // Buried: the settlement is offered, and the payment is still kept —
        // the ledger has not recorded it yet.
        let f = follow(&flight, &owed, 3, 100, deep).unwrap();
        assert_eq!(f.keep, flight, "kept until recorded, so nothing pays the exit again");
        assert_eq!(f.settle, vec![settled(0, [0xAB; 32])]);
        // Offered again on a later pass (a failed pass or a restart in between).
        assert_eq!(follow(&flight, &owed, 3, 100, deep).unwrap().settle.len(), 1);
        // Recorded: it leaves, and nothing more is offered.
        let mut paid = owed.clone();
        paid[0].paid_by = Some([0xAB; 32]);
        let f = follow(&flight, &paid, 3, 100, deep).unwrap();
        assert!(f.keep.is_empty() && f.settle.is_empty());
    }
}

#[cfg(test)]
mod reveal_file_tests {
    use super::*;
    use zcash_protocol::consensus::Network;

    fn write(text: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zyn-reveals-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join(format!("{}.reveals", text.len()));
        std::fs::write(&p, text).unwrap();
        p
    }

    /// A transparent testnet address and a salt, with comments and blanks.
    #[test]
    fn a_reveal_file_parses() {
        let p = write(concat!(
            "# where to pay exit 0\n",
            "tm9iMLAuYMzJ6jtFLcA7rzUmfreGuKvr7Ma 0101010101010101010101010101010101010101010101010101010101010101\n\n"
        ));
        let r = load_reveals(&p, Network::TestNetwork).expect("parses");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].salt, [0x01; 32]);
    }

    /// A line that does not parse is an error, not a skip. A reveal the
    /// operator believes they filed and that was silently dropped is an exit
    /// that waits forever for a reason nobody can see.
    #[test]
    fn a_malformed_line_is_an_error_not_a_silent_skip() {
        assert!(load_reveals(&write("only-one-field\n"), Network::TestNetwork).is_err());
        assert!(load_reveals(&write("notanaddress 0101\n"), Network::TestNetwork).is_err());
        // Right address, salt too short.
        assert!(load_reveals(
            &write("tm9iMLAuYMzJ6jtFLcA7rzUmfreGuKvr7Ma 0101\n"),
            Network::TestNetwork
        )
        .is_err());
    }

    /// A mainnet address is not a testnet reveal. Paying one would send a
    /// testnet exit to an address on the wrong chain.
    #[test]
    fn an_address_for_the_wrong_network_is_refused() {
        assert!(load_reveals(
            &write(concat!("t1KkTCS5wWLBhUwsmYtmoLnuAJUL8rEfKtL 0101010101010101010101010101010101010101010101010101010101010101\n")),
            Network::TestNetwork
        )
        .is_err());
    }

    /// An empty file is a valid state: no reveals filed yet.
    #[test]
    fn a_torn_final_line_is_skipped_and_the_rest_loads() {
        const GOOD: &str = "tm9iMLAuYMzJ6jtFLcA7rzUmfreGuKvr7Ma 0101010101010101010101010101010101010101010101010101010101010101";
        let dir = std::env::temp_dir().join(format!("zyn-reveals-torn-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = |name: &str, text: &str| {
            let p = dir.join(name);
            std::fs::write(&p, text).unwrap();
            p
        };
        let torn = file("torn", &format!("{GOOD}\ntm9iMLAuYMzJ6jtFLc"));
        assert_eq!(load_reveals(&torn, Network::TestNetwork).unwrap().len(), 1);
        let whole = file("whole", &format!("{GOOD}\n{}", GOOD.replace("0101", "0202")));
        assert_eq!(load_reveals(&whole, Network::TestNetwork).unwrap().len(), 2);
        let middle = file("middle", &format!("tm9iMLAuYMzJ6jtFLc\n{GOOD}\n"));
        assert!(load_reveals(&middle, Network::TestNetwork).is_err());
        let ended = file("ended", &format!("{GOOD}\ntm9iMLAuYMzJ6jtFLc\n"));
        assert!(load_reveals(&ended, Network::TestNetwork).is_err(), "a bad line that has its newline was written whole");
    }

    #[test]
    fn an_empty_file_is_no_reveals() {
        assert!(load_reveals(&write("# nothing yet\n"), Network::TestNetwork)
            .unwrap()
            .is_empty());
    }
}
