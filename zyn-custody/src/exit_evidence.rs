//! What ties a payout to the ledger (CU-1 round 2): every outflow of an exit
//! payment must be an exit the **sealed, anchored** ledger recorded, as a
//! replica the custodian trusts verified it — never the coordinator's word.
//!
//! # The source of truth: replica attestations
//!
//! `zyn-object-replica` replays every published intent from genesis, checks
//! each anchor's root on Zcash, and refuses a second history. After each pass
//! it signs an [`Attestation`] with its own key: the chain, the newest anchor
//! it verified (epoch, root, id), whether that anchor was checked on Zcash,
//! and the Merkle root and count of one [`leaf`] per **unpaid ZEC exit** in
//! the state at that anchor. A leaf is a hash of the exit's index, amount and
//! destination commitment, so nothing reveals where anyone's money goes.
//!
//! The attestation is a fixed size whatever the queue (review M5): the
//! replica publishes the leaves beside it ([`Leaves`]), the coordinator
//! proves each exit it pays against the signed root ([`Proof`]), and a
//! request carries only those proofs. A thousand never-revealed exits cost a
//! request nothing.
//!
//! A custodian trusts the replica keys in `ZYN_CUSTODY_REPLICA_KEYS` and
//! needs `ZYN_CUSTODY_REPLICA_QUORUM` of them (default 1) to name the same
//! leaf. Attestations travel in the spend request (the coordinator fetches
//! them from the mirrors the replicas publish to) or from local files the
//! custodian host's own replica writes (`ZYN_CUSTODY_ATTESTATIONS`); where
//! they came from does not matter, because each is checked by signature.
//!
//! # Fail closed
//!
//! An attestation older than `ZYN_CUSTODY_ATTEST_MAX_AGE_SECS`, for another
//! chain, by an untrusted key, unchecked on Zcash (when required), or that
//! does not verify is not counted. An exit not yet in an attested state — the
//! replica behind, down, or the exit not anchored yet — is refused, and so is
//! a payout whose amounts, destinations or fee shares do not match the
//! exits it names.
//!
//! # Wire
//!
//! The evidence section of a spend request ([`Evidence::encode`]):
//!
//! ```text
//! attestation count u16 ‖ (len u32 ‖ attestation)*
//! claim count u16 ‖ (index u32 ‖ amount u64 ‖ salt[32] ‖ to)*
//!   to = 0 ‖ raw address[43]  |  1 ‖ script len u16 ‖ script
//! proof count u16 ‖ (claim u16 ‖ leaves root[32] ‖ leaf index u32 ‖ n u8 ‖ sibling[32]*n)*
//! anchor u8 (0|1) ‖ if 1: lineage count u16 ‖ (len u32 ‖ anchor.bin ‖ len u32 ‖ sequencer.bin (0 = none))*
//!                         ‖ handoff count u16 ‖ (len u32 ‖ term-<n>.bin)*
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::Digest;

use crate::spend_policy::{Outflow, Refusal, To};

pub const ATTEST_DOMAIN: &[u8] = b"zyn.exits.attest.v2";
pub const LEAF_DOMAIN: &[u8] = b"zyn.exit.leaf.v1";
pub const MAX_ATTESTATIONS: usize = 16;
/// Unpaid exits a leaves file may hold (32 MiB of leaves): far above any
/// real queue. The attestation itself does not grow with them.
pub const MAX_LEAVES: usize = 1 << 20;
/// The longest inclusion proof (a tree of up to 2^40 leaves).
pub const MAX_PATH: usize = 40;
/// An encoded attestation is this long.
pub const ATTEST_LEN: usize = 19 + 4 + 8 + 32 + 32 + 1 + 8 + 32 + 4 + 32 + 64;
pub const MAX_CLAIMS: usize = 64;
pub const MAX_LINEAGE: usize = 512;
pub const MAX_HANDOFFS: usize = 256;
const MAX_PIECE: usize = 16 << 10;

/// One unpaid exit as an attestation lists it.
pub fn leaf(chain: u32, index: u32, amount_zat: u64, destination: &[u8; 32]) -> [u8; 32] {
    let mut h = sha2::Sha256::new();
    h.update(LEAF_DOMAIN);
    h.update(chain.to_be_bytes());
    h.update(index.to_be_bytes());
    h.update(amount_zat.to_be_bytes());
    h.update(destination);
    h.finalize().into()
}

/// The ledger's destination commitment for a payment to `to` with `salt`:
/// `keccak(kind ‖ address ‖ salt)` — kind 0 P2PKH, 1 P2SH (20 bytes), 2 an
/// Orchard/Ironwood receiver (43 bytes). The same as
/// `zynzapd::settle::zcash_commitment`, which a test there keeps equal.
pub fn commitment(to: &To, salt: &[u8; 32]) -> Option<[u8; 32]> {
    use zcash_transparent::address::TransparentAddress as T;
    match to {
        To::Shielded(raw) => Some(zyn_vm::eip712::keccak(&[&[2u8], &raw[..], &salt[..]])),
        To::Transparent(script) => match crate::spend_request::standard_address(script)? {
            T::PublicKeyHash(h) => Some(zyn_vm::eip712::keccak(&[&[0u8], &h[..], &salt[..]])),
            T::ScriptHash(h) => Some(zyn_vm::eip712::keccak(&[&[1u8], &h[..], &salt[..]])),
        },
    }
}

fn tree_leaf(l: &[u8; 32]) -> [u8; 32] {
    let mut h = sha2::Sha256::new();
    h.update([0u8]);
    h.update(l);
    h.finalize().into()
}

fn tree_node(a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mut h = sha2::Sha256::new();
    h.update([1u8]);
    h.update(a);
    h.update(b);
    h.finalize().into()
}

/// The largest power of two below `n` (n ≥ 2).
fn split(n: usize) -> usize {
    let mut k = 1;
    while k * 2 < n {
        k *= 2;
    }
    k
}

/// RFC 9162's Merkle tree hash over already-hashed leaves.
fn mth(h: &[[u8; 32]]) -> [u8; 32] {
    match h.len() {
        0 => sha2::Sha256::digest(b"zyn.exits.tree.empty.v1").into(),
        1 => h[0],
        n => {
            let k = split(n);
            tree_node(&mth(&h[..k]), &mth(&h[k..]))
        }
    }
}

