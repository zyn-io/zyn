//! A spend request: the whole unsigned transaction a custodian is asked to
//! sign, in parts it can check (CU-1, `docs/superpowers/specs/2026-10-31-custodian-spend-policy-design.md`).
//!
//! The blind ops (`OP_ROUND1`) carry a 32-byte sighash and the actions'
//! randomizers, so a custodian signs whatever the coordinator says. A spend
//! request carries what the sighash is *computed from*: the envelope, the
//! transparent outputs, and the Orchard/Ironwood bundle's PCZT fields with the
//! plaintext of every note. The custodian rebuilds the transaction itself
//! ([`SpendRequest::sighash`], the same function [`crate::payout::Payout::sighash`]
//! calls) and signs only that.
//!
//! # Wire
//!
//! All integers big-endian; every field fixed-length unless it says otherwise.
//!
//! ```text
//! version u8 (1) ‖ network u8 (0 main, 1 test) ‖ kind u8 (0 exit, 1 anchor)
//! branch u32 ‖ expiry u32 ‖ pool u8 (0 Orchard, 1 Ironwood)
//! transparent count u16 ‖ (value u64 ‖ script len u16 ‖ script)*
//! flags u8 ‖ value_sum magnitude u64 ‖ value_sum negative u8 (0|1) ‖ anchor[32]
//! action count u32 ‖ action*
//!   action = cv_net[32] ‖ spend ‖ output ‖ rcv[32]
//!   spend  = nullifier[32] ‖ rk[32] ‖ alpha[32] ‖ recipient[43] ‖ value u64
//!            ‖ rho[32] ‖ rseed[32] ‖ dummy u8 (0|1) ‖ (dummy_sk[32] if dummy = 1)
//!   output = cmx[32] ‖ ephemeral_key[32] ‖ enc_ciphertext[580]
//!            ‖ out_ciphertext[80] ‖ recipient[43] ‖ value u64 ‖ rseed[32]
//! evidence len u32 ‖ evidence (crate::exit_evidence::Evidence)
//! ```
//!
//! There is **no place for a viewing key**: every `Spend` is parsed with
//! `fvk = None`, so every check that needs one can only be given the
//! custodian's own (`ZYN_CUSTODY_VAULT_FVK`). Bytes after the last action are
//! refused, so a key cannot be smuggled on the end either. Proofs, signatures
//! and the witness are not sent: the custodian needs none of them to know what
//! it authorises.

use std::collections::BTreeMap;

use frost_rerandomized::Randomizer;
use orchard::bundle::BundleVersion;
use orchard::pczt::{Action, Bundle, Output, Spend};
use orchard::ValuePool;
use reddsa::frost::redpallas::PallasBlake2b512;
use zcash_primitives::transaction::components::orchard::bundle_version_for_branch;
use zcash_primitives::transaction::sighash::{signature_hash, SignableInput};
use zcash_primitives::transaction::txid::TxIdDigester;
use zcash_primitives::transaction::{TransactionData, TxVersion};
use zcash_protocol::consensus::{BlockHeight, BranchId, Network};
use zcash_protocol::value::{ZatBalance, Zatoshis};
use zcash_transparent::address::TransparentAddress;
use zcash_transparent::builder::{TransparentBuilder, Unauthorized as TransparentUnauthorized};
use zcash_transparent::bundle::Bundle as TransparentBundle;

use crate::payout::{Effects, Envelope};

pub const SPEND_REQUEST_VERSION: u8 = 1;
/// More transparent outputs than any payout has (an exit batch is at most
/// eight), far below what a forged count would ask the allocator for.
pub const MAX_TRANSPARENT_OUTPUTS: usize = 64;
/// The longest script a request may name. Only P2PKH (25) and P2SH (23) are
/// ever accepted; the bound is for the decoder.
pub const MAX_SCRIPT: usize = 64;
/// The most evidence a request may carry (attestations dominate it).
pub const MAX_EVIDENCE: usize = 3 << 20;
const ENC_CIPHERTEXT: usize = 580;
const OUT_CIPHERTEXT: usize = 80;

