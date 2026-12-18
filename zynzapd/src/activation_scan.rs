//! The activation scan (DECISIONS §194.4): before a live chain takes a gated
//! rule, replay its whole journal and ask, for every record, whether it would
//! have gone differently had the rule been active when it was applied.
//!
//! The replay is the replica's: every record is decoded and authorized with
//! `decode_authorized` against the state it applies to, and applied with
//! `apply_committed`, exactly as ZynScan and `zyn-object-replica` do. Nothing
//! is parsed by hand. For each record the scan applies it twice more on
//! copies of the state it met: once with every gate forced on
//! (`objectvm::probe`), and, only when that differs from what really
//! happened, once per gate to say which rule it was.
//!
//! What it concludes is `clean`, `review` or `partial` (C-7): partial when it
//! probed from a later epoch than genesis or its journal does not reach the
//! node's epoch, so it never calls a view it did not have clean.
//!
//! # Activation and the rate epochs seal at (C-6)
//!
//! An activation is an epoch, and anyone with funds can make epochs seal
//! faster than history did (64 accepted intents seal one). The proposal's lead
//! time assumes the fastest gap the chain has shown, which an attacker can
//! beat. A Zcash-height bound beside the epoch would not move with them, but
//! the VM has no Zcash clock it can rely on: its only one (`dao_clock`) is
//! posted by the operator and only on chains with a DAO, and the typed-EVM
//! gate is checked in signature verification, which sees the epoch and not
//! the state. Threading state through every VM's verification for this is a
//! larger change than the risk. So safety does not rest on the lead time: the
//! proposal names a hold file, and a sequencer whose build lacks the
//! proposal's constants applies and seals nothing from one epoch before the
//! activation (`zyn-object-node`, `activation_hold`). However fast epochs
//! seal, the old build never journals a record in an epoch the new rules
//! govern; the chain waits for the new build. The lead time decides only how
//! long that wait might be.
//!
//! What it concludes is advice, and nothing here writes to the chain, its
//! data directory or any constant. The activation constants are compiled in;
//! the proposal says which to set, and a rebuild and the rollout's phase 5
//! carry them.

use std::collections::BTreeMap;
use std::path::Path;

use objectvm::probe::{self, Gate};
use objectvm::{ObjectVm, Op, Receipt};
use zyn_vm::spec::MicrochainVm;

/// Findings kept in full per gate; the rest are only counted.
pub const EXAMPLES_PER_GATE: usize = 20;

/// One record that would have gone differently under a gate.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Finding {
    pub gate: Gate,
    pub epoch: u64,
    pub seq: u64,
    /// The op's kind (its variant), never its fields: no account or amount
    /// leaves the scan.
    pub kind: String,
    /// What the record did, and what it would have done: a refusal's reason
    /// or the receipt's kind.
    pub live: String,
    pub probed: String,
    /// The receipts differ. When false, the receipts are the same and only
    /// the state the record left behind differs.
    pub receipt_differs: bool,
}

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Tally {
    pub records: u64,
    pub receipt_differs: u64,
    pub state_only: u64,
    pub first_epoch: Option<u64>,
    pub last_epoch: Option<u64>,
    pub examples: Vec<Finding>,
}

/// What the state at the end of the journal holds that a rule, once active,
/// would meet: things already in place, which the rule does not revisit but
/// which a holder may trip over afterwards.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct TipState {
    /// Live listings priced above `MAX_LISTING_PRICE`.
    pub offers_over_cap: usize,
    /// Unpaid exits the exit rules would refuse to take today.
    pub unpaid_exits_breaking_rules: usize,
    /// Collections selling on unbacked credit.
    pub unbacked_sales: usize,
    /// Listing records kept without a live offer (cancelled, under VM-3).
    pub listing_records_without_offer: usize,
    /// Whether the witness state is empty (it must be, before activation).
    pub witness_empty: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Scan {
    pub chain: u32,
    /// Records replayed, seals included.
    pub records: u64,
    /// The last sealed epoch, if any.
    pub sealed_through: Option<u64>,
    /// The root that seal committed.
    pub sealed_root: Option<[u8; 32]>,
    /// Sealed roots of the last epochs, for checking against an anchor.
    pub recent_roots: BTreeMap<u64, [u8; 32]>,
    /// Records of the open epoch (after the last seal) that were replayed.
    pub open_records: u64,
    /// When each of the last sealed epochs was written (file mtime, seconds).
    pub seal_times: Vec<u64>,
    pub tallies: BTreeMap<Gate, Tally>,
    /// Records that differed only with every gate on at once.
    pub combined_only: u64,
    /// EVM-signed records (`objectvm::typed::typed_from`): their signatures
    /// cover the opaque rendering, so under the typed one each would stop
    /// verifying. Activation applies only from its epoch, so old ones keep
    /// replaying; the count says how many wallets signed this way.
    pub evm_signed: Tally,
    /// Delegations an EVM wallet signed (the intent is the session key's).
    pub evm_delegations: u64,
    pub tip: TipState,
    /// The first epoch probed (`--probe-from`); records before it were
    /// replayed and not probed.
    pub probe_from: u64,
}

