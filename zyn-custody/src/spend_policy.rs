//! The custodian spend policy (CU-1): a custodian signs a spend only if, from
//! the transaction itself, it can see where the money goes, and that outflow
//! is inside limits it enforces on its own.
//!
//! Design: `docs/superpowers/specs/2026-10-31-custodian-spend-policy-design.md`.
//! The checks below are the spec's steps 2–8, in order, and every one fails
//! closed: anything this cannot parse, open or account for is refused, with
//! the reason, and nothing here panics on what a coordinator sends.
//!
//! **The custodian computes what it signs.** It never takes a sighash or an
//! alpha from the coordinator: it rebuilds the transaction from the request
//! ([`crate::spend_request`]), and reads each alpha from a spend it has
//! checked is the vault's.

use std::path::{Path, PathBuf};

use frost_rerandomized::Randomizer;
use orchard::keys::{FullViewingKey, PreparedIncomingViewingKey, Scope};
use orchard::note_encryption::{IronwoodDomain, OrchardDomain};
use orchard::ValuePool;
use reddsa::frost::redpallas::PallasBlake2b512;
use sha2::Digest;
use zcash_note_encryption::try_note_decryption;
use zcash_protocol::consensus::Network;
use zcash_protocol::value::ZatBalance;

use crate::outflow::{Entry, Ledger};
use crate::spend_request::{network_byte, SpendKind, SpendRequest};

// ---- configuration ----

pub const ENV_POLICY: &str = "ZYN_CUSTODY_POLICY";
pub const ENV_BLIND: &str = "ZYN_CUSTODY_BLIND";
pub const ENV_VAULT_FVK: &str = "ZYN_CUSTODY_VAULT_FVK";
pub const ENV_MAX_TX: &str = "ZYN_CUSTODY_MAX_TX_ZAT";
pub const ENV_MAX_DAY: &str = "ZYN_CUSTODY_MAX_DAY_ZAT";
pub const ENV_MAX_FEE_DAY: &str = "ZYN_CUSTODY_MAX_FEE_DAY_ZAT";
pub const ENV_LEDGER_INIT: &str = "ZYN_CUSTODY_LEDGER_INIT";
/// The loudly named way to run a mainnet custodian with no spend policy.
pub const ENV_UNSAFE_BLIND_MAINNET: &str = "ZYN_CUSTODY_UNSAFE_BLIND_MAINNET";
/// The value [`ENV_UNSAFE_BLIND_MAINNET`] must have to take effect.
pub const UNSAFE_BLIND_MAINNET_YES: &str = "yes-sign-anything-the-coordinator-sends";

/// The Zyn mainnet chain id. A custodian for it is a custodian of real money.
pub const MAINNET_CHAIN: u32 = 26460;

/// ZEC in zatoshi.
pub const ZEC: u64 = 100_000_000;
/// Safe low defaults. The real thresholds are the operator's decision.
pub const DEFAULT_MAX_TX_ZAT: u64 = ZEC;
pub const DEFAULT_MAX_DAY_ZAT: u64 = 2 * ZEC;
/// 0.01 ZEC: 200 actions' worth of ZIP-317 fees a day.
pub const DEFAULT_MAX_FEE_DAY_ZAT: u64 = ZEC / 100;
/// The longest an approval may be written for.
pub const MAX_APPROVAL_HOURS: u64 = 7 * 24;

/// The caps a custodian enforces against what it signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caps {
    /// The largest outflow (outputs that are not change, plus the fee) one
    /// transaction may carry.
    pub max_tx_zat: u64,
    /// The largest outflow in any rolling 24 hours.
    pub max_day_zat: u64,
    /// The largest total of fees in any rolling 24 hours.
    pub max_fee_day_zat: u64,
}

impl Default for Caps {
    fn default() -> Caps {
        Caps { max_tx_zat: DEFAULT_MAX_TX_ZAT, max_day_zat: DEFAULT_MAX_DAY_ZAT, max_fee_day_zat: DEFAULT_MAX_FEE_DAY_ZAT }
    }
}

fn zat_env(get: &dyn Fn(&str) -> Option<String>, name: &str, default: u64) -> Result<u64, String> {
    match get(name) {
        None => Ok(default),
        Some(s) if s.trim().is_empty() => Ok(default),
        Some(s) => s
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("{} must be a whole number of zatoshi, not {:?}", name, s)),
    }
}

impl Caps {
    /// From `ZYN_CUSTODY_MAX_{TX,DAY,FEE_DAY}_ZAT`, each defaulting low.
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Result<Caps, String> {
        let c = Caps {
            max_tx_zat: zat_env(get, ENV_MAX_TX, DEFAULT_MAX_TX_ZAT)?,
            max_day_zat: zat_env(get, ENV_MAX_DAY, DEFAULT_MAX_DAY_ZAT)?,
            max_fee_day_zat: zat_env(get, ENV_MAX_FEE_DAY, DEFAULT_MAX_FEE_DAY_ZAT)?,
        };
        if c.max_tx_zat > c.max_day_zat {
            return Err(format!(
                "{} ({}) is above {} ({}): one transaction could never fit in a day",
                ENV_MAX_TX, c.max_tx_zat, ENV_MAX_DAY, c.max_day_zat
            ));
        }
        Ok(c)
    }

    pub fn from_env() -> Result<Caps, String> {
        Caps::from_lookup(&|k| std::env::var(k).ok())
    }
}

/// What the policy does with a spend request it would refuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Run every check, log what would be refused, and sign. The rollout's
    /// first step.
    Observe,
    /// Refuse.
    Enforce,
}

/// Whether the blind ops (`OP_ROUND1`/`OP_ROUND2`, a bare sighash) are served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Blind {
    Allow,
    Refuse,
}

/// What a custodian says to a blind op it no longer serves.
pub const BLIND_REFUSED: &str =
    "this custodian signs only spend requests it can read — update the coordinator";

/// How a custodian's Zcash share is to be run, from its environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// `None`: no spend policy (spend ops refused, blind ops served).
    pub policy: Option<Mode>,
    pub blind: Blind,
    /// Set only by [`ENV_UNSAFE_BLIND_MAINNET`] on mainnet.
    pub unsafe_blind_mainnet: bool,
}

/// Read `ZYN_CUSTODY_POLICY` (off | observe | enforce) and
/// `ZYN_CUSTODY_BLIND` (allow | refuse; default refuse under enforce, allow
/// otherwise) for `chain`.
///
/// On mainnet a custodian with no spend policy does not start, unless
/// [`ENV_UNSAFE_BLIND_MAINNET`] is exactly [`UNSAFE_BLIND_MAINNET_YES`]: an
/// install that forgot the policy must not quietly sign whatever the
/// coordinator sends. The rollout decides, by name.
pub fn settings(get: &dyn Fn(&str) -> Option<String>, chain: u32) -> Result<Settings, String> {
    let val = |k: &str| get(k).map(|v| v.trim().to_ascii_lowercase()).filter(|v| !v.is_empty());
    let policy = match val(ENV_POLICY).as_deref() {
        None | Some("off") => None,
        Some("observe") => Some(Mode::Observe),
        Some("enforce") => Some(Mode::Enforce),
        Some(other) => return Err(format!("{} must be off, observe or enforce, not {:?}", ENV_POLICY, other)),
    };
    let blind = match val(ENV_BLIND).as_deref() {
        None => {
            if policy == Some(Mode::Enforce) {
                Blind::Refuse
            } else {
                Blind::Allow
            }
        }
        Some("allow") => Blind::Allow,
        Some("refuse") => Blind::Refuse,
        Some(other) => return Err(format!("{} must be allow or refuse, not {:?}", ENV_BLIND, other)),
    };
    if policy.is_none() && blind == Blind::Refuse {
        return Err(format!(
            "{}=refuse with no {}: this custodian could sign nothing; set {}=observe or enforce",
            ENV_BLIND, ENV_POLICY, ENV_POLICY
        ));
    }
    let unsafe_raw = get(ENV_UNSAFE_BLIND_MAINNET).filter(|v| !v.trim().is_empty());
    let unsafe_blind_mainnet = match unsafe_raw.as_deref().map(str::trim) {
        None => false,
        Some(UNSAFE_BLIND_MAINNET_YES) => true,
        Some(_) => {
            return Err(format!(
                "{} is set but not to {:?}; unset it, or set it exactly",
                ENV_UNSAFE_BLIND_MAINNET, UNSAFE_BLIND_MAINNET_YES
            ))
        }
    };
    if chain == MAINNET_CHAIN && policy.is_none() && !unsafe_blind_mainnet {
        return Err(format!(
            "this is a mainnet custodian (chain {}) with no spend policy: it would sign any transaction the \
             coordinator sends. Set {}=observe or enforce with {}, {}, {} and {} — or, to run without one \
             anyway, {}={}",
            MAINNET_CHAIN,
            ENV_POLICY,
            ENV_VAULT_FVK,
            ENV_MAX_TX,
            ENV_MAX_DAY,
            ENV_MAX_FEE_DAY,
            ENV_UNSAFE_BLIND_MAINNET,
            UNSAFE_BLIND_MAINNET_YES
        ));
    }
    Ok(Settings { policy, blind, unsafe_blind_mainnet: unsafe_blind_mainnet && chain == MAINNET_CHAIN })
}

