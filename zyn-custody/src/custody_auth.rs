//! Who may ask a custodian to sign.
//!
//! A custodian answers anyone who reaches its socket, and what it answers
//! with is a signature share. On the coordinator's host every custodian sits
//! on a loopback port at the end of a tunnel, so before this, any process on
//! that host — any user, any service — could drive a quorum. So every request
//! is now signed by a **coordinator key** the custodian was told to trust, and
//! anything else is refused before it is decoded.
//!
//! # Why a signature and not a shared secret
//!
//! A MAC key would have to sit on every custodian host. Whoever took one
//! custodian host would then hold its share *and* the key that makes the other
//! custodians answer — a quorum from one break-in. A custodian holds only the
//! coordinator's public key, so breaking into it yields nothing to sign with.
//!
//! # Replay
//!
//! Each request carries the coordinator's clock and 16 random bytes. A
//! custodian refuses a request more than [`AUTH_WINDOW_SECS`] from its own
//! clock and remembers every nonce it accepted for that long, so a request
//! captured off a tunnel cannot be played back to it. (Played back to it, a
//! round one would only re-open a request id that is already open, and a
//! round two would find its request consumed; this makes the refusal explicit
//! rather than incidental.)
//!
//! # The frame
//!
//! ```text
//! OP_SIGNED ‖ version ‖ unix_secs u64 ‖ nonce[16] ‖ key[32] ‖ sig[64] ‖ request
//! sig = Ed25519(DOMAIN ‖ version ‖ unix_secs ‖ nonce ‖ key ‖ len(request) u32 ‖ request)
//! ```
//!
//! `request` is the unsigned frame the custody protocol always had, so the
//! ops themselves did not change. A custodian older than this sees
//! [`OP_SIGNED`] as an unknown op; a coordinator older than this sends a bare
//! op and is told [`UNSIGNED_REFUSED`]. Either way the error names the fix.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

/// The op byte of a signed request. Outside the range of the bare ops (1-8)
/// so an old custodian refuses it as unknown rather than misreading it.
pub const OP_SIGNED: u8 = 0x80;
pub const AUTH_VERSION: u8 = 1;
/// How far a request's time may be from the custodian's clock, either way.
/// Generous on purpose: the Air sleeps and WSL's clock drifts after the
/// Windows host does.
pub const AUTH_WINDOW_SECS: u64 = 300;
const DOMAIN: &[u8] = b"zyn.custody.request.v1";
/// Nonces remembered at once. Only signed requests are remembered, so only a
/// trusted coordinator could fill this.
const MAX_SEEN: usize = 65_536;
const HEADER: usize = 1 + 1 + 8 + 16 + 32 + 64;

/// The coordinator's key file: 64 hex characters, the Ed25519 seed.
pub const ENV_CLIENT_KEY: &str = "ZYN_CUSTODY_CLIENT_KEY";
/// The coordinator public keys a custodian answers: hex, comma-separated.
pub const ENV_COORDINATORS: &str = "ZYN_CUSTODY_COORDINATORS";

pub const UNSIGNED_REFUSED: &str = "unsigned request refused: this custodian answers only requests \
signed by a coordinator key in ZYN_CUSTODY_COORDINATORS — update the coordinator to this release \
and set ZYN_CUSTODY_CLIENT_KEY on it";

/// What a coordinator signs its requests with.
pub struct ClientKey {
    key: SigningKey,
}

/// Shows the public half only: a key in a log line is a key given away.
impl std::fmt::Debug for ClientKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ClientKey({})", self.public_hex())
    }
}

impl ClientKey {
    pub fn from_seed(seed: [u8; 32]) -> ClientKey {
        ClientKey { key: SigningKey::from_bytes(&seed) }
    }

    pub fn generate<R: rand_core::RngCore + rand_core::CryptoRng>(rng: &mut R) -> ClientKey {
        let mut seed = [0u8; 32];
        rng.fill_bytes(&mut seed);
        ClientKey::from_seed(seed)
    }

