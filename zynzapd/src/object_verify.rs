//! Checking an object ledger's published root without trusting the operator.
//!
//! The sequencer says a root. Given the intents it published, this rebuilds
//! that root and says whether the two agree. It is the argument behind
//! "settled in batches on Zcash": a claim anyone can re-derive from data the
//! operator does not control, rather than a number they are asked to believe.
//!
//! Kept in the library rather than inside the replica binary so it can be
//! tested against a journal built here — and so a wallet, a store, or anyone
//! else can run the same check without running a replica.

use objectvm::{Limits, ObjectVm, Receipt};
use zyn::journal::read_epoch;
use zyn_vm::spec::MicrochainVm;

/// What verifying one epoch concluded.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// Replayed to the root the chain published, and the epoch was sealed.
    Verified { root: [u8; 32] },
    /// The chain says one thing and its own published intents say another.
    ///
    /// Not a retry. A replica that re-fetched and moved on would be a replica
    /// that verifies nothing.
    Disagrees { why: String },
    /// Something needed to check it is not there yet — this replica's Zcash
    /// node is behind, or did not answer. Nothing was applied; try again.
    NotYet { why: String },
}

/// The I/O limit an object ledger runs with unless its operator set
/// `ZYN_MAX_IO`. It is part of the state root, so a verifier that assumes
/// another one disagrees with an honest chain.
pub const DEFAULT_MAX_IO: u32 = 16;

/// Replay one sealed epoch's journal into `vm`, and return the root its seal
/// committed — the checkpoint root, taken before the seal advances the epoch,
/// which is the root an anchor carries.
///
/// Refuses an epoch whose last record is not a seal before replaying anything:
/// an epoch the operator could still be adding to commits to nothing. Seals
/// are replayed with everything else — a seal advances the epoch and is part
/// of what the next root commits to. Every record is applied at the sequence
/// number the journal gives it, and a gap is refused: the VM numbers its
/// objects by it, so a missing intent is a different history.
///
/// Every record's authorization is checked against the state it applies to,
/// as the sequencer checked it: signatures, expiry, and that they cover every
/// account the intent names. Without that a replica certifies whatever the
/// sequencer applied, a holder's intent in an operator envelope included,
/// because the root does not say who signed (LF-3).
pub fn replay_epoch(raw: &[u8], vm: &mut ObjectVm, seq: &mut u64) -> Result<[u8; 32], String> {
    replay_epoch_collecting(raw, vm, seq, &mut Vec::new())
}

/// [`replay_epoch`], noting each Zcash clock post the ledger accepted.
fn replay_epoch_collecting(
    raw: &[u8],
    vm: &mut ObjectVm,
    seq: &mut u64,
    clock: &mut Vec<(u32, [u8; 32])>,
) -> Result<[u8; 32], String> {
    replay_epoch_observed(raw, vm, seq, &mut |_, op, receipts| {
        for r in receipts {
            if let (Receipt::DaoClock { .. }, objectvm::Op::DaoClock { height, hash, .. }) = (r, op) {
                clock.push((*height, *hash));
            }
        }
    })
}

/// [`replay_epoch`], handing every applied record to `observe` as
/// `(seq, intent, receipts)` — what a standby needs to rebuild the files a
/// sequencer keeps beside its state (the published log, the sealed epochs),
/// from exactly the replay a replica runs (§32.8).
pub fn replay_epoch_observed(
    raw: &[u8],
    vm: &mut ObjectVm,
    seq: &mut u64,
    observe: &mut dyn FnMut(u64, &objectvm::Op, &[Receipt]),
) -> Result<[u8; 32], String> {
    let f = read_epoch(raw).map_err(|e| format!("the journal does not parse: {e:?}"))?;
    match f.records.last() {
        None => return Err("the epoch is empty".into()),
        Some((_, bytes)) => match zyn_vm::verify::decode_committed_intent::<ObjectVm>(bytes) {
            Ok(op) if <ObjectVm as MicrochainVm>::is_seal(&op) => {}
            Ok(_) => return Err("the last record is not a seal, so the epoch was never closed".into()),
            Err(e) => return Err(format!("the last record is not an authorized intent: {e:?}")),
        },
    }
    let mut committed = None;
    for (at, bytes) in &f.records {
        if *at != *seq + 1 {
            return Err(format!("the journal jumps from seq {} to {at}", *seq));
        }
        let op = zyn_vm::verify::decode_authorized::<ObjectVm>(bytes, vm)
            .map_err(|e| format!("seq {at} does not verify: {e:?}"))?
            .into_intent();
        *seq = *at;
        let receipts = vm.apply_committed(*at, &op, bytes);
        for r in &receipts {
            if let Receipt::Sealed(cp) = r {
                committed = Some(cp.state_root);
            }
        }
        observe(*at, &op, &receipts);
    }
    committed.ok_or_else(|| "the seal was refused, so the epoch never closed".into())
}

