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
//! A restart empties that memory, so a custodian also refuses anything signed
//! at or before the later of its start and the newest request it ever
//! accepted (a high-water mark kept on disk): a frame captured before a
//! restart is never accepted after it, even if the clock stepped back.
//!
//! # Bound to one chain, one vault, one custodian
//!
//! Every request names the Zyn chain, the vault it is for (the vault id is a
//! hash of the group key) and the custodian it is addressed to (that share's
//! FROST identifier, learnt per connection with [`OP_WHO`]). A custodian
//! refuses a chain it does not serve, a vault whose share it does not hold
//! and a frame addressed to another custodian, so a frame signed for one
//! custodian cannot open a round, or claim a request id, at another.
//!
//! # The frame
//!
//! ```text
//! OP_SIGNED ‖ version ‖ unix_secs u64 ‖ nonce[16] ‖ chain u32 ‖ vault[32] ‖ audience[32] ‖ key[32] ‖ sig[64] ‖ request
//! sig = Ed25519(DOMAIN ‖ version ‖ unix_secs ‖ nonce ‖ chain ‖ vault ‖ audience ‖ key ‖ len(request) u32 ‖ request)
//! ```
//!
//! Every connection starts with a signed **hello** ([`hello_request`]) and
//! only then carries requests: see `custody_net::serve_with` for why.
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
/// 3: the envelope names the chain, the vault and the custodian it is
/// addressed to, and a connection opens with "who are you" and a hello.
pub const AUTH_VERSION: u8 = 3;
/// The one unsigned frame a custodian answers: `OP_WHO ‖ vault[32]`, replied
/// to with that share's identifier (public) so the coordinator can address
/// its hello and requests to this custodian and no other.
pub const OP_WHO: u8 = 0x41;
/// The inner op of a hello: the first frame on every connection.
pub const OP_HELLO: u8 = 0x40;
/// What a hello asks for. One purpose today: the signing rounds.
pub const PURPOSE_SIGN: u8 = 1;
/// How far a request's time may be from the custodian's clock, either way.
/// Generous on purpose: the Air sleeps and WSL's clock drifts after the
/// Windows host does.
pub const AUTH_WINDOW_SECS: u64 = 300;
const DOMAIN: &[u8] = b"zyn.custody.request.v3";
/// Nonces remembered at once. Only signed requests are remembered, so only a
/// trusted coordinator could fill this.
const MAX_SEEN: usize = 65_536;
const HEADER: usize = 1 + 1 + 8 + 16 + 4 + 32 + 32 + 32 + 64;

/// The coordinator's key file: 64 hex characters, the Ed25519 seed.
pub const ENV_CLIENT_KEY: &str = "ZYN_CUSTODY_CLIENT_KEY";
/// The coordinator public keys a custodian answers: hex, comma-separated.
pub const ENV_COORDINATORS: &str = "ZYN_CUSTODY_COORDINATORS";
/// The Zyn chain id, on both sides: what a coordinator's requests are for,
/// and what a custodian serves (26460 mainnet, 212 testnet).
pub const ENV_CHAIN: &str = "ZYN_CUSTODY_CHAIN";

/// What a request is for: the chain, the vault by its id, and the custodian
/// it is addressed to by its share's identifier.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Binding {
    pub chain: u32,
    pub vault: [u8; 32],
    pub audience: [u8; 32],
}

