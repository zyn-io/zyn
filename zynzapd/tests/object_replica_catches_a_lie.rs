//! A replica is only worth running if it says no.
//!
//! Every test here builds a real journal the way the node writes one, then
//! asks the verifier about it. The passing case proves the check can be
//! satisfied; the rest prove it cannot be satisfied by a chain that cheated,
//! which is the only property that makes the passing case mean anything.

use ed25519_dalek::{Signer, SigningKey};
use objectvm::{Limits, ObjectVm, Op};
use zyn::journal::Journal;
use zyn_vm::auth::{account_of, signing_payload, Authorization, Scheme};
use zyn_vm::note_enc::{viewing_public, StaticSecret};
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::verify::{authorize_intent, encode_authorized, Authorized, Credential};
use zyn_vm::{program, Fixed};
use zynzapd::object_verify::{fresh, verify_epoch, Verdict, DEFAULT_MAX_IO};

const CHAIN: u32 = 212;
const ZEC: [u8; 32] = [0x7a; 32];

/// The account a key byte names — a holder who signs for themselves.
fn account(who: u8) -> AccountId {
    account_of(Scheme::Ed25519, SigningKey::from_bytes(&[who; 32]).verifying_key().as_bytes())
}

fn alice() -> AccountId {
    account(0xA1)
}

fn register_op(who: u8) -> Op {
    Op::Register {
        account: account(who),
        program: program::register_viewing_key(),
        viewing: viewing_public(&StaticSecret::from([who; 32])),
    }
}

