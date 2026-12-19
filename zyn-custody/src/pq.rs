//! Post-quantum transparent receiving and spending: Bonsai (ZIPs 273, 274, 333).
//!
//! NU8 added a transparent output that only a hash-based signature can spend:
//! a *PQ output* holds a value and a 32-byte commitment to the script (the
//! *body*) that spends it, and the one body a wallet uses is "this Bonsai key
//! signs" (`0x28 · key · OP_CHECKPQSIG`). It is public money, like any
//! transparent output, but no quantum computer that breaks ECDSA can take it.
//!
//! This module is the wallet's side of it:
//!
//! - [`BonsaiKey`]: the key at ZIP 333's path from the wallet's seed, its body,
//!   commitment and address — a Unified Address whose only receiver is the PQ
//!   one (`tu1…` on mainnet), so a sender cannot quietly pay something else.
//! - [`parse_receiver`]: the PQ receiver in an address someone pastes.
//! - [`shield`]: PQ coins into one Ironwood note of the holder's own.
//! - [`pay`]: Ironwood notes into a PQ output (with Ironwood change).
//!
//! Both build v7 transactions ([`crate::v7`]), the only version that can hold
//! PQ inputs and outputs, and the Ironwood bundle in them with the `orchard`
//! crate's PCZT roles — signing each action under its own digest, as v7 asks
//! (ZIP 248: a spend signature commits to its action's index).
//!
//! Fees follow ZIP 317 Revision 3 (NU8): 1,000 zatoshis per logical action,
//! two at least; a PQ input counts one action per 800 bytes (a single-key
//! spend is 7,903 bytes, so 10), a PQ output 42 bytes of the 34 that make an
//! output action, and each Ironwood action one.

use blake2b_simd::Params;
use orchard::builder::{Builder, BundleType};
use orchard::bundle::BundleVersion;
use orchard::keys::{FullViewingKey, OutgoingViewingKey, SpendAuthorizingKey, SpendingKey};
use orchard::value::NoteValue;
use orchard::Anchor;
use zcash_address_pq::unified::{self, Container, Encoding};
use zcash_protocol::consensus::NetworkType;
use zip32::registered::{cryptovalue_from_subpath, PathElement};
use zip32::ChildIndex;

use crate::notes::{HeldNote, NoteStore};
use crate::payout::{Envelope, PayoutError, Sealed};
use crate::v7::{self, Input, PqOutput, Shielded, Spent, Transparent, Tx};

/// Format 0, the only PQ output format.
pub const FORMAT_0: u8 = 0;
/// Bonsai, the only scheme in format 0.
pub const SCHEME_BONSAI: u8 = 1;
/// The context every PQ input signature is made under (ZIP 273).
pub const SIGNING_CONTEXT: &[u8] = b"ZcashT";
/// The single-key body: push 40 bytes, the key, `OP_CHECKPQSIG`.
pub const BODY_BYTES: usize = 42;
/// A single-key input script: the pushed signature, then the pushed body.
pub const INPUT_SCRIPT_BYTES: usize = 3 + zpq_blake2_160::SIGNATURE_BYTES + 1 + BODY_BYTES;
/// What one single-key PQ input adds to a transaction: outpoint, sequence,
/// `sighashInfo` (`01 00`), the script's length (3 bytes) and the script.
pub const PQ_INPUT_BYTES: usize = 36 + 4 + 2 + 3 + INPUT_SCRIPT_BYTES;
/// ZIP 317 Revision 3's marginal fee, from NU8 on both networks.
pub const MARGINAL_FEE: u64 = 1_000;
/// The smallest PQ output relays accept (ZIP 273, relay policy).
pub const DUST: u64 = 57;
/// The one sequence number this wallet's inputs use: final, no lock time.
const SEQUENCE_FINAL: u32 = 0xFFFF_FFFF;

/// Why a PQ operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PqError(pub String);

impl core::fmt::Display for PqError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<PqError> for PayoutError {
    fn from(e: PqError) -> Self {
        PayoutError::Build(e.0)
    }
}

impl From<v7::Error> for PayoutError {
    fn from(e: v7::Error) -> Self {
        PayoutError::Envelope(e.0)
    }
}

// ------------------------------------------------------------------ keys

/// The ZIP 333 coin type: 133 on mainnet, 1 on testnet and regtest.
fn coin_type(network: NetworkType) -> u32 {
    match network {
        NetworkType::Main => 133,
        NetworkType::Test | NetworkType::Regtest => 1,
    }
}

/// ZIP 333's mode of an account's keys (ZIP 274's signer profile).
///
/// Regular keys suit a person: a budget of 2^21 signatures, and fast setup on
/// a phone. High-volume keys are for whoever signs far more than that — an
/// exchange, a pool, a custodian of a shared vault: 2^28 signatures, at the
/// cost of building the whole top tree (seconds, not milliseconds). One
/// account uses one mode, and the mode is part of the derivation, so the
/// same words give unrelated keys in the two modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mode {
    Regular,
    HighVolume,
}

impl Mode {
    /// The mode byte of ZIP 333's tag and of ZIP 274's key generation.
    pub fn byte(self) -> u8 {
        match self {
            Mode::Regular => 0,
            Mode::HighVolume => 1,
        }
    }

    pub fn from_byte(b: u8) -> Option<Mode> {
        match b {
            0 => Some(Mode::Regular),
            1 => Some(Mode::HighVolume),
            _ => None,
        }
    }

    fn key_mode(self) -> zpq_blake2_160::KeyMode {
        match self {
            Mode::Regular => zpq_blake2_160::KeyMode::Regular,
            Mode::HighVolume => zpq_blake2_160::KeyMode::Custody,
        }
    }

    /// The signatures one key of this mode may make (ZIP 274).
    pub fn signing_budget(self) -> u64 {
        match self {
            Mode::Regular => 1 << 21,
            Mode::HighVolume => 1 << 28,
        }
    }
}

/// The secret a Bonsai key is built from: ZIP 333's `K` (40 bytes) and public
/// seed `S` (20), at `m_pq / 333' / coin_type' / account' / 0' / (index', [1, 0])`
/// — scheme Bonsai, regular mode, external scope. What a wallet keeps
/// instead of the phrase.
pub fn derive_secret(seed: &[u8], network: NetworkType, account: u32, index: u32) -> Result<[u8; 60], PqError> {
    derive_secret_in(seed, network, account, index, Mode::Regular)
}

/// [`derive_secret`] in either mode: the tag is `[1, mode]`.
pub fn derive_secret_in(
    seed: &[u8],
    network: NetworkType,
    account: u32,
    index: u32,
    mode: Mode,
) -> Result<[u8; 60], PqError> {
    let hardened = |i: u32| {
        if i >= 1 << 31 {
            return Err(PqError(format!("{i} is not below 2^31")));
        }
        Ok(ChildIndex::hardened(i))
    };
    let tag = [SCHEME_BONSAI, mode.byte()];
    let path = [
        PathElement::new(hardened(coin_type(network))?, &[]),
        PathElement::new(hardened(account)?, &[]),
        PathElement::new(hardened(0)?, &[]),
        PathElement::new(hardened(index)?, &tag),
    ];
    let cv = cryptovalue_from_subpath(b"Zcash PQ transparent keys", seed, 333, &path)
        .map_err(|e| PqError(format!("cannot derive the post-quantum key: {e:?}")))?;
    let mut out = [0u8; 60];
    out.copy_from_slice(&cv[..60]);
    Ok(out)
}

/// A Bonsai signing key and what it receives at.
pub struct BonsaiKey {
    key: zpq_blake2_160::SigningKey,
    public: [u8; 40],
    mode: Mode,
}

