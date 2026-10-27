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

use std::collections::BTreeMap;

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

/// The intent that records a payment on the ledger.
pub fn settled(index: u32, txid: Hash) -> objectvm::Op {
    objectvm::Op::SettleExit {
        program: zyn_vm::program::settle_exit(),
        index,
        txid,
    }
}

/// `Fixed` for a whole number of zatoshi.
pub fn from_zatoshi(z: u64) -> Fixed {
    Fixed(z as i128 * ZAT)
}

/// A batch of exits with the network fee shared across them.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Shared {
    /// What each exit in the batch receives, its share of the fee taken off.
    pub pay: Vec<zyn_custody::payout::Payment>,
    /// The ledger index of each, in the same order.
    pub covers: Vec<u32>,
    /// The fee learned for this batch: `pay` plus `fee` is what it burned.
    pub fee: u64,
    /// Exits too small to carry their share: left out, still owed.
    pub waiting: Vec<u32>,
}

/// Shares a transaction's network fee equally across the exits it pays, as
/// the BTC bridge does (§154.6), so what leaves the vault is what the ledger
/// burned. Each exit carries `ceil(fee / n)` at most: every one carries
/// `fee / n`, and the rounding remainder is one zatoshi more from each of the
/// largest. An exit no larger than `ceil(fee / n)` cannot carry its share, so
/// it waits for another round; the fee is learned again for the rest, until
/// the batch is stable or empty. An empty batch pays nothing and is no error.
///
/// `fee_for` learns the fee of a batch at its full amounts (by building it).
pub fn share_fee<E>(
    mut pay: Vec<zyn_custody::payout::Payment>,
    mut covers: Vec<u32>,
    mut fee_for: impl FnMut(&[zyn_custody::payout::Payment]) -> Result<u64, E>,
) -> Result<Shared, E> {
    let mut waiting = Vec::new();
    loop {
        if pay.is_empty() {
            return Ok(Shared { pay, covers, fee: 0, waiting });
        }
        let fee = fee_for(&pay)?;
        let n = pay.len() as u64;
        let share = fee.div_ceil(n);
        let before = pay.len();
        let mut i = 0;
        while i < pay.len() {
            if pay[i].zatoshi <= share {
                pay.remove(i);
                waiting.push(covers.remove(i));
            } else {
                i += 1;
            }
        }
        if pay.len() != before {
            continue;
        }
        // Everyone carries the floor; the remainder, one zatoshi each, comes
        // from the largest (the earlier on a tie, so it is deterministic).
        let (base, rest) = (fee / n, (fee % n) as usize);
        let mut order: Vec<usize> = (0..pay.len()).collect();
        order.sort_by(|a, b| pay[*b].zatoshi.cmp(&pay[*a].zatoshi).then(a.cmp(b)));
        for (rank, i) in order.into_iter().enumerate() {
            pay[i].zatoshi -= base + u64::from(rank < rest);
        }
        return Ok(Shared { pay, covers, fee, waiting });
    }
}

/// The most exits one payout carries, taken in ledger index order (audit, 27
/// Oct 2026). Each shielded exit is an action with its proof, a few KB, so an
/// uncapped batch could grow past what Zcash relays, and a batch refused for
/// its size would be retried, and refused, on every pass.
pub const MAX_EXITS_PER_TX: usize = 50;

/// ZIP-317's marginal fee, per action. An exit no larger than this can never
/// carry its share of a fee, whatever the batch, so it waits without
/// costing a build.
pub const ZIP317_MARGINAL_FEE: u64 = 5_000;

/// The most transaction builds (fee probes and final builds) one payout
/// pass makes, across every pool. Each build proves, so an unbounded number
/// would let a crowd of small exits stall the settler thread.
pub const MAX_BUILDS_PER_PASS: usize = 16;

/// How many times the fee is shared again when the final build costs more
/// than the fee the shares were taken for.
const FEE_ROUNDS: usize = 3;

/// The exits offered to an anchor: bounded as a payout batch is (audit, 27
/// Oct 2026). Exits no larger than [`ZIP317_MARGINAL_FEE`] wait, and at most
/// [`MAX_EXITS_PER_TX`] ride, in ledger index order, so a backlog can neither
/// make an anchor too large to relay nor load its whole fee onto one rider.
/// Who pays the anchor's fee is the anchor's rule (DECISIONS 189.16).
pub fn rider_set(exits: &[objectvm::PendingExit], asset: &Hash, reveals: &[Reveal]) -> Vec<crate::anchor::Rider> {
    payable_from(exits, asset, reveals)
        .0
        .into_iter()
        .filter(|r| r.zatoshi > ZIP317_MARGINAL_FEE)
        .take(MAX_EXITS_PER_TX)
        .map(|r| crate::anchor::Rider { to: r.to, zatoshi: r.zatoshi, index: r.index })
        .collect()
}

/// What one pool can do with a batch.
#[derive(Debug)]
pub enum Batch<B> {
    /// Built, at a fee no higher than the one the shares were taken for.
    Ready { built: B, shared: Shared },
    /// Nothing to pay from this pool now: its notes cannot cover even one
    /// exit, every exit is too small for its share (`shared` says which), or
    /// the built fee stayed above the shared one down to a single exit
    /// (`fee_unsettled`).
    Nothing { shared: Option<Shared>, fee_unsettled: bool },
    /// The pass's build budget ran out before a batch was settled.
    BudgetSpent,
}

/// After a build error that is not about notes, for a batch of the first `n`
/// queued exits: the next batch size, halved; or, for one exit, that exit
/// set aside with its error and the full size again.
fn refuse_or_halve(queue: &mut Vec<(Payment, u32)>, n: usize, e: payout::PayoutError, refused: &mut Vec<(u32, String)>) -> usize {
    if n > 1 {
        return n / 2;
    }
    let (_, index) = queue.remove(0);
    refused.push((index, e.to_string()));
    MAX_EXITS_PER_TX
}

/// A build that failed, or one that was not made for want of budget.
enum Probe {
    Payout(payout::PayoutError),
    Spent,
}

