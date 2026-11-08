//! Promotion, in process: a journal and bundles written the way the node
//! writes them, rebuilt into a data directory, resumed, and extended (§32.8).
//!
//! The drill (`standby_drill.rs`) runs the binaries; this pins the rules the
//! promotion rests on, including the paths the drill does not take — epochs
//! recovered from the old sequencer's disk, and copies that were tampered with.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ed25519_dalek::SigningKey;
use objectvm::{Limits, ObjectVm, Op};
use zyn::journal::Journal;
use zyn_vm::spec::MicrochainVm;
use zynzapd::object_verify::DEFAULT_MAX_IO;
use zynzapd::standby::{self, Handoff, Terms, TermSig};

const CHAIN: u32 = 212;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zyn-standby-promote-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn policy() -> zyn::epoch::EpochPolicy {
    zyn::epoch::EpochPolicy { intents_per_epoch: 1_000, epochs_per_anchor: u64::MAX, max_seconds_per_epoch: u64::MAX, max_seconds_per_anchor: u64::MAX }
}

struct Seq {
    node: zyn::Node<ObjectVm>,
    journal: Arc<Mutex<Journal>>,
    dir: PathBuf,
    bps: u32,
}

impl Seq {
    fn new(dir: &Path) -> Seq {
        let journal = Arc::new(Mutex::new(Journal::open(dir, CHAIN).unwrap()));
        let node = zyn::Node::new(CHAIN, Limits { max_io: DEFAULT_MAX_IO }, policy(), zyn::Economics::flat(1))
            .with_recorder(Box::new(zynzapd::boot::JournalRecorder(Arc::clone(&journal))));
        Seq { node, journal, dir: dir.to_path_buf(), bps: 0 }
    }

    fn resumed(dir: &Path, vm: ObjectVm, ledger: zyn::anchor::Ledger, pending: Vec<zyn::node::Sealed<ObjectVm>>) -> Seq {
        let journal = Arc::new(Mutex::new(Journal::open(dir, CHAIN).unwrap()));
        let mut node = zyn::Node::resume_with_ledger(vm, policy(), zyn::Economics::flat(1), ledger, 0)
            .with_recorder(Box::new(zynzapd::boot::JournalRecorder(Arc::clone(&journal))));
        node.restore_pending(pending);
        Seq { node, journal, dir: dir.to_path_buf(), bps: 100 }
    }

    /// One operator intent in the open epoch.
    fn intent(&mut self) {
        self.bps += 1;
        let step = self.node.submit_operator(Op::SetFees { program: zyn_vm::program::configure_fees(), bridge_bps: self.bps }, 0);
        assert!(!step.receipts.iter().any(ObjectVm::rejected), "{:?}", step.receipts);
    }

    fn epoch(&mut self) -> zyn_vm::Checkpoint {
        self.intent();
        let cp = self.node.seal_now(0).expect("seals");
        self.journal.lock().unwrap().sync().unwrap();
        cp
    }

    /// Anchor what is pending and publish its bundle under `da`.
    fn anchor(&mut self, da: &Path, sign: Option<(u64, &SigningKey)>) -> zyn::anchor::Anchor {
        let a = self.node.anchor_now(0).expect("anchors");
        self.journal.lock().unwrap().sync().unwrap();
        let b = zynzapd::publish::bundle_for::<ObjectVm>(&self.node, &self.dir, CHAIN, &a, "local", a.checkpoint.epoch + 1).unwrap();
        zynzapd::publish::write_local(da, CHAIN, &b).unwrap();
        if let Some((term, key)) = sign {
            let s = TermSig::sign(CHAIN, term, a.id(), key);
            std::fs::write(da.join(standby::term_sig_rel(CHAIN, a.checkpoint.epoch)), s.encode()).unwrap();
        }
        a
    }
}

fn handoff(terms: &Terms, rebuilt: &standby::Rebuilt, seq: &SigningKey, fence: &SigningKey) -> Handoff {
    standby::next_handoff(CHAIN, terms, rebuilt, seq.verifying_key().to_bytes(), 1).signed(fence)
}