/// The coordinator's switch: `ZYN_CUSTODY_SPEND_OPS=on` sends spend requests
/// (ops 9/10) for anchors and exits; unset or `off`, the blind ops as before.
pub const ENV_SPEND_OPS: &str = "ZYN_CUSTODY_SPEND_OPS";

pub fn spend_ops_from_env() -> Result<bool, String> {
    match std::env::var(ENV_SPEND_OPS).ok().map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("off") => Ok(false),
        Some("on") => Ok(true),
        Some(other) => Err(format!("{} must be on or off, not {:?}; nothing is signed until it is", ENV_SPEND_OPS, other)),
    }
}

/// The per-transaction cap as the coordinator reads it, to keep each payout
/// under what the custodians will sign without an approval.
pub fn max_tx_from_env() -> Result<u64, String> {
    zat_env(&|k| std::env::var(k).ok(), ENV_MAX_TX, DEFAULT_MAX_TX_ZAT)
}

// ---- refusals ----

/// Why a spend was refused. Always said, always logged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal(pub String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn refuse<T>(why: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal(why.into()))
}

// ---- what leaves ----

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum To {
    /// An Orchard/Ironwood receiver, raw.
    Shielded([u8; 43]),
    /// A transparent script.
    Transparent(Vec<u8>),
}

/// One payment out of the vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outflow {
    pub to: To,
    pub value: u64,
}

impl Outflow {
    /// `tag u8 ‖ value u64 ‖ body` (see [`approval_digest`]).
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match &self.to {
            To::Shielded(raw) => {
                out.push(0);
                out.extend_from_slice(&self.value.to_be_bytes());
                out.extend_from_slice(raw);
            }
            To::Transparent(script) => {
                out.push(1);
                out.extend_from_slice(&self.value.to_be_bytes());
                out.extend_from_slice(&(script.len() as u16).to_be_bytes());
                out.extend_from_slice(script);
            }
        }
        out
    }

    /// The recipient as a wallet shows it.
    pub fn display_to(&self, network: Network) -> String {
        use zcash_protocol::consensus::NetworkType;
        let nt = match network {
            Network::MainNetwork => NetworkType::Main,
            Network::TestNetwork => NetworkType::Test,
        };
        match &self.to {
            To::Shielded(raw) => {
                use zcash_address::unified::{Address, Encoding, Receiver};
                Address::try_from_items(vec![Receiver::Orchard(*raw)])
                    .map(|ua| ua.encode(&nt))
                    .unwrap_or_else(|_| format!("orchard:{}", hex(raw)))
            }
            To::Transparent(script) => match crate::spend_request::standard_address(script) {
                Some(a) => t_address(&a, network),
                None => format!("script:{}", hex(script)),
            },
        }
    }
}

fn t_address(a: &zcash_transparent::address::TransparentAddress, network: Network) -> String {
    use zcash_transparent::address::TransparentAddress as T;
    let (p2pkh, p2sh): ([u8; 2], [u8; 2]) = match network {
        Network::MainNetwork => ([0x1C, 0xB8], [0x1C, 0xBD]),
        Network::TestNetwork => ([0x1D, 0x25], [0x1C, 0xBA]),
    };
    let mut body = Vec::with_capacity(26);
    match a {
        T::PublicKeyHash(h) => {
            body.extend_from_slice(&p2pkh);
            body.extend_from_slice(h);
        }
        T::ScriptHash(h) => {
            body.extend_from_slice(&p2sh);
            body.extend_from_slice(h);
        }
    }
    let check = sha2::Sha256::digest(sha2::Sha256::digest(&body));
    body.extend_from_slice(&check[..4]);
    crate::solana::base58_encode(&body)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

pub fn unhex32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, x) in out.iter_mut().enumerate() {
        *x = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// The approval digest: SHA-256 over a canonical, length-framed, type-tagged
/// encoding of what a spend does, so no two different spends share one.
///
/// ```text
/// "zyn.custody.approve.v1"
/// chain u32 ‖ vault[32] ‖ network u8 ‖ kind u8 ‖ fee u64
/// nullifier count u32 ‖ (nullifier[32])*            sorted ascending
/// outflow count u32 ‖ (outflow)*                    sorted by encoded bytes
///   outflow = tag u8 ‖ value u64 ‖ body
///     tag 0: raw address[43]     tag 1: script len u16 ‖ script
/// ```
///
/// It leaves out per-build randomness (rseed, rcv, alpha, cmx, the padding),
/// so a retry of the same payout has the same digest.
pub fn approval_digest(
    chain: u32,
    vault: &[u8; 32],
    network: Network,
    kind: SpendKind,
    fee: u64,
    nullifiers: &[[u8; 32]],
    outflows: &[Outflow],
) -> [u8; 32] {
    let mut h = sha2::Sha256::new();
    h.update(b"zyn.custody.approve.v1");
    h.update(chain.to_be_bytes());
    h.update(vault);
    h.update([network_byte(network), kind.byte()]);
    h.update(fee.to_be_bytes());
    let mut nfs = nullifiers.to_vec();
    nfs.sort();
    h.update((nfs.len() as u32).to_be_bytes());
    for n in &nfs {
        h.update(n);
    }
    let mut outs: Vec<Vec<u8>> = outflows.iter().map(Outflow::encode).collect();
    outs.sort();
    h.update((outs.len() as u32).to_be_bytes());
    for o in &outs {
        h.update(o);
    }
    h.finalize().into()
}

// ---- the checks ----

/// An output whose note the custodian has opened: the stated recipient and
/// value are what its `cmx` commits to. Only [`verify_output`] makes one, so
/// no output is ever classified on what was merely stated.
pub struct VerifiedOutput {
    recipient: orchard::Address,
    value: u64,
}

impl VerifiedOutput {
    pub fn recipient(&self) -> &orchard::Address {
        &self.recipient
    }
    pub fn value(&self) -> u64 {
        self.value
    }
}

/// Open one action's output: `verify_note_commitment` binds the stated note
/// to the commitment the chain will see.
pub fn verify_output(i: usize, action: &orchard::pczt::Action) -> Result<VerifiedOutput, Refusal> {
    let o = action.output();
    if let Err(e) = o.verify_note_commitment(action.spend()) {
        return refuse(format!("output {} cannot be opened: {} — every output must be one the custodian can read", i, e));
    }
    match (o.recipient(), o.value()) {
        (Some(r), Some(v)) => Ok(VerifiedOutput { recipient: *r, value: v.inner() }),
        _ => refuse(format!("output {} states no note", i)),
    }
}

/// What the custodian will sign: its own sighash, and one alpha per vault
/// spend, in action order (the order the coordinator's packages come in).
pub struct Signable {
    pub sighash: [u8; 32],
    pub alphas: Vec<Randomizer<PallasBlake2b512>>,
    /// The actions whose spends are the vault's.
    pub vault_spends: Vec<usize>,
}

/// Steps 2–3: rebuild the transaction and find the actions this vault signs.
/// What observe mode needs to sign at all.
pub fn signable(req: &SpendRequest, fvk: &FullViewingKey) -> Result<Signable, Refusal> {
    let sighash = req.sighash().map_err(|e| Refusal(format!("the transaction cannot be rebuilt: {}", e)))?;
    let mut alphas = Vec::new();
    let mut vault_spends = Vec::new();
    for (i, a) in req.bundle.actions().iter().enumerate() {
        let s = a.spend();
        // Always the custodian's own viewing key: the request has none.
        if s.verify_rk(Some(fvk)).is_ok() {
            let Some(alpha) = *s.alpha() else {
                return refuse(format!("spend {} has no alpha", i));
            };
            alphas.push(Randomizer::from_scalar(alpha));
            vault_spends.push(i);
        }
    }
    if vault_spends.is_empty() {
        return refuse("no spend in this transaction is the vault's — nothing for this custodian to sign");
    }
    Ok(Signable { sighash, alphas, vault_spends })
}

/// What a spend does, once every check has passed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub kind: SpendKind,
    /// The vault notes it spends: spends with value. Sorted.
    pub nullifiers: Vec<[u8; 32]>,
    /// Payments that are not change, with value. A zero-value output to a
    /// stranger is padding and moves nothing.
    pub outflows: Vec<Outflow>,
    pub fee: u64,
    /// Outflows plus the fee: everything that leaves the vault.
    pub outflow: u64,
    pub expiry: u32,
    pub digest: [u8; 32],
}

/// Where a check runs: the custodian's own key, network, chain and vault.
pub struct Context<'a> {
    pub fvk: &'a FullViewingKey,
    pub network: Network,
    pub chain: u32,
    pub vault: [u8; 32],
}