impl BonsaiKey {
    /// The regular-mode key from [`derive_secret`]'s 60 bytes. Builds the
    /// key's top tree: a few hundred thousand hashes, well under a second
    /// natively.
    pub fn from_secret(secret: &[u8; 60]) -> BonsaiKey {
        BonsaiKey::from_secret_in(secret, Mode::Regular)
    }

    /// The key from [`derive_secret_in`]'s 60 bytes, in the mode it was
    /// derived for. A high-volume key builds its whole top tree.
    pub fn from_secret_in(secret: &[u8; 60], mode: Mode) -> BonsaiKey {
        let mut k = [0u8; 40];
        k.copy_from_slice(&secret[..40]);
        let mut s = [0u8; 20];
        s.copy_from_slice(&secret[40..]);
        let key = zpq_blake2_160::SigningKey::from_seed(mode.key_mode(), &mut k, s);
        let public = key.public_key();
        BonsaiKey { key, public, mode }
    }

    pub fn public_key(&self) -> [u8; 40] {
        self.public
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn body(&self) -> [u8; BODY_BYTES] {
        single_key_body(&self.public)
    }

    pub fn commitment(&self) -> [u8; 32] {
        commitment(&self.body())
    }

    /// The address: a Unified Address holding only this key's PQ receiver.
    pub fn address(&self, network: NetworkType) -> String {
        encode_address(&self.commitment(), network)
    }

    /// Sign `message` under `context` (FIPS 205's context string): "ZcashT"
    /// for a Zcash input, Zyn's own for a Zyn account. One key never signs
    /// both, but the context would keep them apart if it did.
    pub fn sign(&self, message: &[u8], context: &[u8]) -> Result<[u8; zpq_blake2_160::SIGNATURE_BYTES], PqError> {
        self.key
            .sign(message, context)
            .map_err(|e| PqError(format!("Bonsai signing failed: {e:?}")))
    }

    /// Sign a PQ input's digest; the input script that carries it.
    pub fn input_script(&self, digest: &[u8; 32]) -> Result<Vec<u8>, PqError> {
        let sig = self
            .key
            .sign(digest, SIGNING_CONTEXT)
            .map_err(|e| PqError(format!("Bonsai signing failed: {e:?}")))?;
        Ok(input_script(&sig, &self.body()))
    }
}

/// `0x28 · pk · 0xba`: push the 40-byte key, then `OP_CHECKPQSIG`.
pub fn single_key_body(pk: &[u8; 40]) -> [u8; BODY_BYTES] {
    let mut b = [0u8; BODY_BYTES];
    b[0] = 0x28;
    b[1..41].copy_from_slice(pk);
    b[41] = 0xba;
    b
}

/// Format 0's commitment to a body: BLAKE2b-256 under "ZcashIP273Script".
pub fn commitment(body: &[u8]) -> [u8; 32] {
    let h = Params::new().hash_length(32).personal(b"ZcashIP273Script").hash(body);
    h.as_bytes().try_into().unwrap()
}

/// The input script spending a single-key output: `4d 84 1e · sig · 2a · body`.
pub fn input_script(sig: &[u8; zpq_blake2_160::SIGNATURE_BYTES], body: &[u8; BODY_BYTES]) -> Vec<u8> {
    let mut s = Vec::with_capacity(INPUT_SCRIPT_BYTES);
    s.push(0x4d);
    s.extend_from_slice(&(zpq_blake2_160::SIGNATURE_BYTES as u16).to_le_bytes());
    s.extend_from_slice(sig);
    s.push(BODY_BYTES as u8);
    s.extend_from_slice(body);
    s
}

// --------------------------------------------------------------- thresholds

/// `OP_CHECKPQSIG`, `OP_CHECKPQSIGADD` and `OP_NUMEQUAL`.
const OP_CHECKPQSIG: u8 = 0xba;
const OP_CHECKPQSIGADD: u8 = 0xbc;
const OP_NUMEQUAL: u8 = 0x9c;
/// The most checks with a signature one PQ input may make (ZIP 273's
/// `MaxInputChecks`), so the most signatures a threshold can ask for.
pub const MAX_INPUT_CHECKS: usize = 20;
/// The most keys a threshold body here may name. ZIP 273's template allows
/// 200; a vault or a family needs a handful, and every key named is 41 bytes
/// in every spend.
pub const MAX_THRESHOLD_KEYS: usize = 20;
/// ZIP 273's `MaxInputScriptBytes`.
pub const MAX_INPUT_SCRIPT_BYTES: usize = 174_080;

/// The shortest push of `data` (ZIP 273: "each push MUST use the shortest
/// encoding"): `OP_0` for nothing, `OP_1`…`OP_16` and `OP_1NEGATE` for those
/// single bytes, then direct, `OP_PUSHDATA1`, `OP_PUSHDATA2`.
pub fn push(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 3);
    match data.len() {
        0 => out.push(0x00),
        1 if (1..=16).contains(&data[0]) => out.push(0x50 + data[0]),
        1 if data[0] == 0x81 => out.push(0x4f),
        n @ 1..=75 => {
            out.push(n as u8);
            out.extend_from_slice(data);
        }
        n @ 76..=255 => {
            out.push(0x4c);
            out.push(n as u8);
            out.extend_from_slice(data);
        }
        n => {
            out.push(0x4d);
            out.extend_from_slice(&(n as u16).to_le_bytes());
            out.extend_from_slice(data);
        }
    }
    out
}

/// `k` of `n` Bonsai keys must sign: ZIP 273's template,
/// `<A> OP_CHECKPQSIG <B> OP_CHECKPQSIGADD … OP_k OP_NUMEQUAL`.
///
/// The body is revealed when a coin is spent, as a P2SH redeem script is, so
/// the policy is public from the first spend. Whoever pays to it must keep the
/// keys' order: another order is another commitment, another address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Threshold {
    k: usize,
    keys: Vec<[u8; 40]>,
}

impl Threshold {
    /// `k` of `keys`, in this order. Two to [`MAX_THRESHOLD_KEYS`] distinct
    /// keys; `k` from 1 to the key count and at most [`MAX_INPUT_CHECKS`],
    /// since a spend needing more checks than one input allows could never
    /// be made, and nothing would stop the payment that locks coins there.
    pub fn new(k: usize, keys: Vec<[u8; 40]>) -> Result<Threshold, PqError> {
        if keys.len() < 2 || keys.len() > MAX_THRESHOLD_KEYS {
            return Err(PqError(format!("a threshold names 2 to {MAX_THRESHOLD_KEYS} keys, not {}", keys.len())));
        }
        if k == 0 || k > keys.len() || k > MAX_INPUT_CHECKS {
            return Err(PqError(format!("{k} of {} keys cannot be spent", keys.len())));
        }
        for (i, a) in keys.iter().enumerate() {
            if keys[..i].contains(a) {
                return Err(PqError(format!("key {i} is named twice")));
            }
        }
        Ok(Threshold { k, keys })
    }

    pub fn k(&self) -> usize {
        self.k
    }

    pub fn keys(&self) -> &[[u8; 40]] {
        &self.keys
    }

    pub fn body(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(self.keys.len() * 42 + 3);
        for (i, pk) in self.keys.iter().enumerate() {
            b.push(0x28);
            b.extend_from_slice(pk);
            b.push(if i == 0 { OP_CHECKPQSIG } else { OP_CHECKPQSIGADD });
        }
        // k as a minimally encoded number: OP_k to 16, a one-byte push after.
        b.extend_from_slice(&push(&[self.k as u8]));
        b.push(OP_NUMEQUAL);
        b
    }

    pub fn commitment(&self) -> [u8; 32] {
        commitment(&self.body())
    }

    /// The address paying to this threshold: a Unified Address with its one
    /// PQ receiver.
    pub fn address(&self, network: NetworkType) -> String {
        encode_address(&self.commitment(), network)
    }