/// A share identifier as the 32 bytes a [`Binding`] carries.
pub fn audience_of<C: frost_core::Ciphersuite>(id: &frost_core::Identifier<C>) -> [u8; 32] {
    let bytes = id.serialize();
    let bytes: &[u8] = bytes.as_ref();
    let mut out = [0u8; 32];
    let n = bytes.len().min(32);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

/// A vault's id: a hash of its group verifying key. Public, and the same on
/// the coordinator (which holds `public.bin`) and on every custodian.
pub fn vault_id<C: frost_core::Ciphersuite>(public: &frost_core::keys::PublicKeyPackage<C>) -> [u8; 32] {
    let key = public.verifying_key().serialize().unwrap_or_default();
    let h = <sha2::Sha256 as sha2::Digest>::new();
    let h = sha2::Digest::chain_update(h, b"zyn.custody.vault.v1");
    let h = sha2::Digest::chain_update(h, &key);
    sha2::Digest::finalize(h).into()
}

/// `ZYN_CUSTODY_CHAIN`, read once.
pub fn chain_from_env() -> Result<u32, String> {
    static CHAIN: OnceLock<Result<u32, String>> = OnceLock::new();
    CHAIN
        .get_or_init(|| {
            let v = std::env::var(ENV_CHAIN).unwrap_or_default();
            v.trim().parse::<u32>().map_err(|_| {
                format!("set {} to the Zyn chain id custody requests are for (26460 mainnet, 212 testnet)", ENV_CHAIN)
            })
        })
        .clone()
}

/// The bare request a connection opens with.
pub fn hello_request() -> Vec<u8> {
    vec![OP_HELLO, PURPOSE_SIGN]
}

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

    /// Wrap an unsigned custody frame as a signed request for `binding`.
    pub fn seal(&self, request: &[u8], now: u64, binding: Binding) -> Vec<u8> {
        let mut nonce = [0u8; 16];
        rand_core::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut nonce);
        self.seal_with(request, now, nonce, binding)
    }

    pub(crate) fn seal_with(&self, request: &[u8], now: u64, nonce: [u8; 16], binding: Binding) -> Vec<u8> {
        let key = self.public();
        let sig = self.key.sign(&signed_message(AUTH_VERSION, now, &nonce, binding, &key, request));
        let mut out = Vec::with_capacity(HEADER + request.len());
        out.push(OP_SIGNED);
        out.push(AUTH_VERSION);
        out.extend_from_slice(&now.to_be_bytes());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&binding.chain.to_be_bytes());
        out.extend_from_slice(&binding.vault);
        out.extend_from_slice(&binding.audience);
        out.extend_from_slice(&key);
        out.extend_from_slice(&sig.to_bytes());
        out.extend_from_slice(request);
        out
    }
}

fn signed_message(
    version: u8,
    unix: u64,
    nonce: &[u8; 16],
    binding: Binding,
    key: &[u8; 32],
    request: &[u8],
) -> Vec<u8> {
    let mut m = Vec::with_capacity(DOMAIN.len() + 1 + 8 + 16 + 4 + 32 + 32 + 32 + 4 + request.len());
    m.extend_from_slice(DOMAIN);
    m.push(version);
    m.extend_from_slice(&unix.to_be_bytes());
    m.extend_from_slice(nonce);
    m.extend_from_slice(&binding.chain.to_be_bytes());
    m.extend_from_slice(&binding.vault);
    m.extend_from_slice(&binding.audience);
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
    chain: u32,
    /// Nothing signed at or before this is accepted: the later of when this
    /// process started and the newest request any earlier process accepted
    /// (the mark). Anything up to it may have been accepted by a process
    /// whose memory of nonces is gone.
    floor: u64,
    /// Where the newest accepted time is kept across restarts, if anywhere.
    mark: Option<std::path::PathBuf>,
    newest: u64,
    seen: BTreeMap<[u8; 16], u64>,
}

/// A request that passed the gate: what it is for, and the bare frame.
#[derive(Debug, PartialEq, Eq)]
pub struct Opened<'a> {
    pub binding: Binding,
    pub request: &'a [u8],
}

