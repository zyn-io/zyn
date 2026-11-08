//! The custody signing protocol on a wire.
//!
//! A coordinator ([`RemoteQuorum`]) and a share-holder daemon speak two
//! messages. Everything that crosses is public — a sighash, the actions'
//! randomizers, nonce commitments, signature shares — so the wire needs no
//! confidentiality, only integrity, which the aggregation step already checks
//! (a tampered share does not combine). The share never crosses.
//!
//! Framing mirrors the node RPC: a `u32` length, then the body. Body: one op
//! byte, then fields. A daemon serves one [`crate::custodian::Participant`].

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use frost_rerandomized::Randomizer;
use reddsa::frost::redpallas::PallasBlake2b512;

use crate::ceremony::{Identifier, IdentifierFor, Solana, Zcash};
use crate::custody_auth::{audience_of, Binding, ClientKey, Gate, OP_SIGNED, OP_WHO};
use crate::custodian::solana::Participant as SolParticipant;
use crate::custodian::Participant;
use crate::signing::{Quorum, SolanaQuorum};

// The vault public key package: safe for a coordinator to hold.
pub type ZcashPublicPackage = reddsa::frost::redpallas::keys::PublicKeyPackage;

pub const OP_ROUND1: u8 = 1;
pub const OP_ROUND2: u8 = 2;
/// The Solana vault's two rounds. Separate ops, because a daemon may hold a
/// share of one vault, the other, or both, and must never answer for a share
/// it does not have.
pub const OP_SOL_ROUND1: u8 = 3;
pub const OP_SOL_ROUND2: u8 = 4;
/// Threshold signing for a **Zyn treasury** account. The same Ed25519
/// ciphersuite and the same two rounds as the Solana path — the message is an
/// opaque payload either way — but a different key, so it needs its own slot
/// rather than borrowing the vault's.
pub const OP_TREASURY_ROUND1: u8 = 5;
pub const OP_TREASURY_ROUND2: u8 = 6;
/// The Bitcoin (Taproot) vault's two rounds (§154). Round one also carries the
/// input's tweak root — which address is being spent — so the share signs as
/// that output key and no other.
pub const OP_BTC_ROUND1: u8 = 7;
pub const OP_BTC_ROUND2: u8 = 8;
/// CU-1: the Zcash vault's two rounds over a **spend request** — the whole
/// unsigned transaction, which the custodian checks and computes the sighash
/// of itself ([`crate::spend_request`], [`crate::spend_policy`]). Round two
/// has the same shape as [`OP_ROUND2`]; the custodian records the outflow
/// before it releases a share.
pub const OP_SPEND_ROUND1: u8 = 9;
pub const OP_SPEND_ROUND2: u8 = 10;
/// Round one of a **treasury request** the custodian reads (CU-1 task 10):
/// the intent and its authorization, from which the custodian computes the
/// payload itself. Round two is [`OP_TREASURY_ROUND2`], over that payload.
pub const OP_TREASURY_REQUEST_ROUND1: u8 = 11;
pub const STATUS_OK: u8 = 0;
pub const STATUS_ERR: u8 = 1;
const MAX_FRAME: usize = 4 << 20;
/// The most actions one Zcash request may sign for. A v5 transaction is at
/// most 2 MB and an Orchard action with its share of the proof is over 3 KB,
/// so no transaction the network accepts has more than about 650; this bound
/// is above every real bundle and far below what a forged count would ask
/// the allocator for.
pub const MAX_ACTIONS: usize = 1024;
/// The longest message a Solana, treasury or Bitcoin request may sign. A
/// Solana transaction is at most 1,232 bytes, a Bitcoin sighash 32, a Zyn
/// intent frame a few hundred.
pub const MAX_MESSAGE: usize = 64 << 10;

type Commitments = frost_core::round1::SigningCommitments<Zcash>;
type Package = frost_core::SigningPackage<Zcash>;
type Share = frost_core::round2::SignatureShare<Zcash>;

pub type SolanaPublicPackage = frost_ed25519::keys::PublicKeyPackage;
type SolId = IdentifierFor<Solana>;
type SolCommitments = frost_core::round1::SigningCommitments<Solana>;
type SolPackage = frost_core::SigningPackage<Solana>;
type SolShare = frost_core::round2::SignatureShare<Solana>;

// ---- little-endian-free length-prefixed helpers ----

fn put_u32(out: &mut Vec<u8>, n: usize) {
    out.extend_from_slice(&(n as u32).to_be_bytes());
}
fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len());
    out.extend_from_slice(b);
}
struct Reader<'a> {
    b: &'a [u8],
    p: usize,
}
impl<'a> Reader<'a> {
    fn new(b: &'a [u8]) -> Reader<'a> {
        Reader { b, p: 0 }
    }
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.p)?;
        self.p += 1;
        Some(v)
    }
    fn u32(&mut self) -> Option<usize> {
        let s = self.b.get(self.p..self.p + 4)?;
        self.p += 4;
        Some(u32::from_be_bytes(s.try_into().ok()?) as usize)
    }
    fn u64(&mut self) -> Option<u64> {
        let s = self.b.get(self.p..self.p + 8)?;
        self.p += 8;
        Some(u64::from_be_bytes(s.try_into().ok()?))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()?;
        let s = self.b.get(self.p..self.p + n)?;
        self.p += n;
        Some(s)
    }
}

// ---- request/reply encoders (public types only) ----

/// `OP_ROUND1 ‖ request_id ‖ sighash[32] ‖ n ‖ (alpha serialize)*`
pub fn encode_round1(
    request_id: u64,
    sighash: [u8; 32],
    alphas: &[Randomizer<PallasBlake2b512>],
) -> Vec<u8> {
    let mut out = vec![OP_ROUND1];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_bytes(&mut out, &sighash);
    put_u32(&mut out, alphas.len());
    for a in alphas {
        put_bytes(&mut out, a.serialize().as_ref());
    }
    out
}

/// `OP_SPEND_ROUND1 ‖ request_id ‖ spend request` (length-prefixed).
pub fn encode_spend_round1(request_id: u64, request: &[u8]) -> Vec<u8> {
    let mut out = vec![OP_SPEND_ROUND1];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_bytes(&mut out, request);
    out
}

/// `OP_SPEND_ROUND2 ‖ request_id ‖ n ‖ (package serialize)*`
pub fn encode_spend_round2(request_id: u64, packages: &[Package]) -> Result<Vec<u8>, String> {
    let mut out = encode_round2(request_id, packages)?;
    out[0] = OP_SPEND_ROUND2;
    Ok(out)
}

/// `OP_ROUND2 ‖ request_id ‖ n ‖ (package serialize)*`
pub fn encode_round2(request_id: u64, packages: &[Package]) -> Result<Vec<u8>, String> {
    let mut out = vec![OP_ROUND2];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_u32(&mut out, packages.len());
    for pkg in packages {
        put_bytes(
            &mut out,
            &pkg.serialize().map_err(|_| "package".to_string())?,
        );
    }
    Ok(out)
}

/// Reply to round one: `identifier ‖ n ‖ (commitments serialize)*`
fn encode_commitments(id: Identifier, commitments: &[Commitments]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    put_bytes(&mut out, id.serialize().as_ref());
    put_u32(&mut out, commitments.len());
    for c in commitments {
        put_bytes(
            &mut out,
            &c.serialize().map_err(|_| "commitments".to_string())?,
        );
    }
    Ok(out)
}

/// Reply to round two: `identifier ‖ n ‖ (share serialize)*`
fn encode_shares(id: Identifier, shares: &[Share]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    put_bytes(&mut out, id.serialize().as_ref());
    put_u32(&mut out, shares.len());
    for s in shares {
        put_bytes(&mut out, &s.serialize());
    }
    Ok(out)
}

fn decode_commitments(b: &[u8]) -> Option<(Identifier, Vec<Commitments>)> {
    let mut r = Reader::new(b);
    let id = Identifier::deserialize(r.bytes()?).ok()?;
    let n = r.u32()?;
    if n > MAX_ACTIONS {
        return None;
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(Commitments::deserialize(r.bytes()?).ok()?);
    }
    Some((id, out))
}

fn decode_shares(b: &[u8]) -> Option<(Identifier, Vec<Share>)> {
    let mut r = Reader::new(b);
    let id = Identifier::deserialize(r.bytes()?).ok()?;
    let n = r.u32()?;
    if n > MAX_ACTIONS {
        return None;
    }
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(Share::deserialize(r.bytes()?).ok()?);
    }
    Some((id, out))
}

// ---- the daemon side: apply a request to a Participant ----

/// Handle one framed request against a share. Pure, so a test drives it
/// without a socket. Returns the reply body (without the status byte).
pub fn handle(participant: &mut Participant, frame: &[u8], now: u64) -> Result<Vec<u8>, String> {
    let mut r = Reader::new(frame);
    let op = r.u8().ok_or("empty")?;
    zcash_op(participant, op, &mut r, now)
}

fn zcash_op(
    participant: &mut Participant,
    op: u8,
    r: &mut Reader,
    now: u64,
) -> Result<Vec<u8>, String> {
    match op {
        OP_ROUND1 => {
            let request_id = r.u64().ok_or("request id")?;
            let sighash: [u8; 32] = r.bytes().and_then(|b| b.try_into().ok()).ok_or("sighash")?;
            let n = actions(r)?;
            let mut alphas = Vec::with_capacity(n);
            for _ in 0..n {
                let a: [u8; 32] = r.bytes().and_then(|b| b.try_into().ok()).ok_or("alpha")?;
                alphas.push(Randomizer::deserialize(&a).map_err(|_| "alpha".to_string())?);
            }
            let commitments = participant
                .round1(request_id, sighash, alphas, now, &mut rand::rngs::OsRng)
                .map_err(|e| e.to_string())?;
            encode_commitments(participant.id(), &commitments)
        }
        OP_ROUND2 | OP_SPEND_ROUND2 => {
            let request_id = r.u64().ok_or("request id")?;
            let n = actions(r)?;
            let mut packages = Vec::with_capacity(n);
            for _ in 0..n {
                packages.push(
                    Package::deserialize(r.bytes().ok_or("package")?)
                        .map_err(|_| "package".to_string())?,
                );
            }
            let shares = if op == OP_ROUND2 {
                participant.round2(request_id, &packages)
            } else {
                participant.spend_round2(request_id, &packages, now)
            }
            .map_err(|e| e.to_string())?;
            encode_shares(participant.id(), &shares)
        }
        OP_SPEND_ROUND1 => {
            let request_id = r.u64().ok_or("request id")?;
            let request = r.bytes().ok_or("spend request")?;
            let commitments = participant
                .spend_round1(request_id, request, now, &mut rand::rngs::OsRng)
                .map_err(|e| e.to_string())?;
            encode_commitments(participant.id(), &commitments)
        }
        _ => Err("unknown op".into()),
    }
}

/// An action count from the wire, refused above [`MAX_ACTIONS`] before
/// anything is allocated for it.
fn actions(r: &mut Reader) -> Result<usize, String> {
    let n = r.u32().ok_or("count")?;
    if n > MAX_ACTIONS {
        return Err(format!("{} actions is more than the {} a request may carry", n, MAX_ACTIONS));
    }
    Ok(n)
}

/// A message to sign, refused above [`MAX_MESSAGE`].
fn message<'a>(r: &mut Reader<'a>) -> Result<&'a [u8], String> {
    let m = r.bytes().ok_or("message")?;
    if m.len() > MAX_MESSAGE {
        return Err(format!("a {}-byte message is longer than the {} a request may sign", m.len(), MAX_MESSAGE));
    }
    Ok(m)
}