    /// The input script: one argument per key in reverse key order — the
    /// signature, or an empty item for a key that does not sign — then the
    /// body. `sigs[i]` is key `i`'s; exactly `k` must be present.
    pub fn input_script(&self, sigs: &[Option<&[u8; zpq_blake2_160::SIGNATURE_BYTES]>]) -> Result<Vec<u8>, PqError> {
        if sigs.len() != self.keys.len() {
            return Err(PqError(format!("{} signature slots for {} keys", sigs.len(), self.keys.len())));
        }
        let present = sigs.iter().filter(|s| s.is_some()).count();
        if present != self.k {
            return Err(PqError(format!("{present} signatures where the threshold takes exactly {}", self.k)));
        }
        let mut s = Vec::with_capacity(self.input_script_len());
        for sig in sigs.iter().rev() {
            match sig {
                Some(sig) => s.extend_from_slice(&push(&sig[..])),
                None => s.push(0x00),
            }
        }
        s.extend_from_slice(&push(&self.body()));
        debug_assert_eq!(s.len(), self.input_script_len());
        Ok(s)
    }

    /// The length of [`Threshold::input_script`], known before anything is
    /// signed, so the fee is.
    pub fn input_script_len(&self) -> usize {
        let sig = 3 + zpq_blake2_160::SIGNATURE_BYTES;
        self.k * sig + (self.keys.len() - self.k) + push(&self.body()).len()
    }
}

/// The bytes a PQ input with an input script of `len` bytes adds to ZIP 317's
/// `P`: outpoint, sequence, `sighashInfo`, the script's length and the script.
pub fn pq_input_bytes(len: usize) -> usize {
    let compact = match len {
        0..=252 => 1,
        253..=0xffff => 3,
        _ => 5,
    };
    36 + 4 + 2 + compact + len
}

/// What signs the PQ inputs of a transaction: one key, or several of a
/// threshold, here or on other machines.
pub trait PqSigner {
    /// The commitment of the coins it spends.
    fn commitment(&self) -> [u8; 32];
    /// The length of each input script it makes.
    fn input_script_len(&self) -> usize;
    /// The input script for the PQ input whose digest is `digest`.
    fn input_script(&self, digest: &[u8; 32]) -> Result<Vec<u8>, PqError>;
}

impl PqSigner for BonsaiKey {
    fn commitment(&self) -> [u8; 32] {
        BonsaiKey::commitment(self)
    }
    fn input_script_len(&self) -> usize {
        INPUT_SCRIPT_BYTES
    }
    fn input_script(&self, digest: &[u8; 32]) -> Result<Vec<u8>, PqError> {
        BonsaiKey::input_script(self, digest)
    }
}

/// A threshold whose signatures come from `sign`: given the digest, one
/// entry per key, `Some` for those that signed. Custodians on other machines
/// fit here as well as keys in this process ([`Threshold::with_keys`]).
pub struct ThresholdSigner<'a, F>
where
    F: Fn(&[u8; 32]) -> Result<Signatures, PqError>,
{
    pub threshold: &'a Threshold,
    pub sign: F,
}

impl<F> PqSigner for ThresholdSigner<'_, F>
where
    F: Fn(&[u8; 32]) -> Result<Signatures, PqError>,
{
    fn commitment(&self) -> [u8; 32] {
        self.threshold.commitment()
    }
    fn input_script_len(&self) -> usize {
        self.threshold.input_script_len()
    }
    fn input_script(&self, digest: &[u8; 32]) -> Result<Vec<u8>, PqError> {
        let sigs = (self.sign)(digest)?;
        // Every signature offered is checked before it goes in: one bad
        // signature makes the whole spend invalid (ZIP 273), so it is better
        // refused here, naming the key.
        for (i, sig) in sigs.iter().enumerate() {
            if let (Some(sig), Some(pk)) = (sig, self.threshold.keys.get(i)) {
                if !zpq_blake2_160::verify(pk, digest, SIGNING_CONTEXT, sig) {
                    return Err(PqError(format!("key {i}'s signature does not verify")));
                }
            }
        }
        let refs: Vec<Option<&[u8; zpq_blake2_160::SIGNATURE_BYTES]>> = sigs.iter().map(|s| s.as_ref()).collect();
        self.threshold.input_script(&refs)
    }
}

/// What a threshold's signers give back for one digest: a signature or
/// nothing, per key.
pub type Signatures = Vec<Option<[u8; zpq_blake2_160::SIGNATURE_BYTES]>>;

impl Threshold {
    /// A signer from keys held here: the first `k` of the threshold's keys
    /// found among `keys` sign.
    pub fn with_keys<'a>(
        &'a self,
        keys: &'a [&'a BonsaiKey],
    ) -> ThresholdSigner<'a, impl Fn(&[u8; 32]) -> Result<Signatures, PqError> + 'a> {
        ThresholdSigner {
            threshold: self,
            sign: move |digest: &[u8; 32]| {
                let mut out = vec![None; self.keys.len()];
                let mut signed = 0;
                for (i, pk) in self.keys.iter().enumerate() {
                    if signed == self.k {
                        break;
                    }
                    if let Some(key) = keys.iter().find(|k| k.public_key() == *pk) {
                        out[i] = Some(key.sign(digest, SIGNING_CONTEXT)?);
                        signed += 1;
                    }
                }
                if signed < self.k {
                    return Err(PqError(format!("{signed} of the {} signatures needed are held here", self.k)));
                }
                Ok(out)
            },
        }
    }
}

// --------------------------------------------------------------- addresses

fn pq_network(network: NetworkType) -> zcash_protocol_pq::consensus::NetworkType {
    match network {
        NetworkType::Main => zcash_protocol_pq::consensus::NetworkType::Main,
        NetworkType::Test => zcash_protocol_pq::consensus::NetworkType::Test,
        NetworkType::Regtest => zcash_protocol_pq::consensus::NetworkType::Regtest,
    }
}

/// A Revision 2 Unified Address with one PQ receiver (Bonsai, `commitment`).
pub fn encode_address(commitment: &[u8; 32], network: NetworkType) -> String {
    let r = unified::PqP2shReceiver::from_parts(unified::PqScheme::BONSAI, *commitment);
    let ua = unified::Address::try_from_items(
        unified::Revision::R2,
        vec![unified::Uitem::Data(unified::Receiver::PqP2sh(r))],
    )
    .expect("one PQ receiver is a valid Revision 2 address");
    ua.encode(&pq_network(network))
}

/// What an address pasted by someone offers a sender.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Receiver {
    /// A PQ receiver, and no Orchard one: pay a PQ output.
    Pq { scheme: u8, commitment: [u8; 32] },
    /// An Orchard receiver beside a PQ one: ZIP 273 says pay the Orchard
    /// receiver (into Ironwood), which is private now.
    Orchard([u8; 43]),
}

/// The receiver a sender should pay in a Unified Address that holds a PQ
/// receiver, or `None` if it holds none (or is for another network).
pub fn parse_receiver(s: &str, network: NetworkType) -> Option<Receiver> {
    let (net, _rev, ua) = unified::Address::decode(s.trim()).ok()?;
    let want = pq_network(network);
    let same = net == want
        || (net == zcash_protocol_pq::consensus::NetworkType::Test
            && want == zcash_protocol_pq::consensus::NetworkType::Regtest);
    if !same {
        return None;
    }
    let items = ua.items();
    let pq = items.iter().find_map(|i| match i {
        unified::Receiver::PqP2sh(r) => Some(*r),
        _ => None,
    })?;
    if let Some(o) = items.iter().find_map(|i| match i {
        unified::Receiver::Orchard(o) => Some(*o),
        _ => None,
    }) {
        return Some(Receiver::Orchard(o));
    }
    Some(Receiver::Pq { scheme: pq.scheme().to_u8(), commitment: *pq.commitment() })
}

// ------------------------------------------------------------------- fees

