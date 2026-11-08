//! `zyn-custodian` and its spend policy (CU-1): a mainnet custodian does not
//! start without one unless the loudly named override says so, and with one
//! it starts only when the viewing key and the ledger are right.
//!
//! Runs the real binary against a share made here; nothing leaves loopback.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use zyn_custody::ceremony::{Ceremony, Zcash};
use zyn_custody::custody_auth::ClientKey;

const BIN: &str = env!("CARGO_BIN_EXE_zyn-custodian");

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zyn-custodian-{}-{}-{}", name, std::process::id(), rand::random::<u32>()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// One share of a fresh 2-of-3 vault in `dir`, with its viewing key beside
/// it, as `zyn-dkg` leaves a custodian's directory. Returns the viewing key
/// file of *another* vault too, for the wrong-key case.
fn share_dir(name: &str) -> (PathBuf, PathBuf) {
    let make = || {
        let keys: Vec<_> = Ceremony::new(2, 3).unwrap().run(&mut rand::rngs::OsRng).unwrap().into_iter().collect();
        let group = keys[0].1.group_key();
        let fvk = (0u8..64)
            .find_map(|n| zyn_custody::ceremony::orchard_viewing_key(&group, [n; 32], [n; 32]))
            .unwrap();
        (keys, fvk)
    };
    let dir = tmp(name).join("share");
    let (keys, fvk) = make();
    zyn_custody::shares::save::<Zcash>(&dir, &[(keys[0].0, keys[0].1.clone())]).unwrap();
    zyn_custody::shares::write_private(&dir.join("viewing.hex"), hex(&fvk.to_bytes()).as_bytes()).unwrap();
    let (_, other) = make();
    let wrong = dir.parent().unwrap().join("other-viewing.hex");
    zyn_custody::shares::write_private(&wrong, hex(&other.to_bytes()).as_bytes()).unwrap();
    (dir, wrong)
}

fn custodian(dir: &Path, chain: u32, extra: &[(&str, String)]) -> Command {
    let mut c = Command::new(BIN);
    c.env_clear()
        .env("ZYN_CUSTODY_SHARE", dir)
        .env("ZYN_CUSTODY_LISTEN", "127.0.0.1:0")
        .env("ZYN_CUSTODY_CHAIN", chain.to_string())
        .env("ZYN_CUSTODY_COORDINATORS", ClientKey::from_seed([7; 32]).public_hex());
    for (k, v) in extra {
        c.env(k, v);
    }
    c
}

/// Run to exit, which must come within seconds and be a failure; what it
/// said.
fn refused(mut c: Command) -> String {
    let mut child = c.stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut said = String::new();
            std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut said).unwrap();
            assert!(!status.success(), "it exited cleanly: {}", said);
            return said;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("it started instead of refusing: {}", String::from_utf8_lossy(&out.stderr));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Start, wait for the serving line, stop. What it said up to then.
fn starts(mut c: Command) -> String {
    let mut child = c.stderr(Stdio::piped()).spawn().unwrap();
    let mut said = String::new();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        said.push_str(&line);
        said.push('\n');
        if line.contains("answering only chain") {
            let _ = child.kill();
            let _ = child.wait();
            return said;
        }
    }
    let _ = child.kill();
    panic!("did not start: {}", said);
}

#[test]
fn a_mainnet_custodian_without_a_spend_policy_does_not_start() {
    let (dir, _) = share_dir("nopolicy");
    let said = refused(custodian(&dir, 26460, &[]));
    assert!(said.contains("no spend policy") && said.contains("ZYN_CUSTODY_UNSAFE_BLIND_MAINNET"), "{}", said);
    // A testnet custodian still starts without one, and says so.
    let said = starts(custodian(&dir, 212, &[]));
    assert!(said.contains("no spend policy"), "{}", said);
}

#[test]
fn the_loudly_named_override_starts_it_blind_and_says_so() {
    let (dir, _) = share_dir("override");
    let said = refused(custodian(&dir, 26460, &[("ZYN_CUSTODY_UNSAFE_BLIND_MAINNET", "1".into())]));
    assert!(said.contains("set it exactly"), "{}", said);
    let said = starts(custodian(
        &dir,
        26460,
        &[("ZYN_CUSTODY_UNSAFE_BLIND_MAINNET", "yes-sign-anything-the-coordinator-sends".into())],
    ));
    assert!(said.contains("WARNING") && said.contains("NO SPEND POLICY"), "{}", said);
}