/// What the transaction is for. An anchor pays nothing out but its fee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpendKind {
    Exit,
    Anchor,
}

impl SpendKind {
    pub fn byte(self) -> u8 {
        match self {
            SpendKind::Exit => 0,
            SpendKind::Anchor => 1,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            SpendKind::Exit => "exit",
            SpendKind::Anchor => "anchor",
        }
    }

    /// "an exit", "an anchor": how a log line names it.
    pub fn a(self) -> &'static str {
        match self {
            SpendKind::Exit => "an exit",
            SpendKind::Anchor => "an anchor",
        }
    }
}

pub fn network_byte(n: Network) -> u8 {
    match n {
        Network::MainNetwork => 0,
        Network::TestNetwork => 1,
    }
}

fn pool_byte(p: ValuePool) -> u8 {
    match p {
        ValuePool::Orchard => 0,
        ValuePool::Ironwood => 1,
    }
}

/// One transparent output as the request names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransparentOut {
    pub value: u64,
    pub script: Vec<u8>,
}

/// A decoded spend request: the parts a custodian computes from.
pub struct SpendRequest {
    pub network: Network,
    pub kind: SpendKind,
    pub env: Envelope,
    pub pool: ValuePool,
    pub version: BundleVersion,
    pub transparent: Vec<TransparentOut>,
    /// Parsed with `fvk = None` for every spend; see the module docs.
    pub bundle: Bundle,
    /// What ties the outflows to exits and the anchor to its lineage.
    pub evidence: crate::exit_evidence::Evidence,
}

impl std::fmt::Debug for SpendRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpendRequest")
            .field("network", &self.network)
            .field("kind", &self.kind)
            .field("pool", &self.pool)
            .field("actions", &self.bundle.actions().len())
            .field("transparent", &self.transparent.len())
            .finish()
    }
}

/// The ZIP-244 sighash of a payout transaction: the one function both the
/// coordinator ([`crate::payout::Payout::sighash`]) and a custodian
/// ([`SpendRequest::sighash`]) take it from, so the two cannot drift.
pub fn tx_sighash(
    bundle: &Bundle,
    transparent: Option<TransparentBundle<TransparentUnauthorized>>,
    pool: ValuePool,
    env: &Envelope,
) -> Result<[u8; 32], String> {
    let effects = bundle
        .extract_effects::<ZatBalance>()
        .map_err(|e| format!("the bundle's effects cannot be extracted: {:?}", e))?;
    let tx = match pool {
        ValuePool::Orchard => TransactionData::<Effects>::from_parts(
            TxVersion::V5,
            env.branch,
            0,
            env.expiry,
            transparent,
            None,
            None,
            effects,
        ),
        // Ironwood exists only in v6 transactions.
        ValuePool::Ironwood => TransactionData::<Effects>::from_parts_v6(
            env.branch,
            0,
            env.expiry,
            transparent,
            None,
            None,
            effects,
        ),
    };
    let digests = tx.digest(TxIdDigester);
    Ok(*signature_hash(&tx, &SignableInput::Shielded, &digests).as_ref())
}

/// The sighash and the txid of a payout transaction. The txid (ZIP-244)
/// does not depend on the signatures, so a custodian knows, when it signs,
/// exactly which transaction its share can complete.
pub fn tx_sighash_and_id(
    bundle: &Bundle,
    transparent: Option<TransparentBundle<TransparentUnauthorized>>,
    pool: ValuePool,
    env: &Envelope,
) -> Result<([u8; 32], [u8; 32]), String> {
    let effects = bundle
        .extract_effects::<ZatBalance>()
        .map_err(|e| format!("the bundle's effects cannot be extracted: {:?}", e))?;
    let tx = match pool {
        ValuePool::Orchard => TransactionData::<Effects>::from_parts(TxVersion::V5, env.branch, 0, env.expiry, transparent, None, None, effects),
        ValuePool::Ironwood => TransactionData::<Effects>::from_parts_v6(env.branch, 0, env.expiry, transparent, None, None, effects),
    };
    let digests = tx.digest(TxIdDigester);
    let sighash = *signature_hash(&tx, &SignableInput::Shielded, &digests).as_ref();
    let txid = zcash_primitives::transaction::txid::to_txid(tx.version(), env.branch, &digests);
    Ok((sighash, *txid.as_ref()))
}