/// How far past a replica's own Zcash tip a clock post may be and still be
/// "not yet" while that node says it is synced. The node posts 10 blocks under
/// its tip, so this is about two hours (75 s blocks) of slack.
pub const CLOCK_LEAD_ALLOWED: u64 = 100;

/// How far a replica's Zcash node may be under the height it believes the
/// network has reached and still count as synced. Behind by more, a post past
/// its tip is its own lag, never a jumped clock (audit M3).
pub const SYNCED_WITHIN: u64 = 10;

/// What a replica asks its Zcash node about clock posts. A trait so the whole
/// check can be exercised without a node.
pub trait ZcashView {
    /// Its own tip, and the height it believes the network has reached.
    fn heights(&self) -> Result<(u64, u64), String>;
    /// The hash of the block at `height`, as Zcash prints it.
    fn hash_at(&self, height: u64) -> Result<[u8; 32], String>;
}

impl ZcashView for zyn_custody::zebra::Zebra {
    fn heights(&self) -> Result<(u64, u64), String> {
        self.chain_info().map(|i| (i.blocks, i.estimated)).map_err(|e| format!("{e:?}"))
    }
    fn hash_at(&self, height: u64) -> Result<[u8; 32], String> {
        self.block_hash(height).map_err(|e| format!("{e:?}"))
    }
}

/// A replica's clock checking across passes: posts already held to Zcash,
/// which are not asked about again, and a height under which posts are not
/// checked (`ZYN_CLOCK_FROM`, for history a human has looked at).
#[derive(Clone, Debug, Default)]
pub struct ClockState {
    pub from: u32,
    pub checked: std::collections::BTreeSet<(u32, [u8; 32])>,
}

/// What holding clock posts to a Zcash node concluded.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Clock {
    Agrees,
    /// Just past this node's tip, or the node could not answer. Not
    /// certified, and not a disagreement: the replica's own node may be
    /// behind.
    NotYet { why: String },
    /// A height whose block has another hash, or one too far past this
    /// node's tip for its lag to explain. A clock jumped or invented, which
    /// closes DAO windows early (LF-7).
    Wrong { why: String },
}

/// Hold each post to a Zcash node whose tip is `tip` and which answers
/// `hash_at`. Past the tip by more than [`CLOCK_LEAD_ALLOWED`] is a jumped
/// clock only when the node is `synced`; otherwise it is the node's lag.
pub fn check_clock(
    posts: &[(u32, [u8; 32])],
    tip: u64,
    synced: bool,
    mut hash_at: impl FnMut(u64) -> Result<[u8; 32], String>,
) -> Clock {
    for &(height, hash) in posts {
        let at = u64::from(height);
        if synced && at > tip.saturating_add(CLOCK_LEAD_ALLOWED) {
            return Clock::Wrong {
                why: format!(
                    "a Zcash clock post at height {at} is {} blocks past this node's tip {tip}; \
                     check this node is synced, then treat it as a clock jumped ahead",
                    at - tip
                ),
            };
        }
        if at > tip {
            return Clock::NotYet { why: format!("a Zcash clock post at height {at} is past this node's tip {tip}") };
        }
        match hash_at(at) {
            Err(e) => return Clock::NotYet { why: format!("cannot read Zcash block {at}: {e}") },
            Ok(h) if h != hash => {
                return Clock::Wrong {
                    why: format!(
                        "the Zcash clock post at height {at} names block {} and Zcash has {}",
                        hex(&hash),
                        hex(&h)
                    ),
                }
            }
            Ok(_) => {}
        }
    }
    Clock::Agrees
}