fn solana_op(
    participant: &mut SolParticipant,
    op: u8,
    r: &mut Reader,
    now: u64,
) -> Result<Vec<u8>, String> {
    match op {
        OP_SOL_ROUND1 => {
            let request_id = r.u64().ok_or("request id")?;
            let message = message(r)?.to_vec();
            let c = participant
                .round1(request_id, message, now, &mut rand::rngs::OsRng)
                .map_err(|e| format!("{:?}", e))?;
            let mut out = Vec::new();
            put_bytes(&mut out, sol_id_bytes(participant.id()).as_slice());
            put_bytes(
                &mut out,
                &c.serialize().map_err(|_| "commitments".to_string())?,
            );
            Ok(out)
        }
        OP_SOL_ROUND2 => {
            let request_id = r.u64().ok_or("request id")?;
            let package = SolPackage::deserialize(r.bytes().ok_or("package")?)
                .map_err(|_| "package".to_string())?;
            let share = participant
                .round2_at(request_id, &package, now)
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            put_bytes(&mut out, sol_id_bytes(participant.id()).as_slice());
            put_bytes(&mut out, &share.serialize());
            Ok(out)
        }
        _ => Err("unknown op".into()),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn sol_id_bytes(id: SolId) -> Vec<u8> {
    AsRef::<[u8]>::as_ref(&id.serialize()).to_vec()
}

/// What one daemon holds: a share of the Zcash vault, of the Solana vault, or
/// of both. Ops route by vault, and an op for a share this daemon does not
/// hold is refused rather than half-answered.
#[derive(Default)]
pub struct Custodian {
    pub zcash: Option<Participant>,
    pub solana: Option<SolParticipant>,
    /// The Zyn treasury share, if this box holds one. Same ciphersuite as
    /// `solana` and therefore the same participant type, but a distinct key:
    /// spending the vault and acting as the treasury are different authorities
    /// and must never be one slot.
    pub treasury: Option<SolParticipant>,
    /// A share of the Bitcoin (Taproot) vault, if this box holds one.
    pub bitcoin: Option<crate::bitcoin::participant::Participant>,
}

impl Custodian {
    pub fn handle(&mut self, frame: &[u8], now: u64) -> Result<Vec<u8>, String> {
        let mut r = Reader::new(frame);
        let op = r.u8().ok_or("empty")?;
        match op {
            OP_ROUND1 | OP_ROUND2 | OP_SPEND_ROUND1 | OP_SPEND_ROUND2 => {
                let p = self.zcash.as_mut().ok_or("no zcash share here")?;
                zcash_op(p, op, &mut r, now)
            }
            OP_SOL_ROUND1 | OP_SOL_ROUND2 => {
                let p = self.solana.as_mut().ok_or("no solana share here")?;
                solana_op(p, op, &mut r, now)
            }
            OP_BTC_ROUND1 | OP_BTC_ROUND2 => {
                let p = self.bitcoin.as_mut().ok_or("no bitcoin share here")?;
                bitcoin_op(p, op, &mut r, now)
            }
            OP_TREASURY_REQUEST_ROUND1 => {
                let p = self.treasury.as_mut().ok_or("no treasury share here")?;
                let request_id = r.u64().ok_or("request id")?;
                let request = message(&mut r)?;
                let c = p
                    .policy_round1(request_id, request, now, &mut rand::rngs::OsRng)
                    .map_err(|e| {
                        if !matches!(e, crate::custodian::CustodyError::Refused(_)) {
                            eprintln!("zyn-custodian: refused treasury round one: {}", e);
                        }
                        e.to_string()
                    })?;
                let mut out = Vec::new();
                put_bytes(&mut out, sol_id_bytes(p.id()).as_slice());
                put_bytes(&mut out, &c.serialize().map_err(|_| "commitments".to_string())?);
                Ok(out)
            }
            OP_TREASURY_ROUND1 | OP_TREASURY_ROUND2 => {
                let p = self.treasury.as_mut().ok_or("no treasury share here")?;
                // Same rounds, different key. The op code is what keeps a
                // treasury request from ever reaching the vault's share.
                let inner = if op == OP_TREASURY_ROUND1 { OP_SOL_ROUND1 } else { OP_SOL_ROUND2 };
                solana_op(p, inner, &mut r, now)
            }
            _ => Err("unknown op".into()),
        }
    }

    /// The (vault id, identifier) of the share an op would reach, if this
    /// daemon holds it.
    fn share_for(&self, op: u8) -> Option<([u8; 32], [u8; 32])> {
        match op {
            OP_ROUND1 | OP_ROUND2 | OP_SPEND_ROUND1 | OP_SPEND_ROUND2 => {
                self.zcash.as_ref().map(|p| (p.vault_id(), audience_of(&p.id())))
            }
            OP_SOL_ROUND1 | OP_SOL_ROUND2 => self.solana.as_ref().map(|p| (p.vault_id(), audience_of(&p.id()))),
            OP_BTC_ROUND1 | OP_BTC_ROUND2 => self.bitcoin.as_ref().map(|p| (p.vault_id(), audience_of(&p.id()))),
            OP_TREASURY_ROUND1 | OP_TREASURY_ROUND2 | OP_TREASURY_REQUEST_ROUND1 => {
                self.treasury.as_ref().map(|p| (p.vault_id(), audience_of(&p.id())))
            }
            _ => None,
        }
    }

    /// This daemon's identifier for `vault`, if it holds a share of it.
    pub fn identity_for(&self, vault: &[u8; 32]) -> Option<[u8; 32]> {
        [OP_ROUND1, OP_SOL_ROUND1, OP_BTC_ROUND1, OP_TREASURY_ROUND1]
            .iter()
            .filter_map(|op| self.share_for(*op))
            .find(|(v, _)| v == vault)
            .map(|(_, id)| id)
    }

    /// Whether this daemon holds a share of `vault`.
    pub fn holds(&self, vault: &[u8; 32]) -> bool {
        self.identity_for(vault).is_some()
    }

    /// [`Self::handle`] for a request that names its vault and custodian:
    /// refused unless the op reaches this daemon's share of exactly that
    /// vault, under exactly that identifier.
    pub fn handle_for(&mut self, binding: &Binding, frame: &[u8], now: u64) -> Result<Vec<u8>, String> {
        if let Some((vault, id)) = frame.first().and_then(|op| self.share_for(*op)) {
            if vault != binding.vault {
                return Err(format!(
                    "request is for vault {}…, but the share it reaches here is vault {}…",
                    &hex(&binding.vault)[..16],
                    &hex(&vault)[..16]
                ));
            }
            if id != binding.audience {
                return Err(format!(
                    "request is addressed to custodian {}…, this is custodian {}…",
                    &hex(&binding.audience)[..16],
                    &hex(&id)[..16]
                ));
            }
        }
        self.handle(frame, now)
    }

    pub fn drop_expired(&mut self, now: u64) {
        if let Some(p) = self.zcash.as_mut() {
            p.drop_expired(now);
        }
        if let Some(p) = self.solana.as_mut() {
            p.drop_expired(now);
        }
        if let Some(p) = self.treasury.as_mut() {
            p.drop_expired(now);
        }
        if let Some(p) = self.bitcoin.as_mut() {
            p.drop_expired(now);
        }
    }
}

fn bitcoin_op(participant: &mut crate::bitcoin::participant::Participant, op: u8, r: &mut Reader, now: u64) -> Result<Vec<u8>, String> {
    use crate::bitcoin::Package as BtcPackage;
    let id_bytes = |id: crate::bitcoin::Id| AsRef::<[u8]>::as_ref(&id.serialize()).to_vec();
    match op {
        OP_BTC_ROUND1 => {
            let request_id = r.u64().ok_or("request id")?;
            let message = message(r)?.to_vec();
            let root = match r.bytes().ok_or("root")? {
                [] => None,
                b => Some(<[u8; 32]>::try_from(b).map_err(|_| "root is 32 bytes or empty".to_string())?),
            };
            let c = participant.round1(request_id, message, root, now, &mut rand::rngs::OsRng).map_err(|e| format!("{:?}", e))?;
            let mut out = Vec::new();
            put_bytes(&mut out, &id_bytes(participant.id()));
            put_bytes(&mut out, &c.serialize().map_err(|_| "commitments".to_string())?);
            Ok(out)
        }
        OP_BTC_ROUND2 => {
            let request_id = r.u64().ok_or("request id")?;
            let package = BtcPackage::deserialize(r.bytes().ok_or("package")?).map_err(|_| "package".to_string())?;
            let share = participant.round2(request_id, &package).map_err(|e| format!("{:?}", e))?;
            let mut out = Vec::new();
            put_bytes(&mut out, &id_bytes(participant.id()));
            put_bytes(&mut out, &share.serialize());
            Ok(out)
        }
        _ => Err("unknown op".into()),
    }
}

/// `OP_BTC_ROUND1 ‖ request_id ‖ message ‖ root (32 bytes, or empty)`
pub fn encode_btc_round1(request_id: u64, message: &[u8], root: Option<[u8; 32]>) -> Vec<u8> {
    let mut out = vec![OP_BTC_ROUND1];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_bytes(&mut out, message);
    put_bytes(&mut out, root.as_ref().map(|r| r.as_slice()).unwrap_or(&[]));
    out
}

/// `OP_BTC_ROUND2 ‖ request_id ‖ package`
pub fn encode_btc_round2(request_id: u64, package: &crate::bitcoin::Package) -> Result<Vec<u8>, String> {
    let mut out = vec![OP_BTC_ROUND2];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_bytes(&mut out, &package.serialize().map_err(|_| "package".to_string())?);
    Ok(out)
}

fn read_btc_pair<T>(b: &[u8], parse: impl Fn(&[u8]) -> Option<T>) -> Option<(crate::bitcoin::Id, T)> {
    let mut r = Reader::new(b);
    let id = crate::bitcoin::Id::deserialize(r.bytes()?).ok()?;
    Some((id, parse(r.bytes()?)?))
}

/// The Bitcoin share-holders across a network: addresses only, no share.
pub struct RemoteBitcoinQuorum {
    custodians: Vec<String>,
    inner: RemoteQuorum,
}

impl RemoteBitcoinQuorum {
    pub fn for_vault(custodians: Vec<String>, vault: [u8; 32]) -> RemoteBitcoinQuorum {
        RemoteBitcoinQuorum::with_auth(custodians, auth_from_env(vault))
    }

    pub fn with_auth(
        custodians: Vec<String>,
        auth: Result<Option<(Arc<ClientKey>, Binding)>, String>,
    ) -> RemoteBitcoinQuorum {
        RemoteBitcoinQuorum { custodians: custodians.clone(), inner: RemoteQuorum::build::<crate::bitcoin::Bitcoin>(custodians, auth) }
    }
}

impl crate::bitcoin::BitcoinQuorum for RemoteBitcoinQuorum {
    fn round1(&mut self, request_id: u64, message: &[u8], root: Option<[u8; 32]>) -> BTreeMap<crate::bitcoin::Id, crate::bitcoin::Commitments> {
        let frame = encode_btc_round1(request_id, message, root);
        let mut out = BTreeMap::new();
        for addr in self.custodians.clone() {
            match self.inner.call(&addr, &frame).map(|b| read_btc_pair(&b, |x| crate::bitcoin::Commitments::deserialize(x).ok())) {
                Ok(Some((id, c))) => {
                    out.insert(id, c);
                }
                Ok(None) => eprintln!("zyn-custody: {} answered bitcoin round one with something unreadable", addr),
                Err(e) => eprintln!("zyn-custody: bitcoin round one: {}", e),
            }
        }
        out
    }

    fn round2(&mut self, request_id: u64, chosen: &[crate::bitcoin::Id], package: &crate::bitcoin::Package) -> BTreeMap<crate::bitcoin::Id, crate::bitcoin::Share> {
        let Ok(frame) = encode_btc_round2(request_id, package) else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        for addr in self.custodians.clone() {
            if let Some((id, share)) = self.inner.call(&addr, &frame).ok().and_then(|b| read_btc_pair(&b, |x| crate::bitcoin::Share::deserialize(x).ok())) {
                if chosen.contains(&id) {
                    out.insert(id, share);
                }
            }
        }
        out
    }
}

/// `OP_TREASURY_ROUND1 ‖ request_id ‖ message`
pub fn encode_treasury_round1(request_id: u64, message: &[u8]) -> Vec<u8> {
    let mut out = vec![OP_TREASURY_ROUND1];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_bytes(&mut out, message);
    out
}

/// `OP_TREASURY_REQUEST_ROUND1 ‖ request_id ‖ request`
pub fn encode_treasury_request_round1(request_id: u64, request: &[u8]) -> Vec<u8> {
    let mut out = vec![OP_TREASURY_REQUEST_ROUND1];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_bytes(&mut out, request);
    out
}

/// `OP_TREASURY_ROUND2 ‖ request_id ‖ package`
pub fn encode_treasury_round2(request_id: u64, package: &SolPackage) -> Result<Vec<u8>, String> {
    let mut out = vec![OP_TREASURY_ROUND2];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_bytes(&mut out, &package.serialize().map_err(|_| "package".to_string())?);
    Ok(out)
}

/// `OP_SOL_ROUND1 ‖ request_id ‖ message`
pub fn encode_sol_round1(request_id: u64, message: &[u8]) -> Vec<u8> {
    let mut out = vec![OP_SOL_ROUND1];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_bytes(&mut out, message);
    out
}

/// `OP_SOL_ROUND2 ‖ request_id ‖ package`
pub fn encode_sol_round2(request_id: u64, package: &SolPackage) -> Result<Vec<u8>, String> {
    let mut out = vec![OP_SOL_ROUND2];
    out.extend_from_slice(&request_id.to_be_bytes());
    put_bytes(
        &mut out,
        &package.serialize().map_err(|_| "package".to_string())?,
    );
    Ok(out)
}

pub fn read_sol_commitments(b: &[u8]) -> Option<(SolId, SolCommitments)> {
    let mut r = Reader::new(b);
    let id = SolId::deserialize(r.bytes()?).ok()?;
    Some((id, SolCommitments::deserialize(r.bytes()?).ok()?))
}

pub fn read_sol_share(b: &[u8]) -> Option<(SolId, SolShare)> {
    let mut r = Reader::new(b);
    let id = SolId::deserialize(r.bytes()?).ok()?;
    Some((id, SolShare::deserialize(r.bytes()?).ok()?))
}

/// How long a custodian waits for a frame, and how many connections it
/// holds before one has proved it is a coordinator.
#[derive(Clone, Copy, Debug)]
pub struct ServeLimits {
    /// Time allowed for a frame (counted from the moment the custodian starts
    /// waiting for it) before its bytes extend it.
    pub frame_base: std::time::Duration,
    /// Each byte received extends the deadline by `1 / min_bytes_per_sec` s,
    /// so a large frame arriving at a real link's speed is never cut off and
    /// a client trickling a byte at a time is.
    pub min_bytes_per_sec: u64,
    /// Time a new connection has to deliver its signed hello. Only a
    /// connection still inside this is evictable.
    pub hello_deadline: std::time::Duration,
    /// Connections that have not yet finished their hello. Past this, a new
    /// connection evicts the oldest of them, so idle or trickling sockets can
    /// never keep the coordinator out.
    pub max_unproven: usize,
}

/// The most a connection may send before it has proved itself. A hello is
/// about 160 bytes.
const HELLO_MAX: usize = 4 << 10;

/// What a custodian says to a first frame that is not a hello.
const HELLO_FIRST: &str = "a connection must open with a signed hello — this custodian is newer than the \
coordinator; update the coordinator";

impl Default for ServeLimits {
    fn default() -> ServeLimits {
        ServeLimits {
            frame_base: std::time::Duration::from_secs(10),
            min_bytes_per_sec: 64 << 10,
            hello_deadline: std::time::Duration::from_secs(2),
            max_unproven: 64,
        }
    }
}

/// Connections that have not yet finished their hello, oldest first.
/// The handle is a clone of the socket, kept so it can be shut down.
type Unproven = std::sync::Mutex<std::collections::VecDeque<(u64, TcpStream)>>;

/// Serve a share on a socket until killed. One thread per connection; a
/// connection may carry many requests (round one then round two).
pub fn serve(
    participant: std::sync::Arc<std::sync::Mutex<Custodian>>,
    gate: Gate,
    listener: std::net::TcpListener,
    now: fn() -> u64,
) {
    serve_with(participant, gate, listener, now, ServeLimits::default())
}

pub fn serve_with(
    participant: std::sync::Arc<std::sync::Mutex<Custodian>>,
    gate: Gate,
    listener: std::net::TcpListener,
    now: fn() -> u64,
    limits: ServeLimits,
) {
    let gate = std::sync::Arc::new(std::sync::Mutex::new(gate));
    let unproven: std::sync::Arc<Unproven> = Default::default();
    let mut next_id = 0u64;
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let Ok(handle) = stream.try_clone() else { continue };
        next_id += 1;
        let id = next_id;
        {
            let Ok(mut q) = unproven.lock() else { return };
            // The newcomer always gets in; the longest-waiting unproven
            // connection makes room. A coordinator sends its signed frame
            // the moment it connects, so it is never the longest waiting
            // while junk sits idle.
            while q.len() >= limits.max_unproven.max(1) {
                if let Some((_, old)) = q.pop_front() {
                    let _ = old.shutdown(std::net::Shutdown::Both);
                }
            }
            q.push_back((id, handle));
        }
        let p = std::sync::Arc::clone(&participant);
        let g = std::sync::Arc::clone(&gate);
        let u = std::sync::Arc::clone(&unproven);
        std::thread::spawn(move || {
            let _ = serve_conn(&p, &g, &u, id, stream, now, limits);
            if let Ok(mut q) = u.lock() {
                q.retain(|(i, _)| *i != id);
            }
        });
    }
}

/// Read one frame against a deadline: `frame_base` from now, extended by the
/// bytes actually received. The declared length is checked against
/// [`MAX_FRAME`] and the buffer grows only as bytes arrive, so a large
/// declared length costs nothing until it is sent.
fn read_frame_by(
    s: &mut TcpStream,
    base: std::time::Duration,
    limits: &ServeLimits,
    max_len: usize,
) -> std::io::Result<Option<Vec<u8>>> {
    let start = std::time::Instant::now();
    let rate = limits.min_bytes_per_sec.max(1);
    let mut received: u64 = 0;
    let deadline = |received: u64| {
        start + base + std::time::Duration::from_micros(received.saturating_mul(1_000_000) / rate)
    };
    // Read into `buf` until it holds `want` bytes or the deadline passes.
    let fill = |s: &mut TcpStream, buf: &mut Vec<u8>, want: usize, received: &mut u64| -> std::io::Result<bool> {
        let mut chunk = [0u8; 16 << 10];
        while buf.len() < want {
            let left = deadline(*received).saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "frame deadline passed"));
            }
            s.set_read_timeout(Some(left))?;
            let take = (want - buf.len()).min(chunk.len());
            match s.read(&mut chunk[..take]) {
                Ok(0) => return Ok(false),
                Ok(k) => {
                    buf.extend_from_slice(&chunk[..k]);
                    *received += k as u64;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    };
    let mut len = Vec::with_capacity(4);
    if !fill(s, &mut len, 4, &mut received)? {
        return Ok(None);
    }
    let n = u32::from_be_bytes(len[..4].try_into().expect("4 bytes")) as usize;
    if n == 0 || n > max_len {
        return Ok(None);
    }
    let mut buf = Vec::new();
    if !fill(s, &mut buf, n, &mut received)? {
        return Ok(None);
    }
    Ok(Some(buf))
}

fn write_frame(s: &mut TcpStream, status: u8, body: &[u8]) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(body.len() + 1);
    out.push(status);
    out.extend_from_slice(body);
    s.write_all(&(out.len() as u32).to_be_bytes())?;
    s.write_all(&out)?;
    s.flush()
}