/// The address a standard script pays: P2PKH or P2SH, byte for byte the
/// script [`TransparentAddress::script`] writes, or nothing.
pub fn standard_address(script: &[u8]) -> Option<TransparentAddress> {
    let addr = match script {
        [0x76, 0xa9, 0x14, rest @ ..] if rest.len() == 22 && rest[20] == 0x88 && rest[21] == 0xac => {
            TransparentAddress::PublicKeyHash(rest[..20].try_into().ok()?)
        }
        [0xa9, 0x14, rest @ ..] if rest.len() == 21 && rest[20] == 0x87 => {
            TransparentAddress::ScriptHash(rest[..20].try_into().ok()?)
        }
        _ => return None,
    };
    // Re-derived, so what is signed is what the library writes, not what the
    // template above happens to accept.
    (script_bytes(&addr) == script).then_some(addr)
}

/// The script bytes an address is paid with.
pub fn script_bytes(addr: &TransparentAddress) -> Vec<u8> {
    zcash_transparent::address::Script::from(addr.script()).0 .0
}

impl SpendRequest {
    /// The transparent bundle the transaction carries, rebuilt the way the
    /// coordinator built it. Refuses a script that is not P2PKH or P2SH.
    pub fn transparent_bundle(&self) -> Result<Option<TransparentBundle<TransparentUnauthorized>>, String> {
        let mut t = TransparentBuilder::empty();
        for (i, o) in self.transparent.iter().enumerate() {
            let addr = standard_address(&o.script)
                .ok_or_else(|| format!("transparent output {} pays a script that is not P2PKH or P2SH", i))?;
            let value = Zatoshis::from_u64(o.value)
                .map_err(|_| format!("transparent output {} carries {} zat, out of range", i, o.value))?;
            t.add_output(&addr, value)
                .map_err(|e| format!("transparent output {}: {:?}", i, e))?;
        }
        Ok(t.build())
    }

    /// The sighash this transaction is signed under, computed here.
    pub fn sighash(&self) -> Result<[u8; 32], String> {
        tx_sighash(&self.bundle, self.transparent_bundle()?, self.pool, &self.env)
    }

    /// The sighash and the txid (internal byte order).
    pub fn sighash_and_txid(&self) -> Result<([u8; 32], [u8; 32]), String> {
        tx_sighash_and_id(&self.bundle, self.transparent_bundle()?, self.pool, &self.env)
    }
}

// ---- the wire, as plain fields ----

/// One action as it travels: plain bytes, before the library parses them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireAction {
    pub cv_net: [u8; 32],
    pub nullifier: [u8; 32],
    pub rk: [u8; 32],
    pub alpha: [u8; 32],
    pub spend_recipient: [u8; 43],
    pub spend_value: u64,
    pub rho: [u8; 32],
    pub spend_rseed: [u8; 32],
    pub dummy_sk: Option<[u8; 32]>,
    pub cmx: [u8; 32],
    pub epk: [u8; 32],
    pub enc_ciphertext: Vec<u8>,
    pub out_ciphertext: Vec<u8>,
    pub output_recipient: [u8; 43],
    pub output_value: u64,
    pub output_rseed: [u8; 32],
    pub rcv: [u8; 32],
}