/// RFC 9162's inclusion path for leaf `m`, nearest sibling first.
fn path(m: usize, h: &[[u8; 32]]) -> Vec<[u8; 32]> {
    if h.len() <= 1 {
        return Vec::new();
    }
    let k = split(h.len());
    if m < k {
        let mut p = path(m, &h[..k]);
        p.push(mth(&h[k..]));
        p
    } else {
        let mut p = path(m - k, &h[k..]);
        p.push(mth(&h[..k]));
        p
    }
}

/// Whether `leaf` is leaf `index` of a tree of `size` leaves with `root`
/// (RFC 9162 §2.1.3.2).
pub fn verify_inclusion(leaf: &[u8; 32], index: u32, size: u32, siblings: &[[u8; 32]], root: &[u8; 32]) -> bool {
    if index >= size || siblings.len() > MAX_PATH {
        return false;
    }
    let (mut f, mut n) = (u64::from(index), u64::from(size) - 1);
    let mut r = tree_leaf(leaf);
    for p in siblings {
        if n == 0 {
            return false;
        }
        if f & 1 == 1 || f == n {
            r = tree_node(p, &r);
            if f & 1 == 0 {
                while f & 1 == 0 && f != 0 {
                    f >>= 1;
                    n >>= 1;
                }
            }
        } else {
            r = tree_node(&r, p);
        }
        f >>= 1;
        n >>= 1;
    }
    n == 0 && r == *root
}

/// The leaves an attestation commits to, sorted and distinct: what a replica
/// publishes beside it (`<key>.leaves`, 32 bytes each) and what a
/// coordinator proves exits from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Leaves(Vec<[u8; 32]>);

impl Leaves {
    pub fn new(mut v: Vec<[u8; 32]>) -> Leaves {
        v.sort();
        v.dedup();
        Leaves(v)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains(&self, l: &[u8; 32]) -> bool {
        self.0.binary_search(l).is_ok()
    }

    pub fn root(&self) -> [u8; 32] {
        mth(&self.0.iter().map(tree_leaf).collect::<Vec<_>>())
    }

    /// The proof that `l` is a leaf, for claim `claim` of a request.
    pub fn prove(&self, l: &[u8; 32], claim: u16) -> Option<Proof> {
        let i = self.0.binary_search(l).ok()?;
        let hashed: Vec<[u8; 32]> = self.0.iter().map(tree_leaf).collect();
        Some(Proof { claim, root: mth(&hashed), index: i as u32, path: path(i, &hashed) })
    }

    pub fn encode(&self) -> Vec<u8> {
        self.0.concat()
    }

    /// Strict: a whole number of leaves, sorted and distinct, at most
    /// [`MAX_LEAVES`].
    pub fn decode(b: &[u8]) -> Result<Leaves, String> {
        if b.len() % 32 != 0 || b.len() / 32 > MAX_LEAVES {
            return Err("not a leaves file".into());
        }
        let v: Vec<[u8; 32]> = b.chunks_exact(32).map(|c| c.try_into().expect("32")).collect();
        if v.windows(2).any(|w| w[0] >= w[1]) {
            return Err("a leaves file's leaves are not sorted and distinct".into());
        }
        Ok(Leaves(v))
    }
}

/// An exit's place under one attestation's root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proof {
    /// Which claim of the request it is for.
    pub claim: u16,
    /// The attestation's `leaves_root` it is against.
    pub root: [u8; 32],
    pub index: u32,
    pub path: Vec<[u8; 32]>,
}

/// A replica's signed statement of the exits its verified state owes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attestation {
    pub chain: u32,
    /// The newest anchor the replica verified.
    pub epoch: u64,
    pub root: [u8; 32],
    pub anchor_id: [u8; 32],
    /// Whether that anchor's root was checked on Zcash, not only replayed.
    pub zcash_checked: bool,
    pub signed_at: u64,
    pub key: [u8; 32],
    /// How many unpaid exits, and the Merkle root of their [`Leaves`].
    pub leaf_count: u32,
    pub leaves_root: [u8; 32],
    pub signature: [u8; 64],
}

impl Attestation {
    fn body(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(ATTEST_LEN);
        b.extend_from_slice(ATTEST_DOMAIN);
        b.extend_from_slice(&self.chain.to_be_bytes());
        b.extend_from_slice(&self.epoch.to_be_bytes());
        b.extend_from_slice(&self.root);
        b.extend_from_slice(&self.anchor_id);
        b.push(u8::from(self.zcash_checked));
        b.extend_from_slice(&self.signed_at.to_be_bytes());
        b.extend_from_slice(&self.key);
        b.extend_from_slice(&self.leaf_count.to_be_bytes());
        b.extend_from_slice(&self.leaves_root);
        b
    }

    /// Sign a statement (the replica's side). Leaves are sorted and deduplicated.
    #[allow(clippy::too_many_arguments)]
    pub fn sign(
        chain: u32,
        epoch: u64,
        root: [u8; 32],
        anchor_id: [u8; 32],
        zcash_checked: bool,
        signed_at: u64,
        leaves: Vec<[u8; 32]>,
        key: &SigningKey,
    ) -> Attestation {
        let leaves = Leaves::new(leaves);
        let mut a = Attestation {
            chain,
            epoch,
            root,
            anchor_id,
            zcash_checked,
            signed_at,
            key: key.verifying_key().to_bytes(),
            leaf_count: leaves.len().min(u32::MAX as usize) as u32,
            leaves_root: leaves.root(),
            signature: [0; 64],
        };
        a.signature = key.sign(&a.body()).to_bytes();
        a
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut b = self.body();
        b.extend_from_slice(&self.signature);
        b
    }

    /// Strict: exactly [`ATTEST_LEN`] bytes.
    pub fn decode(b: &[u8]) -> Result<Attestation, String> {
        let d = ATTEST_DOMAIN.len();
        if b.len() != ATTEST_LEN || &b[..d] != ATTEST_DOMAIN {
            return Err("not an exit attestation (v2)".into());
        }
        let u32_at = |p: usize| u32::from_be_bytes(b[p..p + 4].try_into().expect("4"));
        let u64_at = |p: usize| u64::from_be_bytes(b[p..p + 8].try_into().expect("8"));
        let a32 = |p: usize| -> [u8; 32] { b[p..p + 32].try_into().expect("32") };
        let mut p = d;
        let chain = u32_at(p);
        p += 4;
        let epoch = u64_at(p);
        p += 8;
        let root = a32(p);
        p += 32;
        let anchor_id = a32(p);
        p += 32;
        let zcash_checked = match b[p] {
            0 => false,
            1 => true,
            _ => return Err("attestation flag is neither 0 nor 1".into()),
        };
        p += 1;
        let signed_at = u64_at(p);
        p += 8;
        let key = a32(p);
        p += 32;
        let leaf_count = u32_at(p);
        p += 4;
        let leaves_root = a32(p);
        p += 32;
        let signature: [u8; 64] = b[p..p + 64].try_into().expect("64");
        Ok(Attestation { chain, epoch, root, anchor_id, zcash_checked, signed_at, key, leaf_count, leaves_root, signature })
    }

