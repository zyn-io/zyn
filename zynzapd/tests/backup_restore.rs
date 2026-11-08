//! The off-box backup and its restore into a standby, with the real scripts
//! (`ops/backup/zyn-backup`, `ops/backup/zyn-restore`) and `zyn-seal`.
//!
//! A node's data directory holds files the DA mirror does not carry. They
//! are sealed to an offline key, shipped to a destination, opened with that
//! key only, checked against their manifest, and restored into a promoted
//! data directory without overwriting anything the promotion wrote. The vault
//! note trees come back as trees whose roots can be checked against Zcash.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CHAIN: u32 = 212;

fn root(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zyn-backup-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("ops").join("backup").join(name)
}

fn run(cmd: &mut Command) -> (bool, String) {
    let o: Output = cmd.env("ZYN_SEAL", env!("CARGO_BIN_EXE_zyn-seal")).output().unwrap();
    (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_backup_opens_only_with_the_offline_key_and_restores_into_a_promoted_directory() {
    let base = root("main");
    let seal = env!("CARGO_BIN_EXE_zyn-seal");

    // A node's data directory: what the mirror does not carry, and what it does.
    let data = base.join("node");
    std::fs::create_dir_all(&data).unwrap();
    let account = "a1".repeat(32);
    std::fs::write(data.join(format!("chain-{CHAIN}.deposit-accounts")), format!("{account}\n")).unwrap();
    std::fs::write(data.join(format!("chain-{CHAIN}.exits-inflight")), b"exit in flight: marker-exits\n").unwrap();
    std::fs::write(data.join(format!("chain-{CHAIN}.bridge")), b"4400000\n").unwrap();
    std::fs::write(data.join(format!("chain-{CHAIN}.unattributed")), b"held note\n").unwrap();
    std::fs::write(data.join(format!("chain-{CHAIN}.object-state")), b"state: on the mirror, not backed up").unwrap();
    std::fs::write(data.join(format!("chain-{CHAIN}.halted")), b"halted: never backed up").unwrap();
    std::fs::write(data.join("chain-26460.deposit-accounts"), b"another chain's").unwrap();
    let mut orchard_tree = zyn_custody::notes::NoteStore::empty_at(4_400_000);
    orchard_tree.begin_block(4_400_001);
    orchard_tree.append(&orchard::note::ExtractedNoteCommitment::from_bytes(&[0u8; 32]).unwrap(), false);
    orchard_tree.finish_block(4_400_001);
    let ironwood_tree = {
        let mut t = zyn_custody::notes::NoteStore::empty_at(4_400_000);
        t.finish_block(4_400_001);
        t
    };
    for (pool, t) in [(orchard::ValuePool::Orchard, &orchard_tree), (orchard::ValuePool::Ironwood, &ironwood_tree)] {
        std::fs::write(zynzapd::boot::note_tree_path(&data, CHAIN, pool), t.encode()).unwrap();
    }
    // Outside it: where exits pay, and a bridge's state.
    let etc = base.join("etc");
    std::fs::create_dir_all(etc.join("sol-bridge")).unwrap();
    let reveals = etc.join("zcash-exit-reveals");
    std::fs::write(&reveals, b"reveal: marker-reveals\n").unwrap();
    std::fs::write(etc.join("sol-bridge").join("inflight.json"), b"{\"marker\":\"sol\"}").unwrap();

    // The offline key, made off the server; the server gets its public half.
    let offline = base.join("offline.key");
    let (okk, out) = run(Command::new(seal).args(["keygen", offline.to_str().unwrap()]));
    assert!(okk, "{out}");
    let public = out.lines().find(|l| l.starts_with("zynseal1:")).unwrap().to_string();
    // This box's backup signing key; its public half is pinned at restore.
    let signer_key = base.join("signer.key");
    let (okk, out) = run(Command::new(seal).args(["signer-keygen", signer_key.to_str().unwrap()]));
    assert!(okk, "{out}");
    let signer = out.lines().find(|l| l.len() == 64).unwrap().to_string();
    let dest = base.join("offsite");
    let work = base.join("work");
    let env = base.join("backup.env");
    std::fs::write(
        &env,
        format!(
            "ZYN_BACKUP_CHAIN={CHAIN}\nZYN_BACKUP_DATA_DIR={}\nZYN_BACKUP_EXTRA=\"{} {}\"\nZYN_BACKUP_TO={public}\nZYN_BACKUP_DEST=dir:{}\nZYN_BACKUP_WORK={}\nZYN_BACKUP_KEEP_LOCAL=1\nZYN_BACKUP_SIGN_KEY={}\n",
            data.display(),
            reveals.display(),
            etc.join("sol-bridge").display(),
            dest.display(),
            work.display(),
            signer_key.display()
        ),
    )
    .unwrap();
    chmod(&env, 0o644);
    let (okk, out) = run(Command::new(script("zyn-backup")).args(["--env", env.to_str().unwrap()]));
    assert!(!okk && out.contains("make it 600"), "a world-readable config is refused: {out}");
    chmod(&env, 0o600);
    let (okk, out) = run(Command::new(script("zyn-backup")).args(["--env", env.to_str().unwrap(), "--dry-run"]));
    assert!(okk && out.contains("dry run"), "{out}");
    assert!(!dest.exists(), "a dry run sends nothing");
    let (okk, out) = run(Command::new(script("zyn-backup")).args(["--env", env.to_str().unwrap()]));
    assert!(okk, "{out}");
    let shipped: Vec<PathBuf> = std::fs::read_dir(&dest).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "zsl")).collect();
    assert_eq!(shipped.len(), 1, "{shipped:?}");
    assert!(shipped[0].with_extension("zsl.sig").exists(), "the signature ships beside it");
    let sealed = std::fs::read(&shipped[0]).unwrap();
    for marker in ["marker-exits", "marker-reveals", &account] {
        assert!(!sealed.windows(marker.len()).any(|w| w == marker.as_bytes()), "{marker} is readable in the backup");
    }
    // A second run keeps one local copy, and the last-ok heartbeat.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (okk, out) = run(Command::new(script("zyn-backup")).args(["--env", env.to_str().unwrap()]));
    assert!(okk, "{out}");
    let local = std::fs::read_dir(&work).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".zsl")).count();
    assert_eq!(local, 1);
    assert!(work.join(format!("last-ok-{CHAIN}")).exists());

    // Another key does not open it; an altered copy does not open.
    let other = base.join("other.key");
    assert!(run(Command::new(seal).args(["keygen", other.to_str().unwrap()])).0);
    let stage = base.join("stage");
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["stage", "--from", shipped[0].to_str().unwrap(), "--signer", &signer, "--identity", other.to_str().unwrap(), "--stage", stage.to_str().unwrap()]));
    assert!(!okk && out.contains("does not open"), "{out}");
    let altered = base.join("altered.zsl");
    let mut bad = sealed.clone();
    let mid = bad.len() / 2;
    bad[mid] ^= 1;
    std::fs::write(&altered, &bad).unwrap();
    std::fs::copy(shipped[0].with_extension("zsl.sig"), base.join("altered.zsl.sig")).unwrap();
    let _ = std::fs::remove_dir_all(&stage);
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["stage", "--from", altered.to_str().unwrap(), "--signer", &signer, "--identity", offline.to_str().unwrap(), "--stage", stage.to_str().unwrap()]));
    assert!(!okk && out.contains("not signed by a pinned signer"), "{out}");

    // Review S-3: a backup forged with the public seal key (by the old box or
    // the storage provider) is refused before anything is opened: unsigned,
    // signed by another key, or a real signature on a renamed file.
    let forged = base.join(shipped[0].file_name().unwrap().to_str().unwrap().replace("Z.zsl", "Y.zsl"));
    std::fs::write(&forged, &sealed).unwrap();
    let _ = std::fs::remove_dir_all(&stage);
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["stage", "--from", forged.to_str().unwrap(), "--signer", &signer, "--identity", offline.to_str().unwrap(), "--stage", stage.to_str().unwrap()]));
    assert!(!okk && out.contains("an unsigned backup is not restored"), "{out}");
    std::fs::copy(shipped[0].with_extension("zsl.sig"), forged.with_extension("zsl.sig")).unwrap();
    let _ = std::fs::remove_dir_all(&stage);
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["stage", "--from", forged.to_str().unwrap(), "--signer", &signer, "--identity", offline.to_str().unwrap(), "--stage", stage.to_str().unwrap()]));
    assert!(!okk && out.contains("renamed"), "{out}");
    let other_signer = base.join("other-signer.key");
    let (_, other_pk) = run(Command::new(seal).args(["signer-keygen", other_signer.to_str().unwrap()]));
    let other_pk = other_pk.lines().find(|l| l.len() == 64).unwrap().to_string();
    let _ = std::fs::remove_dir_all(&stage);
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["stage", "--from", shipped[0].to_str().unwrap(), "--signer", &other_pk, "--identity", offline.to_str().unwrap(), "--stage", stage.to_str().unwrap()]));
    assert!(!okk && out.contains("not a pinned"), "{out}");
    let _ = std::fs::remove_dir_all(&stage);
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["stage", "--from", shipped[0].to_str().unwrap(), "--identity", offline.to_str().unwrap(), "--stage", stage.to_str().unwrap()]));
    assert!(!okk && out.contains("no pinned backup signer"), "{out}");
    assert!(!stage.join("MANIFEST").exists(), "nothing was opened");

    // The offline key opens it, and every file matches its manifest.
    let _ = std::fs::remove_dir_all(&stage);
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["stage", "--from", shipped[0].to_str().unwrap(), "--signer", &signer, "--identity", offline.to_str().unwrap(), "--stage", stage.to_str().unwrap()]));
    assert!(okk, "{out}");
    assert!(out.contains("every one matching its manifest"), "{out}");
    assert!(!stage.join("data").join(format!("chain-{CHAIN}.object-state")).exists(), "what the mirror carries is not in the backup");
    assert!(!stage.join("data").join(format!("chain-{CHAIN}.halted")).exists());
    // The restored trees are the trees, checkable against Zcash's roots.
    let read = |pool| zyn_custody::notes::NoteStore::decode(&std::fs::read(zynzapd::boot::note_tree_path(&stage.join("data"), CHAIN, pool)).unwrap()).unwrap();
    let (o, i) = (read(orchard::ValuePool::Orchard), read(orchard::ValuePool::Ironwood));
    let roots = |_: u64, p: orchard::ValuePool| Ok(if p == orchard::ValuePool::Orchard { orchard_tree.root_bytes().unwrap() } else { ironwood_tree.root_bytes().unwrap() });
    let c = zynzapd::standby::check_trees(&o, &i, roots).unwrap();
    assert_eq!(c.synced_to, 4_400_001);

    // Into a directory that was not promoted: refused.
    let plain = base.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["into", "--stage", stage.to_str().unwrap(), "--data-dir", plain.to_str().unwrap(), "--chain", &CHAIN.to_string()]));
    assert!(!okk && out.contains("promoted"), "{out}");
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["into", "--stage", stage.to_str().unwrap(), "--data-dir", plain.to_str().unwrap(), "--chain", "26460"]));
    assert!(!okk && out.contains("not for chain 26460"), "{out}");

    // Into a promoted data directory: the files come back, nothing the
    // promotion wrote is touched, and a second run refuses.
    let promoted = base.join("promoted");
    std::fs::create_dir_all(&promoted).unwrap();
    std::fs::write(promoted.join(format!("chain-{CHAIN}.promoted")), b"not_before 0\n").unwrap();
    std::fs::write(promoted.join(format!("chain-{CHAIN}.object-state")), b"the promotion's state").unwrap();
    // The promotion's own bridge cursor, from the base anchor: lower than the
    // backup's, so it is kept (the backup's ran past deposits the promoted
    // ledger never credited).
    std::fs::write(promoted.join(format!("chain-{CHAIN}.bridge")), b"4300000\n").unwrap();
    let extras = base.join("extras");
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["into", "--stage", stage.to_str().unwrap(), "--data-dir", promoted.to_str().unwrap(), "--chain", &CHAIN.to_string(), "--extras-root", extras.to_str().unwrap()]));
    assert!(okk, "{out}");
    for f in [format!("chain-{CHAIN}.deposit-accounts"), format!("chain-{CHAIN}.exits-inflight"), format!("chain-{CHAIN}.unattributed")] {
        assert_eq!(std::fs::read(promoted.join(&f)).unwrap(), std::fs::read(data.join(&f)).unwrap(), "{f}");
    }
    assert_eq!(std::fs::read_to_string(promoted.join(format!("chain-{CHAIN}.bridge"))).unwrap(), "4300000\n", "never past the promotion's cursor");
    assert!(zynzapd::boot::note_tree_path(&promoted, CHAIN, orchard::ValuePool::Orchard).exists());
    assert_eq!(std::fs::read(promoted.join(format!("chain-{CHAIN}.object-state"))).unwrap(), b"the promotion's state");
    assert!(!promoted.join("chain-26460.deposit-accounts").exists(), "another chain's file is not restored");
    let rel = reveals.strip_prefix("/").unwrap();
    assert_eq!(std::fs::read(extras.join(rel)).unwrap(), b"reveal: marker-reveals\n");
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["into", "--stage", stage.to_str().unwrap(), "--data-dir", promoted.to_str().unwrap(), "--chain", &CHAIN.to_string()]));
    assert!(!okk && out.contains("exists"), "{out}");

    // A staged file changed after opening: the manifest catches it.
    std::fs::write(stage.join("data").join(format!("chain-{CHAIN}.bridge")), b"cursor 0\n").unwrap();
    let again = base.join("promoted2");
    std::fs::create_dir_all(&again).unwrap();
    std::fs::write(again.join(format!("chain-{CHAIN}.promoted")), b"").unwrap();
    let (okk, out) = run(Command::new(script("zyn-restore")).args(["into", "--stage", stage.to_str().unwrap(), "--data-dir", again.to_str().unwrap(), "--chain", &CHAIN.to_string()]));
    assert!(!okk && out.contains("does not match its manifest"), "{out}");
}