/// A spend request as it travels. [`Wire::write`] and [`Wire::read`] are the
/// whole codec; [`decode`] parses what `read` returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wire {
    pub version: u8,
    pub network: u8,
    pub kind: u8,
    pub branch: u32,
    pub expiry: u32,
    pub pool: u8,
    pub transparent: Vec<TransparentOut>,
    pub flags: u8,
    pub value_sum: u64,
    pub value_sum_negative: bool,
    pub anchor: [u8; 32],
    pub actions: Vec<WireAction>,
    /// The evidence section ([`crate::exit_evidence::Evidence`]), raw.
    pub evidence: Vec<u8>,
}

struct W(Vec<u8>);
impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v)
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes())
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes())
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes())
    }
    fn raw(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b)
    }
}

struct R<'a> {
    b: &'a [u8],
    p: usize,
}
impl<'a> R<'a> {
    fn take(&mut self, n: usize, what: &str) -> Result<&'a [u8], String> {
        let end = self.p.checked_add(n).ok_or_else(|| format!("truncated at {}", what))?;
        let s = self.b.get(self.p..end).ok_or_else(|| format!("the request ends inside {}", what))?;
        self.p = end;
        Ok(s)
    }
    fn arr<const N: usize>(&mut self, what: &str) -> Result<[u8; N], String> {
        let s = self.take(N, what)?;
        let mut out = [0u8; N];
        out.copy_from_slice(s);
        Ok(out)
    }
    fn u8(&mut self, what: &str) -> Result<u8, String> {
        Ok(self.arr::<1>(what)?[0])
    }
    fn u16(&mut self, what: &str) -> Result<u16, String> {
        Ok(u16::from_be_bytes(self.arr(what)?))
    }
    fn u32(&mut self, what: &str) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.arr(what)?))
    }
    fn u64(&mut self, what: &str) -> Result<u64, String> {
        Ok(u64::from_be_bytes(self.arr(what)?))
    }
    fn flag(&mut self, what: &str) -> Result<bool, String> {
        match self.u8(what)? {
            0 => Ok(false),
            1 => Ok(true),
            v => Err(format!("{} is {}, not 0 or 1", what, v)),
        }
    }
}

/// The smallest an action can be on the wire.
const MIN_ACTION: usize =
    32 + (32 + 32 + 32 + 43 + 8 + 32 + 32 + 1) + (32 + 32 + ENC_CIPHERTEXT + OUT_CIPHERTEXT + 43 + 8 + 32) + 32;

impl Wire {
    pub fn write(&self) -> Vec<u8> {
        let mut w = W(Vec::new());
        w.u8(self.version);
        w.u8(self.network);
        w.u8(self.kind);
        w.u32(self.branch);
        w.u32(self.expiry);
        w.u8(self.pool);
        w.u16(self.transparent.len() as u16);
        for o in &self.transparent {
            w.u64(o.value);
            w.u16(o.script.len() as u16);
            w.raw(&o.script);
        }
        w.u8(self.flags);
        w.u64(self.value_sum);
        w.u8(u8::from(self.value_sum_negative));
        w.raw(&self.anchor);
        w.u32(self.actions.len() as u32);
        for a in &self.actions {
            w.raw(&a.cv_net);
            w.raw(&a.nullifier);
            w.raw(&a.rk);
            w.raw(&a.alpha);
            w.raw(&a.spend_recipient);
            w.u64(a.spend_value);
            w.raw(&a.rho);
            w.raw(&a.spend_rseed);
            match &a.dummy_sk {
                Some(sk) => {
                    w.u8(1);
                    w.raw(sk);
                }
                None => w.u8(0),
            }
            w.raw(&a.cmx);
            w.raw(&a.epk);
            w.raw(&a.enc_ciphertext);
            w.raw(&a.out_ciphertext);
            w.raw(&a.output_recipient);
            w.u64(a.output_value);
            w.raw(&a.output_rseed);
            w.raw(&a.rcv);
        }
        w.u32(self.evidence.len() as u32);
        w.raw(&self.evidence);
        w.0
    }

