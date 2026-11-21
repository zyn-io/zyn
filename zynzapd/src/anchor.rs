//! Carrying an anchor to Zcash: a self-send with the root in the memo.
//!
//! An exit and an anchor are the same transaction with one field different
//! (`DECISIONS`, the revised anchoring plan): the vault pays *itself* the fee
//! floor, and the memo carries `zyn::anchor::Anchor::memo()`. So this module
//! builds nothing new — it drives `zyn_custody::payout` exactly as
//! `settle::ZcashSettler` does, and keeps its own ledger of what is in flight.
//!
//! # Acceptance moves to confirmation
//!
//! Before this module an anchor was accepted the moment it was built, into a
//! ledger only the sequencer could see. Now the node **proposes** an anchor,
//! this settler broadcasts it, and only when Zebra reports it at depth does
//! the node **confirm** it — which is when the epoch's deposits are released.
//! Until then nothing is final, which is the honest state of affairs.
//!
//! # Failure posture
//!
//! Fail toward anchoring nothing, never toward anchoring twice. One anchor is
//! in flight at a time. A transaction unseen past its expiry is abandoned and
//! the *same* anchor (same id — the proposal did not change) is rebuilt and
//! rebroadcast; the two cannot both land because the second is built after
//! the first is dead.

use std::path::{Path, PathBuf};

use orchard::bundle::BundleVersion;
use orchard::circuit::ProvingKey;
use orchard::keys::{FullViewingKey, Scope};
use orchard::ValuePool;
use zcash_protocol::consensus::Network;
use zyn::anchor::Anchor;
use zyn::node::ConfirmError;
use zyn_custody::ceremony::{Identifier as ZcashId, VaultKeys as ZcashKeys};
use zyn_custody::memo::MEMO_FIELD;
use zyn_custody::payout::{self, Destination, Payment};
use zyn_custody::shielded::PoolStores;
use zyn_custody::zebra::Zebra;

use std::sync::{Arc, Mutex};
use zyn::node::Node;
use zyn_vm::spec::MicrochainVm;

/// A node the settler drives, whatever state machine it runs.
type SharedOf<V> = Arc<Mutex<Node<V>>>;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
use crate::settle::{Entry, Ledger, Status};

/// The ledger file name suffix, beside the per-asset settlement ledgers.
pub const LEDGER_NAME: &str = "anchors";

/// How many recent confirmations to re-examine for a reorg each pass. A reorg
/// reaches a bounded distance back; the ledger does not, so this cannot be
/// "all of them".
const REORG_WATCH: usize = 32;

/// The value an anchor self-send carries: the ZIP-317 floor for its two
/// logical actions. It comes back to the vault as a note; only the fee leaves.
pub const ANCHOR_ZATOSHI: u64 = 10_000;

/// The chain as this module needs it. `Zebra` implements it; tests fake it.
pub trait Chain {
    fn tip(&self) -> Result<u64, String>;
    /// `None` if the node does not know the transaction.
    fn confirmations(&self, txid: &str) -> Result<Option<u64>, String>;
    fn broadcast(&self, hex: &str) -> Result<String, String>;
}

impl Chain for Zebra {
    fn tip(&self) -> Result<u64, String> {
        self.block_count().map_err(|e| e.to_string())
    }
    fn confirmations(&self, txid: &str) -> Result<Option<u64>, String> {
        Zebra::confirmations(self, txid).map_err(|e| e.to_string())
    }
    fn broadcast(&self, hex: &str) -> Result<String, String> {
        self.send_raw_transaction(hex).map_err(|e| e.to_string())
    }
}

/// A signed anchor transaction, ready to send.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Built {
    pub txid: String,
    pub bytes: Vec<u8>,
    /// Height from which it is invalid.
    pub expiry: u64,
    pub pool: ValuePool,
    /// Note positions it spends, forgotten once it is final.
    pub spent: Vec<u64>,
    /// Ledger indices of the exits this transaction also pays (riders).
    pub carried: Vec<u32>,
}

/// A ZEC exit ready to pay, offered to the next anchor so one transaction
/// carries both (§159): the exit's payout and the anchor's self-send share a
/// fee, which the exit pays as it would alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Rider {
    pub to: Destination,
    pub zatoshi: u64,
    /// The exit's ledger index.
    pub index: u32,
    /// The salt of the reveal that opens its destination commitment: what a
    /// custodian checks the payment against (CU-1 round 2).
    pub salt: [u8; 32],
}