/// [`verify_anchor`], and every Zcash clock post the ledger accepted in those
/// epochs held to this replica's own Zcash node (LF-7).
///
/// Replays into a copy, so a post that cannot be checked yet leaves `vm` and
/// `seq` where they were for the next try. Only accepted posts are checked: a
/// refused one changed nothing (audit M2). Posts already checked in an
/// earlier pass, or under `clock.from`, are not asked about again.
pub fn verify_anchor_clocked(
    epochs: &[Vec<u8>],
    expected: &[u8; 32],
    vm: &mut ObjectVm,
    seq: &mut u64,
    zcash: &dyn ZcashView,
    clock: &mut ClockState,
) -> Verdict {
    let (mut trial, mut trial_seq) = (vm.clone(), *seq);
    let mut posts = Vec::new();
    let verdict = verify_anchor_collecting(epochs, expected, &mut trial, &mut trial_seq, &mut posts);
    if !matches!(verdict, Verdict::Verified { .. }) {
        return verdict;
    }
    let todo: Vec<_> = posts
        .into_iter()
        .filter(|p| p.0 >= clock.from && !clock.checked.contains(p))
        .collect();
    if !todo.is_empty() {
        let (tip, network) = match zcash.heights() {
            Ok(h) => h,
            Err(e) => return Verdict::NotYet { why: format!("cannot read this replica's Zcash node: {e}") },
        };
        let synced = network.saturating_sub(tip) <= SYNCED_WITHIN;
        match check_clock(&todo, tip, synced, |h| zcash.hash_at(h)) {
            Clock::Agrees => clock.checked.extend(todo),
            Clock::NotYet { why } => return Verdict::NotYet { why },
            Clock::Wrong { why } => return Verdict::Disagrees { why },
        }
    }
    *vm = trial;
    *seq = trial_seq;
    verdict
}

/// Replay every epoch one anchor covers, in order, and check the root it
/// reaches against the one the anchor committed.
///
/// An anchor is daily and a seal is every minute or so, so one anchor covers
/// many epochs. Only the last epoch's root is anchored; the others are checked
/// for being sealed and are what gets the state to that root.
pub fn verify_anchor(
    epochs: &[Vec<u8>],
    expected: &[u8; 32],
    vm: &mut ObjectVm,
    seq: &mut u64,
) -> Verdict {
    verify_anchor_collecting(epochs, expected, vm, seq, &mut Vec::new())
}

fn verify_anchor_collecting(
    epochs: &[Vec<u8>],
    expected: &[u8; 32],
    vm: &mut ObjectVm,
    seq: &mut u64,
    clock: &mut Vec<(u32, [u8; 32])>,
) -> Verdict {
    if epochs.is_empty() {
        return Verdict::Disagrees {
            why: "an anchor that covers no epochs".into(),
        };
    }
    let mut got = [0u8; 32];
    for (i, raw) in epochs.iter().enumerate() {
        match replay_epoch_collecting(raw, vm, seq, clock) {
            Ok(root) => got = root,
            Err(why) => {
                return Verdict::Disagrees {
                    why: format!("covered epoch #{i}: {why}"),
                }
            }
        }
    }
    if got != *expected {
        return Verdict::Disagrees {
            why: format!(
                "replaying the published intents gives root {} and the chain published {}",
                hex(&got),
                hex(expected)
            ),
        };
    }
    Verdict::Verified { root: got }
}

/// [`verify_anchor`] for an anchor covering a single epoch.
pub fn verify_epoch(
    raw: &[u8],
    expected: &[u8; 32],
    vm: &mut ObjectVm,
    seq: &mut u64,
) -> Verdict {
    verify_anchor(&[raw.to_vec()], expected, vm, seq)
}

/// Open a journal file fetched from a mirror.
///
/// Sealed files are opened with the DA key under the label derived from their
/// path, so a file moved to another epoch's directory does not open. A sealed
/// file with no key is an honest "cannot check" rather than a disagreement:
/// the chain may be fine and this verifier simply is not one of those allowed
/// to read it.
pub fn open_journal(
    bytes: Vec<u8>,
    rel: &str,
    chain: u32,
    key: Option<&[u8; 32]>,
) -> Result<Vec<u8>, String> {
    if !crate::dacrypt::is_sealed(&bytes) {
        return Ok(bytes);
    }
    let Some(k) = key else {
        return Err("the journal is sealed and this verifier holds no DA key".into());
    };
    crate::dacrypt::open(k, chain, &crate::dacrypt::label_for(rel), &bytes)
}

