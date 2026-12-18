//! The activation scan (`zyn-activation-scan`): it replays a chain's journal
//! the way a replica does, finds the records a gated rule would have changed,
//! names the rule, proposes an epoch that is never too soon, and refuses a
//! journal it cannot replay instead of proposing anything.

use objectvm::probe::Gate;
use objectvm::{ingress, Limits, ObjectVm, Op, Output};
use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
use zyn_vm::object::{nullifier, Note};
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::{program, Fixed};
use zynzapd::activation_scan::{fastest_epoch_secs, probe_record, proposal_file, propose, scan_journal, ProposalInput};

const ZEC: [u8; 32] = [0x0e; 32];
const ALICE: AccountId = [0xA1; 32];
const ZAT: i128 = 10_000_000_000;

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("zyn-activation-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A deposit to Alice whose ciphertext is longer than any wallet writes:
/// accepted on 212 today, refused once the ciphertext cap is active.
fn long_deposit(txid: u8) -> Op {
    let mut scratch = ObjectVm::genesis(212, Limits { max_io: 16 });
    scratch.apply(1, &Op::Register { account: ALICE, program: program::register_viewing_key(), viewing: viewing_public(&StaticSecret::from([0xA1; 32])) });
    let mut op = ingress::credit(&scratch, ZEC, Fixed::whole(1), ALICE, [txid; 32], [0x55; 32], StaticSecret::from([0x33; 32])).unwrap();
    if let Op::Deposit { enc, .. } | Op::DepositWithFee { enc, .. } = &mut op {
        enc.ciphertext.extend_from_slice(&[0u8; 64]);
    }
    assert!(ObjectVm::carries_long_ciphertext(&op));
    op
}

/// Journal operator ops on chain 212, sealing where `Op::Seal` stands.
fn journal(dir: &std::path::Path, ops: &[Op]) -> ObjectVm {
    let mut j = zyn::journal::Journal::open(dir, 212).unwrap();
    let mut vm = zynzapd::object_verify::fresh(212, 16);
    let mut epoch = 0;
    for op in ops {
        let enc = zyn_vm::verify::encode_authorized::<ObjectVm>(&zyn_vm::verify::Authorized::operator(op.clone()));
        let seq = vm.seq() + 1;
        j.record(epoch, seq, &enc).unwrap();
        let r = vm.apply_committed(seq, op, &enc);
        assert!(!ObjectVm::rejected(&r[0]), "{op:?}: {r:?}");
        if ObjectVm::sealed(&r).is_some() {
            epoch += 1;
        }
    }
    j.sync().unwrap();
    vm
}

fn fees(bps: u32) -> Op {
    Op::SetFees { program: zyn_vm::program::configure_fees(), bridge_bps: bps }
}

#[test]
fn a_clean_journal_is_clean_and_reaches_the_chains_root() {
    let dir = tmp("clean");
    let vm = journal(&dir, &[fees(50), Op::Seal, fees(60), Op::Seal, fees(70)]);
    let s = scan_journal(&dir, 212, 16, 0, &mut |_, _| {}).unwrap();
    assert!(s.clean(), "{:?}", s.tallies);
    assert_eq!(s.records, 5);
    assert_eq!(s.sealed_through, Some(1));
    assert_eq!(s.open_records, 1);
    assert_eq!(s.recent_roots.len(), 2);
    assert!(s.tip.witness_empty);
    // The replay is the chain's: the open state equals the node's.
    assert_eq!(s.records, vm.seq());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_long_ciphertext_in_history_is_found_and_named() {
    let dir = tmp("ct");
    journal(&dir, &[fees(0), Op::Seal, long_deposit(0x77), Op::Seal, fees(50), Op::Seal]);
    let s = scan_journal(&dir, 212, 16, 0, &mut |_, _| {}).unwrap();
    assert!(!s.clean());
    let t = &s.tallies[&Gate::Ciphertext];
    assert_eq!(t.records, 1);
    assert_eq!(t.receipt_differs, 1);
    assert_eq!(t.first_epoch, Some(1));
    let f = &t.examples[0];
    assert_eq!((f.epoch, f.seq, f.kind.as_str()), (1, 3, "Deposit"));
    assert!(f.probed.contains("ciphertext is at most 144 bytes"), "{f:?}");
    assert!(!f.live.contains("refused"), "{f:?}");
    for g in Gate::ALL.iter().filter(|g| **g != Gate::Ciphertext) {
        assert!(s.tallies.get(g).map_or(true, |t| t.records == 0), "{g:?} found something");
    }
    // Probed from epoch 2 only, the deposit is not found, and so the scan
    // says partial, never clean (C-7).
    let later = scan_journal(&dir, 212, 16, 2, &mut |_, _| {}).unwrap();
    assert!(later.no_findings());
    assert!(!later.clean());
    assert_eq!(later.verdict(3), zynzapd::activation_scan::Verdict::Partial);
    assert!(later.partial(3).unwrap().contains("--probe-from 2"));
    let input = ProposalInput {
        tip_epoch: 3,
        epoch_secs: Some(10),
        seal_times: vec![],
        lead_hours: 72,
        round_epochs: 1000,
        zcash_tip: Some(3_600_000),
        bridge_cursor: Some(3_600_010),
        block_secs: 25,
    };
    let p = propose(&input);
    let file = proposal_file(&s, &input, &p, 0);
    assert!(file.contains("verdict=review\n"));
    assert!(file.contains("findings_ciphertext_cap=1\n"));
    assert!(file.contains(&format!("TESTNET_HARDENING_FROM={}\n", p.epoch)));
    assert!(file.contains(&format!("TESTNET_WITNESS_FROM={}\n", u64::MAX)), "offline payments stay off");
    assert!(file.contains(&format!("TESTNET_OUTPUT_REFS_FROM={}\n", p.output_refs_height.unwrap())));
    assert!(!file.contains("A1A1") && !file.contains("a1a1"), "no account leaves the scan");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_dust_exit_is_found_under_the_exit_rules() {
    let mut vm = ObjectVm::genesis(26460, Limits { max_io: 8 });
    vm.apply(1, &Op::Register { account: ALICE, program: program::register_viewing_key(), viewing: viewing_public(&StaticSecret::from([0xA1; 32])) });
    let op = ingress::credit(&vm, ZEC, Fixed::whole(1), ALICE, [0x77; 32], [0x55; 32], StaticSecret::from([0x33; 32])).unwrap();
    vm.apply(2, &op);
    let c = *vm.live.iter().find(|(_, n)| n.owner == ALICE).unwrap().0;
    let amount = Fixed(10_000 * ZAT + 1);
    let w = Op::Withdraw {
        holder: ALICE,
        program: program::withdraw(),
        inputs: vec![(c, nullifier(&[1; 32], &c))],
        asset: ZEC,
        amount,
        destination: [0xDE; 32],
        outputs: vec![Output {
            note: Note { asset: ZEC, amount: Fixed(Fixed::whole(1).0 - amount.0), owner: ALICE, nonce: [0x66; 32] },
            enc: seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap(),
        }],
    };
    let mut after = vm.clone();
    let live = after.apply(3, &w);
    let (found, combined) = probe_record(&vm, &live, &after, &|v: &mut ObjectVm| v.apply(3, &w));
    assert!(!combined);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, Gate::ExitRules);
    assert!(found[0].1, "the receipt differs");
}

#[test]
fn a_journal_that_does_not_replay_proposes_nothing() {
    // A gap in the sequence.
    let dir = tmp("gap");
    {
        let mut j = zyn::journal::Journal::open(&dir, 212).unwrap();
        let enc = zyn_vm::verify::encode_authorized::<ObjectVm>(&zyn_vm::verify::Authorized::operator(fees(50)));
        j.record(0, 2, &enc).unwrap();
        j.sync().unwrap();
    }
    assert!(scan_journal(&dir, 212, 16, 0, &mut |_, _| {}).unwrap_err().contains("sequence gap"));
    let _ = std::fs::remove_dir_all(&dir);

    // Garbage where an epoch file should be, and a truncated one: refused, no panic.
    let dir = tmp("junk");
    journal(&dir, &[fees(50), Op::Seal, fees(60), Op::Seal]);
    let p = zyn::journal::epoch_path(&dir, 212, 1);
    let good = std::fs::read(&p).unwrap();
    for cut in [0, 5, 20, good.len() / 2, good.len() - 1] {
        std::fs::write(&p, &good[..cut]).unwrap();
        let r = scan_journal(&dir, 212, 16, 0, &mut |_, _| {});
        if let Ok(s) = &r {
            assert!(s.sealed_through < Some(1), "a cut epoch never counts as sealed (cut {cut})");
        }
    }
    let mut flipped = good.clone();
    for i in (0..flipped.len()).step_by(7) {
        flipped[i] ^= 0x5a;
        std::fs::write(&p, &flipped).unwrap();
        let _ = scan_journal(&dir, 212, 16, 0, &mut |_, _| {});
    }
    // Another chain's journal under this chain's name.
    std::fs::write(&p, &good).unwrap();
    assert!(scan_journal(&dir, 26460, 16, 0, &mut |_, _| {}).map(|s| s.records == 0).unwrap_or(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_proposal_is_never_too_soon() {
    // Seals every 10 s, with a burst at 2 s: the fastest gap decides.
    let mut t = vec![];
    let mut now = 1_000_000u64;
    for i in 0..200 {
        now += if i % 5 == 0 { 2 } else { 10 };
        t.push(now);
    }
    assert_eq!(fastest_epoch_secs(&t, Some(10)), 2);
    assert_eq!(fastest_epoch_secs(&[], Some(10)), 10);
    assert_eq!(fastest_epoch_secs(&[5, 5, 5, 5], None), 1, "never below one second");
    let input = ProposalInput {
        tip_epoch: 123_456,
        epoch_secs: Some(10),
        seal_times: t,
        lead_hours: 72,
        round_epochs: 1000,
        zcash_tip: Some(3_600_000),
        bridge_cursor: Some(3_590_000),
        block_secs: 25,
    };
    let p = propose(&input);
    assert_eq!(p.assumed_epoch_secs, 2);
    assert!(p.epoch >= 123_456 + 72 * 3600 / 2, "{p:?}");
    assert_eq!(p.epoch % 1000, 0);
    let h = p.output_refs_height.unwrap();
    assert!(h >= 3_600_000 + 72 * 3600 / 25 && h % 1000 == 0, "{h}");
    // No Zcash data: no height proposed.
    let p2 = propose(&ProposalInput { zcash_tip: None, bridge_cursor: None, ..input.clone() });
    assert_eq!(p2.output_refs_height, None);
    // A cursor ahead of the tip moves the height.
    let p3 = propose(&ProposalInput { bridge_cursor: Some(3_700_000), ..input });
    assert!(p3.output_refs_height.unwrap() >= 3_700_000 + 72 * 3600 / 25);
}

#[test]
fn the_consts_this_build_carries_are_listed() {
    let c = zynzapd::activation_scan::compiled_consts();
    assert_eq!(c.len(), 12);
    for (k, v) in c {
        assert!(k.ends_with("_FROM"));
        if k == "TESTNET_BONSAI_FROM" {
            // Opened on testnet on its own (§200.9): no record before it can
            // hold a Bonsai credential, so nothing replays differently.
            assert_eq!(v, 359_200, "{k}");
        } else if k.starts_with("MAINNET") || k.starts_with("TESTNET") {
            // Until the rollout sets them, every one of them is "never".
            assert_eq!(v, u64::MAX, "{k}");
        }
    }
}

/// An EVM-signed record is counted for the typed-rendering gate: it signed the
/// opaque rendering, which is what 212 checks today, so it replays; under the
/// typed one it would not verify.
#[test]
fn evm_signed_records_are_counted_for_the_typed_gate() {
    use k256::ecdsa::SigningKey;
    use zyn_vm::auth::{account_of, Authorization, Scheme};
    use zyn_vm::eip712::{keccak, TypedData, Value};
    use zyn_vm::verify::{authorize_intent, encode_authorized, Credential};

    let dir = tmp("evm");
    let key = SigningKey::from_slice(&[0x42; 32]).unwrap();
    let point = key.verifying_key().to_encoded_point(false);
    let account = account_of(Scheme::Secp256k1Eip712, &keccak(&[&point.as_bytes()[1..]])[12..]);
    let mut vm = zynzapd::object_verify::fresh(212, 16);
    let op = Op::Spend { spender: account, program: program::private_transfer(), inputs: vec![], outputs: vec![] };
    let auth = Authorization::for_vm::<ObjectVm>(212, vm.epoch, 10);
    let (domain, _) = zyn_vm::auth::typed_data::<ObjectVm>(&auth, &op);
    let msg = TypedData::new("ZynIntent")
        .field("intent", Value::Struct(objectvm::typed::opaque(&op)))
        .field("validUntilEpoch", Value::uint(auth.valid_until_epoch));
    let (sig, rid) = key.sign_prehash_recoverable(&zyn_vm::eip712::digest(&domain, &msg)).unwrap();
    let mut signature = [0u8; 65];
    signature[..64].copy_from_slice(&sig.to_bytes());
    signature[64] = 27 + rid.to_byte();
    let authorized = authorize_intent::<ObjectVm>(&[Credential::Evm { signature }], &auth, op.clone(), &vm).expect("212 checks the opaque rendering");
    let bytes = encode_authorized::<ObjectVm>(&authorized);
    assert_eq!(zyn_vm::verify::committed_schemes(&bytes).unwrap(), (vec![Scheme::Secp256k1Eip712], None));
    let mut j = zyn::journal::Journal::open(&dir, 212).unwrap();
    j.record(0, 1, &bytes).unwrap();
    vm.apply_committed(1, &op, &bytes);
    let seal = zyn_vm::verify::encode_authorized::<ObjectVm>(&zyn_vm::verify::Authorized::operator(Op::Seal));
    j.record(0, 2, &seal).unwrap();
    j.sync().unwrap();
    let s = scan_journal(&dir, 212, 16, 0, &mut |_, _| {}).unwrap();
    assert_eq!(s.evm_signed.records, 1);
    assert_eq!(s.evm_signed.first_epoch, Some(0));
    assert!(!s.clean(), "an EVM-signed record makes the verdict review");
    // Malformed frames: refused, never a panic.
    for cut in 0..bytes.len() {
        let _ = zyn_vm::verify::committed_schemes(&bytes[..cut]);
    }
    assert_eq!(zyn_vm::verify::committed_schemes(&seal).unwrap(), (vec![], None));
    let _ = std::fs::remove_dir_all(&dir);
}

/// C-7: the scan never says clean on a partial view. History skipped with
/// `--probe-from`, or a journal that does not reach the node's epoch, makes
/// it "partial"; an end state holding something a rule meets makes it
/// "review"; and the proposal file carries `probe_from`.
#[test]
fn the_verdict_is_partial_or_review_unless_the_scan_saw_everything() {
    use zynzapd::activation_scan::Verdict;
    let dir = tmp("verdict");
    journal(&dir, &[fees(50), Op::Seal, fees(60), Op::Seal, fees(70)]);
    let input = |tip| ProposalInput {
        tip_epoch: tip,
        epoch_secs: Some(10),
        seal_times: vec![],
        lead_hours: 72,
        round_epochs: 1000,
        zcash_tip: None,
        bridge_cursor: None,
        block_secs: 25,
    };
    let whole = scan_journal(&dir, 212, 16, 0, &mut |_, _| {}).unwrap();
    assert_eq!(whole.open_epoch(), 2);
    assert_eq!(whole.verdict(2), Verdict::Clean);
    let file = proposal_file(&whole, &input(2), &propose(&input(2)), 0);
    assert!(file.contains("verdict=clean\n") && file.contains("probe_from=0\n"), "{file}");
    assert!(file.contains("activation-proposal-212.txt"), "the sequencer's hold is named");
    // The node is further on than this copy of its journal.
    assert_eq!(whole.verdict(5), Verdict::Partial);
    let file = proposal_file(&whole, &input(5), &propose(&input(5)), 0);
    assert!(file.contains("verdict=partial\n"), "{file}");
    // History skipped.
    let skipped = scan_journal(&dir, 212, 16, 1, &mut |_, _| {}).unwrap();
    assert_eq!(skipped.verdict(2), Verdict::Partial);
    let file = proposal_file(&skipped, &input(2), &propose(&input(2)), 0);
    assert!(file.contains("verdict=partial\n") && file.contains("probe_from=1\n"), "{file}");
    assert!(!zynzapd::activation_scan::report(&skipped, &input(2), &propose(&input(2))).contains("Verdict: clean"));
    // Something in the end state a rule meets: review, though no record differs.
    let mut tipped = whole.clone();
    tipped.tip.offers_over_cap = 1;
    assert!(tipped.no_findings());
    assert_eq!(tipped.verdict(2), Verdict::Review);
    let mut tipped = whole.clone();
    tipped.tip.witness_empty = false;
    assert_eq!(tipped.verdict(2), Verdict::Review);
    let _ = std::fs::remove_dir_all(&dir);
}