/// Steps 1b and 3–7, over a decoded request and the vault spends
/// [`signable`] found. Pure: no ledger, no clock.
pub fn check(req: &SpendRequest, s: &Signable, cx: &Context) -> Result<Checked, Refusal> {
    let fvk = cx.fvk;
    if req.network != cx.network {
        return refuse(format!(
            "the request is for Zcash {:?}, this custodian's vault is on {:?}",
            req.network, cx.network
        ));
    }
    let expiry = u32::from(req.env.expiry);
    if expiry == 0 {
        return refuse("the transaction never expires (expiry height 0); a payout always does");
    }
    let actions = req.bundle.actions();

    // 3. Every spend that is not the vault's must be padding: a dummy note of
    // no value, opened with its own key.
    for (i, a) in actions.iter().enumerate() {
        let sp = a.spend();
        let value = sp.value().map(|v| v.inner());
        if s.vault_spends.contains(&i) {
            if sp.dummy_sk().is_some() {
                return refuse(format!("spend {} is the vault's and also claims to be padding", i));
            }
            continue;
        }
        let Some(sk) = sp.dummy_sk() else {
            return refuse(format!("spend {} is not the vault's and is not padding — a spend of a note that is not the vault's", i));
        };
        if value != Some(0) {
            return refuse(format!("spend {} is padding with a value ({} zat); padding carries none", i, value.unwrap_or(0)));
        }
        let dfvk = FullViewingKey::from(sk);
        if let Err(e) = sp.verify_nullifier(Some(&dfvk)) {
            return refuse(format!("padding spend {} does not open: {}", i, e));
        }
    }

    // 4. Open every note before anything is classified.
    let mut spent: u128 = 0;
    let mut nullifiers = Vec::new();
    for &i in &s.vault_spends {
        let sp = actions[i].spend();
        if let Err(e) = sp.verify_nullifier(Some(fvk)) {
            return refuse(format!("spend {} is keyed to the vault but its note does not open: {} — a spend of a note that is not the vault's", i, e));
        }
        let v = sp.value().map(|v| v.inner()).unwrap_or(0);
        spent += u128::from(v);
        if v > 0 {
            nullifiers.push(sp.nullifier().to_bytes());
        }
    }
    let mut verified = Vec::with_capacity(actions.len());
    for (i, a) in actions.iter().enumerate() {
        verified.push(verify_output(i, a)?);
        if let Err(e) = a.verify_cv_net() {
            return refuse(format!("action {}'s value commitment does not match its notes: {}", i, e));
        }
    }
    if let Err(e) = req.bundle.verify_cross_address_restriction() {
        return refuse(format!("the bundle breaks its pool's cross-address rule: {}", e));
    }
    let (magnitude, sign) = req.bundle.value_sum().magnitude_sign();
    let value_sum: i128 = match sign {
        orchard::value::Sign::Positive => i128::from(magnitude),
        orchard::value::Sign::Negative => -i128::from(magnitude),
    };
    let created: u128 = verified.iter().map(|o| u128::from(o.value)).sum();
    if value_sum != spent as i128 - created as i128 {
        return refuse(format!(
            "the bundle's value balance ({}) is not its notes' (spent {} − created {})",
            value_sum, spent, created
        ));
    }

    // 5. Classify, only what was opened.
    let mut outflows = Vec::new();
    let mut real_outputs = 0usize;
    for o in &verified {
        if o.value > 0 {
            real_outputs += 1;
        }
        let change = fvk.scope_for_address(&o.recipient).is_some();
        if !change && o.value > 0 {
            outflows.push(Outflow { to: To::Shielded(o.recipient.to_raw_address_bytes()), value: o.value });
        }
    }
    for t in &req.transparent {
        outflows.push(Outflow { to: To::Transparent(t.script.clone()), value: t.value });
    }
    // Scripts are checked here too, not only when the sighash was taken.
    for (i, t) in req.transparent.iter().enumerate() {
        if crate::spend_request::standard_address(&t.script).is_none() {
            return refuse(format!("transparent output {} pays a script that is not P2PKH or P2SH", i));
        }
    }

    // 6. Shape and fee: no more actions than the notes need, and exactly the
    // ZIP-317 fee, which leaves the vault like any other outflow.
    let real_spends = nullifiers.len();
    let needed = if req.bundle.flags().cross_address_enabled() {
        real_spends.max(real_outputs)
    } else {
        real_spends + real_outputs
    }
    .max(2);
    if actions.len() != needed {
        return refuse(format!(
            "{} actions where {} spend(s) and {} output(s) need {} — padding beyond the actions needed is refused",
            actions.len(),
            real_spends,
            real_outputs,
            needed
        ));
    }
    let transparent: u128 = req.transparent.iter().map(|t| u128::from(t.value)).sum();
    let fee = value_sum - transparent as i128;
    let expected = crate::payout::zip317_fee(actions.len(), req.transparent.len());
    if fee != i128::from(expected) {
        return refuse(format!("the fee is {} zat; ZIP-317 for {} actions and {} transparent outputs is {}", fee, actions.len(), req.transparent.len(), expected));
    }
    let fee = expected;
    let mut total: u64 = fee;
    for o in &outflows {
        total = match total.checked_add(o.value) {
            Some(t) => t,
            None => return refuse("the outflow does not fit in 64 bits"),
        };
    }

    // 7. Kind.
    if req.kind == SpendKind::Anchor {
        if !outflows.is_empty() {
            return refuse(format!("an anchor pays nothing out but its fee, and this one pays {} output(s)", outflows.len()));
        }
        let memos = anchor_memos(req, fvk)?;
        if memos != 1 {
            return refuse(format!("an anchor carries exactly one anchor memo to the vault, and this one carries {}", memos));
        }
    }

    nullifiers.sort();
    let digest = approval_digest(cx.chain, &cx.vault, req.network, req.kind, fee, &nullifiers, &outflows);
    Ok(Checked { kind: req.kind, nullifiers, outflows, fee, outflow: total, expiry, digest })
}

/// How many outputs decrypt, with the vault's own keys, to an anchor memo.
fn anchor_memos(req: &SpendRequest, fvk: &FullViewingKey) -> Result<usize, Refusal> {
    let effects = match req.bundle.extract_effects::<ZatBalance>() {
        Ok(Some(b)) => b,
        _ => return refuse("the bundle's outputs cannot be read for the anchor memo"),
    };
    let ivks = [Scope::External, Scope::Internal].map(|s| PreparedIncomingViewingKey::new(&fvk.to_ivk(s)));
    let mut n = 0;
    for action in effects.actions() {
        let memo = match req.pool {
            ValuePool::Orchard => {
                let d = OrchardDomain::for_action(action);
                ivks.iter().find_map(|k| try_note_decryption(&d, k, action)).map(|(_, _, m)| m)
            }
            ValuePool::Ironwood => {
                let d = IronwoodDomain::for_action(action);
                ivks.iter().find_map(|k| try_note_decryption(&d, k, action)).map(|(_, _, m)| m)
            }
        };
        if memo.is_some_and(|m| crate::memo::is_anchor(&m)) {
            n += 1;
        }
    }
    Ok(n)
}

// ---- approvals ----

/// `<share-dir>/approvals/<digest>`: one spend allowed past the caps, once,
/// until it expires. Written by `zyn-custodian approve`.
pub struct Approvals {
    dir: PathBuf,
}

impl Approvals {
    pub fn new(dir: PathBuf) -> Approvals {
        Approvals { dir }
    }

    fn path(&self, digest: &[u8; 32]) -> PathBuf {
        self.dir.join(hex(digest))
    }

    /// Write an approval for `digest`, valid for `hours`.
    pub fn approve(&self, digest: &[u8; 32], hours: u64, now: u64) -> Result<PathBuf, String> {
        if hours == 0 || hours > MAX_APPROVAL_HOURS {
            return Err(format!("an approval lasts 1 to {} hours, not {}", MAX_APPROVAL_HOURS, hours));
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("cannot create {}: {}", self.dir.display(), e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("cannot restrict {}: {}", self.dir.display(), e))?;
        }
        let body = serde_json::json!({ "digest": hex(digest), "expires": now + hours * 3600 }).to_string();
        let p = self.path(digest);
        crate::shares::write_private(&p, body.as_bytes()).map_err(|e| format!("cannot write {}: {}", p.display(), e))?;
        crate::outflow::sync_dir(&p)?;
        Ok(p)
    }

    /// Whether an unexpired approval for `digest` is on disk. Anything
    /// unreadable is no approval.
    pub fn valid(&self, digest: &[u8; 32], now: u64) -> Result<bool, String> {
        let p = self.path(digest);
        let raw = match std::fs::read(&p) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("cannot read {}: {}", p.display(), e)),
        };
        if let Err(e) = crate::shares::check_private(&p) {
            return Err(format!("approval ignored: {}", e));
        }
        let v: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| format!("approval {} is not JSON; ignored", p.display()))?;
        let named = v.get("digest").and_then(|d| d.as_str()).and_then(unhex32);
        let expires = v.get("expires").and_then(|e| e.as_u64());
        match (named, expires) {
            (Some(d), Some(x)) if &d == digest => Ok(x > now),
            _ => Err(format!("approval {} does not name its digest and expiry; ignored", p.display())),
        }
    }

    /// Consume an approval: it allowed one spend.
    pub fn consume(&self, digest: &[u8; 32]) -> Result<(), String> {
        let p = self.path(digest);
        std::fs::remove_file(&p).map_err(|e| format!("cannot remove {}: {}", p.display(), e))?;
        crate::outflow::sync_dir(&p)
    }
}

// ---- the stateful policy a custodian holds ----

/// How a request stood against the caps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// Inside every cap.
    Within,
    /// Over a cap, with an approval file for its digest.
    ApprovalFile,
    /// The same spend (same digest) was already approved and recorded.
    RecordedApproval,
}

/// What round one admitted and round two needs: kept with the open request.
pub struct Admitted {
    pub sighash: [u8; 32],
    pub alphas: Vec<Randomizer<PallasBlake2b512>>,
    /// `None` when a check failed and observe mode signed it anyway.
    pub checked: Option<Checked>,
}