/// `who`'s own signature over registering their account, checked as the
/// holders' door checks it.
fn signed_register(state: &ObjectVm, who: u8) -> Authorized<Op> {
    let key = SigningKey::from_bytes(&[who; 32]);
    let op = register_op(who);
    let auth = Authorization { chain_id: CHAIN, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: 1_000 };
    let cred = Credential::Ed25519 {
        key: key.verifying_key().to_bytes(),
        signature: key.sign(&signing_payload::<ObjectVm>(&auth, &op)).to_bytes(),
    };
    authorize_intent::<ObjectVm>(&[cred], &auth, op, state).expect("a holder's own signature")
}

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("zyn-replica-{}-{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A node set up as `zyn-object-node` sets one up — same limit, the journal
/// as its recorder — so the roots it anchors are the roots a replica has to
/// agree with, not ones this file computed its own way.
fn node(dir: &std::path::Path) -> zyn::Node<ObjectVm> {
    let journal = Journal::open(dir, CHAIN).expect("journal opens");
    zyn::Node::new(
        CHAIN,
        Limits { max_io: DEFAULT_MAX_IO },
        zyn::epoch::EpochPolicy {
            intents_per_epoch: 1_000,
            epochs_per_anchor: u64::MAX,
            max_seconds_per_epoch: u64::MAX,
            max_seconds_per_anchor: u64::MAX,
        },
        zyn::Economics::flat(1),
    )
    .with_recorder(Box::new(zynzapd::boot::JournalRecorder(std::sync::Arc::new(
        std::sync::Mutex::new(journal),
    ))))
}

fn register(n: &mut zyn::Node<ObjectVm>, who: u8) {
    let signed = signed_register(n.state(), who);
    let step = n.submit(signed, 0);
    assert!(!step.receipts.iter().any(ObjectVm::rejected), "{:?}", step.receipts);
}

/// One sealed epoch — a registration and a credit — and the root the node
/// anchors for it.
fn sealed_epoch(dir: &std::path::Path) -> (Vec<u8>, [u8; 32]) {
    let mut n = node(dir);
    register(&mut n, 0xA1);
    let credit = objectvm::ingress::credit(
        n.state(),
        ZEC,
        Fixed::whole(4),
        alice(),
        [0x01; 32],
        [0x02; 32],
        StaticSecret::from([0x03; 32]),
    )
    .expect("alice is registered");
    assert!(!n.submit_operator(credit, 0).receipts.iter().any(ObjectVm::rejected));
    n.seal_now(0).expect("seals");
    let anchor = n.anchor_now(0).expect("anchors");
    drop(n);
    let raw = std::fs::read(zyn::journal::epoch_path(dir, CHAIN, 0))
        .expect("the epoch file exists");
    (raw, anchor.checkpoint.state_root)
}

/// The honest case. Without this the rest prove only that the checker rejects
/// everything.
#[test]
fn an_honest_epoch_verifies() {
    let dir = tmp("honest");
    let (raw, root) = sealed_epoch(&dir);
    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    assert_eq!(
        verify_epoch(&raw, &root, &mut vm, &mut seq),
        Verdict::Verified { root }
    );
}

/// The claim the whole thing rests on: a root the intents do not produce is
/// rejected. This is a sequencer publishing a root it did not earn.
#[test]
fn a_root_the_intents_do_not_produce_is_rejected() {
    let dir = tmp("wrongroot");
    let (raw, root) = sealed_epoch(&dir);
    let mut lie = root;
    lie[0] ^= 0x01;

    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    match verify_epoch(&raw, &lie, &mut vm, &mut seq) {
        Verdict::Disagrees { why } => {
            assert!(why.contains("replaying"), "{why}");
        }
        other => panic!("a forged root must be rejected: {other:?}"),
    }
}

/// An epoch whose last record is not a seal is one the operator could still
/// be adding to, so a root over it commits to nothing.
#[test]
fn an_epoch_that_was_never_sealed_is_rejected() {
    let dir = tmp("unsealed");
    let mut vm = ObjectVm::genesis(CHAIN, Limits { max_io: 8 });
    let mut j = Journal::open(&dir, CHAIN).expect("journal opens");
    let signed = signed_register(&vm, 0xA1);
    vm.apply(1, signed.intent());
    let encoded = encode_authorized::<ObjectVm>(&signed);
    j.record(0, 1, &encoded).expect("records");
    j.sync().expect("flushes");

    let raw = std::fs::read(zyn::journal::epoch_path(&dir, CHAIN, 0)).unwrap();
    let mut v = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    match verify_epoch(&raw, &vm.state_root(), &mut v, &mut seq) {
        Verdict::Disagrees { why } => assert!(why.contains("seal"), "{why}"),
        other => panic!("an unsealed epoch must be rejected: {other:?}"),
    }
}

/// A journal with a record removed must not still reach the published root —
/// otherwise an operator could drop an intent they regretted.
#[test]
fn a_journal_with_an_intent_removed_is_rejected() {
    let dir = tmp("dropped");
    let (raw, root) = sealed_epoch(&dir);

    // Truncate to the header plus the first record, then re-seal nothing: the
    // file now claims fewer intents than the root was built from.
    let cut = raw.len() / 2;
    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    assert!(
        matches!(
            verify_epoch(&raw[..cut], &root, &mut vm, &mut seq),
            Verdict::Disagrees { .. }
        ),
        "a truncated journal must not verify"
    );
}

/// Bytes that are not a journal at all are refused rather than panicked on —
/// the input comes from a mirror nobody is asked to trust.
#[test]
fn rubbish_from_a_mirror_is_refused_not_panicked_on() {
    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    for bytes in [b"".to_vec(), b"ZYNJRNL2".to_vec(), vec![0xFF; 64]] {
        assert!(
            matches!(
                verify_epoch(&bytes, &[0u8; 32], &mut vm, &mut seq),
                Verdict::Disagrees { .. }
            ),
            "{bytes:?} must be refused"
        );
    }
}

/// `n` consecutive sealed epochs under one anchor, as the node makes them.
fn sealed_epochs(dir: &std::path::Path, n: u64) -> (Vec<Vec<u8>>, [u8; 32]) {
    let mut node = node(dir);
    for epoch in 0..n {
        register(&mut node, epoch as u8 + 1);
        node.seal_now(0).expect("seals");
    }
    let anchor = node.anchor_now(0).expect("anchors");
    assert_eq!(anchor.epochs, n);
    drop(node);
    let files = (0..n)
        .map(|e| std::fs::read(zyn::journal::epoch_path(dir, CHAIN, e)).unwrap())
        .collect();
    (files, anchor.checkpoint.state_root)
}

/// One anchor a day and a seal a minute: every real anchor covers many
/// epochs, and all of them are needed to reach its root.
#[test]
fn an_anchor_covering_several_epochs_verifies() {
    let dir = tmp("multi");
    let (files, root) = sealed_epochs(&dir, 3);
    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    assert_eq!(
        zynzapd::object_verify::verify_anchor(&files, &root, &mut vm, &mut seq),
        Verdict::Verified { root }
    );
}

/// Replaying only the anchored epoch — which the replica did — cannot reach
/// the root, and must say so rather than pass.
#[test]
fn skipping_a_covered_epoch_is_caught() {
    let dir = tmp("skip");
    let (files, root) = sealed_epochs(&dir, 3);
    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    let only_last = vec![files[2].clone()];
    assert!(matches!(
        zynzapd::object_verify::verify_anchor(&only_last, &root, &mut vm, &mut seq),
        Verdict::Disagrees { .. }
    ));
}

/// A sealed journal opens with the DA key under its own path, and not
/// otherwise. Without the key it is "cannot check", not a disagreement.
#[test]
fn a_sealed_journal_opens_only_with_the_key_and_its_own_path() {
    let key = [0x5A; 32];
    let rel = "chain-212/7/intents/epoch-7.intents";
    let plain = b"a journal".to_vec();
    let sealed = zynzapd::dacrypt::seal(&key, CHAIN, &zynzapd::dacrypt::label_for(rel), &plain).unwrap();
    assert_ne!(sealed, plain, "sealed is not the plaintext");

    let open = zynzapd::object_verify::open_journal;
    assert_eq!(open(sealed.clone(), rel, CHAIN, Some(&key)).unwrap(), plain);
    assert!(open(sealed.clone(), rel, CHAIN, None).unwrap_err().contains("no DA key"));
    assert!(open(sealed.clone(), "chain-212/8/intents/epoch-8.intents", CHAIN, Some(&key)).is_err(),
        "a file moved to another epoch's directory must not open");
    assert!(open(sealed, rel, CHAIN, Some(&[0x5B; 32])).is_err(), "nor under another key");
    // An unsealed file passes through untouched.
    assert_eq!(open(plain.clone(), rel, CHAIN, None).unwrap(), plain);
}

/// The I/O limit is in the root. A verifier that assumes another one
/// disagrees with an honest chain, so the default must be the node's.
#[test]
fn the_verifier_must_run_the_chains_io_limit() {
    let dir = tmp("limit");
    let (raw, root) = sealed_epoch(&dir);
    let mut seq = 0u64;
    assert!(matches!(
        verify_epoch(&raw, &root, &mut fresh(CHAIN, 8), &mut seq),
        Verdict::Disagrees { .. }
    ));
}

/// A sealed epoch holding `record` and a seal, written the way a sequencer
/// that applied it would write it, and the root that sequencer would publish
/// — one that ignored who signed.
fn forged_epoch(dir: &std::path::Path, op: &Op, record: Vec<u8>) -> (Vec<u8>, [u8; 32]) {
    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    vm.apply(1, op);
    let root = ObjectVm::sealed(&vm.apply(2, &ObjectVm::seal_intent())).expect("seals").state_root;
    let mut j = Journal::open(dir, CHAIN).expect("journal opens");
    j.record(0, 1, &record).expect("records");
    j.record(0, 2, &encode_authorized::<ObjectVm>(&Authorized::operator(ObjectVm::seal_intent()))).expect("records");
    j.sync().expect("flushes");
    (std::fs::read(zyn::journal::epoch_path(dir, CHAIN, 0)).unwrap(), root)
}

/// The sequencer signing for a holder: their intent in an operator envelope.
/// The root it publishes is the one applying it gives, so only the envelope
/// gives it away — and a replica that does not read the envelope certifies
/// the forgery (LF-3).
#[test]
fn a_holders_intent_in_an_operator_envelope_is_rejected() {
    let dir = tmp("operator-forged");
    let op = register_op(0xB0);
    let (raw, root) = forged_epoch(&dir, &op, encode_authorized::<ObjectVm>(&Authorized::operator(op.clone())));
    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    match verify_epoch(&raw, &root, &mut vm, &mut seq) {
        Verdict::Disagrees { why } => assert!(why.contains("does not verify") && why.contains("NotEntitled"), "{why}"),
        other => panic!("an operator envelope around a holder's intent must be rejected: {other:?}"),
    }
}

/// A signature that does not verify is a disagreement, not something to apply.
#[test]
fn a_record_whose_signature_does_not_verify_is_rejected() {
    let dir = tmp("badsig");
    let vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let signed = signed_register(&vm, 0xB1);
    let mut record = encode_authorized::<ObjectVm>(&signed);
    // The last byte of the 64-byte signature, just before the intent's length.
    let intent_len = ObjectVm::encode_intent(signed.intent()).len();
    let at = record.len() - intent_len - 4 - 1;
    record[at] ^= 0x01;
    let (raw, root) = forged_epoch(&dir, signed.intent(), record);
    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    match verify_epoch(&raw, &root, &mut vm, &mut seq) {
        Verdict::Disagrees { why } => assert!(why.contains("BadSignature"), "{why}"),
        other => panic!("a bad signature must be rejected: {other:?}"),
    }
}

/// The same epoch with the holder's real signature verifies — so the two
/// above fail for the envelope, not for the shape of the epoch.
#[test]
fn a_holders_signed_intent_verifies() {
    let dir = tmp("signed");
    let vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let signed = signed_register(&vm, 0xB2);
    let (raw, root) = forged_epoch(&dir, signed.intent(), encode_authorized::<ObjectVm>(&signed));
    let mut vm = fresh(CHAIN, DEFAULT_MAX_IO);
    let mut seq = 0u64;
    assert_eq!(verify_epoch(&raw, &root, &mut vm, &mut seq), Verdict::Verified { root });
}

/// One vault self-send carrying an anchor memo for `chain`, `epoch`, `id`.
fn sighting(chain: u32, epoch: u64, id: [u8; 32], height: u64) -> zyn_custody::shielded::AnchorSighting {
    let mut memo = [0u8; zyn_custody::memo::ANCHOR_LEN];
    memo[..3].copy_from_slice(zyn_custody::memo::ANCHOR_TAG);
    memo[3] = zyn_custody::memo::MEMO_VERSION;
    memo[4..8].copy_from_slice(&chain.to_be_bytes());
    memo[8..16].copy_from_slice(&epoch.to_be_bytes());
    memo[16..].copy_from_slice(&id);
    zyn_custody::shielded::AnchorSighting { height, txid: [height as u8; 32], memo }
}

fn entry(epoch: u64, id: [u8; 32]) -> zynzapd::publish::IndexEntry {
    zynzapd::publish::IndexEntry { epoch, root: [0; 32], anchor_id: id, txid: String::new(), height: 100 }
}

#[test]
fn the_anchor_the_chain_names_is_carried() {
    use zynzapd::object_verify::{anchor_in, OnChain};
    let s = [sighting(CHAIN, 6, [9; 32], 99), sighting(CHAIN, 7, [1; 32], 101)];
    assert_eq!(anchor_in(&s, CHAIN, &entry(7, [1; 32]), 90, 110), OnChain::Carried { height: 101 });
}

/// Another vault-key anchor for the epoch is a disagreement whichever was
/// mined first. Stopping at the first sighting passed it when the chain's own
/// anchor came first (LF-4).
#[test]
fn two_anchors_for_one_epoch_are_a_disagreement_in_either_order() {
    use zynzapd::object_verify::{anchor_in, OnChain};
    for s in [
        [sighting(CHAIN, 7, [1; 32], 100), sighting(CHAIN, 7, [2; 32], 101)],
        [sighting(CHAIN, 7, [2; 32], 100), sighting(CHAIN, 7, [1; 32], 101)],
    ] {
        match anchor_in(&s, CHAIN, &entry(7, [1; 32]), 90, 110) {
            OnChain::Missing { why } => assert!(why.contains("two anchors for epoch 7"), "{why}"),
            other => panic!("two anchors for one epoch must stop the replica: {other:?}"),
        }
    }
}

/// Only another id, and not the chain's: the chain's anchor is not on Zcash.
#[test]
fn another_id_alone_is_a_disagreement() {
    use zynzapd::object_verify::{anchor_in, OnChain};
    match anchor_in(&[sighting(CHAIN, 7, [2; 32], 100)], CHAIN, &entry(7, [1; 32]), 90, 110) {
        OnChain::Missing { why } => assert!(why.contains("the chain published"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn another_chains_or_epochs_anchor_is_not_this_one() {
    use zynzapd::object_verify::{anchor_in, OnChain};
    let s = [sighting(CHAIN + 1, 7, [2; 32], 100), sighting(CHAIN, 8, [2; 32], 101)];
    match anchor_in(&s, CHAIN, &entry(7, [1; 32]), 90, 110) {
        OnChain::Missing { why } => assert!(why.contains("no anchor for epoch 7"), "{why}"),
        other => panic!("{other:?}"),
    }
}

fn clock(height: u32, hash: [u8; 32]) -> Op {
    Op::DaoClock { program: program::dao_configure(), height, hash }
}

/// The Zcash clock DAO windows run on is the operator's word until a replica
/// holds each post to its own Zcash node (LF-7).
#[test]
fn clock_posts_are_read_from_the_journal() {
    let dir = tmp("clock-posts");
    let op = clock(3_500_000, [0xC1; 32]);
    let (raw, _) = forged_epoch(&dir, &op, encode_authorized::<ObjectVm>(&Authorized::operator(op.clone())));
    assert_eq!(zynzapd::object_verify::clock_posts(&[raw]).unwrap(), vec![(3_500_000, [0xC1; 32])]);
}

#[test]
fn a_clock_post_is_held_to_the_replicas_zcash_node() {
    use zynzapd::object_verify::{check_clock, Clock};
    let real = |h: u64| -> Result<[u8; 32], String> { Ok([h as u8; 32]) };
    assert_eq!(check_clock(&[(100, [100; 32]), (90, [90; 32])], 120, real), Clock::Agrees);
    match check_clock(&[(100, [0xEE; 32])], 120, real) {
        Clock::Wrong { why } => assert!(why.contains("height 100"), "{why}"),
        other => panic!("a post with another block's hash: {other:?}"),
    }
    // A height past this replica's tip cannot be checked yet: not certified,
    // not a disagreement either — the replica's own node may be behind.
    assert!(matches!(check_clock(&[(121, [121; 32])], 120, real), Clock::NotYet { .. }));
    // Further ahead than any lag explains: a clock jumped ahead, said loudly.
    match check_clock(&[(221, [0; 32])], 120, real) {
        Clock::Wrong { why } => assert!(why.contains("101 blocks past"), "{why}"),
        other => panic!("{other:?}"),
    }
    let down = |_: u64| -> Result<[u8; 32], String> { Err("no node".into()) };
    assert!(matches!(check_clock(&[(100, [100; 32])], 120, down), Clock::NotYet { .. }));
}