fn serve_conn(
    participant: &std::sync::Mutex<Custodian>,
    gate: &std::sync::Mutex<Gate>,
    unproven: &Unproven,
    id: u64,
    mut s: TcpStream,
    now: fn() -> u64,
    limits: ServeLimits,
) -> std::io::Result<()> {
    s.set_write_timeout(Some(limits.frame_base))?;
    let poisoned = || std::io::Error::new(std::io::ErrorKind::Other, "poisoned");
    // Said once, so an old coordinator's log names the cause, and then the
    // connection is closed: a stranger does not get to keep trying.
    let refuse = |s: &mut TcpStream, e: &str| {
        eprintln!("zyn-custodian: refused a request: {}", e);
        let _ = write_frame(s, STATUS_ERR, e.as_bytes());
    };

    // 1. The hello: small, signed, and within `hello_deadline`. Until it has
    // arrived this connection is one of the unproven, and evictable. Nothing
    // large travels before it, so a coordinator is never evicted mid-upload
    // (red team Rcustody-1): its only evictable moment is a 160-byte frame.
    let Some(mut frame) = read_frame_by(&mut s, limits.hello_deadline, &limits, HELLO_MAX)? else {
        return Ok(());
    };
    // "Who are you" for a vault: the share's identifier is public, and the
    // coordinator needs it to address the hello and requests to this
    // custodian alone. Answered once, then the hello must follow.
    if frame.first() == Some(&OP_WHO) {
        let who = frame
            .get(1..33)
            .and_then(|v| <[u8; 32]>::try_from(v).ok())
            .and_then(|v| participant.lock().ok()?.identity_for(&v));
        match who {
            Some(id) if frame.len() == 33 => write_frame(&mut s, STATUS_OK, &id)?,
            _ => {
                refuse(&mut s, "this custodian holds no share of that vault");
                return Ok(());
            }
        }
        frame = match read_frame_by(&mut s, limits.hello_deadline, &limits, HELLO_MAX)? {
            Some(f) => f,
            None => return Ok(()),
        };
    }
    let opened = gate
        .lock()
        .map_err(|_| poisoned())?
        .open(&frame, now())
        .map(|o| (o.binding, o.is_hello()));
    let binding = match opened {
        Ok((b, true)) => b,
        Ok((_, false)) => {
            refuse(&mut s, HELLO_FIRST);
            return Ok(());
        }
        Err(e) => {
            refuse(&mut s, &e);
            return Ok(());
        }
    };
    match participant.lock().map_err(|_| poisoned())?.identity_for(&binding.vault) {
        None => {
            refuse(
                &mut s,
                &format!("hello is for vault {}…, of which this custodian holds no share", &hex(&binding.vault)[..16]),
            );
            return Ok(());
        }
        Some(id) if id != binding.audience => {
            refuse(
                &mut s,
                &format!(
                    "hello is addressed to custodian {}…, this is custodian {}…",
                    &hex(&binding.audience)[..16],
                    &hex(&id)[..16]
                ),
            );
            return Ok(());
        }
        Some(_) => {}
    }
    // Proven for the life of the connection: never evicted from here on.
    if let Ok(mut q) = unproven.lock() {
        q.retain(|(i, _)| *i != id);
    }
    write_frame(&mut s, STATUS_OK, &[])?;

    // 2. Requests, each still signed, fresh and for a vault held here.
    while let Some(frame) = read_frame_by(&mut s, limits.frame_base, &limits, MAX_FRAME)? {
        let opened = gate
            .lock()
            .map_err(|_| poisoned())?
            .open(&frame, now())
            .map(|o| (o.binding, o.is_hello(), o.request.to_vec()));
        let (b, request) = match opened {
            Ok((_, true, _)) => {
                refuse(&mut s, "a second hello on one connection");
                return Ok(());
            }
            Ok((b, false, request)) => (b, request),
            Err(e) => {
                refuse(&mut s, &e);
                return Ok(());
            }
        };
        let reply = participant.lock().map_err(|_| poisoned())?.handle_for(&b, &request, now());
        match reply {
            Ok(body) => write_frame(&mut s, STATUS_OK, &body)?,
            Err(e) => write_frame(&mut s, STATUS_ERR, e.as_bytes())?,
        }
    }
    Ok(())
}

// ---- the coordinator side: a Quorum over sockets ----

