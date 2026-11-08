//! The standby's own custody tunnels (`ops/standby-tunnels.sh`) against a
//! real sshd on 127.0.0.1: idle until promotion, live after `--up`, idle
//! again after `--down`. Skipped where there is no sshd binary.
//!
//! What it shows: while idle, a custodian's standby key authenticates and can
//! forward nothing, so the standby cannot reach that share; `--check-idle`
//! (the promotion's preflight) says so. After `--up` the same key opens its
//! one port and no other. `--down` puts the option back and ends the session.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Kill(Vec<Child>);
impl Drop for Kill {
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

fn listening(p: u16) -> bool {
    std::net::TcpStream::connect_timeout(&format!("127.0.0.1:{p}").parse().unwrap(), Duration::from_millis(300)).is_ok()
}

fn wait(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < until, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn keygen(p: &Path, comment: &str) {
    assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f", p.to_str().unwrap()]).status().unwrap().success());
}

fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("ops").join("standby-tunnels.sh")
}

#[test]
fn the_standby_tunnels_are_idle_until_promotion_and_live_after() {
    let sshd = ["/usr/sbin/sshd", "/usr/bin/sshd"].into_iter().map(PathBuf::from).find(|p| p.exists());
    let Some(sshd) = sshd else {
        eprintln!("no sshd binary here; skipped");
        return;
    };
    let d = std::env::temp_dir().join(format!("zyn-standby-tunnels-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    keygen(&d.join("host"), "host");
    keygen(&d.join("cust2"), "c2");
    keygen(&d.join("cust3"), "c3");
    keygen(&d.join("fwd1"), "f1");
    let ak = d.join("authorized_keys");
    // An unrelated line the script must keep.
    std::fs::write(&ak, "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA6dTSwgE+9AYGCaLqdRJg3pPTLMV5Fj2YuwRvbh0H1d admin\n").unwrap();
    chmod(&ak, 0o600);
    let ps = port();
    std::fs::write(
        d.join("sshd_config"),
        format!(
            "Port {ps}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nPidFile {}\n",
            d.join("host").display(),
            ak.display(),
            d.join("sshd.pid").display()
        ),
    )
    .unwrap();
    let mut procs = Kill(vec![Command::new(&sshd).args(["-D", "-e", "-f", d.join("sshd_config").to_str().unwrap()]).stderr(std::fs::File::create(d.join("sshd.log")).unwrap()).spawn().unwrap()]);
    wait("sshd", 10, || listening(ps));
    let host_pub = std::fs::read_to_string(d.join("host.pub")).unwrap();
    let kh = d.join("known_hosts");
    std::fs::write(&kh, format!("[127.0.0.1]:{ps} {}\n", host_pub.split_whitespace().take(2).collect::<Vec<_>>().join(" "))).unwrap();

    // A stub systemctl: the forward unit is written, not run, in a test.
    let calls = d.join("systemctl.calls");
    let stub = d.join("systemctl");
    std::fs::write(&stub, format!("#!/bin/sh\necho \"$@\" >> {}\n[ \"$1\" = is-active ] && exit 3\nexit 0\n", calls.display())).unwrap();
    chmod(&stub, 0o755);
    let (p2, p3, pf) = (port(), port(), port());
    let env = d.join("tunnels.env");
    std::fs::write(
        &env,
        format!(
            "ZYN_STANDBY_REVERSE=\"2:{p2}:{}:air-custody-standby 3:{p3}:{}:win-custody-standby\"\nZYN_STANDBY_FORWARD=\"1:{pf}:{user}@127.0.0.1:{ps}:{}:{}:{ps}\"\nZYN_STANDBY_AUTHORIZED_KEYS={}\nZYN_STANDBY_UNIT_DIR={}\nZYN_STANDBY_SYSTEMCTL={}\nZYN_STANDBY_WAIT=2\n",
            d.join("cust2.pub").display(),
            d.join("cust3.pub").display(),
            d.join("fwd1").display(),
            kh.display(),
            ak.display(),
            d.display(),
            stub.display()
        ),
    )
    .unwrap();
    let run = |action: &str| {
        let o = Command::new("bash").arg(script()).args(["--env", env.to_str().unwrap(), action]).output().unwrap();
        (o.status.code(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    chmod(&env, 0o644);
    assert!(run("--install").1.contains("make it 600"));
    chmod(&env, 0o600);

    // A custodian's standby tunnel: forward-only key, pinned host key.
    let tunnel = |key: &str, listen: u16| {
        Command::new("ssh")
            .args(["-N", "-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes", "-i", d.join(key).to_str().unwrap()])
            .args(["-o", "StrictHostKeyChecking=yes", "-o", &format!("UserKnownHostsFile={}", kh.display()), "-o", "ExitOnForwardFailure=yes"])
            .args(["-p", &ps.to_string(), "-R", &format!("127.0.0.1:{listen}:127.0.0.1:{ps}"), &format!("{user}@127.0.0.1")])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };

    let (code, out) = run("--install");
    assert_eq!(code, Some(0), "{out}");
    // This sshd is also the forward's far host: its operator authorizes the
    // standby's forward key idle, as --install says.
    let idle_far = out.lines().map(str::trim).find(|l| l.starts_with("restrict") && l.contains("permitopen=\"127.0.0.1:9\"") && l.ends_with("zyn-standby-forward-1")).unwrap().to_string();
    let live_far = out.lines().map(str::trim).find(|l| l.starts_with("restrict") && l.contains(&format!("permitopen=\"127.0.0.1:{ps}\""))).unwrap().to_string();
    let append = |line: &str| {
        let mut t = std::fs::read_to_string(&ak).unwrap();
        t.push_str(line);
        t.push('\n');
        std::fs::write(&ak, t).unwrap();
    };
    append(&idle_far);
    let text = std::fs::read_to_string(&ak).unwrap();
    assert!(text.contains(" admin\n"), "other lines are kept");
    assert_eq!(text.lines().filter(|l| l.ends_with("custody-standby") && l.contains("permitopen=\"127.0.0.1:9\",permitlisten=\"127.0.0.1:9\"")).count(), 2, "{text}");
    assert!(d.join("zyn-standby-forward-1.service").exists());
    assert!(std::fs::read_to_string(d.join("zyn-standby-forward-1.service")).unwrap().contains("StrictHostKeyChecking=yes"));
    assert!(!std::fs::read_to_string(&calls).unwrap_or_default().contains("start"), "install starts nothing");
    let (code, out) = run("--check-idle");
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("refuses this box's forward"), "the forward was tried for real: {out}");

    // A planted duplicate: the same custodian key under another comment (or
    // none), with a live listen. Not idle, whatever the comments say.
    let blob = std::fs::read_to_string(d.join("cust2.pub")).unwrap().split_whitespace().take(2).collect::<Vec<_>>().join(" ");
    append(&format!("restrict,port-forwarding,permitlisten=\"127.0.0.1:{p2}\" {blob}"));
    let (code, out) = run("--check-idle");
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("duplicated"), "{out}");
    // Every rewrite removes it.
    let (code, out) = run("--down");
    assert_eq!(code, Some(0), "{out}");
    let text = std::fs::read_to_string(&ak).unwrap();
    assert_eq!(text.matches(&blob).count(), 1, "{text}");
    assert!(text.contains(" admin\n") && text.contains(&idle_far), "other lines are kept");
    // Same key, other options, alone: altered, not idle.
    let altered = text.replace(&format!("permitlisten=\"127.0.0.1:9\" {blob}"), &format!("permitlisten=\"127.0.0.1:{p2}\" {blob}"));
    std::fs::write(&ak, &altered).unwrap();
    let (code, out) = run("--check-idle");
    assert_eq!(code, Some(1), "{out}");
    let (code, _) = run("--down");
    assert_eq!(code, Some(0));
    // The same key written the ways sshd also accepts: tabs, runs of spaces,
    // a CRLF ending. Each is found, fails the check, and goes on the rewrite.
    let (kt, kb) = blob.split_once(' ').unwrap();
    for planted in [
        format!("restrict,port-forwarding,permitlisten=\"127.0.0.1:{p2}\"\t{kt}\t{kb}\ttabbed"),
        format!("restrict,port-forwarding,permitlisten=\"127.0.0.1:{p2}\"   {kt}    {kb}"),
        format!("{kt}  {kb} crlf\r"),
        format!("  command=\"/bin/echo a b\",restrict {kt} {kb}"),
    ] {
        append(&planted);
        let (code, out) = run("--check-idle");
        assert_eq!(code, Some(1), "{planted:?}: {out}");
        assert!(out.contains("duplicated"), "{planted:?}: {out}");
        let (code, out) = run("--down");
        assert_eq!(code, Some(0), "{out}");
        let after = std::fs::read_to_string(&ak).unwrap();
        assert_eq!(after.lines().filter(|l| l.contains(kb)).count(), 1, "{planted:?} was removed: {after}");
    }
    // A line it cannot parse: the check fails (it cannot say what the line
    // allows), and a rewrite leaves it for a human.
    let unparseable = format!("restrict,permitlisten=\"127.0.0.1:{p2} {kt} {kb}");
    for line in [unparseable.as_str(), "garbage-without-a-key"] {
        append(line);
        let (code, out) = run("--check-idle");
        assert_eq!(code, Some(1), "{out}");
        assert!(out.contains("cannot parse"), "{out}");
        assert!(!out.contains(kb), "the key itself is not printed: {out}");
        run("--down");
        let after = std::fs::read_to_string(&ak).unwrap();
        assert!(after.contains(line), "kept for a human");
        std::fs::write(&ak, after.replace(&format!("{line}\n"), "")).unwrap();
    }
    let (code, out) = run("--check-idle");
    assert_eq!(code, Some(0), "{out}");

    // A far host that does not answer is not shown to refuse: not idle,
    // unless the operator says so, loudly.
    let env2 = d.join("unreachable.env");
    let closed = port();
    std::fs::write(&env2, std::fs::read_to_string(&env).unwrap().replace(&format!(":{ps}\""), &format!(":{closed}\""))).unwrap();
    chmod(&env2, 0o600);
    let run2 = |extra: &[(&str, &str)]| {
        let o = Command::new("bash").arg(script()).args(["--env", env2.to_str().unwrap(), "--check-idle"]).envs(extra.iter().copied()).output().unwrap();
        (o.status.code(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    let (code, out) = run2(&[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("does not answer"), "{out}");
    let (code, out) = run2(&[("ZYN_STANDBY_ALLOW_UNREACHABLE", "yes")]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("!!") && out.contains("NOT CHECKED"), "{out}");

    // The far host's line live before a promotion: --check-idle opens the
    // forward and refuses.
    let text = std::fs::read_to_string(&ak).unwrap();
    std::fs::write(&ak, text.replace(&idle_far, &live_far)).unwrap();
    let (code, out) = run("--check-idle");
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("OPENS this box's forward"), "{out}");
    let text = std::fs::read_to_string(&ak).unwrap();
    std::fs::write(&ak, text.replace(&live_far, &idle_far)).unwrap();
    let (code, out) = run("--check-idle");
    assert_eq!(code, Some(0), "{out}");

    // Idle: the key logs in and its forward is refused, so the tunnel ends.
    let mut idle = tunnel("cust2", p2);
    let until = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(s) = idle.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < until, "an idle key's tunnel stayed up");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(!status.success());
    assert!(!listening(p2));
    // The idle key cannot take another custodian's port either.
    let mut wrong = tunnel("cust2", p3);
    std::thread::sleep(Duration::from_secs(2));
    assert!(!listening(p3));
    let _ = wrong.kill();
    let _ = wrong.wait();

    // Promotion: --up makes the lines live and starts the forward. No
    // custodian has connected yet, so it says so and exits 3.
    let (code, out) = run("--up");
    assert_eq!(code, Some(3), "{out}");
    assert!(out.contains("0 of 3"), "{out}");
    assert!(std::fs::read_to_string(&calls).unwrap().contains("start zyn-standby-forward-1.service"));
    procs.0.push(tunnel("cust2", p2));
    wait("custodian 2's forward", 10, || listening(p2));
    // Its key is live for its own port only.
    let mut other = tunnel("cust2", p3);
    std::thread::sleep(Duration::from_secs(2));
    assert!(!listening(p3), "a live key still opens only its own port");
    let _ = other.kill();
    let _ = other.wait();
    let (_, st) = run("--status");
    assert!(st.contains("air-custody-standby  live") && st.contains("connected"), "{st}");
    let (code, out) = run("--check-idle");
    assert_eq!(code, Some(1), "after --up the preflight refuses: {out}");

    // Failing back: idle again, and the open session is ended.
    let (code, out) = run("--down");
    assert_eq!(code, Some(0), "{out}");
    wait("the session on port 2 to end", 10, || !listening(p2));
    assert_eq!(std::fs::read_to_string(&ak).unwrap().matches("permitlisten=\"127.0.0.1:9\"").count(), 3, "the two custodians idle, and the far-side forward line");
    let mut again = tunnel("cust2", p2);
    std::thread::sleep(Duration::from_secs(2));
    assert!(!listening(p2), "after --down the key forwards nothing");
    let _ = again.kill();
    let _ = again.wait();
    let (code, out) = run("--check-idle");
    assert_eq!(code, Some(0), "{out}");
}
