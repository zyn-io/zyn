//! A standby sequencer, and the fence that keeps one history (rung 3, §32.8).
//!
//! Design: `docs/superpowers/specs/2026-11-08-standby-sequencer-design.md`.
//!
//! Three things, in the order they matter:
//!
//! 1. **Terms.** Sequencing passes from one key to another only by a
//!    [`Handoff`]: a record signed by a *fence key* (held by the operator,
//!    not by any sequencer) naming the new term, its sequencer key, and the
//!    exact sealed epoch it continues from. Term 0 is the history before any
//!    handoff. Handoffs chain by hash, one per term, and a follower that has
//!    accepted one never accepts a different one for the same term.
//! 2. **Signed anchors.** A sequencer of term ≥ 1 signs every anchor id it
//!    publishes ([`TermSig`], `sequencer.bin` beside `anchor.bin`). A follower
//!    accepts an anchor at epoch `e` only when it is signed by the term in
//!    force at `e` — so the history a retired sequencer goes on writing past
//!    the handoff is refused wherever it is published, deterministically.
//! 3. **The sequencer fences itself.** It reads the handoffs off its own DA
//!    mirrors: one naming a later term stops it for good (the halt file), and
//!    with a lease configured it stops sealing whenever it has not been able
//!    to confirm, recently, that no later term exists. A promoted sequencer
//!    waits out that lease before its first seal.
//!
//! Plus what lets a follower notice a second history at all: [`Seen`], the
//! anchors it has verified, kept on disk and never revised.
//!
//! And the promotion itself ([`read_da_root`], [`rebuild`], [`write_data_dir`]):
//! from a replica's verified copy of the DA, replay from genesis exactly as a
//! replica does, and write the data directory `zyn-object-node` resumes from —
//! at the last sealed epoch, with byte-identical journals.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use objectvm::{ObjectVm, Receipt};
use sha2::{Digest, Sha256};
use zyn::anchor::{Anchor, Certificate, Ledger};
use zyn::node::Sealed;
use zyn_vm::spec::MicrochainVm;
use zyn_vm::Checkpoint;

use crate::publish::IndexEntry;

pub const HANDOFF_DOMAIN: &[u8] = b"zyn.handoff.v1";
pub const TERM_SIG_DOMAIN: &[u8] = b"zyn.term-anchor.v1";
/// A handoff record on disk: domain, the body, signer and signature.
const HANDOFF_LEN: usize = 14 + 4 + 8 + 8 + 32 + 8 + 32 + 32 + 32 + 8 + 32 + 64;
const TERM_SIG_LEN: usize = 18 + 4 + 8 + 32 + 32 + 64;

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

pub fn unhex32(s: &str) -> Option<[u8; 32]> {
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

/// `hex,hex,…` of Ed25519 public keys; any entry that is not one is an error,
/// not a skip — a fence key quietly dropped is a fence that is not there.
pub fn parse_keys(spec: &str) -> Result<Vec<[u8; 32]>, String> {
    let mut out = Vec::new();
    for k in spec.split(',').map(str::trim).filter(|k| !k.is_empty()) {
        let b = unhex32(k).ok_or_else(|| format!("{k:?} is not a 32-byte hex key"))?;
        VerifyingKey::from_bytes(&b).map_err(|_| format!("{k:?} is not an Ed25519 public key"))?;
        if !out.contains(&b) {
            out.push(b);
        }
    }
    Ok(out)
}

/// A key file: 64 hex characters, the Ed25519 seed (the same shape as
/// `ZYN_CUSTODY_CLIENT_KEY`).
pub fn load_key_file(path: &Path) -> Result<SigningKey, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let seed = unhex32(&text).ok_or_else(|| format!("{} is not 64 hex characters", path.display()))?;
    Ok(SigningKey::from_bytes(&seed))
}

/// Write a new key file, mode 0600, refusing to overwrite one.
pub fn write_key_file(path: &Path) -> Result<[u8; 32], String> {
    use rand::RngCore;
    if path.exists() {
        return Err(format!("{} exists; not overwriting a key", path.display()));
    }
    let mut seed = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut seed);
    let key = SigningKey::from_bytes(&seed);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| format!("cannot create {}: {e}", path.display()))?;
    std::io::Write::write_all(&mut f, format!("{}\n", hex(&seed)).as_bytes()).map_err(|e| e.to_string())?;
    Ok(key.verifying_key().to_bytes())
}

// ---------------------------------------------------------------------------
// Handoff
// ---------------------------------------------------------------------------

/// Sequencing passes to `sequencer` from `from_epoch` on, as term `term`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Handoff {
    pub chain: u32,
    /// 1 for the first handoff; term 0 is the history before any.
    pub term: u64,
    /// The first epoch this term seals: one past the base.
    pub from_epoch: u64,
    /// The base: the state root and sequence number the sealed epoch
    /// `from_epoch - 1` committed. The new term continues from exactly here.
    pub base_root: [u8; 32],
    pub base_seq: u64,
    /// The root of the last anchor at or before the base: the
    /// `previous_root` the new term's first anchor must name.
    pub anchor_root: [u8; 32],
    /// The key this term signs its anchors with.
    pub sequencer: [u8; 32],
    /// The id of term `term - 1`'s handoff; zero for term 1.
    pub previous: [u8; 32],
    /// When it was signed, unix seconds. Informational: no rule reads a clock.
    pub issued_at: u64,
    /// The fence key that signed it.
    pub signer: [u8; 32],
    pub signature: [u8; 64],
}

impl Handoff {
    fn body(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(HANDOFF_LEN);
        b.extend_from_slice(HANDOFF_DOMAIN);
        b.extend_from_slice(&self.chain.to_be_bytes());
        b.extend_from_slice(&self.term.to_be_bytes());
        b.extend_from_slice(&self.from_epoch.to_be_bytes());
        b.extend_from_slice(&self.base_root);
        b.extend_from_slice(&self.base_seq.to_be_bytes());
        b.extend_from_slice(&self.anchor_root);
        b.extend_from_slice(&self.sequencer);
        b.extend_from_slice(&self.previous);
        b.extend_from_slice(&self.issued_at.to_be_bytes());
        b.extend_from_slice(&self.signer);
        b
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = self.body();
        b.extend_from_slice(&self.signature);
        b
    }

    /// Strict: the exact length, the domain, nothing trailing. Never panics.
    pub fn decode(b: &[u8]) -> Option<Handoff> {
        if b.len() != HANDOFF_LEN || !b.starts_with(HANDOFF_DOMAIN) {
            return None;
        }
        let r = &b[HANDOFF_DOMAIN.len()..];
        let u64_at = |i: usize| -> Option<u64> { Some(u64::from_be_bytes(r.get(i..i + 8)?.try_into().ok()?)) };
        let h32_at = |i: usize| -> Option<[u8; 32]> { r.get(i..i + 32)?.try_into().ok() };
        let chain = u32::from_be_bytes(r.get(0..4)?.try_into().ok()?);
        let term = u64_at(4)?;
        let from_epoch = u64_at(12)?;
        let base_root = h32_at(20)?;
        let base_seq = u64_at(52)?;
        let anchor_root = h32_at(60)?;
        let sequencer = h32_at(92)?;
        let previous = h32_at(124)?;
        let issued_at = u64_at(156)?;
        let signer = h32_at(164)?;
        let signature: [u8; 64] = r.get(196..260)?.try_into().ok()?;
        Some(Handoff { chain, term, from_epoch, base_root, base_seq, anchor_root, sequencer, previous, issued_at, signer, signature })
    }

    /// What the next handoff names as `previous`.
    pub fn id(&self) -> [u8; 32] {
        Sha256::digest(self.encode()).into()
    }

    /// Sign the fields given with `fence`, filling in `signer`.
    pub fn signed(mut self, fence: &SigningKey) -> Handoff {
        self.signer = fence.verifying_key().to_bytes();
        self.signature = fence.sign(&self.body()).to_bytes();
        self
    }

    /// The signature opens under `signer`, and `signer` is a fence key.
    pub fn check_signature(&self, fence_keys: &[[u8; 32]]) -> Result<(), String> {
        if !fence_keys.contains(&self.signer) {
            return Err(format!("term {} handoff is signed by {}, which is not a fence key", self.term, hex(&self.signer)));
        }
        let key = VerifyingKey::from_bytes(&self.signer).map_err(|_| "the handoff's signer is not a key".to_string())?;
        key.verify(&self.body(), &Signature::from_bytes(&self.signature))
            .map_err(|_| format!("term {} handoff's signature does not open", self.term))
    }
}

// ---------------------------------------------------------------------------
// The sequencer's signature on an anchor
// ---------------------------------------------------------------------------

/// Term `term`'s sequencer published the anchor `anchor_id`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TermSig {
    pub chain: u32,
    pub term: u64,
    pub anchor_id: [u8; 32],
    pub key: [u8; 32],
    pub signature: [u8; 64],
}

impl TermSig {
    fn body(chain: u32, term: u64, anchor_id: &[u8; 32], key: &[u8; 32]) -> Vec<u8> {
        let mut b = Vec::with_capacity(TERM_SIG_LEN);
        b.extend_from_slice(TERM_SIG_DOMAIN);
        b.extend_from_slice(&chain.to_be_bytes());
        b.extend_from_slice(&term.to_be_bytes());
        b.extend_from_slice(anchor_id);
        b.extend_from_slice(key);
        b
    }

    pub fn sign(chain: u32, term: u64, anchor_id: [u8; 32], key: &SigningKey) -> TermSig {
        let pk = key.verifying_key().to_bytes();
        let signature = key.sign(&Self::body(chain, term, &anchor_id, &pk)).to_bytes();
        TermSig { chain, term, anchor_id, key: pk, signature }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = Self::body(self.chain, self.term, &self.anchor_id, &self.key);
        b.extend_from_slice(&self.signature);
        b
    }

    pub fn decode(b: &[u8]) -> Option<TermSig> {
        if b.len() != TERM_SIG_LEN || !b.starts_with(TERM_SIG_DOMAIN) {
            return None;
        }
        let r = &b[TERM_SIG_DOMAIN.len()..];
        Some(TermSig {
            chain: u32::from_be_bytes(r.get(0..4)?.try_into().ok()?),
            term: u64::from_be_bytes(r.get(4..12)?.try_into().ok()?),
            anchor_id: r.get(12..44)?.try_into().ok()?,
            key: r.get(44..76)?.try_into().ok()?,
            signature: r.get(76..140)?.try_into().ok()?,
        })
    }

    pub fn verify(&self) -> bool {
        let Ok(k) = VerifyingKey::from_bytes(&self.key) else { return false };
        k.verify(&Self::body(self.chain, self.term, &self.anchor_id, &self.key), &Signature::from_bytes(&self.signature))
            .is_ok()
    }
}

// ---------------------------------------------------------------------------
// Where these live
// ---------------------------------------------------------------------------

/// A term's handoff, on a mirror or under a DA root.
pub fn terms_rel(chain: u32, term: u64) -> String {
    format!("chain-{chain}/terms/term-{term}.bin")
}