impl Opened<'_> {
    pub fn is_hello(&self) -> bool {
        self.request == [OP_HELLO, PURPOSE_SIGN]
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Gate {
    /// A gate for `chain`, started now.
    pub fn new(keys: &[[u8; 32]], chain: u32) -> Result<Gate, String> {
        Gate::new_at(keys, chain, unix_now())
    }

    pub fn new_at(keys: &[[u8; 32]], chain: u32, started: u64) -> Result<Gate, String> {
        if keys.is_empty() {
            return Err("no coordinator key: a custodian that trusts nobody can sign nothing".into());
        }
        let trusted = keys
            .iter()
            .map(|k| VerifyingKey::from_bytes(k).map_err(|_| format!("{} is not an Ed25519 public key", hex(k))))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Gate { trusted, chain, floor: started, mark: None, newest: 0, seen: BTreeMap::new() })
    }

    /// Keep the newest accepted request time in `path` (0600), and refuse
    /// anything at or before the time already there. Without it a restart
    /// with the clock stepped back (WSL after the host sleeps) would reopen
    /// the window for frames the last process accepted.
    pub fn with_mark(mut self, path: &Path) -> Result<Gate, String> {
        match std::fs::read_to_string(path) {
            Ok(t) => {
                let m: u64 = t
                    .trim()
                    .parse()
                    .map_err(|_| format!("{} does not hold a time — refusing to guess the replay mark", path.display()))?;
                self.floor = self.floor.max(m);
                self.newest = m;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {}", path.display(), e)),
        }
        self.mark = Some(path.to_path_buf());
        Ok(self)
    }

    fn record(&mut self, unix: u64) -> Result<(), String> {
        if unix <= self.newest {
            return Ok(());
        }
        if let Some(path) = &self.mark {
            let tmp = path.with_extension("tmp");
            crate::shares::write_private(&tmp, unix.to_string().as_bytes())
                .and_then(|_| std::fs::rename(&tmp, path))
                .map_err(|e| format!("cannot record the replay mark {}: {} — refusing the request", path.display(), e))?;
        }
        self.newest = unix;
        Ok(())
    }

    pub fn chain(&self) -> u32 {
        self.chain
    }

    /// `hex,hex,…` as [`ENV_COORDINATORS`] holds it.
    pub fn parse(list: &str, chain: u32) -> Result<Gate, String> {
        let keys = list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| unhex32(s).ok_or_else(|| format!("{} is not 64 hex characters", s)))
            .collect::<Result<Vec<_>, _>>()?;
        Gate::new(&keys, chain)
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
        let chain = std::env::var(ENV_CHAIN)
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .ok_or_else(|| format!("set {} to the Zyn chain id this custodian serves (26460 mainnet, 212 testnet)", ENV_CHAIN))?;
        Gate::parse(&list, chain)
    }

    pub fn trusted(&self) -> Vec<String> {
        self.trusted.iter().map(|k| hex(&k.to_bytes())).collect()
    }

    /// Check a signed request and return what it is for and the bare frame
    /// inside it. The vault is checked by the caller, which knows its shares.
    pub fn open<'a>(&mut self, frame: &'a [u8], now: u64) -> Result<Opened<'a>, String> {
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
        let chain = u32::from_be_bytes(frame[26..30].try_into().expect("4 bytes"));
        let vault: [u8; 32] = frame[30..62].try_into().expect("32 bytes");
        let audience: [u8; 32] = frame[62..94].try_into().expect("32 bytes");
        let key: [u8; 32] = frame[94..126].try_into().expect("32 bytes");
        let sig = Signature::from_bytes(&frame[126..190].try_into().expect("64 bytes"));
        let request = &frame[HEADER..];
        let binding = Binding { chain, vault, audience };

        let Some(vk) = self.trusted.iter().find(|k| k.to_bytes() == key) else {
            return Err(format!(
                "signed by coordinator key {}… which this custodian does not trust — add it to {}",
                &hex(&key)[..16],
                ENV_COORDINATORS
            ));
        };
        vk.verify_strict(&signed_message(version, unix, &nonce, binding, &key, request), &sig)
            .map_err(|_| "bad signature on request".to_string())?;

        // A nonce older than the window can no longer be accepted anyway.
        self.seen.retain(|_, t| t.saturating_add(AUTH_WINDOW_SECS) >= now);
        if unix <= self.floor {
            return Err(
                "replayed request refused: it was signed no later than this custodian started or than the \
                 newest request it already accepted (if this repeats, the coordinator's clock is behind this one)"
                    .into(),
            );
        }
        let skew = unix.abs_diff(now);
        if skew > AUTH_WINDOW_SECS {
            return Err(format!(
                "request time is {} s from this custodian's clock (limit {} s) — check the clock on both hosts",
                skew, AUTH_WINDOW_SECS
            ));
        }
        if chain != self.chain {
            return Err(format!(
                "request is for chain {}, this custodian serves chain {} — check {} on the coordinator",
                chain, self.chain, ENV_CHAIN
            ));
        }
        if self.seen.contains_key(&nonce) {
            return Err("replayed request refused".into());
        }
        if self.seen.len() >= MAX_SEEN {
            return Err("too many requests in the last five minutes".into());
        }
        self.record(unix)?;
        self.seen.insert(nonce, unix);
        Ok(Opened { binding, request })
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

    const CHAIN: u32 = 26460;
    const B: Binding = Binding { chain: CHAIN, vault: [0xaa; 32], audience: [0xbb; 32] };

    /// A gate that started at time 0, so the tests' small clock values are
    /// after its start.
    fn gate(keys: &[[u8; 32]]) -> Gate {
        Gate::new_at(keys, CHAIN, 0).unwrap()
    }

    #[test]
    fn a_signed_request_opens_to_the_frame_inside() {
        let k = key(1);
        let mut gate = gate(&[k.public()]);
        let sealed = k.seal(b"\x01round one", 1_000, B);
        assert_eq!(gate.open(&sealed, 1_000).unwrap(), Opened { binding: B, request: b"\x01round one" });
    }

    #[test]
    fn custodian_refuses_an_unsigned_frame() {
        let mut gate = gate(&[key(1).public()]);
        let err = gate.open(b"\x01round one", 1_000).unwrap_err();
        assert_eq!(err, UNSIGNED_REFUSED);
    }

    #[test]
    fn custodian_refuses_a_frame_signed_by_another_key() {
        let mut gate = gate(&[key(1).public()]);
        let err = gate.open(&key(2).seal(b"\x01", 1_000, B), 1_000).unwrap_err();
        assert!(err.contains("does not trust"), "{}", err);
    }

    /// The key field is not the trust: a frame naming the trusted key but
    /// signed by another fails on the signature.
    #[test]
    fn custodian_refuses_a_forged_signature_under_a_trusted_key() {
        let trusted = key(1);
        let mut gate = gate(&[trusted.public()]);
        let mut forged = key(2).seal(b"\x01", 1_000, B);
        forged[94..126].copy_from_slice(&trusted.public());
        assert_eq!(gate.open(&forged, 1_000).unwrap_err(), "bad signature on request");
        // And a signed frame whose request was altered after signing.
        let mut altered = trusted.seal(b"\x01pay alice", 1_000, B);
        let last = altered.len() - 1;
        altered[last] ^= 1;
        assert_eq!(gate.open(&altered, 1_000).unwrap_err(), "bad signature on request");
    }

    #[test]
    fn custodian_refuses_a_stale_frame() {
        let k = key(1);
        let mut gate = gate(&[k.public()]);
        let err = gate.open(&k.seal(b"\x01", 1_000, B), 1_000 + AUTH_WINDOW_SECS + 1).unwrap_err();
        assert!(err.contains("clock"), "{}", err);
        let err = gate.open(&k.seal(b"\x01", 1_000 + AUTH_WINDOW_SECS + 1, B), 1_000).unwrap_err();
        assert!(err.contains("clock"), "{}", err);
        assert!(gate.open(&k.seal(b"\x01", 1_000, B), 1_000 + AUTH_WINDOW_SECS).is_ok());
    }

    #[test]
    fn custodian_refuses_a_replayed_frame() {
        let k = key(1);
        let mut gate = gate(&[k.public()]);
        let sealed = k.seal_with(b"\x01", 1_000, [7; 16], B);
        gate.open(&sealed, 1_000).unwrap();
        assert_eq!(gate.open(&sealed, 1_001).unwrap_err(), "replayed request refused");
        // Past the window it is refused as stale, not remembered forever.
        let err = gate.open(&sealed, 1_000 + AUTH_WINDOW_SECS + 1).unwrap_err();
        assert!(err.contains("clock"), "{}", err);
        assert!(gate.seen.is_empty(), "expired nonces are forgotten");
    }

    #[test]
    fn a_custodian_needs_at_least_one_coordinator() {
        assert!(Gate::new(&[], CHAIN).is_err());
        assert!(Gate::parse(" , ", CHAIN).is_err());
        assert!(Gate::parse("abcd", CHAIN).is_err());
        let g = Gate::parse(&format!("{},{}", key(1).public_hex(), key(2).public_hex()), CHAIN).unwrap();
        assert_eq!(g.trusted().len(), 2);
    }

    /// RED Rcustody-2: the replay cache is a plain in-memory `BTreeMap` on the
    /// `Gate`, so it dies with the process. A custodian restart (crash, systemd
    /// restart, or the CU-3-style memory abort, or simply being redeployed)
    /// empties it while the ±300 s window is still wide open, so any signed
    /// frame captured off the (unencrypted) tunnel is accepted a second time.
    /// This asserts the safe behaviour — a frame accepted before a restart is
    /// refused after it — and therefore fails on the current code. (Impact is
    /// limited because frost's own round-two commitment binding stops a replay
    /// from yielding a *new* signature; the value is that the stated replay
    /// defence holds only within one process lifetime, and nothing on disk
    /// records what was already signed.)
    /// Red team Rcustody-2: the nonce memory dies with the process, so the
    /// replay guard after a restart is the start time: a frame signed before
    /// this process started is refused. (The fresh gate starts at 1,001 —
    /// what `Gate::new` does with the real clock.)
    #[test]
    fn the_replay_cache_does_not_survive_a_restart() {
        let k = key(1);
        let sealed = k.seal_with(b"\x01exit payout", 1_000, [9; 16], B);

        let mut before = gate(&[k.public()]);
        assert!(before.open(&sealed, 1_000).is_ok());
        assert_eq!(before.open(&sealed, 1_001).unwrap_err(), "replayed request refused");

        // The custodian process restarts: a fresh Gate, same trusted key, clock
        // still inside the window.
        let mut after = Gate::new_at(&[k.public()], CHAIN, 1_001).unwrap();
        let err = after.open(&sealed, 1_001).unwrap_err();
        assert!(
            err.starts_with("replayed request refused"),
            "a frame accepted before the restart was accepted again after it: {}",
            err
        );
        // A request signed after the restart is served.
        assert!(after.open(&k.seal(b"\x01exit payout", 1_002, B), 1_002).is_ok());
    }

    /// The start second itself is closed: a frame signed in the second the
    /// custodian started may predate it.
    #[test]
    fn a_frame_signed_in_the_start_second_is_refused() {
        let k = key(1);
        let mut g = Gate::new_at(&[k.public()], CHAIN, 1_000).unwrap();
        assert!(g.open(&k.seal(b"\x01", 1_000, B), 1_000).unwrap_err().starts_with("replayed"));
        assert!(g.open(&k.seal(b"\x01", 1_001, B), 1_001).is_ok());
    }

    /// The mark survives a restart even if the clock steps back: the next
    /// process refuses everything up to the newest request the last one
    /// accepted.
    #[test]
    fn the_replay_mark_survives_a_restart_and_a_clock_step_back() {
        let path = std::env::temp_dir().join(format!("zyn-custody-mark-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let k = key(1);
        let mut first = Gate::new_at(&[k.public()], CHAIN, 0).unwrap().with_mark(&path).unwrap();
        let sealed = k.seal(b"\x01", 5_000, B);
        first.open(&sealed, 5_000).unwrap();
        // Restart with the clock 100 s behind: started is 4,900.
        let mut second = Gate::new_at(&[k.public()], CHAIN, 4_900).unwrap().with_mark(&path).unwrap();
        assert!(second.open(&sealed, 4_900).unwrap_err().starts_with("replayed"));
        assert!(second.open(&k.seal(b"\x01", 4_990, B), 4_990).unwrap_err().starts_with("replayed"));
        assert!(second.open(&k.seal(b"\x01", 5_001, B), 5_001).is_ok());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "5001");
        // A damaged mark is refused, not guessed.
        std::fs::write(&path, "not a time").unwrap();
        assert!(Gate::new_at(&[k.public()], CHAIN, 0).unwrap().with_mark(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_request_for_another_chain_is_refused() {
        let k = key(1);
        let mut g = gate(&[k.public()]);
        let other = Binding { chain: 212, ..B };
        let err = g.open(&k.seal(b"\x01", 1_000, other), 1_000).unwrap_err();
        assert!(err.contains("chain 212"), "{}", err);
    }

    /// The chain and vault are inside the signature: rewriting either in a
    /// captured frame breaks it.
    #[test]
    fn the_chain_and_vault_are_signed() {
        let k = key(1);
        let mut g = gate(&[k.public()]);
        let mut moved = k.seal(b"\x01", 1_000, B);
        moved[30] ^= 1;
        assert_eq!(g.open(&moved, 1_000).unwrap_err(), "bad signature on request");
        let mut rechained = k.seal(b"\x01", 1_000, Binding { chain: 212, ..B });
        rechained[26..30].copy_from_slice(&CHAIN.to_be_bytes());
        assert_eq!(g.open(&rechained, 1_000).unwrap_err(), "bad signature on request");
        let mut readdressed = k.seal(b"\x01", 1_000, B);
        readdressed[62] ^= 1;
        assert_eq!(g.open(&readdressed, 1_000).unwrap_err(), "bad signature on request");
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
