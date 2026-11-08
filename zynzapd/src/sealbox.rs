//! Sealing to a public key: what leaves a box for someone who is not on it.
//!
//! Two uses, one primitive:
//! - **off-box backups** (`zyn-seal`): a node's files that the DA mirror does
//!   not carry, sealed to an offline key whose secret half never touches a
//!   server;
//! - **the verifier key handover** (`zyn-verifier seal-keys`): the DA key (and
//!   the vault viewing key) sealed to an outside verifier's own public key, so
//!   the secret is never pasted into a chat, a mail or a terminal.
//!
//! The construction is the usual one: an ephemeral X25519 key, HKDF-SHA256
//! over the shared secret bound to both public keys, and ChaCha20-Poly1305 in
//! 64 KiB chunks (the STREAM construction: the nonce is the chunk counter and
//! a last-chunk flag), so a file of any size is sealed without holding it
//! whole, and a truncated, reordered or extended file does not open.
//!
//! ```text
//!   ZYNSEAL1 ‖ recipient (32) ‖ ephemeral (32) ‖ chunk size (u32 BE)
//!   ‖ chunk 0 ‖ chunk 1 ‖ … ‖ chunk n (each ≤ chunk size + 16, the last flagged)
//! ```
//!
//! A sealed file names its recipient's public key in the clear, so the
//! holder of several identities can tell which one opens it. Nothing else
//! about the contents is visible except their length, to within a chunk.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;
use std::io::{Read, Write};
use x25519_dalek::{PublicKey, StaticSecret};

pub const MAGIC: &[u8; 8] = b"ZYNSEAL1";
pub const HEADER_LEN: usize = 8 + 32 + 32 + 4;
pub const CHUNK: usize = 64 << 10;
const TAG: usize = 16;
/// The text form of a public key: `zynseal1:<64 hex>`.
pub const PUB_PREFIX: &str = "zynseal1:";

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// The secret half. 32 random bytes; on disk as 64 hex characters, mode 0600.
pub struct Identity(StaticSecret);

impl Identity {
    pub fn generate() -> Identity {
        Identity(StaticSecret::random_from_rng(rand::rngs::OsRng))
    }

    pub fn from_bytes(b: [u8; 32]) -> Identity {
        Identity(StaticSecret::from(b))
    }

    pub fn public(&self) -> [u8; 32] {
        PublicKey::from(&self.0).to_bytes()
    }

    pub fn public_text(&self) -> String {
        format!("{PUB_PREFIX}{}", hex(&self.public()))
    }

    /// Write a new identity file, mode 0600, refusing to overwrite one.
    pub fn write_new(path: &std::path::Path) -> Result<Identity, String> {
        let id = Identity::generate();
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        f.write_all(format!("{}\n", hex(&id.0.to_bytes())).as_bytes()).map_err(|e| e.to_string())?;
        Ok(id)
    }

    pub fn load(path: &std::path::Path) -> Result<Identity, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let b = unhex32(&text).ok_or_else(|| format!("{} is not 64 hex characters", path.display()))?;
        Ok(Identity::from_bytes(b))
    }
}

/// `zynseal1:<hex>` (or bare hex) to a public key.
pub fn parse_public(s: &str) -> Result<[u8; 32], String> {
    let s = s.trim();
    let h = s.strip_prefix(PUB_PREFIX).unwrap_or(s);
    unhex32(h).ok_or_else(|| format!("{s:?} is not a {PUB_PREFIX}<64 hex> public key"))
}

fn derive(shared: &[u8; 32], recipient: &[u8; 32], ephemeral: &[u8; 32]) -> ChaCha20Poly1305 {
    let mut info = Vec::with_capacity(72);
    info.extend_from_slice(MAGIC);
    info.extend_from_slice(recipient);
    info.extend_from_slice(ephemeral);
    let hk = Hkdf::<Sha256>::new(Some(b"zyn.seal.v1"), shared);
    let mut k = [0u8; 32];
    hk.expand(&info, &mut k).expect("32 bytes is a valid HKDF-SHA256 output length");
    ChaCha20Poly1305::new(Key::from_slice(&k))
}

fn nonce(counter: u64, last: bool) -> Nonce {
    let mut n = [0u8; 12];
    n[3..11].copy_from_slice(&counter.to_be_bytes());
    n[11] = last as u8;
    *Nonce::from_slice(&n)
}