/// Choose, share and build one pool's batch.
///
/// Exits too small to carry their fee share are set aside first, and the
/// batch is filled from the rest, in the order given (ledger index order),
/// up to [`MAX_EXITS_PER_TX`]: dust at the front of the queue cannot keep the
/// exits behind it from being paid. When the pool's notes cannot cover the
/// batch, the first half is tried, down to one exit. The fee is learned at
/// full amounts ([`share_fee`]); the final transaction is built at the
/// reduced amounts, which can spend fewer notes or drop a zero change
/// output. A built fee at or below the shared one is accepted: the exits pay
/// what was shared and the difference stays in the vault, which never takes
/// it below issuance. A higher one is shared again, up to [`FEE_ROUNDS`]
/// times, and then a smaller batch is tried.
///
/// Exits no larger than [`ZIP317_MARGINAL_FEE`] are set aside before any
/// build, and every build counts against `budget`; when it runs out the pool
/// answers [`Batch::BudgetSpent`].
///
/// A build error that is not about notes halves the batch as a shortage
/// does; one that a single exit still causes is that exit's, which is set
/// aside for this pass into `refused`, with the error, and the batch is
/// filled again from the rest (final review m5). One exit the builder
/// cannot take no longer stops every pass.
pub fn price_batch<B>(
    pay: Vec<Payment>,
    covers: Vec<u32>,
    budget: &mut usize,
    refused: &mut Vec<(u32, String)>,
    mut build_once: impl FnMut(&[Payment]) -> Result<B, payout::PayoutError>,
    fee_of: impl Fn(&B) -> u64,
) -> Result<Batch<B>, payout::PayoutError> {
    let mut build = |p: &[Payment]| -> Result<B, Probe> {
        if *budget == 0 {
            return Err(Probe::Spent);
        }
        *budget -= 1;
        build_once(p).map_err(Probe::Payout)
    };
    let mut queue: Vec<(Payment, u32)> = pay.into_iter().zip(covers).collect();
    let mut set_aside: Vec<u32> = queue.iter().filter(|(p, _)| p.zatoshi <= ZIP317_MARGINAL_FEE).map(|(_, i)| *i).collect();
    queue.retain(|(p, _)| p.zatoshi > ZIP317_MARGINAL_FEE);
    let mut cap = MAX_EXITS_PER_TX;
    let mut fee_unsettled = false;
    'size: while cap > 0 {
        let n = queue.len().min(cap);
        if n == 0 {
            break;
        }
        let (full, cov): (Vec<Payment>, Vec<u32>) = queue[..n].iter().copied().unzip();
        let mut shared = match share_fee(full.clone(), cov.clone(), |p| build(p).map(|b| fee_of(&b))) {
            Ok(s) => s,
            Err(Probe::Payout(payout::PayoutError::Notes(_))) => {
                cap = n / 2;
                continue 'size;
            }
            Err(Probe::Payout(e)) => {
                cap = refuse_or_halve(&mut queue, n, e, refused);
                continue 'size;
            }
            Err(Probe::Spent) => return Ok(Batch::BudgetSpent),
        };
        // Too small for their share: out of the queue, and the batch is
        // filled again from what is behind them.
        if !shared.waiting.is_empty() {
            queue.retain(|(_, i)| !shared.waiting.contains(i));
            set_aside.extend(shared.waiting);
            continue 'size;
        }
        for round in 0..=FEE_ROUNDS {
            if shared.pay.is_empty() {
                break;
            }
            let built = match build(&shared.pay) {
                Ok(b) => b,
                Err(Probe::Payout(payout::PayoutError::Notes(_))) => {
                    cap = n / 2;
                    continue 'size;
                }
                Err(Probe::Payout(e)) => {
                    cap = refuse_or_halve(&mut queue, n, e, refused);
                    continue 'size;
                }
                Err(Probe::Spent) => return Ok(Batch::BudgetSpent),
            };
            let fee = fee_of(&built);
            if fee <= shared.fee {
                shared.waiting.extend(set_aside);
                return Ok(Batch::Ready { built, shared });
            }
            if round == FEE_ROUNDS {
                break;
            }
            shared = share_fee(full.clone(), cov.clone(), |_| Ok::<u64, payout::PayoutError>(fee))?;
        }
        fee_unsettled = true;
        cap = n / 2;
    }
    let shared = (!set_aside.is_empty()).then(|| Shared { pay: Vec::new(), covers: Vec::new(), fee: 0, waiting: set_aside });
    Ok(Batch::Nothing { shared, fee_unsettled })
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
    /// The transaction's expiry height, for a payment this settler built.
    /// `None` for one that rode on an anchor, and for records written before
    /// this was kept: those are followed until they confirm, as before.
    pub expiry: Option<u64>,
}