    /// Read the wire. Every count is bounded before anything is allocated
    /// for it, and anything left after the last action is refused.
    pub fn read(bytes: &[u8]) -> Result<Wire, String> {
        let mut r = R { b: bytes, p: 0 };
        let version = r.u8("version")?;
        let network = r.u8("network")?;
        let kind = r.u8("kind")?;
        let branch = r.u32("branch")?;
        let expiry = r.u32("expiry")?;
        let pool = r.u8("pool")?;
        let tcount = usize::from(r.u16("transparent count")?);
        if tcount > MAX_TRANSPARENT_OUTPUTS {
            return Err(format!("{} transparent outputs is more than the {} a request may carry", tcount, MAX_TRANSPARENT_OUTPUTS));
        }
        let mut transparent = Vec::with_capacity(tcount);
        for _ in 0..tcount {
            let value = r.u64("a transparent value")?;
            let len = usize::from(r.u16("a script length")?);
            if len > MAX_SCRIPT {
                return Err(format!("a {}-byte script is longer than the {} a request may carry", len, MAX_SCRIPT));
            }
            transparent.push(TransparentOut { value, script: r.take(len, "a script")?.to_vec() });
        }
        let flags = r.u8("flags")?;
        let value_sum = r.u64("value_sum")?;
        let value_sum_negative = r.flag("value_sum sign")?;
        let anchor = r.arr("anchor")?;
        let n = r.u32("action count")? as usize;
        if n > crate::custody_net::MAX_ACTIONS {
            return Err(format!("{} actions is more than the {} a request may carry", n, crate::custody_net::MAX_ACTIONS));
        }
        let left = bytes.len().saturating_sub(r.p);
        if n.saturating_mul(MIN_ACTION) > left {
            return Err(format!("{} actions do not fit in the {} bytes left", n, left));
        }
        let mut actions = Vec::with_capacity(n);
        for _ in 0..n {
            actions.push(WireAction {
                cv_net: r.arr("cv_net")?,
                nullifier: r.arr("nullifier")?,
                rk: r.arr("rk")?,
                alpha: r.arr("alpha")?,
                spend_recipient: r.arr("spend recipient")?,
                spend_value: r.u64("spend value")?,
                rho: r.arr("rho")?,
                spend_rseed: r.arr("spend rseed")?,
                dummy_sk: if r.flag("dummy flag")? { Some(r.arr("dummy_sk")?) } else { None },
                cmx: r.arr("cmx")?,
                epk: r.arr("ephemeral_key")?,
                enc_ciphertext: r.take(ENC_CIPHERTEXT, "enc_ciphertext")?.to_vec(),
                out_ciphertext: r.take(OUT_CIPHERTEXT, "out_ciphertext")?.to_vec(),
                output_recipient: r.arr("output recipient")?,
                output_value: r.u64("output value")?,
                output_rseed: r.arr("output rseed")?,
                rcv: r.arr("rcv")?,
            });
        }
        let elen = r.u32("evidence length")? as usize;
        if elen > MAX_EVIDENCE {
            return Err(format!("{} bytes of evidence is more than the {} a request may carry", elen, MAX_EVIDENCE));
        }
        let evidence = r.take(elen, "the evidence")?.to_vec();
        if r.p != bytes.len() {
            return Err(format!("{} bytes follow the last action; a spend request carries nothing else", bytes.len() - r.p));
        }
        Ok(Wire {
            version,
            network,
            kind,
            branch,
            expiry,
            pool,
            transparent,
            flags,
            value_sum,
            value_sum_negative,
            anchor,
            actions,
            evidence,
        })
    }