/// Read until `buf` is full or the input ends; how many bytes were read.
fn fill<R: Read + ?Sized>(r: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Seal everything `input` yields to `recipient`, writing to `output`.
/// Returns the plaintext length.
pub fn seal_stream<R: Read + ?Sized, W: Write + ?Sized>(recipient: &[u8; 32], input: &mut R, output: &mut W) -> Result<u64, String> {
    let eph = StaticSecret::random_from_rng(rand::rngs::OsRng);
    let eph_pub = PublicKey::from(&eph).to_bytes();
    let shared = eph.diffie_hellman(&PublicKey::from(*recipient));
    if !shared.was_contributory() {
        return Err("that public key is not one anybody can open a file for".into());
    }
    let aead = derive(shared.as_bytes(), recipient, &eph_pub);
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(recipient);
    header.extend_from_slice(&eph_pub);
    header.extend_from_slice(&(CHUNK as u32).to_be_bytes());
    output.write_all(&header).map_err(|e| e.to_string())?;
    // One chunk of lookahead, so the last one is known to be last.
    let mut cur = vec![0u8; CHUNK];
    let mut next = vec![0u8; CHUNK];
    let mut n = fill(input, &mut cur).map_err(|e| e.to_string())?;
    let mut counter = 0u64;
    let mut total = 0u64;
    loop {
        let m = if n == CHUNK { fill(input, &mut next).map_err(|e| e.to_string())? } else { 0 };
        let last = m == 0;
        let ct = aead
            .encrypt(&nonce(counter, last), Payload { msg: &cur[..n], aad: &header })
            .map_err(|_| "sealing failed".to_string())?;
        output.write_all(&ct).map_err(|e| e.to_string())?;
        total += n as u64;
        if last {
            break;
        }
        std::mem::swap(&mut cur, &mut next);
        n = m;
        counter = counter.checked_add(1).ok_or("too many chunks")?;
    }
    output.flush().map_err(|e| e.to_string())?;
    Ok(total)
}

/// The recipient a sealed file names, without opening it.
pub fn recipient_of(header: &[u8]) -> Option<[u8; 32]> {
    if header.len() < HEADER_LEN || &header[..8] != MAGIC {
        return None;
    }
    header[8..40].try_into().ok()
}

/// Open a sealed stream with `identity`. Nothing is written to `output`
/// before the chunk it belongs to has authenticated, but a stream that fails
/// part way has written the chunks before the failure: callers that need
/// all-or-nothing write to a temporary file and rename it on success.
pub fn open_stream<R: Read + ?Sized, W: Write + ?Sized>(identity: &Identity, input: &mut R, output: &mut W) -> Result<u64, String> {
    let mut header = [0u8; HEADER_LEN];
    if fill(input, &mut header).map_err(|e| e.to_string())? != HEADER_LEN || &header[..8] != MAGIC {
        return Err("not a sealed file (no ZYNSEAL1 header)".into());
    }
    let recipient: [u8; 32] = header[8..40].try_into().expect("32 bytes");
    if recipient != identity.public() {
        return Err(format!("sealed to {PUB_PREFIX}{}, not to this identity", hex(&recipient)));
    }
    let eph: [u8; 32] = header[40..72].try_into().expect("32 bytes");
    let chunk = u32::from_be_bytes(header[72..76].try_into().expect("4 bytes")) as usize;
    if chunk == 0 || chunk > (16 << 20) {
        return Err("the chunk size in the header is not one this writes".into());
    }
    let shared = identity.0.diffie_hellman(&PublicKey::from(eph));
    if !shared.was_contributory() {
        return Err("the ephemeral key in the header is not a key".into());
    }
    let aead = derive(shared.as_bytes(), &recipient, &eph);
    let mut cur = vec![0u8; chunk + TAG];
    let mut next = vec![0u8; chunk + TAG];
    let mut n = fill(input, &mut cur).map_err(|e| e.to_string())?;
    let mut counter = 0u64;
    let mut total = 0u64;
    loop {
        if n < TAG {
            return Err("the sealed file is truncated".into());
        }
        let m = if n == chunk + TAG { fill(input, &mut next).map_err(|e| e.to_string())? } else { 0 };
        let last = m == 0;
        let pt = aead
            .decrypt(&nonce(counter, last), Payload { msg: &cur[..n], aad: &header })
            .map_err(|_| {
                if last {
                    "the sealed file does not open: wrong identity, altered, or truncated".to_string()
                } else {
                    "the sealed file does not open: altered or reordered".to_string()
                }
            })?;
        output.write_all(&pt).map_err(|e| e.to_string())?;
        total += pt.len() as u64;
        if last {
            break;
        }
        std::mem::swap(&mut cur, &mut next);
        n = m;
        counter = counter.checked_add(1).ok_or("too many chunks")?;
    }
    output.flush().map_err(|e| e.to_string())?;
    Ok(total)
}

pub fn seal(recipient: &[u8; 32], plain: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(plain.len() + HEADER_LEN + TAG * (plain.len() / CHUNK + 1));
    seal_stream(recipient, &mut &plain[..], &mut out)?;
    Ok(out)
}

pub fn open(identity: &Identity, sealed: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    open_stream(identity, &mut &sealed[..], &mut out)?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Who made a backup (review S-3)
// ---------------------------------------------------------------------------

/// What a backup signature signs: a domain, the file's name (so an old
/// backup cannot be renamed to pass for a newer one) and its SHA-256.
pub const BACKUP_SIG_DOMAIN: &[u8] = b"zyn.backup.sig.v1";
pub const SIG_PREFIX: &str = "zynsig1";

fn backup_message(name: &str, digest: &[u8; 32]) -> Vec<u8> {
    let mut m = BACKUP_SIG_DOMAIN.to_vec();
    m.extend_from_slice(&(name.len() as u32).to_be_bytes());
    m.extend_from_slice(name.as_bytes());
    m.extend_from_slice(digest);
    m
}

/// SHA-256 of a whole stream.
pub fn digest_stream<R: Read + ?Sized>(r: &mut R) -> Result<[u8; 32], String> {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = r.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

/// The signature line for a sealed backup called `name` with `digest`:
/// `zynsig1 <signer public key hex> <signature hex>`.
pub fn sign_backup(key: &ed25519_dalek::SigningKey, name: &str, digest: &[u8; 32]) -> String {
    use ed25519_dalek::Signer;
    let sig = key.sign(&backup_message(name, digest));
    format!("{SIG_PREFIX} {} {}\n", hex(&key.verifying_key().to_bytes()), hex(&sig.to_bytes()))
}

/// Check a signature line against the pinned signers. `Ok` names the signer.
pub fn verify_backup(line: &str, pinned: &[[u8; 32]], name: &str, digest: &[u8; 32]) -> Result<[u8; 32], String> {
    use ed25519_dalek::Verifier;
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.len() != 3 || f[0] != SIG_PREFIX {
        return Err("not a backup signature".into());
    }
    let unhex = |s: &str| -> Option<Vec<u8>> { (0..s.len() / 2).map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()).collect() };
    let signer: [u8; 32] = unhex(f[1]).and_then(|b| b.try_into().ok()).ok_or("the signer is not 32 bytes of hex")?;
    let sig: [u8; 64] = unhex(f[2]).and_then(|b| b.try_into().ok()).ok_or("the signature is not 64 bytes of hex")?;
    if !pinned.contains(&signer) {
        return Err(format!("signed by {}…, which is not a pinned backup signer", &f[1][..16.min(f[1].len())]));
    }
    let key = ed25519_dalek::VerifyingKey::from_bytes(&signer).map_err(|_| "the signer is not an Ed25519 key")?;
    key.verify(&backup_message(name, digest), &ed25519_dalek::Signature::from_bytes(&sig))
        .map_err(|_| format!("the signature does not verify for {name}: the file was replaced, altered or renamed"))?;
    Ok(signer)
}

#[cfg(test)]
mod backup_sig_tests {
    use super::*;

    #[test]
    fn a_backup_signature_binds_the_signer_the_name_and_the_bytes() {
        let k = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let pk = k.verifying_key().to_bytes();
        let d = digest_stream(&mut &b"sealed bytes"[..]).unwrap();
        let line = sign_backup(&k, "zyn-backup-26460-1.zsl", &d);
        assert_eq!(verify_backup(&line, &[pk], "zyn-backup-26460-1.zsl", &d), Ok(pk));
        // Another signer (a forger with the public seal key), another name
        // (an old backup renamed newer), other bytes: refused.
        let other = ed25519_dalek::SigningKey::from_bytes(&[5; 32]);
        assert!(verify_backup(&sign_backup(&other, "zyn-backup-26460-1.zsl", &d), &[pk], "zyn-backup-26460-1.zsl", &d).unwrap_err().contains("not a pinned"));
        assert!(verify_backup(&line, &[pk], "zyn-backup-26460-2.zsl", &d).is_err());
        assert!(verify_backup(&line, &[pk], "zyn-backup-26460-1.zsl", &[0; 32]).is_err());
        for junk in ["", "zynsig1", "zynsig1 zz zz", "zynsig2 00 00", &line.replace("zynsig1", "x")] {
            assert!(verify_backup(junk, &[pk], "n", &d).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_file_opens_for_its_recipient_only_at_every_size() {
        let id = Identity::generate();
        let other = Identity::generate();
        for len in [0usize, 1, 15, 16, 17, CHUNK - 1, CHUNK, CHUNK + 1, 2 * CHUNK, 3 * CHUNK + 7] {
            let plain: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let sealed = seal(&id.public(), &plain).unwrap();
            assert_eq!(recipient_of(&sealed), Some(id.public()));
            assert_eq!(open(&id, &sealed).unwrap(), plain, "len {len}");
            assert!(open(&other, &sealed).unwrap_err().contains("not to this identity"));
            // Two seals of the same bytes differ (a fresh ephemeral key each time).
            assert_ne!(seal(&id.public(), &plain).unwrap(), sealed);
        }
    }

    /// Truncation, extension, a flipped bit anywhere, a reordered chunk, a
    /// swapped recipient: none opens, and none panics.
    #[test]
    fn an_altered_sealed_file_does_not_open() {
        let id = Identity::generate();
        let plain: Vec<u8> = (0..(2 * CHUNK + 100)).map(|i| i as u8).collect();
        let sealed = seal(&id.public(), &plain).unwrap();
        let step = (CHUNK + TAG) as usize;
        // Cut at a chunk boundary: the remaining last chunk is not flagged last.
        for cut in [HEADER_LEN, HEADER_LEN + 3, HEADER_LEN + step, HEADER_LEN + 2 * step, sealed.len() - 1] {
            assert!(open(&id, &sealed[..cut]).is_err(), "cut at {cut}");
        }
        let mut longer = sealed.clone();
        longer.extend_from_slice(&[0u8; 40]);
        assert!(open(&id, &longer).is_err());
        for at in [0, 9, 41, 73, HEADER_LEN, HEADER_LEN + step + 5, sealed.len() - 1] {
            let mut b = sealed.clone();
            b[at] ^= 1;
            assert!(open(&id, &b).is_err(), "bit at {at}");
        }
        let mut swapped = sealed[..HEADER_LEN].to_vec();
        swapped.extend_from_slice(&sealed[HEADER_LEN + step..HEADER_LEN + 2 * step]);
        swapped.extend_from_slice(&sealed[HEADER_LEN..HEADER_LEN + step]);
        swapped.extend_from_slice(&sealed[HEADER_LEN + 2 * step..]);
        assert!(open(&id, &swapped).is_err());
        for junk in [&b""[..], b"ZYNSEAL1", &[0u8; HEADER_LEN][..], &[0xFF; 200][..]] {
            assert!(open(&id, junk).is_err());
        }
        // A zero ephemeral key (low order) is refused, not opened.
        let mut zero = sealed.clone();
        zero[40..72].fill(0);
        assert!(open(&id, &zero).is_err());
        // Sealing to a key nobody can derive a secret for is refused.
        assert!(seal(&[0u8; 32], b"x").is_err());
    }

    #[test]
    fn keys_round_trip_through_files_and_text() {
        let dir = std::env::temp_dir().join(format!("zyn-sealbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("offline.key");
        let id = Identity::write_new(&p).unwrap();
        assert!(Identity::write_new(&p).is_err(), "never overwrites a key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let back = Identity::load(&p).unwrap();
        assert_eq!(back.public(), id.public());
        assert_eq!(parse_public(&id.public_text()).unwrap(), id.public());
        assert_eq!(parse_public(&hex(&id.public())).unwrap(), id.public());
        for bad in ["", "zynseal1:", "zynseal1:zz", "abc", &format!("zynseal1:{}0", hex(&id.public()))] {
            assert!(parse_public(bad).is_err(), "{bad:?}");
        }
        std::fs::write(dir.join("bad.key"), "not a key").unwrap();
        assert!(Identity::load(&dir.join("bad.key")).is_err());
    }
}