    /// Whether `leaves` are exactly the ones this attestation commits to.
    pub fn commits_to(&self, leaves: &Leaves) -> bool {
        leaves.len() == self.leaf_count as usize && leaves.root() == self.leaves_root
    }

    pub fn verify_signature(&self) -> bool {
        let Ok(k) = VerifyingKey::from_bytes(&self.key) else { return false };
        k.verify(&self.body(), &Signature::from_bytes(&self.signature)).is_ok()
    }
}

/// One payment's claim: the exit it pays, by index, with its gross amount
/// and the salt that opens its destination commitment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub index: u32,
    /// The exit's amount; the payment is this less its fee share.
    pub amount: u64,
    pub salt: [u8; 32],
    pub to: To,
}

/// Anchors from the custodian's base to the one this transaction carries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnchorEvidence {
    /// `(anchor.bin, sequencer.bin or empty)`, oldest first; the last is the
    /// anchor this transaction carries.
    pub lineage: Vec<(Vec<u8>, Vec<u8>)>,
    /// Sequencer handoffs (`term-<n>.bin`), any order.
    pub handoffs: Vec<Vec<u8>>,
}

/// The evidence section of a spend request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Evidence {
    pub attestations: Vec<Vec<u8>>,
    pub claims: Vec<Claim>,
    /// Each claim's place under the attestations' roots.
    pub proofs: Vec<Proof>,
    pub anchor: Option<AnchorEvidence>,
}

struct R<'a> {
    b: &'a [u8],
    p: usize,
}
impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.p.checked_add(n).ok_or("evidence truncated")?;
        let s = self.b.get(self.p..end).ok_or("the evidence ends early")?;
        self.p = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<usize, String> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().map_err(|_| "u16")?) as usize)
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().map_err(|_| "u32")?))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().map_err(|_| "u64")?))
    }
    fn piece(&mut self, max: usize, what: &str) -> Result<Vec<u8>, String> {
        let n = self.u32()? as usize;
        if n > max {
            return Err(format!("a {}-byte {} is longer than {}", n, what, max));
        }
        Ok(self.take(n)?.to_vec())
    }
    fn count(&mut self, max: usize, what: &str) -> Result<usize, String> {
        let n = self.u16()?;
        if n > max {
            return Err(format!("{} {} is more than the {} evidence may carry", n, what, max));
        }
        Ok(n)
    }
}

fn put_piece(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_be_bytes());
    out.extend_from_slice(b);
}

impl Evidence {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(self.attestations.len() as u16).to_be_bytes());
        for a in &self.attestations {
            put_piece(&mut out, a);
        }
        out.extend_from_slice(&(self.claims.len() as u16).to_be_bytes());
        for c in &self.claims {
            out.extend_from_slice(&c.index.to_be_bytes());
            out.extend_from_slice(&c.amount.to_be_bytes());
            out.extend_from_slice(&c.salt);
            match &c.to {
                To::Shielded(raw) => {
                    out.push(0);
                    out.extend_from_slice(raw);
                }
                To::Transparent(s) => {
                    out.push(1);
                    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
                    out.extend_from_slice(s);
                }
            }
        }
        out.extend_from_slice(&(self.proofs.len() as u16).to_be_bytes());
        for p in &self.proofs {
            out.extend_from_slice(&p.claim.to_be_bytes());
            out.extend_from_slice(&p.root);
            out.extend_from_slice(&p.index.to_be_bytes());
            out.push(p.path.len() as u8);
            for s in &p.path {
                out.extend_from_slice(s);
            }
        }
        match &self.anchor {
            None => out.push(0),
            Some(a) => {
                out.push(1);
                out.extend_from_slice(&(a.lineage.len() as u16).to_be_bytes());
                for (anchor, sig) in &a.lineage {
                    put_piece(&mut out, anchor);
                    put_piece(&mut out, sig);
                }
                out.extend_from_slice(&(a.handoffs.len() as u16).to_be_bytes());
                for h in &a.handoffs {
                    put_piece(&mut out, h);
                }
            }
        }
        out
    }

    pub fn decode(b: &[u8]) -> Result<Evidence, String> {
        let mut r = R { b, p: 0 };
        let n = r.count(MAX_ATTESTATIONS, "attestations")?;
        let mut attestations = Vec::with_capacity(n);
        for _ in 0..n {
            attestations.push(r.piece(ATTEST_LEN, "attestation")?);
        }
        let n = r.count(MAX_CLAIMS, "exit claims")?;
        let mut claims = Vec::with_capacity(n);
        for _ in 0..n {
            let index = r.u32()?;
            let amount = r.u64()?;
            let salt: [u8; 32] = r.take(32)?.try_into().map_err(|_| "salt")?;
            let to = match r.u8()? {
                0 => To::Shielded(r.take(43)?.try_into().map_err(|_| "address")?),
                1 => {
                    let len = r.u16()?;
                    if len > crate::spend_request::MAX_SCRIPT {
                        return Err("a claim's script is too long".into());
                    }
                    To::Transparent(r.take(len)?.to_vec())
                }
                t => return Err(format!("a claim's destination tag {} is neither 0 nor 1", t)),
            };
            claims.push(Claim { index, amount, salt, to });
        }
        let n = r.count(MAX_CLAIMS * MAX_ATTESTATIONS, "proofs")?;
        let mut proofs = Vec::with_capacity(n);
        for _ in 0..n {
            let claim = r.u16()? as u16;
            let root: [u8; 32] = r.take(32)?.try_into().map_err(|_| "root")?;
            let index = r.u32()?;
            let len = r.u8()? as usize;
            if len > MAX_PATH {
                return Err(format!("a proof of {} siblings is longer than {}", len, MAX_PATH));
            }
            let mut path = Vec::with_capacity(len);
            for _ in 0..len {
                path.push(r.take(32)?.try_into().map_err(|_| "sibling")?);
            }
            proofs.push(Proof { claim, root, index, path });
        }
        let anchor = match r.u8()? {
            0 => None,
            1 => {
                let n = r.count(MAX_LINEAGE, "anchors")?;
                let mut lineage = Vec::with_capacity(n);
                for _ in 0..n {
                    lineage.push((r.piece(MAX_PIECE, "anchor")?, r.piece(MAX_PIECE, "term signature")?));
                }
                let n = r.count(MAX_HANDOFFS, "handoffs")?;
                let mut handoffs = Vec::with_capacity(n);
                for _ in 0..n {
                    handoffs.push(r.piece(MAX_PIECE, "handoff")?);
                }
                Some(AnchorEvidence { lineage, handoffs })
            }
            f => return Err(format!("the anchor flag is {}, not 0 or 1", f)),
        };
        if r.p != b.len() {
            return Err("bytes follow the evidence".into());
        }
        Ok(Evidence { attestations, claims, proofs, anchor })
    }
}