/// What the scan concludes (C-7).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// Every record from genesis was probed, none would have gone otherwise,
    /// and the end state, which is the node's, holds nothing a rule meets.
    Clean,
    /// Something would have gone otherwise, or the end state holds something
    /// a rule meets: read it before setting the constants.
    Review,
    /// The scan did not see the whole chain: history was skipped
    /// (`--probe-from`), or the journal does not reach the node's epoch, so
    /// the end state is not the node's. It concludes nothing either way.
    Partial,
}

impl Verdict {
    pub fn name(self) -> &'static str {
        match self {
            Verdict::Clean => "clean",
            Verdict::Review => "review",
            Verdict::Partial => "partial",
        }
    }
}

impl TipState {
    /// Nothing in the end state that a rule, once active, meets.
    pub fn is_clear(&self) -> bool {
        self.offers_over_cap == 0 && self.unpaid_exits_breaking_rules == 0 && self.unbacked_sales == 0 && self.witness_empty
    }
}

impl Scan {
    /// No historical record would have gone differently.
    pub fn no_findings(&self) -> bool {
        self.tallies.values().all(|t| t.records == 0) && self.combined_only == 0 && self.evm_signed.records == 0
    }

    /// The epoch the journal is open in: the one after its last seal.
    pub fn open_epoch(&self) -> u64 {
        self.sealed_through.map_or(0, |e| e.saturating_add(1))
    }

    /// Why the scan saw less than the whole chain at `tip_epoch` (the node's
    /// current epoch), if it did.
    pub fn partial(&self, tip_epoch: u64) -> Option<String> {
        if self.probe_from > 0 {
            return Some(format!("records before epoch {} were replayed but not probed (--probe-from {})", self.probe_from, self.probe_from));
        }
        if self.open_epoch() != tip_epoch {
            return Some(format!(
                "the journal is open in epoch {} and the node in epoch {tip_epoch}: the end state scanned is not the node's",
                self.open_epoch()
            ));
        }
        None
    }

    /// The verdict at `tip_epoch` (C-7): never `clean` on a partial view.
    pub fn verdict(&self, tip_epoch: u64) -> Verdict {
        if self.partial(tip_epoch).is_some() {
            Verdict::Partial
        } else if !self.no_findings() || !self.tip.is_clear() {
            Verdict::Review
        } else {
            Verdict::Clean
        }
    }

    /// Clean for the journal as scanned: no findings, nothing in the end
    /// state, and every record probed. [`Scan::verdict`] also checks the
    /// journal reaches the node's epoch.
    pub fn clean(&self) -> bool {
        self.probe_from == 0 && self.no_findings() && self.tip.is_clear()
    }
}

/// How many sealed epochs' roots and times are kept.
const RECENT: usize = 2000;

/// The variant name of an op: `Withdraw { .. }` → `Withdraw`.
fn kind_of(op: &Op) -> String {
    let d = format!("{op:?}");
    d.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap_or("").to_string()
}

/// A receipt list as a reason (a refusal) or its kinds, without fields.
fn summary(r: &[Receipt]) -> String {
    let parts: Vec<String> = r
        .iter()
        .map(|x| match x {
            Receipt::Refused(why) => format!("refused: {why}"),
            other => {
                let d = format!("{other:?}");
                d.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap_or("").to_string()
            }
        })
        .collect();
    parts.join(", ")
}