/// ZIP 317 Revision 3: logical actions for `pq_inputs` single-key PQ inputs,
/// `pq_outputs` PQ outputs and `actions` Ironwood actions.
pub fn fee(pq_inputs: usize, pq_outputs: usize, actions: usize) -> u64 {
    fee_for_bytes(pq_inputs * PQ_INPUT_BYTES, pq_outputs, actions)
}

/// [`fee`] for PQ inputs of any body: `pq_input_bytes` is ZIP 273's `P`, the
/// sum of [`pq_input_bytes`] over them.
pub fn fee_for_bytes(pq_input_bytes: usize, pq_outputs: usize, actions: usize) -> u64 {
    let inputs = pq_input_bytes.div_ceil(800);
    let outputs = (pq_outputs * v7::PQ_OUTPUT_BYTES).div_ceil(34);
    MARGINAL_FEE * (inputs.max(outputs) + actions).max(2) as u64
}

// --------------------------------------------------------------- building

/// A PQ coin this wallet can spend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Coin {
    pub txid: [u8; 32],
    pub index: u32,
    pub value: u64,
    pub height: u64,
}

/// What shielding these coins would cost and land, before anything is built.
pub struct ShieldPlan {
    pub total: u64,
    pub fee: u64,
    pub net: u64,
    pub count: usize,
}

/// A shield pads its single output to two actions (`BundleType::DEFAULT`).
const SHIELD_ACTIONS: usize = 2;

pub fn plan_shield(coins: &[Coin]) -> ShieldPlan {
    plan_shield_with(coins, INPUT_SCRIPT_BYTES)
}

/// [`plan_shield`] for coins whose input scripts are `script_len` bytes
/// (a threshold's, say).
pub fn plan_shield_with(coins: &[Coin], script_len: usize) -> ShieldPlan {
    let total = coins.iter().map(|c| c.value).sum::<u64>();
    let fee = fee_for_bytes(coins.len() * pq_input_bytes(script_len), 0, SHIELD_ACTIONS);
    ShieldPlan { total, fee, net: total.saturating_sub(fee), count: coins.len() }
}

/// The parts of a v7 transaction around an Ironwood PCZT bundle, signed.
struct Parts<'a> {
    env: &'a Envelope,
    transparent: Option<Transparent>,
    spent: Spent,
    /// Signs each PQ input, given its digest.
    key: Option<&'a dyn PqSigner>,
}

/// Turn a PCZT Ironwood bundle and its transparent side into a signed,
/// proven v7 transaction. `ask` signs the wallet's own spends; padding is
/// signed with its own keys, each action under its own digest.
fn seal(
    mut bundle: orchard::pczt::Bundle,
    parts: Parts,
    ask: &SpendAuthorizingKey,
    pk: &orchard::circuit::ProvingKey,
    fee: u64,
    spent_notes: Vec<HeldNote>,
    mut rng: impl rand::RngCore + rand::CryptoRng,
) -> Result<Sealed, PayoutError> {
    let encode_actions = |b: &orchard::pczt::Bundle| -> Vec<[u8; v7::ACTION_BYTES]> {
        b.actions()
            .iter()
            .map(|a| {
                let mut o = [0u8; v7::ACTION_BYTES];
                o[0..32].copy_from_slice(&a.cv_net().to_bytes());
                o[32..64].copy_from_slice(&a.spend().nullifier().to_bytes());
                o[64..96].copy_from_slice(&<[u8; 32]>::from(a.spend().rk()));
                o[96..128].copy_from_slice(&a.output().cmx().to_bytes());
                let n = a.output().encrypted_note();
                o[128..160].copy_from_slice(&n.epk_bytes);
                o[160..740].copy_from_slice(&n.enc_ciphertext);
                o[740..820].copy_from_slice(&n.out_ciphertext);
                o
            })
            .collect()
    };
    let value_balance = i64::try_from(*bundle.value_sum())
        .map_err(|_| PayoutError::Envelope("value balance out of range".into()))?;
    let transparent_delta = parts.transparent.as_ref().map_or(0i64, |t| {
        parts.spent.pq.iter().map(|c| c.value).sum::<i64>() + parts.spent.legacy.iter().map(|c| c.0).sum::<i64>()
            - t.pq_out.iter().map(|o| o.value).sum::<i64>()
            - t.vout.iter().map(|o| o.value).sum::<i64>()
    });
    let fee = i64::try_from(fee).map_err(|_| PayoutError::Build("fee".into()))?;
    if transparent_delta + value_balance - fee != 0 {
        return Err(PayoutError::Build(format!(
            "does not balance: transparent {transparent_delta}, Ironwood {value_balance}, fee {fee}"
        )));
    }
    let deltas = [
        (v7::BUNDLE_TRANSPARENT, transparent_delta),
        (v7::BUNDLE_IRONWOOD, value_balance),
        (v7::BUNDLE_FEE, -fee),
    ]
    .into_iter()
    .filter(|d| d.1 != 0)
    .map(|(k, v)| (k, 0, v))
    .collect();
    let mut tx = Tx {
        branch: u32::from(parts.env.branch),
        expiry: parts.env.expiry.into(),
        deltas,
        transparent: parts.transparent,
        orchard: None,
        ironwood: Some(Shielded {
            actions: encode_actions(&bundle),
            flags: bundle.flag_byte(),
            anchor: bundle.anchor().to_bytes(),
            proof: Vec::new(),
            spend_auth_sigs: Vec::new(),
            binding_sig: (Vec::new(), [0u8; 64]),
        }),
        opaque: Vec::new(),
    };

    // Every digest is over the effects alone, so all of them exist before
    // anything is signed or proven.
    let n = bundle.actions().len();
    let digests = (0..n)
        .map(|i| tx.spend_auth_digest(&parts.spent, v7::BUNDLE_IRONWOOD, i))
        .collect::<Result<Vec<_>, _>>()?;
    let binding = tx.binding_digest(&parts.spent, v7::BUNDLE_IRONWOOD)?;

    // Padding keys, before finalizing takes them out of the bundle.
    let dummies: Vec<Option<SpendingKey>> =
        bundle.actions().iter().map(|a| *a.spend().dummy_sk()).collect();
    bundle
        .finalize_io(binding, &mut rng)
        .map_err(|e| PayoutError::Envelope(format!("{e:?}")))?;
    bundle
        .create_proof(pk, &mut rng)
        .map_err(|e| PayoutError::Envelope(format!("{e:?}")))?;
    let mut signed = 0;
    for (i, action) in bundle.actions_mut().iter_mut().enumerate() {
        // Finalizing signed the padding under one digest; v7 wants each
        // action's own. Then the wallet's own spends.
        if let Some(sk) = &dummies[i] {
            action
                .sign(digests[i], &SpendAuthorizingKey::from(sk), &mut rng)
                .map_err(|e| PayoutError::Envelope(format!("padding {i}: {e:?}")))?;
        } else if action.sign(digests[i], ask, &mut rng).is_ok() {
            signed += 1;
        }
    }
    if signed != spent_notes.len() {
        return Err(PayoutError::Build(format!(
            "signed {signed} spends for {} notes",
            spent_notes.len()
        )));
    }

    let ironwood = tx.ironwood.as_mut().expect("set above");
    for (i, a) in bundle.actions().iter().enumerate() {
        let sig = a.spend().spend_auth_sig().clone().ok_or(PayoutError::BadSignature)?;
        let rk = a.spend().rk();
        if rk.verify(&digests[i], &sig).is_err() {
            return Err(PayoutError::BadSignature);
        }
        ironwood.spend_auth_sigs.push((v7::SIGHASH_INFO_V0.to_vec(), <[u8; 64]>::from(&sig)));
    }
    let bsk = bundle.bsk().clone().ok_or(PayoutError::Envelope("no binding key".into()))?;
    let bsig = bsk.sign(&mut rng, &binding);
    ironwood.binding_sig = (v7::SIGHASH_INFO_V0.to_vec(), <[u8; 64]>::from(&bsig));
    ironwood.proof = bundle
        .zkproof()
        .as_ref()
        .ok_or(PayoutError::Envelope("no proof".into()))?
        .as_ref()
        .to_vec();

    // The PQ inputs, each under its own digest.
    if let Some(key) = parts.key {
        let count = tx.transparent.as_ref().map_or(0, |t| t.pq_in.len());
        let mut auths = Vec::with_capacity(count);
        for i in 0..count {
            let d = tx.pq_input_digest(&parts.spent, i)?;
            auths.push(v7::InputAuth { sighash_info: v7::SIGHASH_INFO_V0.to_vec(), script_sig: key.input_script(&d)? });
        }
        tx.transparent.as_mut().expect("counted above").pq_auth = auths;
    }

    let bytes = tx.write();
    Ok(Sealed { txid: tx.txid_digest()?, bytes, spent: spent_notes })
}