/// Which replicas a custodian believes, and how much of them it needs.
#[derive(Clone, Debug)]
pub struct Trust {
    pub keys: Vec<[u8; 32]>,
    pub quorum: usize,
    pub max_age: u64,
    pub require_zcash: bool,
    /// Attestation files the host's own replica writes.
    pub local: Vec<PathBuf>,
}

pub const ENV_REPLICA_KEYS: &str = "ZYN_CUSTODY_REPLICA_KEYS";
pub const ENV_REPLICA_QUORUM: &str = "ZYN_CUSTODY_REPLICA_QUORUM";
pub const ENV_ATTEST_MAX_AGE: &str = "ZYN_CUSTODY_ATTEST_MAX_AGE_SECS";
pub const ENV_ATTEST_REQUIRE_ZCASH: &str = "ZYN_CUSTODY_ATTEST_REQUIRE_ZCASH";
pub const ENV_ATTESTATIONS: &str = "ZYN_CUSTODY_ATTESTATIONS";
/// An hour: a replica re-signs on every pass, so a fresh one is always there
/// while it runs.
pub const DEFAULT_MAX_AGE: u64 = 3600;

/// On mainnet, a custodian that trusts one replica key (or needs only one)
/// lets that replica's host, with the coordinator, invent exits up to the
/// caps (review H3). It does not start that way unless this says so,
/// exactly.
pub const ENV_UNSAFE_SINGLE_REPLICA: &str = "ZYN_CUSTODY_UNSAFE_SINGLE_REPLICA";
pub const UNSAFE_SINGLE_REPLICA_YES: &str = "yes-one-replica-can-invent-exits";

/// The mainnet check on [`Trust`]: at least two trusted replica keys and a
/// quorum of at least two, or the named override. `Ok(true)` when the
/// override is what let it start (the caller says so loudly).
pub fn check_mainnet_quorum(trust: &Trust, get: &dyn Fn(&str) -> Option<String>, mainnet: bool) -> Result<bool, String> {
    let over = match get(ENV_UNSAFE_SINGLE_REPLICA).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).as_deref() {
        None => false,
        Some(UNSAFE_SINGLE_REPLICA_YES) => true,
        Some(_) => return Err(format!("{} is set but not to {:?}; unset it, or set it exactly", ENV_UNSAFE_SINGLE_REPLICA, UNSAFE_SINGLE_REPLICA_YES)),
    };
    if !mainnet || (trust.keys.len() >= 2 && trust.quorum >= 2) {
        return Ok(false);
    }
    if over {
        return Ok(true);
    }
    Err(format!(
        "this mainnet custodian trusts {} replica key(s) with {}={}: one replica's host, with the coordinator, could invent exits. \
         Trust at least two replicas on different hosts and set {}=2 — or, knowingly, {}={}",
        trust.keys.len(),
        ENV_REPLICA_QUORUM,
        trust.quorum,
        ENV_REPLICA_QUORUM,
        ENV_UNSAFE_SINGLE_REPLICA,
        UNSAFE_SINGLE_REPLICA_YES
    ))
}

pub fn parse_keys(spec: &str) -> Result<Vec<[u8; 32]>, String> {
    let mut out = Vec::new();
    for k in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let b = crate::spend_policy::unhex32(k).ok_or_else(|| format!("replica key {:?} is not 64 hex characters", k))?;
        VerifyingKey::from_bytes(&b).map_err(|_| format!("replica key {} is not an Ed25519 key", k))?;
        if !out.contains(&b) {
            out.push(b);
        }
    }
    Ok(out)
}

impl Trust {
    /// From the environment. `mainnet` makes the Zcash check required by
    /// default.
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>, mainnet: bool) -> Result<Trust, String> {
        let keys = parse_keys(&get(ENV_REPLICA_KEYS).unwrap_or_default())?;
        let num = |k: &str, d: u64| -> Result<u64, String> {
            match get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
                None => Ok(d),
                Some(v) => v.parse().map_err(|_| format!("{} must be a whole number, not {:?}", k, v)),
            }
        };
        let quorum = num(ENV_REPLICA_QUORUM, 1)? as usize;
        if quorum == 0 {
            return Err(format!("{} must be at least 1", ENV_REPLICA_QUORUM));
        }
        if !keys.is_empty() && quorum > keys.len() {
            return Err(format!("{} is {} but only {} replica key(s) are trusted", ENV_REPLICA_QUORUM, quorum, keys.len()));
        }
        let require_zcash = match get(ENV_ATTEST_REQUIRE_ZCASH).map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") => mainnet,
            Some("yes") => true,
            Some("no") => false,
            Some(o) => return Err(format!("{} must be yes or no, not {:?}", ENV_ATTEST_REQUIRE_ZCASH, o)),
        };
        let local = get(ENV_ATTESTATIONS)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
        Ok(Trust { keys, quorum, max_age: num(ENV_ATTEST_MAX_AGE, DEFAULT_MAX_AGE)?, require_zcash, local })
    }

    /// The attestations that count: from the request and the local files,
    /// each verified. Every fresh one is kept (a replica's newest may differ
    /// from the copy a mirror served); a key counts once. A local file's
    /// leaves (`<file>.leaves`, written beside it by the host's replica) are
    /// known when they match its signed root.
    pub fn admit(&self, chain: u32, carried: &[Vec<u8>], now: u64) -> Attested {
        let mut atts: Vec<Attestation> = Vec::new();
        let mut why = Vec::new();
        let mut known = Vec::new();
        let mut local: Vec<Vec<u8>> = Vec::new();
        for p in &self.local {
            if let Ok(b) = std::fs::read(p) {
                if let Ok(l) = std::fs::read(p.with_extension("leaves")).map_err(|e| e.to_string()).and_then(|b| Leaves::decode(&b)) {
                    known.push(l);
                }
                local.push(b);
            }
        }
        for raw in carried.iter().chain(local.iter()) {
            let a = match Attestation::decode(raw) {
                Ok(a) => a,
                Err(e) => {
                    why.push(e);
                    continue;
                }
            };
            let short = crate::spend_policy::hex(&a.key[..8]);
            if !self.keys.contains(&a.key) {
                why.push(format!("an attestation by {}… is not from a trusted replica", short));
            } else if a.chain != chain {
                why.push(format!("an attestation by {}… is for chain {}", short, a.chain));
            } else if !a.verify_signature() {
                why.push(format!("an attestation by {}… does not verify", short));
            } else if a.signed_at > now.saturating_add(300) {
                why.push(format!("an attestation by {}… is dated in the future", short));
            } else if now.saturating_sub(a.signed_at) > self.max_age {
                why.push(format!("the attestation by {}… is {} s old (limit {} s): that replica is behind or down", short, now.saturating_sub(a.signed_at), self.max_age));
            } else if self.require_zcash && !a.zcash_checked {
                why.push(format!("the attestation by {}… was not checked against Zcash", short));
            } else if !atts.contains(&a) {
                atts.push(a);
            }
        }
        let mut out = Attested { quorum: self.quorum, atts, why, known: Vec::new() };
        for l in known {
            out = out.knowing(l);
        }
        out
    }
}