/// The share-holders across a network. Holds no share — only their addresses.
/// A custodian unreachable in round one is simply not counted; one that drops
/// between rounds fails the attempt, and the coordinator retries.
pub struct RemoteQuorum {
    /// Entries as configured: `host:port@<share index or 64-hex identifier>`.
    custodians: Vec<String>,
    timeout: std::time::Duration,
    /// What requests are signed with and what they are for; `Ok(None)` sends
    /// unsigned (refused by custodians of this release), `Err` fails every
    /// call with the reason rather than sending unsigned.
    auth: Result<Option<(Arc<ClientKey>, Binding)>, String>,
    /// The identifier each entry is pinned to. Signed frames go to an
    /// address only addressed to its pinned identifier, and only after the
    /// far end has said it is that custodian.
    pins: Result<BTreeMap<String, [u8; 32]>, String>,
    /// Which entry answered the last spend round one as which share: round
    /// two goes to the chosen ones only (review L5, M2).
    answered: BTreeMap<String, Identifier>,
    /// What the custodians answered when they refused, since the last spend
    /// round one: the coordinator parks the exit a refusal names.
    refusals: Vec<String>,
}

/// The address part of a custodian entry (`host:port@pin` → `host:port`).
pub fn bare(entry: &str) -> &str {
    entry.split_once('@').map(|(a, _)| a).unwrap_or(entry)
}

/// The identifier each custodian entry is pinned to: `host:port@<index>`
/// (the participant index the ceremony gave the share: 1, 2, 3…) or
/// `host:port@<64 hex>` (the serialized identifier). Entries without a pin
/// are left out, and a coordinator never signs for them. One identifier
/// pinned at two addresses is refused: then whoever answers at either could
/// receive frames addressed to that custodian.
pub fn pins_for<C: frost_core::Ciphersuite>(entries: &[String]) -> Result<BTreeMap<String, [u8; 32]>, String> {
    let mut out = BTreeMap::new();
    let mut by_id: BTreeMap<[u8; 32], &str> = BTreeMap::new();
    for e in entries {
        let Some((_, pin)) = e.split_once('@') else { continue };
        let pin = pin.trim();
        let id = if pin.len() == 64 {
            let mut b = [0u8; 32];
            for (i, x) in b.iter_mut().enumerate() {
                *x = u8::from_str_radix(&pin[i * 2..i * 2 + 2], 16)
                    .map_err(|_| format!("{}: the pin is neither a share index nor 64 hex characters", e))?;
            }
            b
        } else {
            let n: u16 = pin
                .parse()
                .map_err(|_| format!("{}: the pin is neither a share index nor 64 hex characters", e))?;
            let id = frost_core::Identifier::<C>::try_from(n).map_err(|_| format!("{}: {} is not a share index", e, n))?;
            audience_of(&id)
        };
        if let Some(other) = by_id.insert(id, e) {
            return Err(format!(
                "{} and {} are pinned to the same custodian — one identifier, one address",
                other, e
            ));
        }
        out.insert(e.clone(), id);
    }
    Ok(out)
}

/// The coordinator key and chain from the environment (`ZYN_CUSTODY_CLIENT_KEY`,
/// `ZYN_CUSTODY_CHAIN`), bound to `vault`.
pub fn auth_from_env(vault: [u8; 32]) -> Result<Option<(Arc<ClientKey>, Binding)>, String> {
    match crate::custody_auth::client_from_env() {
        Err(e) => Err(format!("{}: {}", crate::custody_auth::ENV_CLIENT_KEY, e)),
        Ok(None) => Ok(None),
        Ok(Some(k)) => {
            let chain = crate::custody_auth::chain_from_env()?;
            Ok(Some((k, Binding { chain, vault, audience: [0; 32] })))
        }
    }
}

impl RemoteQuorum {
    /// Signing as this process's coordinator key, for `vault`
    /// (`custody_auth::vault_id` of its public package).
    pub fn for_vault(custodians: Vec<String>, vault: [u8; 32]) -> RemoteQuorum {
        RemoteQuorum::with_auth(custodians, auth_from_env(vault))
    }

    /// Signing as given, or unsigned with `Ok(None)`.
    pub fn with_auth(
        custodians: Vec<String>,
        auth: Result<Option<(Arc<ClientKey>, Binding)>, String>,
    ) -> RemoteQuorum {
        RemoteQuorum::build::<Zcash>(custodians, auth)
    }

    fn build<C: frost_core::Ciphersuite>(
        custodians: Vec<String>,
        auth: Result<Option<(Arc<ClientKey>, Binding)>, String>,
    ) -> RemoteQuorum {
        RemoteQuorum {
            pins: pins_for::<C>(&custodians),
            custodians,
            timeout: std::time::Duration::from_secs(30),
            auth,
            answered: BTreeMap::new(),
            refusals: Vec::new(),
        }
    }

    /// The custodians' refusals since the last spend round one, as a clause
    /// to append to an error (empty when there were none).
    pub fn refusals_said(&self) -> String {
        if self.refusals.is_empty() {
            String::new()
        } else {
            format!(" (custodians: {})", self.refusals.join("; "))
        }
    }