/// The whole path: anchors on the DA, two sealed epochs past the last one on
/// the old disk, an open epoch that is not adopted; promote; resume; the new
/// term's first anchor covers the adopted epochs and verifies from genesis.
#[test]
fn a_promotion_resumes_at_the_last_sealed_epoch_and_extends_it() {
    let root = tmp("whole");
    let (old, da) = (root.join("old"), root.join("da"));
    let mut a = Seq::new(&old);
    for _ in 0..2 {
        a.epoch();
    }
    a.anchor(&da, None);
    for _ in 0..2 {
        a.epoch();
    }
    a.anchor(&da, None);
    // Past the last anchor: sealed on the old box, never published.
    a.epoch();
    let last_sealed = a.epoch();
    let root_at_last_seal = a.node.state().state_root();
    let seq_at_last_seal = a.node.state().seq();
    // And an intent the old sequencer applied but never sealed.
    a.intent();
    a.journal.lock().unwrap().sync().unwrap();
    drop(a);

    let fence = SigningKey::from_bytes(&[0xF1; 32]);
    let seq_key = SigningKey::from_bytes(&[0x51; 32]);
    let mut terms = Terms::new(CHAIN, vec![fence.verifying_key().to_bytes()]);

    let bundles = standby::read_da_root(&da, CHAIN, None).unwrap();
    assert_eq!(bundles.len(), 2);
    let next = bundles.last().unwrap().entry.epoch + 1;
    let (extra, dropped) = standby::read_extra_journal(&zyn::journal::dir_for(&old, CHAIN), CHAIN, next).unwrap();
    assert_eq!(extra.len(), 2, "the two sealed epochs past the anchor are adopted");
    assert!(dropped.unwrap().contains("never sealed"), "the open epoch is not");

    let rebuilt = standby::rebuild(CHAIN, DEFAULT_MAX_IO, &bundles, &extra, &terms).unwrap();
    assert_eq!(rebuilt.base, last_sealed, "the base is exactly the last sealed epoch");
    assert_eq!(rebuilt.vm.state_root(), root_at_last_seal, "byte-identical state");
    assert_eq!(rebuilt.vm.seq(), seq_at_last_seal);
    assert_eq!(rebuilt.pending.len(), 2);

    let h = handoff(&terms, &rebuilt, &seq_key, &fence);
    assert_eq!((h.term, h.from_epoch, h.base_root, h.base_seq), (1, last_sealed.epoch + 1, last_sealed.state_root, last_sealed.seq));
    assert_eq!(h.anchor_root, bundles.last().unwrap().anchor.checkpoint.state_root);
    terms.accept(h).unwrap();

    let new = root.join("new");
    standby::write_data_dir(&new, CHAIN, &rebuilt, &terms, &bundles, 42).unwrap();
    assert!(standby::write_data_dir(&new, CHAIN, &rebuilt, &terms, &bundles, 42).is_err(), "never over a chain that is there");
    assert_eq!(standby::promoted_not_before(&new, CHAIN), Some(42));
    // The journal is the old one, byte for byte, and stops at the base.
    for n in 0..=last_sealed.epoch {
        assert_eq!(
            std::fs::read(zyn::journal::epoch_path(&old, CHAIN, n)).unwrap(),
            std::fs::read(zyn::journal::epoch_path(&new, CHAIN, n)).unwrap(),
            "epoch {n}"
        );
    }
    assert!(!zyn::journal::epoch_path(&new, CHAIN, last_sealed.epoch + 1).exists());
    // What the node reads at start.
    let vm = ObjectVm::decode(&std::fs::read(new.join(format!("chain-{CHAIN}.object-state"))).unwrap()).unwrap();
    assert_eq!(vm.state_root(), root_at_last_seal);
    let store = zyn::store::FileStore::new(&new).unwrap();
    let ledger = store.load_ledger(CHAIN).unwrap().unwrap();
    assert_eq!(ledger.len(), 2);
    let pending = store.load_pending::<ObjectVm>(CHAIN).unwrap();
    assert_eq!(pending.len(), 2);
    let mut local = Terms::new(CHAIN, vec![fence.verifying_key().to_bytes()]);
    local.load_dir(&standby::local_terms_dir(&new, CHAIN)).unwrap();
    assert_eq!(local.current(), 1);

    // Resume and extend: the first anchor of term 1 covers the adopted epochs.
    let mut b = Seq::resumed(&new, vm, ledger, pending);
    b.epoch();
    let a3 = b.anchor(&new.join("da"), Some((1, &seq_key)));
    assert_eq!(a3.previous_root, h.anchor_root);
    assert_eq!(a3.epochs, 3, "two adopted epochs and one new");
    drop(b);

    // A follower replays all three anchors from genesis, under the terms.
    let all = standby::read_da_root(&new.join("da"), CHAIN, None).unwrap();
    assert_eq!(all.len(), 3);
    standby::rebuild(CHAIN, DEFAULT_MAX_IO, &all, &[], &local).expect("the extended chain verifies");
    // Without the new term's signature the same anchor is refused.
    std::fs::remove_file(new.join("da").join(standby::term_sig_rel(CHAIN, a3.checkpoint.epoch))).unwrap();
    let unsigned = standby::read_da_root(&new.join("da"), CHAIN, None).unwrap();
    assert!(standby::rebuild(CHAIN, DEFAULT_MAX_IO, &unsigned, &[], &local).unwrap_err().contains("retired"));
}