    /// The wire for the coordinator's own PCZT bundle and transparent bundle.
    /// Fails if a field a custodian needs is missing (the builder always sets
    /// them; a bundle without them is not one a custodian could check).
    pub fn of(
        bundle: &Bundle,
        transparent: Option<&TransparentBundle<TransparentUnauthorized>>,
        pool: ValuePool,
        env: &Envelope,
        kind: SpendKind,
        network: Network,
        evidence: &crate::exit_evidence::Evidence,
    ) -> Result<Wire, String> {
        let vout = transparent.map(|t| t.vout.as_slice()).unwrap_or(&[]);
        if vout.len() > MAX_TRANSPARENT_OUTPUTS {
            return Err(format!("{} transparent outputs is more than a request carries", vout.len()));
        }
        let mut t = Vec::with_capacity(vout.len());
        for o in vout {
            let script = o.script_pubkey().0 .0.clone();
            if script.len() > MAX_SCRIPT {
                return Err("a transparent script longer than a request carries".into());
            }
            t.push(TransparentOut { value: o.value().into_u64(), script });
        }
        let actions = bundle.actions();
        if actions.len() > crate::custody_net::MAX_ACTIONS {
            return Err(format!("{} actions is more than a request carries", actions.len()));
        }
        let missing = |what: &str, i: usize| format!("action {}: {} is not set", i, what);
        let mut out = Vec::with_capacity(actions.len());
        for (i, a) in actions.iter().enumerate() {
            let s = a.spend();
            let o = a.output();
            let alpha = (*s.alpha()).ok_or_else(|| missing("the spend's alpha", i))?;
            let alpha: [u8; 32] = Randomizer::<PallasBlake2b512>::from_scalar(alpha)
                .serialize()
                .as_slice()
                .try_into()
                .map_err(|_| missing("a 32-byte alpha", i))?;
            let note = o.encrypted_note();
            out.push(WireAction {
                cv_net: a.cv_net().to_bytes(),
                nullifier: s.nullifier().to_bytes(),
                rk: <[u8; 32]>::from(s.rk()),
                alpha,
                spend_recipient: s.recipient().as_ref().ok_or_else(|| missing("the spend's recipient", i))?.to_raw_address_bytes(),
                spend_value: s.value().as_ref().ok_or_else(|| missing("the spend's value", i))?.inner(),
                rho: s.rho().as_ref().ok_or_else(|| missing("the spend's rho", i))?.to_bytes(),
                spend_rseed: *s.rseed().as_ref().ok_or_else(|| missing("the spend's rseed", i))?.as_bytes(),
                dummy_sk: s.dummy_sk().as_ref().map(|sk| *sk.to_bytes()),
                cmx: o.cmx().to_bytes(),
                epk: note.epk_bytes,
                enc_ciphertext: note.enc_ciphertext.to_vec(),
                out_ciphertext: note.out_ciphertext.to_vec(),
                output_recipient: o.recipient().as_ref().ok_or_else(|| missing("the output's recipient", i))?.to_raw_address_bytes(),
                output_value: o.value().as_ref().ok_or_else(|| missing("the output's value", i))?.inner(),
                output_rseed: *o.rseed().as_ref().ok_or_else(|| missing("the output's rseed", i))?.as_bytes(),
                rcv: a.rcv().as_ref().ok_or_else(|| missing("rcv", i))?.to_bytes(),
            });
        }
        let (magnitude, sign) = bundle.value_sum().magnitude_sign();
        Ok(Wire {
            version: SPEND_REQUEST_VERSION,
            network: network_byte(network),
            kind: kind.byte(),
            branch: u32::from(env.branch),
            expiry: u32::from(env.expiry),
            pool: pool_byte(pool),
            transparent: t,
            flags: bundle.flag_byte(),
            value_sum: magnitude,
            value_sum_negative: matches!(sign, orchard::value::Sign::Negative),
            anchor: bundle.anchor().to_bytes(),
            actions: out,
            evidence: evidence.encode(),
        })
    }