/// What the trusted replicas, together, attest.
pub struct Attested {
    quorum: usize,
    /// Every fresh, verified attestation; a key may appear more than once.
    pub atts: Vec<Attestation>,
    /// Why attestations were not counted, for the refusal.
    pub why: Vec<String>,
    /// Leaves known in full, each matching a counted attestation's root.
    known: Vec<Leaves>,
}

impl Attested {
    /// Learn the full leaves of an attestation (from its replica's file):
    /// kept only if they match a counted attestation's signed root.
    pub fn knowing(mut self, l: Leaves) -> Attested {
        if self.atts.iter().any(|a| a.commits_to(&l)) && !self.known.contains(&l) {
            self.known.push(l);
        }
        self
    }

    /// How many distinct trusted keys have a fresh attestation.
    pub fn keys(&self) -> usize {
        self.atts.iter().map(|a| a.key).collect::<BTreeSet<_>>().len()
    }

    /// Each key's newest fresh attestation (by epoch, then signing time).
    fn newest(&self) -> BTreeMap<[u8; 32], &Attestation> {
        let mut newest: BTreeMap<[u8; 32], &Attestation> = BTreeMap::new();
        for a in &self.atts {
            let keep = newest.get(&a.key).is_none_or(|old| (a.epoch, a.signed_at) > (old.epoch, old.signed_at));
            if keep {
                newest.insert(a.key, a);
            }
        }
        newest
    }

    /// Whether `a` says what its key's newest attestation says: the same
    /// epoch, root and leaves (a mirror's copy signed at another time). An
    /// older statement from the same key never counts for an exit — it may
    /// list one the key has since dropped, paid.
    fn current(&self, a: &Attestation, newest: &BTreeMap<[u8; 32], &Attestation>) -> bool {
        newest.get(&a.key).is_some_and(|n| (n.epoch, n.root, n.leaves_root, n.leaf_count) == (a.epoch, a.root, a.leaves_root, a.leaf_count))
    }

    fn lists(&self, a: &Attestation, l: &[u8; 32], claim: Option<u16>, proofs: &[Proof]) -> bool {
        self.known.iter().any(|k| a.commits_to(k) && k.contains(l))
            || claim.is_some_and(|c| {
                proofs.iter().any(|p| p.claim == c && p.root == a.leaves_root && verify_inclusion(l, p.index, a.leaf_count, &p.path, &a.leaves_root))
            })
    }

    /// How many distinct trusted keys list `l`, from known leaves or from
    /// the proofs for claim `claim`.
    fn count(&self, l: &[u8; 32], claim: Option<u16>, proofs: &[Proof]) -> usize {
        let newest = self.newest();
        self.atts
            .iter()
            .filter(|a| self.current(a, &newest) && self.lists(a, l, claim, proofs))
            .map(|a| a.key)
            .collect::<BTreeSet<_>>()
            .len()
    }

    /// Whether enough trusted replicas list this exit (from known leaves).
    pub fn attests(&self, l: &[u8; 32]) -> bool {
        self.keys() >= self.quorum && self.count(l, None, &[]) >= self.quorum
    }

    /// The proofs, under every attestation whose leaves are known, that
    /// claim `i` is listed: what a coordinator puts in a request.
    pub fn prove(&self, chain: u32, claims: &[Claim]) -> Vec<Proof> {
        let mut out = Vec::new();
        for (i, c) in claims.iter().enumerate() {
            let Some(dest) = commitment(&c.to, &c.salt) else { continue };
            let l = leaf(chain, c.index, c.amount, &dest);
            for k in &self.known {
                if let Some(p) = k.prove(&l, i as u16) {
                    if !out.contains(&p) {
                        out.push(p);
                    }
                }
            }
        }
        out
    }

    /// Anchors at least `quorum` replicas verified, as `(epoch, root, id)`:
    /// each key's newest.
    pub fn anchors(&self) -> Vec<(u64, [u8; 32], [u8; 32])> {
        let newest = self.newest();
        let mut seen: BTreeMap<(u64, [u8; 32], [u8; 32]), usize> = BTreeMap::new();
        for a in newest.values() {
            *seen.entry((a.epoch, a.root, a.anchor_id)).or_default() += 1;
        }
        seen.into_iter().filter(|(_, n)| *n >= self.quorum).map(|(k, _)| k).collect()
    }

    fn unavailable(&self) -> String {
        if self.atts.is_empty() {
            let mut s = "no fresh attestation from a trusted replica".to_string();
            if !self.why.is_empty() {
                s.push_str(&format!(" ({})", self.why.join("; ")));
            }
            s
        } else {
            format!("{} of the {} trusted replica attestation(s) needed", self.keys(), self.quorum)
        }
    }
}