#[test]
fn a_mainnet_custodian_with_a_policy_starts_only_when_it_is_complete() {
    let (dir, wrong) = share_dir("policy");
    let fvk = dir.join("viewing.hex").display().to_string();
    let enforce = |more: &[(&str, String)]| {
        let mut v = vec![("ZYN_CUSTODY_POLICY", "enforce".to_string())];
        v.extend(more.iter().cloned());
        custodian(&dir, 26460, &v)
    };
    // No viewing key.
    assert!(refused(enforce(&[])).contains("ZYN_CUSTODY_VAULT_FVK"));
    // Another vault's viewing key.
    let said = refused(enforce(&[("ZYN_CUSTODY_VAULT_FVK", wrong.display().to_string()), ("ZYN_CUSTODY_LEDGER_INIT", "yes".into())]));
    assert!(said.contains("not this vault's viewing key"), "{}", said);
    // No ledger and no init.
    let said = refused(enforce(&[("ZYN_CUSTODY_VAULT_FVK", fvk.clone())]));
    assert!(said.contains("ZYN_CUSTODY_LEDGER_INIT"), "{}", said);
    // A cap that is not a number.
    let said = refused(enforce(&[("ZYN_CUSTODY_VAULT_FVK", fvk.clone()), ("ZYN_CUSTODY_MAX_DAY_ZAT", "lots".into())]));
    assert!(said.contains("ZYN_CUSTODY_MAX_DAY_ZAT"), "{}", said);
    // No trusted replica: no exit could be checked against the ledger.
    let said = refused(enforce(&[("ZYN_CUSTODY_VAULT_FVK", fvk.clone()), ("ZYN_CUSTODY_LEDGER_INIT", "yes".into())]));
    assert!(said.contains("ZYN_CUSTODY_REPLICA_KEYS"), "{}", said);
    // Review H3: one trusted replica on mainnet is refused, unless named.
    let replica = ClientKey::from_seed([8; 32]).public_hex();
    let replica2 = ClientKey::from_seed([9; 32]).public_hex();
    let fence = ClientKey::from_seed([10; 32]).public_hex();
    let one = |more: &[(&str, String)]| {
        let mut v = vec![("ZYN_CUSTODY_VAULT_FVK", fvk.clone()), ("ZYN_CUSTODY_LEDGER_INIT", "yes".into()), ("ZYN_FENCE_KEYS", fence.clone())];
        v.extend(more.iter().cloned());
        enforce(&v)
    };
    let said = refused(one(&[("ZYN_CUSTODY_REPLICA_KEYS", replica.clone())]));
    assert!(said.contains("ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA"), "{}", said);
    let said = refused(one(&[("ZYN_CUSTODY_REPLICA_KEYS", format!("{replica},{replica2}"))]));
    assert!(said.contains("ZYN_CUSTODY_REPLICA_QUORUM=1"), "a quorum of one is one replica: {}", said);
    let said = starts(one(&[("ZYN_CUSTODY_REPLICA_KEYS", replica.clone()), ("ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA", "yes-one-replica-can-invent-exits".into())]));
    assert!(said.contains("WARNING: ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA is set"), "{}", said);
    // Review L2: no fence keys on mainnet is refused.
    let said = refused(enforce(&[
        ("ZYN_CUSTODY_VAULT_FVK", fvk.clone()),
        ("ZYN_CUSTODY_REPLICA_KEYS", format!("{replica},{replica2}")),
        ("ZYN_CUSTODY_REPLICA_QUORUM", "2".into()),
    ]));
    assert!(said.contains("ZYN_FENCE_KEYS is empty"), "{}", said);
    // Complete: it starts, with the low default caps, refusing blind ops.
    let complete = vec![
        ("ZYN_CUSTODY_VAULT_FVK", fvk.clone()),
        ("ZYN_CUSTODY_REPLICA_KEYS", format!("{replica},{replica2}")),
        ("ZYN_CUSTODY_REPLICA_QUORUM", "2".into()),
        ("ZYN_FENCE_KEYS", fence.clone()),
    ];
    let said = starts(enforce(&complete));
    assert!(said.contains("spend policy enforce") && said.contains("100000000 zat per transaction") && said.contains("blind requests refused"), "{}", said);
    assert!(said.contains("anchor fees 5000000 per 24 h"), "{}", said);
    assert!(said.contains("attested by 2 of 2 trusted replica(s)") && said.contains("checked on Zcash"), "{}", said);
    assert!(said.contains("signed by every custodian of the vault"), "{}", said);
    assert!(said.contains("no Zcash view") && !said.contains("term signatures are not checked"), "{}", said);
    assert!(dir.join("outflow.jsonl").exists());
    // The ledger deleted: refused, even with init left on.
    std::fs::remove_file(dir.join("outflow.jsonl")).unwrap();
    let mut again = complete.clone();
    again.push(("ZYN_CUSTODY_LEDGER_INIT", "yes".into()));
    let said = refused(enforce(&again));
    assert!(said.contains("deleted or moved"), "{}", said);
}