/// The sequencer's signature for the anchor at `epoch`.
pub fn term_sig_rel(chain: u32, epoch: u64) -> String {
    format!("{}/sequencer.bin", crate::publish::rel_dir(chain, epoch))
}

/// The handoffs a sequencer's data directory holds.
pub fn local_terms_dir(data: &Path, chain: u32) -> PathBuf {
    data.join(format!("chain-{chain}.terms"))
}

/// What `zyn-standby promote` leaves for the node: `not_before <unix>`.
pub fn promoted_path(data: &Path, chain: u32) -> PathBuf {
    data.join(format!("chain-{chain}.promoted"))
}

/// The unix time a promoted node may first seal at, if it was promoted.
pub fn promoted_not_before(data: &Path, chain: u32) -> Option<u64> {
    let text = std::fs::read_to_string(promoted_path(data, chain)).ok()?;
    text.lines().find_map(|l| l.strip_prefix("not_before ").and_then(|v| v.trim().parse().ok()))
}

// ---------------------------------------------------------------------------
// Terms: the verified chain of handoffs
// ---------------------------------------------------------------------------

/// The handoffs a follower has accepted, in term order.
#[derive(Clone, Debug)]
pub struct Terms {
    chain: u32,
    fence_keys: Vec<[u8; 32]>,
    handoffs: Vec<Handoff>,
}

impl Terms {
    pub fn new(chain: u32, fence_keys: Vec<[u8; 32]>) -> Terms {
        Terms { chain, fence_keys, handoffs: Vec::new() }
    }

    pub fn fence_keys(&self) -> &[[u8; 32]] {
        &self.fence_keys
    }

    pub fn handoffs(&self) -> &[Handoff] {
        &self.handoffs
    }

    /// The latest term accepted; 0 before any handoff.
    pub fn current(&self) -> u64 {
        self.handoffs.len() as u64
    }

    pub fn handoff(&self, term: u64) -> Option<&Handoff> {
        term.checked_sub(1).and_then(|i| self.handoffs.get(i as usize))
    }

    /// Accept the next handoff. `Ok(true)` when it is new, `Ok(false)` when
    /// it is the one already held for its term. A *different* record for a
    /// term already held is the fork case at this layer, and is refused.
    pub fn accept(&mut self, h: Handoff) -> Result<bool, String> {
        if h.chain != self.chain {
            return Err(format!("a handoff for chain {}, not {}", h.chain, self.chain));
        }
        h.check_signature(&self.fence_keys)?;
        if let Some(held) = self.handoff(h.term) {
            return if *held == h {
                Ok(false)
            } else {
                Err(format!(
                    "two handoffs for term {}: {} is held and {} was offered — the fence key signed two successors",
                    h.term,
                    hex(&held.id()),
                    hex(&h.id())
                ))
            };
        }
        if h.term != self.current() + 1 {
            return Err(format!("term {} handoff arrives before term {}", h.term, self.current() + 1));
        }
        let (prev_id, prev_from) = match self.handoffs.last() {
            Some(p) => (p.id(), p.from_epoch),
            None => ([0u8; 32], 0),
        };
        if h.previous != prev_id {
            return Err(format!("term {} handoff does not name term {}'s handoff as its predecessor", h.term, h.term - 1));
        }
        if h.from_epoch < prev_from || h.from_epoch == 0 {
            return Err(format!(
                "term {} would start at epoch {}, before term {} did ({prev_from})",
                h.term,
                h.from_epoch,
                h.term - 1
            ));
        }
        VerifyingKey::from_bytes(&h.sequencer).map_err(|_| format!("term {} names a sequencer key that is not a key", h.term))?;
        self.handoffs.push(h);
        Ok(true)
    }

    /// The term in force at `epoch`: the latest whose `from_epoch` is at or
    /// below it.
    pub fn term_at(&self, epoch: u64) -> u64 {
        self.handoffs.iter().rev().find(|h| h.from_epoch <= epoch).map(|h| h.term).unwrap_or(0)
    }

    /// Whether the anchor `id` at `epoch` was published by the term in force
    /// there. Term 0 anchors carry no signature; any other must carry this
    /// term's, by this term's key.
    pub fn check_anchor(&self, epoch: u64, id: &[u8; 32], sig: Option<&TermSig>) -> Result<(), String> {
        let term = self.term_at(epoch);
        let Some(h) = self.handoff(term) else {
            return Ok(());
        };
        let Some(s) = sig else {
            return Err(format!(
                "the anchor at epoch {epoch} carries no signature from term {term}'s sequencer: history written past the handoff by a retired sequencer, or mirrors that lost sequencer.bin"
            ));
        };
        if s.chain != self.chain || s.anchor_id != *id {
            return Err(format!("the sequencer signature beside the anchor at epoch {epoch} is for another anchor"));
        }
        if s.term != term {
            return Err(format!("the anchor at epoch {epoch} is signed as term {}, and term {term} is in force there", s.term));
        }
        if s.key != h.sequencer || !s.verify() {
            return Err(format!("the anchor at epoch {epoch} is not signed by term {term}'s sequencer key"));
        }
        Ok(())
    }

    /// Handoffs under `dir` (`term-<n>.bin`), accepted in order. A file that
    /// does not decode or verify is an error: this is a directory the
    /// sequencer or the replica wrote itself.
    pub fn load_dir(&mut self, dir: &Path) -> Result<(), String> {
        let mut n = self.current() + 1;
        loop {
            let p = dir.join(format!("term-{n}.bin"));
            let bytes = match std::fs::read(&p) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(format!("{}: {e}", p.display())),
            };
            let h = Handoff::decode(&bytes).ok_or_else(|| format!("{} is not a handoff", p.display()))?;
            self.accept(h).map_err(|e| format!("{}: {e}", p.display()))?;
            n += 1;
        }
    }

    /// Write every held handoff under `dir`.
    pub fn save_dir(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for h in &self.handoffs {
            write_atomic(&dir.join(format!("term-{}.bin", h.term)), &h.encode())?;
        }
        Ok(())
    }
}

/// The latest handoff, named in a follower's own configuration
/// (`ZYN_FENCE_TERM=<term>:<handoff id>`), so that it does not depend on the
/// mirrors to learn it.
///
/// Handoffs reach followers through the DA mirrors, and a mirror can lose one
/// or withhold it. A follower with no copy of its own (a fresh replica, a
/// signer without `ZYN_REPLICA_DIR`) would then see term 0 and accept the
/// retired sequencer's anchors again. A pin stops that: until the follower
/// holds the named term's handoff, with the named id, it follows nothing.
/// The pin is public, like the handoff it names; `zyn-standby promote`
/// prints it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermPin {
    pub term: u64,
    pub id: [u8; 32],
}

pub const TERM_PIN_ENV: &str = "ZYN_FENCE_TERM";

impl TermPin {
    pub fn of(h: &Handoff) -> TermPin {
        TermPin { term: h.term, id: h.id() }
    }

    /// `<term>:<64 hex>`; empty is no pin.
    pub fn parse(spec: &str) -> Result<Option<TermPin>, String> {
        let spec = spec.trim();
        if spec.is_empty() {
            return Ok(None);
        }
        let (t, id) = spec.split_once(':').ok_or_else(|| format!("{TERM_PIN_ENV} is <term>:<handoff id>, not {spec:?}"))?;
        let term: u64 = t.trim().parse().map_err(|_| format!("{TERM_PIN_ENV}: {t:?} is not a term"))?;
        if term == 0 {
            return Err(format!("{TERM_PIN_ENV}: term 0 has no handoff to pin"));
        }
        let id = unhex32(id).ok_or_else(|| format!("{TERM_PIN_ENV}: the handoff id is not 64 hex characters"))?;
        Ok(Some(TermPin { term, id }))
    }

    pub fn from_env() -> Result<Option<TermPin>, String> {
        TermPin::parse(&std::env::var(TERM_PIN_ENV).unwrap_or_default())
    }

    pub fn render(&self) -> String {
        format!("{}:{}", self.term, hex(&self.id))
    }

    /// Whether `terms` holds the pinned handoff.
    pub fn check(&self, terms: &Terms) -> Result<(), String> {
        let Some(h) = terms.handoff(self.term) else {
            return Err(format!(
                "{TERM_PIN_ENV} names term {} and this follower holds term {}: the mirrors do not serve that handoff (lost, deleted or withheld). Nothing is followed until it is found",
                self.term,
                terms.current()
            ));
        };
        if h.id() != self.id {
            return Err(format!(
                "second history: term {}'s handoff is {}, and {TERM_PIN_ENV} names {}",
                self.term,
                hex(&h.id()),
                hex(&self.id)
            ));
        }
        Ok(())
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("no parent directory")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = parent.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
    // Whole or not at all, and on disk before it is relied on (review L4):
    // written, fsynced, renamed, and the directory fsynced.
    (|| {
        use std::io::Write as _;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        std::fs::File::open(parent)?.sync_all()
    })()
    .map_err(|e| format!("{}: {e}", path.display()))
}

// ---------------------------------------------------------------------------
// Seen: what a follower verified, never revised
// ---------------------------------------------------------------------------

/// Anchors a follower verified: `epoch -> (root, anchor id)`.
///
/// A mirror's index is a file anyone holding the PUT token can rewrite, and a
/// replica that replays from genesis every pass would happily verify a second,
/// self-consistent history put in place of the first. This is the memory that
/// stops it: once verified, an epoch's anchor is fixed for this follower.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    map: BTreeMap<u64, ([u8; 32], [u8; 32])>,
    /// The Zcash transaction and height the index gave each verified anchor,
    /// when known (lines written before this was kept have none). A later
    /// index that changes either is a second history (review S-2).
    zcash: BTreeMap<u64, (String, u64)>,
}

impl Seen {
    pub fn path(dir: &Path, chain: u32) -> PathBuf {
        dir.join(format!("chain-{chain}.seen"))
    }

