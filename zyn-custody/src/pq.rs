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

/// The secret a Bonsai key is built from: ZIP 333's `K` (40 bytes) and public
/// seed `S` (20), at `m_pq / 333' / coin_type' / account' / 0' / (index', [1, 0])`
/// — scheme Bonsai, regular mode, external scope. What a wallet keeps
/// instead of the phrase.
pub fn derive_secret(seed: &[u8], network: NetworkType, account: u32, index: u32) -> Result<[u8; 60], PqError> {
    let hardened = |i: u32| {
        if i >= 1 << 31 {
            return Err(PqError(format!("{i} is not below 2^31")));
        }
        Ok(ChildIndex::hardened(i))
    };
    let tag = [SCHEME_BONSAI, 0];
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

/// A Bonsai signing key (regular mode) and what it receives at.
pub struct BonsaiKey {
    key: zpq_blake2_160::SigningKey,
    public: [u8; 40],
}

impl BonsaiKey {
    /// The key from [`derive_secret`]'s 60 bytes. Builds the key's top tree:
    /// a few hundred thousand hashes, well under a second natively.
    pub fn from_secret(secret: &[u8; 60]) -> BonsaiKey {
        let mut k = [0u8; 40];
        k.copy_from_slice(&secret[..40]);
        let mut s = [0u8; 20];
        s.copy_from_slice(&secret[40..]);
        let key = zpq_blake2_160::SigningKey::from_seed(zpq_blake2_160::KeyMode::Regular, &mut k, s);
        let public = key.public_key();
        BonsaiKey { key, public }
    }

    pub fn public_key(&self) -> [u8; 40] {
        self.public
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
    let inputs = (pq_inputs * PQ_INPUT_BYTES).div_ceil(800);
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
    let total = coins.iter().map(|c| c.value).sum::<u64>();
    let fee = fee(coins.len(), 0, SHIELD_ACTIONS);
    ShieldPlan { total, fee, net: total.saturating_sub(fee), count: coins.len() }
}

/// The parts of a v7 transaction around an Ironwood PCZT bundle, signed.
struct Parts<'a> {
    env: &'a Envelope,
    transparent: Option<Transparent>,
    spent: Spent,
    /// Signs each PQ input, given its digest.
    key: Option<&'a BonsaiKey>,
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
    mut rng: impl rand::RngCore + rand::CryptoRng,
) -> Result<Sealed, PayoutError> {
    if coins.is_empty() {
        return Err(PayoutError::Build("no post-quantum coins to shield".into()));
    }
    let plan = plan_shield(coins);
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
    fn fees_follow_zip_317_revision_3() {
        // A single-key spend is 10 logical actions (ZIP 273's worked example);
        // into a two-action Ironwood bundle, 12.
        assert_eq!(fee(1, 0, 2), 12_000);
        // One PQ output (42 bytes, two output actions) from two Ironwood actions.
        assert_eq!(fee(0, 1, 2), 4_000);
        assert_eq!(fee(0, 0, 0), 2_000);
    }
}