    fn call(&self, entry: &str, frame: &[u8]) -> Result<Vec<u8>, String> {
        let auth = self.auth.as_ref().map_err(|e| format!("{}: {}", entry, e))?;
        let auth = match auth {
            None => None,
            Some((k, b)) => {
                let pins = self.pins.as_ref().map_err(|e| e.clone())?;
                let audience = pins.get(entry).ok_or_else(|| {
                    format!(
                        "{}: no custodian identifier pinned — write it as host:port@<share index>; \
                         nothing is signed for an address whose custodian is not known",
                        entry
                    )
                })?;
                Some((k.as_ref(), Binding { audience: *audience, ..*b }))
            }
        };
        exchange(bare(entry), frame, auth, self.timeout)
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What a custodian's error means, when what was sent was a signed request
/// and what came back is the error an older custodian gives for any op it
/// does not know.
fn explain(addr: &str, sent: &[u8], err: &str) -> String {
    let ours = matches!(sent.first(), Some(&OP_SIGNED) | Some(&OP_WHO));
    if ours && (err == "unknown op" || err == crate::custody_auth::UNSIGNED_REFUSED) {
        format!(
            "{}: this custodian does not understand signed requests — it runs a zyn-custodian older \
             than this coordinator; update it",
            addr
        )
    } else {
        format!("{}: {}", addr, err)
    }
}

/// One request on its own connection. Signed: a hello first, its answer
/// read, then the request. Unsigned (`None`): the bare frame.
fn exchange(
    addr: &str,
    frame: &[u8],
    auth: Option<(&ClientKey, Binding)>,
    timeout: std::time::Duration,
) -> Result<Vec<u8>, String> {
    let mut s = TcpStream::connect_timeout(
        &addr.parse().map_err(|_| format!("bad address {}", addr))?,
        timeout,
    )
    .map_err(|e| format!("{}: {}", addr, e))?;
    s.set_read_timeout(Some(timeout)).ok();
    s.set_write_timeout(Some(timeout)).ok();
    match auth {
        None => round_trip(&mut s, addr, frame),
        Some((key, binding)) => {
            // `binding.audience` is the custodian this address is pinned to.
            // Ask who answers here, and sign nothing unless it is that one:
            // whoever holds a port (a squatter on a sleeping custodian's
            // tunnel) must not choose whom our frames are addressed to.
            let mut who = vec![OP_WHO];
            who.extend_from_slice(&binding.vault);
            let id = round_trip(&mut s, addr, &who)?;
            if id.as_slice() != binding.audience.as_slice() {
                return Err(format!(
                    "{}: answered as custodian {}…, but this address is pinned to {}… — nothing was signed for it",
                    addr,
                    &hex(&id)[..hex(&id).len().min(16)],
                    &hex(&binding.audience)[..16]
                ));
            }
            let hello = key.seal(&crate::custody_auth::hello_request(), unix_now(), binding);
            round_trip(&mut s, addr, &hello)?;
            let reply = round_trip(&mut s, addr, &key.seal(frame, unix_now(), binding))?;
            // Every round reply opens with the answering share's identifier.
            match reply_identity(&reply) {
                Some(id) if id == binding.audience => Ok(reply),
                _ => Err(format!(
                    "{}: the reply does not come from custodian {}… it was addressed to",
                    addr,
                    &hex(&binding.audience)[..16]
                )),
            }
        }
    }
}

/// The identifier a round reply opens with (`put_bytes(id)` in every reply
/// encoder), as the 32 bytes a [`Binding`] carries.
fn reply_identity(reply: &[u8]) -> Option<[u8; 32]> {
    let mut r = Reader::new(reply);
    let id = r.bytes()?;
    let mut out = [0u8; 32];
    let n = id.len().min(32);
    out[..n].copy_from_slice(&id[..n]);
    Some(out)
}

fn round_trip(s: &mut TcpStream, addr: &str, frame: &[u8]) -> Result<Vec<u8>, String> {
    s.write_all(&(frame.len() as u32).to_be_bytes())
        .and_then(|_| s.write_all(frame))
        .map_err(|e| format!("{}: {}", addr, e))?;
    let mut len = [0u8; 4];
    s.read_exact(&mut len)
        .map_err(|_| format!("{}: no reply", addr))?;
    let n = u32::from_be_bytes(len) as usize;
    // Bounded before allocating: the far end may not be a custodian at
    // all (a dropped tunnel's port is anyone's to bind).
    if n > MAX_FRAME {
        return Err(format!("{}: reply too large ({} bytes)", addr, n));
    }
    let mut body = vec![0u8; n];
    s.read_exact(&mut body)
        .map_err(|_| format!("{}: truncated", addr))?;
    match body.first() {
        Some(&STATUS_OK) => Ok(body[1..].to_vec()),
        _ => Err(explain(addr, frame, &String::from_utf8_lossy(body.get(1..).unwrap_or_default()))),
    }
}

impl Quorum for RemoteQuorum {
    fn round1(
        &mut self,
        request_id: u64,
        sighash: [u8; 32],
        alphas: &[Randomizer<PallasBlake2b512>],
        _now: u64,
    ) -> BTreeMap<Identifier, Vec<Commitments>> {
        let frame = encode_round1(request_id, sighash, alphas);
        let mut out = BTreeMap::new();
        for addr in self.custodians.clone() {
            match self.call(&addr, &frame).map(|b| decode_commitments(&b)) {
                Ok(Some((id, commitments))) if commitments.len() == alphas.len() => {
                    out.insert(id, commitments);
                }
                Ok(_) => eprintln!(
                    "zyn-custody: {} answered round one with the wrong shape",
                    addr
                ),
                Err(e) => eprintln!("zyn-custody: round one: {}", e),
            }
        }
        out
    }

    fn round2(
        &mut self,
        request_id: u64,
        chosen: &[Identifier],
        packages: &[Package],
    ) -> BTreeMap<Identifier, Vec<Share>> {
        let Ok(frame) = encode_round2(request_id, packages) else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        // Only the chosen answered round one, but we do not track which address
        // is which id, so we ask all and keep the chosen ones' shares.
        for addr in self.custodians.clone() {
            if let Some((id, shares)) = self
                .call(&addr, &frame)
                .ok()
                .and_then(|b| decode_shares(&b))
            {
                if chosen.contains(&id) && shares.len() == packages.len() {
                    out.insert(id, shares);
                }
            }
        }
        out
    }
}

impl crate::signing::SpendQuorum for RemoteQuorum {
    fn spend_round1(
        &mut self,
        request_id: u64,
        request: &[u8],
        actions: usize,
        _now: u64,
    ) -> BTreeMap<Identifier, Vec<Commitments>> {
        let frame = encode_spend_round1(request_id, request);
        let mut out = BTreeMap::new();
        self.answered.clear();
        self.refusals.clear();
        for addr in self.custodians.clone() {
            match self.call(&addr, &frame).map(|b| decode_commitments(&b)) {
                Ok(Some((id, commitments))) if commitments.len() == actions => {
                    self.answered.insert(addr.clone(), id);
                    out.insert(id, commitments);
                }
                Ok(_) => eprintln!("zyn-custody: {} answered spend round one with the wrong shape", addr),
                // A refusal names its reason; the coordinator's log is where
                // the operator reads it.
                Err(e) => {
                    eprintln!("zyn-custody: spend round one: {}", e);
                    self.refusals.push(e);
                }
            }
        }
        out
    }

    fn spend_round2(
        &mut self,
        request_id: u64,
        chosen: &[Identifier],
        packages: &[Package],
        _now: u64,
    ) -> BTreeMap<Identifier, Vec<Share>> {
        let Ok(frame) = encode_spend_round2(request_id, packages) else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        for addr in self.custodians.clone() {
            // Only the chosen: a share asked for round two records the spend
            // (and commits an anchor's fence point) before it signs.
            if !self.answered.get(&addr).is_some_and(|id| chosen.contains(id)) {
                continue;
            }
            match self.call(&addr, &frame).map(|b| decode_shares(&b)) {
                Ok(Some((id, shares))) if chosen.contains(&id) && shares.len() == packages.len() => {
                    out.insert(id, shares);
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("zyn-custody: spend round two: {}", e);
                    self.refusals.push(e);
                }
            }
        }
        out
    }
}

/// The Solana share-holders across a network. Same posture as
/// [`RemoteQuorum`]: it holds no share, only addresses, and a custodian that
/// does not answer is simply not counted.
pub struct RemoteSolanaQuorum {
    custodians: Vec<String>,
    inner: RemoteQuorum,
}

impl RemoteSolanaQuorum {
    pub fn for_vault(custodians: Vec<String>, vault: [u8; 32]) -> RemoteSolanaQuorum {
        RemoteSolanaQuorum {
            custodians: custodians.clone(),
            inner: RemoteQuorum::build::<Solana>(custodians, auth_from_env(vault)),
        }
    }

    pub fn with_auth(
        custodians: Vec<String>,
        auth: Result<Option<(Arc<ClientKey>, Binding)>, String>,
    ) -> RemoteSolanaQuorum {
        RemoteSolanaQuorum {
            custodians: custodians.clone(),
            inner: RemoteQuorum::build::<Solana>(custodians, auth),
        }
    }
}

impl SolanaQuorum for RemoteSolanaQuorum {
    fn round1(
        &mut self,
        request_id: u64,
        message: &[u8],
        _now: u64,
    ) -> BTreeMap<SolId, SolCommitments> {
        let frame = encode_sol_round1(request_id, message);
        let mut out = BTreeMap::new();
        for addr in self.custodians.clone() {
            match self.inner.call(&addr, &frame).map(|b| read_sol_commitments(&b)) {
                Ok(Some((id, c))) => {
                    out.insert(id, c);
                }
                Ok(None) => eprintln!("zyn-custody: {} answered solana round one with something unreadable", addr),
                Err(e) => eprintln!("zyn-custody: solana round one: {}", e),
            }
        }
        out
    }

    fn round2(
        &mut self,
        request_id: u64,
        chosen: &[SolId],
        package: &SolPackage,
    ) -> BTreeMap<SolId, SolShare> {
        let Ok(frame) = encode_sol_round2(request_id, package) else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        for addr in self.custodians.clone() {
            if let Some((id, share)) = self
                .inner
                .call(&addr, &frame)
                .ok()
                .and_then(|b| read_sol_share(&b))
            {
                if chosen.contains(&id) {
                    out.insert(id, share);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ceremony::Ceremony;
    use crate::signing::orchard::{aggregate, params_for};

    fn alpha(n: u8) -> Randomizer<PallasBlake2b512> {
        let mut b = [0u8; 32];
        b[0] = n;
        Randomizer::deserialize(&b).unwrap()
    }

    /// The wire faithfully carries a full two-round signing: drive three
    /// daemons in memory through the encoders and decoders, aggregate, and
    /// verify — same result as the in-process path, having crossed the codec.
    #[test]
    fn the_protocol_round_trips_a_signature_over_the_wire() {
        let keys: Vec<_> = Ceremony::new(2, 3)
            .unwrap()
            .run(&mut rand::rngs::OsRng)
            .unwrap()
            .into_iter()
            .map(|(_, k)| k)
            .collect();
        let public = keys[0].public_package.clone();
        let group = *public.verifying_key();
        let mut daemons: Vec<Participant> = keys.into_iter().map(Participant::new).collect();
        let sighash = [0x55u8; 32];
        let alphas = [alpha(3), alpha(4)];

        // round one over the codec
        let req = encode_round1(9, sighash, &alphas);
        let mut r1 = BTreeMap::new();
        for d in &mut daemons {
            let reply = handle(d, &req, 0).unwrap();
            let (id, commits) = decode_commitments(&reply).unwrap();
            r1.insert(id, commits);
        }
        let chosen: Vec<_> = r1.keys().take(2).copied().collect();
        let packages: Vec<Package> = (0..alphas.len())
            .map(|i| Package::new(chosen.iter().map(|id| (*id, r1[id][i])).collect(), &sighash))
            .collect();

        // round two over the codec, only the chosen daemons
        let req2 = encode_round2(9, &packages).unwrap();
        let mut r2 = BTreeMap::new();
        for d in &mut daemons {
            if chosen.contains(&d.id()) {
                let reply = handle(d, &req2, 0).unwrap();
                let (id, shares) = decode_shares(&reply).unwrap();
                r2.insert(id, shares);
            }
        }
        for (i, a) in alphas.iter().enumerate() {
            let shares = chosen.iter().map(|id| (*id, r2[id][i].clone())).collect();
            let params = params_for(&group, *a);
            let sig = aggregate(&packages[i], &shares, &public, &params).unwrap();
            assert!(params
                .randomized_verifying_key()
                .verify(&sighash, &sig)
                .is_ok());
        }
    }

    /// The same for Solana: three daemons, two chosen, one message, one
    /// signature — and it verifies as ordinary ed25519, which is what the
    /// Solana runtime will check.
    #[test]
    fn the_solana_protocol_round_trips_a_signature_over_the_wire() {
        use crate::solana::custody;
        let keys: Vec<_> = custody::ceremony(2, 3, &mut rand::rngs::OsRng)
            .unwrap()
            .into_values()
            .collect();
        let public = keys[0].public_package.clone();
        let vault = custody::vault_address_of(&public);
        let mut daemons: Vec<Custodian> = keys
            .into_iter()
            .map(|k| Custodian {
                zcash: None,
                solana: Some(SolParticipant::new(k)),
                treasury: None,
                bitcoin: None,
            })
            .collect();
        let message = b"a solana settlement message".to_vec();

        let req = encode_sol_round1(9, &message);
        let mut r1 = BTreeMap::new();
        for d in &mut daemons {
            let (id, c) = read_sol_commitments(&d.handle(&req, 0).unwrap()).unwrap();
            r1.insert(id, c);
        }
        let chosen: Vec<SolId> = r1.keys().take(2).copied().collect();
        let package = SolPackage::new(chosen.iter().map(|id| (*id, r1[id])).collect(), &message);

        let req2 = encode_sol_round2(9, &package).unwrap();
        let mut r2 = BTreeMap::new();
        for d in &mut daemons {
            let Some(p) = d.solana.as_ref() else { continue };
            if chosen.contains(&p.id()) {
                let (id, share) = read_sol_share(&d.handle(&req2, 0).unwrap()).unwrap();
                r2.insert(id, share);
            }
        }
        let sig = frost_ed25519::aggregate(&package, &r2, &public).unwrap();
        let bytes: [u8; 64] = sig.serialize().unwrap().try_into().unwrap();
        custody::verify(&vault, &message, &bytes).unwrap();
    }

    /// A custodian commits its nonce to one message. Asked in round two to
    /// sign a different one under that nonce, it refuses — the coordinator is
    /// untrusted, and this is the check that says so.
    #[test]
    fn a_custodian_will_not_sign_a_message_it_did_not_commit_to() {
        use crate::solana::custody;
        let keys: Vec<_> = custody::ceremony(2, 2, &mut rand::rngs::OsRng)
            .unwrap()
            .into_values()
            .collect();
        let mut d = Custodian {
            zcash: None,
            solana: Some(SolParticipant::new(keys[0].clone())),
                treasury: None,
                bitcoin: None,
        };
        let mut other = SolParticipant::new(keys[1].clone());

        let (id, c) =
            read_sol_commitments(&d.handle(&encode_sol_round1(1, b"pay alice"), 0).unwrap())
                .unwrap();
        let c2 = other
            .round1(1, b"pay mallory".to_vec(), 0, &mut rand::rngs::OsRng)
            .unwrap();
        let swapped = SolPackage::new(
            [(id, c), (other.id(), c2)].into_iter().collect(),
            b"pay mallory",
        );
        let err = d
            .handle(&encode_sol_round2(1, &swapped).unwrap(), 0)
            .unwrap_err();
        assert!(err.contains("WrongMessage"), "{}", err);
    }

    /// A daemon holding one vault's share does not answer for the other's.
    #[test]
    fn a_daemon_refuses_ops_for_a_share_it_does_not_hold() {
        let keys = Ceremony::new(2, 2)
            .unwrap()
            .run(&mut rand::rngs::OsRng)
            .unwrap()
            .into_iter()
            .map(|(_, k)| k)
            .next()
            .unwrap();
        let mut d = Custodian {
            zcash: Some(Participant::new(keys)),
            solana: None,
                treasury: None,
                bitcoin: None,
        };
        let err = d.handle(&encode_sol_round1(1, b"anything"), 0).unwrap_err();
        assert_eq!(err, "no solana share here");
        // And it still answers for the one it does hold.
        assert!(d
            .handle(&encode_round1(1, [7u8; 32], &[alpha(1)]), 0)
            .is_ok());
    }

    /// The coordinator side, on real sockets: three daemons on loopback, a
    /// `RemoteSolanaQuorum` that holds no share, and a signature that
    /// verifies. This is the shape a sequencer actually runs.
    #[test]
    fn a_remote_quorum_signs_for_solana_over_loopback() {
        use crate::solana::custody;
        use std::sync::{Arc, Mutex};

        let keys: Vec<_> = custody::ceremony(2, 3, &mut rand::rngs::OsRng)
            .unwrap()
            .into_values()
            .collect();
        let public = keys[0].public_package.clone();
        let mut addrs = Vec::new();
        for k in keys {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            addrs.push(format!(
                "{}@{}",
                listener.local_addr().unwrap(),
                hex(&audience_of(k.key_package.identifier()))
            ));
            let c = Arc::new(Mutex::new(Custodian {
                zcash: None,
                solana: Some(SolParticipant::new(k)),
                treasury: None,
                bitcoin: None,
            }));
            let gate = test_gate();
            std::thread::spawn(move || serve(c, gate, listener, unix_now));
        }

        let message = b"one settlement, signed by machines that do not trust each other";
        let mut q = RemoteSolanaQuorum::with_auth(addrs, Ok(Some((test_key(), bound(&public)))));
        let sig = custody::sign_with(&mut q, 2, &public, message, 0).unwrap();
        custody::verify(&custody::vault_address_of(&public), message, &sig).unwrap();
    }

    /// The Taproot vault over loopback (§154): three custodians, a remote
    /// quorum with no share, a deposit address's tweak, and a signature the
    /// chain would accept for that address.
    #[test]
    fn a_remote_quorum_signs_a_taproot_deposit_spend_over_loopback() {
        use crate::bitcoin as btc;
        use std::sync::{Arc, Mutex};

        let keys: Vec<_> = btc::ceremony(2, 3, &mut rand::rngs::OsRng).unwrap().into_values().collect();
        let public = keys[0].public_package.clone();
        let mut addrs = Vec::new();
        for k in keys {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            addrs.push(format!(
                "{}@{}",
                listener.local_addr().unwrap(),
                hex(&audience_of(k.key_package.identifier()))
            ));
            let c = Arc::new(Mutex::new(Custodian { zcash: None, solana: None, treasury: None, bitcoin: Some(btc::participant::Participant::new(k)) }));
            let gate = test_gate();
            std::thread::spawn(move || serve(c, gate, listener, unix_now));
        }
        let mut q = RemoteBitcoinQuorum::with_auth(addrs, Ok(Some((test_key(), bound(&public)))));
        // sign_digest checks the aggregate against the tweaked output key.
        btc::sign_digest(&mut q, &public, 2, [5; 32], Some(btc::deposit_root(&[8; 32]))).unwrap();
        btc::sign_digest(&mut q, &public, 2, [6; 32], None).unwrap();
    }

    /// The coordinator key the loopback tests sign with, and a gate that
    /// trusts it.
    fn test_key() -> Arc<ClientKey> {
        Arc::new(ClientKey::from_seed([0x5a; 32]))
    }

    const TEST_CHAIN: u32 = 26460;

    /// Started a second ago, so requests signed in this second are after
    /// its start.
    fn test_gate() -> Gate {
        Gate::new_at(&[test_key().public()], TEST_CHAIN, unix_now() - 1).unwrap()
    }

    /// What a coordinator binds to before it learns the audience per
    /// connection.
    fn bound<C: frost_core::Ciphersuite>(public: &frost_core::keys::PublicKeyPackage<C>) -> Binding {
        Binding { chain: TEST_CHAIN, vault: crate::custody_auth::vault_id(public), audience: [0; 32] }
    }

    /// A Zcash custodian on loopback, with a handle on its state and what a
    /// request to it must be bound to.
    fn zcash_daemon(limits: ServeLimits) -> (String, Arc<std::sync::Mutex<Custodian>>, Binding) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let share = one_zcash_share();
        let b = Binding { chain: TEST_CHAIN, vault: share.vault_id(), audience: audience_of(&share.id()) };
        let c = Arc::new(std::sync::Mutex::new(Custodian {
            zcash: Some(share),
            solana: None,
            treasury: None,
            bitcoin: None,
        }));
        let served = Arc::clone(&c);
        std::thread::spawn(move || serve_with(served, test_gate(), listener, unix_now, limits));
        (addr, c, b)
    }

    /// Open a connection the way a coordinator does: who are you, signed
    /// hello addressed to the answer.
    fn proven(addr: &str, b: Binding) -> TcpStream {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let mut who = vec![OP_WHO];
        who.extend_from_slice(&b.vault);
        assert_eq!(round_trip(&mut s, addr, &who).unwrap(), b.audience.to_vec());
        round_trip(&mut s, addr, &test_key().seal(&crate::custody_auth::hello_request(), unix_now(), b)).unwrap();
        s
    }

    fn open_requests(c: &std::sync::Mutex<Custodian>) -> usize {
        c.lock().unwrap().zcash.as_ref().unwrap().open_requests()
    }

    /// Without the coordinator key, no request opens: a flood of unsigned
    /// round ones leaves the table empty, and the coordinator's own request
    /// is served after it.
    #[test]
    fn the_request_table_cannot_be_filled_without_the_key() {
        let (addr, c, b) = zcash_daemon(ServeLimits::default());
        let stranger = ClientKey::from_seed([0x11; 32]);
        for rid in 0..(crate::custodian::MAX_OPEN_REQUESTS as u64 + 10) {
            let frame = encode_round1(rid, [7u8; 32], &[alpha(1)]);
            let err = ask_with(&addr, &frame, None).unwrap_err();
            assert!(err.contains(crate::custody_auth::ENV_CLIENT_KEY), "{}", err);
            let err = ask_with(&addr, &frame, Some((&stranger, b))).unwrap_err();
            assert!(err.contains("does not trust"), "{}", err);
        }
        assert_eq!(open_requests(&c), 0);
        let frame = encode_round1(1, [7u8; 32], &[alpha(1)]);
        assert!(ask_with(&addr, &frame, Some((&test_key(), b))).is_ok());
        assert_eq!(open_requests(&c), 1);
    }

    /// A refused frame ends the connection: a stranger does not get to keep
    /// trying on a socket it already holds.
    #[test]
    fn a_refused_frame_closes_the_connection() {
        let (addr, _, _b) = zcash_daemon(ServeLimits::default());
        let mut s = TcpStream::connect(&addr).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let frame = encode_round1(1, [7u8; 32], &[alpha(1)]);
        // The first frame is answered with the refusal…
        let err = round_trip(&mut s, &addr, &frame).unwrap_err();
        assert!(err.contains("unsigned request refused"), "{}", err);
        // …and then the custodian has hung up: a second frame gets no answer.
        // (Writing may still succeed into the socket buffer; reading cannot.)
        let _ = s.write_all(&(frame.len() as u32).to_be_bytes()).and_then(|_| s.write_all(&frame));
        let mut len = [0u8; 4];
        assert!(s.read_exact(&mut len).is_err(), "a second frame on a refused connection was answered");
    }

    /// One byte at a time keeps nobody's slot: the frame has a deadline that
    /// only bytes at a real link's speed extend.
    #[test]
    fn a_trickling_client_is_dropped_at_the_deadline() {
        let (addr, _, _b) = zcash_daemon(ServeLimits {
            frame_base: std::time::Duration::from_millis(300),
            min_bytes_per_sec: 1_000,
            hello_deadline: std::time::Duration::from_millis(300),
            max_unproven: 64,
        });
        let mut s = TcpStream::connect(&addr).unwrap();
        let start = std::time::Instant::now();
        // Declares a hello-sized frame, then trickles.
        let _ = s.write_all(&200u32.to_be_bytes());
        let mut dropped = false;
        while start.elapsed() < std::time::Duration::from_secs(5) {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if s.write_all(&[0u8]).is_err() {
                dropped = true;
                break;
            }
            s.set_read_timeout(Some(std::time::Duration::from_millis(1))).unwrap();
            let mut b = [0u8; 1];
            if let Ok(0) = s.read(&mut b) {
                dropped = true;
                break;
            }
        }
        assert!(dropped, "a trickling client was still connected after 5 s");
        assert!(start.elapsed() < std::time::Duration::from_secs(3), "{:?}", start.elapsed());
    }

    /// Idle sockets cannot keep the coordinator out: more junk connections
    /// than the custodian holds unproven, all left open, and the coordinator
    /// still signs.
    #[test]
    fn the_coordinator_gets_through_while_junk_connections_are_open() {
        let (addr, c, b) = zcash_daemon(ServeLimits {
            frame_base: std::time::Duration::from_secs(60),
            min_bytes_per_sec: 64 << 10,
            hello_deadline: std::time::Duration::from_secs(60),
            max_unproven: 8,
        });
        let junk: Vec<TcpStream> = (0..32).map(|_| TcpStream::connect(&addr).unwrap()).collect();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let start = std::time::Instant::now();
        let frame = encode_round1(1, [7u8; 32], &[alpha(1)]);
        ask_with(&addr, &frame, Some((&test_key(), b))).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(open_requests(&c), 1);
        drop(junk);
    }

    /// Rollout: a coordinator of this release talking to an older custodian
    /// is told so, not shown "unknown op".
    #[test]
    fn an_old_custodian_is_named_as_old() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut len = [0u8; 4];
                let _ = s.read_exact(&mut len);
                let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
                let _ = s.read_exact(&mut body);
                // What an older daemon says to op 0x80.
                let _ = write_frame(&mut s, STATUS_ERR, b"unknown op");
            }
        });
        let b = Binding { chain: TEST_CHAIN, vault: [1; 32], audience: [0; 32] };
        let err = ask_with(&addr, &[OP_ROUND1], Some((&test_key(), b))).unwrap_err();
        assert!(err.contains("older than this coordinator"), "{}", err);
    }

    fn one_zcash_share() -> Participant {
        Participant::new(
            Ceremony::new(2, 2)
                .unwrap()
                .run(&mut rand::rngs::OsRng)
                .unwrap()
                .into_iter()
                .map(|(_, k)| k)
                .next()
                .unwrap(),
        )
    }

    /// Audience: two custodians holding shares of one vault. A frame the
    /// coordinator signed for custodian 1 — hello or request — is refused by
    /// custodian 2, so it can neither open a round nor claim a request id
    /// there.
    #[test]
    fn a_frame_signed_for_custodian_1_is_refused_by_custodian_2() {
        let keys: Vec<_> = Ceremony::new(2, 3)
            .unwrap()
            .run(&mut rand::rngs::OsRng)
            .unwrap()
            .into_iter()
            .map(|(_, k)| k)
            .collect();
        let mut daemons = Vec::new();
        for k in keys.into_iter().take(2) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let p = Participant::new(k);
            let b = Binding { chain: TEST_CHAIN, vault: p.vault_id(), audience: audience_of(&p.id()) };
            let c = Arc::new(std::sync::Mutex::new(Custodian { zcash: Some(p), solana: None, treasury: None, bitcoin: None }));
            let served = Arc::clone(&c);
            std::thread::spawn(move || serve(served, test_gate(), listener, unix_now));
            daemons.push((addr, c, b));
        }
        let (_, _, b1) = daemons[0];
        let (addr2, c2, b2) = (&daemons[1].0, &daemons[1].1, daemons[1].2);
        assert_eq!(b1.vault, b2.vault);
        assert_ne!(b1.audience, b2.audience);

        // A hello addressed to custodian 1, presented to custodian 2.
        let mut s = TcpStream::connect(addr2).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let err = round_trip(&mut s, addr2, &test_key().seal(&crate::custody_auth::hello_request(), unix_now(), b1))
            .unwrap_err();
        assert!(err.contains("addressed to custodian"), "{}", err);

        // A round one addressed to custodian 1, on a connection proven to
        // custodian 2.
        let mut s = proven(addr2, b2);
        let frame = test_key().seal(&encode_round1(1, [7u8; 32], &[alpha(1)]), unix_now(), b1);
        let err = round_trip(&mut s, addr2, &frame).unwrap_err();
        assert!(err.contains("addressed to custodian"), "{}", err);
        assert_eq!(open_requests(c2), 0, "custodian 2 opened a round addressed to custodian 1");
        // Addressed to custodian 2, it is served.
        let frame = test_key().seal(&encode_round1(1, [7u8; 32], &[alpha(1)]), unix_now(), b2);
        round_trip(&mut s, addr2, &frame).unwrap();
        assert_eq!(open_requests(c2), 1);
    }