#[test]
fn approve_writes_a_single_use_file_for_the_digest() {
    let (dir, _) = share_dir("approve");
    let digest = "ab".repeat(32);
    let out = Command::new(BIN)
        .env_clear()
        .env("ZYN_CUSTODY_SHARE", &dir)
        .args(["approve", &digest, "--hours", "2"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let f = dir.join("approvals").join(&digest);
    let body: serde_json::Value = serde_json::from_slice(&std::fs::read(&f).unwrap()).unwrap();
    assert_eq!(body["digest"], digest);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
    for bad in [vec!["approve", "xyz"], vec!["approve", &digest, "--hours", "1000"]] {
        let out = Command::new(BIN).env_clear().env("ZYN_CUSTODY_SHARE", &dir).args(&bad).output().unwrap();
        assert!(!out.status.success());
    }
}

/// A share of another kind (treasury, Solana) in its own directory.
fn sol_share_dir(name: &str) -> PathBuf {
    let dir = tmp(name).join("share");
    let keys = zyn_custody::solana::custody::ceremony(2, 3, &mut rand::rngs::OsRng).unwrap();
    let (id, k) = keys.into_iter().next().unwrap();
    zyn_custody::shares::save::<zyn_custody::ceremony::Solana>(&dir, &[(id, k)]).unwrap();
    dir
}

fn bare(chain: u32, var: &str, dir: &Path, extra: &[(&str, String)]) -> Command {
    let mut c = Command::new(BIN);
    c.env_clear()
        .env(var, dir)
        .env("ZYN_CUSTODY_LISTEN", "127.0.0.1:0")
        .env("ZYN_CUSTODY_CHAIN", chain.to_string())
        .env("ZYN_CUSTODY_COORDINATORS", ClientKey::from_seed([7; 32]).public_hex());
    for (k, v) in extra {
        c.env(k, v);
    }
    c
}

#[test]
fn a_mainnet_treasury_share_without_a_policy_does_not_start() {
    let dir = sol_share_dir("treasury");
    let said = refused(bare(26460, "ZYN_CUSTODY_TREASURY_SHARE", &dir, &[]));
    assert!(said.contains("treasury share") && said.contains("ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET"), "{}", said);
    // A policy, but no replica for its view of the epoch: refused.
    let said = refused(bare(26460, "ZYN_CUSTODY_TREASURY_SHARE", &dir, &[("ZYN_TREASURY_POLICY", "enforce".into()), ("ZYN_CUSTODY_LEDGER_INIT", "yes".into())]));
    assert!(said.contains("ZYN_CUSTODY_REPLICA_KEYS"), "{}", said);
    let said = starts(bare(
        26460,
        "ZYN_CUSTODY_TREASURY_SHARE",
        &dir,
        &[
            ("ZYN_TREASURY_POLICY", "enforce".into()),
            ("ZYN_CUSTODY_LEDGER_INIT", "yes".into()),
            ("ZYN_CUSTODY_REPLICA_KEYS", ClientKey::from_seed([8; 32]).public_hex()),
        ],
    ));
    assert!(said.contains("treasury policy enforce") && said.contains("opaque payloads refused"), "{}", said);
    assert!(dir.join("treasury.jsonl").exists());
}

#[test]
fn a_solana_share_does_not_start_on_mainnet_without_the_named_override() {
    let dir = sol_share_dir("sol");
    let said = refused(bare(26460, "ZYN_CUSTODY_SOLANA_SHARE", &dir, &[]));
    assert!(said.contains("ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET"), "{}", said);
    let said = starts(bare(26460, "ZYN_CUSTODY_SOLANA_SHARE", &dir, &[("ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET", "yes-sign-anything-the-coordinator-sends".into())]));
    assert!(said.contains("WARNING"), "{}", said);
    // Testnet is unchanged.
    starts(bare(212, "ZYN_CUSTODY_SOLANA_SHARE", &dir, &[]));
}
