//! `ops/standby-promote.sh` itself, dry run and execute, against a local
//! mirror and a devnet sequencer: the mirror-token preflight, the idle check
//! of the standby's own tunnels, the promotion, and the tunnels going live.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use objectvm::{ObjectVm, Op};
use serde_json::{json, Value};
use zyn_vm::spec::MicrochainVm;

const CHAIN: u32 = 212;
const TOKEN: &str = "promote-script-operator-token-for-a-local-devnet-only";
const OLD_MIRROR_TOKEN: &str = "promote-script-old-mirror-token";
const NEW_MIRROR_TOKEN: &str = "promote-script-new-mirror-token";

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
    zynzapd::object_client::call(&url(p), "zyn_submit", json!({ "token": TOKEN, "intent": hexed })).unwrap();
    wait_for("a seal", 20, || (status(p)?["epoch"].as_u64()? > before).then_some(()));
}

fn spawn(procs: &mut Procs, name: &str, bin: &str, envs: &[(&str, String)], log: &Path) {
    let mut c = Command::new(bin);
    c.env_clear().envs(envs.iter().map(|(k, v)| (*k, v.as_str()))).stdout(Stdio::null()).stderr(std::fs::File::create(log).unwrap());
    procs.0.push((name.to_string(), c.spawn().unwrap()));
}

fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn the_promote_script_needs_rotated_tokens_and_idle_tunnels_and_brings_the_tunnels_up() {
    let bin_dir = PathBuf::from(env!("CARGO_BIN_EXE_zyn-standby")).parent().unwrap().to_path_buf();
    let node_bin = env!("CARGO_BIN_EXE_zyn-object-node");
    let mirror_bin = env!("CARGO_BIN_EXE_zyn-mirror");
    let replica_bin = env!("CARGO_BIN_EXE_zyn-object-replica");
    let base = std::env::temp_dir().join(format!("zyn-promote-script-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let mut procs = Procs(Vec::new());
    let fence_file = base.join("fence.key");
    let fence_keys = zynzapd::standby::hex(&zynzapd::standby::write_key_file(&fence_file).unwrap());
    let seq_file = base.join("standby.key");
    zynzapd::standby::write_key_file(&seq_file).unwrap();

    let (pm, mirror_dir) = (port(), base.join("mirror"));
    let mirror_env = |t: &str| vec![("ZYN_MIRROR_DIR", mirror_dir.display().to_string()), ("ZYN_MIRROR_LISTEN", format!("127.0.0.1:{pm}")), ("ZYN_MIRROR_TOKEN", t.to_string()), ("ZYN_MIRROR_PLAINTEXT", "yes".to_string()), ("ZYN_FENCE_KEYS", fence_keys.clone())];
    spawn(&mut procs, "mirror", mirror_bin, &mirror_env(OLD_MIRROR_TOKEN), &base.join("mirror.log"));
    wait_for("the mirror", 20, || std::net::TcpStream::connect(("127.0.0.1", pm)).ok());
    let pa = port();
    spawn(&mut procs, "a", node_bin, &[
        ("ZYN_CHAIN_ID", CHAIN.to_string()),
        ("ZYN_DATA_DIR", base.join("seq-a").display().to_string()),
        ("ZYN_LISTEN", format!("127.0.0.1:{pa}")),
        ("ZYN_EPOCH_SECS", "1".into()),
        ("ZYN_DEVNET_ANCHOR_EVERY", "2".into()),
        ("ZYN_DA_MIRRORS", format!("{}|{OLD_MIRROR_TOKEN}", url(pm))),
        ("ZYN_SUBMIT_TOKEN", TOKEN.into()),
        ("ZYN_FENCE_KEYS", fence_keys.clone()),
        ("ZYN_FENCE_LEASE_SECS", "2".into()),
        ("ZYN_FENCE_CHECK_SECS", "1".into()),
    ], &base.join("a.log"));
    wait_for("sequencer A", 30, || (status(pa)?["fence"].as_str()? == "held").then_some(()));
    for bps in 1..=4 {
        seal_and_wait(pa, bps);
    }
    let index = || zynzapd::publish::parse_index(&std::fs::read_to_string(mirror_dir.join(zynzapd::publish::index_rel(CHAIN))).unwrap_or_default());
    wait_for("two anchors", 30, || (index().len() >= 2).then_some(()));
    procs.kill("a");
    let replica_dir = base.join("replica");
    let out = Command::new(replica_bin)
        .env_clear()
        .envs([("ZYN_CHAIN_ID", CHAIN.to_string()), ("ZYN_DA_MIRRORS", url(pm)), ("ZYN_REPLICA_DIR", replica_dir.display().to_string()), ("ZYN_FENCE_KEYS", fence_keys.clone()), ("ZYN_REPLICA_ONCE", "1".into())])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("OK"), "{}", String::from_utf8_lossy(&out.stderr));

    // The standby's own tunnels: one custodian key, idle; a stub systemctl.
    let tdir = base.join("tunnels");
    std::fs::create_dir_all(&tdir).unwrap();
    assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "c2", "-f", tdir.join("cust2").to_str().unwrap()]).status().unwrap().success());
    let stub = tdir.join("systemctl");
    std::fs::write(&stub, "#!/bin/sh\n[ \"$1\" = is-active ] && exit 3\nexit 0\n").unwrap();
    chmod(&stub, 0o755);
    let ak = tdir.join("authorized_keys");
    let tenv = tdir.join("tunnels.env");
    std::fs::write(&tenv, format!(
        "ZYN_STANDBY_REVERSE=\"2:{}:{}:air-custody-standby\"\nZYN_STANDBY_AUTHORIZED_KEYS={}\nZYN_STANDBY_SYSTEMCTL={}\nZYN_STANDBY_WAIT=1\n",
        port(), tdir.join("cust2.pub").display(), ak.display(), stub.display()
    )).unwrap();
    chmod(&tenv, 0o600);
    let tunnels = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ops/standby-tunnels.sh");
    assert!(Command::new("bash").arg(&tunnels).args(["--env", tenv.to_str().unwrap(), "--install"]).status().unwrap().success());

    let dir_b = base.join("seq-b");
    let env_file = base.join("standby.env");
    let write_env = |mirrors_token: &str| {
        std::fs::write(&env_file, format!(
            "export ZYN_CHAIN_ID={CHAIN}\nexport ZYN_REPLICA_DIR={}\nexport ZYN_DATA_DIR={}\nexport ZYN_DA_MIRRORS='{}|{mirrors_token}'\nexport ZYN_DA_MIRRORS_RETIRED='{}|{OLD_MIRROR_TOKEN}'\nexport ZYN_FENCE_KEYS={fence_keys}\nexport ZYN_FENCE_KEY={}\nexport ZYN_SEQUENCER_KEY={}\nexport ZYN_FENCE_LEASE_SECS=2\nexport ZYN_FENCE_MARGIN_SECS=1\nexport ZYN_STANDBY_SKIP_ZCASH_CHECK=yes\nexport ZYN_STANDBY_TUNNELS_ENV={}\nexport ZYN_BIN={}\n",
            replica_dir.display(), dir_b.display(), url(pm), url(pm), fence_file.display(), seq_file.display(), tenv.display(), bin_dir.display()
        )).unwrap();
        chmod(&env_file, 0o600);
    };
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ops/standby-promote.sh");
    let run = |args: &[&str]| {
        let o = Command::new("bash").arg(&script).arg("--env").arg(&env_file).args(args).env("PATH", std::env::var("PATH").unwrap_or_default()).output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };

    // Dry run before rotating: it says what is missing and writes nothing.
    write_env(OLD_MIRROR_TOKEN);
    let (ok, out) = run(&[]);
    assert!(ok, "{out}");
    assert!(out.contains("the retired one") && out.contains("DRY RUN"), "{out}");
    assert!(out.contains("tunnels are idle"), "{out}");
    let (ok, out) = run(&["--execute", "--custody-rotated"]);
    assert!(!ok && out.contains("the retired one"), "execute refuses unrotated tokens: {out}");
    assert!(!dir_b.exists());

    // Rotate, then execute.
    procs.kill("mirror");
    spawn(&mut procs, "mirror", mirror_bin, &mirror_env(NEW_MIRROR_TOKEN), &base.join("mirror2.log"));
    wait_for("the mirror, rotated", 20, || std::net::TcpStream::connect(("127.0.0.1", pm)).ok());
    write_env(NEW_MIRROR_TOKEN);
    let (ok, out) = run(&["--execute", "--custody-rotated"]);
    assert!(ok, "{out}");
    assert!(out.contains("refuses the retired token"), "{out}");
    assert!(out.contains("ZYN_FENCE_TERM=1:"), "{out}");
    assert!(out.contains("custodian share(s) reachable here"), "the tunnels went live: {out}");
    assert!(mirror_dir.join(zynzapd::standby::terms_rel(CHAIN, 1)).exists());
    assert!(dir_b.join(format!("chain-{CHAIN}.promoted")).exists());
    let lines = std::fs::read_to_string(&ak).unwrap();
    assert!(!lines.contains("permitlisten=\"127.0.0.1:9\""), "live after the promotion: {lines}");
    // Run again: the data directory is taken, and the tunnels are no longer idle.
    let (ok, out) = run(&["--execute", "--custody-rotated"]);
    assert!(!ok, "{out}");
}