    pub fn public(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn public_hex(&self) -> String {
        hex(&self.public())
    }

    /// Write a new key file, readable by its owner alone. Never over an
    /// existing one: replacing a coordinator key silently would leave every
    /// custodian refusing the node.
    pub fn save_new(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(path)?;
        f.write_all(format!("{}\n", hex(self.key.as_bytes())).as_bytes())?;
        f.sync_all()
    }

    /// Read a key file. Refuses one other users could read: whoever reads it
    /// can drive the custodians.
    pub fn load(path: &Path) -> Result<ClientKey, String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)
                .map_err(|e| format!("{}: {}", path.display(), e))?
                .permissions()
                .mode()
                & 0o777;
            if mode & 0o077 != 0 {
                return Err(format!(
                    "{} is readable by group or others (mode {:o}) — run chmod 600 on it",
                    path.display(),
                    mode
                ));
            }
        }
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let seed = unhex32(text.trim())
            .ok_or_else(|| format!("{} does not hold 64 hex characters", path.display()))?;
        Ok(ClientKey::from_seed(seed))
    }

    /// Wrap an unsigned custody frame as a signed request.
    pub fn seal(&self, request: &[u8], now: u64) -> Vec<u8> {
        let mut nonce = [0u8; 16];
        rand_core::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);
        self.seal_with(request, now, nonce)
    }

    pub(crate) fn seal_with(&self, request: &[u8], now: u64, nonce: [u8; 16]) -> Vec<u8> {
        let key = self.public();
        let sig = self.key.sign(&signed_message(AUTH_VERSION, now, &nonce, &key, request));
        let mut out = Vec::with_capacity(HEADER + request.len());
        out.push(OP_SIGNED);
        out.push(AUTH_VERSION);
        out.extend_from_slice(&now.to_be_bytes());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&key);
        out.extend_from_slice(&sig.to_bytes());
        out.extend_from_slice(request);
        out
    }
}

fn signed_message(version: u8, unix: u64, nonce: &[u8; 16], key: &[u8; 32], request: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(DOMAIN.len() + 1 + 8 + 16 + 32 + 4 + request.len());
    m.extend_from_slice(DOMAIN);
    m.push(version);
    m.extend_from_slice(&unix.to_be_bytes());
    m.extend_from_slice(nonce);
    m.extend_from_slice(key);
    m.extend_from_slice(&(request.len() as u32).to_be_bytes());
    m.extend_from_slice(request);
    m
}

/// This process's coordinator key, from [`ENV_CLIENT_KEY`], read once.
///
/// `Ok(None)` when the variable is unset: requests go out unsigned, and a
/// custodian of this release refuses them with [`UNSIGNED_REFUSED`] — said
/// once here too, so the node's log names the cause before the first refusal.
pub fn client_from_env() -> Result<Option<Arc<ClientKey>>, String> {
    static KEY: OnceLock<Result<Option<Arc<ClientKey>>, String>> = OnceLock::new();
    KEY.get_or_init(|| match std::env::var(ENV_CLIENT_KEY) {
        Ok(p) if !p.trim().is_empty() => {
            let k = ClientKey::load(Path::new(p.trim())).map(|k| Some(Arc::new(k)));
            match &k {
                Ok(Some(k)) => eprintln!("zyn-custody: custody requests signed as coordinator {}", k.public_hex()),
                Err(e) => eprintln!("zyn-custody: {}: {} — every custody request will fail", ENV_CLIENT_KEY, e),
                _ => {}
            }
            k
        }
        _ => {
            eprintln!(
                "zyn-custody: {} is not set — custodians of this release refuse unsigned requests",
                ENV_CLIENT_KEY
            );
            Ok(None)
        }
    })
    .clone()
}