/// Each payment's fee share, as the node takes it (`object_exit::share_fee`):
/// `fee / n` each, the remainder on the first.
pub fn net_of_fee(amounts: &[u64], fee: u64) -> Option<Vec<u64>> {
    let n = amounts.len() as u64;
    if n == 0 {
        return Some(Vec::new());
    }
    let each = fee / n;
    let first = each + fee % n;
    amounts
        .iter()
        .enumerate()
        .map(|(i, a)| a.checked_sub(if i == 0 { first } else { each }).filter(|v| *v > 0))
        .collect()
}

/// Match every outflow to a claimed, attested exit. Returns the exit indices
/// paid. `fee_from_exits` is false only for a payment with no outflow at all
/// (an anchor alone, paid from the vault).
pub fn match_exits(chain: u32, attested: &Attested, outflows: &[Outflow], claims: &[Claim], proofs: &[Proof], fee: u64) -> Result<Vec<u32>, Refusal> {
    if outflows.is_empty() && claims.is_empty() {
        return Ok(Vec::new());
    }
    if claims.is_empty() {
        return Err(Refusal(format!("{} outflow(s) name no exit — every payment must be an exit the ledger recorded", outflows.len())));
    }
    if attested.keys() < attested.quorum {
        return Err(Refusal(format!("the exits cannot be checked: {}", attested.unavailable())));
    }
    let mut indices = BTreeSet::new();
    for (i, c) in claims.iter().enumerate() {
        if !indices.insert(c.index) {
            return Err(Refusal(format!("exit {} is claimed twice in one payment", c.index)));
        }
        let Some(dest) = commitment(&c.to, &c.salt) else {
            return Err(Refusal(format!("exit {}'s destination is not one a payment can reach", c.index)));
        };
        let l = leaf(chain, c.index, c.amount, &dest);
        let n = attested.count(&l, Some(i as u16), proofs);
        if n < attested.quorum {
            return Err(Refusal(format!(
                "exit {} ({} zat) is not an unpaid exit in the attested ledger ({} of {} replica(s) list it) — \
                 not recorded, already paid, a different amount or destination, or the replicas are behind {}",
                c.index,
                c.amount,
                n,
                attested.quorum,
                crate::spend_policy::refusal_tag(crate::spend_policy::RefusalCode::ExitNotAttested, c.index)
            )));
        }
    }
    let amounts: Vec<u64> = claims.iter().map(|c| c.amount).collect();
    let Some(net) = net_of_fee(&amounts, fee) else {
        return Err(Refusal("an exit cannot cover its share of the fee".into()));
    };
    // Every outflow is exactly one claim's payment, to its destination, of
    // its amount less its fee share; and every claim is paid.
    let mut open: Vec<(To, u64)> = claims.iter().zip(&net).map(|(c, v)| (c.to.clone(), *v)).collect();
    for o in outflows {
        match open.iter().position(|(to, v)| *to == o.to && *v == o.value) {
            Some(i) => {
                open.swap_remove(i);
            }
            None => {
                return Err(Refusal(format!(
                    "an outflow of {} zat matches no claimed exit's destination and amount after its fee share",
                    o.value
                )))
            }
        }
    }
    if !open.is_empty() {
        return Err(Refusal(format!("{} claimed exit(s) are not paid by this transaction", open.len())));
    }
    Ok(indices.into_iter().collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn replica_key(n: u8) -> SigningKey {
        SigningKey::from_bytes(&[n; 32])
    }

    pub fn trust(keys: &[&SigningKey], quorum: usize) -> Trust {
        Trust {
            keys: keys.iter().map(|k| k.verifying_key().to_bytes()).collect(),
            quorum,
            max_age: DEFAULT_MAX_AGE,
            require_zcash: true,
            local: Vec::new(),
        }
    }

    const T: u64 = 1_790_000_000;

    #[test]
    fn an_attestation_round_trips_and_a_tampered_one_does_not_verify() {
        let k = replica_key(1);
        let a = Attestation::sign(212, 9, [1; 32], [2; 32], true, T, vec![[5; 32], [3; 32], [5; 32]], &k);
        assert_eq!((a.leaf_count, a.leaves_root), (2, Leaves::new(vec![[3; 32], [5; 32]]).root()));
        assert_eq!(a.encode().len(), ATTEST_LEN);
        let b = Attestation::decode(&a.encode()).unwrap();
        assert_eq!(a, b);
        assert!(b.verify_signature());
        let mut bytes = a.encode();
        let at = bytes.len() - 70;
        bytes[at] ^= 1;
        assert!(Attestation::decode(&bytes).map(|x| !x.verify_signature()).unwrap_or(true));
        for n in [0, 10, bytes.len() - 1] {
            assert!(Attestation::decode(&bytes[..n]).is_err());
        }
    }

    #[test]
    fn evidence_round_trips_and_refuses_junk() {
        let e = Evidence {
            attestations: vec![vec![1, 2, 3]],
            claims: vec![
                Claim { index: 4, amount: 5, salt: [6; 32], to: To::Shielded([7; 43]) },
                Claim { index: 8, amount: 9, salt: [1; 32], to: To::Transparent(vec![0xa9, 0x14]) },
            ],
            proofs: vec![Proof { claim: 1, root: [4; 32], index: 7, path: vec![[1; 32], [2; 32]] }],
            anchor: Some(AnchorEvidence { lineage: vec![(vec![1], vec![]), (vec![2], vec![3])], handoffs: vec![vec![9]] }),
        };
        assert_eq!(Evidence::decode(&e.encode()).unwrap(), e);
        let mut more = e.encode();
        more.push(0);
        assert!(Evidence::decode(&more).is_err());
        let b = e.encode();
        for n in 0..b.len() {
            assert!(Evidence::decode(&b[..n]).is_err(), "truncated at {}", n);
        }
        for _ in 0..300 {
            let junk: Vec<u8> = (0..(rand::random::<usize>() % 200)).map(|_| rand::random()).collect();
            let _ = Evidence::decode(&junk);
            let _ = Attestation::decode(&junk);
        }
    }

    #[test]
    fn a_stale_foreign_or_unchecked_attestation_is_not_counted() {
        let good = replica_key(1);
        let stranger = replica_key(2);
        let t = trust(&[&good], 1);
        let fresh = Attestation::sign(212, 9, [1; 32], [2; 32], true, T, vec![], &good).encode();
        assert_eq!(t.admit(212, &[fresh.clone()], T + 10).atts.len(), 1);
        // Behind or down: too old.
        let old = t.admit(212, &[fresh.clone()], T + DEFAULT_MAX_AGE + 1);
        assert!(old.atts.is_empty() && old.why[0].contains("behind or down"), "{:?}", old.why);
        // Another chain, an untrusted key, a future date, unchecked on Zcash.
        assert!(t.admit(26460, &[fresh.clone()], T).atts.is_empty());
        let theirs = Attestation::sign(212, 9, [1; 32], [2; 32], true, T, vec![], &stranger).encode();
        assert!(t.admit(212, &[theirs], T).atts.is_empty());
        let future = Attestation::sign(212, 9, [1; 32], [2; 32], true, T + 10_000, vec![], &good).encode();
        assert!(t.admit(212, &[future], T).atts.is_empty());
        let unchecked = Attestation::sign(212, 9, [1; 32], [2; 32], false, T, vec![], &good).encode();
        assert!(t.admit(212, &[unchecked.clone()], T).atts.is_empty());
        let lax = Trust { require_zcash: false, ..t.clone() };
        assert_eq!(lax.admit(212, &[unchecked], T).atts.len(), 1);
    }

    fn pkh(n: u8) -> To {
        To::Transparent(crate::spend_request::script_bytes(&zcash_transparent::address::TransparentAddress::PublicKeyHash([n; 20])))
    }

    fn attested_with(claims: &[Claim], quorum: usize) -> Attested {
        let k1 = replica_key(1);
        let k2 = replica_key(2);
        let leaves: Vec<_> = claims.iter().map(|c| leaf(212, c.index, c.amount, &commitment(&c.to, &c.salt).unwrap())).collect();
        let a1 = Attestation::sign(212, 9, [1; 32], [2; 32], true, T, leaves.clone(), &k1).encode();
        let a2 = Attestation::sign(212, 9, [1; 32], [2; 32], true, T, leaves, &k2).encode();
        trust(&[&k1, &k2], quorum).admit(212, &[a1, a2], T).knowing(Leaves::new(leaves_of(claims)))
    }

    fn leaves_of(claims: &[Claim]) -> Vec<[u8; 32]> {
        claims.iter().map(|c| leaf(212, c.index, c.amount, &commitment(&c.to, &c.salt).unwrap())).collect()
    }

    /// Review M5: an attestation is the same size for any number of unpaid
    /// exits, and each claim is checked by its inclusion proof alone.
    #[test]
    fn a_large_queue_costs_a_request_nothing_and_proofs_are_checked() {
        let k = replica_key(1);
        let claims = vec![Claim { index: 3, amount: 400_000, salt: [1; 32], to: pkh(7) }];
        let mine = leaves_of(&claims)[0];
        // 45,000 never-revealed exits beside it.
        let mut all: Vec<[u8; 32]> = (0..45_000u32).map(|i| leaf(212, 100 + i, 50_000, &[9; 32])).collect();
        all.push(mine);
        let a = Attestation::sign(212, 9, [1; 32], [2; 32], true, T, all.clone(), &k);
        assert_eq!(a.encode().len(), ATTEST_LEN);
        let leaves = Leaves::new(all);
        assert!(a.commits_to(&leaves));
        let att = trust(&[&k], 1).admit(212, &[a.encode()], T);
        let proofs = vec![leaves.prove(&mine, 0).unwrap()];
        assert!(proofs[0].path.len() <= 17);
        let outs = [Outflow { to: pkh(7), value: 385_000 }];
        assert_eq!(match_exits(212, &att, &outs, &claims, &proofs, 15_000).unwrap(), vec![3]);
        // The request with its one proof is small.
        let ev = Evidence { attestations: vec![a.encode()], claims: claims.clone(), proofs: proofs.clone(), anchor: None };
        assert!(ev.encode().len() < 2_000);
        // A proof for another claim, a wrong index, a forged sibling, another
        // root: not counted.
        let wrong_claim = vec![Proof { claim: 1, ..proofs[0].clone() }];
        assert!(match_exits(212, &att, &outs, &claims, &wrong_claim, 15_000).is_err());
        let wrong_index = vec![Proof { index: proofs[0].index ^ 1, ..proofs[0].clone() }];
        assert!(match_exits(212, &att, &outs, &claims, &wrong_index, 15_000).is_err());
        let mut forged = proofs[0].clone();
        forged.path[0][0] ^= 1;
        assert!(match_exits(212, &att, &outs, &claims, &[forged], 15_000).is_err());
        let other_root = vec![Proof { root: [3; 32], ..proofs[0].clone() }];
        assert!(match_exits(212, &att, &outs, &claims, &other_root, 15_000).is_err());
        assert!(match_exits(212, &att, &outs, &claims, &[], 15_000).is_err(), "no proof, no exit");
        // Leaves that do not match the signed root are not learned.
        let att = trust(&[&k], 1).admit(212, &[a.encode()], T).knowing(Leaves::new(vec![mine]));
        assert!(!att.attests(&mine));
    }

    /// Coordinator review: a key's older attestation that still lists an
    /// exit its newer one dropped (paid since) does not count.
    #[test]
    fn only_a_keys_newest_attestation_counts_for_an_exit() {
        let k = replica_key(1);
        let claims = vec![Claim { index: 3, amount: 400_000, salt: [1; 32], to: pkh(7) }];
        let e = leaves_of(&claims)[0];
        let at10 = Attestation::sign(212, 10, [1; 32], [2; 32], true, T, vec![e], &k);
        let at11 = Attestation::sign(212, 11, [3; 32], [4; 32], true, T + 5, vec![], &k);
        let att = trust(&[&k], 1).admit(212, &[at10.encode(), at11.encode()], T + 10).knowing(Leaves::new(vec![e])).knowing(Leaves::new(vec![]));
        let proofs = vec![Leaves::new(vec![e]).prove(&e, 0).unwrap()];
        let outs = [Outflow { to: pkh(7), value: 385_000 }];
        let err = match_exits(212, &att, &outs, &claims, &proofs, 15_000).unwrap_err();
        assert!(err.0.contains("0 of 1"), "{err}");
        assert!(!att.attests(&e));
        // A mirror's copy of the same statement, signed at another time, does.
        let again = Attestation::sign(212, 10, [1; 32], [2; 32], true, T + 1, vec![e], &k);
        let att = trust(&[&k], 1).admit(212, &[at10.encode(), again.encode()], T + 10);
        assert_eq!(match_exits(212, &att, &outs, &claims, &proofs, 15_000).unwrap(), vec![3]);
    }

    #[test]
    fn inclusion_proofs_hold_for_every_tree_size() {
        for n in 1..40usize {
            let leaves = Leaves::new((0..n as u32).map(|i| leaf(1, i, 1, &[0; 32])).collect());
            let root = leaves.root();
            for l in leaves.0.clone() {
                let p = leaves.prove(&l, 0).unwrap();
                assert!(verify_inclusion(&l, p.index, n as u32, &p.path, &root), "n {n} index {}", p.index);
                assert!(!verify_inclusion(&[0xAB; 32], p.index, n as u32, &p.path, &root));
            }
            assert!(!verify_inclusion(&leaves.0[0], n as u32, n as u32, &[], &root));
        }
        assert!(Leaves::decode(&[0; 33]).is_err());
        assert!(Leaves::decode(&[[2u8; 32], [1u8; 32]].concat()).is_err());
        assert!(Leaves::decode(&[]).unwrap().is_empty());
        assert!(!verify_inclusion(&[1; 32], 0, 1, &vec![[0; 32]; MAX_PATH + 1], &[0; 32]));
    }

    #[test]
    fn exits_match_their_payments_after_the_fee_shares() {
        let claims = vec![
            Claim { index: 3, amount: 400_000, salt: [1; 32], to: pkh(7) },
            Claim { index: 5, amount: 100_000, salt: [2; 32], to: To::Shielded([9; 43]) },
        ];
        let att = attested_with(&claims, 2);
        // A 15,001 zat fee: 7,501 on the first, 7,500 on the second.
        let outs = vec![
            Outflow { to: To::Shielded([9; 43]), value: 92_500 },
            Outflow { to: pkh(7), value: 392_499 },
        ];
        assert_eq!(match_exits(212, &att, &outs, &claims, &[], 15_001).unwrap(), vec![3, 5]);
    }

    #[test]
    fn a_payment_to_an_exit_the_ledger_never_recorded_is_refused() {
        let real = vec![Claim { index: 3, amount: 400_000, salt: [1; 32], to: pkh(7) }];
        let att = attested_with(&real, 1);
        let fee = 15_000;
        // The attacker's own address, claimed as exit 3.
        let mine = vec![Claim { to: pkh(66), ..real[0].clone() }];
        let e = match_exits(212, &att, &[Outflow { to: pkh(66), value: 385_000 }], &mine, &[], fee).unwrap_err();
        assert!(e.0.contains("not an unpaid exit in the attested ledger"), "{}", e);
        // A bigger amount for the real exit.
        let more = vec![Claim { amount: 900_000, ..real[0].clone() }];
        assert!(match_exits(212, &att, &[Outflow { to: pkh(7), value: 885_000 }], &more, &[], fee).is_err());
        // A wrong salt (someone else's reveal guessed at).
        let salt = vec![Claim { salt: [9; 32], ..real[0].clone() }];
        assert!(match_exits(212, &att, &[Outflow { to: pkh(7), value: 385_000 }], &salt, &[], fee).is_err());
        // An index never recorded.
        let idx = vec![Claim { index: 99, ..real[0].clone() }];
        assert!(match_exits(212, &att, &[Outflow { to: pkh(7), value: 385_000 }], &idx, &[], fee).is_err());
    }

    #[test]
    fn an_outflow_with_no_claim_or_a_claim_paid_wrong_is_refused() {
        let claims = vec![Claim { index: 3, amount: 400_000, salt: [1; 32], to: pkh(7) }];
        let att = attested_with(&claims, 1);
        // The exit, plus an extra output to someone else.
        let outs = vec![Outflow { to: pkh(7), value: 385_000 }, Outflow { to: pkh(66), value: 1 }];
        assert!(match_exits(212, &att, &outs, &claims, &[], 15_000).unwrap_err().0.contains("matches no claimed exit"));
        // The exit underpaid, the difference left as fee is refused by the
        // fee check elsewhere; overpaid here.
        assert!(match_exits(212, &att, &[Outflow { to: pkh(7), value: 385_001 }], &claims, &[], 15_000).is_err());
        // No claims at all for an outflow.
        assert!(match_exits(212, &att, &[Outflow { to: pkh(7), value: 385_000 }], &[], &[], 15_000).unwrap_err().0.contains("name no exit"));
        // A claim not paid.
        let two = vec![claims[0].clone(), Claim { index: 4, amount: 400_000, salt: [1; 32], to: pkh(7) }];
        let att2 = attested_with(&two, 1);
        assert!(match_exits(212, &att2, &[Outflow { to: pkh(7), value: 392_500 }], &two, &[], 15_000).unwrap_err().0.contains("not paid"));
        // The same exit twice in one payment.
        let dup = vec![claims[0].clone(), claims[0].clone()];
        assert!(match_exits(212, &att, &[Outflow { to: pkh(7), value: 392_500 }, Outflow { to: pkh(7), value: 392_500 }], &dup, &[], 15_000).unwrap_err().0.contains("twice"));
    }

    #[test]
    fn exits_cannot_be_checked_when_the_replicas_are_behind_or_short_of_quorum() {
        let claims = vec![Claim { index: 3, amount: 400_000, salt: [1; 32], to: pkh(7) }];
        let k1 = replica_key(1);
        let leaves = vec![leaf(212, 3, 400_000, &commitment(&claims[0].to, &claims[0].salt).unwrap())];
        let only_one = Attestation::sign(212, 9, [1; 32], [2; 32], true, T, leaves, &k1).encode();
        let att = trust(&[&k1, &replica_key(2)], 2).admit(212, &[only_one], T);
        let e = match_exits(212, &att, &[Outflow { to: pkh(7), value: 385_000 }], &claims, &[], 15_000).unwrap_err();
        assert!(e.0.contains("cannot be checked"), "{}", e);
        let none = trust(&[&k1], 1).admit(212, &[], T);
        assert!(match_exits(212, &none, &[Outflow { to: pkh(7), value: 385_000 }], &claims, &[], 15_000).unwrap_err().0.contains("no fresh attestation"));
    }

    #[test]
    fn fee_shares_follow_the_node() {
        assert_eq!(net_of_fee(&[100, 100, 100], 10), Some(vec![96, 97, 97]));
        assert_eq!(net_of_fee(&[5], 5), None, "a payment must keep something");
        assert_eq!(net_of_fee(&[], 5), Some(vec![]));
    }
}
