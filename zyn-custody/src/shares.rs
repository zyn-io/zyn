//! Shares on disk, for a signer that is a process rather than a person.
//!
//! One file per share plus the public package, for any ciphersuite. A share
//! file is the whole authority of one participant, so it belongs on that
//! participant's machine and nowhere else — a directory holding *all* of them
//! is a devnet holding one key in several pieces, and `zynzapd` says so when
//! it loads one.

use std::path::Path;

use frost_core::Ciphersuite;

use crate::ceremony::{IdentifierFor, ThresholdKeys};

pub fn save<C: Ciphersuite>(
    dir: &Path,
    keys: &[(IdentifierFor<C>, ThresholdKeys<C>)],
) -> std::io::Result<()> {
    private_dir(dir)?;
    for (id, k) in keys {
        let name = format!("share-{}.bin", hex(&id.serialize()));
        // Never over an existing share: a ceremony re-run into the same
        // directory would otherwise replace a funded vault's share with a
        // stranger's, and the old one is gone.
        write_new_private(&dir.join(name), &k.key_package.serialize().map_err(bad)?)?;
    }
    if let Some((_, k)) = keys.first() {
        // `public.bin` carries the group key, and for a vault made by
        // `zyn-dkg join` the group key is the whole viewing key (CU-5): it
        // stays as private as the share beside it.
        write_private(&dir.join("public.bin"), &k.public_package.serialize().map_err(bad)?)?;
    }
    Ok(())
}

/// Create `dir` (and parents) and make it owner-only.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Write a file only its owner can read, replacing any earlier contents.
/// For key material next to a share: `public.bin`, `viewing.hex`.
/// [`write_private`], atomically: written whole beside `path`, fsynced, then
/// renamed over it and the directory fsynced. A crash leaves the old file or
/// the new one, never a truncated one that a strict reader refuses.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    write_private(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(path)?;
    // `mode` applies only when the file is created; an older file keeps
    // whatever it had, so set it outright.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(bytes)?;
    f.sync_all()
}

fn write_new_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            std::io::Error::new(
                e.kind(),
                format!("{} already exists — refusing to overwrite a share", path.display()),
            )
        } else {
            e
        }
    })?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// Refuse a share another user on this machine could read. A share file is
/// the whole authority of one custodian; two readable ones on two hosts are
/// the vault, taken offline, with no signing request anyone could notice.
pub(crate) fn check_private(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "{} is readable by group or others (mode {:o}) — run chmod 600 on it; a share must be readable by its custodian alone",
                    path.display(),
                    mode
                ),
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Load only the public package — everything a coordinator needs and no
/// secret share. A sequencer that signs through custodians holds this and no
/// `share-*.bin`, so a compromise of the sequencer box yields no key material.
pub fn load_public<C: Ciphersuite>(
    dir: &Path,
) -> std::io::Result<frost_core::keys::PublicKeyPackage<C>> {
    frost_core::keys::PublicKeyPackage::<C>::deserialize(&std::fs::read(dir.join("public.bin"))?)
        .map_err(bad)
}

pub fn load<C: Ciphersuite>(
    dir: &Path,
) -> std::io::Result<Vec<(IdentifierFor<C>, ThresholdKeys<C>)>> {
    let public = frost_core::keys::PublicKeyPackage::<C>::deserialize(&std::fs::read(
        dir.join("public.bin"),
    )?)
    .map_err(bad)?;
    let mut names: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if !name.to_string_lossy().starts_with("share-") {
            continue;
        }
        check_private(&dir.join(&name))?;
        let kp = frost_core::keys::KeyPackage::<C>::deserialize(&std::fs::read(dir.join(&name))?)
            .map_err(bad)?;
        out.push((
            *kp.identifier(),
            ThresholdKeys {
                key_package: kp,
                public_package: public.clone(),
            },
        ));
    }
    Ok(out)
}

fn bad<E: std::fmt::Debug>(e: E) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{:?}", e))
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ceremony::{Ceremony, Zcash};

    fn fresh_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("zyn-shares-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn keys() -> Vec<(IdentifierFor<Zcash>, ThresholdKeys<Zcash>)> {
        Ceremony::new(2, 3)
            .unwrap()
            .run(&mut rand::rngs::OsRng)
            .unwrap()
            .into_iter()
            .collect()
    }

    #[cfg(unix)]
    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    /// Whatever the umask, a saved share and its directory are the owner's
    /// alone, and so is the public package that carries the group key.
    #[cfg(unix)]
    #[test]
    fn saved_shares_are_mode_600_in_a_700_dir() {
        let dir = fresh_dir("modes");
        save::<Zcash>(&dir, &keys()).unwrap();
        assert_eq!(mode(&dir), 0o700);
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            assert_eq!(mode(&p), 0o600, "{}", p.display());
        }
        assert_eq!(load::<Zcash>(&dir).unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_world_readable_share_is_refused_at_load() {
        use std::os::unix::fs::PermissionsExt;
        let dir = fresh_dir("readable");
        let k = keys();
        save::<Zcash>(&dir, &k[..1]).unwrap();
        let share = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.file_name().unwrap().to_string_lossy().starts_with("share-"))
            .unwrap();
        std::fs::set_permissions(&share, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = load::<Zcash>(&dir).err().expect("a 0644 share must not load");
        assert!(err.to_string().contains("chmod 600"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_again_never_overwrites_a_share() {
        let dir = fresh_dir("again");
        save::<Zcash>(&dir, &keys()).unwrap();
        let before = load::<Zcash>(&dir).unwrap();
        let err = save::<Zcash>(&dir, &keys()).unwrap_err();
        assert!(err.to_string().contains("refusing to overwrite"), "{}", err);
        let after = load::<Zcash>(&dir).unwrap();
        assert_eq!(
            before[0].1.key_package.serialize().unwrap(),
            after[0].1.key_package.serialize().unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