/// Every coin in, one Ironwood note at `to` out. The holder's own address,
/// as a transparent shield is: Bonsai funds leave for the shielded pool and
/// nowhere else from this wallet.
#[allow(clippy::too_many_arguments)]
pub fn shield(
    key: &BonsaiKey,
    coins: &[Coin],
    to: orchard::Address,
    fvk: &FullViewingKey,
    ask: &SpendAuthorizingKey,
    ovk: Option<OutgoingViewingKey>,
    version: BundleVersion,
    pk: &orchard::circuit::ProvingKey,
    env: &Envelope,
    rng: impl rand::RngCore + rand::CryptoRng,
) -> Result<Sealed, PayoutError> {
    shield_with(key, coins, to, fvk, ask, ovk, version, pk, env, rng)
}

/// [`shield`] for coins any [`PqSigner`] spends: a threshold's, signed here
/// or by its holders elsewhere. All the coins pay to the signer's commitment.
#[allow(clippy::too_many_arguments)]
pub fn shield_with(
    key: &dyn PqSigner,
    coins: &[Coin],
    to: orchard::Address,
    fvk: &FullViewingKey,
    ask: &SpendAuthorizingKey,
    ovk: Option<OutgoingViewingKey>,
    version: BundleVersion,
    pk: &orchard::circuit::ProvingKey,
    env: &Envelope,
    mut rng: impl rand::RngCore + rand::CryptoRng,
) -> Result<Sealed, PayoutError> {
    if coins.is_empty() {
        return Err(PayoutError::Build("no post-quantum coins to shield".into()));
    }
    let plan = plan_shield_with(coins, key.input_script_len());
    if plan.net == 0 {
        return Err(PayoutError::Build(format!(
            "{} zat across {} coin(s) does not cover the {} zat fee",
            plan.total, plan.count, plan.fee
        )));
    }
    let mut builder = Builder::new(BundleType::DEFAULT, version, version.default_flags(), Anchor::empty_tree())
        .map_err(|e| PayoutError::Build(format!("{e:?}")))?;
    builder
        .add_change_output(fvk.clone(), ovk, to, NoteValue::from_raw(plan.net), [0u8; 512])
        .map_err(|e| PayoutError::Build(format!("{e:?}")))?;
    let (bundle, _) = builder.build_for_pczt(&mut rng).map_err(|e| PayoutError::Build(format!("{e:?}")))?;
    if bundle.actions().len() != SHIELD_ACTIONS {
        return Err(PayoutError::Build("a shield is not two actions".into()));
    }
    let commitment = key.commitment();
    let transparent = Transparent {
        pq_in: coins.iter().map(|c| Input { txid: c.txid, index: c.index, sequence: SEQUENCE_FINAL }).collect(),
        lock_time: 0,
        ..Default::default()
    };
    let spent = Spent {
        legacy: Vec::new(),
        pq: coins
            .iter()
            .map(|c| PqOutput { value: c.value as i64, format: FORMAT_0, scheme: SCHEME_BONSAI, commitment })
            .collect(),
    };
    seal(bundle, Parts { env, transparent: Some(transparent), spent, key: Some(key) }, ask, pk, plan.fee, Vec::new(), rng)
}