/// Turns an anchor into a transaction. The real one proves and threshold-signs;
/// a test's returns fixed bytes.
pub trait Builder {
    /// `riders`: exits to pay in the same transaction, the fee taken from the
    /// first; those the bundle cannot pay are left out of `Built::carried`.
    fn build(&mut self, anchor: &Anchor, tip: u64, riders: &[Rider]) -> Result<Built, String>;
    /// The transaction is final: its spent notes are gone from the chain.
    fn settled(&mut self, pool: ValuePool, spent: &[u64]);
    /// Whether the vault's fee reserve can pay an anchor that carries no
    /// exit. Asked before proposing one (§164), so a short reserve is a wait,
    /// not a failure every pass.
    fn reserve(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The 512-byte memo field for an anchor: the anchor memo, zero-padded.
pub fn anchor_memo_field(a: &Anchor) -> [u8; MEMO_FIELD] {
    let mut out = [0u8; MEMO_FIELD];
    let m = a.memo();
    out[..m.len()].copy_from_slice(&m);
    out
}

/// The real builder: the vault's notes, its viewing key, and enough shares.
pub struct ZcashBuilder {
    network: Network,
    shares: Vec<(ZcashId, ZcashKeys)>,
    /// The group's public package — for the coordinator, whether it holds
    /// shares or drives custodians. Aggregation and the group key come from it.
    public: zyn_custody::custody_net::ZcashPublicPackage,
    /// When set, sign through these custodians rather than local shares. The
    /// box then holds no secret share.
    custodians: Option<Vec<String>>,
    threshold: u16,
    fvk: FullViewingKey,
    notes: PoolStores,
    /// To check the tree's root against the node before witnessing on it.
    zebra: Zebra,
    /// Re-seeds and re-walks the trees when they diverge from the node.
    scanner: zyn_custody::shielded::Scanner,
    /// Blocks behind the tip the trees stop at.
    tree_lag: u64,
    /// Built once per bundle version; seconds and hundreds of megabytes.
    proving: Option<(BundleVersion, ProvingKey)>,
    /// Zatoshi the vault holds for other people — issued ZEC, exits owed,
    /// deposits waiting for their account — kept current by the node. When
    /// set, no anchor is built whose fee would come out of it.
    backing_floor: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    /// CU-1 round 2: the replicas' attestations, carried to the custodians.
    attest: Option<crate::exit_attest::Source>,
    /// The anchors since the custodians' base, for the fence.
    lineage: Option<Lineage>,
}

/// What an anchor may cost in fees, generously: ZIP-317 for one spend and two
/// outputs is well under this.
pub const ANCHOR_FEE_ALLOWANCE: u64 = 20_000;

/// Whether the vault can pay an anchor's fee from its own money.
///
/// Anchors pay the vault back to itself, so each one costs only its fee — but
/// a fee is still ZEC leaving the vault, and a vault holding exactly what it
/// owes holders has none of its own to spend. The difference is the operator's
/// fee reserve, topped up with the all-zero memo; without it, the fee would
/// come out of somebody's backing.
pub fn covers_backing(held: u64, owed: u64) -> Result<(), String> {
    if held >= owed.saturating_add(ANCHOR_FEE_ALLOWANCE) {
        return Ok(());
    }
    Err(format!(
        "anchoring paused: the vault holds {held} zat and owes holders {owed}, so an anchor's fee \
         would come out of their backing — top up the fee reserve (memo ZYN1: and 64 zeros) \
         by at least {} zat",
        owed.saturating_add(ANCHOR_FEE_ALLOWANCE).saturating_sub(held)
    ))
}

/// Builds the anchor lineage sent with an anchor's spend request: the anchors
/// since the custodians' base, and the one being built, with its term
/// signature.
pub type Lineage = Box<dyn Fn(&Anchor) -> zyn_custody::exit_evidence::AnchorEvidence + Send>;

impl ZcashBuilder {
    /// Where the replicas' attestations come from (CU-1 round 2).
    pub fn with_attestations(mut self, source: crate::exit_attest::Source) -> Self {
        self.attest = Some(source);
        self
    }

    /// How the anchor lineage is read.
    pub fn with_lineage(mut self, lineage: Lineage) -> Self {
        self.lineage = Some(lineage);
        self
    }

    /// Refuse any anchor that would spend below `floor` (see
    /// [`covers_backing`]).
    pub fn with_backing_floor(mut self, floor: std::sync::Arc<std::sync::atomic::AtomicU64>) -> Self {
        self.backing_floor = Some(floor);
        self
    }

    pub fn new(
        network: Network,
        shares: Vec<(ZcashId, ZcashKeys)>,
        threshold: u16,
        fvk: FullViewingKey,
        notes: PoolStores,
        zebra: Zebra,
        from_height: u64,
        tree_lag: u64,
        attributions: std::collections::BTreeMap<[u8; 32], zyn_vm::spec::AccountId>,
        public: zyn_custody::custody_net::ZcashPublicPackage,
        custodians: Option<Vec<String>>,
    ) -> Result<ZcashBuilder, String> {
        // Local mode needs a quorum of shares; remote mode needs none — the
        // custodians hold them, and the box holds only the public package.
        if custodians.is_none() && shares.len() < usize::from(threshold) {
            return Err(format!(
                "{} share(s) loaded, {} needed to sign anchors",
                shares.len(),
                threshold
            ));
        }
        let group = *public.verifying_key();
        let ak_matches = zyn_custody::ceremony::orchard_viewing_key(&group, [0u8; 32], [0u8; 32])
            .map(|k| k.to_bytes()[..32] == fvk.to_bytes()[..32])
            .unwrap_or(false);
        if !ak_matches {
            return Err("the vault's viewing key is not the threshold key's — see ceremony::orchard_viewing_key".into());
        }
        if let Some(c) = &custodians {
            eprintln!("zynzapd: anchors signed by {} custodian(s), threshold {} — this box holds no share", c.len(), threshold);
        }
        let scanner = zyn_custody::shielded::Scanner::new(
            zyn_custody::shielded::VaultKeys::from_full_viewing_key(fvk.clone()),
            from_height,
            200,
        )
        .with_notes(notes.clone())
        .with_tree_lag(tree_lag)
        .with_attributions(attributions);
        Ok(ZcashBuilder {
            network,
            shares,
            public,
            custodians,
            threshold,
            fvk,
            notes,
            zebra,
            scanner,
            tree_lag,
            proving: None,
            backing_floor: None,
            attest: None,
            lineage: None,
        })
    }

    /// The tree must name a root the node has, or the witness is worthless.
    /// A tree that appended a block the chain later dropped fails here, in
    /// one line, instead of in a transaction refused until it expires.
    fn tree_matches_node(&self, pool: ValuePool) -> Result<(), String> {
        let (root, at) = {
            let store = self
                .notes
                .of(pool)
                .lock()
                .map_err(|_| "note store poisoned".to_string())?;
            let Some(at) = store.synced_to() else {
                return Ok(());
            };
            (store.root_bytes(), at)
        };
        let ts = self
            .zebra
            .tree_state_of(at, pool)
            .map_err(|e| format!("z_gettreestate {}: {}", at, e))?;
        if root == Some(ts.final_root) {
            return Ok(());
        }
        // Diverged. Heal in place: re-seed from the node's frontier and walk
        // the blocks again, then say what was wrong in numbers a human can
        // act on — a count mismatch is a block fed twice or skipped; equal
        // counts with different roots is a reorganised or misordered block.
        let tip = self.zebra.block_count().map_err(|e| e.to_string())?;
        let to = tip.saturating_sub(self.tree_lag);
        // The numbers first, so a re-walk that fails still leaves the evidence.
        let (appended, node_count) = {
            let store = self
                .notes
                .of(pool)
                .lock()
                .map_err(|_| "note store poisoned".to_string())?;
            let node_count = zyn_custody::notes::NoteStore::from_frontier(&ts.final_state, at)
                .map(|s| s.appended())
                .unwrap_or(0);
            (store.appended(), node_count)
        };
        eprintln!(
            "zynzapd: {:?} note tree at {} does not match the node: tree appended {} commitments, node has {} at that height ({}); re-seeding both trees from the vault's birth and re-walking to {}",
            pool, at, appended, node_count,
            if appended == node_count { "same count — different order, or a reorganised block" } else { "COUNT MISMATCH — a block fed twice or skipped" },
            to
        );
        let (_, _, _, held) = self
            .scanner
            .reseed(&self.zebra, pool, to)
            .map_err(|e| format!("re-seeding the {:?} tree failed: {:?}", pool, e))?;
        // Notes the first walk already held and listed; a re-walk only meets
        // them again. Said, so a reseed that finds a new one is not silent.
        for h in &held {
            eprintln!(
                "zynzapd: re-seeding met a held note: {} zat at {} in {} — {}",
                h.amount.0 / 10_000_000_000,
                h.height,
                h.txid.iter().rev().map(|b| format!("{b:02x}")).collect::<String>(),
                h.why
            );
        }
        let store = self
            .notes
            .of(pool)
            .lock()
            .map_err(|_| "note store poisoned".to_string())?;
        let at = store.synced_to().unwrap_or(to);
        let ts = self
            .zebra
            .tree_state_of(at, pool)
            .map_err(|e| format!("z_gettreestate {}: {}", at, e))?;
        if store.root_bytes() != Some(ts.final_root) {
            return Err(format!("the {:?} note tree still does not match the node at {} after re-seeding — the feeder itself is wrong", pool, at));
        }
        Ok(())
    }
}

impl Builder for ZcashBuilder {
    fn build(&mut self, anchor: &Anchor, _tip: u64, riders: &[Rider]) -> Result<Built, String> {
        // From the node, not the caller's tip: checked against the branch the
        // node says the next block is under, from the same reply.
        let (_, env) = self.zebra.envelope(self.network)?;
        let to = self.fvk.address_at(0u32, Scope::External);
        let ovk = Some(self.fvk.to_ovk(Scope::External));
        let payment = Payment {
            to: Destination::Shielded(to),
            zatoshi: ANCHOR_ZATOSHI,
            memo: anchor_memo_field(anchor),
        };

        // Ironwood only: a shielded output is what an anchor is, and under
        // NU6.3 the Orchard pool cannot pay one. With a single note the
        // vault's anchors serialise on the previous change note confirming,
        // which is the policy's cadence anyway — so "no note yet" is a wait,
        // not a fault.
        let pool = ValuePool::Ironwood;
        let version = env.bundle_version_for(pool).map_err(|e| e.to_string())?;
        // Exits this bundle can pay: any address where the version allows
        // crossing pools, else transparent ones only (as the exit settler).
        let mut riders: Vec<Rider> = riders
            .iter()
            .filter(|r| version.default_flags().cross_address_enabled() || matches!(r.to, Destination::Transparent(_)))
            .take(crate::object_exit::MAX_EXITS_PER_PAYMENT)
            .copied()
            .collect();
        // With riders the fee comes out of the exits, each its share, as it
        // would if they went alone; only a standalone anchor spends the
        // vault's own money, and only from its fee reserve.
        if riders.is_empty() {
            self.reserve()?;
        }
        self.tree_matches_node(pool)?;
        let chain = anchor.checkpoint.chain_id;
        // A transaction that pays exits names them on its change (ZYX), so
        // every payment of an exit can be found on Zcash.
        let memo_for = |riders: &[Rider]| {
            let mut ix: Vec<u32> = riders.iter().map(|r| r.index).collect();
            ix.sort();
            ix.dedup();
            zyn_custody::memo::encode_exits(chain, &ix)
        };
        // The fee the riders' shares are taken from once a final build came
        // out at another one, and how often that has happened.
        let mut reshared: Option<u64> = None;
        let mut rounds = 0;
        let mut payout = loop {
            let mut payments: Vec<Payment> = riders.iter().map(|r| Payment::new(r.to, r.zatoshi)).collect();
            payments.push(payment);
            let store = self
                .notes
                .of(pool)
                .lock()
                .map_err(|_| "note store poisoned".to_string())?;
            let mut shared = 0;
            if !riders.is_empty() {
                // Build once to learn the fee, then take each rider's share,
                // so what leaves the vault is what the ledger burned. A rider
                // that cannot cover its share stays behind, said; it no longer
                // stops the anchor and every other exit with it (VM-2, BR-3).
                shared = match reshared {
                    Some(fee) => fee,
                    None => {
                        payout::build_with_change_memo(&store, &self.fvk, ovk.clone(), &payments, to, version, memo_for(&riders), rand::rngs::OsRng)
                            .map_err(|e| format!("cannot build the anchor with its exits: {e}"))?
                            .fee
                    }
                };
                let amounts: Vec<u64> = payments[..riders.len()].iter().map(|p| p.zatoshi).collect();
                match crate::object_exit::share_fee(&amounts, shared) {
                    Ok(net) => {
                        for (p, n) in payments.iter_mut().zip(net) {
                            p.zatoshi = n;
                        }
                    }
                    Err(bad) => {
                        for &i in bad.iter().rev() {
                            eprintln!(
                                "zynzapd: exit {} ({} zat) cannot cover its share of the {} zat network fee; the anchor goes without it",
                                riders[i].index, riders[i].zatoshi, shared
                            );
                            riders.remove(i);
                        }
                        // Another set of riders: its fee is learned afresh.
                        reshared = None;
                        rounds = 0;
                        if riders.is_empty() {
                            // Alone, the anchor pays from the reserve — asked
                            // with the store released, since it reads it.
                            drop(store);
                            self.reserve()?;
                        }
                        continue;
                    }
                }
            }
            match payout::build_with_change_memo(&store, &self.fvk, ovk.clone(), &payments, to, version, memo_for(&riders), rand::rngs::OsRng) {
                Ok(p) if riders.is_empty() || p.fee == shared => break p,
                // Built at the shared amounts, it can spend fewer notes or
                // gain or lose a change output, and so come to another fee.
                // The custodians take each share from the transaction's own
                // fee (`exit_evidence::net_of_fee`) and refuse any other, and
                // without them the vault would pay out other than the ledger
                // burned: the riders are shared again at the fee it came to.
                Ok(p) if rounds < crate::object_exit::FEE_ROUNDS => {
                    reshared = Some(p.fee);
                    rounds += 1;
                    continue;
                }
                Ok(p) => {
                    return Err(format!(
                        "the fee for the anchor with {} exit(s) did not settle ({} zat shared, {} zat built)",
                        riders.len(),
                        shared,
                        p.fee
                    ))
                }
                Err(payout::PayoutError::Notes(_)) => {
                    return Err("waiting for a spendable Ironwood note (the last anchor's change is still confirming, or the vault needs a top-up)".into())
                }
                Err(e) => return Err(format!("cannot build the anchor transaction: {}", e)),
            }
        };
        let sighash = payout.sighash(&env).map_err(|e| e.to_string())?;
        payout
            .finalize_io(sighash, rand::rngs::OsRng)
            .map_err(|e| e.to_string())?;
        if self
            .proving
            .as_ref()
            .map(|(v, _)| *v != version)
            .unwrap_or(true)
        {
            eprintln!(
                "zynzapd: building the Orchard proving key ({:?}) for anchors",
                version.circuit_version()
            );
            self.proving = Some((version, payout::proving_key(version)));
        }
        payout
            .prove(&self.proving.as_ref().unwrap().1, rand::rngs::OsRng)
            .map_err(|e| e.to_string())?;
        let group = *self.public.verifying_key();
        match &self.custodians {
            Some(addrs) => {
                let mut q = zyn_custody::custody_net::RemoteQuorum::for_vault(
                    addrs.clone(),
                    zyn_custody::custody_auth::vault_id(&self.public),
                );
                if zyn_custody::spend_policy::spend_ops_from_env()? {
                    // CU-1: the custodians are sent the transaction. With
                    // riders it pays exits, so it is one; alone it is an
                    // anchor, which may pay out nothing but its fee.
                    let kind = if riders.is_empty() {
                        zyn_custody::spend_request::SpendKind::Anchor
                    } else {
                        zyn_custody::spend_request::SpendKind::Exit
                    };
                    // The evidence: each rider's exit, the attestations that
                    // vouch for it, and the lineage this anchor extends.
                    let (attestations, attested) = match &self.attest {
                        Some(src) => {
                            let (a, b) = src.now(now_secs());
                            (a, Some(b))
                        }
                        None => (Vec::new(), None),
                    };
                    let claims: Vec<_> = riders
                        .iter()
                        .map(|r| zyn_custody::exit_evidence::Claim {
                            index: r.index,
                            amount: r.zatoshi,
                            salt: r.salt,
                            to: crate::exit_attest::to_of(&r.to),
                        })
                        .collect();
                    let evidence = zyn_custody::exit_evidence::Evidence {
                        attestations,
                        proofs: attested.as_ref().map(|a| a.prove(chain, &claims)).unwrap_or_default(),
                        claims,
                        anchor: self.lineage.as_ref().map(|l| l(anchor)),
                    };
                    let request = payout
                        .to_spend_request(&env, kind, self.network, &evidence)
                        .map_err(|e| e.to_string())?;
                    payout::sign_spend_with(
                        &mut payout,
                        &request,
                        sighash,
                        &mut q,
                        self.threshold,
                        &group,
                        &self.public,
                        now_secs(),
                    )
                    .map_err(|e| format!("{e}{}", q.refusals_said()))?;
                } else {
                    payout::sign_all_with(
                        &mut payout,
                        sighash,
                        &mut q,
                        self.threshold,
                        &group,
                        &self.public,
                        now_secs(),
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            None => {
                let quorum: Vec<(ZcashId, &ZcashKeys)> = self
                    .shares
                    .iter()
                    .take(usize::from(self.threshold))
                    .map(|(i, k)| (*i, k))
                    .collect();
                payout::sign_all(
                    &mut payout,
                    sighash,
                    &quorum,
                    self.threshold,
                    rand::rngs::OsRng,
                )
                .map_err(|e| e.to_string())?;
            }
        }
        let sealed = payout
            .extract(sighash, &env, rand::rngs::OsRng)
            .map_err(|e| e.to_string())?;
        Ok(Built {
            txid: sealed.txid_hex(),
            bytes: sealed.bytes.clone(),
            expiry: u64::from(u32::from(env.expiry)),
            pool: version.value_pool(),
            spent: sealed.spent.iter().map(|n| u64::from(n.position)).collect(),
            carried: riders.iter().map(|r| r.index).collect(),
        })
    }

    fn reserve(&self) -> Result<(), String> {
        let Some(floor) = &self.backing_floor else {
            return Ok(());
        };
        let mut held: u64 = 0;
        for p in [ValuePool::Orchard, ValuePool::Ironwood] {
            let store = self.notes.of(p).lock().map_err(|_| "note store poisoned".to_string())?;
            held = held.saturating_add(store.balance());
        }
        covers_backing(held, floor.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn settled(&mut self, pool: ValuePool, spent: &[u64]) {
        if let Ok(mut store) = self.notes.of(pool).lock() {
            for pos in spent {
                store.spend((*pos).into());
            }
        }
    }
}

/// An anchor the chain has: what the publisher needs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Confirmed {
    pub anchor: Anchor,
    pub txid: String,
    pub height: u64,
}

/// Zcash requests waiting on an anchor (§164): the ledger sequence number a
/// ZEC deposit was credited at, which the next anchor must cover.
///
/// Shared between the deposit bridge, which raises it, and the settler, which
/// clears it once an anchor covering it is confirmed. Kept on disk beside the
/// anchor ledger, so a restart in between still anchors the deposit.
#[derive(Clone, Debug)]
pub struct Demand {
    through: Arc<Mutex<Option<u64>>>,
    path: Option<PathBuf>,
}

impl Demand {
    /// The demand saved in `dir` for `chain_id`, or none.
    pub fn load(dir: &Path, chain_id: u32) -> Demand {
        let path = dir.join(format!("chain-{chain_id}.anchor-demand"));
        let through = std::fs::read_to_string(&path).ok().and_then(|s| s.trim().parse().ok());
        Demand { through: Arc::new(Mutex::new(through)), path: Some(path) }
    }

    /// The next anchor must cover the ledger through `seq`.
    pub fn want_through(&self, seq: u64) {
        if let Ok(mut t) = self.through.lock() {
            if t.is_some_and(|d| d >= seq) {
                return;
            }
            *t = Some(seq);
            self.save(*t);
        }
    }

    pub fn through(&self) -> Option<u64> {
        self.through.lock().ok().and_then(|t| *t)
    }

    /// An anchor through `seq` is confirmed: whatever it covered waits no more.
    fn met_by(&self, seq: u64) {
        if let Ok(mut t) = self.through.lock() {
            if t.is_some_and(|d| d <= seq) {
                *t = None;
                self.save(None);
            }
        }
    }

    fn save(&self, through: Option<u64>) {
        let Some(path) = &self.path else { return };
        let written = match through {
            Some(seq) => {
                let tmp = path.with_extension("anchor-demand.tmp");
                std::fs::write(&tmp, seq.to_string()).and_then(|_| std::fs::rename(&tmp, path))
            }
            None => match std::fs::remove_file(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                r => r,
            },
        };
        if let Err(e) = written {
            eprintln!("zynzapd: cannot save the anchor demand: {e}");
        }
    }
}

/// Proposes, broadcasts, confirms. One in flight at a time.
pub struct AnchorSettler<C: Chain, B: Builder> {
    chain: C,
    builder: B,
    ledger: Ledger,
    dir: PathBuf,
    chain_id: u32,
    confirmations: u64,
    /// Whether the "unfunded" warning was already printed for this proposal.
    warned_unfunded: bool,
    /// Release deposits only when a signer set has endorsed the anchor.
    signing: bool,
    /// The anchor being waited on for signatures, and since when (pass count).
    awaiting: Option<([u8; 32], u32)>,
    /// Anchors this settler recorded as confirmed that are no longer on Zcash.
    /// Non-empty means the lineage rests on something a verifier cannot find.
    lineage_lost: Vec<[u8; 32]>,
    /// Anchors asked to be put back on the chain, retried until one lands.
    /// The vault holds a single note and anchors serialise on it, so a repair
    /// waits its turn behind whatever is in flight rather than failing.
    reanchor_pending: Vec<Anchor>,
    /// Anchors this process built and sent. One that is final on Zcash but
    /// not among these was sent before a restart; if the node can no longer
    /// reproduce it, its epochs were lost with that process (§157.15).
    sent_here: Vec<[u8; 32]>,
    /// Anchor only when there is a reason (§159, §164): exits to carry, a ZEC
    /// deposit credited since the last anchor, or the node's idle interval
    /// (`anchor_due`, off by default) past. Off: anchor on every seal.
    on_demand: bool,
    /// ZEC deposits waiting on an anchor (§164).
    demand: Demand,
    /// The fee reserve could not pay an anchor last time it was asked; said
    /// once when it starts and once when it ends, not every pass.
    reserve_short: bool,
    /// Exits offered for the next anchor this pass.
    riders: Vec<Rider>,
    /// The transaction that took riders this pass, and which exits.
    carried: Option<(String, Vec<u32>)>,
    /// Anchor transactions that can no longer land (any exits they carried
    /// are payable again).
    dropped: Vec<String>,
    /// Riders the custodians refused this pass, and what they said.
    refused: Option<(Vec<Rider>, String)>,
    /// Send nothing new this pass: another payment from the same vault is
    /// confirming, and its spent notes are still in the store.
    hold: bool,
}

impl<C: Chain, B: Builder> AnchorSettler<C, B> {
    pub fn new(
        chain: C,
        builder: B,
        confirmations: u64,
        dir: &Path,
        chain_id: u32,
    ) -> Result<Self, String> {
        let ledger = Ledger::load_named(dir, chain_id, LEDGER_NAME)?;
        Ok(AnchorSettler {
            chain,
            builder,
            ledger,
            dir: dir.to_path_buf(),
            chain_id,
            confirmations,
            warned_unfunded: false,
            signing: false,
            awaiting: None,
            lineage_lost: Vec::new(),
            reanchor_pending: Vec::new(),
            sent_here: Vec::new(),
            on_demand: false,
            demand: Demand::load(dir, chain_id),
            reserve_short: false,
            riders: Vec::new(),
            carried: None,
            dropped: Vec::new(),
            refused: None,
            hold: false,
        })
    }

    /// Anchor when exits can ride along, else only once the node's idle
    /// interval has passed (§159).
    pub fn on_demand(mut self) -> Self {
        self.on_demand = true;
        self
    }

    /// The handle the deposit bridge raises when it credits ZEC (§164).
    pub fn demand(&self) -> Demand {
        self.demand.clone()
    }

    /// Hold new anchors while another payment from the vault confirms.
    pub fn hold_sends(&mut self, hold: bool) {
        self.hold = hold;
    }

    /// Exits ready to pay, for the next anchor this pass to carry.
    pub fn offer_riders(&mut self, riders: Vec<Rider>) {
        self.riders = riders;
    }

    /// The transaction that took this pass's riders: the exit settler records
    /// it as its own payment.
    pub fn take_carried(&mut self) -> Option<(String, Vec<u32>)> {
        self.carried.take()
    }

    /// Riders the custodians refused this pass, and why: the exit settler
    /// sets them aside (`ExitSettler::refused`).
    pub fn take_refused(&mut self) -> Option<(Vec<Rider>, String)> {
        self.refused.take()
    }

    /// Anchor transactions abandoned this pass: any exits one carried are
    /// payable again.
    pub fn take_dropped(&mut self) -> Vec<String> {
        std::mem::take(&mut self.dropped)
    }

    /// Release deposits only after a signer set endorses each anchor. The set
    /// itself lives on the node (`with_signers`); this makes the settler wait
    /// for the certificate the node gathers rather than confirm on Zcash depth
    /// alone.
    pub fn requiring_signatures(mut self) -> Self {
        self.signing = true;
        self
    }

    /// Every anchor transaction this settler gave up on: at start, so an exit
    /// that rode on one before a restart is released (§159).
    pub fn abandoned(&self) -> Vec<String> {
        self.ledger.entries.iter().filter(|e| e.status == Status::Abandoned).map(|e| e.id.clone()).collect()
    }

    pub fn in_flight(&self) -> Option<&Entry> {
        self.ledger.in_flight().next()
    }

    /// Passes spent waiting on signatures for the current anchor, for alerts.
    pub fn awaiting_passes(&self) -> u32 {
        self.awaiting.map(|(_, c)| c).unwrap_or(0)
    }

    /// What the alerter should make of this settler.
    ///
    /// An anchor that is on Zcash but that the signer set has not endorsed is
    /// not a failure — every pass did what it was asked. It is also the state
    /// in which no deposit becomes spendable, and it can persist for hours
    /// while each pass reports success. Past `limit` passes, say so.
    pub fn endorsement_health(&self, limit: u32) -> Result<(), String> {
        match self.awaiting {
            Some((id, passes)) if limit > 0 && passes >= limit => Err(format!(
                "anchor {} has been confirmed on Zcash but unendorsed for {} passes — no deposit is becoming spendable; check the signer set",
                hex(&id),
                passes
            )),
            _ => Ok(()),
        }
    }

    /// Whether the chain this settler is extending still exists on Zcash.
    ///
    /// Confirmation was treated as permanent, so a reorg that removed a
    /// settled anchor left the sequencer extending a lineage no verifier could
    /// follow — silently, for days (§50.1). Surfaced beside the endorsement
    /// stall so it alerts rather than resting in a journal.
    pub fn lineage_health(&self) -> Result<(), String> {
        match self.lineage_lost.first() {
            Some(id) => Err(format!(
                "anchor {} was settled and is no longer on Zcash: the chain rests on a link no verifier can find. Anchoring is stopped until it is re-anchored",
                hex(id)
            )),
            None => Ok(()),
        }
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    fn save(&self) -> Result<(), String> {
        self.ledger
            .save_named(&self.dir, self.chain_id, LEDGER_NAME)
    }

    /// One pass: follow up what is in flight, then propose and send the next.
    /// Returns the anchor the chain confirmed this pass, if any.
    pub fn poll_once<V: MicrochainVm>(&mut self, node: &SharedOf<V>, now: u64) -> Result<Option<Confirmed>, String> {
        self.poll_once_recording(node, now, &mut |_, _, _| Ok(()))
    }

    /// [`poll_once`], with `record` writing down the exits a new anchor
    /// carries — `(txid, exit indices, expiry height)` — in the exit
    /// settler's own record before the anchor is broadcast (final review
    /// I-2): an anchor that paid exits the settler never heard of would have
    /// them paid again. If `record` fails, the anchor is not sent.
    pub fn poll_once_recording<V: MicrochainVm>(
        &mut self,
        node: &SharedOf<V>,
        now: u64,
        record: &mut dyn FnMut(&str, &[u32], u64) -> Result<(), String>,
    ) -> Result<Option<Confirmed>, String> {
        // Reported, not repaired automatically. `confirmations` answers "not
        // known to this node", which a resyncing Zebra says about everything —
        // re-broadcasting on that would be a stampede. An operator re-anchors
        // with `reanchor` once the loss is real (§50.6).
        // Repair before extension: the gate below refuses to extend anyway, and
        // the single vault note means whoever asks first gets it.
        self.drain_reanchors();
        self.lineage_lost = self.reorged().unwrap_or_default();
        for gone in &self.lineage_lost {
            eprintln!(
                "zynzapd: LINEAGE AT RISK: anchor {} is no longer on Zcash; anything built on it cannot be verified until it is re-anchored",
                hex(gone)
            );
        }
        if let Some(c) = self.follow_up(node, now)? {
            return Ok(Some(c));
        }
        if self.ledger.in_flight().next().is_some() {
            return Ok(None);
        }
        self.send_next(node, now, record)?;
        Ok(None)
    }

    /// Ask for an anchor to be put back on Zcash, and keep asking.
    ///
    /// Not attempted immediately: the note store is only current once the
    /// scanner has caught up, and building against a stale one picks a note
    /// that has since been spent — which the network rejects as
    /// `ironwood double-spend: duplicate nullifier`. Queue it, and let
    /// `poll_once` try when there is a note to spend.
    pub fn queue_reanchor(&mut self, anchor: Anchor) {
        if !self.reanchor_pending.iter().any(|a| a.id() == anchor.id()) {
            self.reanchor_pending.push(anchor);
        }
    }

    /// How many repairs are still waiting for a spendable note.
    pub fn reanchors_pending(&self) -> usize {
        self.reanchor_pending.len()
    }

    /// Put an anchor back on Zcash after a reorg removed it.
    ///
    /// The Zyn side of this anchor settled long ago — deposits burned, its
    /// certificate recorded — and must not happen twice. So this builds and
    /// broadcasts the transaction and deliberately does **not** enter the
    /// settler's ledger: nothing here is to be confirmed again, only
    /// re-published. The `ZYA` memo names the *anchor*, not the transaction,
    /// so a fresh txid settles the same anchor and the lineage reconnects.
    pub fn reanchor(&mut self, anchor: &Anchor) -> Result<String, String> {
        let tip = self.chain.tip()?;
        let built = self.builder.build(anchor, tip, &[])?;
        let hex_tx: String = built.bytes.iter().map(|b| format!("{:02x}", b)).collect();
        let txid = self.chain.broadcast(&hex_tx)?;
        eprintln!(
            "zynzapd: re-anchored epoch {} (root {}) as {} — the previous transaction is gone from the chain",
            anchor.checkpoint.epoch,
            hex(&anchor.checkpoint.state_root),
            txid
        );
        Ok(txid)
    }

    /// Try each queued repair once. A repair that cannot find a note is kept:
    /// "no note yet" is a wait, not a failure, exactly as it is for a new
    /// anchor.
    fn drain_reanchors(&mut self) {
        let queued = std::mem::take(&mut self.reanchor_pending);
        for anchor in queued {
            match self.reanchor(&anchor) {
                Ok(txid) => {
                    // Point the ledger at the transaction that now carries
                    // this root. Without this the repair works on Zcash and
                    // the node never finds out: `reorged` re-checks the *old*
                    // txid, keeps reporting a repaired anchor as lost, and
                    // refuses to anchor for ever. Three anchors sat confirmed
                    // with 1,500 confirmations on 16 Sep while the sequencer
                    // insisted the lineage was broken.
                    //
                    // Only the txid. The status stays `Confirmed`: §50.6 —
                    // the Zyn side settled long ago, and `follow_up` acts on
                    // `Broadcast` entries by calling `confirm_anchor`, so
                    // moving it back would settle those exits a second time.
                    // `reorged` reads `Confirmed` entries, so pointing it at
                    // the live transaction is all that is needed to stop it
                    // reporting a repaired anchor as lost.
                    let id = anchor.id();
                    if let Some(e) = self
                        .ledger
                        .entries
                        .iter_mut()
                        .find(|e| e.nonce == id)
                    {
                        e.id = txid;
                    }
                    if let Err(e) = self.save() {
                        eprintln!("zynzapd: could not save the re-anchored ledger: {}", e);
                    }
                }
                Err(e) => {
                    eprintln!(
                        "zynzapd: re-anchor of epoch {} waiting: {}",
                        anchor.checkpoint.epoch, e
                    );
                    self.reanchor_pending.push(anchor);
                }
            }
        }
    }

    /// Anchors that were confirmed and are no longer on the chain.
    ///
    /// `Confirmed` was treated as final: `follow_up` skips anything that is not
    /// `Broadcast`, so a reorg deeper than `confirmations` removed a settled
    /// anchor and nothing ever looked again. Everything built on top then
    /// pointed at a link no verifier could find, which is exactly how epoch
    /// 4330 vanished while the sequencer believed it was settled.
    ///
    /// Only the most recent confirmations are re-checked: a reorg reaches a
    /// bounded distance back, and the ledger grows without limit.
    pub fn reorged(&mut self) -> Result<Vec<[u8; 32]>, String> {
        let mut gone = Vec::new();
        let recent: Vec<usize> = (0..self.ledger.entries.len())
            .rev()
            .filter(|&i| self.ledger.entries[i].status == Status::Confirmed)
            .take(REORG_WATCH)
            .collect();
        for i in recent {
            let id = self.ledger.entries[i].id.clone();
            if self.chain.confirmations(&id)?.is_none() {
                eprintln!(
                    "zynzapd: anchor {} was confirmed as {} and is no longer on the chain — reorged out",
                    hex(&self.ledger.entries[i].nonce),
                    id
                );
                gone.push(self.ledger.entries[i].nonce);
            }
        }
        Ok(gone)
    }

    fn follow_up<V: MicrochainVm>(&mut self, node: &SharedOf<V>, now: u64) -> Result<Option<Confirmed>, String> {
        let mut changed = false;
        let mut confirmed = None;
        let tip = self.chain.tip()?;
        for i in 0..self.ledger.entries.len() {
            if self.ledger.entries[i].status != Status::Broadcast {
                continue;
            }
            let id = self.ledger.entries[i].id.clone();
            match self.chain.confirmations(&id)? {
                Some(depth) if depth >= self.confirmations => {
                    let anchor_id = self.ledger.entries[i].nonce;
                    let mut n = node.lock().map_err(|_| "node lock poisoned".to_string())?;
                    // A restarted node may have lost the proposal; rebuilding
                    // it over the same pending epochs yields the same id —
                    // the oldest run of them, since more may have sealed since.
                    // A proposal made since the restart, over all of them, is
                    // not the one on Zcash and nothing has carried it yet.
                    let sent_here = self.sent_here.contains(&anchor_id);
                    if !sent_here && n.proposed().is_some_and(|a| a.id() != anchor_id) {
                        n.withdraw_proposal();
                    }
                    if n.proposed().is_none() && !n.recover_proposal(anchor_id, now) {
                        n.propose_anchor(now);
                    }
                    if !sent_here && n.proposed().map(|a| a.id()) != Some(anchor_id) {
                        // Sent before a restart that lost its epochs. It is
                        // on Zcash for anyone to check against the journal;
                        // the node cannot accept it, so nothing it covered is
                        // released by it — the next anchor, over what the
                        // node does hold, finalises past it. Waiting instead
                        // (for a confirmation or for signatures) stops
                        // anchoring for good.
                        drop(n);
                        eprintln!(
                            "zynzapd: anchor {} is final on Zcash but was sent before a restart that lost its epochs; its transaction is settled, and the next anchor finalises past it",
                            hex(&anchor_id)
                        );
                        let (pool, spent) = (self.ledger.entries[i].pool, self.ledger.entries[i].spent.clone());
                        self.builder.settled(pool, &spent);
                        self.ledger.entries[i].status = Status::Confirmed;
                        changed = true;
                        continue;
                    }
                    // In signer mode a root is not released until the set has
                    // reproduced it. The anchor is on Zcash regardless; only
                    // the deposits behind it wait.
                    let cert = if self.signing {
                        if !n.certificate_clears(anchor_id) {
                            let waited = match self.awaiting {
                                Some((id, c)) if id == anchor_id => c + 1,
                                _ => 1,
                            };
                            self.awaiting = Some((anchor_id, waited));
                            if waited == 1 || waited % 10 == 0 {
                                eprintln!("zynzapd: anchor {} is on Zcash and confirmed; awaiting signatures ({} pass(es)) before releasing its deposits", hex(&anchor_id), waited);
                            }
                            drop(n);
                            continue;
                        }
                        self.awaiting = None;
                        n.certificate_for(anchor_id).cloned()
                    } else {
                        None
                    };
                    let anchor = match n.confirm_anchor(anchor_id, cert.as_ref(), now) {
                        Ok(a) => a,
                        Err(ConfirmError::NotProposed) => {
                            return Err(format!(
                                "anchor {} is final on Zcash but the node cannot reproduce its proposal — the pending epochs on disk do not match; refusing to guess",
                                hex(&anchor_id)
                            ));
                        }
                        Err(e) => {
                            return Err(format!(
                                "the node refused to confirm anchor {}: {:?}",
                                hex(&anchor_id),
                                e
                            ))
                        }
                    };
                    drop(n);
                    let (pool, spent) = (
                        self.ledger.entries[i].pool,
                        self.ledger.entries[i].spent.clone(),
                    );
                    self.builder.settled(pool, &spent);
                    self.ledger.entries[i].status = Status::Confirmed;
                    changed = true;
                    self.demand.met_by(anchor.checkpoint.seq);
                    confirmed = Some(Confirmed {
                        anchor,
                        txid: id,
                        height: tip.saturating_sub(depth).saturating_add(1),
                    });
                    break;
                }
                Some(_) => {} // seen, not deep enough
                None if tip > self.ledger.entries[i].expiry => {
                    eprintln!("zynzapd: anchor transaction {} expired unseen at {}; the same anchor will be rebuilt", id, tip);
                    self.ledger.entries[i].status = Status::Abandoned;
                    self.dropped.push(id.clone());
                    changed = true;
                }
                None => {
                    let hex_tx: String = self.ledger.entries[i]
                        .transaction
                        .iter()
                        .map(|b| format!("{:02x}", b))
                        .collect();
                    if let Err(e) = self.chain.broadcast(&hex_tx) {
                        // A transaction mined between the lookup above and
                        // this rebroadcast is refused as "consensus" too (its
                        // nullifiers are spent). Abandoned on that answer
                        // alone, the exits it carried were paid again
                        // (BR-14): ask once more before believing it.
                        let seen_now = matches!(self.chain.confirmations(&id), Ok(Some(_)));
                        if is_consensus_refusal(&e) && seen_now {
                            eprintln!("zynzapd: anchor {} refused on rebroadcast but is on chain; followed", id);
                        } else if is_consensus_refusal(&e) {
                            // The chain will never take it: its witness names
                            // a root the chain does not have. Waiting for the
                            // expiry would only delay the rebuild.
                            eprintln!("zynzapd: anchor {} refused on consensus ({}); abandoned, the same anchor will be rebuilt", id, e);
                            self.ledger.entries[i].status = Status::Abandoned;
                            self.dropped.push(id.clone());
                            changed = true;
                        } else {
                            eprintln!("zynzapd: rebroadcast of anchor {} refused: {}", id, e);
                        }
                    }
                }
            }
        }
        if changed {
            self.save()?;
        }
        Ok(confirmed)
    }

    fn send_next<V: MicrochainVm>(
        &mut self,
        node: &SharedOf<V>,
        now: u64,
        record: &mut dyn FnMut(&str, &[u32], u64) -> Result<(), String>,
    ) -> Result<(), String> {
        // Do not build on a link that is no longer there. Extending it costs
        // nothing now and produces a chain nobody can verify later, which is
        // far worse than stopping: a stalled chain is recoverable, an
        // unverifiable one needs archaeology (§50.1).
        if let Some(id) = self.lineage_lost.first() {
            return Err(format!(
                "refusing to anchor: {} was settled and has left the chain; re-anchor it before extending the lineage",
                hex(id)
            ));
        }
        let riders = std::mem::take(&mut self.riders);
        if self.hold {
            return Ok(());
        }
        // Whether an anchor should go out at all. On demand (§164) that is
        // for exits to ride, for a ZEC deposit credited and sealed since the
        // last anchor, for an anchor already sent once (rebuilt after it was
        // abandoned), or once the optional idle interval is past. Nothing
        // else: a quiet chain waits for its next Zcash request.
        let (wanted, sent_before) = {
            let n = node.lock().map_err(|_| "node lock poisoned".to_string())?;
            // Anchored already: a restart between confirming and clearing.
            if let (Some(d), Some(last)) = (self.demand.through(), n.ledger().last()) {
                if last.checkpoint.seq >= d {
                    self.demand.met_by(last.checkpoint.seq);
                }
            }
            let sealed_seq = n.pending().last().map(|s| s.checkpoint.seq);
            let deposit = self.demand.through().is_some_and(|d| sealed_seq.is_some_and(|s| s >= d));
            let sent_before = n.proposed().is_some_and(|a| self.ledger.entries.iter().any(|e| e.nonce == a.id()));
            let wanted = !self.on_demand || !riders.is_empty() || deposit || sent_before || n.anchor_due(now);
            (wanted, sent_before)
        };
        if !wanted {
            return Ok(());
        }
        // An anchor with no exit aboard pays its fee from the vault's own
        // reserve. Asked before proposing, and outside the node lock (the note
        // stores can be held for a scan step, A162): a short reserve is a wait
        // that changes nothing and is said once.
        if riders.is_empty() {
            match self.builder.reserve() {
                Err(e) => {
                    if !self.reserve_short {
                        eprintln!("zynzapd: anchoring waits for the fee reserve: {e}");
                        self.reserve_short = true;
                    }
                    return Ok(());
                }
                Ok(()) if self.reserve_short => {
                    eprintln!("zynzapd: the fee reserve covers an anchor again");
                    self.reserve_short = false;
                }
                Ok(()) => {}
            }
        }
        let proposal = {
            let mut n = node.lock().map_err(|_| "node lock poisoned".to_string())?;
            // A proposal never sent has never been on Zcash: bring it up to
            // the newest sealed epoch, so the anchor covers the request that
            // called for it rather than only what was sealed when it was made.
            if self.on_demand && !sent_before {
                let newest = n.pending().last().map(|s| s.checkpoint.seq);
                if n.proposed().is_some_and(|a| newest.is_some_and(|s| s > a.checkpoint.seq)) {
                    n.withdraw_proposal();
                }
            }
            n.proposed().copied().or_else(|| n.propose_anchor(now))
        };
        let Some(anchor) = proposal else {
            return Ok(());
        };
        let tip = self.chain.tip()?;
        let built = match self.builder.build(&anchor, tip, &riders) {
            Ok(b) => b,
            // One bad rider must never stall anchoring (review H1): the
            // riders are handed back as refused (the exit settler parks the
            // one named, or tries each alone), and the anchor goes alone, now.
            Err(e) if !riders.is_empty() => {
                eprintln!(
                    "zynzapd: anchor for epoch {} cannot carry {} exit(s): {e}; they are set aside and the anchor goes alone",
                    anchor.checkpoint.epoch,
                    riders.len()
                );
                self.refused = Some((riders.clone(), e));
                if let Err(e) = self.builder.reserve() {
                    if !self.reserve_short {
                        eprintln!("zynzapd: anchoring waits for the fee reserve: {e}");
                        self.reserve_short = true;
                    }
                    return Ok(());
                }
                match self.builder.build(&anchor, tip, &[]) {
                    Ok(b) => b,
                    Err(e) => {
                        if !self.warned_unfunded {
                            eprintln!("zynzapd: cannot send anchor for epoch {}: {}; waiting", anchor.checkpoint.epoch, e);
                            self.warned_unfunded = true;
                        }
                        return Err(e);
                    }
                }
            }
            Err(e) => {
                if !self.warned_unfunded {
                    eprintln!(
                        "zynzapd: cannot send anchor for epoch {}: {}; waiting",
                        anchor.checkpoint.epoch, e
                    );
                    self.warned_unfunded = true;
                }
                return Err(e);
            }
        };
        self.warned_unfunded = false;
        // The exits it carries go into the exit settler's record first, and
        // the anchor goes nowhere if that fails. A crash after this leaves a
        // record that follows the transaction: rebroadcast from the ledger
        // below, or never sent and dropped once it is past its expiry.
        if !built.carried.is_empty() {
            if let Err(e) = record(&built.txid, &built.carried, built.expiry) {
                eprintln!("zynzapd: anchor for epoch {} not sent: the exits it carries could not be recorded: {e}", anchor.checkpoint.epoch);
                return Err(e);
            }
        }
        // Recorded before it is sent, so a crash between the two rebroadcasts
        // rather than rebuilds — and two builds can never both land.
        self.ledger.entries.push(Entry {
            id: built.txid.clone(),
            nonce: anchor.id(),
            transaction: built.bytes.clone(),
            covers: Vec::new(),
            cover_assets: Vec::new(),
            status: Status::Broadcast,
            spent: built.spent,
            expiry: built.expiry,
            pool: built.pool,
        });
        if let Err(e) = self.save() {
            // Not on disk, so not sent and not rebroadcast later; the exits
            // it would have carried are released by the "can no longer land"
            // path.
            self.ledger.entries.pop();
            if !built.carried.is_empty() {
                self.dropped.push(built.txid.clone());
            }
            return Err(e);
        }
        self.sent_here.push(anchor.id());
        if !built.carried.is_empty() {
            self.carried = Some((built.txid.clone(), built.carried.clone()));
        }
        let hex_tx: String = built.bytes.iter().map(|b| format!("{:02x}", b)).collect();
        match self.chain.broadcast(&hex_tx) {
            Ok(txid) => eprintln!(
                "zynzapd: anchor for epoch {} (root {}) broadcast as {} from {:?}{}",
                anchor.checkpoint.epoch,
                hex(&anchor.checkpoint.state_root),
                txid,
                built.pool,
                if built.carried.is_empty() { String::new() } else { format!(", carrying {} exit(s)", built.carried.len()) }
            ),
            Err(e) => eprintln!("zynzapd: anchor broadcast deferred: {}", e),
        }
        Ok(())
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// Whether a node's refusal is final for this transaction: a consensus
/// failure (an unknown anchor, a bad proof) rather than a full mempool or a
/// node that is briefly behind.
pub fn is_consensus_refusal(e: &str) -> bool {
    let e = e.to_ascii_lowercase();
    e.contains("consensus validation")
        || e.contains("unknown ironwood anchor")
        || e.contains("unknown orchard anchor")
        || e.contains("\"code\":-25")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fee reserve is the vault's own money; backing is not.
    #[test]
    fn an_anchor_never_spends_what_holders_are_owed() {
        assert!(covers_backing(1_000_000, 0).is_ok());
        assert!(covers_backing(1_000_000, 1_000_000).is_err(), "no reserve, no anchor");
        assert!(covers_backing(1_000_000 + ANCHOR_FEE_ALLOWANCE, 1_000_000).is_ok());
        let msg = covers_backing(5_000, 0).unwrap_err();
        assert!(msg.contains("15000 zat"), "{msg}");
    }
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use swapvm::state::SwapState;
    use swapvm::tx::Intent;
    use swapvm::types::XZEC;
    use swapvm::{Fixed, Params};
    use zyn::epoch::{Economics, EpochPolicy};
    use zyn::node::Node;

    #[derive(Default)]
    struct FakeChainState {
        tip: u64,
        /// txid -> depth; absent means unknown to the node.
        depth: BTreeMap<String, u64>,
        broadcasts: Vec<String>,
        /// What `broadcast` answers instead of accepting.
        refuse: Option<String>,
        /// The transaction is mined while `broadcast` refuses it — the race
        /// between "the node does not know it" and the rebroadcast (BR-14).
        mined_on_refusal: Option<(String, u64)>,
    }
    #[derive(Clone, Default)]
    struct FakeChain(Rc<RefCell<FakeChainState>>);
    impl Chain for FakeChain {
        fn tip(&self) -> Result<u64, String> {
            Ok(self.0.borrow().tip)
        }
        fn confirmations(&self, txid: &str) -> Result<Option<u64>, String> {
            Ok(self.0.borrow().depth.get(txid).copied())
        }
        fn broadcast(&self, hex: &str) -> Result<String, String> {
            let refused = self.0.borrow().refuse.clone();
            if let Some(r) = refused {
                let mined = self.0.borrow_mut().mined_on_refusal.take();
                if let Some((txid, depth)) = mined {
                    self.0.borrow_mut().depth.insert(txid, depth);
                }
                return Err(r);
            }
            self.0.borrow_mut().broadcasts.push(hex.to_string());
            Ok(format!("tx{}", self.0.borrow().broadcasts.len()))
        }
    }

    #[derive(Default)]
    struct FakeBuilder {
        builds: u32,
        fail: bool,
        /// Custodians refuse any transaction carrying this exit.
        hostile: Option<u32>,
        /// The fee reserve cannot pay a standalone anchor.
        short: bool,
        settled: Vec<(ValuePool, Vec<u64>)>,
    }
    impl Builder for FakeBuilder {
        fn reserve(&self) -> Result<(), String> {
            if self.short {
                return Err(covers_backing(10_000, 0).unwrap_err());
            }
            Ok(())
        }
        fn build(&mut self, anchor: &Anchor, tip: u64, riders: &[Rider]) -> Result<Built, String> {
            if self.fail {
                return Err("unfunded".into());
            }
            if let Some(h) = self.hostile.filter(|h| riders.iter().any(|r| r.index == *h)) {
                return Err(format!(
                    "too few signers (custodians: refused an exit spend: exit {h} pays the vault's own address {})",
                    zyn_custody::spend_policy::refusal_tag(zyn_custody::spend_policy::RefusalCode::ExitToVault, h)
                ));
            }
            self.builds += 1;
            Ok(Built {
                txid: format!("tx-{}-{}", anchor.checkpoint.epoch, self.builds),
                bytes: anchor.memo().to_vec(),
                expiry: tip + 40,
                pool: ValuePool::Ironwood,
                spent: vec![7, 9],
                carried: riders.iter().map(|r| r.index).collect(),
            })
        }
        fn settled(&mut self, pool: ValuePool, spent: &[u64]) {
            self.settled.push((pool, spent.to_vec()));
        }
    }

    fn node() -> SharedOf<SwapState> {
        let policy = EpochPolicy {
            intents_per_epoch: 10,
            epochs_per_anchor: 1,
            max_seconds_per_epoch: 0,
            max_seconds_per_anchor: 0,
        };
        let mut s = SwapState::new(1, Params::v1());
        s.tokens
            .get_mut(&XZEC)
            .unwrap()
            .vault
            .as_mut()
            .unwrap()
            .observed = Fixed::whole(1_000_000);
        let mut n = Node::resume(s, policy, Economics::flat(1), 0).with_manual_anchoring();
        for _ in 0..10 {
            let d = Intent::next_deposit(n.state(), [1u8; 32], XZEC, Fixed::whole(1), [0u8; 32]);
            n.submit_operator(d, 0);
        }
        assert_eq!(n.pending().len(), 1);
        Arc::new(Mutex::new(n))
    }

    /// A node whose anchor is due only after an hour idle.
    fn idle_node() -> SharedOf<SwapState> {
        let n = node();
        let mut n = Arc::try_unwrap(n).ok().unwrap().into_inner().unwrap();
        let st = n.state().clone();
        let policy = EpochPolicy { intents_per_epoch: 10, epochs_per_anchor: u64::MAX, max_seconds_per_epoch: 0, max_seconds_per_anchor: 3600 };
        n = Node::resume(st, policy, Economics::flat(1), 0).with_manual_anchoring();
        for _ in 0..10 {
            let d = Intent::next_deposit(n.state(), [1u8; 32], XZEC, Fixed::whole(1), [0u8; 32]);
            n.submit_operator(d, 0);
        }
        Arc::new(Mutex::new(n))
    }

    /// The mainnet policy (§164): never by count, never by time.
    fn quiet_node() -> SharedOf<SwapState> {
        let n = node();
        let st = Arc::try_unwrap(n).ok().unwrap().into_inner().unwrap().state().clone();
        let policy = EpochPolicy { intents_per_epoch: 10, epochs_per_anchor: u64::MAX, max_seconds_per_epoch: 0, max_seconds_per_anchor: 0 };
        let n = Arc::new(Mutex::new(Node::resume(st, policy, Economics::flat(1), 0).with_manual_anchoring()));
        seal_another(&n);
        n
    }

    /// Ten deposits: one more sealed epoch. Returns the seq it sealed at.
    fn seal_another(n: &SharedOf<SwapState>) -> u64 {
        let mut n = n.lock().unwrap();
        let before = n.pending().len();
        for _ in 0..10 {
            let d = Intent::next_deposit(n.state(), [1u8; 32], XZEC, Fixed::whole(1), [0u8; 32]);
            n.submit_operator(d, 0);
        }
        assert_eq!(n.pending().len(), before + 1);
        n.pending().last().unwrap().checkpoint.seq
    }

    /// Bury whatever anchor is in flight and run the pass that confirms it.
    fn confirm_in_flight(s: &mut AnchorSettler<FakeChain, FakeBuilder>, chain: &FakeChain, n: &SharedOf<SwapState>, now: u64) -> Confirmed {
        let id = s.in_flight().expect("an anchor in flight").id.clone();
        chain.0.borrow_mut().depth.insert(id, 3);
        s.poll_once(n, now).unwrap().expect("confirmed this pass")
    }

    fn rider(index: u32) -> Rider {
        Rider { to: Destination::Transparent(zcash_transparent::address::TransparentAddress::PublicKeyHash([index as u8; 20])), zatoshi: 50_000, index, salt: [0; 32] }
    }

    /// §159: on demand, a quiet chain does not anchor until it has been idle
    /// long enough; an exit ready to pay brings the anchor forward and rides
    /// in it, and the exit settler is told which transaction paid it.
    #[test]
    fn exits_ride_on_the_anchor_and_a_quiet_chain_waits_for_its_interval() {
        let dir = tmp("ride");
        let chain = FakeChain::default();
        let n = idle_node();
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        s.poll_once(&n, 10).unwrap();
        assert!(chain.0.borrow().broadcasts.is_empty(), "nothing to carry and not idle long enough: no anchor");
        assert!(s.take_carried().is_none());

        s.offer_riders(vec![rider(3), rider(5)]);
        s.poll_once(&n, 20).unwrap();
        assert_eq!(chain.0.borrow().broadcasts.len(), 1, "the exits bring the anchor forward");
        let (txid, covers) = s.take_carried().expect("the anchor carried the exits");
        assert_eq!(covers, vec![3, 5]);
        assert_eq!(s.in_flight().map(|e| e.id.clone()), Some(txid));

        // A second chain, idle past its interval with nothing to carry: anchors alone.
        let dir2 = tmp("idle");
        let chain2 = FakeChain::default();
        let mut s2 = AnchorSettler::new(chain2.clone(), FakeBuilder::default(), 3, &dir2, 1).unwrap().on_demand();
        s2.poll_once(&idle_node(), 3_700).unwrap();
        assert_eq!(chain2.0.borrow().broadcasts.len(), 1, "idle an hour: a standalone anchor");
        assert!(s2.take_carried().is_none());

        // While an exit payment from the vault is confirming, nothing new goes.
        let dir3 = tmp("hold");
        let chain3 = FakeChain::default();
        let mut s3 = AnchorSettler::new(chain3.clone(), FakeBuilder::default(), 3, &dir3, 1).unwrap().on_demand();
        s3.hold_sends(true);
        s3.poll_once(&idle_node(), 3_700).unwrap();
        assert!(chain3.0.borrow().broadcasts.is_empty(), "held: the vault's last payment is still confirming");
    }

    /// Review H1: one hostile exit (the custodians refuse any transaction it
    /// rides in) cannot stop the next anchor. The refused riders are handed
    /// back to be set aside and the anchor goes alone, in the same pass; the
    /// next pass, without the hostile exit, carries the others.
    #[test]
    fn a_hostile_exit_cannot_stop_the_next_anchor() {
        let dir = tmp("hostile");
        let chain = FakeChain::default();
        let n = idle_node();
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder { hostile: Some(4), ..FakeBuilder::default() }, 3, &dir, 1).unwrap().on_demand();
        s.offer_riders(vec![rider(3), rider(4), rider(5)]);
        s.poll_once(&n, 20).unwrap();
        assert_eq!(chain.0.borrow().broadcasts.len(), 1, "the anchor went out alone");
        assert!(s.take_carried().is_none(), "carrying nothing");
        let (refused, why) = s.take_refused().expect("the riders are handed back");
        assert_eq!(refused.iter().map(|r| r.index).collect::<Vec<_>>(), vec![3, 4, 5]);
        assert_eq!(zyn_custody::spend_policy::refusal_tags(&why), vec![(zyn_custody::spend_policy::RefusalCode::ExitToVault, 4)]);
        // The exit settler sets exit 4 aside (a backoff: the claim is the
        // custodians', not checked here); 3 and 5 ride the next anchor.
        let mut parking = crate::object_exit::Parking::default();
        let fvk = orchard::keys::FullViewingKey::from(&orchard::keys::SpendingKey::from_bytes([3; 32]).unwrap());
        parking.refused(&fvk, &refused.iter().map(|r| (r.index, r.to)).collect::<Vec<_>>(), &why, 20);
        assert!(parking.held(4, 20, true) && !parking.held(3, 20, true) && !parking.held(5, 20, true));
        let entry = s.in_flight().unwrap().clone();
        chain.0.borrow_mut().depth.insert(entry.id.clone(), 3);
        let _ = s.poll_once(&n, 30);
        seal_another(&n);
        s.offer_riders(vec![rider(3), rider(5)]);
        s.poll_once(&n, 40).unwrap();
        let (_, covers) = s.take_carried().expect("the next anchor carries the others");
        assert_eq!(covers, vec![3, 5]);
        assert!(chain.0.borrow().broadcasts.len() >= 2);
    }

    /// The exits an anchor carries are written down before it is broadcast
    /// (final review I-2). A record that fails sends nothing; an anchor whose
    /// own save fails sends nothing and releases its record; a crash between
    /// the record and the broadcast rebroadcasts the same transaction, which
    /// the record already names, so nothing is paid twice.
    #[test]
    fn carried_exits_are_recorded_before_the_anchor_is_broadcast() {
        // The record comes before the broadcast.
        let dir = tmp("record");
        let chain = FakeChain::default();
        let n = idle_node();
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        s.offer_riders(vec![rider(3), rider(5)]);
        let mut records = Vec::new();
        {
            let probe = chain.clone();
            s.poll_once_recording(&n, 20, &mut |txid, covers, expiry| {
                assert!(probe.0.borrow().broadcasts.is_empty(), "recorded before the broadcast");
                records.push((txid.to_string(), covers.to_vec(), expiry));
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(chain.0.borrow().broadcasts.len(), 1);
        let txid = s.in_flight().unwrap().id.clone();
        assert_eq!(records, vec![(txid.clone(), vec![3, 5], 40)]);

        // The record fails: no broadcast, nothing in the anchor's ledger.
        let dir = tmp("record-fails");
        let chain = FakeChain::default();
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        s.offer_riders(vec![rider(4)]);
        assert!(s.poll_once_recording(&idle_node(), 20, &mut |_, _, _| Err("disk full".into())).is_err());
        assert!(chain.0.borrow().broadcasts.is_empty());
        assert!(s.in_flight().is_none());

        // The anchor's own save fails: no broadcast, never rebroadcast, and
        // the settler is told to let the record go.
        let dir = tmp("anchor-save-fails");
        let chain = FakeChain::default();
        let n = idle_node();
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        std::fs::remove_dir_all(&dir).unwrap();
        s.offer_riders(vec![rider(4)]);
        let mut recorded = None;
        assert!(s.poll_once_recording(&n, 20, &mut |t, _, _| { recorded = Some(t.to_string()); Ok(()) }).is_err());
        assert!(chain.0.borrow().broadcasts.is_empty());
        assert!(s.in_flight().is_none(), "not kept for a rebroadcast");
        assert_eq!(s.take_dropped(), vec![recorded.unwrap()]);

        // A crash between the record and the broadcast (here: the broadcast
        // fails as a dead link would). After a restart the same transaction
        // is rebroadcast from the ledger, not rebuilt: the one the record
        // names is the only one that can pay those exits.
        let dir = tmp("record-crash");
        let chain = FakeChain::default();
        let n = idle_node();
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        s.offer_riders(vec![rider(6)]);
        chain.0.borrow_mut().refuse = Some("connection reset".into());
        let mut record = Vec::new();
        s.poll_once_recording(&n, 20, &mut |t, c, e| { record.push((t.to_string(), c.to_vec(), e)); Ok(()) }).unwrap();
        assert!(chain.0.borrow().broadcasts.is_empty());
        drop(s);
        chain.0.borrow_mut().refuse = None;
        let mut again = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        let mut more = 0;
        again.poll_once_recording(&n, 30, &mut |_, _, _| { more += 1; Ok(()) }).unwrap();
        assert_eq!(more, 0, "a rebroadcast needs no new record");
        assert_eq!(chain.0.borrow().broadcasts.len(), 1, "the recorded transaction, rebroadcast");
        assert_eq!(again.in_flight().map(|e| e.id.clone()), Some(record[0].0.clone()));
    }

    /// An anchor that can no longer land is reported, so exits it carried are
    /// paid again rather than waiting on it for ever — also after a restart.
    #[test]
    fn an_abandoned_anchor_releases_the_exits_it_carried() {
        let dir = tmp("drop");
        let chain = FakeChain::default();
        let n = idle_node();
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        s.offer_riders(vec![rider(4)]);
        s.poll_once(&n, 20).unwrap();
        let (txid, _) = s.take_carried().unwrap();
        chain.0.borrow_mut().tip = 1_000; // past its expiry, never seen
        s.poll_once(&n, 40).unwrap();
        assert_eq!(s.take_dropped(), vec![txid.clone()]);
        let again = AnchorSettler::new(chain, FakeBuilder::default(), 3, &dir, 1).unwrap();
        assert_eq!(again.abandoned(), vec![txid], "a restart still knows it was abandoned");
    }

    /// §164: with no idle interval a quiet chain never anchors, however long
    /// it waits; a credited ZEC deposit calls for one, which covers it, and
    /// once that anchor is confirmed nothing is waiting any more.
    #[test]
    fn a_zec_deposit_calls_for_an_anchor_and_a_quiet_chain_never_does() {
        let dir = tmp("deposit");
        let chain = FakeChain::default();
        let n = quiet_node();
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        for now in [0, 3_600, 86_400, 30 * 86_400] {
            s.poll_once(&n, now).unwrap();
        }
        assert!(chain.0.borrow().broadcasts.is_empty(), "nothing asked for an anchor: none goes out");
        assert!(n.lock().unwrap().proposed().is_none(), "and none is proposed");

        let deposit = seal_another(&n);
        s.demand().want_through(deposit);
        s.poll_once(&n, 30 * 86_400 + 20).unwrap();
        assert_eq!(chain.0.borrow().broadcasts.len(), 1, "the deposit brings the anchor");
        assert!(n.lock().unwrap().proposed().unwrap().checkpoint.seq >= deposit, "and the anchor covers it");

        let c = confirm_in_flight(&mut s, &chain, &n, 30 * 86_400 + 40);
        assert!(c.anchor.checkpoint.seq >= deposit);
        assert_eq!(s.demand().through(), None, "anchored: nothing waits");
        assert!(!dir.join("chain-1.anchor-demand").exists());
        s.poll_once(&n, 30 * 86_400 + 60).unwrap();
        assert_eq!(chain.0.borrow().broadcasts.len(), 1, "and no second anchor follows");
    }

    /// A deposit credited in the open epoch waits for that epoch to seal, so
    /// one anchor covers it rather than one before it and another after.
    #[test]
    fn a_deposit_waits_for_its_epoch_to_seal() {
        let dir = tmp("unsealed");
        let chain = FakeChain::default();
        let n = quiet_node();
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        let open = n.lock().unwrap().state().seq() + 1;
        s.demand().want_through(open);
        s.poll_once(&n, 10).unwrap();
        assert!(chain.0.borrow().broadcasts.is_empty(), "its epoch is still open");
        seal_another(&n);
        s.poll_once(&n, 20).unwrap();
        assert_eq!(chain.0.borrow().broadcasts.len(), 1);
        assert!(n.lock().unwrap().proposed().unwrap().checkpoint.seq >= open);
    }

    /// The demand is on disk: a restart between the credit and the anchor
    /// still anchors the deposit.
    #[test]
    fn a_deposit_waiting_on_an_anchor_survives_a_restart() {
        let dir = tmp("demand-restart");
        let chain = FakeChain::default();
        let n = quiet_node();
        let s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        let deposit = n.lock().unwrap().pending().last().unwrap().checkpoint.seq;
        s.demand().want_through(deposit);
        s.demand().want_through(deposit - 1); // never lowered
        drop(s);
        let mut again = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        assert_eq!(again.demand().through(), Some(deposit));
        again.poll_once(&n, 10).unwrap();
        assert_eq!(chain.0.borrow().broadcasts.len(), 1);
    }

    /// A reserve that cannot pay the fee is a wait, not a failure every pass:
    /// no proposal, no error; once it is topped up, one anchor goes out.
    #[test]
    fn a_short_reserve_waits_then_anchors_once_funded() {
        let dir = tmp("short");
        let chain = FakeChain::default();
        let n = quiet_node();
        let builder = FakeBuilder { short: true, ..Default::default() };
        let mut s = AnchorSettler::new(chain.clone(), builder, 3, &dir, 1).unwrap().on_demand();
        s.demand().want_through(n.lock().unwrap().pending().last().unwrap().checkpoint.seq);
        for now in [10, 30, 50] {
            assert_eq!(s.poll_once(&n, now), Ok(None), "waiting is not an error");
        }
        assert!(chain.0.borrow().broadcasts.is_empty());
        assert!(n.lock().unwrap().proposed().is_none(), "nothing proposed while it cannot be paid");
        assert!(s.demand().through().is_some(), "the deposit still waits");

        s.builder.short = false;
        s.poll_once(&n, 70).unwrap();
        s.poll_once(&n, 90).unwrap();
        assert_eq!(s.builder.builds, 1, "funded: one anchor, not one per pass");
        assert_eq!(s.ledger().entries.len(), 1);
    }

    /// An exit still rides with no idle interval and an empty reserve: its
    /// own payout pays the fee.
    #[test]
    fn an_exit_rides_whatever_the_reserve() {
        let dir = tmp("ride-short");
        let chain = FakeChain::default();
        let n = quiet_node();
        let builder = FakeBuilder { short: true, ..Default::default() };
        let mut s = AnchorSettler::new(chain.clone(), builder, 3, &dir, 1).unwrap().on_demand();
        s.offer_riders(vec![rider(2)]);
        s.poll_once(&n, 10).unwrap();
        assert_eq!(chain.0.borrow().broadcasts.len(), 1);
        assert_eq!(s.take_carried().map(|c| c.1), Some(vec![2]));
    }

    /// A proposal made earlier and never sent (mainnet holds one from the
    /// daily cadence) goes out over everything sealed since, not over the
    /// old window, so the deposit that called for it is covered.
    #[test]
    fn an_unsent_proposal_is_brought_up_to_date() {
        let dir = tmp("refresh");
        let chain = FakeChain::default();
        let n = quiet_node();
        let old = n.lock().unwrap().propose_anchor(0).unwrap();
        let deposit = seal_another(&n);
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 3, &dir, 1).unwrap().on_demand();
        s.poll_once(&n, 10).unwrap();
        assert!(chain.0.borrow().broadcasts.is_empty(), "an old proposal alone is no reason to anchor");
        s.demand().want_through(deposit);
        s.poll_once(&n, 20).unwrap();
        assert_eq!(chain.0.borrow().broadcasts.len(), 1);
        let sent = *n.lock().unwrap().proposed().unwrap();
        assert_ne!(sent.id(), old.id());
        assert_eq!(sent.checkpoint.seq, deposit);
        assert_eq!(sent.epochs, 2, "both sealed epochs");
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zyn-anchor-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// The stall that hid for three hours on 8 Sep: the anchor is on Zcash,
    /// every pass succeeds, and no deposit becomes spendable because the
    /// signer set never endorsed. Health has to fold that in, or the alerter
    /// reports a chain that is quietly not releasing anything as fine.
    #[test]
    fn an_anchor_left_unendorsed_is_reported_as_down() {
        let dir = tmp("health");
        let chain = FakeChain::default();
        let mut s = AnchorSettler::new(chain, FakeBuilder::default(), 10, &dir, 1).unwrap();

        // Nothing awaiting: healthy.
        assert!(s.endorsement_health(20).is_ok());

        // Awaiting, but not yet long enough to be worth waking anyone.
        s.awaiting = Some(([9u8; 32], 19));
        assert!(s.endorsement_health(20).is_ok());

        // Past the limit, it is a fault even though every pass "worked".
        s.awaiting = Some(([9u8; 32], 20));
        let e = s.endorsement_health(20).unwrap_err();
        assert!(e.contains("unendorsed for 20 passes"), "{}", e);

        // A limit of zero turns it off rather than alerting immediately.
        assert!(s.endorsement_health(0).is_ok());

        // And it clears when the certificate does.
        s.awaiting = None;
        assert!(s.endorsement_health(20).is_ok());
    }

    #[test]
    fn a_proposal_is_sent_then_confirmed_at_depth_and_only_then_published() {
        let dir = tmp("confirm");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();

        assert_eq!(s.poll_once(&shared, 0).unwrap(), None);
        let entry = s.in_flight().expect("one anchor in flight").clone();
        assert_eq!(chain.0.borrow().broadcasts.len(), 1);
        let proposed = shared
            .lock()
            .unwrap()
            .proposed()
            .copied()
            .expect("the node holds the proposal");
        assert_eq!(entry.nonce, proposed.id());
        assert!(
            shared.lock().unwrap().publishable().is_none(),
            "nothing is published before depth"
        );

        // In the mempool: nothing changes, nothing is rebuilt.
        chain.0.borrow_mut().depth.insert(entry.id.clone(), 0);
        assert_eq!(s.poll_once(&shared, 1).unwrap(), None);
        assert_eq!(s.ledger().entries.len(), 1);

        // At depth: confirmed, published, ledger says so, notes forgotten.
        chain.0.borrow_mut().depth.insert(entry.id.clone(), 10);
        chain.0.borrow_mut().tip = 120;
        let c = s.poll_once(&shared, 2).unwrap().expect("confirmed");
        assert_eq!(c.anchor, proposed);
        assert_eq!(c.txid, entry.id);
        assert_eq!(c.height, 111);
        assert_eq!(s.ledger().entries[0].status, Status::Confirmed);
        assert_eq!(s.builder.settled, vec![(ValuePool::Ironwood, vec![7, 9])]);
        let n = shared.lock().unwrap();
        assert_eq!(
            n.publishable().unwrap().root,
            proposed.checkpoint.state_root
        );
        assert_eq!(n.ledger().head_root(), proposed.checkpoint.state_root);
        assert!(n.proposed().is_none());
        drop(n);

        // The ledger was written before the broadcast and survives reload.
        let again = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        assert_eq!(again.ledger().entries, s.ledger().entries);
        // Nothing pending: nothing to send.
        assert_eq!(s.poll_once(&shared, 3).unwrap(), None);
        assert_eq!(chain.0.borrow().broadcasts.len(), 1);
    }

    /// `Confirmed` was treated as final, so a reorg that removed a settled
    /// anchor was invisible: the sequencer kept building on a link no verifier
    /// could find. This is epoch 4330, reduced (§50.1).
    #[test]
    fn an_anchor_reorged_out_after_confirming_is_noticed() {
        let dir = tmp("reorg");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let tx = s.in_flight().unwrap().id.clone();

        // Seen deeply enough to be accepted as settled.
        chain.0.borrow_mut().depth.insert(tx.clone(), 10);
        chain.0.borrow_mut().tip = 120;
        s.poll_once(&shared, 1).unwrap();
        assert_eq!(s.ledger().entries[0].status, Status::Confirmed);
        assert!(s.reorged().unwrap().is_empty(), "nothing is wrong yet");

        // A reorg deeper than the confirmation depth removes it.
        chain.0.borrow_mut().depth.remove(&tx);
        let gone = s.reorged().unwrap();
        assert_eq!(
            gone.len(),
            1,
            "a settled anchor that left the chain must be noticed"
        );
        assert_eq!(
            gone[0],
            s.ledger().entries[0].nonce,
            "identified by anchor, not by transaction"
        );
    }

    /// A repair asked for before the vault has a spendable note must wait, not
    /// fail: building against a stale note store picks one that has since been
    /// spent, which the network rejects as a duplicate nullifier (§50.9).
    #[test]
    fn a_queued_reanchor_waits_for_a_note_and_then_goes_out() {
        let dir = tmp("queue");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let anchor = { shared.lock().unwrap().proposed().copied().unwrap() };

        // Nothing to spend: the repair is kept rather than lost.
        chain.0.borrow_mut().refuse = Some("waiting for a spendable Ironwood note".into());
        s.queue_reanchor(anchor);
        s.poll_once(&shared, 1).unwrap();
        assert_eq!(s.reanchors_pending(), 1, "kept while there is no note");

        // A note appears.
        chain.0.borrow_mut().refuse = None;
        let sent = chain.0.borrow().broadcasts.len();
        s.poll_once(&shared, 2).unwrap();
        assert_eq!(s.reanchors_pending(), 0, "done once it lands");
        assert!(
            chain.0.borrow().broadcasts.len() > sent,
            "and it was actually sent"
        );
    }

    /// Asking twice for the same anchor must not send it twice.
    #[test]
    fn queueing_the_same_repair_twice_is_one_repair() {
        let dir = tmp("dedupe");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let anchor = { shared.lock().unwrap().proposed().copied().unwrap() };
        chain.0.borrow_mut().refuse = Some("waiting for a spendable Ironwood note".into());
        s.queue_reanchor(anchor);
        s.queue_reanchor(anchor);
        assert_eq!(s.reanchors_pending(), 1);
    }

    /// The point of noticing: a lineage whose foundation has left the chain
    /// must stop being extended. Building on it is silent and cheap now and
    /// produces a chain no verifier can follow later — which is exactly what
    /// happened to epochs 4336 and 4474 (§50.1).
    #[test]
    fn a_vanished_predecessor_stops_anchoring_instead_of_extending_the_chain() {
        let dir = tmp("gate");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let tx = s.in_flight().unwrap().id.clone();

        chain.0.borrow_mut().depth.insert(tx.clone(), 10);
        chain.0.borrow_mut().tip = 120;
        s.poll_once(&shared, 1).unwrap();
        assert_eq!(s.ledger().entries[0].status, Status::Confirmed);
        assert!(
            s.lineage_health().is_ok(),
            "healthy while the anchor is on the chain"
        );
        let sent = chain.0.borrow().broadcasts.len();

        // The settled anchor is reorged away.
        chain.0.borrow_mut().depth.remove(&tx);
        let err = s.poll_once(&shared, 2).unwrap_err();
        assert!(
            err.contains("refusing to anchor"),
            "stalls rather than extends: {}",
            err
        );
        assert_eq!(
            chain.0.borrow().broadcasts.len(),
            sent,
            "nothing new was sent"
        );
        assert!(
            s.lineage_health().is_err(),
            "and it is reported, not just refused"
        );
    }

    /// The repair has to be visible to the thing that decides whether a repair
    /// is needed. On 16 Sep all three re-anchors confirmed on Zcash with over
    /// 1,500 confirmations while the sequencer went on refusing to anchor,
    /// because `reorged` re-checked the *old* txid — which really was gone —
    /// and nothing had told the ledger about the new one.
    #[test]
    fn a_repaired_anchor_stops_being_reported_as_lost() {
        let dir = tmp("reanchor-clears");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        // Captured before it confirms: confirming clears the proposal, and the
        // repair needs the anchor itself.
        let anchor = { shared.lock().unwrap().proposed().copied().unwrap() };

        // Confirm it, then take that transaction off the chain — a reorg.
        let first = s.in_flight().unwrap().clone();
        chain.0.borrow_mut().depth.insert(first.id.clone(), 20);
        s.poll_once(&shared, 1).unwrap();
        chain.0.borrow_mut().depth.remove(&first.id);

        assert!(
            !s.reorged().unwrap().is_empty(),
            "the anchor is reported lost once its transaction is gone"
        );

        // Repair it the way the operator does, and let the replacement confirm.
        s.queue_reanchor(anchor);
        s.drain_reanchors();
        // The fake names transactions by how many it has taken, not by their
        // bytes — `broadcasts` holds hex.
        let replacement = format!("tx{}", chain.0.borrow().broadcasts.len());
        chain.0.borrow_mut().depth.insert(replacement.clone(), 20);

        assert!(
            s.reorged().unwrap().is_empty(),
            "once repaired it must stop being reported lost, or the node refuses for ever"
        );
        assert_eq!(
            s.ledger().entries.iter().filter(|e| e.status == Status::Confirmed).count(),
            1,
            "and §50.6 still holds: one confirmed entry, not two"
        );
    }

    /// Healing: the anchor goes back on the chain under a new transaction, and
    /// the ledger is left alone — its Zyn side settled long ago and must not
    /// be confirmed twice (§50.6).
    #[test]
    fn reanchoring_rebroadcasts_without_touching_the_ledger() {
        let dir = tmp("reanchor");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let first = s.in_flight().unwrap().clone();
        let entries_before = s.ledger().entries.len();
        let sent_before = chain.0.borrow().broadcasts.len();

        let anchor = { shared.lock().unwrap().proposed().copied().unwrap() };
        let txid = s.reanchor(&anchor).unwrap();

        assert_ne!(txid, first.id, "a new transaction");
        assert_eq!(
            chain.0.borrow().broadcasts.len(),
            sent_before + 1,
            "it was sent"
        );
        assert_eq!(
            s.ledger().entries.len(),
            entries_before,
            "no new ledger entry to confirm again"
        );
    }

    #[test]
    fn an_expired_transaction_is_abandoned_and_the_same_anchor_is_rebuilt() {
        let dir = tmp("expire");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let first = s.in_flight().unwrap().clone();
        // Unseen and past expiry.
        chain.0.borrow_mut().tip = first.expiry + 1;
        assert_eq!(s.poll_once(&shared, 1).unwrap(), None);
        assert_eq!(s.ledger().entries[0].status, Status::Abandoned);
        let second = s.in_flight().expect("rebuilt").clone();
        assert_ne!(second.id, first.id, "a new transaction");
        assert_eq!(second.nonce, first.nonce, "for the same anchor");
        assert_eq!(chain.0.borrow().broadcasts.len(), 2);
    }

    #[test]
    fn a_consensus_refusal_abandons_now_and_rebuilds_the_same_anchor() {
        let dir = tmp("consensus");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let first = s.in_flight().unwrap().clone();
        chain.0.borrow_mut().refuse = Some(
            "node refused: transaction did not pass consensus validation: unknown Ironwood anchor"
                .into(),
        );
        assert_eq!(s.poll_once(&shared, 1).unwrap(), None);
        assert_eq!(
            s.ledger().entries[0].status,
            Status::Abandoned,
            "a consensus refusal is final"
        );
        chain.0.borrow_mut().refuse = None;
        s.poll_once(&shared, 2).unwrap();
        let second = s.in_flight().expect("rebuilt").clone();
        assert_eq!(second.nonce, first.nonce, "same anchor");
        assert_ne!(second.id, first.id);
        // A transient refusal is not final.
        chain.0.borrow_mut().refuse = Some("node refused: mempool full".into());
        assert_eq!(s.poll_once(&shared, 3).unwrap(), None);
        assert_eq!(s.in_flight().unwrap().id, second.id, "still in flight");
    }

    /// BR-14: the node did not know the anchor, the rebroadcast came back
    /// "consensus" — because it had just been mined (its nullifiers are
    /// spent). Abandoned on that answer alone, its exits were paid again.
    /// It is looked up once more first.
    #[test]
    fn a_consensus_refusal_of_a_transaction_just_mined_is_not_abandoned() {
        let dir = tmp("consensus-race");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let first = s.in_flight().unwrap().clone();
        chain.0.borrow_mut().refuse = Some(
            "node refused: transaction did not pass consensus validation: duplicate nullifier".into(),
        );
        chain.0.borrow_mut().mined_on_refusal = Some((first.id.clone(), 1));
        assert_eq!(s.poll_once(&shared, 1).unwrap(), None);
        assert_eq!(s.ledger().entries[0].status, Status::Broadcast, "seen on chain: followed, not abandoned");
        assert!(s.take_dropped().is_empty(), "no exit it carried is released");
    }

    #[test]
    fn an_unfunded_anchor_waits_and_keeps_the_proposal() {
        let dir = tmp("unfunded");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(
            chain.clone(),
            FakeBuilder {
                fail: true,
                ..Default::default()
            },
            10,
            &dir,
            1,
        )
        .unwrap();
        let shared = node();
        assert!(s.poll_once(&shared, 0).is_err());
        assert!(s.in_flight().is_none());
        assert!(
            shared.lock().unwrap().proposed().is_some(),
            "the proposal stays for the next pass"
        );
        s.builder.fail = false;
        assert_eq!(s.poll_once(&shared, 1).unwrap(), None);
        assert!(s.in_flight().is_some());
    }

    #[test]
    fn a_restarted_node_confirms_an_anchor_it_can_reproduce() {
        let dir = tmp("restart");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let entry = s.in_flight().unwrap().clone();
        // "Restart": a node with the same pending epochs but no proposal.
        let restarted = {
            let n = shared.lock().unwrap();
            let mut fresh = Node::resume(n.state().clone(), *n.policy(), Economics::flat(1), 0)
                .with_manual_anchoring();
            fresh.restore_pending(n.pending().to_vec());
            Arc::new(Mutex::new(fresh))
        };
        chain.0.borrow_mut().depth.insert(entry.id.clone(), 10);
        let c = s
            .poll_once(&restarted, 5)
            .unwrap()
            .expect("confirmed after restart");
        assert_eq!(c.anchor.id(), entry.nonce);
        assert_eq!(restarted.lock().unwrap().ledger().len(), 1);
    }

    /// 30 Sep: an anchor in flight, the node restarted, and it kept sealing on
    /// its clock. It proposed over every pending epoch, which is not the
    /// anchor on Zcash, and refused to confirm that anchor for ever.
    fn restart_with(n: &Node<SwapState>, pending: bool) -> SharedOf<SwapState> {
        let mut fresh = Node::resume(n.state().clone(), *n.policy(), Economics::flat(1), 0).with_manual_anchoring();
        if pending {
            fresh.restore_pending(n.pending().to_vec());
        }
        // Another epoch seals, and the timer proposes over what is pending.
        for _ in 0..10 {
            let d = Intent::next_deposit(fresh.state(), [1u8; 32], XZEC, Fixed::whole(1), [0u8; 32]);
            fresh.submit_operator(d, 0);
        }
        fresh.propose_anchor(0);
        Arc::new(Mutex::new(fresh))
    }

    #[test]
    fn a_restarted_node_that_sealed_more_still_confirms_the_anchor_in_flight() {
        let dir = tmp("restart-more");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let entry = s.in_flight().unwrap().clone();
        let restarted = restart_with(&shared.lock().unwrap(), true);
        assert_eq!(restarted.lock().unwrap().pending().len(), 2);
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        chain.0.borrow_mut().depth.insert(entry.id.clone(), 10);
        let c = s.poll_once(&restarted, 5).unwrap().expect("confirmed after restart");
        assert_eq!(c.anchor.id(), entry.nonce);
        assert_eq!(c.anchor.epochs, 1, "exactly the epochs it covered");
        assert_eq!(restarted.lock().unwrap().pending().len(), 1, "the later epoch waits for the next anchor");
    }

    #[test]
    fn an_anchor_whose_epochs_a_restart_lost_does_not_stop_anchoring() {
        let dir = tmp("restart-lost");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let entry = s.in_flight().unwrap().clone();
        let restarted = restart_with(&shared.lock().unwrap(), false);
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        chain.0.borrow_mut().depth.insert(entry.id.clone(), 10);
        assert_eq!(s.poll_once(&restarted, 5).unwrap(), None, "not accepted: the node cannot reproduce it");
        assert_eq!(s.ledger().entries[0].status, Status::Confirmed, "its transaction is settled on Zcash");
        assert_eq!(s.builder.settled, vec![(ValuePool::Ironwood, vec![7, 9])], "and its notes are spent");
        let next = s.in_flight().expect("anchoring goes on");
        assert_ne!(next.nonce, entry.nonce);
        assert!(restarted.lock().unwrap().ledger().is_empty(), "nothing was accepted on its account");
    }

    #[test]
    fn an_anchor_this_process_sent_is_never_waved_through() {
        let dir = tmp("sent-here");
        let chain = FakeChain::default();
        chain.0.borrow_mut().tip = 100;
        let mut s = AnchorSettler::new(chain.clone(), FakeBuilder::default(), 10, &dir, 1).unwrap();
        let shared = node();
        s.poll_once(&shared, 0).unwrap();
        let entry = s.in_flight().unwrap().clone();
        // The node loses it without the settler restarting: that is not a
        // restart, so it stays an error rather than something to step past.
        shared.lock().unwrap().withdraw_proposal();
        let lost = restart_with(&shared.lock().unwrap(), false);
        chain.0.borrow_mut().depth.insert(entry.id.clone(), 10);
        assert!(s.poll_once(&lost, 5).is_err());
        assert_eq!(s.ledger().entries[0].status, Status::Broadcast);
    }

    #[test]
    fn the_memo_field_is_the_anchor_memo_zero_padded() {
        let shared = node();
        let a = shared.lock().unwrap().propose_anchor(0).unwrap();
        let f = anchor_memo_field(&a);
        assert_eq!(&f[..zyn::anchor::MEMO_LEN], &a.memo()[..]);
        assert!(f[zyn::anchor::MEMO_LEN..].iter().all(|b| *b == 0));
        assert!(zyn_custody::memo::is_anchor(&f));
    }
}