/// A custodian's door: the coordinator keys it answers, and the nonces it
/// has already accepted.
pub struct Gate {
    trusted: Vec<VerifyingKey>,
    seen: BTreeMap<[u8; 16], u64>,
}

impl Gate {
    pub fn new(keys: &[[u8; 32]]) -> Result<Gate, String> {
        if keys.is_empty() {
            return Err("no coordinator key: a custodian that trusts nobody can sign nothing".into());
        }
        let trusted = keys
            .iter()
            .map(|k| VerifyingKey::from_bytes(k).map_err(|_| format!("{} is not an Ed25519 public key", hex(k))))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Gate { trusted, seen: BTreeMap::new() })
    }

    /// `hex,hex,…` as [`ENV_COORDINATORS`] holds it.
    pub fn parse(list: &str) -> Result<Gate, String> {
        let keys = list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| unhex32(s).ok_or_else(|| format!("{} is not 64 hex characters", s)))
            .collect::<Result<Vec<_>, _>>()?;
        Gate::new(&keys)
    }

    pub fn from_env() -> Result<Gate, String> {
        let list = std::env::var(ENV_COORDINATORS).unwrap_or_default();
        if list.trim().is_empty() {
            return Err(format!(
                "set {} to the coordinator public key(s) this custodian answers (hex, comma-separated; \
                 `zyn-custodian keygen <file>` on the coordinator writes a key and prints its public half)",
                ENV_COORDINATORS
            ));
        }
        Gate::parse(&list)
    }

    pub fn trusted(&self) -> Vec<String> {
        self.trusted.iter().map(|k| hex(&k.to_bytes())).collect()
    }

    /// Check a signed request and return the bare frame inside it.
    pub fn open<'a>(&mut self, frame: &'a [u8], now: u64) -> Result<&'a [u8], String> {
        match frame.first() {
            None => return Err("empty".into()),
            Some(&OP_SIGNED) => {}
            Some(_) => return Err(UNSIGNED_REFUSED.into()),
        }
        if frame.len() < HEADER {
            return Err("signed request is truncated".into());
        }
        let version = frame[1];
        if version != AUTH_VERSION {
            return Err(format!(
                "signed request version {}, this custodian speaks {} — run the same release on both sides",
                version, AUTH_VERSION
            ));
        }
        let unix = u64::from_be_bytes(frame[2..10].try_into().expect("8 bytes"));
        let nonce: [u8; 16] = frame[10..26].try_into().expect("16 bytes");
        let key: [u8; 32] = frame[26..58].try_into().expect("32 bytes");
        let sig = Signature::from_bytes(&frame[58..122].try_into().expect("64 bytes"));
        let request = &frame[HEADER..];

        let Some(vk) = self.trusted.iter().find(|k| k.to_bytes() == key) else {
            return Err(format!(
                "signed by coordinator key {}… which this custodian does not trust — add it to {}",
                &hex(&key)[..16],
                ENV_COORDINATORS
            ));
        };
        vk.verify_strict(&signed_message(version, unix, &nonce, &key, request), &sig)
            .map_err(|_| "bad signature on request".to_string())?;

        // A nonce older than the window can no longer be accepted anyway.
        self.seen.retain(|_, t| t.saturating_add(AUTH_WINDOW_SECS) >= now);
        let skew = unix.abs_diff(now);
        if skew > AUTH_WINDOW_SECS {
            return Err(format!(
                "request time is {} s from this custodian's clock (limit {} s) — check the clock on both hosts",
                skew, AUTH_WINDOW_SECS
            ));
        }
        if self.seen.contains_key(&nonce) {
            return Err("replayed request refused".into());
        }
        if self.seen.len() >= MAX_SEEN {
            return Err("too many requests in the last five minutes".into());
        }
        self.seen.insert(nonce, unix);
        Ok(request)
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u8) -> ClientKey {
        ClientKey::from_seed([n; 32])
    }

    #[test]
    fn a_signed_request_opens_to_the_frame_inside() {
        let k = key(1);
        let mut gate = Gate::new(&[k.public()]).unwrap();
        let sealed = k.seal(b"\x01round one", 1_000);
        assert_eq!(gate.open(&sealed, 1_000).unwrap(), b"\x01round one");
    }

    #[test]
    fn custodian_refuses_an_unsigned_frame() {
        let mut gate = Gate::new(&[key(1).public()]).unwrap();
        let err = gate.open(b"\x01round one", 1_000).unwrap_err();
        assert_eq!(err, UNSIGNED_REFUSED);
    }

    #[test]
    fn custodian_refuses_a_frame_signed_by_another_key() {
        let mut gate = Gate::new(&[key(1).public()]).unwrap();
        let err = gate.open(&key(2).seal(b"\x01", 1_000), 1_000).unwrap_err();
        assert!(err.contains("does not trust"), "{}", err);
    }

    /// The key field is not the trust: a frame naming the trusted key but
    /// signed by another fails on the signature.
    #[test]
    fn custodian_refuses_a_forged_signature_under_a_trusted_key() {
        let trusted = key(1);
        let mut gate = Gate::new(&[trusted.public()]).unwrap();
        let mut forged = key(2).seal(b"\x01", 1_000);
        forged[26..58].copy_from_slice(&trusted.public());
        assert_eq!(gate.open(&forged, 1_000).unwrap_err(), "bad signature on request");
        // And a signed frame whose request was altered after signing.
        let mut altered = trusted.seal(b"\x01pay alice", 1_000);
        let last = altered.len() - 1;
        altered[last] ^= 1;
        assert_eq!(gate.open(&altered, 1_000).unwrap_err(), "bad signature on request");
    }

    #[test]
    fn custodian_refuses_a_stale_frame() {
        let k = key(1);
        let mut gate = Gate::new(&[k.public()]).unwrap();
        let err = gate.open(&k.seal(b"\x01", 1_000), 1_000 + AUTH_WINDOW_SECS + 1).unwrap_err();
        assert!(err.contains("clock"), "{}", err);
        let err = gate.open(&k.seal(b"\x01", 1_000 + AUTH_WINDOW_SECS + 1), 1_000).unwrap_err();
        assert!(err.contains("clock"), "{}", err);
        assert!(gate.open(&k.seal(b"\x01", 1_000), 1_000 + AUTH_WINDOW_SECS).is_ok());
    }

    #[test]
    fn custodian_refuses_a_replayed_frame() {
        let k = key(1);
        let mut gate = Gate::new(&[k.public()]).unwrap();
        let sealed = k.seal_with(b"\x01", 1_000, [7; 16]);
        gate.open(&sealed, 1_000).unwrap();
        assert_eq!(gate.open(&sealed, 1_001).unwrap_err(), "replayed request refused");
        // Past the window it is refused as stale, not remembered forever.
        let err = gate.open(&sealed, 1_000 + AUTH_WINDOW_SECS + 1).unwrap_err();
        assert!(err.contains("clock"), "{}", err);
        assert!(gate.seen.is_empty(), "expired nonces are forgotten");
    }

    #[test]
    fn a_custodian_needs_at_least_one_coordinator() {
        assert!(Gate::new(&[]).is_err());
        assert!(Gate::parse(" , ").is_err());
        assert!(Gate::parse("abcd").is_err());
        let g = Gate::parse(&format!("{},{}", key(1).public_hex(), key(2).public_hex())).unwrap();
        assert_eq!(g.trusted().len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_key_file_is_written_private_and_read_back() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("zyn-custody-client-{}.key", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let k = key(9);
        k.save_new(&path).unwrap();
        assert!(k.save_new(&path).is_err(), "never over an existing key");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(ClientKey::load(&path).unwrap().public(), k.public());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(ClientKey::load(&path).unwrap_err().contains("chmod 600"));
        let _ = std::fs::remove_file(&path);
    }
}