    /// Parse every field with the library's own parsers.
    pub fn parse(self) -> Result<SpendRequest, String> {
        if self.version != SPEND_REQUEST_VERSION {
            return Err(format!("spend request version {} is not {}", self.version, SPEND_REQUEST_VERSION));
        }
        let network = match self.network {
            0 => Network::MainNetwork,
            1 => Network::TestNetwork,
            n => return Err(format!("network {} is neither mainnet (0) nor testnet (1)", n)),
        };
        let kind = match self.kind {
            0 => SpendKind::Exit,
            1 => SpendKind::Anchor,
            k => return Err(format!("kind {} is neither exit (0) nor anchor (1)", k)),
        };
        let branch = BranchId::try_from(self.branch)
            .map_err(|_| format!("consensus branch {:08x} is not one this build knows", self.branch))?;
        let pool = match self.pool {
            0 => ValuePool::Orchard,
            1 => ValuePool::Ironwood,
            p => return Err(format!("pool {} is neither Orchard (0) nor Ironwood (1)", p)),
        };
        let version = bundle_version_for_branch(branch, pool)
            .ok_or_else(|| format!("there is no {:?} pool under {:?}", pool, branch))?;
        let note_version = version.note_version();
        let mut actions = Vec::with_capacity(self.actions.len());
        for (i, a) in self.actions.into_iter().enumerate() {
            let bad = |e: orchard::pczt::ParseError| format!("action {}: {}", i, e);
            let spend = Spend::parse(
                a.nullifier,
                a.rk,
                None,
                Some(a.spend_recipient),
                Some(a.spend_value),
                Some(a.rho),
                Some(a.spend_rseed),
                // No viewing key on the wire, ever: see the module docs.
                None,
                None,
                Some(a.alpha),
                None,
                a.dummy_sk,
                note_version,
                BTreeMap::new(),
            )
            .map_err(bad)?;
            let output = Output::parse(
                *spend.nullifier(),
                a.cmx,
                a.epk,
                a.enc_ciphertext,
                a.out_ciphertext,
                Some(a.output_recipient),
                Some(a.output_value),
                Some(a.output_rseed),
                None,
                None,
                None,
                note_version,
                BTreeMap::new(),
            )
            .map_err(bad)?;
            actions.push(Action::parse(a.cv_net, spend, output, Some(a.rcv)).map_err(bad)?);
        }
        let bundle = Bundle::parse(actions, self.flags, version, (self.value_sum, self.value_sum_negative), self.anchor, None, None)
            .map_err(|e| format!("bundle: {}", e))?;
        let evidence = crate::exit_evidence::Evidence::decode(&self.evidence).map_err(|e| format!("evidence: {}", e))?;
        Ok(SpendRequest {
            network,
            kind,
            env: Envelope { branch, expiry: BlockHeight::from_u32(self.expiry) },
            pool,
            version,
            transparent: self.transparent,
            bundle,
            evidence,
        })
    }
}

/// Encode a request from the coordinator's own bundles.
pub fn encode(
    bundle: &Bundle,
    transparent: Option<&TransparentBundle<TransparentUnauthorized>>,
    pool: ValuePool,
    env: &Envelope,
    kind: SpendKind,
    network: Network,
    evidence: &crate::exit_evidence::Evidence,
) -> Result<Vec<u8>, String> {
    Ok(Wire::of(bundle, transparent, pool, env, kind, network, evidence)?.write())
}

/// Decode and parse a spend request.
pub fn decode(bytes: &[u8]) -> Result<SpendRequest, String> {
    Wire::read(bytes)?.parse()
}