pub type Log = Box<dyn Fn(&str) + Send>;

/// Everything one custodian needs to decide on a spend request.
pub struct SpendPolicy {
    pub mode: Mode,
    fvk: FullViewingKey,
    network: Network,
    chain: u32,
    caps: Caps,
    ledger: Ledger,
    approvals: Approvals,
    log: Log,
}

/// Read a viewing key file: 96 bytes of hex, owner-only.
pub fn load_fvk(path: &Path) -> Result<FullViewingKey, String> {
    crate::shares::check_private(path).map_err(|e| format!("{}: {}", ENV_VAULT_FVK, e))?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: cannot read {}: {}", ENV_VAULT_FVK, path.display(), e))?;
    let t = text.trim();
    if t.len() != 192 || !t.is_ascii() {
        return Err(format!("{}: {} is not 96 bytes of hex", ENV_VAULT_FVK, path.display()));
    }
    let mut b = [0u8; 96];
    for (i, x) in b.iter_mut().enumerate() {
        *x = u8::from_str_radix(&t[i * 2..i * 2 + 2], 16).map_err(|_| format!("{}: {} is not hex", ENV_VAULT_FVK, path.display()))?;
    }
    FullViewingKey::from_bytes(&b).ok_or_else(|| format!("{}: {} is not an Orchard full viewing key", ENV_VAULT_FVK, path.display()))
}

/// Refuse a viewing key that is not this share's vault's: its spend key must
/// be the group key, or no spend would ever verify.
pub fn fvk_matches(fvk: &FullViewingKey, group: &reddsa::frost::redpallas::VerifyingKey) -> Result<(), String> {
    let ak = group.serialize().map_err(|_| "the group key does not serialize".to_string())?;
    if fvk.to_bytes()[..32] != ak[..] {
        return Err(format!(
            "{} is not this vault's viewing key: its spend key is not the share's group key",
            ENV_VAULT_FVK
        ));
    }
    Ok(())
}

/// The Zcash network a Zyn chain's vault is on.
pub fn network_for_chain(chain: u32) -> Network {
    if chain == MAINNET_CHAIN {
        Network::MainNetwork
    } else {
        Network::TestNetwork
    }
}

impl SpendPolicy {
    /// `group` is the share's group key: the viewing key must be the one
    /// whose spends this share authorises, or nothing would ever verify —
    /// refused here rather than discovered as a refusal of every spend.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mode: Mode,
        fvk: FullViewingKey,
        group: &reddsa::frost::redpallas::VerifyingKey,
        chain: u32,
        caps: Caps,
        ledger: Ledger,
        approvals: Approvals,
        log: Log,
    ) -> Result<SpendPolicy, String> {
        fvk_matches(&fvk, group)?;
        Ok(SpendPolicy { mode, fvk, network: network_for_chain(chain), chain, caps, ledger, approvals, log })
    }

    pub fn caps(&self) -> Caps {
        self.caps
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    fn say(&self, s: &str) {
        (self.log)(s)
    }

    /// Log a refusal, with every outflow and the approval digest when it is
    /// over a cap.
    fn refusal_lines(&self, c: &Checked, why: &str) -> String {
        let mut s = format!("zyn-custodian: refused a {} spend: {}", c.kind.name(), why);
        for o in &c.outflows {
            s.push_str(&format!("\n  outflow {} zat to {}", o.value, o.display_to(self.network)));
        }
        s.push_str(&format!("\n  fee {} zat\n  approval digest {}", c.fee, hex(&c.digest)));
        s.push_str(&format!(
            "\n  after checking every outflow above, approve with: zyn-custodian approve {} [--hours 24]",
            hex(&c.digest)
        ));
        s
    }

    fn entry(&self, c: &Checked, now: u64, approved: bool) -> Entry {
        Entry {
            t: now,
            kind: c.kind.name().into(),
            nullifiers: c.nullifiers.clone(),
            outflow: c.outflow,
            fee: c.fee,
            digest: c.digest,
            expiry: c.expiry,
            approved,
            lapsed: false,
        }
    }

    /// Step 8: would this request, added to the ledger, stay inside every
    /// cap? Nothing is recorded.
    pub fn coverage(&self, c: &Checked, now: u64) -> Result<Coverage, Refusal> {
        self.ledger.check_clock(now).map_err(Refusal)?;
        if self.ledger.approved_in_window(&c.digest, now) {
            return Ok(Coverage::RecordedApproval);
        }
        let sums = self.ledger.sums(now, Some(&self.entry(c, now, false)));
        let over = if c.outflow > self.caps.max_tx_zat {
            Some(format!("its outflow {} zat is over the per-transaction cap of {}", c.outflow, self.caps.max_tx_zat))
        } else if sums.outflow > self.caps.max_day_zat {
            Some(format!("it would bring the last 24 hours' outflow to {} zat, over the daily cap of {}", sums.outflow, self.caps.max_day_zat))
        } else if sums.fee > self.caps.max_fee_day_zat {
            Some(format!("it would bring the last 24 hours' fees to {} zat, over the daily fee cap of {}", sums.fee, self.caps.max_fee_day_zat))
        } else {
            None
        };
        let Some(why) = over else { return Ok(Coverage::Within) };
        match self.approvals.valid(&c.digest, now) {
            Ok(true) => Ok(Coverage::ApprovalFile),
            Ok(false) => Err(Refusal(self.refusal_lines(c, &why))),
            Err(e) => Err(Refusal(self.refusal_lines(c, &format!("{}; {}", why, e)))),
        }
    }

    /// Round one: decode, rebuild, check, and weigh against the caps.
    pub fn round1(&mut self, request: &[u8], vault: [u8; 32], now: u64) -> Result<Admitted, Refusal> {
        let req = match crate::spend_request::decode(request) {
            Ok(r) => r,
            Err(e) => {
                let r = Refusal(format!("zyn-custodian: refused a spend request that does not parse: {}", e));
                self.say(&r.0);
                return Err(r);
            }
        };
        let s = match signable(&req, &self.fvk) {
            Ok(s) => s,
            Err(r) => {
                let r = Refusal(format!("zyn-custodian: refused a spend request: {}", r));
                self.say(&r.0);
                return Err(r);
            }
        };
        let cx = Context { fvk: &self.fvk, network: self.network, chain: self.chain, vault };
        let verdict = check(&req, &s, &cx)
            .map_err(|r| Refusal(format!("zyn-custodian: refused a {} spend: {}", req.kind.name(), r)))
            .and_then(|c| self.coverage(&c, now).map(|_| c));
        match (verdict, self.mode) {
            (Ok(c), _) => Ok(Admitted { sighash: s.sighash, alphas: s.alphas, checked: Some(c) }),
            (Err(r), Mode::Enforce) => {
                self.say(&r.0);
                Err(r)
            }
            (Err(r), Mode::Observe) => {
                self.say(&format!("zyn-custodian: observe mode — would refuse, signing anyway: {}", r));
                // Signed anyway; recorded if its outflow could be read.
                let checked = check(&req, &s, &cx).ok();
                Ok(Admitted { sighash: s.sighash, alphas: s.alphas, checked })
            }
        }
    }

    /// Round two, before any share is released: the caps again against the
    /// ledger as it is now, then the record (fsync), then the approval
    /// consumed. `Ok` means release.
    pub fn round2(&mut self, a: &Admitted, now: u64) -> Result<(), Refusal> {
        let Some(c) = &a.checked else {
            // Observe mode, a request whose outflow could not be read.
            return match self.mode {
                Mode::Observe => Ok(()),
                Mode::Enforce => Err(Refusal("zyn-custodian: refused: round one admitted nothing".into())),
            };
        };
        let cov = match self.coverage(c, now) {
            Ok(cov) => cov,
            Err(r) if self.mode == Mode::Observe => {
                // Signed anyway, and recorded as not approved, so it counts.
                self.say(&format!("zyn-custodian: observe mode — would refuse at round two, signing anyway: {}", r));
                Coverage::Within
            }
            Err(r) => {
                self.say(&r.0);
                return Err(r);
            }
        };
        let approved = cov != Coverage::Within;
        if let Err(e) = self.ledger.record(self.entry(c, now, approved)) {
            let r = Refusal(format!("zyn-custodian: refused: the outflow could not be recorded, so no share is released: {}", e));
            if self.mode == Mode::Observe {
                self.say(&format!("zyn-custodian: observe mode — {}; signing anyway", r));
                return Ok(());
            }
            self.say(&r.0);
            return Err(r);
        }
        if cov == Coverage::ApprovalFile {
            match self.approvals.consume(&c.digest) {
                Ok(()) => self.say(&format!(
                    "zyn-custodian: approval {} used for a {} spend of {} zat",
                    hex(&c.digest),
                    c.kind.name(),
                    c.outflow
                )),
                Err(e) => {
                    let r = Refusal(format!("zyn-custodian: refused: the approval could not be consumed: {}", e));
                    self.say(&r.0);
                    if self.mode == Mode::Enforce {
                        return Err(r);
                    }
                }
            }
        }
        self.say(&format!(
            "zyn-custodian: signed a {} spend: outflow {} zat (fee {}), {} payment(s){}",
            c.kind.name(),
            c.outflow,
            c.fee,
            c.outflows.len(),
            if approved { ", approved" } else { "" }
        ));
        Ok(())
    }
}

