//! The standby drill, on one machine, with the real binaries (§32.8).
//!
//! A sequencer anchors to a DA mirror; a replica follows and keeps what it
//! verified; the sequencer is killed mid-stream; the replica's copy is
//! promoted; the new sequencer continues and its anchors verify from
//! genesis. Then the old sequencer comes back and is refused, twice over:
//! with this release it fences itself, and an old binary that ignores the
//! fence writes a second history that the replica refuses.
//!
//! Everything is local: devnet anchors (`ZYN_DEVNET_ANCHOR_EVERY`), no Zcash.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use objectvm::{ObjectVm, Op};
use serde_json::{json, Value};
use zyn_vm::spec::MicrochainVm;

const CHAIN: u32 = 212;
const TOKEN: &str = "drill-operator-token-for-a-local-devnet-only";
const MIRROR_TOKEN: &str = "drill-mirror-token";
/// The mirror token after rotation: the old box held the first one.
const NEW_MIRROR_TOKEN: &str = "drill-mirror-token-rotated";

struct Procs(Vec<(String, Child)>);

impl Drop for Procs {
    fn drop(&mut self) {
        for (_, c) in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Procs {
    fn kill(&mut self, name: &str) {
        if let Some(i) = self.0.iter().position(|(n, _)| n == name) {
            let (_, mut c) = self.0.remove(i);
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn root(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zyn-standby-drill-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn command(bin: &str, envs: &[(&str, String)]) -> Command {
    let mut c = Command::new(bin);
    c.env_clear();
    if let Ok(p) = std::env::var("PATH") {
        c.env("PATH", p);
    }
    for (k, v) in envs {
        c.env(k, v);
    }
    c
}

fn spawn(procs: &mut Procs, name: &str, bin: &str, envs: &[(&str, String)], log: &Path) {
    let f = std::fs::File::create(log).unwrap();
    let child = command(bin, envs).stdout(Stdio::null()).stderr(f).spawn().unwrap();
    procs.0.push((name.to_string(), child));
}

fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        if Instant::now() > until {
            panic!("timed out waiting for {what}");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn url(p: u16) -> String {
    format!("http://127.0.0.1:{p}")
}

fn status(p: u16) -> Option<Value> {
    zynzapd::object_client::call(&url(p), "zyn_status", json!({})).ok()
}

/// An operator intent that changes the state: the bridge fee.
fn submit(p: u16, bps: u32) -> String {
    let op = Op::SetFees { program: zyn_vm::program::configure_fees(), bridge_bps: bps };
    let hexed: String = ObjectVm::encode_intent(&op).iter().map(|b| format!("{b:02x}")).collect();
    match zynzapd::object_client::call(&url(p), "zyn_submit", json!({ "token": TOKEN, "intent": hexed })) {
        Ok(v) => v.get("receipts").and_then(Value::as_str).unwrap_or("").to_string(),
        Err(e) => format!("error: {e}"),
    }
}

fn index(mirror_dir: &Path) -> Vec<zynzapd::publish::IndexEntry> {
    zynzapd::publish::parse_index(&std::fs::read_to_string(mirror_dir.join(zynzapd::publish::index_rel(CHAIN))).unwrap_or_default())
}

/// One replica pass: `(epochs verified, stderr)`.
fn replica(bin: &str, envs: &[(&str, String)]) -> (Vec<u64>, String) {
    let out = command(bin, envs).env("ZYN_REPLICA_ONCE", "1").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let ok = stdout
        .lines()
        .filter_map(|l| l.strip_prefix("epoch ").and_then(|r| r.split_whitespace().next()).and_then(|n| n.parse().ok()))
        .collect();
    (ok, stderr)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let t = to.join(e.file_name());
        if p.is_dir() {
            copy_dir(&p, &t);
        } else {
            std::fs::copy(&p, &t).unwrap();
        }
    }
}

fn seal_and_wait(p: u16, bps: u32) {
    let before = status(p).and_then(|s| s["epoch"].as_u64()).unwrap_or(0);
    let r = submit(p, bps);
    assert!(!r.contains("Refused") && !r.starts_with("error"), "{r}");
    wait_for("a seal", 20, || (status(p)?["epoch"].as_u64()? > before).then_some(()));
}

#[test]
fn kill_the_sequencer_promote_the_replica_and_refuse_the_old_one() {
    let node_bin = env!("CARGO_BIN_EXE_zyn-object-node");
    let mirror_bin = env!("CARGO_BIN_EXE_zyn-mirror");
    let replica_bin = env!("CARGO_BIN_EXE_zyn-object-replica");
    let standby_bin = env!("CARGO_BIN_EXE_zyn-standby");
    let base = root("main");
    let mut procs = Procs(Vec::new());

    // Keys: the fence key (the operator's) and the new sequencer's. Test keys,
    // made here, used nowhere else.
    let fence_file = base.join("fence.key");
    let fence_pk = zynzapd::standby::write_key_file(&fence_file).unwrap();
    let seq_file = base.join("standby.key");
    zynzapd::standby::write_key_file(&seq_file).unwrap();
    let fence_keys = zynzapd::standby::hex(&fence_pk);
    let da_key: String = (0..32).map(|i| format!("{:02x}", i * 7 + 1)).collect();

    // The mirror.
    let (pm, mirror_dir) = (port(), base.join("mirror"));
    let mirror_env = |token: &str| vec![("ZYN_MIRROR_DIR", mirror_dir.display().to_string()), ("ZYN_MIRROR_LISTEN", format!("127.0.0.1:{pm}")), ("ZYN_MIRROR_TOKEN", token.to_string()), ("ZYN_FENCE_KEYS", fence_keys.clone())];
    spawn(&mut procs, "mirror", mirror_bin, &mirror_env(MIRROR_TOKEN), &base.join("mirror.log"));
    let mirrors = format!("{}|{MIRROR_TOKEN}", url(pm));
    let new_mirrors = format!("{}|{NEW_MIRROR_TOKEN}", url(pm));
    wait_for("the mirror", 20, || std::net::TcpStream::connect(("127.0.0.1", pm)).ok());

    let node_env = |dir: &Path, p: u16, fenced: bool, key: Option<&Path>, mirrors: &str| {
        let mut v = vec![
            ("ZYN_CHAIN_ID", CHAIN.to_string()),
            ("ZYN_DATA_DIR", dir.display().to_string()),
            ("ZYN_LISTEN", format!("127.0.0.1:{p}")),
            ("ZYN_EPOCH_SECS", "1".to_string()),
            ("ZYN_DEVNET_ANCHOR_EVERY", "2".to_string()),
            ("ZYN_DA_MIRRORS", mirrors.to_string()),
            ("ZYN_DA_KEY", da_key.clone()),
            ("ZYN_SUBMIT_TOKEN", TOKEN.to_string()),
        ];
        if fenced {
            v.push(("ZYN_FENCE_KEYS", fence_keys.clone()));
            v.push(("ZYN_FENCE_LEASE_SECS", "4".to_string()));
            v.push(("ZYN_FENCE_MAX_LEASE_SECS", "4".to_string()));
            v.push(("ZYN_FENCE_CHECK_SECS", "1".to_string()));
        }
        if let Some(k) = key {
            v.push(("ZYN_SEQUENCER_KEY", k.display().to_string()));
        }
        v
    };

    // 1. Sequencer A, term 0, with this release's fence on.
    let (pa, dir_a) = (port(), base.join("seq-a"));
    spawn(&mut procs, "a", node_bin, &node_env(&dir_a, pa, true, None, &mirrors), &base.join("a.log"));
    let s = wait_for("sequencer A", 30, || status(pa));
    assert_eq!((s["term"].as_u64(), s["fence"].as_str()), (Some(0), Some("held")), "{s}");

    let replica_dir = base.join("replica");
    let replica_env = vec![
        ("ZYN_CHAIN_ID", CHAIN.to_string()),
        ("ZYN_DA_MIRRORS", url(pm)),
        ("ZYN_DA_KEY", da_key.clone()),
        ("ZYN_REPLICA_DIR", replica_dir.display().to_string()),
        ("ZYN_FENCE_KEYS", fence_keys.clone()),
    ];

    // 2. Six sealed epochs: three devnet anchors on the mirror.
    for bps in 1..=6 {
        seal_and_wait(pa, bps);
    }
    wait_for("three anchors on the mirror", 20, || (index(&mirror_dir).len() >= 3).then_some(()));
    let (ok, err) = replica(replica_bin, &replica_env);
    assert!(ok.len() >= 3, "the replica verifies A's anchors: {ok:?}\n{err}");
    let anchored = *ok.last().unwrap();

    // 3. Mid-stream: one more sealed epoch that no anchor covers yet, an
    //    intent in the open epoch, and A is killed.
    seal_and_wait(pa, 7);
    let r = submit(pa, 8);
    assert!(!r.contains("Refused"), "{r}");
    procs.kill("a");
    let a_at_death = base.join("seq-a-at-death");
    copy_dir(&dir_a, &a_at_death);
    let (ok, err) = replica(replica_bin, &replica_env);
    assert_eq!(ok.last().copied(), Some(anchored), "{err}");

    // 4. A dry run writes nothing.
    let dir_b = base.join("seq-b");
    let promote_env = |mirrors: &str| vec![
        ("ZYN_CHAIN_ID", CHAIN.to_string()),
        ("ZYN_REPLICA_DIR", replica_dir.display().to_string()),
        ("ZYN_DATA_DIR", dir_b.display().to_string()),
        ("ZYN_DA_KEY", da_key.clone()),
        ("ZYN_FENCE_KEYS", fence_keys.clone()),
        ("ZYN_FENCE_KEY", fence_file.display().to_string()),
        ("ZYN_SEQUENCER_KEY", seq_file.display().to_string()),
        ("ZYN_DA_MIRRORS", mirrors.to_string()),
        ("ZYN_DA_MIRRORS_RETIRED", format!("{}|{MIRROR_TOKEN}", url(pm))),
        ("ZYN_FENCE_LEASE_SECS", "4".to_string()),
        ("ZYN_FENCE_MAX_LEASE_SECS", "4".to_string()),
        ("ZYN_FENCE_MARGIN_SECS", "1".to_string()),
        ("ZYN_STANDBY_SKIP_ZCASH_CHECK", "yes".to_string()),
    ];
    let plan = command(standby_bin, &promote_env(&mirrors)).arg("plan").output().unwrap();
    assert!(plan.status.success(), "{}", String::from_utf8_lossy(&plan.stderr));
    assert!(String::from_utf8_lossy(&plan.stdout).contains("DRY RUN"));
    assert!(!dir_b.exists(), "plan wrote nothing");
    assert!(!mirror_dir.join(zynzapd::standby::terms_rel(CHAIN, 1)).exists(), "plan published nothing");

    // 5. Promote. Not while the mirror takes the token the old box held:
    //    with it, the old box could overwrite the index after the handoff.
    let refused = |env: Vec<(&str, String)>, says: &str| {
        let out = command(standby_bin, &env).arg("promote").output().unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!out.status.success(), "{said}");
        assert!(said.contains(says), "{says}: {said}");
        assert!(!dir_b.exists() && !mirror_dir.join(zynzapd::standby::terms_rel(CHAIN, 1)).exists(), "nothing written: {said}");
    };
    refused(promote_env(&mirrors), "the retired one");
    refused(promote_env(&new_mirrors), "refuses the new token");
    let mut no_retired = promote_env(&new_mirrors);
    no_retired.retain(|(k, _)| *k != "ZYN_DA_MIRRORS_RETIRED");
    refused(no_retired, "ZYN_DA_MIRRORS_RETIRED is required");
    // The operator rotates the mirror's token.
    procs.kill("mirror");
    spawn(&mut procs, "mirror", mirror_bin, &mirror_env(NEW_MIRROR_TOKEN), &base.join("mirror-rotated.log"));
    wait_for("the mirror, rotated", 20, || std::net::TcpStream::connect(("127.0.0.1", pm)).ok());
    let out = command(standby_bin, &promote_env(&new_mirrors)).arg("promote").output().unwrap();
    let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{said}");
    assert!(said.contains("refuses the retired token"), "{said}");
    assert!(mirror_dir.join(zynzapd::standby::terms_rel(CHAIN, 1)).exists(), "the handoff is on the mirror");
    let pin = said
        .lines()
        .find_map(|l| l.trim().strip_prefix("ZYN_FENCE_TERM="))
        .unwrap_or_else(|| panic!("promote prints the pin: {said}"))
        .to_string();
    assert!(pin.starts_with("1:"), "{pin}");
    // The mirror keeps the handoff as written, whatever token asks.
    let replace = ureq::put(&format!("{}/{}", url(pm), zynzapd::standby::terms_rel(CHAIN, 1)))
        .set("Authorization", &format!("Bearer {NEW_MIRROR_TOKEN}"))
        .send_bytes(b"not the handoff");
    assert!(matches!(replace, Err(ureq::Error::Status(409 | 422, _))), "{replace:?}");

    // What the new term continues from, rebuilt here independently.
    let bundles = zynzapd::standby::read_da_root(&replica_dir.join("da"), CHAIN, zynzapd::dacrypt::key_from_hex(&da_key).ok().as_ref()).unwrap();
    let terms = zynzapd::standby::Terms::new(CHAIN, vec![fence_pk]);
    let rebuilt = zynzapd::standby::rebuild(CHAIN, zynzapd::object_verify::DEFAULT_MAX_IO, &bundles, &[], &terms).unwrap();
    assert_eq!(rebuilt.base.epoch, anchored, "the base is the last anchored epoch");
    // No re-sequencing: B's journal is A's, byte for byte, through the base,
    // and holds nothing past it.
    for n in 0..=anchored {
        let a = std::fs::read(zyn::journal::epoch_path(&a_at_death, CHAIN, n)).unwrap();
        let b = std::fs::read(zyn::journal::epoch_path(&dir_b, CHAIN, n)).unwrap();
        assert_eq!(a, b, "epoch {n}'s journal is byte-identical");
    }
    assert!(!zyn::journal::epoch_path(&dir_b, CHAIN, anchored + 1).exists());

    // 6. Sequencer B: waits out A's lease, then continues from the base.
    let pb = port();
    spawn(&mut procs, "b", node_bin, &node_env(&dir_b, pb, true, Some(&seq_file), &new_mirrors), &base.join("b.log"));
    let s = wait_for("sequencer B", 30, || status(pb));
    assert_eq!(s["term"].as_u64(), Some(1), "{s}");
    assert_eq!(s["epoch"].as_u64(), Some(anchored + 1), "it starts at the epoch after the base: {s}");
    assert_eq!(s["seq"].as_u64(), Some(rebuilt.base.seq), "{s}");
    assert_eq!(s["state_root"].as_str(), Some(zynzapd::standby::hex(&rebuilt.vm.state_root()).as_str()), "byte-identical state: {s}");
    if s["fence"].as_str() == Some("waiting") {
        assert!(submit(pb, 50).contains("Refused"), "nothing is taken while the old lease runs out");
    }
    wait_for("B's lease", 60, || (status(pb)?["fence"].as_str()? == "held").then_some(()));
    for bps in 9..=12 {
        seal_and_wait(pb, bps);
    }
    wait_for("B's anchors on the mirror", 30, || (index(&mirror_dir).last()?.epoch > anchored + 2).then_some(()));
    let (ok, err) = replica(replica_bin, &replica_env);
    let top = index(&mirror_dir).last().unwrap().epoch;
    assert_eq!(ok.last().copied(), Some(top), "the replica verifies the new term from genesis: {ok:?}\n{err}");
    assert!(err.contains("term 1"), "{err}");

    // 6b. A mirror that loses the handoff cannot roll a follower back: the
    //     pin in the follower's own configuration names the term.
    let term_file = mirror_dir.join(zynzapd::standby::terms_rel(CHAIN, 1));
    let handoff_bytes = std::fs::read(&term_file).unwrap();
    std::fs::remove_file(&term_file).unwrap();
    let fresh_replica = |pin: Option<&str>| {
        let dir = base.join(format!("fresh-replica-{}", pin.is_some()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut env = replica_env.clone();
        env.retain(|(k, _)| *k != "ZYN_REPLICA_DIR");
        env.push(("ZYN_REPLICA_DIR", dir.display().to_string()));
        if let Some(p) = pin {
            env.push(("ZYN_FENCE_TERM", p.to_string()));
        }
        replica(replica_bin, &env)
    };
    let (ok, err) = fresh_replica(Some(&pin));
    assert!(ok.is_empty() && err.contains("ZYN_FENCE_TERM names term 1"), "a pinned replica follows nothing without the handoff: {ok:?}\n{err}");
    // The old sequencer, given the pin, does not start even with no handoff on the mirror.
    let mut pinned_a = node_env(&dir_a, port(), true, None, &mirrors);
    pinned_a.push(("ZYN_FENCE_TERM", pin.clone()));
    let out = command(node_bin, &pinned_a).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("this sequencer is retired"));
    std::fs::write(&term_file, &handoff_bytes).unwrap();
    let (ok, err) = fresh_replica(Some(&pin));
    assert_eq!(ok.last().copied(), index(&mirror_dir).last().map(|e| e.epoch), "with the handoff back, the pinned replica verifies: {err}");
    // A pin that names another handoff is a second history.
    let (ok, err) = fresh_replica(Some(&format!("1:{}", "ab".repeat(32))));
    assert!(ok.is_empty() && err.contains("second history"), "{ok:?}\n{err}");

    // 7. The old sequencer comes back with this release: it fences itself.
    let index_before = std::fs::read(mirror_dir.join(zynzapd::publish::index_rel(CHAIN))).unwrap();
    spawn(&mut procs, "a", node_bin, &node_env(&dir_a, pa, true, None, &mirrors), &base.join("a2.log"));
    let s = wait_for("A, back", 30, || status(pa));
    assert_eq!(s["fence"].as_str(), Some("fenced"), "{s}");
    let halt = std::fs::read_to_string(dir_a.join(format!("chain-{CHAIN}.halted"))).unwrap();
    assert!(halt.contains("fenced: term 1"), "{halt}");
    assert!(submit(pa, 99).contains("Refused"), "a fenced sequencer takes nothing");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(std::fs::read(mirror_dir.join(zynzapd::publish::index_rel(CHAIN))).unwrap(), index_before, "and publishes nothing");
    procs.kill("a");

    // 8. The old sequencer comes back with a binary that ignores the fence:
    //    it seals and anchors its own epochs past the base and pushes them.
    //    With the token it held, the mirror refuses every push.
    procs.kill("b");
    let rogue = base.join("seq-a-rogue");
    copy_dir(&a_at_death, &rogue);
    spawn(&mut procs, "rogue", node_bin, &node_env(&rogue, pa, false, None, &mirrors), &base.join("rogue.log"));
    wait_for("the rogue", 30, || status(pa));
    let honest = index(&mirror_dir);
    for bps in 70..=73 {
        seal_and_wait(pa, bps);
    }
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(index(&mirror_dir), honest, "the retired token writes nothing");
    procs.kill("rogue");
    //    Had it stolen the new token too (or owned the mirror), the replica
    //    still refuses the history it writes.
    let rogue = base.join("seq-a-rogue2");
    copy_dir(&a_at_death, &rogue);
    spawn(&mut procs, "rogue", node_bin, &node_env(&rogue, pa, false, None, &new_mirrors), &base.join("rogue2.log"));
    wait_for("the rogue", 30, || status(pa));
    for bps in 70..=73 {
        seal_and_wait(pa, bps);
    }
    wait_for("the rogue's index on the mirror", 30, || (index(&mirror_dir) != honest).then_some(()));
    procs.kill("rogue");
    let (ok, err) = replica(replica_bin, &replica_env);
    assert!(err.contains("DISAGREES"), "a second history is refused: {ok:?}\n{err}");
    assert!(err.contains("second history") || err.contains("retired"), "{err}");

    // 9. B again: its next anchor puts the honest index back, and the replica
    //    goes on verifying it.
    spawn(&mut procs, "b", node_bin, &node_env(&dir_b, pb, true, Some(&seq_file), &new_mirrors), &base.join("b2.log"));
    wait_for("B's lease again", 30, || (status(pb)?["fence"].as_str()? == "held").then_some(()));
    for bps in 13..=14 {
        seal_and_wait(pb, bps);
    }
    wait_for("B's index back", 30, || {
        let i = index(&mirror_dir);
        (i.last()?.epoch > top && i.iter().any(|e| e.epoch == top)).then_some(())
    });
    let (ok, err) = replica(replica_bin, &replica_env);
    assert!(!err.contains("DISAGREES"), "{err}");
    assert_eq!(ok.last().copied(), Some(index(&mirror_dir).last().unwrap().epoch), "{err}");
}

/// The other two paths: a promotion that adopts sealed epochs recovered from
/// the old sequencer's disk (the replica then checks the new term's base in
/// the middle of an anchor's range), and a sequencer that loses sight of its
/// mirrors stopping until it can see them again.
#[test]
fn adopt_the_old_disk_and_stop_sealing_when_the_mirrors_go_dark() {
    let node_bin = env!("CARGO_BIN_EXE_zyn-object-node");
    let mirror_bin = env!("CARGO_BIN_EXE_zyn-mirror");
    let replica_bin = env!("CARGO_BIN_EXE_zyn-object-replica");
    let standby_bin = env!("CARGO_BIN_EXE_zyn-standby");
    let base = root("adopt");
    let mut procs = Procs(Vec::new());
    let fence_file = base.join("fence.key");
    let fence_keys = zynzapd::standby::hex(&zynzapd::standby::write_key_file(&fence_file).unwrap());
    let seq_file = base.join("standby.key");
    zynzapd::standby::write_key_file(&seq_file).unwrap();
    let other_file = base.join("other.key");
    zynzapd::standby::write_key_file(&other_file).unwrap();

    let (pm, mirror_dir) = (port(), base.join("mirror"));
    let mirror_env = |token: &str| vec![("ZYN_MIRROR_DIR", mirror_dir.display().to_string()), ("ZYN_MIRROR_LISTEN", format!("127.0.0.1:{pm}")), ("ZYN_MIRROR_TOKEN", token.to_string()), ("ZYN_MIRROR_PLAINTEXT", "yes".to_string()), ("ZYN_FENCE_KEYS", fence_keys.clone())];
    spawn(&mut procs, "mirror", mirror_bin, &mirror_env(MIRROR_TOKEN), &base.join("mirror.log"));
    wait_for("the mirror", 20, || std::net::TcpStream::connect(("127.0.0.1", pm)).ok());
    let old_mirrors = format!("{}|{MIRROR_TOKEN}", url(pm));
    let new_mirrors = format!("{}|{NEW_MIRROR_TOKEN}", url(pm));
    let mirrors = std::cell::RefCell::new(old_mirrors.clone());
    let node_env = |dir: &Path, p: u16, key: Option<&Path>| {
        let mut v = vec![
            ("ZYN_CHAIN_ID", CHAIN.to_string()),
            ("ZYN_DATA_DIR", dir.display().to_string()),
            ("ZYN_LISTEN", format!("127.0.0.1:{p}")),
            ("ZYN_EPOCH_SECS", "1".to_string()),
            ("ZYN_DEVNET_ANCHOR_EVERY", "2".to_string()),
            ("ZYN_DA_MIRRORS", mirrors.borrow().clone()),
            ("ZYN_SUBMIT_TOKEN", TOKEN.to_string()),
            ("ZYN_FENCE_KEYS", fence_keys.clone()),
            ("ZYN_FENCE_LEASE_SECS", "3".to_string()),
            ("ZYN_FENCE_MAX_LEASE_SECS", "3".to_string()),
            ("ZYN_FENCE_CHECK_SECS", "1".to_string()),
        ];
        if let Some(k) = key {
            v.push(("ZYN_SEQUENCER_KEY", k.display().to_string()));
        }
        v
    };

    // Refused configurations, before anything runs.
    let refuses = |envs: Vec<(&str, String)>, why: &str, says: &str| {
        let out = command(node_bin, &envs).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(out.status.code(), Some(2), "{why}: {err}");
        assert!(err.contains(says), "{why}: {err}");
    };
    let scratch = base.join("scratch");
    let mut no_mirrors = node_env(&scratch, port(), None);
    no_mirrors.retain(|(k, _)| *k != "ZYN_DA_MIRRORS");
    refuses(no_mirrors, "a fence with no mirrors to read it from", "ZYN_DA_MIRRORS is empty");
    let mut mainnet = node_env(&scratch, port(), None);
    mainnet[0].1 = "26460".into();
    refuses(mainnet, "devnet anchors on mainnet", "for a devnet");
    let mut bad_keys = node_env(&scratch, port(), None);
    bad_keys.push(("ZYN_FENCE_KEYS", "not-a-key".into()));
    refuses(bad_keys, "a fence key that is not one", "ZYN_FENCE_KEYS");

    // A: four epochs (anchors at 1 and 3), then a fifth sealed and never
    // anchored, and killed.
    let (pa, dir_a) = (port(), base.join("seq-a"));
    spawn(&mut procs, "a", node_bin, &node_env(&dir_a, pa, None), &base.join("a.log"));
    wait_for("sequencer A", 30, || (status(pa)?["fence"].as_str()? == "held").then_some(()));
    for bps in 1..=4 {
        seal_and_wait(pa, bps);
    }
    wait_for("two anchors", 20, || (index(&mirror_dir).len() >= 2).then_some(()));
    let replica_dir = base.join("replica");
    let replica_env = vec![
        ("ZYN_CHAIN_ID", CHAIN.to_string()),
        ("ZYN_DA_MIRRORS", url(pm)),
        ("ZYN_REPLICA_DIR", replica_dir.display().to_string()),
        ("ZYN_FENCE_KEYS", fence_keys.clone()),
    ];
    let (ok, err) = replica(replica_bin, &replica_env);
    let anchored = *ok.last().unwrap_or_else(|| panic!("{err}"));
    seal_and_wait(pa, 5);
    procs.kill("a");
    procs.kill("mirror");
    spawn(&mut procs, "mirror", mirror_bin, &mirror_env(NEW_MIRROR_TOKEN), &base.join("mirror-rotated.log"));
    wait_for("the mirror, rotated", 20, || std::net::TcpStream::connect(("127.0.0.1", pm)).ok());
    *mirrors.borrow_mut() = new_mirrors.clone();

    // Promote, adopting A's sealed epoch past the last anchor.
    let dir_b = base.join("seq-b");
    let promote = command(standby_bin, &[
        ("ZYN_CHAIN_ID", CHAIN.to_string()),
        ("ZYN_REPLICA_DIR", replica_dir.display().to_string()),
        ("ZYN_DATA_DIR", dir_b.display().to_string()),
        ("ZYN_FENCE_KEYS", fence_keys.clone()),
        ("ZYN_FENCE_KEY", fence_file.display().to_string()),
        ("ZYN_SEQUENCER_KEY", seq_file.display().to_string()),
        ("ZYN_DA_MIRRORS", new_mirrors.clone()),
        ("ZYN_DA_MIRRORS_RETIRED", old_mirrors.clone()),
        ("ZYN_FENCE_LEASE_SECS", "3".to_string()),
        ("ZYN_FENCE_MAX_LEASE_SECS", "3".to_string()),
        ("ZYN_FENCE_MARGIN_SECS", "1".to_string()),
        ("ZYN_EXTRA_JOURNAL", zyn::journal::dir_for(&dir_a, CHAIN).display().to_string()),
        ("ZYN_STANDBY_SKIP_ZCASH_CHECK", "yes".to_string()),
    ])
    .arg("promote")
    .output()
    .unwrap();
    let said = String::from_utf8_lossy(&promote.stdout).to_string();
    assert!(promote.status.success(), "{said}{}", String::from_utf8_lossy(&promote.stderr));
    assert!(said.contains("adopted past anchor   1"), "{said}");

    // The data directory belongs to its key: another one does not start it.
    let wrong_key = command(node_bin, &node_env(&dir_b, port(), Some(&other_file))).output().unwrap();
    assert_eq!(wrong_key.status.code(), Some(2), "{}", String::from_utf8_lossy(&wrong_key.stderr));
    assert!(String::from_utf8_lossy(&wrong_key.stderr).contains("not the sequencer of any term"));

    let pb = port();
    spawn(&mut procs, "b", node_bin, &node_env(&dir_b, pb, Some(&seq_file)), &base.join("b.log"));
    let s = wait_for("sequencer B", 30, || status(pb));
    assert_eq!(s["epoch"].as_u64(), Some(anchored + 2), "it continues after the adopted epoch: {s}");
    wait_for("B's lease", 60, || (status(pb)?["fence"].as_str()? == "held").then_some(()));
    seal_and_wait(pb, 6);
    wait_for("B's first anchor", 30, || (index(&mirror_dir).last()?.epoch > anchored + 1).then_some(()));
    let (ok, err) = replica(replica_bin, &replica_env);
    assert_eq!(ok.last().copied(), index(&mirror_dir).last().map(|e| e.epoch), "the base inside the range is checked and passes: {err}");

    // The mirror goes dark: past its lease B takes nothing and seals nothing.
    procs.kill("mirror");
    wait_for("the lease to lapse", 30, || (status(pb)?["fence"].as_str()? == "lapsed").then_some(()));
    let epoch = status(pb).unwrap()["epoch"].as_u64();
    assert!(submit(pb, 7).contains("Refused"), "no intent without the lease");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(status(pb).unwrap()["epoch"].as_u64(), epoch, "no seal without the lease");
    // Back: the lease renews and B goes on.
    spawn(&mut procs, "mirror", mirror_bin, &mirror_env(NEW_MIRROR_TOKEN), &base.join("mirror2.log"));
    wait_for("the lease again", 30, || (status(pb)?["fence"].as_str()? == "held").then_some(()));
    seal_and_wait(pb, 8);
}