impl crate::payout::Payout {
    /// This payout as a spend request a custodian can check: what
    /// `OP_SPEND_ROUND1` carries.
    pub fn to_spend_request(
        &self,
        env: &Envelope,
        kind: SpendKind,
        network: Network,
        evidence: &crate::exit_evidence::Evidence,
    ) -> Result<Vec<u8>, crate::payout::PayoutError> {
        let mut w = Wire::of(self.bundle(), self.transparent(), self.pool, env, kind, network, evidence)
            .map_err(crate::payout::PayoutError::Envelope)?;
        // After finalize_io the bundle no longer holds its padding keys; the
        // payout kept them. Without them every custodian reads the padding
        // as a spend of a note that is not the vault's (22 Nov 2026).
        for (a, k) in w.actions.iter_mut().zip(self.dummy_keys()) {
            if a.dummy_sk.is_none() {
                a.dummy_sk = *k;
            }
        }
        Ok(w.write())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spend_policy::fixtures::{self as fx, Vault};

    #[test]
    fn a_request_round_trips_byte_for_byte() {
        let v = Vault::new();
        for (_, req) in [fx::orchard_exit(&v, 400_000), fx::ironwood_exit(&v, 300_000), fx::anchor(&v)] {
            let w = Wire::read(&req).unwrap();
            assert_eq!(w.write(), req);
            let r = decode(&req).unwrap();
            let again = encode(&r.bundle, r.transparent_bundle().unwrap().as_ref(), r.pool, &r.env, r.kind, r.network, &r.evidence).unwrap();
            assert_eq!(again, req, "decoded and encoded again, nothing changes");
        }
    }

    #[test]
    fn oversized_counts_are_refused_before_allocating() {
        let v = Vault::new();
        let (_, req) = fx::orchard_exit(&v, 400_000);
        let w = Wire::read(&req).unwrap();
        // The transparent count sits at byte 12.
        let mut b = req.clone();
        b[12..14].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(Wire::read(&b).unwrap_err().contains("transparent outputs"));
        let mut long = w.clone();
        long.transparent[0].script = vec![0x51; MAX_SCRIPT + 1];
        assert!(Wire::read(&long.write()).unwrap_err().contains("longer than"));
        let mut many = w.clone();
        let a = many.actions[0].clone();
        many.actions = vec![a; crate::custody_net::MAX_ACTIONS + 1];
        assert!(Wire::read(&many.write()).unwrap_err().contains("more than"));
    }

    #[test]
    fn fields_outside_their_values_are_refused() {
        let v = Vault::new();
        let (_, req) = fx::ironwood_exit(&v, 300_000);
        let w = Wire::read(&req).unwrap();
        let bad = |f: &dyn Fn(&mut Wire)| {
            let mut x = w.clone();
            f(&mut x);
            decode(&x.write()).unwrap_err()
        };
        assert!(bad(&|x| x.version = 2).contains("version"));
        assert!(bad(&|x| x.network = 2).contains("network"));
        assert!(bad(&|x| x.kind = 2).contains("kind"));
        assert!(bad(&|x| x.pool = 2).contains("pool"));
        assert!(bad(&|x| x.branch = 0x1234_5678).contains("branch"));
        assert!(bad(&|x| x.flags = 0xff).contains("flags"));
        // A flag byte that is neither 0 nor 1.
        let mut b = req.clone();
        let sign_at = 14 + w.transparent.iter().map(|t| 10 + t.script.len()).sum::<usize>() + 1 + 8;
        b[sign_at] = 2;
        assert!(Wire::read(&b).unwrap_err().contains("not 0 or 1"));
        // A point that is not on the curve.
        assert!(bad(&|x| x.actions[0].rk = [0xff; 32]).contains("rk"));
        assert!(bad(&|x| x.actions[0].cv_net = [0xff; 32]).contains("cv_net"));
    }

    #[test]
    fn only_standard_scripts_name_an_address() {
        use zcash_transparent::address::TransparentAddress as T;
        for a in [T::PublicKeyHash([7; 20]), T::ScriptHash([9; 20])] {
            assert_eq!(standard_address(&script_bytes(&a)), Some(a));
        }
        assert_eq!(standard_address(&[]), None);
        assert_eq!(standard_address(&[0x76, 0xa9, 0x14]), None);
        let mut p2pkh = script_bytes(&T::PublicKeyHash([7; 20]));
        *p2pkh.last_mut().unwrap() = 0xad;
        assert_eq!(standard_address(&p2pkh), None);
    }
}