/// The fork case at promotion: the retired sequencer kept going and its
/// anchor reached the DA. Promoting over it (term 2) or replaying it under
/// term 1 both refuse.
#[test]
fn the_retired_sequencers_anchor_is_refused_past_the_handoff() {
    let root = tmp("retired");
    let (old, da) = (root.join("old"), root.join("da"));
    let mut a = Seq::new(&old);
    a.epoch();
    a.anchor(&da, None);
    let fence = SigningKey::from_bytes(&[0xF1; 32]);
    let seq_key = SigningKey::from_bytes(&[0x51; 32]);
    let mut terms = Terms::new(CHAIN, vec![fence.verifying_key().to_bytes()]);
    let bundles = standby::read_da_root(&da, CHAIN, None).unwrap();
    let rebuilt = standby::rebuild(CHAIN, DEFAULT_MAX_IO, &bundles, &[], &terms).unwrap();
    terms.accept(handoff(&terms, &rebuilt, &seq_key, &fence)).unwrap();
    // The old sequencer, unaware, seals and anchors past the handoff.
    a.epoch();
    a.anchor(&da, None);
    let forked = standby::read_da_root(&da, CHAIN, None).unwrap();
    assert!(standby::rebuild(CHAIN, DEFAULT_MAX_IO, &forked, &[], &terms).unwrap_err().contains("retired"));
    // Signed by the old box with some key of its own is no better.
    let rogue_key = SigningKey::from_bytes(&[0x66; 32]);
    let last = forked.last().unwrap();
    std::fs::write(da.join(standby::term_sig_rel(CHAIN, last.entry.epoch)), TermSig::sign(CHAIN, 1, last.entry.anchor_id, &rogue_key).encode()).unwrap();
    let forked = standby::read_da_root(&da, CHAIN, None).unwrap();
    assert!(standby::rebuild(CHAIN, DEFAULT_MAX_IO, &forked, &[], &terms).is_err());
}

#[test]
fn a_tampered_copy_is_refused() {
    let root = tmp("tampered");
    let (old, da) = (root.join("old"), root.join("da"));
    let mut a = Seq::new(&old);
    a.epoch();
    a.epoch();
    let first = a.anchor(&da, None);
    a.epoch();
    a.anchor(&da, None);
    drop(a);
    let terms = Terms::new(CHAIN, vec![]);
    assert!(standby::rebuild(CHAIN, DEFAULT_MAX_IO, &standby::read_da_root(&da, CHAIN, None).unwrap(), &[], &terms).is_ok());

    // A journal with one byte changed does not reach the anchored root.
    let j = da.join(zynzapd::publish::rel_dir(CHAIN, first.checkpoint.epoch)).join("intents").join("epoch-1.intents");
    let good = std::fs::read(&j).unwrap();
    let mut bad = good.clone();
    let at = bad.len() - 40;
    bad[at] ^= 1;
    std::fs::write(&j, &bad).unwrap();
    assert!(standby::rebuild(CHAIN, DEFAULT_MAX_IO, &standby::read_da_root(&da, CHAIN, None).unwrap(), &[], &terms).is_err());
    std::fs::write(&j, &good).unwrap();

    // An anchor.bin that is not the anchor the index lists.
    let a_rel = da.join(zynzapd::publish::rel_dir(CHAIN, first.checkpoint.epoch)).join("anchor.bin");
    let a_good = std::fs::read(&a_rel).unwrap();
    let mut other = first;
    other.actions += 1;
    std::fs::write(&a_rel, other.encode()).unwrap();
    assert!(standby::read_da_root(&da, CHAIN, None).unwrap_err().contains("not the anchor"));
    std::fs::write(&a_rel, b"rubbish").unwrap();
    assert!(standby::read_da_root(&da, CHAIN, None).is_err());
    std::fs::write(&a_rel, &a_good).unwrap();

    // A handoff that claims a base this history never had.
    let fence = SigningKey::from_bytes(&[0xF1; 32]);
    let mut t = Terms::new(CHAIN, vec![fence.verifying_key().to_bytes()]);
    let bundles = standby::read_da_root(&da, CHAIN, None).unwrap();
    let rebuilt = standby::rebuild(CHAIN, DEFAULT_MAX_IO, &bundles, &[], &t).unwrap();
    let mut h = standby::next_handoff(CHAIN, &t, &rebuilt, [0x22; 32], 1);
    h.sequencer = SigningKey::from_bytes(&[0x22; 32]).verifying_key().to_bytes();
    h.base_root = [0x99; 32];
    t.accept(h.signed(&fence)).unwrap();
    assert!(standby::rebuild(CHAIN, DEFAULT_MAX_IO, &bundles, &[], &t).unwrap_err().contains("continues from root"));

    // An extra journal that does not continue where the anchors stop.
    let wrong = vec![(rebuilt.base.epoch + 2, good.clone())];
    assert!(standby::rebuild(CHAIN, DEFAULT_MAX_IO, &bundles, &wrong, &Terms::new(CHAIN, vec![])).is_err());
    // Nor one from another chain's journal directory.
    assert!(standby::read_extra_journal(&zyn::journal::dir_for(&old, CHAIN), 999, 0).is_err());
}