/// Pay `zatoshi` to a PQ receiver from Ironwood notes, change back to
/// `change_to`.
#[allow(clippy::too_many_arguments)]
pub fn pay(
    store: &NoteStore,
    fvk: &FullViewingKey,
    ask: &SpendAuthorizingKey,
    ovk: Option<OutgoingViewingKey>,
    scheme: u8,
    commitment: [u8; 32],
    zatoshi: u64,
    change_to: orchard::Address,
    version: BundleVersion,
    pk: &orchard::circuit::ProvingKey,
    env: &Envelope,
    mut rng: impl rand::RngCore + rand::CryptoRng,
) -> Result<Sealed, PayoutError> {
    if zatoshi < DUST {
        return Err(PayoutError::Build(format!("{zatoshi} zat is below the {DUST} zat a post-quantum output needs")));
    }
    if version.value_pool() != orchard::ValuePool::Ironwood {
        return Err(PayoutError::Build("post-quantum payments are paid from Ironwood".into()));
    }
    // The fee depends on the action count, which depends on whether there is
    // change, which depends on the fee.
    let mut fee = fee(0, 1, 2);
    for _ in 0..3 {
        let notes = store.select(zatoshi + fee)?;
        let held: u64 = notes.iter().map(HeldNote::value).sum();
        let change = held - zatoshi - fee;
        let actions = notes.len().max(usize::from(change > 0)).max(2);
        let needed = self::fee(0, 1, actions);
        if needed != fee {
            fee = needed;
            continue;
        }
        let mut builder = Builder::new(BundleType::DEFAULT, version, version.default_flags(), store.anchor()?)
            .map_err(|e| PayoutError::Build(format!("{e:?}")))?;
        for n in &notes {
            builder
                .add_spend(fvk.clone(), n.note, store.witness(n.position)?)
                .map_err(|e| PayoutError::Build(format!("{e:?}")))?;
        }
        if change > 0 {
            builder
                .add_change_output(fvk.clone(), ovk.clone(), change_to, NoteValue::from_raw(change), [0u8; 512])
                .map_err(|e| PayoutError::Build(format!("{e:?}")))?;
        }
        let (bundle, _) = builder.build_for_pczt(&mut rng).map_err(|e| PayoutError::Build(format!("{e:?}")))?;
        let transparent = Transparent {
            pq_out: vec![PqOutput { value: zatoshi as i64, format: FORMAT_0, scheme, commitment }],
            ..Default::default()
        };
        return seal(
            bundle,
            Parts { env, transparent: Some(transparent), spent: Spent::default(), key: None },
            ask,
            pk,
            fee,
            notes,
            rng,
        );
    }
    Err(PayoutError::Build("fee did not converge".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    mod vectors {
        #![allow(dead_code)]
        include!("testdata/zip_0333.rs");
    }

    #[test]
    fn keys_bodies_and_receivers_match_the_zip_333_vectors() {
        let mut checked = 0;
        for v in vectors::TEST_VECTORS {
            // This wallet derives external, regular-mode Bonsai keys only.
            if v.scope != 0 || v.scheme != SCHEME_BONSAI || v.mode != 0 {
                continue;
            }
            let network = match v.network {
                "mainnet" => NetworkType::Main,
                "testnet" => NetworkType::Test,
                _ => NetworkType::Regtest,
            };
            let secret = derive_secret(v.seed, network, v.account, v.index).unwrap();
            assert_eq!(&secret[..40], &v.k);
            assert_eq!(&secret[40..], &v.s);
            let key = BonsaiKey::from_secret(&secret);
            assert_eq!(key.public_key(), v.public_key);
            assert_eq!(key.body(), v.body);
            assert_eq!(v.receiver[0], SCHEME_BONSAI);
            assert_eq!(key.commitment(), v.receiver[1..]);
            checked += 1;
        }
        assert!(checked >= 2, "{checked}");
    }

    #[test]
    fn an_address_carries_its_commitment_and_nothing_else() {
        let key = BonsaiKey::from_secret(&[7u8; 60]);
        for network in [NetworkType::Main, NetworkType::Test] {
            let a = key.address(network);
            assert!(a.starts_with(if network == NetworkType::Main { "tu1" } else { "tutest1" }) || a.starts_with("tu"), "{a}");
            assert_eq!(
                parse_receiver(&a, network),
                Some(Receiver::Pq { scheme: SCHEME_BONSAI, commitment: key.commitment() })
            );
            let other = if network == NetworkType::Main { NetworkType::Test } else { NetworkType::Main };
            assert_eq!(parse_receiver(&a, other), None);
        }
    }

    #[test]
    fn a_signed_input_verifies_and_has_zip_273s_size() {
        let key = BonsaiKey::from_secret(&[9u8; 60]);
        let d = [5u8; 32];
        let s = key.input_script(&d).unwrap();
        assert_eq!(s.len(), 7_858);
        assert_eq!(PQ_INPUT_BYTES, 7_903);
        let sig = &s[3..3 + zpq_blake2_160::SIGNATURE_BYTES];
        assert!(zpq_blake2_160::verify(&key.public_key(), &d, SIGNING_CONTEXT, sig));
        assert_eq!(&s[s.len() - BODY_BYTES..], &key.body());
    }

    use crate::payout::{proving_key, verifying_key, NU8_BRANCH_ID};
    use orchard::keys::Scope;
    use orchard::note::{ExtractedNoteCommitment, RandomSeed, Rho};
    use zcash_protocol::consensus::Network;

    /// Everything a validator would check of a built transaction that this
    /// crate can: it reads back to the same bytes and txid, the books
    /// balance, every PQ input's Bonsai signature and every action's spend
    /// signature verify under their own v7 digests, and the Ironwood
    /// bundle's binding signature and proof verify.
    fn check(sealed: &Sealed, spent: &Spent, version: BundleVersion, key: Option<&BonsaiKey>) -> Tx {
        let (tx, len) = Tx::read(&sealed.bytes).unwrap();
        assert_eq!(len, sealed.bytes.len());
        assert_eq!(tx.write(), sealed.bytes);
        assert_eq!(tx.txid_digest().unwrap(), sealed.txid);
        assert_eq!(tx.deltas.iter().map(|d| d.2).sum::<i64>(), 0, "deltas balance");
        let t = tx.transparent.as_ref().unwrap();
        for (i, a) in t.pq_auth.iter().enumerate() {
            let d = tx.pq_input_digest(spent, i).unwrap();
            let sig = &a.script_sig[3..3 + zpq_blake2_160::SIGNATURE_BYTES];
            assert!(zpq_blake2_160::verify(&key.unwrap().public_key(), &d, SIGNING_CONTEXT, sig));
        }
        let b = tx.ironwood.as_ref().unwrap();
        let read = crate::txread::read_v7(&sealed.bytes).unwrap();
        let actions: Vec<_> = read
            .ironwood
            .into_iter()
            .zip(&b.spend_auth_sigs)
            .enumerate()
            .map(|(i, (a, (_, sig)))| {
                let sig = orchard::primitives::redpallas::Signature::from(*sig);
                let d = tx.spend_auth_digest(spent, v7::BUNDLE_IRONWOOD, i).unwrap();
                assert!(a.rk().verify(&d, &sig).is_ok(), "action {i}");
                a.map(|()| sig)
            })
            .collect();
        let bundle = orchard::Bundle::try_from_parts(
            nonempty::NonEmpty::from_vec(actions).unwrap(),
            orchard::bundle::Flags::from_byte(b.flags, version).unwrap(),
            zcash_protocol::value::ZatBalance::from_i64(tx.delta(v7::BUNDLE_IRONWOOD)).unwrap(),
            Option::from(Anchor::from_bytes(b.anchor)).unwrap(),
            orchard::bundle::Authorized::from_parts(
                orchard::circuit::Proof::new(b.proof.clone()),
                orchard::primitives::redpallas::Signature::from(b.binding_sig.1),
            ),
            version,
        )
        .unwrap();
        let binding = tx.binding_digest(spent, v7::BUNDLE_IRONWOOD).unwrap();
        assert!(bundle.binding_validating_key().verify(&binding, bundle.authorization().binding_signature()).is_ok());
        bundle.verify_proof(&verifying_key(version)).expect("the proof verifies");
        tx
    }

    fn nu8_testnet() -> (Envelope, BundleVersion) {
        let env = Envelope::next(Network::TestNetwork, 4_760_000, NU8_BRANCH_ID).unwrap();
        let version = env.bundle_version_for(orchard::ValuePool::Ironwood).unwrap();
        (env, version)
    }

    #[test]
    fn a_shield_of_bonsai_coins_verifies() {
        let (env, version) = nu8_testnet();
        let sk = SpendingKey::from_bytes([3u8; 32]).unwrap();
        let fvk = FullViewingKey::from(&sk);
        let to = fvk.address_at(0u32, Scope::External);
        let key = BonsaiKey::from_secret(&[1u8; 60]);
        let coins = [
            Coin { txid: [2u8; 32], index: 1, value: 500_000, height: 4_750_000 },
            Coin { txid: [4u8; 32], index: 0, value: 20_000, height: 4_750_001 },
        ];
        let pk = proving_key(version);
        let sealed = shield(
            &key,
            &coins,
            to,
            &fvk,
            &SpendAuthorizingKey::from(&sk),
            Some(fvk.to_ovk(Scope::External)),
            version,
            &pk,
            &env,
            rand::rngs::OsRng,
        )
        .unwrap();
        let commitment = key.commitment();
        let spent = Spent {
            legacy: Vec::new(),
            pq: coins.iter().map(|c| PqOutput { value: c.value as i64, format: 0, scheme: 1, commitment }).collect(),
        };
        let tx = check(&sealed, &spent, version, Some(&key));
        assert_eq!(tx.fee(), fee(2, 0, 2) as i64);
        assert_eq!(tx.fee(), 22_000);
        assert_eq!(tx.delta(v7::BUNDLE_TRANSPARENT), 520_000);
        assert_eq!(tx.delta(v7::BUNDLE_IRONWOOD), -(520_000 - 22_000));
        assert_eq!(tx.transparent.as_ref().unwrap().pq_in.len(), 2);
        assert_eq!(tx.expiry, u32::from(env.expiry));
    }

    #[test]
    fn a_payment_to_a_bonsai_address_verifies() {
        let (env, version) = nu8_testnet();
        let sk = SpendingKey::from_bytes([3u8; 32]).unwrap();
        let fvk = FullViewingKey::from(&sk);
        let me = fvk.address_at(0u32, Scope::External);
        let rho = Rho::from_bytes(&[5u8; 32]).unwrap();
        let note = orchard::Note::from_parts(
            me,
            NoteValue::from_raw(1_000_000),
            rho,
            RandomSeed::from_bytes([6u8; 32], &rho).unwrap(),
            version.note_version(),
        )
        .unwrap();
        let mut store = NoteStore::new();
        store.begin_block(1);
        let pos = store.append(&ExtractedNoteCommitment::from(note.commitment()), true).unwrap();
        store.hold(note, pos, 1, [1u8; 32]);
        store.finish_block(1);

        let to = BonsaiKey::from_secret(&[8u8; 60]);
        let pk = proving_key(version);
        let sealed = pay(
            &store,
            &fvk,
            &SpendAuthorizingKey::from(&sk),
            Some(fvk.to_ovk(Scope::External)),
            SCHEME_BONSAI,
            to.commitment(),
            300_000,
            me,
            version,
            &pk,
            &env,
            rand::rngs::OsRng,
        )
        .unwrap();
        assert_eq!(sealed.spent.len(), 1);
        let tx = check(&sealed, &Spent::default(), version, None);
        let t = tx.transparent.as_ref().unwrap();
        assert_eq!(t.pq_out, vec![PqOutput { value: 300_000, format: 0, scheme: 1, commitment: to.commitment() }]);
        assert!(t.pq_in.is_empty() && t.vin.is_empty() && t.pq_auth.is_empty());
        assert_eq!(tx.fee(), 4_000);
        assert_eq!(tx.delta(v7::BUNDLE_IRONWOOD), 304_000);
    }

    #[test]
    fn high_volume_keys_match_the_zip_333_vectors() {
        let mut checked = 0;
        for v in vectors::TEST_VECTORS {
            if v.scope != 0 || v.scheme != SCHEME_BONSAI || v.mode != 1 {
                continue;
            }
            let network = match v.network {
                "mainnet" => NetworkType::Main,
                "testnet" => NetworkType::Test,
                _ => NetworkType::Regtest,
            };
            let secret = derive_secret_in(v.seed, network, v.account, v.index, Mode::HighVolume).unwrap();
            assert_eq!(&secret[..40], &v.k);
            assert_eq!(&secret[40..], &v.s);
            let key = BonsaiKey::from_secret_in(&secret, Mode::HighVolume);
            assert_eq!(key.mode(), Mode::HighVolume);
            assert_eq!(key.public_key(), v.public_key);
            assert_eq!(key.body(), v.body);
            assert_eq!(key.commitment(), v.receiver[1..]);
            // A high-volume key's signature is an ordinary Bonsai signature.
            let d = [0x42u8; 32];
            let s = key.input_script(&d).unwrap();
            assert!(zpq_blake2_160::verify(&key.public_key(), &d, SIGNING_CONTEXT, &s[3..3 + zpq_blake2_160::SIGNATURE_BYTES]));
            // The same words in the other mode are another key.
            let regular = derive_secret(v.seed, network, v.account, v.index).unwrap();
            assert_ne!(BonsaiKey::from_secret(&regular).public_key(), key.public_key());
            checked += 1;
        }
        assert!(checked >= 1, "{checked}");
        assert_eq!(Mode::from_byte(1), Some(Mode::HighVolume));
        assert_eq!(Mode::from_byte(2), None);
        assert_eq!(Mode::HighVolume.signing_budget(), 1 << 28);
    }

    #[test]
    fn pushes_are_minimal() {
        assert_eq!(push(&[]), vec![0x00]);
        assert_eq!(push(&[2]), vec![0x52]);
        assert_eq!(push(&[16]), vec![0x60]);
        assert_eq!(push(&[17]), vec![0x01, 17]);
        assert_eq!(push(&[0x81]), vec![0x4f]);
        assert_eq!(push(&[0u8; 75])[0], 75);
        assert_eq!(&push(&[0u8; 76])[..2], &[0x4c, 76]);
        assert_eq!(&push(&[0u8; 7_812])[..3], &[0x4d, 0x84, 0x1e]);
    }

    /// The part of ZIP 273's evaluation a threshold spend exercises, written
    /// from the ZIP: split the input script into pushes (each minimal), check
    /// the body against the commitment, run the body with the arguments as
    /// the stack (first at the bottom), charge the check budget, and require
    /// one true item at the end. Anything else in a body is refused, so a
    /// body this passes uses nothing it does not model.
    fn evaluate(script: &[u8], commitment_: &[u8; 32], digest: &[u8; 32]) -> Result<(), String> {
        fn pushes(b: &[u8]) -> Result<Vec<Vec<u8>>, String> {
            let mut out = Vec::new();
            let mut i = 0;
            while i < b.len() {
                let op = b[i];
                i += 1;
                let item = match op {
                    0x00 => Vec::new(),
                    0x01..=0x4b => {
                        let n = op as usize;
                        let d = b.get(i..i + n).ok_or("short push")?.to_vec();
                        i += n;
                        d
                    }
                    0x4c | 0x4d => {
                        let w = if op == 0x4c { 1 } else { 2 };
                        let len = b.get(i..i + w).ok_or("short length")?;
                        let n = if w == 1 { len[0] as usize } else { u16::from_le_bytes([len[0], len[1]]) as usize };
                        i += w;
                        let d = b.get(i..i + n).ok_or("short push")?.to_vec();
                        i += n;
                        d
                    }
                    0x4f => vec![0x81],
                    0x51..=0x60 => vec![op - 0x50],
                    _ => return Err(format!("{op:#x} is not a push")),
                };
                if push(&item) != b[i - push(&item).len()..i] {
                    return Err("a push is not minimal".into());
                }
                out.push(item);
            }
            Ok(out)
        }
        fn num(item: &[u8]) -> Result<i64, String> {
            if item.len() > 4 {
                return Err("number longer than four bytes".into());
            }
            if item.is_empty() {
                return Ok(0);
            }
            // Minimal: no needless trailing zero byte.
            if item[item.len() - 1] & 0x7f == 0 && (item.len() == 1 || item[item.len() - 2] & 0x80 == 0) {
                return Err("number not minimal".into());
            }
            let mut v: i64 = 0;
            for (k, b) in item.iter().enumerate() {
                v |= i64::from(*b) << (8 * k);
            }
            let top = 0x80i64 << (8 * (item.len() - 1));
            Ok(if v & top != 0 { -(v & !top) } else { v })
        }
        let enc = |n: i64| -> Vec<u8> {
            if n == 0 {
                return Vec::new();
            }
            let mut v = Vec::new();
            let mut a = n.unsigned_abs();
            while a > 0 {
                v.push((a & 0xff) as u8);
                a >>= 8;
            }
            if v[v.len() - 1] & 0x80 != 0 {
                v.push(if n < 0 { 0x80 } else { 0 });
            } else if n < 0 {
                let l = v.len() - 1;
                v[l] |= 0x80;
            }
            v
        };
        let mut items = pushes(script)?;
        let body = items.pop().ok_or("no body")?;
        if commitment(&body) != *commitment_ {
            return Err("the body does not hash to the commitment".into());
        }
        let mut budget = (script.len() / zpq_blake2_160::SIGNATURE_BYTES).min(MAX_INPUT_CHECKS);
        let mut stack = items;
        let mut ops = 0;
        let mut i = 0;
        while i < body.len() {
            let op = body[i];
            match op {
                0x01..=0x4b | 0x00 | 0x4c | 0x4d | 0x4f | 0x51..=0x60 => {
                    // One push of the body, minimal and at most 520 bytes.
                    let start = i;
                    let mut j = i + 1;
                    let n = match op {
                        0x01..=0x4b => op as usize,
                        0x4c => {
                            j += 1;
                            body[i + 1] as usize
                        }
                        0x4d => {
                            j += 2;
                            u16::from_le_bytes([body[i + 1], body[i + 2]]) as usize
                        }
                        _ => 0,
                    };
                    let one = pushes(&body[start..j + n])?;
                    if one[0].len() > 520 {
                        return Err("body literal over 520 bytes".into());
                    }
                    stack.push(one[0].clone());
                    i = j + n;
                    continue;
                }
                OP_CHECKPQSIG | OP_CHECKPQSIGADD => {
                    ops += 1;
                    let pk = stack.pop().ok_or("empty stack")?;
                    let n = if op == OP_CHECKPQSIGADD { Some(num(&stack.pop().ok_or("empty stack")?)?) } else { None };
                    let sig = stack.pop().ok_or("empty stack")?;
                    let ok = if sig.is_empty() {
                        if pk.len() != 40 {
                            return Err("empty signature against a key of the wrong size".into());
                        }
                        false
                    } else {
                        if budget == 0 {
                            return Err("over the check budget".into());
                        }
                        budget -= 1;
                        let pk: [u8; 40] = pk.as_slice().try_into().map_err(|_| "key size")?;
                        if sig.len() != zpq_blake2_160::SIGNATURE_BYTES
                            || !zpq_blake2_160::verify(&pk, digest, SIGNING_CONTEXT, &sig)
                        {
                            return Err("a signature does not verify".into());
                        }
                        true
                    };
                    stack.push(match n {
                        None => if ok { vec![1] } else { Vec::new() },
                        Some(n) => enc(n + i64::from(ok)),
                    });
                }
                OP_NUMEQUAL => {
                    ops += 1;
                    let b = num(&stack.pop().ok_or("empty stack")?)?;
                    let a = num(&stack.pop().ok_or("empty stack")?)?;
                    stack.push(if a == b { vec![1] } else { Vec::new() });
                }
                _ => return Err(format!("{op:#x} is outside this model")),
            }
            i += 1;
        }
        if ops > 201 {
            return Err("too many operations".into());
        }
        let truthy = |v: &[u8]| v.iter().enumerate().any(|(k, b)| *b != 0 && !(k == v.len() - 1 && *b == 0x80));
        match stack.as_slice() {
            [one] if truthy(one) => Ok(()),
            _ => Err(format!("{} items left, or false", stack.len())),
        }
    }

    #[test]
    fn a_two_of_three_has_zip_273s_sizes_and_evaluates() {
        let keys: Vec<BonsaiKey> = (1u8..=3).map(|i| BonsaiKey::from_secret(&[i; 60])).collect();
        let t = Threshold::new(2, keys.iter().map(BonsaiKey::public_key).collect()).unwrap();
        // ZIP 273's worked example: a 128-byte body, a 15,761-byte input
        // script allowing two checks, 15,806 bytes and 20 logical actions.
        assert_eq!(t.body().len(), 128);
        assert_eq!(&t.body()[t.body().len() - 2..], &[0x52, OP_NUMEQUAL]);
        assert_eq!(t.input_script_len(), 15_761);
        assert_eq!(pq_input_bytes(t.input_script_len()), 15_806);
        assert_eq!(pq_input_bytes(INPUT_SCRIPT_BYTES), PQ_INPUT_BYTES);
        assert_eq!(fee_for_bytes(15_806, 0, 0), 20_000);

        let d = [7u8; 32];
        let c = t.commitment();
        for pair in [[0usize, 1], [0, 2], [1, 2]] {
            let held: Vec<&BonsaiKey> = pair.iter().map(|i| &keys[*i]).collect();
            let script = t.with_keys(&held).input_script(&d).unwrap();
            assert_eq!(script.len(), 15_761);
            evaluate(&script, &c, &d).unwrap_or_else(|e| panic!("{pair:?}: {e}"));
            // Another digest, another commitment: refused.
            assert!(evaluate(&script, &c, &[8u8; 32]).is_err());
            assert!(evaluate(&script, &[0u8; 32], &d).is_err());
        }
        // One key alone cannot sign it, and the builder says so.
        assert!(t.with_keys(&[&keys[0]]).input_script(&d).is_err());
        // Built by hand with one signature: valid pushes, but the count is 1.
        let one = keys[0].sign(&d, SIGNING_CONTEXT).unwrap();
        let mut s = vec![0x00, 0x00];
        s.extend_from_slice(&push(&one));
        s.extend_from_slice(&push(&t.body()));
        assert!(evaluate(&s, &c, &d).is_err());
        // A signature by a stranger in a slot is caught before it goes in.
        let stranger = BonsaiKey::from_secret(&[9u8; 60]);
        let bad = ThresholdSigner {
            threshold: &t,
            sign: |dg: &[u8; 32]| {
                Ok(vec![Some(stranger.sign(dg, SIGNING_CONTEXT)?), Some(keys[1].sign(dg, SIGNING_CONTEXT)?), None])
            },
        };
        assert!(bad.input_script(&d).unwrap_err().0.contains("key 0"));
        // The address carries the threshold's commitment.
        assert_eq!(
            parse_receiver(&t.address(NetworkType::Test), NetworkType::Test),
            Some(Receiver::Pq { scheme: SCHEME_BONSAI, commitment: c })
        );
        // The single-key body still evaluates under the same model.
        let s1 = keys[2].input_script(&d).unwrap();
        evaluate(&s1, &keys[2].commitment(), &d).unwrap();
    }

    #[test]
    fn thresholds_refuse_what_could_never_be_spent() {
        let pks: Vec<[u8; 40]> = (0u8..21).map(|i| [i; 40]).collect();
        assert!(Threshold::new(1, pks[..1].to_vec()).is_err());
        assert!(Threshold::new(0, pks[..3].to_vec()).is_err());
        assert!(Threshold::new(4, pks[..3].to_vec()).is_err());
        assert!(Threshold::new(2, pks.clone()).is_err(), "21 keys");
        assert!(Threshold::new(2, vec![pks[1], pks[2], pks[1]]).is_err(), "a key twice");
        let t = Threshold::new(20, pks[..20].to_vec()).unwrap();
        // k past 16 is a one-byte push.
        assert_eq!(&t.body()[t.body().len() - 3..], &[0x01, 20, OP_NUMEQUAL]);
        assert!(t.input_script_len() <= MAX_INPUT_SCRIPT_BYTES);
    }

    #[test]
    fn a_shield_of_threshold_coins_verifies() {
        let (env, version) = nu8_testnet();
        let sk = SpendingKey::from_bytes([3u8; 32]).unwrap();
        let fvk = FullViewingKey::from(&sk);
        let to = fvk.address_at(0u32, Scope::External);
        let keys: Vec<BonsaiKey> = (1u8..=3).map(|i| BonsaiKey::from_secret(&[i; 60])).collect();
        let t = Threshold::new(2, keys.iter().map(BonsaiKey::public_key).collect()).unwrap();
        let coins = [Coin { txid: [2u8; 32], index: 0, value: 500_000, height: 4_750_000 }];
        let pk = proving_key(version);
        let held = [&keys[0], &keys[2]];
        let signer = t.with_keys(&held);
        let sealed = shield_with(
            &signer,
            &coins,
            to,
            &fvk,
            &SpendAuthorizingKey::from(&sk),
            Some(fvk.to_ovk(Scope::External)),
            version,
            &pk,
            &env,
            rand::rngs::OsRng,
        )
        .unwrap();
        let spent = Spent {
            legacy: Vec::new(),
            pq: vec![PqOutput { value: 500_000, format: 0, scheme: 1, commitment: t.commitment() }],
        };
        let (tx, _) = Tx::read(&sealed.bytes).unwrap();
        assert_eq!(tx.write(), sealed.bytes);
        let a = &tx.transparent.as_ref().unwrap().pq_auth;
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].script_sig.len(), 15_761);
        let d = tx.pq_input_digest(&spent, 0).unwrap();
        evaluate(&a[0].script_sig, &t.commitment(), &d).unwrap();
        // 20 for the input, two Ironwood actions.
        assert_eq!(tx.fee(), 22_000);
        assert_eq!(plan_shield_with(&coins, t.input_script_len()).fee, 22_000);
        assert_eq!(tx.delta(v7::BUNDLE_IRONWOOD), -(500_000 - 22_000));
    }

    #[test]
    fn fees_follow_zip_317_revision_3() {
        // A single-key spend is 10 logical actions (ZIP 273's worked example);
        // into a two-action Ironwood bundle, 12.
        assert_eq!(fee(1, 0, 2), 12_000);
        // One PQ output (42 bytes, two output actions) from two Ironwood actions.
        assert_eq!(fee(0, 1, 2), 4_000);
        assert_eq!(fee(0, 0, 0), 2_000);
    }
}