/// What one record would have done under each gate, given the state it met
/// (`pre`) and what it really did (`live`, leaving `after`). `apply` applies
/// the record to a state. Empty when no gate changes anything.
pub fn probe_record(
    pre: &ObjectVm,
    live: &[Receipt],
    after: &ObjectVm,
    apply: &dyn Fn(&mut ObjectVm) -> Vec<Receipt>,
) -> (Vec<(Gate, bool, String)>, bool) {
    let mut all = pre.clone();
    let r_all = {
        let _g = probe::force(&Gate::ALL);
        apply(&mut all)
    };
    if r_all == live && all == *after {
        return (Vec::new(), false);
    }
    let mut out = Vec::new();
    for g in Gate::ALL {
        let mut one = pre.clone();
        let r = {
            let _g = probe::force(&[g]);
            apply(&mut one)
        };
        if r != live {
            out.push((g, true, summary(&r)));
        } else if one != *after {
            out.push((g, false, summary(&r)));
        }
    }
    let combined = out.is_empty();
    (out, combined)
}

/// Progress, every this many epochs, to `progress`.
pub const PROGRESS_EVERY: u64 = 1000;

/// Replay the local journal of `chain` under `data` (the node's data
/// directory, which holds `journal/`) from genesis, probing every record from
/// `probe_from` on.
pub fn scan_journal(
    data: &Path,
    chain: u32,
    max_io: u32,
    probe_from: u64,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Scan, String> {
    if probe::any_forced() {
        return Err("a gate is already forced on this thread; refusing to scan".into());
    }
    let mut vm = crate::object_verify::fresh(chain, max_io);
    let mut scan = Scan {
        chain,
        records: 0,
        sealed_through: None,
        sealed_root: None,
        recent_roots: BTreeMap::new(),
        open_records: 0,
        seal_times: Vec::new(),
        tallies: BTreeMap::new(),
        combined_only: 0,
        evm_signed: Tally::default(),
        evm_delegations: 0,
        tip: TipState::default(),
        probe_from,
    };
    let mut epoch = 0u64;
    loop {
        let path = zyn::journal::epoch_path(data, chain, epoch);
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let file = zyn::journal::read_epoch(&bytes).map_err(|e| format!("epoch {epoch}: the journal does not parse: {e:?}"))?;
        if file.version != 2 {
            return Err(format!("epoch {epoch} is a version {} journal; the scan reads version 2", file.version));
        }
        if file.chain_id != chain || file.epoch != epoch {
            return Err(format!("{} is not chain {chain} epoch {epoch}", path.display()));
        }
        let mut sealed = false;
        for (seq, record) in &file.records {
            if sealed {
                return Err(format!("epoch {epoch} holds records after its seal (seq {seq})"));
            }
            let expected = vm.seq() + 1;
            if *seq != expected {
                return Err(format!("sequence gap in epoch {epoch}: expected {expected}, got {seq}"));
            }
            let op = zyn_vm::verify::decode_authorized::<ObjectVm>(record, &vm)
                .map_err(|e| format!("seq {seq} does not verify: {e:?}"))?
                .into_intent();
            let (schemes, owner) = zyn_vm::verify::committed_schemes(record).map_err(|e| format!("seq {seq}: {e:?}"))?;
            if schemes.contains(&zyn_vm::auth::Scheme::Secp256k1Eip712) {
                let t = &mut scan.evm_signed;
                t.records += 1;
                t.receipt_differs += 1;
                t.first_epoch.get_or_insert(epoch);
                t.last_epoch = Some(epoch);
            }
            if owner == Some(zyn_vm::auth::Scheme::Secp256k1Eip712) {
                scan.evm_delegations += 1;
            }
            let mut next = vm.clone();
            let live = next.apply_committed(*seq, &op, record);
            if epoch >= probe_from {
                let apply = |v: &mut ObjectVm| v.apply_committed(*seq, &op, record);
                let (found, combined) = probe_record(&vm, &live, &next, &apply);
                if combined {
                    scan.combined_only += 1;
                }
                for (gate, receipt_differs, probed) in found {
                    let t = scan.tallies.entry(gate).or_default();
                    t.records += 1;
                    if receipt_differs {
                        t.receipt_differs += 1;
                    } else {
                        t.state_only += 1;
                    }
                    t.first_epoch.get_or_insert(epoch);
                    t.last_epoch = Some(epoch);
                    if t.examples.len() < EXAMPLES_PER_GATE {
                        t.examples.push(Finding {
                            gate,
                            epoch,
                            seq: *seq,
                            kind: kind_of(&op),
                            live: summary(&live),
                            probed,
                            receipt_differs,
                        });
                    }
                }
            }
            vm = next;
            scan.records += 1;
            if let Some(cp) = ObjectVm::sealed(&live) {
                sealed = true;
                scan.sealed_through = Some(epoch);
                scan.sealed_root = Some(cp.state_root);
                scan.recent_roots.insert(epoch, cp.state_root);
                if scan.recent_roots.len() > RECENT {
                    let first = *scan.recent_roots.keys().next().expect("not empty");
                    scan.recent_roots.remove(&first);
                }
                if let Some(t) = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                {
                    scan.seal_times.push(t.as_secs());
                    if scan.seal_times.len() > RECENT {
                        scan.seal_times.remove(0);
                    }
                }
            }
        }
        if !sealed {
            scan.open_records = file.records.len() as u64;
            break;
        }
        epoch += 1;
        if epoch % PROGRESS_EVERY == 0 {
            progress(epoch, scan.records);
        }
    }
    scan.tip = tip_state(&vm);
    Ok(scan)
}

/// What the end state holds that the rules will meet.
pub fn tip_state(vm: &ObjectVm) -> TipState {
    TipState {
        offers_over_cap: vm.offers.values().filter(|o| o.price_amount.0 > objectvm::MAX_LISTING_PRICE).count(),
        unpaid_exits_breaking_rules: vm
            .exits
            .iter()
            .filter(|e| e.paid_by.is_none() && vm.exit_refusal(&e.asset, e.amount).is_some())
            .count(),
        unbacked_sales: vm.market.open_terms.values().filter(|o| o.unbacked_credit).count(),
        listing_records_without_offer: vm.market.listings.keys().filter(|c| !vm.offers.contains_key(*c)).count(),
        witness_empty: vm.witness.is_empty(),
    }
}

// ---------------------------------------------------------------------------
// The proposal.
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ProposalInput {
    /// The epoch the chain is in now (the open epoch).
    pub tip_epoch: u64,
    /// The node's `ZYN_EPOCH_SECS` (it seals at least this often), if known.
    pub epoch_secs: Option<u64>,
    pub seal_times: Vec<u64>,
    /// How long the rollout may take, from now, before the rule turns on.
    pub lead_hours: u64,
    /// Epochs are rounded up to a multiple of this.
    pub round_epochs: u64,
    /// The Zcash tip and the node's bridge cursor, for `OUTPUT_REFS_FROM`
    /// (a Zcash height).
    pub zcash_tip: Option<u64>,
    pub bridge_cursor: Option<u64>,
    /// The shortest Zcash block time to assume (NU7: 25 s).
    pub block_secs: u64,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Proposal {
    pub epoch: u64,
    /// The fastest epoch the chain has sealed at (or may, by its config).
    pub assumed_epoch_secs: u64,
    pub output_refs_height: Option<u64>,
}

fn round_up(v: u64, to: u64) -> u64 {
    if to <= 1 {
        return v;
    }
    v.div_ceil(to).saturating_mul(to)
}

/// The fastest the chain seals: the 10th percentile of the recent gaps
/// between seals, and never slower than its configured epoch, at least 1 s.
/// Assuming fast epochs puts the activation later, never sooner.
pub fn fastest_epoch_secs(seal_times: &[u64], configured: Option<u64>) -> u64 {
    let mut t = seal_times.to_vec();
    t.sort_unstable();
    let mut gaps: Vec<u64> = t.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort_unstable();
    let observed = gaps.get(gaps.len() / 10).copied();
    let s = match (observed, configured) {
        (Some(o), Some(c)) => o.min(c),
        (Some(o), None) => o,
        (None, Some(c)) => c,
        (None, None) => 1,
    };
    s.max(1)
}

pub fn propose(i: &ProposalInput) -> Proposal {
    let secs = fastest_epoch_secs(&i.seal_times, i.epoch_secs);
    let lead = i.lead_hours.saturating_mul(3600);
    let epoch = round_up(i.tip_epoch.saturating_add(lead.div_ceil(secs)), i.round_epochs.max(1));
    let output_refs_height = match (i.zcash_tip, i.bridge_cursor) {
        (None, None) => None,
        (a, b) => {
            let base = a.unwrap_or(0).max(b.unwrap_or(0));
            Some(round_up(base.saturating_add(lead.div_ceil(i.block_secs.max(1))), 1000))
        }
    };
    Proposal { epoch, assumed_epoch_secs: secs, output_refs_height }
}

/// The compiled activation constants, by name, as the proposal names them.
pub fn compiled_consts() -> Vec<(&'static str, u64)> {
    vec![
        ("MAINNET_HARDENING_FROM", objectvm::MAINNET_HARDENING_FROM),
        ("TESTNET_HARDENING_FROM", objectvm::TESTNET_HARDENING_FROM),
        ("MAINNET_EXIT_RULES_FROM", objectvm::MAINNET_EXIT_RULES_FROM),
        ("TESTNET_EXIT_RULES_FROM", objectvm::TESTNET_EXIT_RULES_FROM),
        ("MAINNET_WITNESS_FROM", objectvm::witness::MAINNET_WITNESS_FROM),
        ("TESTNET_WITNESS_FROM", objectvm::witness::TESTNET_WITNESS_FROM),
        ("MAINNET_TYPED_FROM", objectvm::typed::MAINNET_TYPED_FROM),
        ("TESTNET_TYPED_FROM", objectvm::typed::TESTNET_TYPED_FROM),
        ("MAINNET_BONSAI_FROM", objectvm::MAINNET_BONSAI_FROM),
        ("TESTNET_BONSAI_FROM", objectvm::TESTNET_BONSAI_FROM),
        ("MAINNET_OUTPUT_REFS_FROM", crate::object_ingress::MAINNET_OUTPUT_REFS_FROM),
        ("TESTNET_OUTPUT_REFS_FROM", crate::object_ingress::TESTNET_OUTPUT_REFS_FROM),
    ]
}

/// Where each constant lives in the source tree.
pub fn const_file(name: &str) -> &'static str {
    if name.contains("WITNESS") {
        "objectvm/src/witness.rs"
    } else if name.contains("TYPED") {
        "objectvm/src/typed.rs"
    } else if name.contains("OUTPUT_REFS") {
        "zynzapd/src/object_ingress.rs"
    } else {
        "objectvm/src/lib.rs"
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The proposal file: `KEY=value` lines and `#` comments, read by
/// `ops/infra-rollout.sh` with grep, never sourced.
pub fn proposal_file(scan: &Scan, input: &ProposalInput, p: &Proposal, generated_at: u64) -> String {
    let net = if scan.chain == 26460 { "MAINNET" } else { "TESTNET" };
    let mut s = String::new();
    s.push_str("# Zyn activation proposal (zyn-activation-scan). Nothing was set: the constants are\n");
    s.push_str("# compiled in. Set the ones below, rebuild, then run ops/infra-rollout.sh phase5.\n");
    s.push_str(&format!("format=1\nchain={}\ngenerated_at={generated_at}\n", scan.chain));
    s.push_str(&format!("records={}\n", scan.records));
    match (scan.sealed_through, scan.sealed_root) {
        (Some(e), Some(r)) => s.push_str(&format!("sealed_through={e}\nsealed_root={}\n", hex(&r))),
        _ => s.push_str("sealed_through=none\n"),
    }
    s.push_str(&format!("tip_epoch={}\n", input.tip_epoch));
    s.push_str(&format!("lead_hours={}\nassumed_epoch_secs={}\n", input.lead_hours, p.assumed_epoch_secs));
    let verdict = scan.verdict(input.tip_epoch);
    s.push_str(&format!("verdict={}\n", verdict.name()));
    s.push_str(&format!("probe_from={}\n", scan.probe_from));
    if let Some(why) = scan.partial(input.tip_epoch) {
        s.push_str(&format!("# partial: {why}. Rerun from genesis on the node's own journal.\n"));
    }
    for g in Gate::ALL {
        let t = scan.tallies.get(&g).cloned().unwrap_or_default();
        s.push_str(&format!("findings_{}={}\n", g.name().replace('-', "_"), t.records));
    }
    s.push_str(&format!("findings_combined_only={}\n", scan.combined_only));
    s.push_str(&format!("evm_signed_records={}\nevm_delegations={}\n", scan.evm_signed.records, scan.evm_delegations));
    s.push_str(&format!(
        "tip_offers_over_cap={}\ntip_unpaid_exits_breaking_rules={}\ntip_unbacked_sales={}\ntip_witness_empty={}\n",
        scan.tip.offers_over_cap, scan.tip.unpaid_exits_breaking_rules, scan.tip.unbacked_sales, scan.tip.witness_empty
    ));
    s.push_str(&format!("proposed_epoch={}\n", p.epoch));
    s.push_str(&format!(
        "# C-6: before the first follower of phase 5 takes the new build, copy this file to the\n\
         # sequencer's data directory as activation-proposal-{}.txt (or name it in\n\
         # ZYN_ACTIVATION_PROPOSAL). The old build then stops at epoch {} however fast epochs\n\
         # seal, and waits for the build that carries these constants.\n",
        scan.chain,
        p.epoch.saturating_sub(1)
    ));
    s.push_str(&format!("{net}_HARDENING_FROM={}\n", p.epoch));
    s.push_str(&format!("{net}_EXIT_RULES_FROM={}\n", p.epoch));
    s.push_str("# Offline payments stay off unless you decide to run witnesses (a money and operator\n");
    s.push_str(&format!("# decision). To turn them on, set {net}_WITNESS_FROM to {} instead.\n", p.epoch));
    s.push_str(&format!("{net}_WITNESS_FROM={}\n", u64::MAX));
    s.push_str("# EVM signatures are checked against the typed rendering from this epoch. Every\n");
    s.push_str("# replica must run the build first: an old one would refuse a new EVM signature.\n");
    s.push_str(&format!("{net}_TYPED_FROM={}\n", p.epoch));
    s.push_str("# Post-quantum (Bonsai) accounts stay off unless you decide to open them. Every replica\n");
    s.push_str(&format!("# and proof guest must run the build first. To open them, set {net}_BONSAI_FROM to {}.\n", p.epoch));
    s.push_str(&format!("{net}_BONSAI_FROM={}\n", u64::MAX));
    match p.output_refs_height {
        Some(h) => s.push_str(&format!(
            "# A Zcash height, not an epoch: above the bridge cursor ({}) and the tip ({}).\n{net}_OUTPUT_REFS_FROM={h}\n",
            input.bridge_cursor.map_or("unknown".into(), |c| c.to_string()),
            input.zcash_tip.map_or("unknown".into(), |c| c.to_string()),
        )),
        None => s.push_str(&format!("# No Zcash tip or bridge cursor was given: {net}_OUTPUT_REFS_FROM is not proposed.\n")),
    }
    s
}

/// The report a person reads.
pub fn report(scan: &Scan, input: &ProposalInput, p: &Proposal) -> String {
    let net = if scan.chain == 26460 { "MAINNET" } else { "TESTNET" };
    let mut s = String::new();
    s.push_str(&format!("chain {}: {} records replayed from genesis", scan.chain, scan.records));
    match scan.sealed_through {
        Some(e) => s.push_str(&format!(", sealed through epoch {e} (root {})", hex(&scan.sealed_root.unwrap_or_default()))),
        None => s.push_str(", nothing sealed yet"),
    }
    s.push_str(&format!(", {} in the open epoch\n\n", scan.open_records));
    s.push_str("Gated rules, and the historical records each would have changed:\n");
    for g in Gate::ALL {
        let t = scan.tallies.get(&g).cloned().unwrap_or_default();
        if t.records == 0 {
            s.push_str(&format!("  {:<24} none\n", g.name()));
            continue;
        }
        s.push_str(&format!(
            "  {:<24} {} record(s): {} with another receipt, {} with the same receipt but other state; epochs {}..{}\n",
            g.name(),
            t.records,
            t.receipt_differs,
            t.state_only,
            t.first_epoch.unwrap_or(0),
            t.last_epoch.unwrap_or(0)
        ));
        for f in &t.examples {
            s.push_str(&format!("      epoch {} seq {} {}: did [{}], would [{}]\n", f.epoch, f.seq, f.kind, f.live, f.probed));
        }
    }
    if scan.combined_only > 0 {
        s.push_str(&format!("  {} record(s) differ only with every gate on together\n", scan.combined_only));
    }
    if scan.evm_signed.records == 0 {
        s.push_str(&format!("  {:<24} none (no EVM-signed record)\n", "typed-evm-signatures"));
    } else {
        s.push_str(&format!(
            "  {:<24} {} EVM-signed record(s), epochs {}..{}: each signed the opaque rendering and would not verify under the typed one; they keep replaying, since the rule starts at its epoch. Wallets that signed this way must re-sign after it.\n",
            "typed-evm-signatures",
            scan.evm_signed.records,
            scan.evm_signed.first_epoch.unwrap_or(0),
            scan.evm_signed.last_epoch.unwrap_or(0)
        ));
    }
    if scan.evm_delegations > 0 {
        s.push_str(&format!("  {} delegation(s) signed by an EVM wallet (their intents are signed by session keys)\n", scan.evm_delegations));
    }
    s.push_str("\nAlready in the state the rules will meet:\n");
    s.push_str(&format!("  live listings above the price cap:   {}\n", scan.tip.offers_over_cap));
    s.push_str(&format!("  unpaid exits the exit rules refuse:  {}\n", scan.tip.unpaid_exits_breaking_rules));
    s.push_str(&format!("  sales on unbacked credit:            {}\n", scan.tip.unbacked_sales));
    s.push_str(&format!("  witness state empty:                 {}\n", scan.tip.witness_empty));
    s.push_str(&format!(
        "\nVerdict: {}\n",
        match scan.verdict(input.tip_epoch) {
            Verdict::Clean => "clean. No historical record would have gone differently and the end state holds nothing the rules meet; activation at any later epoch moves no old root.".to_string(),
            Verdict::Review => "review. Old roots still do not move (a rule applies only from its epoch), but the records and end state above show what the rules now meet. Read them before you set the constants.".to_string(),
            Verdict::Partial => format!(
                "partial. {}. This scan concludes nothing; rerun it from genesis on the node's own journal.",
                scan.partial(input.tip_epoch).unwrap_or_default()
            ),
        }
    ));
    s.push_str(&format!(
        "\nProposed activation epoch: {} (now {}, lead {} h at the fastest {} s an epoch, rounded up).\n",
        p.epoch, input.tip_epoch, input.lead_hours, p.assumed_epoch_secs
    ));
    s.push_str("\nNothing was set. The constants are compiled in. To use this proposal:\n");
    s.push_str(&format!("  1. In {}: {net}_HARDENING_FROM and {net}_EXIT_RULES_FROM = {}\n", const_file("HARDENING"), p.epoch));
    match p.output_refs_height {
        Some(h) => s.push_str(&format!("  2. In {}: {net}_OUTPUT_REFS_FROM = {h} (a Zcash height)\n", const_file("OUTPUT_REFS"))),
        None => s.push_str(&format!("  2. {net}_OUTPUT_REFS_FROM: not proposed (no Zcash tip or bridge cursor given)\n")),
    }
    s.push_str(&format!("     {net}_TYPED_FROM in {} = {} (replicas upgrade first; phase 5 does)\n", const_file("TYPED"), p.epoch));
    s.push_str(&format!(
        "  3. {net}_WITNESS_FROM in {}: leave u64::MAX unless you decide to run witnesses; then {}\n",
        const_file("WITNESS"),
        p.epoch
    ));
    s.push_str("  4. Update the tests that pin these constants, run cargo test -p objectvm -p zynzapd, commit.\n");
    s.push_str("  5. Rebuild and run: ops/infra-rollout.sh phase5 <net> --proposal <this file>\n");
    s.push_str("     It checks the build's constants against this file and refuses if the epoch is too near.\n");
    s
}