/// A vault, its notes and payouts for tests: shared by this module's tests
/// and the wire tests.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use crate::ceremony::{Ceremony, Identifier, VaultKeys};
    use crate::notes::NoteStore;
    use crate::payout::{self, Destination, Envelope, Payment, Payout};
    use orchard::note::{ExtractedNoteCommitment, NoteVersion, RandomSeed, Rho};
    use orchard::value::NoteValue;
    use orchard::Note;
    use zcash_transparent::address::TransparentAddress;

    pub const CHAIN: u32 = 212;
    pub const NOW: u64 = 1_790_000_000;

    pub struct Vault {
        pub keys: Vec<(Identifier, VaultKeys)>,
        pub fvk: FullViewingKey,
        pub id: [u8; 32],
    }

    impl Vault {
        pub fn new() -> Vault {
            let keys: Vec<_> = Ceremony::new(2, 3).unwrap().run(&mut rand::rngs::OsRng).unwrap().into_iter().collect();
            let group = keys[0].1.group_key();
            let fvk = (0u8..64)
                .find_map(|n| crate::ceremony::orchard_viewing_key(&group, [n; 32], [n; 32]))
                .expect("a valid (nk, rivk)");
            let id = crate::custody_auth::vault_id(&keys[0].1.public_package);
            Vault { keys, fvk, id }
        }

        pub fn group(&self) -> reddsa::frost::redpallas::VerifyingKey {
            *self.keys[0].1.public_package.verifying_key()
        }

        pub fn address(&self) -> orchard::Address {
            self.fvk.address_at(0u32, Scope::External)
        }

        /// A store holding one note per value, at the vault's address.
        pub fn store(&self, values: &[u64], nv: NoteVersion) -> NoteStore {
            let mut store = NoteStore::new();
            store.begin_block(1);
            for (i, v) in values.iter().enumerate() {
                let rho = Rho::from_bytes(&[5 + i as u8; 32]).unwrap();
                let rseed = (0u8..=255)
                    .find_map(|k| Option::from(RandomSeed::from_bytes([k; 32], &rho)))
                    .unwrap();
                let note = Note::from_parts(self.address(), NoteValue::from_raw(*v), rho, rseed, nv).unwrap();
                let pos = store.append(&ExtractedNoteCommitment::from(note.commitment()), true).unwrap();
                store.hold(note, pos, 1, [i as u8; 32]);
            }
            store
        }

        pub fn cx(&self) -> Context<'_> {
            Context { fvk: &self.fvk, network: Network::TestNetwork, chain: CHAIN, vault: self.id }
        }
    }

    pub fn env() -> Envelope {
        Envelope::testnet_at(4_326_900)
    }

    pub fn stranger() -> orchard::Address {
        let sk = orchard::keys::SpendingKey::from_bytes([42u8; 32]).unwrap();
        FullViewingKey::from(&sk).address_at(0u32, Scope::External)
    }

    pub fn t_dest(n: u8) -> Destination {
        Destination::Transparent(TransparentAddress::PublicKeyHash([n; 20]))
    }

    /// A payout from `pool`, and its spend request.
    pub fn payout(v: &Vault, pool: ValuePool, notes: &[u64], pay: &[Payment], kind: SpendKind) -> (Payout, Vec<u8>) {
        let env = env();
        let version = env.bundle_version_for(pool).unwrap();
        let store = v.store(notes, version.note_version());
        let p = payout::build(&store, &v.fvk, Some(v.fvk.to_ovk(Scope::External)), pay, v.address(), version, rand::rngs::OsRng)
            .expect("the vault can pay this");
        let req = p.to_spend_request(&env, kind, Network::TestNetwork).unwrap();
        (p, req)
    }

    /// A transparent exit from the Orchard pool (restricted).
    pub fn orchard_exit(v: &Vault, zat: u64) -> (Payout, Vec<u8>) {
        payout(v, ValuePool::Orchard, &[1_000_000], &[Payment::new(t_dest(42), zat)], SpendKind::Exit)
    }

    /// A shielded exit from the Ironwood pool.
    pub fn ironwood_exit(v: &Vault, zat: u64) -> (Payout, Vec<u8>) {
        payout(v, ValuePool::Ironwood, &[1_000_000], &[Payment::new(Destination::Shielded(stranger()), zat)], SpendKind::Exit)
    }

    pub fn anchor_memo() -> [u8; 512] {
        let mut m = [0u8; 512];
        m[..3].copy_from_slice(crate::memo::ANCHOR_TAG);
        m[3] = crate::memo::MEMO_VERSION;
        m[4..8].copy_from_slice(&CHAIN.to_be_bytes());
        m[8..16].copy_from_slice(&7u64.to_be_bytes());
        m[16..48].copy_from_slice(&[9u8; 32]);
        m
    }

    /// An anchor: the vault pays itself 10,000 zat with the anchor memo.
    pub fn anchor(v: &Vault) -> (Payout, Vec<u8>) {
        let mut p = Payment::new(Destination::Shielded(v.address()), 10_000);
        p.memo = anchor_memo();
        payout(v, ValuePool::Ironwood, &[1_000_000], &[p], SpendKind::Anchor)
    }

    pub fn checked(v: &Vault, req: &[u8]) -> Result<Checked, Refusal> {
        let r = crate::spend_request::decode(req).map_err(Refusal)?;
        let s = signable(&r, &v.fvk)?;
        check(&r, &s, &v.cx())
    }

    pub fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zyn-spend-{}-{}-{}", name, std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub type Logged = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    /// A policy over a fresh ledger in `dir`, logging into the returned list.
    pub fn policy_in(v: &Vault, dir: &Path, mode: Mode, caps: Caps) -> (SpendPolicy, Logged) {
        let logged: Logged = Default::default();
        let l = logged.clone();
        let ledger = Ledger::open(&dir.join("outflow.jsonl"), true, NOW).unwrap();
        let p = SpendPolicy::new(
            mode,
            v.fvk.clone(),
            &v.group(),
            CHAIN,
            caps,
            ledger,
            Approvals::new(dir.join("approvals")),
            Box::new(move |s: &str| l.lock().unwrap().push(s.to_string())),
        )
        .unwrap();
        (p, logged)
    }

    pub fn policy(v: &Vault, mode: Mode, caps: Caps) -> (SpendPolicy, Logged, PathBuf) {
        let dir = tmpdir("policy");
        let (p, l) = policy_in(v, &dir, mode, caps);
        (p, l, dir)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::payout::{Destination, Payment};
    use crate::spend_request::{Wire, SpendKind};

    fn tamper(req: &[u8], f: impl FnOnce(&mut Wire)) -> Vec<u8> {
        let mut w = Wire::read(req).unwrap();
        f(&mut w);
        w.write()
    }

    fn refused(v: &Vault, req: &[u8]) -> String {
        match checked(v, req) {
            Ok(c) => panic!("admitted: {:?}", c),
            Err(r) => r.0,
        }
    }

    /// Which actions are which, read off the wire.
    fn dummy_action(w: &Wire) -> usize {
        w.actions.iter().position(|a| a.dummy_sk.is_some()).unwrap()
    }
    fn vault_spend_action(w: &Wire) -> usize {
        w.actions.iter().position(|a| a.dummy_sk.is_none() && a.spend_value > 0).unwrap()
    }

    // ---- what an honest coordinator sends is admitted ----

    #[test]
    fn the_custodian_computes_the_coordinators_sighash() {
        let v = Vault::new();
        for (p, req) in [orchard_exit(&v, 400_000), ironwood_exit(&v, 400_000), anchor(&v)] {
            let r = crate::spend_request::decode(&req).unwrap();
            assert_eq!(r.sighash().unwrap(), p.sighash(&env()).unwrap());
            let s = signable(&r, &v.fvk).unwrap();
            let want: Vec<_> = p.needs_signatures(&v.group()).iter().map(|n| n.alpha).collect();
            assert_eq!(s.alphas, want, "the same actions, in the same order, as the coordinator's packages");
        }
    }

    #[test]
    fn change_to_the_vault_is_not_outflow() {
        let v = Vault::new();
        let (p, req) = orchard_exit(&v, 400_000);
        let c = checked(&v, &req).unwrap();
        assert_eq!(c.outflows.len(), 1, "the exit, not the change");
        assert_eq!(c.outflows[0].value, 400_000);
        assert_eq!(c.outflow, 400_000 + p.fee);
        let (p, req) = ironwood_exit(&v, 250_000);
        let c = checked(&v, &req).unwrap();
        assert_eq!(c.outflows, vec![Outflow { to: To::Shielded(stranger().to_raw_address_bytes()), value: 250_000 }]);
        assert_eq!(c.outflow, 250_000 + p.fee);
    }

    #[test]
    fn the_fee_counts_as_outflow() {
        let v = Vault::new();
        let (p, req) = anchor(&v);
        let c = checked(&v, &req).unwrap();
        assert!(c.outflows.is_empty(), "an anchor pays the vault itself");
        assert_eq!(c.fee, p.fee);
        assert_eq!(c.outflow, p.fee, "and still the fee leaves the vault");
        assert_eq!(c.fee, crate::payout::zip317_fee(2, 0));
    }

    #[test]
    fn an_anchor_is_admitted() {
        let v = Vault::new();
        let (_, req) = anchor(&v);
        assert_eq!(checked(&v, &req).unwrap().kind, SpendKind::Anchor);
    }

    #[test]
    fn an_output_the_builder_hid_from_the_ovk_is_still_counted() {
        // The coordinator builds the outputs; it need not encrypt them to the
        // vault's OVK. The custodian opens them from the plaintext and the
        // commitment, not by trial decryption.
        let v = Vault::new();
        let env = env();
        let version = env.bundle_version_for(ValuePool::Ironwood).unwrap();
        let store = v.store(&[1_000_000], version.note_version());
        let p = crate::payout::build(&store, &v.fvk, None, &[Payment::new(Destination::Shielded(stranger()), 300_000)], v.address(), version, rand::rngs::OsRng).unwrap();
        let req = p.to_spend_request(&env, SpendKind::Exit, Network::TestNetwork).unwrap();
        assert_eq!(checked(&v, &req).unwrap().outflow, 300_000 + p.fee);
    }

    // ---- the spec's attacks ----

    #[test]
    fn custodian_refuses_an_output_it_cannot_open() {
        let v = Vault::new();
        let (_, req) = ironwood_exit(&v, 400_000);
        // The stated value is not what the commitment commits to: an output
        // whose real note the custodian cannot see.
        let bad = tamper(&req, |w| {
            let i = w.actions.iter().position(|a| a.output_recipient == stranger().to_raw_address_bytes()).unwrap();
            w.actions[i].output_value -= 1;
        });
        assert!(refused(&v, &bad).contains("cannot be opened"));
        // And a commitment that is not of the stated note at all.
        let bad = tamper(&req, |w| {
            let i = w.actions.iter().position(|a| a.output_recipient == stranger().to_raw_address_bytes()).unwrap();
            w.actions[i].output_rseed[0] ^= 1;
        });
        let e = checked(&v, &bad).unwrap_err().0;
        assert!(e.contains("cannot be opened") || e.contains("rseed"), "{}", e);
    }

    #[test]
    fn a_change_output_whose_cmx_is_not_the_vaults_is_refused() {
        // Red team: classifying change on the stated recipient. The real
        // note pays a stranger; the request says it pays the vault.
        let v = Vault::new();
        let (_, req) = ironwood_exit(&v, 400_000);
        let bad = tamper(&req, |w| {
            let i = w.actions.iter().position(|a| a.output_recipient == stranger().to_raw_address_bytes()).unwrap();
            w.actions[i].output_recipient = v.address().to_raw_address_bytes();
        });
        assert!(refused(&v, &bad).contains("cannot be opened"));
    }

    #[test]
    fn custodian_refuses_a_spend_of_a_note_that_is_not_the_vaults() {
        let v = Vault::new();
        let (_, req) = orchard_exit(&v, 400_000);
        // A spend keyed to the vault whose stated note is not the one the
        // nullifier spends.
        let bad = tamper(&req, |w| {
            let i = vault_spend_action(w);
            w.actions[i].spend_value += 1;
        });
        assert!(refused(&v, &bad).contains("not the vault's"));
        // A spend that is neither the vault's nor padding.
        let (_, req) = ironwood_exit(&v, 400_000);
        let bad = tamper(&req, |w| {
            let i = dummy_action(w);
            w.actions[i].dummy_sk = None;
        });
        assert!(refused(&v, &bad).contains("not the vault's and is not padding"));
    }

    #[test]
    fn custodian_refuses_a_dummy_with_value() {
        let v = Vault::new();
        let (_, req) = ironwood_exit(&v, 400_000);
        let bad = tamper(&req, |w| {
            let i = dummy_action(w);
            w.actions[i].spend_value = 5_000;
        });
        assert!(refused(&v, &bad).contains("padding with a value"));
    }

    #[test]
    fn custodian_refuses_a_fee_above_zip317() {
        let v = Vault::new();
        let (_, req) = orchard_exit(&v, 400_000);
        // 1,000 zat less to the exit: the difference would go to the miner.
        let bad = tamper(&req, |w| w.transparent[0].value -= 1_000);
        assert!(refused(&v, &bad).contains("ZIP-317"));
        // A value balance that is not the notes' is refused before that.
        let bad = tamper(&req, |w| w.value_sum += 1_000);
        assert!(refused(&v, &bad).contains("value balance"));
    }

    #[test]
    fn custodian_refuses_padding_beyond_the_actions_needed() {
        // Red team: pad with dummies to raise the ZIP-317 fee and pay a
        // colluding miner. A bundle of four actions where two are needed,
        // with exactly the four-action fee.
        use orchard::builder::{Builder, BundleType};
        let v = Vault::new();
        let env = env();
        let version = env.bundle_version_for(ValuePool::Ironwood).unwrap();
        let store = v.store(&[1_000_000], version.note_version());
        let note = store.select(1).unwrap().remove(0);
        let bt = BundleType::Transactional { bundle_required: false, pad_to_minimum: Some(4) };
        let mut b = Builder::new(bt, version, version.default_flags(), store.anchor().unwrap()).unwrap();
        b.add_spend(v.fvk.clone(), note.note, store.witness(note.position).unwrap()).unwrap();
        let fee = crate::payout::zip317_fee(4, 0);
        b.add_change_output(v.fvk.clone(), None, v.address(), NoteValue::from_raw(1_000_000 - fee), [0u8; 512]).unwrap();
        let (bundle, _) = b.build_for_pczt(rand::rngs::OsRng).unwrap();
        assert_eq!(bundle.actions().len(), 4);
        let req = crate::spend_request::encode(&bundle, None, ValuePool::Ironwood, &env, SpendKind::Exit, Network::TestNetwork).unwrap();
        assert!(refused(&v, &req).contains("padding beyond the actions needed"));
    }
    use orchard::value::NoteValue;

    #[test]
    fn a_request_cannot_carry_a_viewing_key() {
        // Red team: a request-supplied fvk would make the attacker's spends
        // "verify" as the vault's. The wire has no field for one…
        let v = Vault::new();
        let (_, req) = ironwood_exit(&v, 400_000);
        let r = crate::spend_request::decode(&req).unwrap();
        assert!(r.bundle.actions().iter().all(|a| a.spend().fvk().is_none()));
        // …and one appended anyway is refused.
        let mut with_key = req.clone();
        with_key.extend_from_slice(&v.fvk.to_bytes());
        assert!(crate::spend_request::decode(&with_key).unwrap_err().contains("follow the last action"));
        // A spend of a stranger's note does not verify against the
        // custodian's own key, whatever else is sent.
        let other = Vault::new();
        let (_, theirs) = ironwood_exit(&other, 400_000);
        assert!(checked(&v, &theirs).unwrap_err().0.contains("nothing for this custodian to sign"));
    }

    #[test]
    fn an_anchor_with_outflow_is_refused() {
        let v = Vault::new();
        let (_, exit) = orchard_exit(&v, 400_000);
        let as_anchor = tamper(&exit, |w| w.kind = 1);
        assert!(refused(&v, &as_anchor).contains("an anchor pays nothing out"));
        // An anchor without its memo is refused too.
        let (_, selfsend) = payout(&v, ValuePool::Ironwood, &[1_000_000], &[Payment::new(Destination::Shielded(v.address()), 10_000)], SpendKind::Anchor);
        assert!(refused(&v, &selfsend).contains("exactly one anchor memo"));
    }

    // ---- the rest of what a coordinator could try ----

    #[test]
    fn a_request_for_the_other_network_is_refused() {
        let v = Vault::new();
        let (_, req) = orchard_exit(&v, 400_000);
        let main = tamper(&req, |w| w.network = 0);
        assert!(refused(&v, &main).contains("MainNetwork"));
    }

    #[test]
    fn a_transaction_that_never_expires_is_refused() {
        let v = Vault::new();
        let (_, req) = orchard_exit(&v, 400_000);
        assert!(refused(&v, &tamper(&req, |w| w.expiry = 0)).contains("never expires"));
    }

    #[test]
    fn a_nonstandard_transparent_script_is_refused() {
        let v = Vault::new();
        let (_, req) = orchard_exit(&v, 400_000);
        let bad = tamper(&req, |w| w.transparent[0].script = vec![0x51]);
        assert!(refused(&v, &bad).contains("not P2PKH or P2SH"));
        let bad = tamper(&req, |w| w.transparent[0].script.push(0x00));
        assert!(refused(&v, &bad).contains("not P2PKH or P2SH"));
    }

    #[test]
    fn a_change_output_moved_to_a_stranger_is_outflow() {
        // Not refused by the checks (it is a well-formed transaction), but
        // it is counted as outflow: the caps see it.
        let v = Vault::new();
        let (_, req) = payout(&v, ValuePool::Ironwood, &[1_000_000], &[Payment::new(Destination::Shielded(stranger()), 990_000)], SpendKind::Exit);
        let c = checked(&v, &req).unwrap();
        assert_eq!(c.outflow, 1_000_000, "everything left: the payment and the fee");
    }

    #[test]
    fn malformed_requests_are_refused_and_never_panic() {
        let v = Vault::new();
        let (_, req) = orchard_exit(&v, 400_000);
        for n in [0, 1, 5, 12, 40, req.len() / 2, req.len() - 1] {
            assert!(crate::spend_request::decode(&req[..n]).is_err(), "truncated at {}", n);
        }
        // An action count far beyond the bytes.
        let mut w = Wire::read(&req).unwrap();
        w.actions.clear();
        let mut huge = w.write();
        let at = huge.len() - 4;
        huge[at..].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(crate::spend_request::decode(&huge).is_err());
        // Bit flips anywhere: refused or admitted, never a panic; an
        // admitted flip is one that does not change what the custodian
        // counts.
        let honest = checked(&v, &req).unwrap();
        for i in (0..req.len()).step_by(7) {
            let mut b = req.clone();
            b[i] ^= 0x40;
            if let Ok(c) = checked(&v, &b) {
                // A flip inside the exit's script pays another address the
                // same amount; nothing admitted moves more.
                assert_eq!(c.outflow, honest.outflow, "flip at {}", i);
            }
        }
        for _ in 0..200 {
            let n = rand::random::<usize>() % 3000;
            let junk: Vec<u8> = (0..n).map(|_| rand::random()).collect();
            let _ = checked(&v, &junk);
        }
    }

    #[test]
    fn the_approval_digest_is_the_same_for_a_rebuilt_payout() {
        let v = Vault::new();
        let (_, a) = orchard_exit(&v, 400_000);
        let (_, b) = orchard_exit(&v, 400_000);
        assert_ne!(a, b, "two builds differ in their randomness");
        assert_eq!(checked(&v, &a).unwrap().digest, checked(&v, &b).unwrap().digest);
        let (_, c) = orchard_exit(&v, 400_001);
        assert_ne!(checked(&v, &a).unwrap().digest, checked(&v, &c).unwrap().digest);
    }

    #[test]
    fn two_outflow_sets_that_concatenate_alike_have_different_digests() {
        // One script `s1 ‖ s2` against two scripts `s1`, `s2`; one value
        // split two ways; a shielded body that reads as a script.
        let vault = [1u8; 32];
        let d = |outs: &[Outflow]| approval_digest(CHAIN, &vault, Network::TestNetwork, SpendKind::Exit, 10_000, &[[2u8; 32]], outs);
        let t = |v: u64, s: &[u8]| Outflow { to: To::Transparent(s.to_vec()), value: v };
        assert_ne!(d(&[t(5, &[1, 2, 3, 4])]), d(&[t(5, &[1, 2]), t(0, &[3, 4])]));
        assert_ne!(d(&[t(5, &[1, 2]), t(7, &[3])]), d(&[t(5, &[1]), t(7, &[2, 3])]));
        let raw = [7u8; 43];
        assert_ne!(d(&[Outflow { to: To::Shielded(raw), value: 5 }]), d(&[t(5, &raw)]));
        // Order does not matter; chain, vault, kind, fee and notes do.
        assert_eq!(d(&[t(5, &[1]), t(7, &[2])]), d(&[t(7, &[2]), t(5, &[1])]));
        let base = d(&[t(5, &[1])]);
        assert_ne!(base, approval_digest(CHAIN + 1, &vault, Network::TestNetwork, SpendKind::Exit, 10_000, &[[2u8; 32]], &[t(5, &[1])]));
        assert_ne!(base, approval_digest(CHAIN, &[0u8; 32], Network::TestNetwork, SpendKind::Exit, 10_000, &[[2u8; 32]], &[t(5, &[1])]));
        assert_ne!(base, approval_digest(CHAIN, &vault, Network::MainNetwork, SpendKind::Exit, 10_000, &[[2u8; 32]], &[t(5, &[1])]));
        assert_ne!(base, approval_digest(CHAIN, &vault, Network::TestNetwork, SpendKind::Anchor, 10_000, &[[2u8; 32]], &[t(5, &[1])]));
        assert_ne!(base, approval_digest(CHAIN, &vault, Network::TestNetwork, SpendKind::Exit, 10_001, &[[2u8; 32]], &[t(5, &[1])]));
        assert_ne!(base, approval_digest(CHAIN, &vault, Network::TestNetwork, SpendKind::Exit, 10_000, &[[3u8; 32]], &[t(5, &[1])]));
    }

    // ---- the caps, the ledger and approvals ----

    fn caps(tx: u64, day: u64, fee: u64) -> Caps {
        Caps { max_tx_zat: tx, max_day_zat: day, max_fee_day_zat: fee }
    }

    /// Round one and round two of the policy, as a custodian runs them.
    fn sign(p: &mut SpendPolicy, v: &Vault, req: &[u8], now: u64) -> Result<(), Refusal> {
        let a = p.round1(req, v.id, now)?;
        p.round2(&a, now)
    }

    #[test]
    fn custodian_refuses_past_the_daily_cap_and_signs_with_an_approval_file() {
        let v = Vault::new();
        let (mut p, logged, dir) = policy(&v, Mode::Enforce, caps(500_000, 1_000_000, ZEC));
        // Three payouts from three different notes: every one moves money.
        let (_, a) = payout(&v, ValuePool::Orchard, &[1_000_000], &[Payment::new(t_dest(42), 400_000)], SpendKind::Exit);
        let (_, b) = payout(&v, ValuePool::Orchard, &[1_000_001], &[Payment::new(t_dest(42), 450_000)], SpendKind::Exit);
        let (_, c) = payout(&v, ValuePool::Orchard, &[1_000_002], &[Payment::new(t_dest(42), 300_000)], SpendKind::Exit);
        sign(&mut p, &v, &a, NOW).unwrap();
        sign(&mut p, &v, &b, NOW + 1).unwrap();
        // 400k + 450k + fees, then 300k more is over the day's million.
        let e = sign(&mut p, &v, &c, NOW + 2).unwrap_err().0;
        assert!(e.contains("daily cap"), "{}", e);
        let digest = checked(&v, &c).unwrap().digest;
        assert!(e.contains(&hex(&digest)), "the refusal names the approval digest: {}", e);
        assert!(e.contains("outflow 300000 zat to tm"), "and each outflow: {}", e);
        assert!(logged.lock().unwrap().iter().any(|l| l.contains(&hex(&digest))));
        // An operator approves exactly that spend.
        Approvals::new(dir.join("approvals")).approve(&digest, 24, NOW + 3).unwrap();
        sign(&mut p, &v, &c, NOW + 4).unwrap();
        assert!(p.ledger().entries().last().unwrap().approved);
        // The per-transaction cap holds on its own.
        let (_, big) = orchard_exit(&v, 600_000);
        let (mut fresh, _, _) = policy(&v, Mode::Enforce, caps(500_000, 10_000_000, ZEC));
        assert!(sign(&mut fresh, &v, &big, NOW).unwrap_err().0.contains("per-transaction cap"));
    }

    #[test]
    fn an_approval_is_used_once() {
        let v = Vault::new();
        let (mut p, _, dir) = policy(&v, Mode::Enforce, caps(100_000, 100_000, ZEC));
        let (_, big) = orchard_exit(&v, 400_000);
        let digest = checked(&v, &big).unwrap().digest;
        let approvals = Approvals::new(dir.join("approvals"));
        approvals.approve(&digest, 1, NOW).unwrap();
        sign(&mut p, &v, &big, NOW + 1).unwrap();
        assert!(!approvals.valid(&digest, NOW + 2).unwrap(), "consumed");
        // The same spend again (a crash retry) is the recorded approval…
        sign(&mut p, &v, &big, NOW + 2).unwrap();
        // …but a different spend over the cap is not.
        let (_, other) = orchard_exit(&v, 400_001);
        assert!(sign(&mut p, &v, &other, NOW + 3).is_err());
    }

    #[test]
    fn an_expired_approval_is_ignored() {
        let v = Vault::new();
        let (mut p, _, dir) = policy(&v, Mode::Enforce, caps(100_000, 100_000, ZEC));
        let (_, big) = orchard_exit(&v, 400_000);
        let digest = checked(&v, &big).unwrap().digest;
        let approvals = Approvals::new(dir.join("approvals"));
        approvals.approve(&digest, 1, NOW).unwrap();
        assert!(sign(&mut p, &v, &big, NOW + 3600).is_err());
        // Nor is one for another digest, one that is unreadable, or one
        // readable by others.
        approvals.approve(&[7u8; 32], 24, NOW).unwrap();
        std::fs::rename(dir.join("approvals").join(hex(&[7u8; 32])), dir.join("approvals").join(hex(&digest))).unwrap();
        assert!(sign(&mut p, &v, &big, NOW + 3601).is_err());
        crate::shares::write_private(&dir.join("approvals").join(hex(&digest)), b"yes").unwrap();
        assert!(sign(&mut p, &v, &big, NOW + 3602).is_err());
        approvals.approve(&digest, 24, NOW + 3603).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("approvals").join(hex(&digest)), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(sign(&mut p, &v, &big, NOW + 3604).is_err());
        // Approvals are bounded in time.
        assert!(approvals.approve(&digest, MAX_APPROVAL_HOURS + 1, NOW).is_err());
        assert!(approvals.approve(&digest, 0, NOW).is_err());
    }

    #[test]
    fn the_daily_fee_cap_holds() {
        let v = Vault::new();
        // Room for two anchors' fees a day.
        let (mut p, _, _) = policy(&v, Mode::Enforce, caps(ZEC, ZEC, 2 * crate::payout::zip317_fee(2, 0)));
        // Different notes each time, as consecutive anchors spend the last
        // one's change.
        for i in 0..2u64 {
            let (_, a) = payout(&v, ValuePool::Ironwood, &[1_000_000 + i], &[{
                let mut pm = Payment::new(Destination::Shielded(v.address()), 10_000);
                pm.memo = anchor_memo();
                pm
            }], SpendKind::Anchor);
            sign(&mut p, &v, &a, NOW + i).unwrap();
        }
        let (_, third) = payout(&v, ValuePool::Ironwood, &[1_000_009], &[{
            let mut pm = Payment::new(Destination::Shielded(v.address()), 10_000);
            pm.memo = anchor_memo();
            pm
        }], SpendKind::Anchor);
        assert!(sign(&mut p, &v, &third, NOW + 5).unwrap_err().0.contains("daily fee cap"));
        assert!(sign(&mut p, &v, &third, NOW + crate::outflow::WINDOW_SECS + 1).is_ok(), "a day later it fits");
    }

    #[test]
    fn retries_of_one_payout_never_eat_the_cap() {
        // The same note rebuilt five times (a coordinator retrying after a
        // custodian dropped out): at most one can confirm, so it counts once.
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, caps(500_000, 500_000, ZEC));
        for i in 0..5 {
            let (_, r) = orchard_exit(&v, 400_000 - i);
            sign(&mut p, &v, &r, NOW + i).unwrap();
        }
        assert_eq!(p.ledger().sums(NOW + 5, None).outflow, 415_000);
    }

    #[test]
    fn round_ones_never_signed_do_not_fill_the_cap() {
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, caps(500_000, 500_000, ZEC));
        for i in 0..20 {
            let (_, r) = orchard_exit(&v, 400_000 + i);
            p.round1(&r, v.id, NOW).unwrap();
        }
        assert!(p.ledger().entries().is_empty(), "round one records nothing");
        let (_, r) = orchard_exit(&v, 400_000);
        sign(&mut p, &v, &r, NOW).unwrap();
    }

    #[test]
    fn round_two_checks_the_caps_again() {
        // Two round ones in flight, each inside the cap alone; the second
        // round two would take the day past it.
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, caps(500_000, 800_000, ZEC));
        let (_, a) = payout(&v, ValuePool::Orchard, &[1_000_000], &[Payment::new(t_dest(1), 400_000)], SpendKind::Exit);
        let (_, b) = payout(&v, ValuePool::Orchard, &[2_000_000], &[Payment::new(t_dest(2), 400_000)], SpendKind::Exit);
        let ra = p.round1(&a, v.id, NOW).unwrap();
        let rb = p.round1(&b, v.id, NOW).unwrap();
        p.round2(&ra, NOW).unwrap();
        assert!(p.round2(&rb, NOW).unwrap_err().0.contains("daily cap"));
        assert_eq!(p.ledger().entries().len(), 1);
    }

    #[test]
    fn a_coordinator_rotating_notes_cannot_reset_the_cap() {
        // Different notes, different payees: every one counts.
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, caps(500_000, 1_000_000, ZEC));
        let mut signed = 0u64;
        for i in 0..5u64 {
            let (_, r) = payout(&v, ValuePool::Orchard, &[1_000_000 + i], &[Payment::new(t_dest(i as u8), 300_000)], SpendKind::Exit);
            if sign(&mut p, &v, &r, NOW + i).is_ok() {
                signed += 1;
            }
        }
        assert_eq!(signed, 3, "300k + fee three times fits a million; a fourth does not");
    }

    #[test]
    fn a_ledger_that_cannot_be_written_releases_nothing() {
        let v = Vault::new();
        let (mut p, _, dir) = policy(&v, Mode::Enforce, Caps::default());
        let (_, r) = orchard_exit(&v, 400_000);
        let a = p.round1(&r, v.id, NOW).unwrap();
        std::fs::remove_file(dir.join("outflow.jsonl")).unwrap();
        std::fs::create_dir(dir.join("outflow.jsonl")).unwrap();
        assert!(p.round2(&a, NOW).unwrap_err().0.contains("could not be recorded"));
    }

    #[test]
    fn a_clock_behind_the_ledger_refuses() {
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let (_, r) = orchard_exit(&v, 400_000);
        sign(&mut p, &v, &r, NOW + 100).unwrap();
        let (_, r2) = orchard_exit(&v, 10_000);
        assert!(sign(&mut p, &v, &r2, NOW).unwrap_err().0.contains("clock"));
    }

    #[test]
    fn observe_mode_signs_and_logs_a_would_refuse() {
        let v = Vault::new();
        let (mut p, logged, _) = policy(&v, Mode::Observe, caps(100_000, 100_000, ZEC));
        let (_, big) = orchard_exit(&v, 400_000);
        sign(&mut p, &v, &big, NOW).unwrap();
        let l = logged.lock().unwrap().join("\n");
        assert!(l.contains("observe mode — would refuse") && l.contains("per-transaction cap"), "{}", l);
        // Recorded, so the observe week shows what the caps would see.
        assert_eq!(p.ledger().entries().len(), 1);
        assert!(!p.ledger().entries()[0].approved);
        // A failing check is signed and logged too.
        drop(l);
        let (_, req) = orchard_exit(&v, 400_000);
        let fee_bump = tamper(&req, |w| w.transparent[0].value -= 1_000);
        sign(&mut p, &v, &fee_bump, NOW + 1).unwrap();
        assert!(logged.lock().unwrap().iter().any(|s| s.contains("would refuse") && s.contains("ZIP-317")));
        // But a request that cannot be rebuilt has nothing to sign at all.
        assert!(p.round1(b"junk", v.id, NOW + 2).is_err());
    }

    #[test]
    fn a_viewing_key_of_another_vault_is_refused_at_start() {
        let v = Vault::new();
        let other = Vault::new();
        let dir = tmpdir("wrongkey");
        let ledger = Ledger::open(&dir.join("outflow.jsonl"), true, NOW).unwrap();
        let r = SpendPolicy::new(Mode::Enforce, other.fvk.clone(), &v.group(), CHAIN, Caps::default(), ledger, Approvals::new(dir.join("a")), Box::new(|_| {}));
        assert!(r.err().unwrap().contains("not this vault's viewing key"));
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: std::collections::BTreeMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k: &str| m.get(k).cloned()
    }

    #[test]
    fn a_mainnet_custodian_without_a_policy_does_not_start() {
        let e = settings(&env_of(&[]), MAINNET_CHAIN).unwrap_err();
        assert!(e.contains("no spend policy") && e.contains(ENV_UNSAFE_BLIND_MAINNET), "{}", e);
        assert!(settings(&env_of(&[(ENV_POLICY, "off")]), MAINNET_CHAIN).is_err());
        // Only the exact, loudly named value overrides it.
        assert!(settings(&env_of(&[(ENV_UNSAFE_BLIND_MAINNET, "yes")]), MAINNET_CHAIN).is_err());
        let s = settings(&env_of(&[(ENV_UNSAFE_BLIND_MAINNET, UNSAFE_BLIND_MAINNET_YES)]), MAINNET_CHAIN).unwrap();
        assert_eq!(s, Settings { policy: None, blind: Blind::Allow, unsafe_blind_mainnet: true });
        // With a policy it starts; enforce refuses blind ops unless told.
        let s = settings(&env_of(&[(ENV_POLICY, "enforce")]), MAINNET_CHAIN).unwrap();
        assert_eq!((s.policy, s.blind), (Some(Mode::Enforce), Blind::Refuse));
        let s = settings(&env_of(&[(ENV_POLICY, "enforce"), (ENV_BLIND, "allow")]), MAINNET_CHAIN).unwrap();
        assert_eq!(s.blind, Blind::Allow);
        let s = settings(&env_of(&[(ENV_POLICY, "observe")]), MAINNET_CHAIN).unwrap();
        assert_eq!((s.policy, s.blind), (Some(Mode::Observe), Blind::Allow));
        // Testnet keeps working as before.
        assert_eq!(settings(&env_of(&[]), CHAIN).unwrap().policy, None);
        // Nonsense is refused, never read as a default.
        assert!(settings(&env_of(&[(ENV_POLICY, "enforcing")]), CHAIN).is_err());
        assert!(settings(&env_of(&[(ENV_BLIND, "no")]), CHAIN).is_err());
        assert!(settings(&env_of(&[(ENV_BLIND, "refuse")]), CHAIN).is_err(), "nothing could be signed");
    }

    #[test]
    fn caps_come_from_the_environment_with_low_defaults() {
        let none = |_: &str| None;
        assert_eq!(Caps::from_lookup(&none).unwrap(), Caps::default());
        assert!(Caps::default().max_day_zat <= 2 * ZEC);
        let set = |k: &str| match k {
            ENV_MAX_TX => Some("5".to_string()),
            ENV_MAX_DAY => Some("20".to_string()),
            ENV_MAX_FEE_DAY => Some("3".to_string()),
            _ => None,
        };
        assert_eq!(Caps::from_lookup(&set).unwrap(), caps(5, 20, 3));
        let bad = |k: &str| (k == ENV_MAX_DAY).then(|| "lots".to_string());
        assert!(Caps::from_lookup(&bad).is_err());
        let upside = |k: &str| match k {
            ENV_MAX_TX => Some("50".to_string()),
            ENV_MAX_DAY => Some("20".to_string()),
            _ => None,
        };
        assert!(Caps::from_lookup(&upside).is_err());
    }
}