/// A fresh verifier for `chain`.
///
/// Replay starts at genesis every time, deliberately: a replica that trusted
/// its own previous state would be trusting the conclusion it is supposed to
/// be re-deriving.
pub fn fresh(chain: u32, max_io: u32) -> ObjectVm {
    ObjectVm::genesis(chain, Limits { max_io })
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

// ---------------------------------------------------------------------------
// The third claim: Zcash carries it.
// ---------------------------------------------------------------------------

/// What checking an anchor against Zcash concluded.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum OnChain {
    /// A Zcash transaction at this height carries exactly this anchor.
    Carried { height: u64 },
    /// The transaction exists and does not say what the chain claims, or no
    /// transaction carrying this anchor was found in the range searched.
    Missing { why: String },
}

/// Is the anchor the index names really on Zcash?
///
/// This is what makes the replay claim expensive to lie about. Replaying
/// intents proves the operator applied the rules they published; it says
/// nothing about *when*, and nothing stops them republishing a different
/// history tomorrow. An anchor buried in Zcash does: rewriting it means
/// rewriting Zcash.
///
/// Needs the vault's **viewing** key, which finds notes and cannot spend one.
/// A replica holding it can read the vault's own anchors and nothing else of
/// consequence — the same posture the AMM's replica runs in.
///
/// Searched around the height the index claims rather than at it exactly: the
/// index records the height the settler saw a confirmation at, and a reorg can
/// move a transaction by a block or two without making it a different anchor.
pub fn anchor_on_zcash(
    scanner: &zyn_custody::shielded::Scanner,
    zebra: &zyn_custody::zebra::Zebra,
    chain: u32,
    entry: &crate::publish::IndexEntry,
    slack: u64,
) -> OnChain {
    let from = entry.height.saturating_sub(slack);
    let to = entry.height.saturating_add(slack);
    let (_, sightings) = match scanner.anchors(zebra, from, to) {
        Ok(v) => v,
        Err(e) => {
            return OnChain::Missing {
                why: format!("cannot read Zcash {from}..={to}: {e:?}"),
            }
        }
    };
    anchor_in(&sightings, chain, entry, from, to)
}

/// What the vault's anchor sightings between `from` and `to` say about the
/// anchor `entry` names.
///
/// Every sighting for the epoch counts, not the first (LF-4), so the answer
/// does not depend on which was mined first. An anchor's id is a hash of what
/// it commits to, so an honest vault sends one id per epoch, and another id
/// beside the chain's is a disagreement. It is either two signed histories
/// or an output built by someone holding the vault's viewing key (the
/// outgoing key comes from it); a sighting cannot say which, and both need a
/// human, so the replica stops rather than passing it.
pub fn anchor_in(
    sightings: &[zyn_custody::shielded::AnchorSighting],
    chain: u32,
    entry: &crate::publish::IndexEntry,
    from: u64,
    to: u64,
) -> OnChain {
    let mut carried = None;
    let mut other = None;
    for s in sightings {
        let Some((seen_chain, seen_epoch, seen_id)) = zyn::anchor::Anchor::parse_memo(&s.memo)
        else {
            continue;
        };
        if seen_chain != chain || seen_epoch != entry.epoch {
            continue;
        }
        // The anchor id is a hash over the whole anchor, and the anchor
        // commits to the state root — so matching it ties the root this
        // replica just recomputed to a transaction in a Zcash block.
        if seen_id == entry.anchor_id {
            carried.get_or_insert(s.height);
        } else {
            other.get_or_insert(seen_id);
        }
    }
    match (carried, other) {
        (Some(_), Some(seen)) => OnChain::Missing {
            why: format!(
                "two anchors for epoch {}: {} and the chain's {}. Either the custodians signed two \
                 histories or someone holding the vault's viewing key built one; compare the anchor \
                 transactions' spends",
                entry.epoch,
                hex(&seen),
                hex(&entry.anchor_id)
            ),
        },
        (None, Some(seen)) => OnChain::Missing {
            why: format!(
                "Zcash carries anchor {} for epoch {} and the chain published {}",
                hex(&seen),
                entry.epoch,
                hex(&entry.anchor_id)
            ),
        },
        (Some(height), None) => OnChain::Carried { height },
        (None, None) => OnChain::Missing {
            why: format!(
                "no anchor for epoch {} found on Zcash in {from}..={to}",
                entry.epoch
            ),
        },
    }
}