/// `<txid> <index>,<index>,… [<expiry height>]` per line.
fn encode_inflight(v: &[InFlight]) -> String {
    v.iter()
        .map(|f| {
            let covers = f.covers.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
            match f.expiry {
                Some(e) => format!("{} {covers} {e}\n", f.txid),
                None => format!("{} {covers}\n", f.txid),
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
            let expiry = match f.next() {
                Some(e) => Some(e.parse().ok()?),
                None => None,
            };
            Some(InFlight { txid, covers, expiry })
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
    /// The waiting set last logged as unable to carry its fee share, so a
    /// set that stays the same is said once, not every pass.
    warned_waiting: Vec<u32>,
    /// The in-flight file is behind memory (a save failed); retried each pass.
    unsaved: bool,
    /// The last batch whose built fee would not settle, logged once.
    warned_fee: Vec<u32>,
    /// A pass ran out of builds; said once until a payout goes out.
    warned_budget: bool,
    /// Exits last set aside for a build error, logged once.
    warned_refused: Vec<u32>,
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
            warned_waiting: Vec::new(),
            unsaved: false,
            warned_fee: Vec::new(),
            warned_budget: false,
            warned_refused: Vec::new(),
        }
    }

    /// Exits ready to pay, offered to the next anchor so one transaction
    /// carries both (§159). None while a payment of this settler's is still
    /// confirming: the next one waits on its change, as it would alone.
    pub fn riders(&self, exits: &[objectvm::PendingExit]) -> Vec<crate::anchor::Rider> {
        if !self.inflight.is_empty() {
            return Vec::new();
        }
        rider_set(exits, &self.asset, &self.reveals)
    }

    /// Whether a payment of this settler's is still confirming.
    pub fn paying(&self) -> bool {
        !self.inflight.is_empty()
    }

    /// An anchor transaction is about to pay these exits: follow it as this
    /// settler's own payment, so the ledger records them once Zcash buries
    /// it. Called before the anchor is broadcast (final review I-2), and an
    /// error stops the broadcast: the entry is taken back out, so memory and
    /// disk say the same. With its expiry, a record whose anchor was never
    /// sent is dropped once it can no longer land.
    pub fn carried(&mut self, txid: &str, covers: &[u32], expiry: u64) -> Result<(), String> {
        self.inflight.push(InFlight { txid: txid.to_string(), covers: covers.to_vec(), expiry: Some(expiry) });
        if let Err(e) = self.persist() {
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
            if let Err(e) = self.persist() {
                eprintln!("zyn-object-node: {e}");
            }
        }
    }

    pub fn add_reveal(&mut self, r: Reveal) {
        if !self.reveals.contains(&r) {
            self.reveals.push(r);
        }
    }

    /// Save, remembering a failure so the next pass tries again.
    fn persist(&mut self) -> Result<(), String> {
        let r = save_inflight(&self.path, &self.inflight);
        self.unsaved = r.is_err();
        r
    }

    /// Log the exits too small for their fee share, once per set.
    fn note_waiting(&mut self, shared: &Shared) {
        if shared.waiting.is_empty() {
            self.warned_waiting.clear();
            return;
        }
        let mut set = shared.waiting.clone();
        set.sort_unstable();
        if set != self.warned_waiting {
            eprintln!(
                "zyn-object-node: {} exit(s) cannot carry their share of the network fee; they wait: {:?}",
                shared.waiting.len(),
                &shared.waiting[..shared.waiting.len().min(8)]
            );
            self.warned_waiting = set;
        }
    }

    /// One pass. Returns the intents to apply.
    /// `exits` is a copy of the ledger's, taken under the node lock and
    /// passed after it is released: paying reads the vault's note stores,
    /// which the note scan can hold for minutes (A162).
    /// `hold`: an anchor is on its way and will carry these exits once it
    /// lands, so this pass pays nothing alone.
    pub fn poll_once(&mut self, exits: &[objectvm::PendingExit], hold: bool) -> Result<Vec<objectvm::Op>, String> {
        if self.unsaved {
            if let Err(e) = self.persist() {
                eprintln!("zyn-object-node: {e}");
            }
        }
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
        // The tip, only to tell a payment that expired unmined; without it
        // nothing is dropped for expiry this pass.
        let tip = if self.inflight.iter().any(|f| f.expiry.is_some()) { zebra.block_count().ok() } else { None };
        let (keep, out) = follow(&self.inflight, exits, self.confirmations, tip, |txid| {
            zebra.confirmations(txid).map_err(|e| e.to_string())
        })?;
        if keep.len() != self.inflight.len() {
            self.inflight = keep;
            // Only entries the ledger has recorded, or that expired unmined,
            // were dropped, so a file left behind is a superset that the next
            // start drops again: logged, and the settlements still go.
            if let Err(e) = self.persist() {
                eprintln!("zyn-object-node: {e}");
            }
        }
        Ok(out)
    }

    /// Build, sign and broadcast one payment covering what can be paid.
    fn pay_next(&mut self, exits: &[objectvm::PendingExit]) -> Result<(), String> {
        let (ready, blocked) = payable_from(exits, &self.asset, &self.reveals);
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
        let mut attempt = None;
        let mut budget = MAX_BUILDS_PER_PASS;
        let mut refused = Vec::new();
        for pool in [ValuePool::Ironwood, ValuePool::Orchard] {
            let Ok(version) = env.bundle_version_for(pool) else {
                continue;
            };
            let (pay, cov): (Vec<Payment>, Vec<u32>) =
                if version.default_flags().cross_address_enabled() {
                    (
                        ready.iter().map(|r| Payment::new(r.to, r.zatoshi)).collect(),
                        ready.iter().map(|r| r.index).collect(),
                    )
                } else {
                    ready
                        .iter()
                        .filter(|r| matches!(r.to, Destination::Transparent(_)))
                        .map(|r| (Payment::new(r.to, r.zatoshi), r.index))
                        .unzip()
                };
            if pay.is_empty() {
                continue;
            }
            // Build to learn the fee, then share it across the payouts, so
            // what leaves the vault equals what the ledger burned. Charging
            // it to the vault instead would drift the balance below issuance,
            // and the next solvency check would refuse. An exit too small to
            // carry its share waits; the rest are paid.
            let batch = {
                let store = self
                    .notes
                    .of(pool)
                    .lock()
                    .map_err(|_| "note store poisoned".to_string())?;
                price_batch(
                    pay,
                    cov,
                    &mut budget,
                    &mut refused,
                    |p| payout::build(&store, &self.fvk, ovk.clone(), p, change_to, version, rand::rngs::OsRng),
                    |b| b.fee,
                )
                .map_err(|e| format!("cannot build payout: {e}"))?
            };
            let (built, shared) = match batch {
                Batch::Ready { built, shared } => (built, shared),
                Batch::BudgetSpent => {
                    if !self.warned_budget {
                        eprintln!(
                            "zyn-object-node: the exit pass used its {MAX_BUILDS_PER_PASS} builds without a payout; \
                             trying again next pass"
                        );
                        self.warned_budget = true;
                    }
                    return Ok(());
                }
                Batch::Nothing { shared, fee_unsettled } => {
                    if let Some(s) = shared {
                        self.note_waiting(&s);
                    }
                    if fee_unsettled {
                        let set: Vec<u32> = ready.iter().map(|r| r.index).take(MAX_EXITS_PER_TX).collect();
                        if set != self.warned_fee {
                            eprintln!(
                                "zyn-object-node: the exit payout's built fee stayed above the shared one \
                                 down to a single exit in the {pool:?} pool; trying the next pool"
                            );
                            self.warned_fee = set;
                        }
                    }
                    // This pool pays nothing now; the next pool may still
                    // pay (as when its notes are missing).
                    continue;
                }
            };
            self.warned_fee.clear();
            self.warned_budget = false;
            self.note_waiting(&shared);
            attempt = Some((built, shared.covers, version));
            break;
        }
        // Exits the builder would not take, said once per set.
        let set: Vec<u32> = refused.iter().map(|(i, _)| *i).collect();
        if !set.is_empty() && set != self.warned_refused {
            for (index, why) in &refused {
                eprintln!("zyn-object-node: exit {index} cannot be built into a payout ({why}); set aside this pass");
            }
            self.warned_refused = set;
        }
        let Some((mut built, covers, version)) = attempt else {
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
        let mut q = zyn_custody::custody_net::RemoteQuorum::new(self.custodians.clone());
        payout::sign_all_with(
            &mut built, sighash, &mut q, self.threshold, &group, &self.public, now,
        )
        .map_err(|e| e.to_string())?;

        let fee = built.fee;
        let sealed = built
            .extract(sighash, &env, rand::rngs::OsRng)
            .map_err(|e| e.to_string())?;
        let zebra = &self.zebra;
        let entry = InFlight { txid: sealed.txid_hex(), covers: covers.clone(), expiry: Some(u64::from(u32::from(env.expiry))) };
        let txid = record_then_send(&mut self.inflight, &self.path, entry, || {
            zebra.send_raw_transaction(&sealed.hex())
        })?;
        eprintln!(
            "zyn-object-node: exit payment {txid} broadcast from {:?}, {} exit(s), fee {fee} zat",
            version.circuit_version(),
            covers.len()
        );
        Ok(())
    }
}

/// The temporary name a file is written under before it is renamed over
/// `path`: the whole name plus `.tmp`. `with_extension("tmp")` mapped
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

/// Write the payment down, then broadcast it: the txid is known once the
/// transaction is extracted, so the record comes first, and a record that
/// cannot be saved means no broadcast (audit, 27 Oct 2026). A broadcast this
/// node forgets is a payment it will make twice. A refusal from the node
/// (an RPC error object) means Zcash never took it, so the record goes; any
/// other failure may have reached the node, so the record stays and the
/// payment is followed as if it had been sent.
pub fn record_then_send(
    inflight: &mut Vec<InFlight>,
    path: &Path,
    entry: InFlight,
    send: impl FnOnce() -> Result<String, zyn_custody::zebra::RpcError>,
) -> Result<String, String> {
    let txid = entry.txid.clone();
    inflight.push(entry);
    if let Err(e) = save_inflight(path, inflight) {
        inflight.pop();
        return Err(format!("{e}; the payment was not broadcast"));
    }
    match send() {
        Ok(sent) => {
            if sent != txid {
                eprintln!("zyn-object-node: Zcash named exit payment {txid} as {sent}");
            }
            Ok(txid)
        }
        Err(zyn_custody::zebra::RpcError::Node(why)) => {
            inflight.pop();
            if let Err(e) = save_inflight(path, inflight) {
                eprintln!("zyn-object-node: {e}");
            }
            Err(format!("Zcash refused exit payment {txid}: {why}"))
        }
        Err(e) => Err(format!(
            "broadcasting exit payment {txid} failed ({e}); it is followed as sent until it confirms"
        )),
    }
}

/// The payments still to follow, and the settlements to record: a payment
/// leaves once the ledger shows every exit it covers as paid, and a buried
/// one offers its open exits' settlements on every pass until then.
///
/// A payment Zcash does not know, whose expiry height is more than
/// `confirmations` blocks under `tip`, can never be mined: it leaves too,
/// and its exits are payable again (audit, 27 Oct 2026). Without that, a
/// broadcast whose fate was unknown held every later exit forever. A record
/// with no expiry (an anchor's, or an older file's) is followed as before.
pub fn follow(
    inflight: &[InFlight],
    exits: &[objectvm::PendingExit],
    confirmations: u64,
    tip: Option<u64>,
    depth_of: impl Fn(&str) -> Result<Option<u64>, String>,
) -> Result<(Vec<InFlight>, Vec<objectvm::Op>), String> {
    let recorded = |i: &u32| exits.get(*i as usize).is_some_and(|e| e.paid_by.is_some());
    let mut keep = Vec::new();
    let mut out = Vec::new();
    for f in inflight.iter().filter(|f| !f.covers.iter().all(recorded)) {
        let depth = depth_of(&f.txid)?;
        let expired = f.expiry.zip(tip).is_some_and(|(e, t)| t > e.saturating_add(confirmations));
        if depth.is_none() && expired {
            eprintln!(
                "zyn-object-node: exit payment {} expired at height {} without being mined; its {} exit(s) are payable again",
                f.txid,
                f.expiry.unwrap_or(0),
                f.covers.len()
            );
            continue;
        }
        keep.push(f.clone());
        match depth {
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
            // Still shallow, or not in the chain yet. Neither is an error.
            _ => {}
        }
    }
    Ok((keep, out))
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
/// waits forever for a reason nobody can see. The one exception is a final
/// line with no newline that does not parse: the node writes each line whole
/// with its newline, so that is a write that never finished and was never
/// acknowledged. It is skipped with a warning.
pub fn load_reveals(path: &Path, network: Network) -> Result<Vec<Reveal>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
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
    {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            return Ok(None);
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() != 2 {
            return Err(format!("line {}: expected `<address> <salt-hex>`", n + 1));
        }
        let address = crate::settle::parse_destination(f[0], network).ok_or_else(|| {
            format!(
                "line {}: not a transparent or unified address for this network",
                n + 1
            )
        })?;
        let salt: [u8; 32] = unhex_bytes(f[1])
            .and_then(|v| v.try_into().ok())
            .ok_or_else(|| format!("line {}: salt must be 64 hex characters", n + 1))?;
        Ok(Some(Reveal { address, salt }))
    }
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
mod fee_share_tests {
    use super::*;
    use zcash_transparent::address::TransparentAddress;
    use zyn_custody::payout::Payment;

    fn batch(amounts: &[u64]) -> (Vec<Payment>, Vec<u32>) {
        amounts
            .iter()
            .enumerate()
            .map(|(i, z)| (Payment::new(Destination::Transparent(TransparentAddress::PublicKeyHash([i as u8; 20])), *z), i as u32 + 10))
            .unzip()
    }

    fn zats(s: &Shared) -> Vec<u64> {
        s.pay.iter().map(|p| p.zatoshi).collect()
    }

    /// ZIP-317-shaped: 5,000 zat per output, change included.
    fn zip317(p: &[Payment]) -> Result<u64, String> {
        Ok(5_000 * (p.len() as u64 + 1))
    }

    /// §154.6 on Zcash: three exits share one fee, the odd zatoshi from the
    /// largest, and nobody carries more than `ceil(fee / n)`.
    #[test]
    fn the_fee_is_split_across_three_exits() {
        let (pay, cov) = batch(&[100_000, 300_000, 200_000]);
        let s = share_fee(pay, cov, |_| Ok::<_, String>(10_000)).unwrap();
        assert_eq!(s.fee, 10_000);
        assert_eq!(zats(&s), vec![100_000 - 3_333, 300_000 - 3_334, 200_000 - 3_333]);
        assert_eq!(s.covers, vec![10, 11, 12]);
        assert!(s.waiting.is_empty());
        // Destinations are untouched.
        assert_eq!(s.pay[1].to, batch(&[0, 0]).0[1].to);
    }

    /// The stall of the old rule: the whole fee came out of the first exit,
    /// and a first exit smaller than the fee stopped every exit behind it. Now
    /// it waits and the others are paid, with the fee learned again for them.
    #[test]
    fn a_tiny_first_exit_waits_while_the_others_are_paid() {
        let (pay, cov) = batch(&[3_000, 200_000, 300_000]);
        let mut probes = Vec::new();
        let s = share_fee(pay, cov, |p| {
            probes.push(p.len());
            zip317(p)
        })
        .unwrap();
        assert_eq!(probes, vec![3, 2], "built again without the exit that waits");
        assert_eq!(s.waiting, vec![10]);
        assert_eq!(s.covers, vec![11, 12]);
        assert_eq!(s.fee, 15_000);
        assert_eq!(zats(&s), vec![200_000 - 7_500, 300_000 - 7_500]);
    }

    /// Dropping one raises everyone else's share; the loop keeps going until
    /// the batch is stable, and an empty batch pays nothing without an error.
    #[test]
    fn a_batch_where_every_exit_is_too_small_pays_nothing() {
        let (pay, cov) = batch(&[4_000, 6_000, 9_000]);
        // n=3: 20,000 → share 6,667 drops 4,000 and 6,000; n=1: 10,000 drops 9,000.
        let s = share_fee(pay, cov, zip317).unwrap();
        assert!(s.pay.is_empty() && s.covers.is_empty());
        assert_eq!(s.waiting, vec![10, 11, 12]);
        // An exit exactly its share would leave nothing to send: it waits too.
        let (pay, cov) = batch(&[5_000, 5_001]);
        let s = share_fee(pay, cov, |p| Ok::<_, String>(if p.len() == 2 { 10_000 } else { 2_000 })).unwrap();
        assert_eq!((zats(&s), s.waiting, s.covers), (vec![3_001], vec![10], vec![11]));
    }

    /// What leaves the vault is what the ledger burned: the payouts plus the
    /// fee equal the exits taken, to the zatoshi, whatever the remainder.
    #[test]
    fn the_sum_paid_plus_the_fee_equals_the_exits_taken() {
        let cases: &[(&[u64], u64)] = &[
            (&[100_000, 100_000, 100_000], 10_000),
            (&[123_457, 999_999, 100_001, 100_001], 25_003),
            (&[1_000_000], 7),
            (&[50_000, 60_000, 70_000, 80_000, 90_000, 100_000, 110_000], 40_000),
            (&[2_000, 100_000, 3_000, 250_000], 20_001),
        ];
        for (amounts, fee) in cases {
            let (pay, cov) = batch(amounts);
            let s = share_fee(pay, cov, |_| Ok::<_, String>(*fee)).unwrap();
            let taken: u64 = s.covers.iter().map(|c| amounts[(*c - 10) as usize]).sum();
            let paid: u64 = s.pay.iter().map(|p| p.zatoshi).sum();
            assert_eq!(paid + s.fee, taken, "{amounts:?} fee {fee}");
            let share = fee.div_ceil(s.pay.len() as u64);
            for (p, c) in s.pay.iter().zip(&s.covers) {
                let gross = amounts[(*c - 10) as usize];
                assert!(p.zatoshi > 0 && gross - p.zatoshi <= share, "{amounts:?}: {gross} → {}", p.zatoshi);
            }
            // Every exit is either paid or waiting, never both or neither.
            let mut all: Vec<u32> = s.covers.iter().chain(&s.waiting).copied().collect();
            all.sort();
            assert_eq!(all, (10..10 + amounts.len() as u32).collect::<Vec<_>>());
        }
    }

    /// A build that fails is the caller's to handle (no notes yet: another
    /// pool), not a batch to shrink.
    #[test]
    fn a_failed_build_is_returned_as_is() {
        let (pay, cov) = batch(&[100_000]);
        assert_eq!(share_fee(pay, cov, |_| Err::<u64, _>("no notes")), Err("no notes"));
        // Nothing to pay never builds.
        let s = share_fee(Vec::new(), Vec::new(), |_| -> Result<u64, String> { panic!("built an empty batch") }).unwrap();
        assert!(s.pay.is_empty() && s.waiting.is_empty());
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use zcash_transparent::address::TransparentAddress;
    use zyn_custody::notes::NoteError;
    use zyn_custody::payout::PayoutError;

    fn batch(amounts: &[u64]) -> (Vec<Payment>, Vec<u32>) {
        amounts
            .iter()
            .enumerate()
            .map(|(i, z)| (Payment::new(Destination::Transparent(TransparentAddress::PublicKeyHash([i as u8; 20])), *z), i as u32))
            .unzip()
    }

    fn short() -> PayoutError {
        PayoutError::Notes(NoteError::Insufficient { held: 0, needed: 1 })
    }

    /// A fake builder over `notes`, spent in order: ZIP-317-shaped, 5,000 zat
    /// per action (the larger of spends and outputs, at least two), with a
    /// change output only when there is change. Returns the fee it built.
    fn build_from(notes: &[u64], p: &[Payment]) -> Result<u64, PayoutError> {
        let owed: u64 = p.iter().map(|x| x.zatoshi).sum();
        let fee = |spends: usize, outputs: usize| 5_000 * spends.max(outputs).max(2) as u64;
        for k in 1..=notes.len() {
            let held: u64 = notes[..k].iter().sum();
            if held == owed + fee(k, p.len()) {
                return Ok(fee(k, p.len()));
            }
            if held > owed + fee(k, p.len() + 1) {
                return Ok(fee(k, p.len() + 1));
            }
        }
        Err(short())
    }

    /// 120 exits ready: the first payout carries the first 50, in index order.
    #[test]
    fn a_batch_carries_at_most_fifty_exits() {
        let (pay, cov) = batch(&[100_000; 120]);
        let mut sizes = Vec::new();
        let b = price_batch(pay, cov, &mut 16, &mut Vec::new(), |p| { sizes.push(p.len()); Ok::<u64, PayoutError>(10_000) }, |f| *f).unwrap();
        let Batch::Ready { built, shared } = b else { panic!("{b:?}") };
        assert_eq!(built, 10_000);
        assert_eq!(shared.covers, (0..50).collect::<Vec<u32>>());
        assert!(sizes.iter().all(|n| *n == 50), "{sizes:?}");
    }

    /// 60 exits too small for their share, then 10 that can carry it: the
    /// dust is set aside and the 10 are paid this pass.
    #[test]
    fn dust_at_the_front_does_not_block_the_exits_behind_it() {
        let mut amounts = vec![1_000; 60];
        amounts.extend([100_000; 10]);
        let (pay, cov) = batch(&amounts);
        let zip317 = |p: &[Payment]| Ok::<u64, PayoutError>(5_000 * (p.len() as u64 + 1));
        let b = price_batch(pay, cov, &mut 16, &mut Vec::new(), zip317, |f| *f).unwrap();
        let Batch::Ready { shared, .. } = b else { panic!("{b:?}") };
        assert_eq!(shared.covers, (60..70).collect::<Vec<u32>>());
        assert_eq!(shared.fee, 55_000);
        let mut waiting = shared.waiting.clone();
        waiting.sort_unstable();
        assert_eq!(waiting, (0..60).collect::<Vec<u32>>());
    }

    /// 10,000 dust exits and 5 that can carry their share: the dust never
    /// reaches a build, the 5 are paid, and the builds stay within budget.
    #[test]
    fn dust_never_costs_a_build() {
        let mut amounts = vec![ZIP317_MARGINAL_FEE; 10_000];
        amounts.extend([100_000; 5]);
        let (pay, cov) = batch(&amounts);
        let mut builds = 0usize;
        let mut budget = MAX_BUILDS_PER_PASS;
        let b = price_batch(pay, cov, &mut budget, &mut Vec::new(), |p| {
            builds += 1;
            Ok::<u64, PayoutError>(5_000 * (p.len() as u64 + 1))
        }, |f| *f)
        .unwrap();
        let Batch::Ready { shared, .. } = b else { panic!("{b:?}") };
        assert_eq!(shared.covers, (10_000..10_005).collect::<Vec<u32>>());
        assert_eq!(shared.waiting.len(), 10_000);
        assert!(builds <= MAX_BUILDS_PER_PASS, "{builds}");
        assert_eq!(builds, 2, "one probe and the final build");
    }

    /// A fee that keeps rising spends the pass's budget and stops there.
    #[test]
    fn the_build_budget_ends_the_pass() {
        let (pay, cov) = batch(&[100_000; 50]);
        let mut builds = 0u64;
        let mut budget = MAX_BUILDS_PER_PASS;
        let b = price_batch(pay, cov, &mut budget, &mut Vec::new(), |_| {
            builds += 1;
            Ok::<u64, PayoutError>(1_000 * builds)
        }, |f| *f)
        .unwrap();
        assert!(matches!(b, Batch::BudgetSpent), "{b:?}");
        assert_eq!(builds, MAX_BUILDS_PER_PASS as u64);
        assert_eq!(budget, 0);
    }

    /// Notes enough for only some: halved until a prefix fits, and that
    /// prefix is paid.
    #[test]
    fn a_pool_short_of_notes_pays_a_smaller_prefix() {
        let (pay, cov) = batch(&[100_000; 50]);
        let held = 1_500_000;
        let b = price_batch(pay, cov, &mut 16, &mut Vec::new(), |p| {
            let owed: u64 = p.iter().map(|x| x.zatoshi).sum();
            if owed + 10_000 > held { Err(short()) } else { Ok(10_000) }
        }, |f| *f)
        .unwrap();
        let Batch::Ready { shared, .. } = b else { panic!("{b:?}") };
        assert_eq!(shared.covers, (0..12).collect::<Vec<u32>>(), "50, 25, then 12");
        // Not even one fits: nothing from this pool.
        let (pay, cov) = batch(&[100_000; 3]);
        let b = price_batch(pay, cov, &mut 16, &mut Vec::new(), |_| Err::<u64, _>(short()), |f| *f).unwrap();
        assert!(matches!(b, Batch::Nothing { shared: None, fee_unsettled: false }), "{b:?}");
        // A build error every exit causes: each is set aside, nothing is
        // paid, and the pass is not an error.
        let (pay, cov) = batch(&[100_000; 3]);
        let mut refused = Vec::new();
        let b = price_batch(pay, cov, &mut 16, &mut refused, |_| Err::<u64, _>(PayoutError::Build("no".into())), |f| *f).unwrap();
        assert!(matches!(b, Batch::Nothing { .. }), "{b:?}");
        assert_eq!(refused.iter().map(|r| r.0).collect::<Vec<u32>>(), vec![0, 1, 2]);
    }

    /// One exit the builder will not take (final review m5): set aside for
    /// the pass with its error, and the rest are paid; one further back, the
    /// exits before it are paid this pass.
    #[test]
    fn an_exit_the_builder_refuses_is_set_aside_and_the_rest_paid() {
        let refuse = |bad: u8| move |p: &[Payment]| {
            if p.iter().any(|x| x.to == Destination::Transparent(zcash_transparent::address::TransparentAddress::PublicKeyHash([bad; 20]))) {
                Err(PayoutError::Build("this output".into()))
            } else {
                Ok::<u64, PayoutError>(10_000)
            }
        };
        let (pay, cov) = batch(&[100_000; 20]);
        let mut refused = Vec::new();
        let mut budget = MAX_BUILDS_PER_PASS;
        let b = price_batch(pay, cov, &mut budget, &mut refused, refuse(0), |f| *f).unwrap();
        let Batch::Ready { shared, .. } = b else { panic!("{b:?}") };
        assert_eq!(shared.covers, (1..20).collect::<Vec<u32>>());
        assert_eq!(refused, vec![(0, "orchard refused to build: this output".to_string())]);
        assert!(budget > 0);
        let (pay, cov) = batch(&[100_000; 20]);
        let mut refused = Vec::new();
        let b = price_batch(pay, cov, &mut 16, &mut refused, refuse(7), |f| *f).unwrap();
        let Batch::Ready { shared, .. } = b else { panic!("{b:?}") };
        assert_eq!(shared.covers, (0..5).collect::<Vec<u32>>(), "20, 10, then the 5 before it");
    }

    /// The final build is at the reduced amounts. When it costs more than
    /// the shared fee, the shares are taken again for the built fee; once
    /// they cover it, the batch is ready.
    #[test]
    fn the_fee_is_shared_again_when_the_final_build_costs_more() {
        let (pay, cov) = batch(&[100_000, 100_000]);
        // Above 190,000 owed this builder charges 10,000; at or below, 15,000.
        let b = price_batch(pay, cov, &mut 16, &mut Vec::new(), |p| {
            let owed: u64 = p.iter().map(|x| x.zatoshi).sum();
            Ok::<u64, PayoutError>(if owed > 190_000 { 10_000 } else { 15_000 })
        }, |f| *f)
        .unwrap();
        let Batch::Ready { built, shared } = b else { panic!("{b:?}") };
        assert_eq!((built, shared.fee), (15_000, 15_000));
        assert_eq!(shared.pay.iter().map(|p| p.zatoshi).collect::<Vec<_>>(), vec![92_500, 92_500]);
    }

    /// A fee that depends on the output count and flips: at full amounts the
    /// batch needs two notes and a change output (15,000); at the shares for
    /// 15,000 one note pays it exactly with no change (10,000). A built fee
    /// below the shared one is accepted: the exits pay what was shared.
    #[test]
    fn a_built_fee_below_the_shared_one_is_accepted() {
        let notes = [195_000, 100_000];
        let (pay, cov) = batch(&[100_000, 100_000]);
        assert_eq!(build_from(&notes, &pay).unwrap(), 15_000);
        let b = price_batch(pay, cov, &mut 16, &mut Vec::new(), |p| build_from(&notes, p), |f| *f).unwrap();
        let Batch::Ready { built, shared } = b else { panic!("{b:?}") };
        assert_eq!((built, shared.fee), (10_000, 15_000));
        assert_eq!(shared.pay.iter().map(|p| p.zatoshi).collect::<Vec<_>>(), vec![92_500, 92_500]);
    }

    /// A builder whose fee flips between two values on every call still
    /// gets a batch out; one whose final build always costs more than any
    /// share settles on nothing, down to a single exit, and says so.
    #[test]
    fn a_flipping_fee_still_pays_and_a_rising_one_pays_nothing() {
        let (pay, cov) = batch(&[100_000; 4]);
        let mut calls = 0u64;
        let b = price_batch(pay, cov, &mut 16, &mut Vec::new(), |_| {
            calls += 1;
            Ok::<u64, PayoutError>(if calls % 2 == 1 { 10_000 } else { 20_000 })
        }, |f| *f)
        .unwrap();
        assert!(matches!(b, Batch::Ready { .. }), "{b:?}");
        let (pay, cov) = batch(&[100_000; 4]);
        let mut calls = 0u64;
        let b = price_batch(pay, cov, &mut 16, &mut Vec::new(), |_| {
            calls += 1;
            Ok::<u64, PayoutError>(1_000 * calls)
        }, |f| *f)
        .unwrap();
        assert!(matches!(b, Batch::Nothing { fee_unsettled: true, .. }), "{b:?}");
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
                expiry: Some(3_500_040),
            },
            InFlight {
                txid: "cd".repeat(32),
                covers: vec![11],
                expiry: None,
            },
        ];
        assert_eq!(decode_inflight(&encode_inflight(&v)), v);
        // A record written before the expiry was kept still loads, with none.
        assert_eq!(decode_inflight(&format!("{} 1,2\n", "ab".repeat(32))), vec![InFlight { txid: "ab".repeat(32), covers: vec![1, 2], expiry: None }]);
        assert!(decode_inflight(&format!("{} 1,2 soon\n", "ab".repeat(32))).is_empty(), "a bad expiry is not guessed");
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

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zyn-inflight-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("chain-212.exits-inflight")
    }

    /// Saved by rename, and read back the same; no temporary file is left.
    #[test]
    fn the_in_flight_file_round_trips_after_the_rename() {
        let path = scratch("rename");
        std::fs::write(&path, "old contents\n").unwrap();
        let v = vec![InFlight { txid: "ab".repeat(32), covers: vec![0, 3], expiry: None }, InFlight { txid: "cd".repeat(32), covers: vec![5], expiry: None }];
        save_inflight(&path, &v).unwrap();
        assert_eq!(decode_inflight(&std::fs::read_to_string(&path).unwrap()), v);
        assert!(!temp_beside(&path).exists());
        save_inflight(&path, &[]).unwrap();
        assert!(decode_inflight(&std::fs::read_to_string(&path).unwrap()).is_empty());
    }

    /// Every chain file in one directory gets its own temporary name.
    #[test]
    fn two_targets_in_one_dir_get_distinct_temp_paths() {
        let dir = Path::new("/data");
        let names = ["chain-212.exits-inflight", "chain-212.object-state", "chain-212.published"];
        let tmps: std::collections::BTreeSet<PathBuf> = names.iter().map(|n| temp_beside(&dir.join(n))).collect();
        assert_eq!(tmps.len(), 3);
        assert_eq!(temp_beside(&dir.join(names[0])), dir.join("chain-212.exits-inflight.tmp"));
    }

    /// Anchor riders are bounded as payouts are: dust waits, and at most 50
    /// ride, in index order.
    #[test]
    fn riders_skip_dust_and_take_at_most_fifty() {
        let reveals: Vec<Reveal> = (0..120u8)
            .map(|k| Reveal { address: Destination::Transparent(zcash_transparent::address::TransparentAddress::PublicKeyHash([k; 20])), salt: [k; 32] })
            .collect();
        let exits: Vec<objectvm::PendingExit> = reveals
            .iter()
            .enumerate()
            .map(|(i, r)| objectvm::PendingExit {
                asset: [0x7a; 32],
                amount: from_zatoshi(if i < 10 { ZIP317_MARGINAL_FEE } else { 100_000 }),
                destination: crate::settle::zcash_commitment(&r.address, &r.salt),
                since_epoch: 0,
                paid_by: None,
            })
            .collect();
        let riders = rider_set(&exits, &[0x7a; 32], &reveals);
        assert_eq!(riders.iter().map(|r| r.index).collect::<Vec<u32>>(), (10..60).collect::<Vec<u32>>());
    }

    /// A record that cannot be saved means no broadcast: the send is never
    /// called and nothing is left in memory as if it had been.
    #[test]
    fn a_failed_save_means_no_broadcast() {
        let path = std::env::temp_dir().join(format!("zyn-no-such-dir-{}", std::process::id())).join("x").join("inflight");
        let mut inflight = vec![InFlight { txid: "ab".repeat(32), covers: vec![1], expiry: None }];
        let mut sent = false;
        let r = record_then_send(&mut inflight, &path, InFlight { txid: "cd".repeat(32), covers: vec![2], expiry: None }, || {
            sent = true;
            Ok("cd".repeat(32))
        });
        assert!(r.unwrap_err().contains("not broadcast"));
        assert!(!sent);
        assert_eq!(inflight.len(), 1);
    }

    /// Saved before the send; kept after a send that may have reached the
    /// node; dropped after the node refused it.
    #[test]
    fn the_record_comes_before_the_send() {
        let path = scratch("send");
        let tx = "cd".repeat(32);
        let mut inflight = Vec::new();
        let r = record_then_send(&mut inflight, &path, InFlight { txid: tx.clone(), covers: vec![2], expiry: Some(500) }, || {
            // On disk already when the broadcast happens.
            assert_eq!(decode_inflight(&std::fs::read_to_string(&path).unwrap()).len(), 1);
            Ok(tx.clone())
        });
        assert_eq!(r.unwrap(), tx);
        assert_eq!(inflight, vec![InFlight { txid: tx.clone(), covers: vec![2], expiry: Some(500) }]);

        let mut inflight = Vec::new();
        let r = record_then_send(&mut inflight, &path, InFlight { txid: tx.clone(), covers: vec![2], expiry: Some(500) }, || {
            Err(zyn_custody::zebra::RpcError::Io(std::io::Error::other("timed out")))
        });
        assert!(r.is_err());
        assert_eq!(inflight.len(), 1, "it may have reached the node");
        assert_eq!(decode_inflight(&std::fs::read_to_string(&path).unwrap()).len(), 1);

        let mut inflight = Vec::new();
        let r = record_then_send(&mut inflight, &path, InFlight { txid: tx.clone(), covers: vec![2], expiry: Some(500) }, || {
            Err(zyn_custody::zebra::RpcError::Node("bad-txns".into()))
        });
        assert!(r.unwrap_err().contains("refused"));
        assert!(inflight.is_empty());
        assert!(decode_inflight(&std::fs::read_to_string(&path).unwrap()).is_empty());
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
        let flight = vec![InFlight { txid: tx.clone(), covers: vec![0], expiry: None }];
        let owed = vec![objectvm::PendingExit { asset: [0x7a; 32], amount: from_zatoshi(3), destination: [1; 32], since_epoch: 1, paid_by: None }];
        let deep = |_: &str| Ok(Some(10));

        // Shallow: kept, nothing to record.
        let (keep, ops) = follow(&flight, &owed, 3, None, |_: &str| Ok(Some(1))).unwrap();
        assert_eq!((keep.len(), ops.len()), (1, 0));
        // Buried: the settlement is offered, and the payment is still kept —
        // the ledger has not recorded it yet.
        let (keep, ops) = follow(&flight, &owed, 3, None, deep).unwrap();
        assert_eq!(keep, flight, "kept until recorded, so nothing pays the exit again");
        assert_eq!(ops, vec![settled(0, [0xAB; 32])]);
        // Offered again on a later pass (a failed pass or a restart in between).
        assert_eq!(follow(&flight, &owed, 3, None, deep).unwrap().1.len(), 1);
        // Recorded: it leaves, and nothing more is offered.
        let mut paid = owed.clone();
        paid[0].paid_by = Some([0xAB; 32]);
        let (keep, ops) = follow(&flight, &paid, 3, None, deep).unwrap();
        assert!(keep.is_empty() && ops.is_empty());
    }

    /// A payment Zcash does not know whose expiry is more than the
    /// confirmation depth under the tip can never be mined: it leaves, and
    /// its exits are payable again. One that was mined is followed to its
    /// confirmations whatever the tip; one not yet past expiry plus depth,
    /// and one with no expiry, wait as before.
    #[test]
    fn a_payment_that_expired_unmined_is_dropped() {
        let tx = "ab".repeat(32);
        let flight = vec![InFlight { txid: tx.clone(), covers: vec![0], expiry: Some(1_000) }];
        let owed = vec![objectvm::PendingExit { asset: [0x7a; 32], amount: from_zatoshi(3), destination: [1; 32], since_epoch: 1, paid_by: None }];
        let unknown = |_: &str| Ok(None);
        // Expired and unmined: dropped, nothing settled.
        let (keep, ops) = follow(&flight, &owed, 3, Some(1_004), unknown).unwrap();
        assert!(keep.is_empty() && ops.is_empty());
        // Not yet past expiry plus the depth, or the tip unknown: kept.
        assert_eq!(follow(&flight, &owed, 3, Some(1_003), unknown).unwrap().0, flight);
        assert_eq!(follow(&flight, &owed, 3, None, unknown).unwrap().0, flight);
        // Mined: kept and followed to its confirmations, long past expiry.
        let (keep, ops) = follow(&flight, &owed, 3, Some(9_999), |_: &str| Ok(Some(1))).unwrap();
        assert_eq!((keep, ops.len()), (flight.clone(), 0));
        let (keep, ops) = follow(&flight, &owed, 3, Some(9_999), |_: &str| Ok(Some(3))).unwrap();
        assert_eq!((keep, ops), (flight.clone(), vec![settled(0, [0xAB; 32])]));
        // No expiry (an anchor's payment, or an older record): never dropped.
        let old = vec![InFlight { expiry: None, ..flight[0].clone() }];
        assert_eq!(follow(&old, &owed, 3, Some(9_999), unknown).unwrap().0, old);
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

    /// A final line with no newline that does not parse was a write that
    /// never finished: skipped, and the rest loads. A whole final line with
    /// no newline still loads; a bad line anywhere else is still an error.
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

    /// An empty file is a valid state: no reveals filed yet.
    #[test]
    fn an_empty_file_is_no_reveals() {
        assert!(load_reveals(&write("# nothing yet\n"), Network::TestNetwork)
            .unwrap()
            .is_empty());
    }
}