    /// `epoch root anchor_id` per line. A line that does not parse is an
    /// error: losing one would forget an anchor this follower vouched for.
    pub fn load(path: &Path) -> Result<Seen, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Seen::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut s = Seen::default();
        for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            let f: Vec<&str> = line.split_whitespace().collect();
            let parsed = (|| Some((f.first()?.parse::<u64>().ok()?, unhex32(f.get(1)?)?, unhex32(f.get(2)?)?)))();
            let Some((e, r, a)) = parsed else {
                return Err(format!("{} line {} does not parse", path.display(), i + 1));
            };
            match f.len() {
                3 => {}
                // The txid as the index gave it (a devnet's is not hex).
                5 if !f[3].is_empty() && f[3].len() <= 128 => {
                    let h = f[4].parse::<u64>().map_err(|_| format!("{} line {} does not parse", path.display(), i + 1))?;
                    s.zcash.insert(e, (f[3].to_ascii_lowercase(), h));
                }
                _ => return Err(format!("{} line {} does not parse", path.display(), i + 1)),
            }
            s.map.insert(e, (r, a));
        }
        Ok(s)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text: String = self
            .map
            .iter()
            .map(|(e, (r, a))| match self.zcash.get(e) {
                Some((t, h)) => format!("{e} {} {} {t} {h}\n", hex(r), hex(a)),
                None => format!("{e} {} {}\n", hex(r), hex(a)),
            })
            .collect();
        write_atomic(path, text.as_bytes())
    }

    /// The Zcash transaction and height remembered for `epoch`.
    pub fn zcash_of(&self, epoch: u64) -> Option<&(String, u64)> {
        self.zcash.get(&epoch)
    }

    /// Every verified anchor as an index line, oldest first, with the txid
    /// and height remembered (or `fallback`'s, for a line kept before they
    /// were): what a replica keeps as its index, never shorter than what it
    /// verified (review S-6).
    pub fn as_index(&self, fallback: &[IndexEntry]) -> Vec<IndexEntry> {
        self.map
            .iter()
            .map(|(e, (r, a))| {
                let (txid, height) = match (self.zcash.get(e), fallback.iter().find(|f| f.epoch == *e)) {
                    (Some((t, h)), _) => (t.clone(), *h),
                    (None, Some(f)) => (f.txid.clone(), f.height),
                    (None, None) => ("0".repeat(64), 0),
                };
                IndexEntry { epoch: *e, root: *r, anchor_id: *a, txid, height }
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn last(&self) -> Option<u64> {
        self.map.keys().next_back().copied()
    }

    pub fn get(&self, epoch: u64) -> Option<&([u8; 32], [u8; 32])> {
        self.map.get(&epoch)
    }

    /// Whether `index` is consistent with what was verified: every verified
    /// epoch at or below the index's last entry must be there, unchanged. An
    /// index that is merely shorter (a mirror that is behind) is not a fork.
    pub fn check_index(&self, index: &[IndexEntry]) -> Result<(), String> {
        let Some(top) = index.iter().map(|e| e.epoch).max() else { return Ok(()) };
        let by_epoch: BTreeMap<u64, &IndexEntry> = index.iter().map(|e| (e.epoch, e)).collect();
        for (epoch, (root, id)) in self.map.range(..=top) {
            match by_epoch.get(epoch) {
                None => {
                    return Err(format!(
                        "second history: the index runs to epoch {top} and no longer lists epoch {epoch}, which this follower verified as root {}",
                        hex(root)
                    ))
                }
                Some(e) if e.root != *root || e.anchor_id != *id => {
                    return Err(format!(
                        "second history: epoch {epoch} was verified as root {} (anchor {}) and the index now says root {} (anchor {})",
                        hex(root),
                        hex(id),
                        hex(&e.root),
                        hex(&e.anchor_id)
                    ))
                }
                Some(e) => {
                    if let Some((t, h)) = self.zcash.get(epoch) {
                        if !e.txid.eq_ignore_ascii_case(t) || e.height != *h {
                            return Err(format!(
                                "second history: epoch {epoch} was verified as anchored in {t} at height {h}, and the index now says {} at height {}",
                                e.txid, e.height
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Remember a verified anchor. A different one for an epoch already held
    /// is refused, so a caller that skipped [`Self::check_index`] still
    /// cannot overwrite history.
    pub fn record(&mut self, epoch: u64, root: [u8; 32], id: [u8; 32]) -> Result<bool, String> {
        self.record_on(epoch, root, id, None)
    }

    /// [`Self::record`], with the Zcash transaction and height the index
    /// gives: kept the first time, and any other later is refused.
    pub fn record_on(&mut self, epoch: u64, root: [u8; 32], id: [u8; 32], zcash: Option<(&str, u64)>) -> Result<bool, String> {
        let mut changed = false;
        if let Some((t, h)) = zcash {
            match self.zcash.get(&epoch) {
                Some((kt, kh)) if !kt.eq_ignore_ascii_case(t) || *kh != h => {
                    return Err(format!("second history at epoch {epoch}: anchored in {kt} at {kh} was verified, {t} at {h} offered"))
                }
                Some(_) => {}
                None if self.map.get(&epoch).is_none_or(|(r, a)| *r == root && *a == id) => {
                    self.zcash.insert(epoch, (t.to_ascii_lowercase(), h));
                    changed = true;
                }
                None => {}
            }
        }
        let r = match self.map.get(&epoch) {
            Some((r, a)) if *r == root && *a == id => Ok(changed),
            Some((r, _)) => Err(format!("second history at epoch {epoch}: {} was verified, {} offered", hex(r), hex(&root))),
            None => {
                self.map.insert(epoch, (root, id));
                Ok(true)
            }
        };
        if r.is_err() && changed {
            self.zcash.remove(&epoch);
        }
        r
    }
}

// ---------------------------------------------------------------------------
// The sequencer's own fence: what its mirrors say, and the lease
// ---------------------------------------------------------------------------

/// What one mirror said about the next term's handoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirrorAnswer {
    /// It answered, and holds no such file.
    Absent,
    /// It answered with these bytes.
    Found(Vec<u8>),
    /// It did not answer.
    Unreachable(String),
}

/// What a fence check concluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FenceView {
    /// Enough mirrors answered and none holds a later term: the lease renews.
    Clear,
    /// A valid handoff to a later term exists: this sequencer is retired.
    Fenced(Handoff),
    /// Too few mirrors answered to say. The lease is not renewed.
    Unknown(String),
}

/// Judge the answers for term `own + 1` against `terms` (what this sequencer
/// already accepts, its own term included).
///
/// Only a 404 is an all-clear from a mirror. A 200 whose body does not decode
/// and verify as the next term's handoff is a mirror that cannot be read
/// right now, never a clear answer: it is what an attacker holding a mirror
/// token leaves after blanking or replacing the handoff, and counting it as
/// "no later term" would renew the retired sequencer's lease. `quorum` clear
/// answers are needed to renew.
pub fn judge(terms: &Terms, answers: &[MirrorAnswer], quorum: usize) -> FenceView {
    let mut answered = 0usize;
    let mut why = Vec::new();
    for a in answers {
        match a {
            MirrorAnswer::Absent => answered += 1,
            MirrorAnswer::Found(bytes) => match Handoff::decode(bytes) {
                Some(h) => {
                    let mut t = terms.clone();
                    match t.accept(h) {
                        Ok(true) if h.term > terms.current() => return FenceView::Fenced(h),
                        Ok(_) => why.push(format!("a mirror served term {}'s handoff where term {}'s belongs", h.term, terms.current() + 1)),
                        Err(e) => why.push(format!("a mirror served a handoff that does not verify: {e}")),
                    }
                }
                None => why.push("a mirror served a file that is not a handoff".into()),
            },
            MirrorAnswer::Unreachable(e) => why.push(e.clone()),
        }
    }
    if answered >= quorum.max(1) {
        FenceView::Clear
    } else {
        FenceView::Unknown(format!("{answered} of {} mirror(s) answered clearly, {} needed: {}", answers.len(), quorum.max(1), why.join("; ")))
    }
}

/// A reading of the clocks a lease is measured on (review S-7).
///
/// `Instant` is CLOCK_MONOTONIC on Linux (CLOCK_UPTIME_RAW on macOS), which
/// stops while the host is suspended or the VM paused: a sequencer frozen for
/// longer than its lease would wake still holding it. So a lease also reads
/// the clock that keeps running through sleep (CLOCK_BOOTTIME on Linux,
/// CLOCK_MONOTONIC on macOS) and the wall clock, and counts the **longest**
/// of the three elapsed times. A clock that jumps forward ends the lease
/// early, which only pauses the chain; none of them can make it longer.
#[derive(Clone, Copy, Debug)]
pub struct Stamp {
    pub mono: std::time::Instant,
    /// Since boot, counting sleep, where the platform has such a clock.
    pub boot: Option<std::time::Duration>,
    /// Since the Unix epoch.
    pub wall: std::time::Duration,
}

/// The clock that keeps running while the host sleeps.
fn boot_clock() -> Option<std::time::Duration> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let id = libc::CLOCK_BOOTTIME;
    #[cfg(target_os = "macos")]
    let id = libc::CLOCK_MONOTONIC;
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    {
        let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: a valid clock id and a pointer to a timespec we own.
        if unsafe { libc::clock_gettime(id, &mut t) } == 0 && t.tv_sec >= 0 && t.tv_nsec >= 0 {
            return Some(std::time::Duration::new(t.tv_sec as u64, t.tv_nsec as u32));
        }
    }
    None
}

impl Stamp {
    pub fn now() -> Stamp {
        Stamp {
            mono: std::time::Instant::now(),
            boot: boot_clock(),
            wall: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default(),
        }
    }

    /// How long since `earlier`: the longest any of the clocks says. A clock
    /// that went back counts nothing.
    pub fn since(&self, earlier: &Stamp) -> std::time::Duration {
        let mono = self.mono.saturating_duration_since(earlier.mono);
        let boot = match (self.boot, earlier.boot) {
            (Some(a), Some(b)) => a.saturating_sub(b),
            _ => std::time::Duration::ZERO,
        };
        mono.max(boot).max(self.wall.saturating_sub(earlier.wall))
    }
}

/// How long a fence check vouches for: sealing is allowed only while the
/// last clear check *started* less than `secs` ago, by every clock
/// ([`Stamp::since`]). `secs == 0` turns the lease off (a handoff seen still
/// fences).
#[derive(Clone, Copy, Debug)]
pub struct Lease {
    pub secs: u64,
    renewed_at: Option<Stamp>,
}

impl Lease {
    pub fn new(secs: u64) -> Lease {
        Lease { secs, renewed_at: None }
    }

    /// A clear check that started at `started`.
    pub fn renew(&mut self, started: Stamp) {
        if self.renewed_at.is_none_or(|t| started.mono > t.mono) {
            self.renewed_at = Some(started);
        }
    }

    pub fn held(&self, now: Stamp) -> bool {
        self.secs == 0 || self.renewed_at.is_some_and(|t| now.since(&t) < std::time::Duration::from_secs(self.secs))
    }
}

/// The longest lease a sequencer may run with on mainnet: the node refuses a
/// longer `ZYN_FENCE_LEASE_SECS`, and a promotion waits this out whatever its
/// own environment says (review S-8).
pub const MAX_LEASE_SECS: u64 = 600;
/// The longest interval between a node's fence checks (`ZYN_FENCE_CHECK_SECS`
/// is clamped to it): with the lease off, how long a node may go on after a
/// handoff appears.
pub const MAX_CHECK_SECS: u64 = 20;
pub const ENV_MAX_LEASE: &str = "ZYN_FENCE_MAX_LEASE_SECS";

/// The lease cap for `chain`: [`MAX_LEASE_SECS`] on mainnet, always; on other
/// chains `ZYN_FENCE_MAX_LEASE_SECS` may lower or raise it (drills).
pub fn max_lease(chain: u32) -> Result<u64, String> {
    if chain == 26460 {
        return Ok(MAX_LEASE_SECS);
    }
    match std::env::var(ENV_MAX_LEASE).ok().filter(|v| !v.trim().is_empty()) {
        None => Ok(MAX_LEASE_SECS),
        Some(v) => v.trim().parse().map_err(|_| format!("{ENV_MAX_LEASE} must be a number of seconds, not {v:?}")),
    }
}

/// How long a promotion waits after its handoff is on every mirror before the
/// new node may seal: the longest lease any node of the chain may hold, or
/// the longest gap between fence checks, whichever is more.
pub fn promotion_wait(chain: u32) -> Result<u64, String> {
    Ok(max_lease(chain)?.max(MAX_CHECK_SECS))
}

/// Ask every mirror for `rel`. A 404 is an answer; anything else that is
/// not a 200 is not.
pub fn ask_mirrors(agent: &ureq::Agent, mirrors: &[String], rel: &str) -> Vec<MirrorAnswer> {
    mirrors
        .iter()
        .map(|m| match agent.get(&format!("{}/{rel}", m.trim_end_matches('/'))).call() {
            Ok(r) => {
                let mut buf = Vec::new();
                match std::io::Read::read_to_end(&mut std::io::Read::take(r.into_reader(), 4096), &mut buf) {
                    Ok(_) => MirrorAnswer::Found(buf),
                    Err(e) => MirrorAnswer::Unreachable(format!("{m}: {e}")),
                }
            }
            Err(ureq::Error::Status(404, _)) => MirrorAnswer::Absent,
            Err(e) => MirrorAnswer::Unreachable(format!("{m}: {e}")),
        })
        .collect()
}

/// Every later handoff the mirrors serve, accepted into `terms` in order:
/// what a follower runs each pass. Stops at the first term no mirror holds.
pub fn fetch_handoffs(agent: &ureq::Agent, mirrors: &[String], terms: &mut Terms) -> Result<Vec<Handoff>, String> {
    let mut new = Vec::new();
    loop {
        let next = terms.current() + 1;
        let answers = ask_mirrors(agent, mirrors, &terms_rel(terms.chain, next));
        let mut took = false;
        let mut refusals = Vec::new();
        for a in answers {
            if let MirrorAnswer::Found(bytes) = a {
                let Some(h) = Handoff::decode(&bytes) else { continue };
                match terms.accept(h) {
                    Ok(true) => {
                        new.push(h);
                        took = true;
                        break;
                    }
                    Ok(false) => {}
                    Err(e) => refusals.push(e),
                }
            }
        }
        // Two different signed handoffs for one term is a finding, not a
        // mirror fault: the fence key signed two successors.
        if let Some(e) = refusals.iter().find(|e| e.contains("two handoffs")) {
            return Err(e.clone());
        }
        if !took {
            return Ok(new);
        }
    }
}

// ---------------------------------------------------------------------------
// Promotion: from a verified DA copy to a sequencer's data directory
// ---------------------------------------------------------------------------

/// One anchored bundle, read back from a DA root.
#[derive(Clone, Debug)]
pub struct Bundled {
    pub entry: IndexEntry,
    pub anchor: Anchor,
    pub certificate: Certificate,
    pub term_sig: Option<TermSig>,
    /// `(epoch, plaintext journal)` for every epoch the anchor covers.
    pub journals: Vec<(u64, Vec<u8>)>,
    /// `(relative path, bytes as stored)`: copied into the new DA root.
    pub files: Vec<(String, Vec<u8>)>,
}

/// Read every anchor a DA root's index lists, with what it covers. Each file
/// is checked against the index: `anchor.bin` must hash to the listed id and
/// commit the listed root, the certificate must be for it.
pub fn read_da_root(root: &Path, chain: u32, key: Option<&[u8; 32]>) -> Result<Vec<Bundled>, String> {
    let index = std::fs::read_to_string(root.join(crate::publish::index_rel(chain)))
        .map_err(|e| format!("no index under {}: {e}", root.display()))?;
    let entries = crate::publish::parse_index(&index);
    let mut out: Vec<Bundled> = Vec::new();
    let mut next = 0u64;
    for e in entries {
        if out.last().is_some_and(|b| b.entry.epoch >= e.epoch) {
            return Err(format!("the index is not in epoch order at epoch {}", e.epoch));
        }
        let dir = crate::publish::rel_dir(chain, e.epoch);
        let read = |rel: &str| std::fs::read(root.join(rel)).map_err(|err| format!("{rel}: {err}"));
        let mut files = Vec::new();
        let a_rel = format!("{dir}/anchor.bin");
        let a_bytes = read(&a_rel)?;
        let anchor = Anchor::decode(&a_bytes).ok_or_else(|| format!("{a_rel} does not decode"))?;
        if anchor.id() != e.anchor_id || anchor.checkpoint.state_root != e.root || anchor.checkpoint.epoch != e.epoch || anchor.checkpoint.chain_id != chain {
            return Err(format!("{a_rel} is not the anchor the index lists for epoch {}", e.epoch));
        }
        files.push((a_rel, a_bytes));
        let c_rel = format!("{dir}/certificate.bin");
        let c_bytes = read(&c_rel)?;
        let certificate = Certificate::decode(&c_bytes).ok_or_else(|| format!("{c_rel} does not decode"))?;
        if certificate.anchor != e.anchor_id {
            return Err(format!("{c_rel} is for another anchor"));
        }
        files.push((c_rel, c_bytes));
        let p_rel = format!("{dir}/published.bin");
        if let Ok(b) = read(&p_rel) {
            files.push((p_rel, b));
        }
        let s_rel = term_sig_rel(chain, e.epoch);
        let term_sig = match std::fs::read(root.join(&s_rel)) {
            Ok(b) => {
                let s = TermSig::decode(&b).ok_or_else(|| format!("{s_rel} does not decode"))?;
                files.push((s_rel, b));
                Some(s)
            }
            Err(_) => None,
        };
        let mut journals = Vec::new();
        for n in next..=e.epoch {
            let rel = format!("{dir}/intents/epoch-{n}.intents");
            let raw = read(&rel)?;
            let plain = crate::object_verify::open_journal(raw.clone(), &rel, chain, key).map_err(|err| format!("{rel}: {err}"))?;
            journals.push((n, plain));
            files.push((rel, raw));
        }
        next = e.epoch.saturating_add(1);
        out.push(Bundled { entry: e, anchor, certificate, term_sig, journals, files });
    }
    Ok(out)
}

/// Sealed epochs past the last anchor, from a recovered journal directory
/// (`journal/chain-<id>/` of the old sequencer's disk, or a backup of it):
/// `from..` in order, stopping at the first epoch that is missing or not
/// sealed. Those intents were never sealed and are not adopted.
pub fn read_extra_journal(dir: &Path, chain: u32, from: u64) -> Result<(Vec<(u64, Vec<u8>)>, Option<String>), String> {
    let mut out = Vec::new();
    let mut n = from;
    loop {
        let p = dir.join(format!("epoch-{n}.intents"));
        let raw = match std::fs::read(&p) {
            Ok(b) => b,
            Err(_) => return Ok((out, None)),
        };
        let f = zyn::journal::read_epoch(&raw).map_err(|e| format!("{}: {e:?}", p.display()))?;
        if f.chain_id != chain || f.epoch != n {
            return Err(format!("{} is chain {} epoch {}, not chain {chain} epoch {n}", p.display(), f.chain_id, f.epoch));
        }
        let sealed = f
            .records
            .last()
            .and_then(|(_, b)| zyn_vm::verify::decode_committed_intent::<ObjectVm>(b).ok())
            .is_some_and(|op| <ObjectVm as MicrochainVm>::is_seal(&op));
        if !sealed {
            return Ok((out, Some(format!("epoch {n} was never sealed: its {} record(s) are not adopted", f.records.len()))));
        }
        out.push((n, raw));
        n += 1;
    }
}

/// What a replay from genesis rebuilt.
pub struct Rebuilt {
    pub vm: ObjectVm,
    /// Every epoch's plaintext journal, 0 through the base.
    pub journals: Vec<(u64, Vec<u8>)>,
    pub ledger: Ledger,
    /// Sealed epochs past the last anchor, as the node keeps them pending.
    pub pending: Vec<Sealed<ObjectVm>>,
    pub published: crate::published_log::Entries,
    /// The last sealed epoch's checkpoint: the base the new term continues.
    pub base: Checkpoint,
    pub last_anchor_epoch: u64,
}

impl std::fmt::Debug for Rebuilt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Rebuilt {{ base epoch {} root {}, {} anchor(s), {} pending }}", self.base.epoch, hex(&self.base.state_root), self.ledger.len(), self.pending.len())
    }
}

/// Replay `bundles` (and then `extra`, sealed epochs past the last anchor)
/// from genesis, as a replica does, checking every anchor's checkpoint, its
/// lineage, and the term rules; then collect what a sequencer keeps.
pub fn rebuild(chain: u32, max_io: u32, bundles: &[Bundled], extra: &[(u64, Vec<u8>)], terms: &Terms) -> Result<Rebuilt, String> {
    let mut vm = crate::object_verify::fresh(chain, max_io);
    let mut seq = 0u64;
    let mut journals = Vec::new();
    let mut published = crate::published_log::Entries::default();
    let mut lineage = Vec::new();
    let mut last_cp: Option<Checkpoint> = None;
    let mut by_epoch: BTreeMap<u64, Checkpoint> = BTreeMap::new();
    let mut pending = Vec::new();

    let mut replay = |epoch: u64, raw: &[u8], vm: &mut ObjectVm, seq: &mut u64, pending_out: Option<&mut Vec<Sealed<ObjectVm>>>| -> Result<Checkpoint, String> {
        let records = zyn::journal::read_epoch(raw).map(|f| f.records.len() as u64).unwrap_or(0);
        let mut cp = None;
        crate::object_verify::replay_epoch_observed(raw, vm, seq, &mut |_, op, receipts| {
            if !receipts.iter().any(ObjectVm::rejected) {
                let e = crate::published_log::entries(op);
                published.outputs.extend(e.outputs);
                published.nullifiers.extend(e.nullifiers);
            }
            for r in receipts {
                if let Receipt::Sealed(c) = r {
                    cp = Some(*c);
                }
            }
        })
        .map_err(|e| format!("epoch {epoch}: {e}"))?;
        let cp = cp.ok_or_else(|| format!("epoch {epoch} did not seal"))?;
        if cp.epoch != epoch {
            return Err(format!("the journal for epoch {epoch} sealed epoch {}", cp.epoch));
        }
        if let Some(p) = pending_out {
            let snapshot = zyn::da::Snapshot::<ObjectVm>::at_checkpoint(vm, &cp).ok_or_else(|| format!("epoch {epoch}'s sealed view is not recoverable"))?;
            p.push(Sealed { checkpoint: cp, actions: records.max(1), snapshot });
        }
        Ok(cp)
    };

    for b in bundles {
        terms.check_anchor(b.entry.epoch, &b.entry.anchor_id, b.term_sig.as_ref())?;
        for (n, raw) in &b.journals {
            let cp = replay(*n, raw, &mut vm, &mut seq, None)?;
            by_epoch.insert(*n, cp);
            last_cp = Some(cp);
            journals.push((*n, raw.clone()));
        }
        let cp = last_cp.ok_or("an anchor that covers no epochs")?;
        if cp != b.anchor.checkpoint {
            return Err(format!(
                "replaying through epoch {} gives root {} and the anchor commits {}",
                b.entry.epoch,
                hex(&cp.state_root),
                hex(&b.anchor.checkpoint.state_root)
            ));
        }
        lineage.push((b.anchor, b.certificate.clone()));
    }
    let ledger = Ledger::restore(chain, lineage).map_err(|e| format!("the anchors do not form one lineage: {e:?}"))?;
    let last_anchor_epoch = ledger.last().map(|a| a.checkpoint.epoch).unwrap_or(0);
    let mut expect = bundles.last().map(|b| b.entry.epoch + 1).unwrap_or(0);
    for (n, raw) in extra {
        if *n != expect {
            return Err(format!("the recovered journal has epoch {n} where epoch {expect} was next"));
        }
        let plain_raw = raw.clone();
        let cp = replay(*n, &plain_raw, &mut vm, &mut seq, Some(&mut pending))?;
        by_epoch.insert(*n, cp);
        last_cp = Some(cp);
        journals.push((*n, plain_raw));
        expect += 1;
    }
    let base = last_cp.ok_or("nothing to promote: no sealed epoch")?;
    // Every handoff already held must sit on this history: its base root is
    // the root this replay reached at its base epoch.
    for h in terms.handoffs() {
        let at = h.from_epoch.checked_sub(1).ok_or("a handoff from epoch 0")?;
        match by_epoch.get(&at) {
            Some(cp) if cp.state_root == h.base_root && cp.seq == h.base_seq => {}
            Some(cp) => {
                return Err(format!(
                    "term {}'s handoff continues from root {} at epoch {at}, and this history has {}",
                    h.term,
                    hex(&h.base_root),
                    hex(&cp.state_root)
                ))
            }
            None if at > base.epoch => {
                return Err(format!("term {} starts past what this copy holds (epoch {at}); the copy is behind", h.term))
            }
            None => return Err(format!("term {}'s base epoch {at} is not in this history", h.term)),
        }
    }
    Ok(Rebuilt { vm, journals, ledger, pending, published, base, last_anchor_epoch })
}

/// The next handoff, continuing `rebuilt` under `sequencer`, unsigned.
pub fn next_handoff(chain: u32, terms: &Terms, rebuilt: &Rebuilt, sequencer: [u8; 32], now: u64) -> Handoff {
    Handoff {
        chain,
        term: terms.current() + 1,
        from_epoch: rebuilt.base.epoch + 1,
        base_root: rebuilt.base.state_root,
        base_seq: rebuilt.base.seq,
        anchor_root: rebuilt.ledger.head_root(),
        sequencer,
        previous: terms.handoffs().last().map(|h| h.id()).unwrap_or([0; 32]),
        issued_at: now,
        signer: [0; 32],
        signature: [0; 64],
    }
}

/// Write the data directory `zyn-object-node` resumes from. `out` must not
/// hold a chain already.
pub fn write_data_dir(out: &Path, chain: u32, rebuilt: &Rebuilt, terms: &Terms, bundles: &[Bundled], not_before: u64) -> Result<(), String> {
    write_data_dir_following(out, chain, rebuilt, terms, bundles, not_before, &[])
}

/// [`write_data_dir`], with exit payments the promotion scan found on Zcash
/// for the new node to follow (`chain-<id>.exits-inflight`).
pub fn write_data_dir_following(
    out: &Path,
    chain: u32,
    rebuilt: &Rebuilt,
    terms: &Terms,
    bundles: &[Bundled],
    not_before: u64,
    inflight: &[crate::object_exit::InFlight],
) -> Result<(), String> {
    if out.join(format!("chain-{chain}.object-state")).exists() || zyn::journal::dir_for(out, chain).exists() {
        return Err(format!("{} already holds chain {chain}; promote into an empty directory", out.display()));
    }
    std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
    for (n, raw) in &rebuilt.journals {
        write_atomic(&zyn::journal::epoch_path(out, chain, *n), raw)?;
    }
    let store = zyn::store::FileStore::new(out).map_err(|e| format!("{e:?}"))?;
    store.save_ledger(&rebuilt.ledger).map_err(|e| format!("ledger: {e:?}"))?;
    store.save_certificates(chain, &[]).map_err(|e| format!("certificates: {e:?}"))?;
    store.save_pending(chain, &rebuilt.pending).map_err(|e| format!("pending: {e:?}"))?;
    store.clear_proposal(chain).map_err(|e| format!("proposal: {e:?}"))?;
    write_atomic(
        &out.join(format!("chain-{chain}.published")),
        crate::published_log::encode(&rebuilt.published.outputs, &rebuilt.published.nullifiers).as_bytes(),
    )?;
    // The DA copy the node serves its anchor index from, and re-anchors from.
    let da = out.join("da");
    let mut index = String::new();
    for b in bundles {
        for (rel, bytes) in &b.files {
            write_atomic(&da.join(rel), bytes)?;
        }
        // The index line `publish::index_line` writes, from the entry itself.
        let e = &b.entry;
        index.push_str(&format!("{} {} {} {} {}\n", e.epoch, hex(&e.root), hex(&e.anchor_id), e.txid, e.height));
    }
    write_atomic(&da.join(crate::publish::index_rel(chain)), index.as_bytes())?;
    for h in terms.handoffs() {
        write_atomic(&da.join(terms_rel(chain, h.term)), &h.encode())?;
    }
    terms.save_dir(&local_terms_dir(out, chain))?;
    write_atomic(
        &promoted_path(out, chain),
        format!(
            "not_before {not_before}\nterm {}\nfrom_epoch {}\nbase_root {}\nbase_seq {}\n",
            terms.current(),
            rebuilt.base.epoch + 1,
            hex(&rebuilt.base.state_root),
            rebuilt.base.seq
        )
        .as_bytes(),
    )?;
    if !inflight.is_empty() {
        write_atomic(&out.join(format!("chain-{chain}.exits-inflight")), crate::object_exit::encode_inflight(inflight).as_bytes())?;
    }
    // State last: a node finding a state file trusts the directory, so it
    // appears only once everything beside it is in place.
    write_atomic(&out.join(format!("chain-{chain}.object-state")), &rebuilt.vm.encode())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The Zcash side of the preflight
// ---------------------------------------------------------------------------

/// A transaction the vault itself sent, as a scan of Zcash saw it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultSend {
    pub height: u64,
    pub txid: String,
    /// `(chain, epoch, anchor id)` for each anchor memo it carries.
    pub anchors: Vec<(u32, u64, [u8; 32])>,
    /// `(chain, exits)` of each ZYX memo the vault wrote in it.
    pub exits: Vec<(u32, Vec<u32>)>,
    /// Payments out of the vault it makes, as the vault's keys see them:
    /// shielded outputs its OVK recovers that are not the vault's own, and
    /// transparent outputs.
    pub outflows: usize,
    pub expiry: u32,
    /// The transaction, to follow (or rebroadcast) after a promotion.
    pub raw: Vec<u8>,
}

/// One transaction as the vault-spend scan reads it.
pub struct TxView {
    pub txid: [u8; 32],
    pub height: u64,
    /// Every nullifier it reveals, with the pool it is in.
    pub spent: Vec<(orchard::ValuePool, orchard::note::Nullifier)>,
    /// Notes it pays the vault (decrypted with the viewing key).
    pub received: Vec<orchard::Note>,
    /// An output the vault's outgoing viewing key recovers: the vault built it.
    pub by_vault: bool,
    /// `(chain, epoch, anchor id)` of the anchor memos the vault sent in it.
    pub anchors: Vec<(u32, u64, [u8; 32])>,
    /// `(chain, exits)` of the ZYX memos the vault sent in it.
    pub exits: Vec<(u32, Vec<u32>)>,
    pub outflows: usize,
    pub expiry: u32,
    pub raw: Vec<u8>,
}

impl TxView {
    /// Read one raw transaction. A transaction that does not parse, or whose
    /// scan panics, is an error: the scan cannot rule out a vault spend in
    /// it, and a promotion that skipped it could pay an exit twice.
    pub fn parse(keys: &zyn_custody::shielded::VaultKeys, raw: &[u8], txid: [u8; 32], height: u64) -> Result<TxView, String> {
        let mut display = txid;
        display.reverse();
        let scanned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| keys.scan_actions_lenient(raw, txid, height)))
            .map_err(|_| format!("transaction {} at height {height}: reading it panicked", hex(&display)))?
            .map_err(|e| format!("transaction {} at height {height} does not parse ({e:?})", hex(&display)))?;
        let anchors = zyn_custody::shielded::anchor_sightings(&scanned, height, txid)
            .iter()
            .filter_map(|s| Anchor::parse_memo(&s.memo))
            .collect();
        let exits = scanned
            .actions
            .iter()
            .filter(|a| a.by_vault)
            .filter_map(|a| a.memo.as_deref().and_then(zyn_custody::memo::exits_of))
            .collect();
        let (shielded, transparent, expiry) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| keys.outflows_seen(raw)))
            .map_err(|_| format!("transaction {} at height {height}: reading its outputs panicked", hex(&display)))?
            .map_err(|e| format!("transaction {} at height {height}: its outputs do not parse ({e:?})", hex(&display)))?;
        Ok(TxView {
            txid,
            height,
            spent: scanned.actions.iter().map(|a| (a.pool, a.nullifier)).collect(),
            received: scanned.actions.iter().filter_map(|a| a.ours).collect(),
            by_vault: scanned.actions.iter().any(|a| a.by_vault),
            anchors,
            exits,
            outflows: shielded + transparent,
            expiry,
            raw: raw.to_vec(),
        })
    }
}

/// Finds every transaction that spends vault money, over a run of blocks.
///
/// A vault spend is found two ways, and either is enough:
/// - **by nullifier:** the transaction reveals the nullifier of a note the
///   vault holds — one in the vault's note trees at the start, or one paid
///   to it earlier in the scan. This is the one that cannot be missed: a
///   payment that spends a vault note exactly, with no change, has no
///   output the vault can see;
/// - **by its outgoing viewing key:** an output of the transaction is the
///   vault's own (change, an anchor).
pub struct VaultSpendScan {
    fvk: orchard::keys::FullViewingKey,
    orchard: zyn_custody::notes::NoteStore,
    ironwood: zyn_custody::notes::NoteStore,
    /// Nullifiers of notes paid to the vault during the scan.
    received: std::collections::BTreeSet<[u8; 32]>,
    pub sends: Vec<VaultSend>,
    pub transactions: u64,
}

impl VaultSpendScan {
    /// `orchard` and `ironwood` are the vault's note trees (the node's
    /// `notes-<chain>-<pool>.tree`): the notes the vault held when they were
    /// saved. The scan must start no later than one block past
    /// [`Self::synced_to`], or a note paid in between is not known.
    pub fn new(fvk: orchard::keys::FullViewingKey, orchard: zyn_custody::notes::NoteStore, ironwood: zyn_custody::notes::NoteStore) -> VaultSpendScan {
        VaultSpendScan { fvk, orchard, ironwood, received: Default::default(), sends: Vec::new(), transactions: 0 }
    }

    /// The height both trees are complete to.
    pub fn synced_to(&self) -> Option<u64> {
        Some(self.orchard.synced_to()?.min(self.ironwood.synced_to()?))
    }

    /// Notes the vault held at the start, in both pools.
    pub fn notes_known(&self) -> usize {
        self.orchard.held().count() + self.ironwood.held().count()
    }

    fn is_vault_nullifier(&self, pool: orchard::ValuePool, nf: &orchard::note::Nullifier) -> bool {
        let store = match pool {
            orchard::ValuePool::Orchard => &self.orchard,
            orchard::ValuePool::Ironwood => &self.ironwood,
        };
        self.received.contains(&nf.to_bytes()) || store.holds_nullifier(nf, &self.fvk)
    }

    /// Whether `tx` spends a note of the vault's (one the trees hold, or one
    /// paid to it during the scan).
    pub fn spends_vault(&self, tx: &TxView) -> bool {
        tx.spent.iter().any(|(pool, nf)| self.is_vault_nullifier(*pool, nf))
    }

    /// Take one transaction, in chain order.
    pub fn take(&mut self, tx: TxView) {
        self.transactions += 1;
        let spends = self.spends_vault(&tx);
        for n in &tx.received {
            self.received.insert(n.nullifier(&self.fvk).to_bytes());
        }
        if spends || tx.by_vault {
            let mut display = tx.txid;
            display.reverse();
            self.sends.push(VaultSend {
                height: tx.height,
                txid: hex(&display),
                anchors: tx.anchors,
                exits: tx.exits,
                outflows: tx.outflows,
                expiry: tx.expiry,
                raw: tx.raw,
            });
        }
    }

    /// Read and take one raw transaction; see [`TxView::parse`].
    pub fn take_raw(&mut self, keys: &zyn_custody::shielded::VaultKeys, raw: &[u8], txid: [u8; 32], height: u64) -> Result<(), String> {
        self.take(TxView::parse(keys, raw, txid, height)?);
        Ok(())
    }

    /// Scan `from..=to`, fetching each block's transactions with `block`.
    /// The first block that cannot be read or transaction that does not parse
    /// stops the scan with an error.
    pub fn scan(
        &mut self,
        keys: &zyn_custody::shielded::VaultKeys,
        from: u64,
        to: u64,
        mut block: impl FnMut(u64) -> Result<Vec<([u8; 32], Vec<u8>)>, String>,
    ) -> Result<(), String> {
        if let Some(s) = self.synced_to() {
            if from > s.saturating_add(1) {
                return Err(format!(
                    "the vault note trees stop at height {s} and the scan starts at {from}: a note paid in between would be missed. Scan from {} or use newer trees",
                    s + 1
                ));
            }
        } else {
            return Err("the vault note trees have no synced height".into());
        }
        for height in from..=to {
            for (txid, raw) in block(height).map_err(|e| format!("block {height}: {e}"))? {
                self.take_raw(keys, &raw, txid, height)?;
            }
        }
        Ok(())
    }
}

/// What a vault note-tree snapshot holds, once checked against Zcash.
#[derive(Debug, PartialEq, Eq)]
pub struct TreeCheck {
    pub synced_to: u64,
    pub notes: usize,
    pub held_zat: u64,
}

/// Check restored note trees (`notes-<chain>-<pool>.tree`, from a backup)
/// against Zcash: both stop at the same height, and each tree's root there is
/// the root a Zcash node reports for that pool at that height. A tree that
/// passes is the chain's tree, so the node resumes from it instead of
/// rebuilding from the vault's birth (`boot::open_note_trees` makes the same
/// check at start). What it holds, the vault's own notes, is only as good as
/// the backup: a held note the chain later shows spent is dropped then.
pub fn check_trees(
    orchard: &zyn_custody::notes::NoteStore,
    ironwood: &zyn_custody::notes::NoteStore,
    root_at: impl Fn(u64, orchard::ValuePool) -> Result<[u8; 32], String>,
) -> Result<TreeCheck, String> {
    let (Some(a), Some(b)) = (orchard.synced_to(), ironwood.synced_to()) else {
        return Err("a note tree has no synced height".into());
    };
    if a != b {
        return Err(format!("the Orchard tree stops at {a} and the Ironwood tree at {b}: they are fed together and must stop together"));
    }
    for (pool, store) in [(orchard::ValuePool::Orchard, orchard), (orchard::ValuePool::Ironwood, ironwood)] {
        let want = root_at(a, pool).map_err(|e| format!("the {pool:?} root at {a}: {e}"))?;
        match store.root_bytes() {
            // An empty tree below a pool's activation has no root to compare.
            None if store.appended() == 0 => {}
            Some(r) if r == want => {}
            Some(r) => return Err(format!("the {pool:?} tree's root at {a} is {}, and Zcash says {}: not this chain's tree", hex(&r), hex(&want))),
            None => return Err(format!("the {pool:?} tree has commitments and no root")),
        }
    }
    let held: Vec<&zyn_custody::notes::HeldNote> = orchard.held().chain(ironwood.held()).collect();
    Ok(TreeCheck { synced_to: a, notes: held.len(), held_zat: held.iter().map(|h| h.value()).sum() })
}

/// Vault spends past the base that this history does not explain. Anything
/// here is money the old sequencer moved that the standby does not know
/// about: an anchor whose bundle never reached a mirror, a payment out of the
/// vault that names no exits, or a transaction that names nothing of this
/// history. Promoting over one pays it twice.
///
/// Explained only by what the scan decoded from the transaction itself
/// (review S-2): an anchor memo this history holds, or a ZYX memo naming the
/// exits it pays. A txid the index lists explains nothing — the index is a
/// file anyone with a mirror token can rewrite. A transaction that pays out
/// (outputs the vault's OVK recovers, or transparent outputs) must name its
/// exits, anchor or not: that is how an exit riding the last anchor is seen
/// (review S-1).
pub fn unexplained_sends(chain: u32, sends: &[VaultSend], bundles: &[Bundled]) -> Vec<String> {
    let held: std::collections::BTreeSet<(u64, [u8; 32])> = bundles.iter().map(|b| (b.anchor.checkpoint.epoch, b.anchor.id())).collect();
    let mut out = Vec::new();
    for s in sends {
        let anchors: Vec<&(u32, u64, [u8; 32])> = s.anchors.iter().filter(|(c, _, _)| *c == chain).collect();
        let exits: Vec<&u32> = s.exits.iter().filter(|(c, _)| *c == chain).flat_map(|(_, x)| x).collect();
        for (_, epoch, id) in &anchors {
            if !held.contains(&(*epoch, *id)) {
                out.push(format!("{} at height {}: anchor {} for epoch {epoch}, which this history does not hold", s.txid, s.height, hex(id)));
            }
        }
        if s.outflows > 0 && exits.is_empty() {
            out.push(format!(
                "{} at height {}: it pays {} output(s) out of the vault and names no exits (no ZYX memo) — an exit paid that the ledger cannot match",
                s.txid, s.height, s.outflows
            ));
        } else if anchors.is_empty() && exits.is_empty() {
            out.push(format!("{} at height {}: a vault payment that names no anchor of this history and no exits", s.txid, s.height));
        }
    }
    out
}

/// The exits the promoted state still owes that a vault send in the scan
/// pays (its ZYX memo names them): followed by the new node as payments in
/// flight, to `SettleExit` once buried, instead of paid again (review S-1).
pub fn paid_exits(chain: u32, sends: &[VaultSend], owed: &std::collections::BTreeSet<u32>) -> Vec<crate::object_exit::InFlight> {
    let mut out: Vec<crate::object_exit::InFlight> = Vec::new();
    for s in sends {
        let mut covers: Vec<u32> = s.exits.iter().filter(|(c, _)| *c == chain).flat_map(|(_, x)| x.iter().copied()).filter(|i| owed.contains(i)).collect();
        covers.sort();
        covers.dedup();
        if covers.is_empty() {
            continue;
        }
        out.push(crate::object_exit::InFlight {
            txid: s.txid.clone(),
            covers,
            sent: Some(crate::object_exit::Sent { expiry: u64::from(s.expiry), raw: hex(&s.raw) }),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> SigningKey {
        SigningKey::from_bytes(&[b; 32])
    }

    fn pk(b: u8) -> [u8; 32] {
        key(b).verifying_key().to_bytes()
    }

    fn handoff(term: u64, from: u64, prev: [u8; 32], seq_key: u8, fence: u8) -> Handoff {
        Handoff {
            chain: 7,
            term,
            from_epoch: from,
            base_root: [term as u8; 32],
            base_seq: from * 3,
            anchor_root: [0xAA; 32],
            sequencer: pk(seq_key),
            previous: prev,
            issued_at: 1,
            signer: [0; 32],
            signature: [0; 64],
        }
        .signed(&key(fence))
    }

    #[test]
    fn a_handoff_round_trips_and_its_signature_is_checked() {
        let h = handoff(1, 10, [0; 32], 0x51, 0xF1);
        assert_eq!(Handoff::decode(&h.encode()), Some(h));
        assert!(h.check_signature(&[pk(0xF1)]).is_ok());
        assert!(h.check_signature(&[pk(0xF2)]).is_err(), "only a fence key may sign");
        let mut bent = h;
        bent.from_epoch = 11;
        assert!(bent.check_signature(&[pk(0xF1)]).is_err(), "a changed field breaks the signature");
    }

    #[test]
    fn malformed_records_are_refused_not_panicked_on() {
        let h = handoff(1, 10, [0; 32], 0x51, 0xF1).encode();
        let s = TermSig::sign(7, 1, [3; 32], &key(0x51)).encode();
        for bytes in [vec![], h[..h.len() - 1].to_vec(), [h.clone(), vec![0]].concat(), vec![0xFF; HANDOFF_LEN], b"zyn.handoff.v2".to_vec()] {
            assert!(Handoff::decode(&bytes).is_none(), "{bytes:?}");
        }
        for bytes in [vec![], s[..10].to_vec(), [s.clone(), vec![1]].concat(), vec![0; TERM_SIG_LEN]] {
            assert!(TermSig::decode(&bytes).is_none());
        }
        // Junk the right length with the right domain decodes, and fails to
        // verify rather than panicking.
        let mut j = h.clone();
        j[40] ^= 1;
        let d = Handoff::decode(&j).unwrap();
        assert!(d.check_signature(&[pk(0xF1)]).is_err());
        assert!(Seen::load(Path::new("/nonexistent/zyn-standby")).unwrap().is_empty());
        assert!(parse_keys("zz").is_err());
        assert!(parse_keys(&"00".repeat(31)).is_err());
    }

    #[test]
    fn terms_chain_by_hash_and_refuse_a_second_successor() {
        let mut t = Terms::new(7, vec![pk(0xF1)]);
        let h1 = handoff(1, 10, [0; 32], 0x51, 0xF1);
        assert_eq!(t.accept(h1), Ok(true));
        assert_eq!(t.accept(h1), Ok(false), "the same record again is not news");
        // A different term-1 record: the fence key equivocated.
        let other = handoff(1, 12, [0; 32], 0x52, 0xF1);
        assert!(t.accept(other).unwrap_err().contains("two handoffs"));
        // Term 2 must name term 1's id.
        assert!(t.accept(handoff(2, 20, [9; 32], 0x52, 0xF1)).is_err());
        // And may not start before term 1 did.
        assert!(t.accept(handoff(2, 9, h1.id(), 0x52, 0xF1)).is_err());
        // Skipping a term is refused.
        assert!(t.accept(handoff(3, 30, h1.id(), 0x52, 0xF1)).is_err());
        let h2 = handoff(2, 20, h1.id(), 0x52, 0xF1);
        assert_eq!(t.accept(h2), Ok(true));
        assert_eq!((t.term_at(0), t.term_at(9), t.term_at(10), t.term_at(19), t.term_at(20), t.term_at(u64::MAX)), (0, 0, 1, 1, 2, 2));
        // Another chain's handoff is not this chain's.
        let mut wrong = handoff(1, 10, [0; 32], 0x51, 0xF1);
        wrong.chain = 8;
        assert!(Terms::new(7, vec![pk(0xF1)]).accept(wrong.signed(&key(0xF1))).is_err());
    }

    /// The fork test at the anchor layer: after a handoff, an anchor from the
    /// retired sequencer is refused, signed or not; the new term's is taken.
    #[test]
    fn an_anchor_past_the_handoff_needs_the_new_terms_signature() {
        let mut t = Terms::new(7, vec![pk(0xF1)]);
        t.accept(handoff(1, 10, [0; 32], 0x51, 0xF1)).unwrap();
        let id = [0x42; 32];
        // Before the handoff: term 0, nothing to sign.
        assert!(t.check_anchor(9, &id, None).is_ok());
        // After: unsigned is the retired sequencer still writing.
        assert!(t.check_anchor(10, &id, None).unwrap_err().contains("retired"));
        // Signed by some other key claiming term 1.
        let forged = TermSig::sign(7, 1, id, &key(0x99));
        assert!(t.check_anchor(10, &id, Some(&forged)).is_err());
        // Signed by the right key for a different anchor.
        let elsewhere = TermSig::sign(7, 1, [0x43; 32], &key(0x51));
        assert!(t.check_anchor(10, &id, Some(&elsewhere)).is_err());
        // Signed as the wrong term.
        let term0 = TermSig::sign(7, 0, id, &key(0x51));
        assert!(t.check_anchor(10, &id, Some(&term0)).is_err());
        let good = TermSig::sign(7, 1, id, &key(0x51));
        assert!(t.check_anchor(10, &id, Some(&good)).is_ok());
        assert_eq!(TermSig::decode(&good.encode()), Some(good));
    }

    fn entry(epoch: u64, root: u8, id: u8) -> IndexEntry {
        IndexEntry { epoch, root: [root; 32], anchor_id: [id; 32], txid: "t".into(), height: 1 }
    }

    /// The fork test at the follower layer: once verified, an epoch's anchor
    /// is fixed — a rewritten index is a second history.
    #[test]
    fn a_follower_refuses_a_rewritten_index() {
        let mut s = Seen::default();
        s.record(3, [1; 32], [2; 32]).unwrap();
        s.record(7, [3; 32], [4; 32]).unwrap();
        // Behind is fine.
        assert!(s.check_index(&[entry(3, 1, 2)]).is_ok());
        assert!(s.check_index(&[]).is_ok());
        // The same history, extended, is fine.
        assert!(s.check_index(&[entry(3, 1, 2), entry(7, 3, 4), entry(9, 5, 6)]).is_ok());
        // A different root at a verified epoch is not.
        assert!(s.check_index(&[entry(3, 1, 2), entry(7, 9, 4)]).unwrap_err().contains("second history"));
        // Nor an index that skips a verified epoch to go past it.
        assert!(s.check_index(&[entry(3, 1, 2), entry(8, 5, 6)]).unwrap_err().contains("no longer lists"));
        assert!(s.record(7, [9; 32], [4; 32]).is_err());
        // It survives a restart.
        let dir = std::env::temp_dir().join(format!("zyn-seen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = Seen::path(&dir, 7);
        s.save(&p).unwrap();
        assert_eq!(Seen::load(&p).unwrap(), s);
        std::fs::write(&p, "3 nothex\n").unwrap();
        assert!(Seen::load(&p).is_err(), "a damaged memory is an error, not a fresh start");
    }

    #[test]
    fn a_later_handoff_on_any_mirror_fences_and_silence_does_not_renew() {
        let mut t = Terms::new(7, vec![pk(0xF1)]);
        let h1 = handoff(1, 10, [0; 32], 0x51, 0xF1);
        // Term 0, both mirrors answer, nothing there: clear.
        assert_eq!(judge(&t, &[MirrorAnswer::Absent, MirrorAnswer::Absent], 2), FenceView::Clear);
        // One mirror down and the quorum is both: unknown.
        assert!(matches!(judge(&t, &[MirrorAnswer::Absent, MirrorAnswer::Unreachable("x".into())], 2), FenceView::Unknown(_)));
        // A handoff on either one fences, whatever the other says.
        assert_eq!(judge(&t, &[MirrorAnswer::Unreachable("x".into()), MirrorAnswer::Found(h1.encode())], 2), FenceView::Fenced(h1));
        // A forged handoff fences nothing.
        let forged = handoff(1, 10, [0; 32], 0x51, 0xF9);
        // A 200 that is not a valid handoff is no answer at all: never a
        // fence, and never the all-clear that renews the lease.
        assert!(matches!(judge(&t, &[MirrorAnswer::Found(forged.encode())], 1), FenceView::Unknown(_)));
        assert!(matches!(judge(&t, &[MirrorAnswer::Found(b"junk".to_vec())], 1), FenceView::Unknown(_)));
        assert!(matches!(judge(&t, &[MirrorAnswer::Found(Vec::new())], 1), FenceView::Unknown(_)));
        assert!(matches!(judge(&t, &[MirrorAnswer::Absent, MirrorAnswer::Found(b"junk".to_vec())], 2), FenceView::Unknown(_)));
        // With a quorum below the mirror count, the others can still clear it.
        assert_eq!(judge(&t, &[MirrorAnswer::Absent, MirrorAnswer::Found(b"junk".to_vec())], 1), FenceView::Clear);
        // The term-1 sequencer is not fenced by its own handoff, and a
        // mirror serving that where term 2's belongs is not a clear answer.
        t.accept(h1).unwrap();
        assert!(matches!(judge(&t, &[MirrorAnswer::Found(h1.encode())], 1), FenceView::Unknown(_)));
        assert_eq!(judge(&t, &[MirrorAnswer::Absent], 1), FenceView::Clear);
    }

    #[test]
    fn the_lease_runs_from_the_start_of_the_last_clear_check() {
        let t0 = Stamp::now();
        let at = |secs: u64| Stamp {
            mono: t0.mono + std::time::Duration::from_secs(secs),
            boot: t0.boot.map(|b| b + std::time::Duration::from_secs(secs)),
            wall: t0.wall + std::time::Duration::from_secs(secs),
        };
        let mut l = Lease::new(10);
        assert!(!l.held(t0), "no check yet: no lease");
        l.renew(t0);
        assert!(l.held(at(9)));
        assert!(!l.held(at(10)));
        // A slower, older check finishing late does not move it back.
        l.renew(at(5));
        l.renew(at(1));
        assert!(l.held(at(14)));
        assert!(Lease::new(0).held(t0), "0 turns the lease off");
    }

    /// Review S-7: a host suspended (or a VM paused) for longer than the
    /// lease wakes without it. `Instant` stood still; the clock that counts
    /// sleep and the wall clock did not. A wall clock stepped back gives
    /// nothing back.
    #[test]
    fn a_lease_does_not_survive_a_suspend() {
        let t0 = Stamp::now();
        assert!(cfg!(not(any(target_os = "linux", target_os = "macos"))) || t0.boot.is_some(), "this platform has a clock that counts sleep");
        let mut l = Lease::new(120);
        l.renew(t0);
        let woke = Stamp {
            mono: t0.mono + std::time::Duration::from_secs(1),
            boot: t0.boot.map(|b| b + std::time::Duration::from_secs(900)),
            wall: t0.wall + std::time::Duration::from_secs(900),
        };
        assert!(!l.held(woke), "slept 15 minutes on a 2-minute lease");
        // No boot clock, only the wall clock moved: still gone.
        let wall_only = Stamp { mono: woke.mono, boot: None, wall: woke.wall };
        assert!(!l.held(wall_only));
        // The wall clock stepped back an hour: the lease is not longer.
        let back = Stamp { mono: t0.mono + std::time::Duration::from_secs(130), boot: t0.boot.map(|b| b + std::time::Duration::from_secs(130)), wall: t0.wall.saturating_sub(std::time::Duration::from_secs(3600)) };
        assert!(!l.held(back));
        // A real reading a moment later still holds it.
        assert!(l.held(Stamp::now()));
    }

    /// Review S-8: the promotion waits the longest lease a node may hold,
    /// not its own setting; mainnet's cap is fixed.
    #[test]
    fn a_promotion_waits_the_cap_not_its_own_setting() {
        assert_eq!(max_lease(26460).unwrap(), MAX_LEASE_SECS);
        assert_eq!(promotion_wait(26460).unwrap(), MAX_LEASE_SECS);
        assert!(promotion_wait(7).unwrap() >= MAX_CHECK_SECS);
    }

    fn send(txid: &str, anchors: Vec<(u32, u64, [u8; 32])>, exits: Vec<(u32, Vec<u32>)>, outflows: usize) -> VaultSend {
        VaultSend { height: 5, txid: txid.into(), anchors, exits, outflows, expiry: 77, raw: vec![1, 2, 3] }
    }

    /// Review S-1 and S-2, as regression tests: a vault send is explained
    /// only by what its own transaction says. The last anchor's transaction
    /// that also paid an exit is seen paying it (and handed to the new node
    /// to follow); a payment out with no ZYX memo stops the promotion, even
    /// riding an anchor this history holds; and a txid the index lists
    /// explains nothing.
    #[test]
    fn a_vault_send_the_history_does_not_hold_stops_a_promotion() {
        let anchor = Anchor { checkpoint: Checkpoint { epoch: 3, ..Default::default() }, previous_root: [0; 32], epochs: 1, actions: 1 };
        let id = anchor.id();
        let b = Bundled {
            entry: IndexEntry { epoch: 3, root: [0; 32], anchor_id: id, txid: "aa".into(), height: 5 },
            anchor,
            certificate: Certificate::new([1; 32]),
            term_sig: None,
            journals: vec![],
            files: vec![],
        };
        let rider = send("t1", vec![(7, 3, id)], vec![(7, vec![0, 4])], 2);
        assert!(unexplained_sends(7, std::slice::from_ref(&rider), std::slice::from_ref(&b)).is_empty());
        let owed: std::collections::BTreeSet<u32> = [0u32, 9].into_iter().collect();
        let follow = paid_exits(7, std::slice::from_ref(&rider), &owed);
        assert_eq!(follow.len(), 1);
        assert_eq!((follow[0].txid.as_str(), follow[0].covers.clone()), ("t1", vec![0]), "exit 4 is settled already; 0 is followed");
        assert_eq!(follow[0].sent, Some(crate::object_exit::Sent { expiry: 77, raw: "010203".into() }));
        let sends = vec![
            send("bb", vec![], vec![], 0),
            send("cc", vec![(7, 9, [2; 32]), (8, 1, [3; 32])], vec![], 0),
            // The index's txid for epoch 3, with nothing of its own to say.
            send("aa", vec![], vec![], 1),
            // A rider on a held anchor, paid without naming its exit.
            send("t5", vec![(7, 3, id)], vec![], 2),
        ];
        let found = unexplained_sends(7, &sends, &[b]);
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found[0].contains("names no anchor of this history and no exits"));
        assert!(found[1].contains("epoch 9"));
        assert!(found[2].starts_with("aa") && found[2].contains("names no exits"));
        assert!(found[3].starts_with("t5") && found[3].contains("names no exits"));
        // Another chain's exits are not this chain's.
        assert!(paid_exits(8, &[rider], &owed).is_empty());
    }

    /// Review S-2, replica side: what a follower verified includes the txid
    /// and height; an index that rewrites either is a second history.
    #[test]
    fn a_rewritten_txid_or_height_is_a_second_history() {
        let e = |epoch: u64, root: u8, txid: &str, height: u64| IndexEntry { epoch, root: [root; 32], anchor_id: [root; 32], txid: txid.into(), height };
        let honest = vec![e(10, 1, &"aa".repeat(32), 3_600_000), e(20, 2, &"bb".repeat(32), 3_610_000)];
        let mut seen = Seen::default();
        for h in &honest {
            seen.record_on(h.epoch, h.root, h.anchor_id, Some((&h.txid, h.height))).unwrap();
        }
        assert!(seen.check_index(&honest).is_ok());
        let forged = vec![honest[0].clone(), e(20, 2, &"cc".repeat(32), 3_609_999)];
        assert!(seen.check_index(&forged).unwrap_err().contains("second history"));
        let shifted = vec![honest[0].clone(), e(20, 2, &"bb".repeat(32), 3_610_012)];
        assert!(seen.check_index(&shifted).is_err());
        assert!(seen.record_on(20, [2; 32], [2; 32], Some((&"cc".repeat(32), 3_610_000))).is_err());
        // Round trip, and an old three-field file still loads.
        let d = std::env::temp_dir().join(format!("zyn-seen-{}-{}", std::process::id(), rand::random::<u32>()));
        let p = d.join("chain-7.seen");
        seen.save(&p).unwrap();
        assert_eq!(Seen::load(&p).unwrap(), seen);
        std::fs::write(&p, format!("10 {} {}\n", hex(&[1; 32]), hex(&[1; 32]))).unwrap();
        assert_eq!(Seen::load(&p).unwrap().len(), 1);
        std::fs::write(&p, format!("10 {} {} zz five\n", hex(&[1; 32]), hex(&[1; 32]))).unwrap();
        assert!(Seen::load(&p).is_err());
        std::fs::write(&p, format!("10 {} {} zz\n", hex(&[1; 32]), hex(&[1; 32]))).unwrap();
        assert!(Seen::load(&p).is_err());
        // Never shorter: the kept index is everything verified.
        assert_eq!(seen.as_index(&[]).len(), 2);
        assert_eq!(seen.as_index(&[])[1].txid, "bb".repeat(32));
    }

    /// A vault note held in a fresh tree, as the node's note store keeps it.
    fn vault_with_note(fvk: &orchard::keys::FullViewingKey, zat: u64, seed: u8) -> (zyn_custody::notes::NoteStore, orchard::Note) {
        use orchard::note::{ExtractedNoteCommitment, Nullifier, RandomSeed, Rho};
        let recipient = fvk.address_at(0u32, orchard::keys::Scope::External);
        // Not every byte string is a valid seed for a note; take the first
        // that is, from `seed` on.
        let note = (seed..=u8::MAX)
            .find_map(|b| {
                let rho: Option<Rho> = Rho::from_bytes(&Nullifier::from_bytes(&[b & 0x3F; 32]).into_option()?.to_bytes()).into();
                let rho = rho?;
                let rseed: Option<RandomSeed> = RandomSeed::from_bytes([b; 32], &rho).into();
                orchard::Note::from_parts(recipient, orchard::value::NoteValue::from_raw(zat), rho, rseed?, orchard::note::NoteVersion::V2).into_option()
            })
            .unwrap();
        let mut store = zyn_custody::notes::NoteStore::empty_at(99);
        store.begin_block(100);
        let pos = store.append(&ExtractedNoteCommitment::from(note.commitment()), true).unwrap();
        store.hold(note, pos, 100, [seed; 32]);
        store.finish_block(100);
        (store, note)
    }

    fn view(txid: u8, height: u64, spent: Vec<orchard::note::Nullifier>, received: Vec<orchard::Note>, by_vault: bool) -> TxView {
        TxView { txid: [txid; 32], height, spent: spent.into_iter().map(|n| (orchard::ValuePool::Orchard, n)).collect(), received, by_vault, anchors: vec![], exits: vec![], outflows: 0, expiry: 0, raw: vec![] }
    }

    /// The case the old scan missed: the vault pays one note out exactly, so
    /// the transaction has no change and no output the vault can see. Its
    /// nullifier is the vault's, and that is enough.
    #[test]
    fn an_exact_vault_spend_with_no_change_stops_a_promotion() {
        let keys = zyn_custody::shielded::VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let fvk = keys.fvk().clone();
        let (store, note) = vault_with_note(&fvk, 50_000, 3);
        let mut scan = VaultSpendScan::new(fvk.clone(), store, zyn_custody::notes::NoteStore::empty_at(100));
        assert_eq!(scan.notes_known(), 1);
        // A stranger's transaction: someone else's nullifier, nothing ours.
        let stranger = orchard::note::Nullifier::from_bytes(&[0x22; 32]).unwrap();
        scan.take(view(1, 101, vec![stranger], vec![], false));
        assert!(scan.sends.is_empty(), "a stranger's spend is not the vault's");
        // The exact spend: the held note's nullifier, no output to the vault.
        scan.take(view(2, 102, vec![note.nullifier(&fvk)], vec![], false));
        assert_eq!(scan.sends.len(), 1, "found by its nullifier alone");
        let found = unexplained_sends(7, &scan.sends, &[]);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("names no anchor of this history and no exits"), "{found:?}");

        // A note paid to the vault during the scan, then spent exactly: the
        // second transaction is found too.
        let (_, later) = vault_with_note(&fvk, 9_000, 8);
        let mut scan = VaultSpendScan::new(fvk.clone(), zyn_custody::notes::NoteStore::empty_at(100), zyn_custody::notes::NoteStore::empty_at(100));
        scan.take(view(3, 101, vec![stranger], vec![later], false));
        assert!(scan.sends.is_empty(), "a deposit is not a send");
        scan.take(view(4, 103, vec![later.nullifier(&fvk)], vec![], false));
        assert_eq!(scan.sends.len(), 1);
        assert_eq!(scan.sends[0].height, 103);
    }

    /// Fail closed: a transaction in range that does not parse stops the scan
    /// (and the promotion) instead of being skipped. So does a block that
    /// cannot be read, and trees that stop before the scan begins.
    #[test]
    fn a_transaction_that_does_not_parse_aborts_the_scan() {
        let keys = zyn_custody::shielded::VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let fvk = keys.fvk().clone();
        let fresh = || VaultSpendScan::new(fvk.clone(), zyn_custody::notes::NoteStore::empty_at(100), zyn_custody::notes::NoteStore::empty_at(100));
        for junk in [&b""[..], &b"junk"[..], &[0xFF; 9][..], &[0x05, 0, 0, 0x80, 0x0A, 0x27, 0xA7, 0x26][..]] {
            let e = fresh().take_raw(&keys, junk, [9; 32], 101).unwrap_err();
            assert!(e.contains("does not parse"), "{e}");
        }
        let e = fresh()
            .scan(&keys, 101, 103, |h| Ok(if h == 102 { vec![([1; 32], b"not a transaction".to_vec())] } else { vec![] }))
            .unwrap_err();
        assert!(e.contains("height 102") && e.contains("does not parse"), "{e}");
        let e = fresh().scan(&keys, 101, 101, |_| Err("the node did not answer".into())).unwrap_err();
        assert!(e.contains("block 101"), "{e}");
        let e = fresh().scan(&keys, 150, 160, |_| Ok(vec![])).unwrap_err();
        assert!(e.contains("would be missed"), "{e}");
        fresh().scan(&keys, 101, 110, |_| Ok(vec![])).unwrap();
    }

    /// A follower that cannot get the latest handoff from the mirrors must
    /// not fall back to an earlier term: the pin in its own configuration
    /// says which term it must hold.
    #[test]
    fn a_pinned_term_must_be_held_and_match() {
        let h1 = handoff(1, 10, [0; 32], 0x51, 0xF1);
        let pin = TermPin::of(&h1);
        assert_eq!(TermPin::parse(&pin.render()).unwrap(), Some(pin));
        assert_eq!(TermPin::parse("").unwrap(), None);
        for bad in ["1", "x:00", "0:".to_string().as_str(), "1:abc", "-1:00", &format!("0:{}", hex(&[1; 32])), "1:\u{e9}"] {
            assert!(TermPin::parse(bad).is_err(), "{bad:?}");
        }
        let mut t = Terms::new(7, vec![pk(0xF1)]);
        let e = pin.check(&t).unwrap_err();
        assert!(e.contains("holds term 0"), "{e}");
        t.accept(h1).unwrap();
        pin.check(&t).unwrap();
        let other = TermPin { term: 1, id: [9; 32] };
        assert!(other.check(&t).unwrap_err().contains("second history"));
        // A later term held is fine as long as the pinned one matches.
        let h2 = handoff(2, 20, h1.id(), 0x52, 0xF1);
        t.accept(h2).unwrap();
        pin.check(&t).unwrap();
    }

    /// Restored trees are checked against Zcash's roots before anything
    /// resumes from them.
    #[test]
    fn restored_note_trees_must_have_zcashs_root() {
        let keys = zyn_custody::shielded::VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let (store, _) = vault_with_note(keys.fvk(), 50_000, 3);
        let root = store.root_bytes().unwrap();
        let empty = zyn_custody::notes::NoteStore::empty_at(100);
        let empty_root = empty.root_bytes().unwrap_or([0; 32]);
        let good = |_: u64, p: orchard::ValuePool| Ok(if p == orchard::ValuePool::Orchard { root } else { empty_root });
        let c = check_trees(&store, &empty, good).unwrap();
        assert_eq!(c, TreeCheck { synced_to: 100, notes: 1, held_zat: 50_000 });
        let e = check_trees(&store, &empty, |_, _| Ok([9; 32])).unwrap_err();
        assert!(e.contains("not this chain's tree"), "{e}");
        let e = check_trees(&store, &zyn_custody::notes::NoteStore::empty_at(90), good).unwrap_err();
        assert!(e.contains("must stop together"), "{e}");
        let e = check_trees(&store, &empty, |_, _| Err("no answer".into())).unwrap_err();
        assert!(e.contains("no answer"), "{e}");
        assert!(check_trees(&zyn_custody::notes::NoteStore::new(), &empty, good).is_err());
    }
}