    /// A stand-in for whoever holds a custodian's port: answers who-are-you
    /// with `answer`, says OK to everything else (opening the reply with
    /// `reply_id`), and records whether a signed frame ever reached it.
    fn fake_custodian(answer: [u8; 32], reply_id: [u8; 32]) -> (String, Arc<std::sync::atomic::AtomicBool>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let signed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&signed);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                loop {
                    let mut len = [0u8; 4];
                    if s.read_exact(&mut len).is_err() {
                        break;
                    }
                    let mut f = vec![0u8; u32::from_be_bytes(len) as usize];
                    if s.read_exact(&mut f).is_err() {
                        break;
                    }
                    if f.first() == Some(&OP_WHO) {
                        let _ = write_frame(&mut s, STATUS_OK, &answer);
                    } else {
                        if f.first() == Some(&OP_SIGNED) {
                            seen.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        let mut body = Vec::new();
                        put_bytes(&mut body, &reply_id);
                        let _ = write_frame(&mut s, STATUS_OK, &body);
                    }
                }
            }
        });
        (addr, signed)
    }

    /// A squatter on a custodian's port answers as another custodian. The
    /// coordinator, which knows whom the address is pinned to, signs nothing
    /// for it — neither a hello nor a request.
    #[test]
    fn a_fake_custodian_answering_with_another_id_gets_no_signed_frame() {
        let (pinned, other) = ([1u8; 32], [2u8; 32]);
        let (addr, signed) = fake_custodian(other, other);
        let b = Binding { chain: TEST_CHAIN, vault: [3; 32], audience: pinned };
        let err = ask_with(&addr, &encode_round1(1, [7u8; 32], &[alpha(1)]), Some((&test_key(), b))).unwrap_err();
        assert!(err.contains("pinned to"), "{}", err);
        // The same through a quorum whose entry is pinned to `pinned`.
        let entry = format!("{}@{}", addr, hex(&pinned));
        let mut q = RemoteQuorum::with_auth(vec![entry], Ok(Some((test_key(), b))));
        assert!(q.round1(1, [7u8; 32], &[alpha(1)], 0).is_empty());
        assert!(
            !signed.load(std::sync::atomic::Ordering::SeqCst),
            "a signed frame reached a port that answered as the wrong custodian"
        );
    }

    /// A reply must come from the custodian the request was addressed to.
    #[test]
    fn a_reply_from_another_identity_is_refused() {
        let (pinned, other) = ([1u8; 32], [2u8; 32]);
        let (addr, _) = fake_custodian(pinned, other);
        let b = Binding { chain: TEST_CHAIN, vault: [3; 32], audience: pinned };
        let err = ask_with(&addr, &encode_round1(1, [7u8; 32], &[alpha(1)]), Some((&test_key(), b))).unwrap_err();
        assert!(err.contains("does not come from"), "{}", err);
    }

    #[test]
    fn one_identifier_cannot_be_pinned_at_two_addresses() {
        assert!(pins_for::<Zcash>(&["127.0.0.1:1@1".into(), "127.0.0.1:2@1".into()]).is_err());
        let one = hex(&audience_of(&frost_core::Identifier::<Zcash>::try_from(1u16).unwrap()));
        assert!(pins_for::<Zcash>(&["127.0.0.1:1@1".into(), format!("127.0.0.1:2@{}", one)]).is_err());
        let pins = pins_for::<Zcash>(&["127.0.0.1:1@1".into(), "127.0.0.1:2@2".into(), "127.0.0.1:3".into()]).unwrap();
        assert_eq!(pins.len(), 2, "an unpinned entry gets no pin");
    }

    /// An address with no pin is never sent a signed frame.
    #[test]
    fn an_unpinned_custodian_gets_no_signed_frame() {
        let (addr, signed) = fake_custodian([1; 32], [1; 32]);
        let b = Binding { chain: TEST_CHAIN, vault: [3; 32], audience: [0; 32] };
        let q = RemoteQuorum::with_auth(vec![addr.clone()], Ok(Some((test_key(), b))));
        let err = q.call(&addr, &encode_round1(1, [7u8; 32], &[alpha(1)])).unwrap_err();
        assert!(err.contains("no custodian identifier pinned"), "{}", err);
        assert!(!signed.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A request before the hello is refused: nothing large travels on an
    /// unproven connection.
    #[test]
    fn the_first_frame_must_be_a_hello() {
        let (addr, c, b) = zcash_daemon(ServeLimits::default());
        let mut s = TcpStream::connect(&addr).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let frame = test_key().seal(&encode_round1(1, [7u8; 32], &[alpha(1)]), unix_now(), b);
        let err = round_trip(&mut s, &addr, &frame).unwrap_err();
        assert!(err.contains("signed hello"), "{}", err);
        assert_eq!(open_requests(&c), 0);
    }

    #[test]
    fn a_hello_for_a_vault_not_held_here_is_refused() {
        let (addr, _, b) = zcash_daemon(ServeLimits::default());
        let elsewhere = Binding { vault: [9; 32], ..b };
        let err = ask_with(&addr, &encode_round1(1, [7u8; 32], &[alpha(1)]), Some((&test_key(), elsewhere)))
            .unwrap_err();
        assert!(err.contains("holds no share"), "{}", err);
    }

    /// On a proven connection each request still names its vault, and one
    /// naming another vault does not reach this share.
    #[test]
    fn a_request_for_another_vault_is_refused() {
        let (addr, c, b) = zcash_daemon(ServeLimits::default());
        let mut s = proven(&addr, b);
        let elsewhere = Binding { vault: [9; 32], ..b };
        let frame = test_key().seal(&encode_round1(1, [7u8; 32], &[alpha(1)]), unix_now(), elsewhere);
        let err = round_trip(&mut s, &addr, &frame).unwrap_err();
        assert!(err.contains("request is for vault"), "{}", err);
        assert_eq!(open_requests(&c), 0);
        // The right vault on the same connection is served.
        let frame = test_key().seal(&encode_round1(1, [7u8; 32], &[alpha(1)]), unix_now(), b);
        round_trip(&mut s, &addr, &frame).unwrap();
        assert_eq!(open_requests(&c), 1);
    }

    /// RED Rcustody-1: a coordinator is evicted *while it is still sending its
    /// signed request*. CU-2 promises "a connection that has sent a signed
    /// request is never evicted", but a connection is unproven for the whole
    /// time its frame is in flight — the gate is not consulted until the frame
    /// has arrived in full (`serve_conn` calls `gate.open` only after
    /// `read_frame_by` returns). So the coordinator's own in-flight upload sits
    /// at the front of the unproven queue and is shut down by the next handful
    /// of bare TCP connections. A real round-two frame for an exit batch is
    /// hundreds of KB over an SSH tunnel, so the window is wide, and a process
    /// doing nothing but `connect()` in a loop keeps every exit and anchor from
    /// ever completing. Here the hole is made deterministic with a small
    /// `max_unproven` and a coordinator that has sent its length prefix and one
    /// byte (mid-upload). The test asserts the safe behaviour — an in-flight
    /// coordinator request completes — and therefore fails on the current code.
    ///
    /// Fixed by the hello: the coordinator's connection is proven by a
    /// 160-byte signed hello before any request travels, and a proven
    /// connection is never evicted. The red team's sequence is unchanged
    /// after that first step.
    #[test]
    fn an_in_flight_coordinator_is_not_evicted_by_bare_connections() {
        let (addr, c, b) = zcash_daemon(ServeLimits {
            frame_base: std::time::Duration::from_secs(10),
            min_bytes_per_sec: 64 << 10,
            hello_deadline: std::time::Duration::from_secs(2),
            max_unproven: 4,
        });

        // The coordinator connects, says hello, and begins a genuine,
        // correctly signed round one, but its frame is still arriving
        // (length prefix + 1 byte).
        let frame = test_key().seal(&encode_round1(1, [7u8; 32], &[alpha(1)]), unix_now(), b);
        let mut coord = proven(&addr, b);
        coord
            .write_all(&(frame.len() as u32).to_be_bytes())
            .unwrap();
        coord.write_all(&frame[..1]).unwrap();
        // Give the daemon's accept loop + per-conn thread a moment to place the
        // coordinator in the unproven queue and block reading the rest.
        std::thread::sleep(std::time::Duration::from_millis(150));

        // An unprivileged local process opens a few bare connections. Each new
        // connection past `max_unproven` shuts down the oldest unproven one —
        // which is the coordinator, mid-upload.
        let junk: Vec<TcpStream> = (0..6).map(|_| TcpStream::connect(&addr).unwrap()).collect();
        std::thread::sleep(std::time::Duration::from_millis(300));

        // The coordinator finishes sending its (valid, signed) request and waits
        // for its reply.
        let _ = coord.write_all(&frame[1..]);
        coord
            .set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        let mut len = [0u8; 4];
        let read = coord.read_exact(&mut len);

        drop(junk);
        // SAFE BEHAVIOUR: a coordinator that connected first and is mid-request
        // gets its reply; bare connections cannot displace it. On the current
        // code the coordinator's socket was shut down, so `read_exact` fails and
        // the request never opened.
        assert!(
            read.is_ok(),
            "the coordinator was evicted mid-request by bare unauthenticated connections: {:?}",
            read.err()
        );
        let n = u32::from_be_bytes(len) as usize;
        let mut body = vec![0u8; n];
        coord.read_exact(&mut body).unwrap();
        assert_eq!(body.first(), Some(&STATUS_OK), "coordinator did not get an OK reply");
        assert_eq!(open_requests(&c), 1, "the coordinator's request did not open");
    }

    /// A count on the wire is a claim, not a size to allocate. Four billion
    /// commitments from a custodian (or from whoever took its tunnel port)
    /// used to be a `with_capacity` the allocator refuses, which aborts the
    /// sequencer that is coordinating.
    #[test]
    fn a_reply_claiming_four_billion_commitments_is_an_error() {
        let id = one_zcash_share().id();
        let mut reply = Vec::new();
        put_bytes(&mut reply, id.serialize().as_ref());
        reply.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(decode_commitments(&reply).is_none());
        assert!(decode_shares(&reply).is_none());
    }

    #[test]
    fn a_round_one_with_a_huge_alpha_count_is_refused() {
        let mut d = one_zcash_share();
        let mut frame = vec![OP_ROUND1];
        frame.extend_from_slice(&1u64.to_be_bytes());
        put_bytes(&mut frame, &[0u8; 32]);
        frame.extend_from_slice(&u32::MAX.to_be_bytes());
        let err = handle(&mut d, &frame, 0).unwrap_err();
        assert!(err.contains("actions"), "{}", err);
        let mut frame = vec![OP_ROUND2];
        frame.extend_from_slice(&1u64.to_be_bytes());
        frame.extend_from_slice(&u32::MAX.to_be_bytes());
        let err = handle(&mut d, &frame, 0).unwrap_err();
        assert!(err.contains("actions"), "{}", err);
        assert_eq!(d.open_requests(), 0);
    }

    /// The coordinator bounds a reply before allocating for it, as the
    /// custodian bounds a request.
    #[test]
    fn a_reply_longer_than_max_frame_is_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut len = [0u8; 4];
                let _ = s.read_exact(&mut len);
                let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
                let _ = s.read_exact(&mut body);
                let _ = s.write_all(&0xFFFF_FFF0u32.to_be_bytes());
            }
        });
        let err = RemoteQuorum::with_auth(vec![addr.clone()], Ok(None))
            .call(&addr, &[OP_ROUND1])
            .unwrap_err();
        assert!(err.contains("too large"), "{}", err);
    }

    /// Open requests hold nonces in memory until round two or the TTL. A
    /// bound on them is what keeps a flood of round ones from exhausting the
    /// custodian's memory.
    #[test]
    fn open_requests_are_capped() {
        let mut d = one_zcash_share();
        for rid in 0..crate::custodian::MAX_OPEN_REQUESTS as u64 {
            handle(&mut d, &encode_round1(rid, [7u8; 32], &[alpha(1)]), 0).unwrap();
        }
        let err = handle(&mut d, &encode_round1(9_999, [7u8; 32], &[alpha(1)]), 0).unwrap_err();
        assert!(err.contains("TooManyOpen"), "{}", err);
        // Once the abandoned ones expire, a new request is served again.
        let later = crate::custodian::REQUEST_TTL_SECS + 1;
        assert!(handle(&mut d, &encode_round1(9_999, [7u8; 32], &[alpha(1)]), later).is_ok());
    }

    #[test]
    fn a_solana_message_longer_than_any_transaction_is_refused() {
        use crate::solana::custody;
        let k = custody::ceremony(2, 2, &mut rand::rngs::OsRng)
            .unwrap()
            .into_values()
            .next()
            .unwrap();
        let mut d = Custodian {
            zcash: None,
            solana: Some(SolParticipant::new(k)),
            treasury: None,
            bitcoin: None,
        };
        let big = vec![0u8; MAX_MESSAGE + 1];
        let err = d.handle(&encode_sol_round1(1, &big), 0).unwrap_err();
        assert!(err.contains("message"), "{}", err);
        assert!(d.handle(&encode_sol_round1(2, &big[..MAX_MESSAGE]), 0).is_ok());
    }

    #[test]
    fn a_malformed_frame_is_an_error_not_a_panic() {
        let mut d = Participant::new(
            Ceremony::new(2, 2)
                .unwrap()
                .run(&mut rand::rngs::OsRng)
                .unwrap()
                .into_iter()
                .map(|(_, k)| k)
                .next()
                .unwrap(),
        );
        assert!(handle(&mut d, &[], 0).is_err());
        assert!(handle(&mut d, &[OP_ROUND1], 0).is_err());
        assert!(handle(&mut d, &[99], 0).is_err());
        assert!(handle(&mut d, &[OP_SPEND_ROUND1], 0).is_err());
        assert!(handle(&mut d, &[OP_SPEND_ROUND2, 0, 0], 0).is_err());
    }

    // ---- CU-1: spend requests over the wire ----

    use crate::spend_policy::fixtures::{self as fx, Vault};
    use crate::spend_policy::{Blind, Caps, Mode};

    /// Three custodians of one vault, each with its own policy and ledger.
    fn policed(v: &Vault, blind: Blind, caps: Caps) -> Vec<Participant> {
        v.keys
            .iter()
            .map(|(_, k)| {
                let (p, _, _) = fx::policy(v, Mode::Enforce, caps);
                Participant::with_policy(k.clone(), Some(p), blind)
            })
            .collect()
    }

    fn first_package(r1: &[u8], sighash: [u8; 32], others: &[(Identifier, Vec<Commitments>)]) -> Vec<Package> {
        let (id, c) = decode_commitments(r1).unwrap();
        let mut packages = Vec::new();
        for i in 0..c.len() {
            let mut m: BTreeMap<_, _> = others.iter().map(|(oid, oc)| (*oid, oc[i])).collect();
            m.insert(id, c[i]);
            packages.push(Package::new(m, &sighash));
        }
        packages
    }

    /// The existing distributed round trip, through the spend ops: the
    /// custodians compute the sighash themselves and every vault action
    /// signs; the coordinator's signatures apply.
    #[test]
    fn spend_requests_round_trip_a_payout_in_process() {
        let v = Vault::new();
        let mut q = crate::signing::LocalQuorum::of(policed(&v, Blind::Refuse, Caps::default()));
        let (mut p, req) = fx::orchard_exit(&v, 400_000);
        let sighash = p.sighash(&fx::env()).unwrap();
        let public = v.keys[0].1.public_package.clone();
        let n = crate::payout::sign_spend_with(&mut p, &req, sighash, &mut q, 2, &v.group(), &public, fx::NOW).unwrap();
        assert_eq!(n, 2, "the real spend and the change action's spend");
        let recorded: usize = q.participants().iter().map(|p| p.policy().unwrap().ledger().entries().len()).sum();
        assert_eq!(recorded, 3, "an exit is signed by every custodian, and each recorded it");
    }

    #[test]
    fn spend_requests_round_trip_a_payout_over_loopback() {
        let v = Vault::new();
        let mut entries = Vec::new();
        for part in policed(&v, Blind::Refuse, Caps::default()) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            entries.push(format!("{}@{}", addr, hex(&audience_of(&part.id()))));
            let c = Arc::new(std::sync::Mutex::new(Custodian { zcash: Some(part), ..Default::default() }));
            std::thread::spawn(move || serve_with(c, test_gate(), listener, unix_now, ServeLimits::default()));
        }
        let public = v.keys[0].1.public_package.clone();
        let mut q = RemoteQuorum::with_auth(entries, Ok(Some((test_key(), bound(&public)))));
        let (mut p, req) = fx::ironwood_exit(&v, 300_000);
        let sighash = p.sighash(&fx::env()).unwrap();
        let n = crate::payout::sign_spend_with(&mut p, &req, sighash, &mut q, 2, &v.group(), &public, fx::NOW).unwrap();
        assert!(n >= 1);
        // The blind ops are refused by these custodians, with the reason.
        let mut blind = RemoteQuorum::with_auth(q.custodians.clone(), Ok(Some((test_key(), bound(&public)))));
        let alphas: Vec<_> = p.needs_signatures(&v.group()).iter().map(|n| n.alpha).collect();
        assert!(crate::signing::Quorum::round1(&mut blind, 1, sighash, &alphas, fx::NOW).is_empty());
    }

    #[test]
    fn a_spend_round_two_with_a_different_message_is_refused() {
        let v = Vault::new();
        let mut parts = policed(&v, Blind::Refuse, Caps::default());
        let (p, req) = fx::orchard_exit(&v, 400_000);
        let sighash = p.sighash(&fx::env()).unwrap();
        let r1b = handle(&mut parts[1], &encode_spend_round1(5, &req), fx::NOW).unwrap();
        let other = decode_commitments(&r1b).unwrap();
        let r1 = handle(&mut parts[0], &encode_spend_round1(5, &req), fx::NOW).unwrap();
        // The coordinator swaps the message: a sighash of its choosing.
        let packages = first_package(&r1, [0x66; 32], &[other.clone()]);
        let e = handle(&mut parts[0], &encode_spend_round2(5, &packages).unwrap(), fx::NOW).unwrap_err();
        assert!(e.contains("WrongMessage"), "{}", e);
        assert!(parts[0].policy().unwrap().ledger().entries().is_empty(), "nothing recorded, nothing released");
        // The right message signs (an exit: every share in the package).
        let r1 = handle(&mut parts[0], &encode_spend_round1(6, &req), fx::NOW).unwrap();
        let r1b = handle(&mut parts[1], &encode_spend_round1(6, &req), fx::NOW).unwrap();
        let r1c = handle(&mut parts[2], &encode_spend_round1(6, &req), fx::NOW).unwrap();
        let packages = first_package(&r1, sighash, &[decode_commitments(&r1b).unwrap(), decode_commitments(&r1c).unwrap()]);
        assert!(handle(&mut parts[0], &encode_spend_round2(6, &packages).unwrap(), fx::NOW).is_ok());
    }

    /// PoC B (review H2), now a regression test. Contabo plus one custodian
    /// `C` taken: the coordinator asks `{A, C}` to pay exit X from note N1,
    /// then `{B, C}` to pay X from N2. An exit is signed by every custodian,
    /// so neither pair is enough, and once all three signed X, each honest
    /// custodian refuses any other payment of it.
    #[test]
    fn poc_two_honest_custodians_each_pay_the_same_exit() {
        let v = Vault::new();
        let mut parts = policed(&v, Blind::Refuse, Caps::default());
        let e = fx::exit(fx::t_dest(1), 400_000);
        let (p1, first) = fx::pay(&v, orchard::ValuePool::Orchard, &[1_000_000], &[e.clone()], &[], crate::spend_request::SpendKind::Exit, None);
        let (_, second) = fx::pay(&v, orchard::ValuePool::Orchard, &[2_000_000], &[e.clone()], &[], crate::spend_request::SpendKind::Exit, None);
        let sighash = p1.sighash(&fx::env()).unwrap();
        // {A, C}: A is asked to sign with C alone. Refused; nothing recorded.
        let ra = handle(&mut parts[0], &encode_spend_round1(1, &first), fx::NOW).unwrap();
        let rc = handle(&mut parts[2], &encode_spend_round1(1, &first), fx::NOW).unwrap();
        let pair = first_package(&ra, sighash, &[decode_commitments(&rc).unwrap()]);
        let err = handle(&mut parts[0], &encode_spend_round2(1, &pair).unwrap(), fx::NOW).unwrap_err();
        assert!(err.contains("signed by every custodian"), "{err}");
        assert!(parts[0].policy().unwrap().ledger().entries().is_empty());
        // All three sign the first payment.
        let rs: Vec<Vec<u8>> = (0..3).map(|i| handle(&mut parts[i], &encode_spend_round1(2, &first), fx::NOW).unwrap()).collect();
        for i in 0..3 {
            let others: Vec<_> = (0..3).filter(|j| *j != i).map(|j| decode_commitments(&rs[j]).unwrap()).collect();
            let packages = first_package(&rs[i], sighash, &others);
            handle(&mut parts[i], &encode_spend_round2(2, &packages).unwrap(), fx::NOW).unwrap();
        }
        // A second payment of X from other notes: every honest custodian
        // refuses it at round one, so no pair holding one can sign it.
        for i in 0..2 {
            let err = handle(&mut parts[i], &encode_spend_round1(3, &second), fx::NOW + 1).unwrap_err();
            assert!(err.contains("paid once"), "{err}");
        }
    }

    /// Review L5: a share left out of round two's signers records nothing,
    /// commits no fence point and uses up no approval.
    #[test]
    fn a_share_not_among_the_signers_records_nothing() {
        let v = Vault::new();
        let mut parts = policed(&v, Blind::Refuse, Caps::default());
        let (p, req) = fx::anchor(&v);
        let sighash = p.sighash(&fx::env()).unwrap();
        let r0 = handle(&mut parts[0], &encode_spend_round1(9, &req), fx::NOW).unwrap();
        let r1 = handle(&mut parts[1], &encode_spend_round1(9, &req), fx::NOW).unwrap();
        let r2 = handle(&mut parts[2], &encode_spend_round1(9, &req), fx::NOW).unwrap();
        // The coordinator chose 0 and 1, and sends round two to 2 as well.
        let packages = first_package(&r0, sighash, &[decode_commitments(&r1).unwrap()]);
        let err = handle(&mut parts[2], &encode_spend_round2(9, &packages).unwrap(), fx::NOW).unwrap_err();
        assert!(err.contains("not among the signers"), "{err}");
        assert!(parts[2].policy().unwrap().ledger().entries().is_empty());
        let _ = r2;
        // An anchor needs only the threshold: the chosen two sign.
        assert!(handle(&mut parts[0], &encode_spend_round2(9, &packages).unwrap(), fx::NOW).is_ok());
    }

    #[test]
    fn a_spend_round_one_cannot_be_finished_by_a_blind_round_two() {
        let v = Vault::new();
        let mut parts = policed(&v, Blind::Allow, Caps::default());
        let (p, req) = fx::orchard_exit(&v, 400_000);
        let sighash = p.sighash(&fx::env()).unwrap();
        let r1 = handle(&mut parts[0], &encode_spend_round1(7, &req), fx::NOW).unwrap();
        let r1b = handle(&mut parts[1], &encode_spend_round1(7, &req), fx::NOW).unwrap();
        let packages = first_package(&r1, sighash, &[decode_commitments(&r1b).unwrap()]);
        // The blind round two would skip the record and the caps.
        let e = handle(&mut parts[0], &encode_round2(7, &packages).unwrap(), fx::NOW).unwrap_err();
        assert!(e.contains("other kind of round one"), "{}", e);
        // Nor does a spend round two finish a blind round one.
        let alphas: Vec<_> = p.needs_signatures(&v.group()).iter().map(|n| n.alpha).collect();
        let r1 = handle(&mut parts[0], &encode_round1(8, sighash, &alphas), fx::NOW).unwrap();
        let r1b = handle(&mut parts[1], &encode_round1(8, sighash, &alphas), fx::NOW).unwrap();
        let packages = first_package(&r1, sighash, &[decode_commitments(&r1b).unwrap()]);
        let e = handle(&mut parts[0], &encode_spend_round2(8, &packages).unwrap(), fx::NOW).unwrap_err();
        assert!(e.contains("other kind of round one"), "{}", e);
    }

    #[test]
    fn blind_ops_are_refused_once_switched_off() {
        let v = Vault::new();
        let mut parts = policed(&v, Blind::Refuse, Caps::default());
        let e = handle(&mut parts[0], &encode_round1(1, [1u8; 32], &[alpha(1)]), fx::NOW).unwrap_err();
        assert_eq!(e, crate::spend_policy::BLIND_REFUSED);
    }

    #[test]
    fn a_custodian_without_a_policy_refuses_spend_requests() {
        let v = Vault::new();
        let mut d = Participant::new(v.keys[0].1.clone());
        let (_, req) = fx::orchard_exit(&v, 400_000);
        let e = handle(&mut d, &encode_spend_round1(1, &req), fx::NOW).unwrap_err();
        assert!(e.contains("no spend policy"), "{}", e);
    }

    #[test]
    fn a_refused_spend_request_says_why_over_the_wire() {
        let v = Vault::new();
        let mut parts = policed(&v, Blind::Refuse, Caps { max_tx_zat: 1_000, max_day_zat: 1_000, max_fee_day_zat: 1_000, max_anchor_fee_day_zat: 1_000 });
        let (_, req) = fx::orchard_exit(&v, 400_000);
        let e = handle(&mut parts[0], &encode_spend_round1(1, &req), fx::NOW).unwrap_err();
        assert!(e.contains("per-transaction cap") && e.contains("zyn-custodian approve"), "{}", e);
        assert_eq!(parts[0].open_requests(), 0, "a refusal opens nothing");
    }
}

/// One request to a custodian at a bare address, signed as given (or
/// unsigned with `None`). `binding.audience` must be the identifier this
/// address is pinned to ([`pins_for`]); nothing is signed if the far end
/// answers as anyone else.
pub fn ask_with(addr: &str, frame: &[u8], auth: Option<(&ClientKey, Binding)>) -> Result<Vec<u8>, String> {
    exchange(addr, frame, auth, std::time::Duration::from_secs(20))
}
