//! The outside verifier, end to end, with the real binaries (A77).
//!
//! A devnet sequencer seals and anchors to a mirror with a DA key. The team
//! hands that key to a verifier it has never shared a secret with: the
//! verifier sends its card, the team seals the key to it, the verifier opens
//! it into a file. The verifier's replica replays the sealed journals from
//! that file, and the verifier signs "I reproduced root R at epoch E", which
//! anyone then checks against the mirror's public index. No secret appears on
//! any command line or in any output.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use objectvm::{ObjectVm, Op};
use serde_json::{json, Value};
use zyn_vm::spec::MicrochainVm;

const CHAIN: u32 = 212;
const TOKEN: &str = "verifier-test-operator-token-for-a-local-devnet-only";
const MIRROR_TOKEN: &str = "verifier-test-mirror-token";

struct Procs(Vec<Child>);

impl Drop for Procs {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn root(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zyn-outside-verifier-{}-{name}", std::process::id()));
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

fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn url(p: u16) -> String {
    format!("http://127.0.0.1:{p}")
}

fn status(p: u16) -> Option<Value> {
    zynzapd::object_client::call(&url(p), "zyn_status", json!({})).ok()
}

fn seal_and_wait(p: u16, bps: u32) {
    let before = status(p).and_then(|s| s["epoch"].as_u64()).unwrap_or(0);
    let op = Op::SetFees { program: zyn_vm::program::configure_fees(), bridge_bps: bps };
    let hexed: String = ObjectVm::encode_intent(&op).iter().map(|b| format!("{b:02x}")).collect();
    let r = zynzapd::object_client::call(&url(p), "zyn_submit", json!({ "token": TOKEN, "intent": hexed })).unwrap();
    assert!(!r.to_string().contains("Refused"), "{r}");
    wait_for("a seal", 20, || (status(p)?["epoch"].as_u64()? > before).then_some(()));
}

fn said(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn ok(o: Output, secrets: &[&str]) -> String {
    let s = said(&o);
    assert!(o.status.success(), "{s}");
    for secret in secrets {
        assert!(!s.contains(secret), "a secret was printed: {s}");
    }
    s
}

fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn a_verifier_receives_the_key_by_handover_replays_and_publishes_a_checkable_attestation() {
    let node_bin = env!("CARGO_BIN_EXE_zyn-object-node");
    let mirror_bin = env!("CARGO_BIN_EXE_zyn-mirror");
    let replica_bin = env!("CARGO_BIN_EXE_zyn-object-replica");
    let verifier_bin = env!("CARGO_BIN_EXE_zyn-verifier");
    let base = root("main");
    let mut procs = Procs(Vec::new());
    // A test key for a local devnet, made here and used nowhere else.
    let da_key: String = (0..32).map(|i| format!("{:02x}", i * 5 + 3)).collect();

    let (pm, mirror_dir) = (port(), base.join("mirror"));
    procs.0.push(
        command(mirror_bin, &[("ZYN_MIRROR_DIR", mirror_dir.display().to_string()), ("ZYN_MIRROR_LISTEN", format!("127.0.0.1:{pm}")), ("ZYN_MIRROR_TOKEN", MIRROR_TOKEN.into())])
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("the mirror", 20, || std::net::TcpStream::connect(("127.0.0.1", pm)).ok());
    // The node's env file, as the team's box holds it.
    let node_env_file = base.join("node.env");
    std::fs::write(&node_env_file, format!("export ZYN_CHAIN_ID={CHAIN}\nexport ZYN_DA_KEY=\"{da_key}\"\n")).unwrap();
    let pn = port();
    procs.0.push(
        command(node_bin, &[
            ("ZYN_CHAIN_ID", CHAIN.to_string()),
            ("ZYN_DATA_DIR", base.join("seq").display().to_string()),
            ("ZYN_LISTEN", format!("127.0.0.1:{pn}")),
            ("ZYN_EPOCH_SECS", "1".into()),
            ("ZYN_DEVNET_ANCHOR_EVERY", "2".into()),
            ("ZYN_DA_MIRRORS", format!("{}|{MIRROR_TOKEN}", url(pm))),
            ("ZYN_DA_KEY", da_key.clone()),
            ("ZYN_SUBMIT_TOKEN", TOKEN.into()),
        ])
        .stderr(std::fs::File::create(base.join("node.log")).unwrap())
        .spawn()
        .unwrap(),
    );
    wait_for("the sequencer", 30, || status(pn));
    for bps in 1..=4 {
        seal_and_wait(pn, bps);
    }
    let index_rel = zynzapd::publish::index_rel(CHAIN);
    wait_for("two anchors on the mirror", 30, || {
        (zynzapd::publish::parse_index(&std::fs::read_to_string(mirror_dir.join(&index_rel)).ok()?).len() >= 2).then_some(())
    });

    // The verifier makes its key and card; the team makes its handover key.
    let vdir = base.join("verifier");
    std::fs::create_dir_all(&vdir).unwrap();
    let vkey = vdir.join("verifier.key");
    let card = ok(command(verifier_bin, &[]).args(["keygen", vkey.to_str().unwrap(), "test-verifier"]).output().unwrap(), &[]);
    assert_eq!(mode(&vkey), 0o600);
    let card_line = card.lines().find(|l| l.starts_with("zyn-verifier-card/1")).unwrap().to_string();
    let card_file = base.join("card.txt");
    std::fs::write(&card_file, format!("{card_line}\n")).unwrap();
    let team_key = base.join("team-handover.key");
    let team_pub = ok(command(verifier_bin, &[]).args(["sender-keygen", team_key.to_str().unwrap()]).output().unwrap(), &[]);
    let team_pub = team_pub.lines().map(str::trim).find(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit())).unwrap().to_string();
    let checked = ok(command(verifier_bin, &[]).args(["check-card", card_file.to_str().unwrap()]).output().unwrap(), &[]);
    assert!(checked.contains("test-verifier"), "{checked}");

    // The team seals the key from its env file. Nothing secret is printed.
    let handover = base.join("handover.bin");
    let sealed = ok(
        command(verifier_bin, &[])
            .args(["seal-keys", "--card", card_file.to_str().unwrap(), "--sender", team_key.to_str().unwrap(), "--chain", &CHAIN.to_string(), "--out", handover.to_str().unwrap(), "--env-file", node_env_file.to_str().unwrap()])
            .output()
            .unwrap(),
        &[&da_key],
    );
    let fp = sealed.lines().find_map(|l| l.trim().strip_prefix("da-key: fingerprint ")).unwrap().to_string();
    assert!(!std::fs::read(&handover).unwrap().windows(32).any(|w| zynzapd::verifier::hex(w) == da_key));

    // The verifier opens it: the fingerprints match, the key lands in a 0600 file.
    let keys_dir = vdir.join("keys");
    let opened = ok(
        command(verifier_bin, &[])
            .args(["open-keys", "--key", vkey.to_str().unwrap(), "--from", &team_pub, "--in", handover.to_str().unwrap(), "--out-dir", keys_dir.to_str().unwrap()])
            .output()
            .unwrap(),
        &[&da_key],
    );
    assert!(opened.contains(&fp), "the same fingerprint on both sides: {opened}");
    assert_eq!(std::fs::read_to_string(keys_dir.join("da.key")).unwrap().trim(), da_key);
    assert_eq!(mode(&keys_dir.join("da.key")), 0o600);
    // Again: refuses to overwrite. From an unpinned sender: refused.
    let again = command(verifier_bin, &[]).args(["open-keys", "--key", vkey.to_str().unwrap(), "--from", &team_pub, "--in", handover.to_str().unwrap(), "--out-dir", keys_dir.to_str().unwrap()]).output().unwrap();
    assert!(!again.status.success());
    let stranger = command(verifier_bin, &[]).args(["open-keys", "--key", vkey.to_str().unwrap(), "--from", &zynzapd::verifier::hex(&ed25519_dalek::SigningKey::from_bytes(&[3; 32]).verifying_key().to_bytes()), "--in", handover.to_str().unwrap(), "--out-dir", base.join("x").to_str().unwrap()]).output().unwrap();
    assert!(!stranger.status.success() && said(&stranger).contains("not a team key"), "{}", said(&stranger));

    // Its replica reads the key from that file, and keeps what it verified.
    let rdir = vdir.join("replica");
    let replica_env = vec![
        ("ZYN_CHAIN_ID", CHAIN.to_string()),
        ("ZYN_DA_MIRRORS", url(pm)),
        ("ZYN_DA_KEY_FILE", keys_dir.join("da.key").display().to_string()),
        ("ZYN_REPLICA_DIR", rdir.display().to_string()),
        ("ZYN_REPLICA_ONCE", "1".into()),
    ];
    let out = ok(command(replica_bin, &replica_env).output().unwrap(), &[&da_key]);
    assert!(out.contains("OK"), "{out}");
    let status_text = std::fs::read_to_string(rdir.join(format!("chain-{CHAIN}.status"))).unwrap();
    assert!(status_text.contains("zcash no") && status_text.contains("terms off"), "{status_text}");
    // Both the key and the file: refused, so it is never unclear which is used.
    let mut both = replica_env.clone();
    both.push(("ZYN_DA_KEY", da_key.clone()));
    assert!(!command(replica_bin, &both).output().unwrap().status.success());

    // The attestation, and anyone's check of it against the public index.
    let pub_dir = vdir.join("public");
    let att = ok(
        command(verifier_bin, &[])
            .args(["attest", "--key", vkey.to_str().unwrap(), "--replica-dir", rdir.to_str().unwrap(), "--chain", &CHAIN.to_string(), "--out-dir", pub_dir.to_str().unwrap()])
            .output()
            .unwrap(),
        &[&da_key],
    );
    assert!(att.contains("anchor NOT checked on Zcash"), "a replay-only replica says so: {att}");
    let latest = pub_dir.join(format!("chain-{CHAIN}-latest.json"));
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&latest).unwrap()).unwrap();
    let verifier_pub = doc["verifier"].as_str().unwrap().to_string();
    let checked = ok(command(verifier_bin, &[]).args(["check", latest.to_str().unwrap(), "--index", &url(pm), "--verifier", &verifier_pub]).output().unwrap(), &[]);
    assert!(checked.contains("the index agrees"), "{checked}");
    // A document with another root fails; so does the wrong verifier.
    let mut lie = doc.clone();
    lie["root"] = json!("00".repeat(32));
    let lie_file = base.join("lie.json");
    std::fs::write(&lie_file, lie.to_string()).unwrap();
    assert!(!command(verifier_bin, &[]).args(["check", lie_file.to_str().unwrap()]).output().unwrap().status.success());
    let wrong = command(verifier_bin, &[]).args(["check", latest.to_str().unwrap(), "--verifier", &"cd".repeat(32)]).output().unwrap();
    assert!(!wrong.status.success());
    // A stale replica does not attest.
    let stale = command(verifier_bin, &[])
        .args(["attest", "--key", vkey.to_str().unwrap(), "--replica-dir", rdir.to_str().unwrap(), "--chain", &CHAIN.to_string(), "--out-dir", pub_dir.to_str().unwrap(), "--max-age", "0"])
        .output()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let stale = if stale.status.success() {
        command(verifier_bin, &[])
            .args(["attest", "--key", vkey.to_str().unwrap(), "--replica-dir", rdir.to_str().unwrap(), "--chain", &CHAIN.to_string(), "--out-dir", pub_dir.to_str().unwrap(), "--max-age", "0"])
            .output()
            .unwrap()
    } else {
        stale
    };
    assert!(said(&stale).contains("not following the chain"), "{}", said(&stale));
}
