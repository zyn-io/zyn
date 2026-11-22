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
pub const ENV_MAX_ANCHOR_FEE_DAY: &str = "ZYN_CUSTODY_MAX_ANCHOR_FEE_DAY_ZAT";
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
/// 0.05 ZEC: about 500 two-action anchors a day, against Zcash's own ceiling
/// of roughly 190 (one in flight, six confirmations each).
pub const DEFAULT_MAX_ANCHOR_FEE_DAY_ZAT: u64 = 5 * ZEC / 100;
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
    /// The largest total of fees in any rolling 24 hours, anchors aside.
    pub max_fee_day_zat: u64,
    /// The anchors' own allowance: the largest total of anchor fees in any
    /// rolling 24 hours. Anchors (which pay nothing out but their fee) count
    /// here and nowhere else, so neither a run of small deposits nor exits
    /// filling the other caps can stop anchoring (review M4). Sized well
    /// above Zcash's own cadence: one anchor in flight at a time, each
    /// waiting on the last one's change.
    pub max_anchor_fee_day_zat: u64,
}

impl Default for Caps {
    fn default() -> Caps {
        Caps {
            max_tx_zat: DEFAULT_MAX_TX_ZAT,
            max_day_zat: DEFAULT_MAX_DAY_ZAT,
            max_fee_day_zat: DEFAULT_MAX_FEE_DAY_ZAT,
            max_anchor_fee_day_zat: DEFAULT_MAX_ANCHOR_FEE_DAY_ZAT,
        }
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
            max_anchor_fee_day_zat: zat_env(get, ENV_MAX_ANCHOR_FEE_DAY, DEFAULT_MAX_ANCHOR_FEE_DAY_ZAT)?,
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

/// What a refusal says of an exit that pays the vault's own address.
pub const PAYS_THE_VAULT: &str = "pays the vault's own address";

/// Why one exit of a request was refused, in a form a coordinator can act on
/// without reading prose: `[zyn-refusal <code> exit=<index>]`, appended to the
/// sentence. A coordinator treats it as a claim by one custodian — grounds for
/// a time-limited backoff of that exit, never for setting it aside for good
/// (that needs the coordinator's own check).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalCode {
    /// The exit pays one of the vault's own addresses.
    ExitToVault,
    /// The exit is not an unpaid exit the trusted replicas attest.
    ExitNotAttested,
    /// The exit was already signed for in a payment that can still land.
    ExitPaid,
}

impl RefusalCode {
    pub fn as_str(self) -> &'static str {
        match self {
            RefusalCode::ExitToVault => "exit-to-vault",
            RefusalCode::ExitNotAttested => "exit-not-attested",
            RefusalCode::ExitPaid => "exit-paid",
        }
    }

    fn parse(s: &str) -> Option<RefusalCode> {
        [RefusalCode::ExitToVault, RefusalCode::ExitNotAttested, RefusalCode::ExitPaid].into_iter().find(|c| c.as_str() == s)
    }
}

/// The tag for one refused exit.
pub fn refusal_tag(code: RefusalCode, exit: u32) -> String {
    format!("[zyn-refusal {} exit={}]", code.as_str(), exit)
}

/// Every well-formed tag in `text`, strictly: a known code, `exit=` and a
/// decimal index, and the closing bracket. Anything else is prose.
pub fn refusal_tags(text: &str) -> Vec<(RefusalCode, u32)> {
    let mut out = Vec::new();
    for part in text.split("[zyn-refusal ").skip(1) {
        let Some((body, _)) = part.split_once(']') else { continue };
        let mut f = body.split(' ');
        let (Some(code), Some(exit), None) = (f.next(), f.next(), f.next()) else { continue };
        let Some(code) = RefusalCode::parse(code) else { continue };
        let Some(n) = exit.strip_prefix("exit=").filter(|n| !n.is_empty() && n.len() <= 10 && n.bytes().all(|b| b.is_ascii_digit())) else { continue };
        if let Ok(i) = n.parse::<u32>() {
            if !out.contains(&(code, i)) {
                out.push((code, i));
            }
        }
    }
    out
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
    settings_for(get, chain, &ZCASH)
}

/// The environment names one kind of share is configured by.
pub struct Names {
    pub what: &'static str,
    pub policy: &'static str,
    pub blind: &'static str,
    pub unsafe_mainnet: &'static str,
    /// What the policy needs, for the mainnet refusal's sentence.
    pub needs: &'static str,
}

pub const ZCASH: Names = Names {
    what: "Zcash vault",
    policy: ENV_POLICY,
    blind: ENV_BLIND,
    unsafe_mainnet: ENV_UNSAFE_BLIND_MAINNET,
    needs: "ZYN_CUSTODY_VAULT_FVK, ZYN_CUSTODY_REPLICA_KEYS, ZYN_CUSTODY_MAX_TX_ZAT, ZYN_CUSTODY_MAX_DAY_ZAT and ZYN_CUSTODY_MAX_FEE_DAY_ZAT",
};

pub const ENV_TREASURY_POLICY: &str = "ZYN_TREASURY_POLICY";
pub const ENV_TREASURY_BLIND: &str = "ZYN_TREASURY_BLIND";
pub const ENV_UNSAFE_BLIND_TREASURY_MAINNET: &str = "ZYN_CUSTODY_UNSAFE_BLIND_TREASURY_MAINNET";
pub const TREASURY: Names = Names {
    what: "treasury",
    policy: ENV_TREASURY_POLICY,
    blind: ENV_TREASURY_BLIND,
    unsafe_mainnet: ENV_UNSAFE_BLIND_TREASURY_MAINNET,
    needs: "ZYN_TREASURY_COLLECTIONS and ZYN_TREASURY_MAX_ITEMS_DAY",
};

/// SOL and BTC custodians on mainnet: no policy reads their transactions,
/// and no mainnet funds sit behind them (the mainnet SOL vault is the
/// owners' Squads multisig, BTC is signet only), so a share of either does
/// not start on mainnet unless this says so, exactly.
pub const ENV_UNSAFE_BLIND_SOL_BTC_MAINNET: &str = "ZYN_CUSTODY_UNSAFE_BLIND_SOL_BTC_MAINNET";

/// Whether a SOL or BTC share may run on `chain`.
pub fn sol_btc_allowed(get: &dyn Fn(&str) -> Option<String>, chain: u32) -> Result<bool, String> {
    let v = get(ENV_UNSAFE_BLIND_SOL_BTC_MAINNET).filter(|v| !v.trim().is_empty());
    match v.as_deref().map(str::trim) {
        Some(UNSAFE_BLIND_MAINNET_YES) => Ok(true),
        Some(_) => Err(format!("{} is set but not to {:?}; unset it, or set it exactly", ENV_UNSAFE_BLIND_SOL_BTC_MAINNET, UNSAFE_BLIND_MAINNET_YES)),
        None if chain == MAINNET_CHAIN => Err(format!(
            "this is a mainnet custodian (chain {}) holding a Solana or Bitcoin share: no policy reads those transactions, so it \
             would sign whatever the coordinator sends, and no mainnet funds are meant to be behind them. Remove the share, \
             or set {}={}",
            MAINNET_CHAIN, ENV_UNSAFE_BLIND_SOL_BTC_MAINNET, UNSAFE_BLIND_MAINNET_YES
        )),
        None => Ok(false),
    }
}

/// [`settings`] for one kind of share.
pub fn settings_for(get: &dyn Fn(&str) -> Option<String>, chain: u32, n: &Names) -> Result<Settings, String> {
    let val = |k: &str| get(k).map(|v| v.trim().to_ascii_lowercase()).filter(|v| !v.is_empty());
    let policy = match val(n.policy).as_deref() {
        None | Some("off") => None,
        Some("observe") => Some(Mode::Observe),
        Some("enforce") => Some(Mode::Enforce),
        Some(other) => return Err(format!("{} must be off, observe or enforce, not {:?}", n.policy, other)),
    };
    let blind = match val(n.blind).as_deref() {
        None => {
            if policy == Some(Mode::Enforce) {
                Blind::Refuse
            } else {
                Blind::Allow
            }
        }
        Some("allow") => Blind::Allow,
        Some("refuse") => Blind::Refuse,
        Some(other) => return Err(format!("{} must be allow or refuse, not {:?}", n.blind, other)),
    };
    if policy.is_none() && blind == Blind::Refuse {
        return Err(format!(
            "{}=refuse with no {}: this custodian could sign nothing; set {}=observe or enforce",
            n.blind, n.policy, n.policy
        ));
    }
    let unsafe_raw = get(n.unsafe_mainnet).filter(|v| !v.trim().is_empty());
    let unsafe_blind_mainnet = match unsafe_raw.as_deref().map(str::trim) {
        None => false,
        Some(UNSAFE_BLIND_MAINNET_YES) => true,
        Some(_) => {
            return Err(format!(
                "{} is set but not to {:?}; unset it, or set it exactly",
                n.unsafe_mainnet, UNSAFE_BLIND_MAINNET_YES
            ))
        }
    };
    if chain == MAINNET_CHAIN && policy.is_none() && !unsafe_blind_mainnet {
        return Err(format!(
            "this is a mainnet custodian (chain {}) with no spend policy for its {} share: it would sign any request the coordinator sends. \
             Set {}=observe or enforce with {} — or, to run without one anyway, {}={}",
            MAINNET_CHAIN, n.what, n.policy, n.needs, n.unsafe_mainnet, UNSAFE_BLIND_MAINNET_YES
        ));
    }
    // Observe mode signs what it would refuse, and blind ops sign a bare
    // sighash: on mainnet either is the same as no policy, so it needs the
    // same named override (review L1).
    if chain == MAINNET_CHAIN && policy == Some(Mode::Observe) && !unsafe_blind_mainnet {
        return Err(format!(
            "this is a mainnet custodian (chain {}) with {}=observe: observe mode signs what it would refuse, which is no policy at all. \
             Set {}=enforce — or, for the observe week, {}={}",
            MAINNET_CHAIN, n.policy, n.policy, n.unsafe_mainnet, UNSAFE_BLIND_MAINNET_YES
        ));
    }
    if chain == MAINNET_CHAIN && policy == Some(Mode::Enforce) && blind == Blind::Allow && !unsafe_blind_mainnet {
        return Err(format!(
            "this is a mainnet custodian (chain {}) with {}=enforce and {}=allow: the blind ops sign a bare sighash, around the policy. \
             Set {}=refuse — or, while the coordinator still sends blind requests, {}={}",
            MAINNET_CHAIN, n.policy, n.blind, n.blind, n.unsafe_mainnet, UNSAFE_BLIND_MAINNET_YES
        ));
    }
    Ok(Settings { policy, blind, unsafe_blind_mainnet: unsafe_blind_mainnet && chain == MAINNET_CHAIN })
}

/// Who signs a transaction that pays exits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitSigners {
    /// Every share of the vault (the default). Each custodian then holds every
    /// payment of every exit in its own ledger, so an exit is paid once
    /// across custodians, with one custodian taken. While any custodian is
    /// down, exits wait; anchors alone still need only the threshold.
    All,
    /// The threshold, as anchors. An exit can then be paid once per honest
    /// custodian (each remembers only what it signed), inside the caps.
    Threshold,
}

pub const ENV_EXIT_SIGNERS: &str = "ZYN_CUSTODY_EXIT_SIGNERS";

/// `ZYN_CUSTODY_EXIT_SIGNERS`: `all` (default) or `threshold`. Read the same
/// way by the custodians and the coordinator.
pub fn exit_signers(get: &dyn Fn(&str) -> Option<String>) -> Result<ExitSigners, String> {
    match get(ENV_EXIT_SIGNERS).map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("all") => Ok(ExitSigners::All),
        Some("threshold") => Ok(ExitSigners::Threshold),
        Some(o) => Err(format!("{} must be all or threshold, not {:?}", ENV_EXIT_SIGNERS, o)),
    }
}

pub fn exit_signers_from_env() -> Result<ExitSigners, String> {
    exit_signers(&|k| std::env::var(k).ok())
}

/// The coordinator's switch: `ZYN_CUSTODY_SPEND_OPS=on` sends spend requests
/// (ops 9/10, and 11 for the treasury) with their evidence; unset or `off`,
/// the blind ops as before.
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
    /// The transaction these signatures complete.
    pub txid: [u8; 32],
    pub alphas: Vec<Randomizer<PallasBlake2b512>>,
    /// The actions whose spends are the vault's.
    pub vault_spends: Vec<usize>,
}

/// Steps 2–3: rebuild the transaction and find the actions this vault signs.
/// What observe mode needs to sign at all.
pub fn signable(req: &SpendRequest, fvk: &FullViewingKey) -> Result<Signable, Refusal> {
    let (sighash, txid) = req.sighash_and_txid().map_err(|e| Refusal(format!("the transaction cannot be rebuilt: {}", e)))?;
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
    Ok(Signable { sighash, txid, alphas, vault_spends })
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
    pub txid: [u8; 32],
    /// The anchor memo the vault pays itself, if the transaction carries one.
    pub anchor_memo: Option<[u8; 512]>,
    /// The `(chain, exits)` its change names (`memo::exits_of`), if any.
    pub exit_memo: Option<(u32, Vec<u32>)>,
    /// The ledger exits it pays, once matched ([`SpendPolicy::round1`]).
    pub exits: Vec<u32>,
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

    // 7. Kind. Any transaction may carry at most one anchor; an anchor
    // carries exactly one and pays nothing out but its fee.
    let vault_memos = vault_memos(req, fvk)?;
    let memos: Vec<[u8; 512]> = vault_memos.iter().filter(|m| crate::memo::is_anchor(&m[..])).copied().collect();
    let exit_memos: Vec<(u32, Vec<u32>)> = vault_memos.iter().filter_map(|m| crate::memo::exits_of(&m[..])).collect();
    if exit_memos.len() > 1 {
        return refuse(format!("a transaction names its exits in one memo, and this one carries {}", exit_memos.len()));
    }
    if memos.len() > 1 {
        return refuse(format!("a transaction carries at most one anchor memo, and this one carries {}", memos.len()));
    }
    if req.kind == SpendKind::Anchor {
        if !outflows.is_empty() {
            return refuse(format!("an anchor pays nothing out but its fee, and this one pays {} output(s)", outflows.len()));
        }
        if memos.len() != 1 {
            return refuse(format!("an anchor carries exactly one anchor memo to the vault, and this one carries {}", memos.len()));
        }
        if !exit_memos.is_empty() {
            return refuse("an anchor pays no exit, and this one names exits in a memo");
        }
    }

    nullifiers.sort();
    let digest = approval_digest(cx.chain, &cx.vault, req.network, req.kind, fee, &nullifiers, &outflows);
    Ok(Checked {
        kind: req.kind,
        nullifiers,
        outflows,
        fee,
        outflow: total,
        expiry,
        digest,
        txid: s.txid,
        anchor_memo: memos.into_iter().next(),
        exit_memo: exit_memos.into_iter().next(),
        exits: Vec::new(),
    })
}

/// The memos of outputs that decrypt with the vault's own keys.
fn vault_memos(req: &SpendRequest, fvk: &FullViewingKey) -> Result<Vec<[u8; 512]>, Refusal> {
    let effects = match req.bundle.extract_effects::<ZatBalance>() {
        Ok(Some(b)) => b,
        _ => return refuse("the bundle's outputs cannot be read for the anchor memo"),
    };
    let ivks = [Scope::External, Scope::Internal].map(|s| PreparedIncomingViewingKey::new(&fvk.to_ivk(s)));
    let mut out = Vec::new();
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
        if let Some(m) = memo {
            out.push(m);
        }
    }
    Ok(out)
}

// ---- the fence and the Zcash view ----

/// Checks the anchor a transaction carries (CU-1 round 2, the fence): that
/// its id is the memo's, that it extends the anchors this custodian already
/// trusts, and that the sequencer term in force signed it. Implemented where
/// anchors and terms are known (`zynzapd::custody_fence`).
/// The transaction an anchor rides in, as the fence remembers it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnchorTx {
    pub txid: [u8; 32],
    pub expiry: u32,
    /// The vault notes it spends.
    pub nullifiers: Vec<[u8; 32]>,
}

pub trait AnchorFence: Send {
    /// `memo` is the anchor memo decrypted from the vault's own output;
    /// `bases` the anchors `(epoch, root, id)` the trusted replicas verified;
    /// `tx` the transaction it rides in. `Ok` is a token for
    /// [`Self::commit`], applied when the share is released.
    fn check(
        &mut self,
        memo: &[u8; 512],
        evidence: Option<&crate::exit_evidence::AnchorEvidence>,
        bases: &[(u64, [u8; 32], [u8; 32])],
        tx: &AnchorTx,
        now: u64,
    ) -> Result<Vec<u8>, String>;
    fn commit(&mut self, token: &[u8]) -> Result<(), String>;
}

/// The fence when none is configured: every anchor is refused.
pub struct NoFence;

impl AnchorFence for NoFence {
    fn check(&mut self, _: &[u8; 512], _: Option<&crate::exit_evidence::AnchorEvidence>, _: &[(u64, [u8; 32], [u8; 32])], _: &AnchorTx, _: u64) -> Result<Vec<u8>, String> {
        Err("no anchor fence is configured on this custodian".into())
    }
    fn commit(&mut self, _: &[u8]) -> Result<(), String> {
        Err("no anchor fence".into())
    }
}

/// A Zcash view the custodian trusts, for marking spends whose transaction
/// can no longer land ([`Ledger::lapse`]).
pub trait ZcashView: Send {
    fn tip(&self) -> Result<u32, String>;
    /// `None` unknown, `Some(None)` in the mempool, `Some(Some(h))` mined.
    fn where_is(&self, txid: &[u8; 32]) -> Result<Option<Option<u64>>, String>;
}

/// A Zebra node as the view. Its network is checked before it is used.
pub struct ZebraView(pub crate::zebra::Zebra);

impl ZcashView for ZebraView {
    fn tip(&self) -> Result<u32, String> {
        self.0.verify_network().map_err(|e| e.to_string())?;
        let info = self.0.chain_info().map_err(|e| e.to_string())?;
        if info.estimated > info.blocks + 10 {
            return Err(format!("the Zcash view is syncing ({} of {})", info.blocks, info.estimated));
        }
        u32::try_from(info.blocks).map_err(|_| "height out of range".to_string())
    }
    fn where_is(&self, txid: &[u8; 32]) -> Result<Option<Option<u64>>, String> {
        let shown: String = txid.iter().rev().map(|b| format!("{:02x}", b)).collect();
        self.0.transaction_height(&shown).map_err(|e| e.to_string())
    }
}

/// Blocks past a spend's expiry before its absence is final.
pub const LAPSE_DEPTH: u32 = 30;
/// How often the ledger is reconciled against the view.
pub const LAPSE_EVERY_SECS: u64 = 60;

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
    /// What the fence commits when the share is released.
    pub fence: Option<Vec<u8>>,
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
    trust: crate::exit_evidence::Trust,
    fence: Box<dyn AnchorFence>,
    view: Option<Box<dyn ZcashView>>,
    last_lapse: u64,
    exit_signers: ExitSigners,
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
        Ok(SpendPolicy {
            mode,
            fvk,
            network: network_for_chain(chain),
            chain,
            caps,
            ledger,
            approvals,
            log,
            // Until configured: no replica is trusted, so no exit is paid,
            // and no fence, so no anchor is signed.
            trust: crate::exit_evidence::Trust { keys: Vec::new(), quorum: 1, max_age: 0, require_zcash: true, local: Vec::new() },
            fence: Box::new(NoFence),
            view: None,
            last_lapse: 0,
            exit_signers: ExitSigners::All,
        })
    }

    /// Who must sign an exit payment for this custodian to release its share.
    pub fn with_exit_signers(mut self, s: ExitSigners) -> SpendPolicy {
        self.exit_signers = s;
        self
    }

    pub fn exit_signers(&self) -> ExitSigners {
        self.exit_signers
    }

    pub fn caps(&self) -> Caps {
        self.caps
    }

    /// The replicas whose attestations decide which exits are owed.
    pub fn with_trust(mut self, trust: crate::exit_evidence::Trust) -> SpendPolicy {
        self.trust = trust;
        self
    }

    /// The anchor fence.
    pub fn with_fence(mut self, fence: Box<dyn AnchorFence>) -> SpendPolicy {
        self.fence = fence;
        self
    }

    /// A Zcash view for reconciling lapsed spends.
    pub fn with_view(mut self, view: Box<dyn ZcashView>) -> SpendPolicy {
        self.view = Some(view);
        self
    }

    pub fn trust(&self) -> &crate::exit_evidence::Trust {
        &self.trust
    }

    /// Mark spends whose transaction can no longer land, at most every
    /// [`LAPSE_EVERY_SECS`]. A view that cannot answer marks nothing.
    pub fn reconcile(&mut self, now: u64) {
        let Some(view) = &self.view else { return };
        if now.saturating_sub(self.last_lapse) < LAPSE_EVERY_SECS {
            return;
        }
        self.last_lapse = now;
        let r = view.tip().and_then(|tip| self.ledger.lapse(tip, LAPSE_DEPTH, |t| view.where_is(t)));
        match r {
            Ok(0) => {}
            Ok(n) => (self.log)(&format!("zyn-custodian: {} signed spend(s) lapsed: past expiry and not on Zcash; they stop counting", n)),
            Err(e) => (self.log)(&format!("zyn-custodian: could not reconcile the outflow ledger with Zcash: {}; every line keeps counting", e)),
        }
    }

    /// Exit `index` may be signed for again only by a spend that conflicts
    /// with every earlier one still able to land (they share a note), so at
    /// most one of them pays it.
    fn paid_twice(&self, c: &Checked) -> Option<String> {
        for i in &c.exits {
            for e in self.ledger.paying(*i) {
                if !e.nullifiers.iter().any(|n| c.nullifiers.contains(n)) {
                    return Some(format!(
                        "exit {} was already signed for in a payment that can still land (txid {}), and this one spends other notes — an exit is paid once {}",
                        i,
                        e.txid.map(|t| hex(&t)).unwrap_or_else(|| "unknown".into()),
                        refusal_tag(RefusalCode::ExitPaid, *i)
                    ));
                }
            }
        }
        None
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
        let mut s = format!("zyn-custodian: refused {} spend: {}", c.kind.a(), why);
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
            exits: c.exits.clone(),
            txid: Some(c.txid),
        }
    }

    /// Step 8: would this request, added to the ledger, stay inside every
    /// cap? Nothing is recorded.
    pub fn coverage(&self, c: &Checked, now: u64) -> Result<Coverage, Refusal> {
        self.ledger.check_clock(now).map_err(Refusal)?;
        if self.ledger.approved_in_window(&c.digest, now) {
            return Ok(Coverage::RecordedApproval);
        }
        let anchor = c.kind == SpendKind::Anchor;
        let sums = self.ledger.sums_of(now, Some(&self.entry(c, now, false)), |e| (e.kind == "anchor") == anchor);
        let over = if c.outflow > self.caps.max_tx_zat {
            Some(format!("its outflow {} zat is over the per-transaction cap of {}", c.outflow, self.caps.max_tx_zat))
        } else if anchor {
            // An anchor pays nothing out but its fee: its own allowance only.
            (sums.fee > self.caps.max_anchor_fee_day_zat).then(|| {
                format!(
                    "it would bring the last 24 hours' anchor fees to {} zat, over the anchors' allowance of {} ({})",
                    sums.fee, self.caps.max_anchor_fee_day_zat, ENV_MAX_ANCHOR_FEE_DAY
                )
            })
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
        self.reconcile(now);
        let verdict = self.judge(&req, &s, vault, now);
        match (verdict, self.mode) {
            (Ok((c, fence)), _) => Ok(Admitted { sighash: s.sighash, alphas: s.alphas, checked: Some(c), fence }),
            (Err(r), Mode::Enforce) => {
                self.say(&r.0);
                Err(r)
            }
            (Err(r), Mode::Observe) => {
                self.say(&format!("zyn-custodian: observe mode — would refuse, signing anyway: {}", r));
                // Signed anyway; recorded if its outflow could be read.
                let cx = Context { fvk: &self.fvk, network: self.network, chain: self.chain, vault };
                let checked = check(&req, &s, &cx).ok();
                Ok(Admitted { sighash: s.sighash, alphas: s.alphas, checked, fence: None })
            }
        }
    }

    /// Every check of round one, in order: the transaction (steps 3–7), its
    /// outflows against the attested exits, no exit paid twice, the anchor
    /// against the fence, then the caps.
    fn judge(&mut self, req: &SpendRequest, s: &Signable, vault: [u8; 32], now: u64) -> Result<(Checked, Option<Vec<u8>>), Refusal> {
        let kind = req.kind.a();
        let r = |why: String| Refusal(format!("zyn-custodian: refused {} spend: {}", kind, why));
        let cx = Context { fvk: &self.fvk, network: self.network, chain: self.chain, vault };
        let mut c = check(req, s, &cx).map_err(|e| r(e.0))?;
        // An exit to one of the vault's own addresses can never be paid: its
        // payment is change. Said by name, so the coordinator parks it
        // instead of offering it with every anchor (review H1).
        for cl in &req.evidence.claims {
            if let To::Shielded(raw) = &cl.to {
                let own = Option::<orchard::Address>::from(orchard::Address::from_raw_address_bytes(raw))
                    .is_some_and(|a| self.fvk.scope_for_address(&a).is_some());
                if own {
                    return Err(r(format!(
                        "exit {} {}: its payment would be change, so it can never be paid {}",
                        cl.index,
                        PAYS_THE_VAULT,
                        refusal_tag(RefusalCode::ExitToVault, cl.index)
                    )));
                }
            }
        }
        let attested = self.trust.admit(self.chain, &req.evidence.attestations, now);
        c.exits = crate::exit_evidence::match_exits(self.chain, &attested, &c.outflows, &req.evidence.claims, &req.evidence.proofs, c.fee).map_err(|e| r(e.0))?;
        match (&c.exit_memo, c.exits.is_empty()) {
            (None, true) => {}
            (Some((chain, named)), false) if *chain == self.chain && *named == c.exits => {}
            (None, false) => {
                return Err(r(format!(
                    "the payment does not name its exits on Zcash: the vault's change must carry a ZYX memo naming exits {:?}",
                    c.exits
                )))
            }
            (Some((chain, named)), _) => {
                return Err(r(format!(
                    "the payment's ZYX memo names exits {:?} of chain {}, and it pays exits {:?} of chain {}",
                    named, chain, c.exits, self.chain
                )))
            }
        }
        if let Some(why) = self.paid_twice(&c) {
            return Err(r(why));
        }
        let fence = match &c.anchor_memo {
            None => None,
            Some(memo) => Some(
                self.fence
                    .check(
                        memo,
                        req.evidence.anchor.as_ref(),
                        &attested.anchors(),
                        &AnchorTx { txid: c.txid, expiry: c.expiry, nullifiers: c.nullifiers.clone() },
                        now,
                    )
                    .map_err(|e| r(format!("the anchor is refused: {}", e)))?,
            ),
        };
        self.coverage(&c, now)?;
        Ok((c, fence))
    }

    /// Round two, before any share is released: the caps again against the
    /// ledger as it is now, then the record (fsync), then the approval
    /// consumed. `Ok` means release.
    pub fn round2(&mut self, a: &Admitted, now: u64) -> Result<(), Refusal> {
        self.round2_signed(a, now, true)
    }

    /// [`Self::round2`], told whether the round-two packages name every share
    /// of the vault (`all_sign`). An exit payment signed by fewer is refused
    /// under [`ExitSigners::All`], before anything is recorded.
    pub fn round2_signed(&mut self, a: &Admitted, now: u64, all_sign: bool) -> Result<(), Refusal> {
        if let Some(c) = &a.checked {
            if !c.exits.is_empty() && self.exit_signers == ExitSigners::All && !all_sign {
                let r = Refusal(format!(
                    "zyn-custodian: refused an exit spend: an exit payment is signed by every custodian of the vault ({}=all), \
                     and this round two leaves one out — no exit is paid by a pair alone, so that it is paid once",
                    ENV_EXIT_SIGNERS
                ));
                if self.mode == Mode::Enforce {
                    self.say(&r.0);
                    return Err(r);
                }
                self.say(&format!("zyn-custodian: observe mode — would refuse at round two, signing anyway: {}", r));
            }
        }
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
        if let Some(why) = self.paid_twice(c) {
            let r = Refusal(format!("zyn-custodian: refused {} spend: {}", c.kind.a(), why));
            if self.mode == Mode::Enforce {
                self.say(&r.0);
                return Err(r);
            }
            self.say(&format!("zyn-custodian: observe mode — would refuse at round two, signing anyway: {}", r));
        }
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
                    "zyn-custodian: approval {} used for {} spend of {} zat",
                    hex(&c.digest),
                    c.kind.a(),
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
        if let Some(token) = &a.fence {
            if let Err(e) = self.fence.commit(token) {
                let r = Refusal(format!("zyn-custodian: refused: the anchor could not be recorded as co-signed: {}", e));
                self.say(&r.0);
                if self.mode == Mode::Enforce {
                    return Err(r);
                }
            }
        }
        self.say(&format!(
            "zyn-custodian: signed {} spend: outflow {} zat (fee {}), {} payment(s){}",
            c.kind.a(),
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

    /// The replica key every fixture custodian trusts.
    pub fn replica() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[77u8; 32])
    }

    /// Fresh exit indices, so separate payouts pay separate exits.
    static NEXT_EXIT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1000);

    /// One exit to pay: its ledger index, destination and gross amount.
    #[derive(Clone)]
    pub struct Exit {
        pub index: u32,
        pub to: Destination,
        pub gross: u64,
        pub salt: [u8; 32],
    }

    pub fn exit(to: Destination, gross: u64) -> Exit {
        Exit { index: NEXT_EXIT.fetch_add(1, std::sync::atomic::Ordering::SeqCst), to, gross, salt: rand::random() }
    }

    pub fn to_of(d: &Destination) -> To {
        match d {
            Destination::Transparent(a) => To::Transparent(crate::spend_request::script_bytes(a)),
            Destination::Shielded(a) => To::Shielded(a.to_raw_address_bytes()),
        }
    }

    pub fn claim_of(e: &Exit) -> crate::exit_evidence::Claim {
        crate::exit_evidence::Claim { index: e.index, amount: e.gross, salt: e.salt, to: to_of(&e.to) }
    }

    /// Every leaves list a fixture signed, by root: what a coordinator
    /// fetches from the mirrors beside each attestation.
    static LEAVES: std::sync::Mutex<Vec<crate::exit_evidence::Leaves>> = std::sync::Mutex::new(Vec::new());

    /// Sign an attestation over `leaves` and remember them for proofs.
    pub fn signed(chain: u32, epoch: u64, at: u64, leaves: Vec<[u8; 32]>, key: &ed25519_dalek::SigningKey) -> Vec<u8> {
        LEAVES.lock().unwrap().push(crate::exit_evidence::Leaves::new(leaves.clone()));
        crate::exit_evidence::Attestation::sign(chain, epoch, [epoch as u8; 32], [2; 32], true, at, leaves, key).encode()
    }

    pub fn leaf_of(e: &Exit) -> [u8; 32] {
        crate::exit_evidence::leaf(CHAIN, e.index, e.gross, &crate::exit_evidence::commitment(&to_of(&e.to), &e.salt).unwrap())
    }

    /// An attestation by the fixture replica listing `exits` as unpaid.
    pub fn attest(exits: &[Exit], signed_at: u64) -> Vec<u8> {
        signed(CHAIN, 9, signed_at, exits.iter().map(leaf_of).collect(), &replica())
    }

    /// The proofs a coordinator would send for `claims` under `atts`.
    pub fn proofs(atts: &[Vec<u8>], claims: &[crate::exit_evidence::Claim]) -> Vec<crate::exit_evidence::Proof> {
        let known = LEAVES.lock().unwrap().clone();
        let mut out = Vec::new();
        for raw in atts {
            let Ok(a) = crate::exit_evidence::Attestation::decode(raw) else { continue };
            for l in known.iter().filter(|l| a.commits_to(l)) {
                for (i, c) in claims.iter().enumerate() {
                    let Some(d) = crate::exit_evidence::commitment(&c.to, &c.salt) else { continue };
                    if let Some(p) = l.prove(&crate::exit_evidence::leaf(CHAIN, c.index, c.amount, &d), i as u16) {
                        if !out.contains(&p) {
                            out.push(p);
                        }
                    }
                }
            }
        }
        out
    }

    /// Pay `exits` (and `own`, payments to the vault itself) from `notes`,
    /// the fee out of the exits as the node takes it, with `atts` as the
    /// evidence (`None`: an attestation listing exactly these exits).
    pub fn pay(v: &Vault, pool: ValuePool, notes: &[u64], exits: &[Exit], own: &[Payment], kind: SpendKind, atts: Option<Vec<Vec<u8>>>) -> (Payout, Vec<u8>) {
        let env = env();
        let version = env.bundle_version_for(pool).unwrap();
        let store = v.store(notes, version.note_version());
        // An exit payment names its exits on the vault's change.
        let mut named: Vec<u32> = exits.iter().map(|e| e.index).collect();
        named.sort();
        named.dedup();
        let memo = crate::memo::encode_exits(CHAIN, &named);
        let build = |amounts: &[u64]| {
            let mut ps: Vec<Payment> = exits.iter().zip(amounts).map(|(e, a)| Payment::new(e.to, *a)).collect();
            ps.extend_from_slice(own);
            payout::build_with_change_memo(&store, &v.fvk, Some(v.fvk.to_ovk(Scope::External)), &ps, v.address(), version, memo, rand::rngs::OsRng)
                .expect("the vault can pay this")
        };
        let gross: Vec<u64> = exits.iter().map(|e| e.gross).collect();
        let p = if exits.is_empty() {
            build(&[])
        } else {
            let probe = build(&gross);
            let net = crate::exit_evidence::net_of_fee(&gross, probe.fee).expect("each exit covers its share");
            build(&net)
        };
        let attestations = atts.unwrap_or_else(|| vec![attest(exits, NOW)]);
        let claims: Vec<_> = exits.iter().map(claim_of).collect();
        let evidence = crate::exit_evidence::Evidence {
            proofs: proofs(&attestations, &claims),
            attestations,
            claims,
            anchor: own.iter().any(|p| p.memo != [0u8; 512]).then(crate::exit_evidence::AnchorEvidence::default),
        };
        let req = p.to_spend_request(&env, kind, Network::TestNetwork, &evidence).unwrap();
        (p, req)
    }

    /// A payout from `pool`, and its spend request: payments to the vault are
    /// its own, every other payment is a fresh exit of that gross amount.
    pub fn payout(v: &Vault, pool: ValuePool, notes: &[u64], pay: &[Payment], kind: SpendKind) -> (Payout, Vec<u8>) {
        let mine = v.address();
        let (own, theirs): (Vec<Payment>, Vec<Payment>) =
            pay.iter().partition(|p| matches!(p.to, Destination::Shielded(a) if a == mine));
        let exits: Vec<Exit> = theirs.iter().map(|p| exit(p.to, p.zatoshi)).collect();
        self::pay(v, pool, notes, &exits, &own, kind, None)
    }

    /// A fence that accepts every anchor and counts what it commits.
    pub struct OpenFence(pub std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl AnchorFence for OpenFence {
        fn check(&mut self, _: &[u8; 512], e: Option<&crate::exit_evidence::AnchorEvidence>, _: &[(u64, [u8; 32], [u8; 32])], _: &AnchorTx, _: u64) -> Result<Vec<u8>, String> {
            e.map(|_| vec![1]).ok_or_else(|| "no anchor evidence".to_string())
        }
        fn commit(&mut self, _: &[u8]) -> Result<(), String> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    pub fn fixture_trust() -> crate::exit_evidence::Trust {
        crate::exit_evidence::Trust {
            keys: vec![replica().verifying_key().to_bytes()],
            quorum: 1,
            // Long, so tests that move the clock by days keep their evidence.
            max_age: 365 * 86_400,
            require_zcash: true,
            local: Vec::new(),
        }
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
        .unwrap()
        .with_trust(fixture_trust())
        .with_fence(Box::new(OpenFence(Default::default())));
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

    /// The coordinator finalizes before it asks (the proof needs it), and
    /// finalizing takes the padding keys out of the bundle. The request must
    /// be the same either way, and admitted: on testnet every custodian read
    /// the padding of every anchor as a stranger's spend (22 Nov 2026).
    #[test]
    fn a_request_made_after_finalizing_still_carries_its_padding() {
        let v = Vault::new();
        for (mut p, req) in [orchard_exit(&v, 400_000), ironwood_exit(&v, 400_000), anchor(&v)] {
            let r = crate::spend_request::decode(&req).unwrap();
            p.finalize_io(p.sighash(&r.env).unwrap(), rand::rngs::OsRng).unwrap();
            assert!(p.bundle().actions().iter().all(|a| a.spend().dummy_sk().is_none()), "finalizing took the keys out");
            let after = p.to_spend_request(&r.env, r.kind, r.network, &r.evidence).unwrap();
            assert_eq!(after, req, "the request after finalizing is the request before it");
            checked(&v, &after).expect("and the custodian admits it");
        }
    }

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
        // The fee comes out of the exit, as the node takes it.
        let (p, req) = orchard_exit(&v, 400_000);
        let c = checked(&v, &req).unwrap();
        assert_eq!(c.outflows.len(), 1, "the exit, not the change");
        assert_eq!(c.outflows[0].value, 400_000 - p.fee);
        assert_eq!(c.outflow, 400_000);
        let (p, req) = ironwood_exit(&v, 250_000);
        let c = checked(&v, &req).unwrap();
        assert_eq!(c.outflows, vec![Outflow { to: To::Shielded(stranger().to_raw_address_bytes()), value: 250_000 - p.fee }]);
        assert_eq!(c.outflow, 250_000);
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
        let req = p.to_spend_request(&env, SpendKind::Exit, Network::TestNetwork, &Default::default()).unwrap();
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
        let req = crate::spend_request::encode(&bundle, None, ValuePool::Ironwood, &env, SpendKind::Exit, Network::TestNetwork, &Default::default()).unwrap();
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
        // All but one zatoshi: an exit payment always keeps change for its
        // ZYX memo.
        let (_, req) = payout(&v, ValuePool::Ironwood, &[1_000_000], &[Payment::new(Destination::Shielded(stranger()), 989_999)], SpendKind::Exit);
        let c = checked(&v, &req).unwrap();
        assert_eq!(c.outflow, 989_999, "everything that left: the payment and the fee it paid");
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
        Caps { max_tx_zat: tx, max_day_zat: day, max_fee_day_zat: fee, max_anchor_fee_day_zat: DEFAULT_MAX_ANCHOR_FEE_DAY_ZAT }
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
        assert!(e.contains("outflow 285000 zat to tm"), "and each outflow: {}", e);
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
        // Room for two exits' fees a day.
        let fee = crate::payout::zip317_fee(2, 1);
        let (mut p, _, _) = policy(&v, Mode::Enforce, caps(ZEC, ZEC, 2 * fee));
        for i in 0..2u64 {
            let (_, x) = payout(&v, ValuePool::Ironwood, &[1_000_000 + i], &[Payment::new(t_dest(3), 100_000)], SpendKind::Exit);
            sign(&mut p, &v, &x, NOW + i).unwrap();
        }
        let (_, third) = payout(&v, ValuePool::Ironwood, &[1_000_009], &[Payment::new(t_dest(3), 100_000)], SpendKind::Exit);
        assert!(sign(&mut p, &v, &third, NOW + 5).unwrap_err().0.contains("daily fee cap"));
        assert!(sign(&mut p, &v, &third, NOW + crate::outflow::WINDOW_SECS + 1).is_ok(), "a day later it fits");
    }

    /// Review M4: anchors count against their own allowance and nothing else,
    /// so exits filling the fee and outflow caps never stop anchoring, and a
    /// run of anchors never stops exits.
    #[test]
    fn anchors_have_their_own_allowance() {
        let v = Vault::new();
        let fee = crate::payout::zip317_fee(2, 1);
        let mut c = caps(ZEC, ZEC, fee);
        c.max_anchor_fee_day_zat = 2 * crate::payout::zip317_fee(2, 0);
        let (mut p, _, _) = policy(&v, Mode::Enforce, c);
        // The exit fee cap is full…
        let (_, x) = payout(&v, ValuePool::Ironwood, &[1_000_000], &[Payment::new(t_dest(3), 100_000)], SpendKind::Exit);
        sign(&mut p, &v, &x, NOW).unwrap();
        let (_, y) = payout(&v, ValuePool::Ironwood, &[1_000_003], &[Payment::new(t_dest(3), 100_000)], SpendKind::Exit);
        assert!(sign(&mut p, &v, &y, NOW + 1).unwrap_err().0.contains("daily fee cap"));
        // …and anchors still go out, within their own allowance.
        let anchor_from = |n: u64| {
            payout(&v, ValuePool::Ironwood, &[n], &[{
                let mut pm = Payment::new(Destination::Shielded(v.address()), 10_000);
                pm.memo = anchor_memo();
                pm
            }], SpendKind::Anchor)
            .1
        };
        sign(&mut p, &v, &anchor_from(2_000_001), NOW + 2).unwrap();
        sign(&mut p, &v, &anchor_from(2_000_002), NOW + 3).unwrap();
        assert!(sign(&mut p, &v, &anchor_from(2_000_003), NOW + 4).unwrap_err().0.contains("anchors' allowance"));
    }

    #[test]
    fn the_anchor_allowance_is_its_own_setting() {
        let v = Vault::new();
        // Room for two anchors' fees a day.
        let mut c = caps(ZEC, ZEC, 1);
        c.max_anchor_fee_day_zat = 2 * crate::payout::zip317_fee(2, 0);
        let (mut p, _, _) = policy(&v, Mode::Enforce, c);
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
        assert!(sign(&mut p, &v, &third, NOW + 5).unwrap_err().0.contains("anchors' allowance"));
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
        assert_eq!(p.ledger().sums(NOW + 5, None).outflow, 400_000);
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
        let (mut p, _, _) = policy(&v, Mode::Enforce, caps(500_000, 799_999, ZEC));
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
        assert_eq!(signed, 3, "300k three times fits a million; a fourth does not");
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
        let (_, r2) = orchard_exit(&v, 100_000);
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

    // ---- round 2: exits the ledger recorded, once; the fence; lapses ----

    #[test]
    fn a_payout_to_an_exit_the_ledger_never_recorded_is_refused() {
        // The coordinator invents an exit to its own address: the replicas
        // list no such leaf.
        let v = Vault::new();
        let (mut p, logged, _) = policy(&v, Mode::Enforce, Caps::default());
        let honest = exit(t_dest(1), 400_000);
        let mine = Exit { to: t_dest(66), ..honest.clone() };
        let (_, req) = pay(&v, ValuePool::Orchard, &[1_000_000], &[mine], &[], SpendKind::Exit, Some(vec![attest(&[honest.clone()], NOW)]));
        let e = sign(&mut p, &v, &req, NOW).unwrap_err().0;
        assert!(e.contains("not an unpaid exit in the attested ledger"), "{}", e);
        assert!(logged.lock().unwrap().iter().any(|l| l.contains("zyn-custodian: refused an exit spend:")));
        // A bigger amount for the real exit, too.
        let more = Exit { gross: 900_000, ..honest.clone() };
        let (_, req) = pay(&v, ValuePool::Orchard, &[1_000_000], &[more], &[], SpendKind::Exit, Some(vec![attest(&[honest], NOW)]));
        assert!(sign(&mut p, &v, &req, NOW).is_err());
    }

    #[test]
    fn an_exit_is_refused_while_the_replicas_are_behind_or_down() {
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let e = exit(t_dest(1), 400_000);
        // No attestation at all.
        let (_, req) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e.clone()], &[], SpendKind::Exit, Some(vec![]));
        assert!(sign(&mut p, &v, &req, NOW).unwrap_err().0.contains("no fresh attestation"));
        // One from before the exit was recorded (the replica behind).
        let (_, req) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e.clone()], &[], SpendKind::Exit, Some(vec![attest(&[], NOW)]));
        assert!(sign(&mut p, &v, &req, NOW).unwrap_err().0.contains("replicas are behind"));
        // One too old.
        let mut strict = fixture_trust();
        strict.max_age = 60;
        let (mut p2, _, _) = policy(&v, Mode::Enforce, Caps::default());
        p2 = p2.with_trust(strict);
        let (_, req) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e], &[], SpendKind::Exit, None);
        assert!(sign(&mut p2, &v, &req, NOW + 61).unwrap_err().0.contains("behind or down"));
    }

    #[test]
    fn an_untrusted_replica_cannot_vouch_for_an_exit() {
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let e = exit(t_dest(1), 400_000);
        let forged = {
            let leaves = vec![crate::exit_evidence::leaf(CHAIN, e.index, e.gross, &crate::exit_evidence::commitment(&to_of(&e.to), &e.salt).unwrap())];
            let coordinator = ed25519_dalek::SigningKey::from_bytes(&[3u8; 32]);
            crate::exit_evidence::Attestation::sign(CHAIN, 9, [1; 32], [2; 32], true, NOW, leaves, &coordinator).encode()
        };
        let (_, req) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e], &[], SpendKind::Exit, Some(vec![forged]));
        assert!(sign(&mut p, &v, &req, NOW).unwrap_err().0.contains("not from a trusted replica"));
    }

    #[test]
    fn an_exit_is_not_paid_twice() {
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let e = exit(t_dest(1), 400_000);
        let (_, first) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e.clone()], &[], SpendKind::Exit, None);
        sign(&mut p, &v, &first, NOW).unwrap();
        // The same exit from other notes: both could land.
        let (_, again) = pay(&v, ValuePool::Orchard, &[2_000_000], &[e.clone()], &[], SpendKind::Exit, None);
        assert!(sign(&mut p, &v, &again, NOW + 1).unwrap_err().0.contains("an exit is paid once"));
        // A retry from the same notes conflicts with the first: signed.
        let (_, retry) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e], &[], SpendKind::Exit, None);
        sign(&mut p, &v, &retry, NOW + 2).unwrap();
    }

    /// A Zcash view for tests: a tip and the transactions it has mined.
    struct View(u32, Vec<[u8; 32]>);
    impl ZcashView for View {
        fn tip(&self) -> Result<u32, String> {
            Ok(self.0)
        }
        fn where_is(&self, t: &[u8; 32]) -> Result<Option<Option<u64>>, String> {
            Ok(self.1.contains(t).then_some(Some(1)))
        }
    }
    struct DeadView;
    impl ZcashView for DeadView {
        fn tip(&self) -> Result<u32, String> {
            Err("connection refused".into())
        }
        fn where_is(&self, _: &[u8; 32]) -> Result<Option<Option<u64>>, String> {
            Err("connection refused".into())
        }
    }

    #[test]
    fn an_exit_whose_first_payment_lapsed_can_be_paid_again_and_its_cap_is_freed() {
        let v = Vault::new();
        let dir = tmpdir("lapse");
        let (p, logged) = policy_in(&v, &dir, Mode::Enforce, caps(500_000, 500_000, ZEC));
        let e = exit(t_dest(1), 400_000);
        let (_, first) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e.clone()], &[], SpendKind::Exit, None);
        let expiry = u32::from(crate::spend_request::decode(&first).unwrap().env.expiry);
        // The chain past its expiry, and the transaction never mined.
        let mut p = p.with_view(Box::new(View(expiry + LAPSE_DEPTH + 1, vec![])));
        let a = p.round1(&first, v.id, NOW).unwrap();
        p.round2(&a, NOW).unwrap();
        let (_, again) = pay(&v, ValuePool::Orchard, &[2_000_000], &[e], &[], SpendKind::Exit, None);
        // The next round one reconciles (a minute later) and finds it lapsed.
        sign(&mut p, &v, &again, NOW + LAPSE_EVERY_SECS).unwrap();
        assert!(logged.lock().unwrap().iter().any(|l| l.contains("lapsed")));
        assert!(p.ledger().entries()[0].lapsed);
        assert_eq!(p.ledger().sums(NOW + 61, None).outflow, 400_000, "only the second counts");
    }

    #[test]
    fn a_mined_payment_never_lapses_and_a_dead_view_marks_nothing() {
        let v = Vault::new();
        let (p, logged, _) = policy(&v, Mode::Enforce, Caps::default());
        let (_, first) = orchard_exit(&v, 400_000);
        let r = crate::spend_request::decode(&first).unwrap();
        let (_, txid) = r.sighash_and_txid().unwrap();
        let expiry = u32::from(r.env.expiry);
        let mut p = p.with_view(Box::new(View(expiry + 100, vec![txid])));
        sign(&mut p, &v, &first, NOW).unwrap();
        p.reconcile(NOW + 120);
        assert!(!p.ledger().entries()[0].lapsed, "it landed: it counts");
        let mut p = p.with_view(Box::new(DeadView));
        p.reconcile(NOW + 240);
        assert!(!p.ledger().entries()[0].lapsed);
        assert!(logged.lock().unwrap().iter().any(|l| l.contains("could not reconcile")));
    }

    #[test]
    fn an_anchor_needs_a_fence() {
        let v = Vault::new();
        let dir = tmpdir("nofence");
        let ledger = Ledger::open(&dir.join("outflow.jsonl"), true, NOW).unwrap();
        let mut p = SpendPolicy::new(Mode::Enforce, v.fvk.clone(), &v.group(), CHAIN, Caps::default(), ledger, Approvals::new(dir.join("a")), Box::new(|_| {}))
            .unwrap()
            .with_trust(fixture_trust());
        let (_, a) = anchor(&v);
        assert!(sign(&mut p, &v, &a, NOW).unwrap_err().0.contains("no anchor fence"));
        // And an exit needs a trusted replica: none by default.
        let dir = tmpdir("notrust");
        let ledger = Ledger::open(&dir.join("outflow.jsonl"), true, NOW).unwrap();
        let mut p = SpendPolicy::new(Mode::Enforce, v.fvk.clone(), &v.group(), CHAIN, Caps::default(), ledger, Approvals::new(dir.join("a")), Box::new(|_| {})).unwrap();
        let (_, x) = orchard_exit(&v, 400_000);
        assert!(sign(&mut p, &v, &x, NOW).is_err());
    }

    #[test]
    fn a_transaction_with_two_anchor_memos_is_refused() {
        let v = Vault::new();
        let memo = |m| {
            let mut pm = Payment::new(Destination::Shielded(v.address()), 10_000);
            pm.memo = m;
            pm
        };
        let (_, two) = pay(&v, ValuePool::Ironwood, &[1_000_000], &[], &[memo(anchor_memo()), memo(anchor_memo())], SpendKind::Anchor, None);
        assert!(refused(&v, &two).contains("at most one anchor memo"));
    }

    #[test]
    fn the_fence_commits_only_when_the_share_is_released() {
        let v = Vault::new();
        let dir = tmpdir("fencecommit");
        let count: std::sync::Arc<std::sync::atomic::AtomicUsize> = Default::default();
        let (p, _) = policy_in(&v, &dir, Mode::Enforce, Caps::default());
        let mut p = p.with_fence(Box::new(OpenFence(count.clone())));
        let (_, a) = anchor(&v);
        let adm = p.round1(&a, v.id, NOW).unwrap();
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0, "round one commits nothing");
        p.round2(&adm, NOW).unwrap();
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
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
        // Review L1: observe mode, or blind ops beside enforce, sign around
        // the policy; on mainnet they need the same named override.
        let e = settings(&env_of(&[(ENV_POLICY, "enforce"), (ENV_BLIND, "allow")]), MAINNET_CHAIN).unwrap_err();
        assert!(e.contains(ENV_UNSAFE_BLIND_MAINNET), "{e}");
        let s = settings(&env_of(&[(ENV_POLICY, "enforce"), (ENV_BLIND, "allow"), (ENV_UNSAFE_BLIND_MAINNET, UNSAFE_BLIND_MAINNET_YES)]), MAINNET_CHAIN).unwrap();
        assert_eq!(s.blind, Blind::Allow);
        let e = settings(&env_of(&[(ENV_POLICY, "observe")]), MAINNET_CHAIN).unwrap_err();
        assert!(e.contains("observe") && e.contains(ENV_UNSAFE_BLIND_MAINNET), "{e}");
        let s = settings(&env_of(&[(ENV_POLICY, "observe"), (ENV_UNSAFE_BLIND_MAINNET, UNSAFE_BLIND_MAINNET_YES)]), MAINNET_CHAIN).unwrap();
        assert_eq!((s.policy, s.blind, s.unsafe_blind_mainnet), (Some(Mode::Observe), Blind::Allow, true));
        // Testnet observe needs nothing.
        assert_eq!(settings(&env_of(&[(ENV_POLICY, "observe")]), CHAIN).unwrap().policy, Some(Mode::Observe));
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

#[cfg(test)]
mod review_poc {
    use super::fixtures::*;
    use super::*;
    use crate::payout::Destination;

    fn sign(p: &mut SpendPolicy, v: &Vault, req: &[u8], now: u64) -> Result<(), Refusal> {
        let a = p.round1(req, v.id, now)?;
        p.round2(&a, now)
    }

    /// PoC A (review H1), now a regression test: an exit whose destination is
    /// the vault's own address is refused by name. (The node refuses such a
    /// reveal at the door, and parks a refused rider; see zynzapd.)
    #[test]
    fn poc_exit_to_the_vaults_own_address_is_refused_forever() {
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let e = exit(Destination::Shielded(v.address()), 300_000);
        let (_, req) = pay(&v, ValuePool::Ironwood, &[1_000_000], &[e.clone()], &[], SpendKind::Exit, None);
        let err = sign(&mut p, &v, &req, NOW).unwrap_err();
        // Regression (review H1): refused by name, with its index, so the
        // coordinator parks that exit instead of offering it again.
        assert!(err.0.contains(&format!("exit {} {}", e.index, PAYS_THE_VAULT)), "{}", err);
        // A legit exit batched with it is refused too.
        let e1 = exit(Destination::Shielded(v.address()), 300_000);
        let e2 = exit(t_dest(9), 300_000);
        let (_, both) = pay(&v, ValuePool::Ironwood, &[1_000_000], &[e1, e2], &[], SpendKind::Exit, None);
        assert!(sign(&mut p, &v, &both, NOW + 1).is_err());
    }

    /// PoC B (review H2): each policy on its own still admits its first
    /// payment of X — what closes it is that an exit is signed by every
    /// custodian (`custody_net` test `poc_two_honest_custodians_each_pay_the_same_exit`).
    /// Here: a policy told a round two leaves a share out refuses the exit.
    #[test]
    fn poc_two_honest_custodians_each_pay_the_same_exit() {
        let v = Vault::new();
        let (mut a, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let (mut b, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let e = exit(t_dest(1), 400_000);
        let (_, first) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e.clone()], &[], SpendKind::Exit, None);
        let (_, second) = pay(&v, ValuePool::Orchard, &[2_000_000], &[e.clone()], &[], SpendKind::Exit, None);
        sign(&mut a, &v, &first, NOW).unwrap();
        let adm = b.round1(&second, v.id, NOW + 1).unwrap();
        assert!(b.round2_signed(&adm, NOW + 1, false).unwrap_err().0.contains("signed by every custodian"));
        assert!(b.ledger().entries().is_empty(), "nothing recorded");
        // The two spend different notes: both would be valid on Zcash.
        let n1 = checked(&v, &first).unwrap().nullifiers;
        let n2 = checked(&v, &second).unwrap().nullifiers;
        assert!(n1.iter().all(|n| !n2.contains(n)));
        // Under ZYN_CUSTODY_EXIT_SIGNERS=threshold the old, per-custodian
        // bound is back, by choice.
        let (c, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let mut c = c.with_exit_signers(ExitSigners::Threshold);
        let adm = c.round1(&second, v.id, NOW + 2).unwrap();
        assert!(c.round2_signed(&adm, NOW + 2, false).is_ok());
    }

    /// PoC C (review M6), now a regression test: the memory of which exits
    /// were signed for outlives KEEP_SECS, so an exit whose settlement the
    /// coordinator withholds is not signed again after a restart.
    #[test]
    fn poc_exit_signed_again_after_the_ledger_prunes() {
        let v = Vault::new();
        let dir = tmpdir("prune");
        let (mut p, _) = policy_in(&v, &dir, Mode::Enforce, Caps::default());
        let e = exit(t_dest(1), 400_000);
        let (_, first) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e.clone()], &[], SpendKind::Exit, None);
        sign(&mut p, &v, &first, NOW).unwrap();
        let (_, again) = pay(&v, ValuePool::Orchard, &[2_000_000], &[e.clone()], &[], SpendKind::Exit, None);
        assert!(sign(&mut p, &v, &again, NOW + 10).unwrap_err().0.contains("paid once"));
        drop(p);
        let later = NOW + crate::outflow::KEEP_SECS + 1;
        let ledger = Ledger::open(&dir.join("outflow.jsonl"), false, later).unwrap();
        let mut p = SpendPolicy::new(Mode::Enforce, v.fvk.clone(), &v.group(), CHAIN, Caps::default(), ledger, Approvals::new(dir.join("approvals")), Box::new(|_| {}))
            .unwrap()
            .with_trust(fixture_trust())
            .with_fence(Box::new(OpenFence(Default::default())));
        // A fresh attestation (the replica still lists the exit unpaid).
        // Regression (review M6): the line that paid it was kept past
        // KEEP_SECS, so the exit is still refused.
        assert!(p.ledger().entries().iter().any(|l| l.exits.contains(&e.index)), "kept");
        let atts = vec![attest(&[e.clone()], later)];
        let (_, third) = pay(&v, ValuePool::Orchard, &[3_000_000], &[e], &[], SpendKind::Exit, Some(atts));
        assert!(sign(&mut p, &v, &third, later).unwrap_err().0.contains("paid once"));
    }
}

#[cfg(test)]
mod exactly_once {
    use super::fixtures::*;
    use super::*;
    use crate::payout::{self, Destination, Payment};

    fn sign(p: &mut SpendPolicy, v: &Vault, req: &[u8], now: u64) -> Result<(), Refusal> {
        let a = p.round1(req, v.id, now)?;
        p.round2(&a, now)
    }

    /// An exit payment built with `memo` on its change (`None`: no memo).
    fn exit_with(v: &Vault, e: &Exit, memo: Option<[u8; 512]>) -> Vec<u8> {
        let env = env();
        let version = env.bundle_version_for(ValuePool::Orchard).unwrap();
        let store = v.store(&[1_000_000], version.note_version());
        let ovk = Some(v.fvk.to_ovk(orchard::keys::Scope::External));
        let probe = payout::build_with_change_memo(&store, &v.fvk, ovk.clone(), &[Payment::new(e.to, e.gross)], v.address(), version, memo, rand::rngs::OsRng).unwrap();
        let net = crate::exit_evidence::net_of_fee(&[e.gross], probe.fee).unwrap();
        let p = payout::build_with_change_memo(&store, &v.fvk, ovk, &[Payment::new(e.to, net[0])], v.address(), version, memo, rand::rngs::OsRng).unwrap();
        let atts = vec![attest(std::slice::from_ref(e), NOW)];
        let claims = vec![claim_of(e)];
        let evidence = crate::exit_evidence::Evidence { proofs: proofs(&atts, &claims), attestations: atts, claims, anchor: None };
        p.to_spend_request(&env, crate::spend_request::SpendKind::Exit, Network::TestNetwork, &evidence).unwrap()
    }

    #[test]
    fn an_exit_payment_names_exactly_its_exits_on_zcash() {
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let e = exit(t_dest(5), 400_000);
        let err = sign(&mut p, &v, &exit_with(&v, &e, None), NOW).unwrap_err();
        assert!(err.0.contains("does not name its exits on Zcash"), "{err}");
        let other = crate::memo::encode_exits(CHAIN, &[e.index + 1]);
        assert!(sign(&mut p, &v, &exit_with(&v, &e, other), NOW).unwrap_err().0.contains("ZYX memo names exits"));
        let foreign = crate::memo::encode_exits(CHAIN + 1, &[e.index]);
        assert!(sign(&mut p, &v, &exit_with(&v, &e, foreign), NOW).unwrap_err().0.contains("of chain"));
        assert!(sign(&mut p, &v, &exit_with(&v, &e, crate::memo::encode_exits(CHAIN, &[e.index])), NOW).is_ok());
    }

    #[test]
    fn an_anchor_names_no_exits() {
        let v = Vault::new();
        let env = env();
        let version = env.bundle_version_for(ValuePool::Ironwood).unwrap();
        let store = v.store(&[1_000_000], version.note_version());
        let mut a = Payment::new(Destination::Shielded(v.address()), 10_000);
        a.memo = anchor_memo();
        let p = payout::build_with_change_memo(&store, &v.fvk, Some(v.fvk.to_ovk(orchard::keys::Scope::External)), &[a], v.address(), version, crate::memo::encode_exits(CHAIN, &[1]), rand::rngs::OsRng).unwrap();
        let evidence = crate::exit_evidence::Evidence { attestations: vec![], claims: vec![], proofs: vec![], anchor: Some(Default::default()) };
        let req = p.to_spend_request(&env, crate::spend_request::SpendKind::Anchor, Network::TestNetwork, &evidence).unwrap();
        assert!(checked(&v, &req).unwrap_err().0.contains("names exits"));
    }

    #[test]
    fn exit_signers_and_the_replica_quorum_are_read_strictly() {
        let get = |pairs: &'static [(&'static str, &'static str)]| move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string());
        assert_eq!(exit_signers(&get(&[])).unwrap(), ExitSigners::All);
        assert_eq!(exit_signers(&get(&[(ENV_EXIT_SIGNERS, "threshold")])).unwrap(), ExitSigners::Threshold);
        assert!(exit_signers(&get(&[(ENV_EXIT_SIGNERS, "two")])).is_err());
        use crate::exit_evidence::{check_mainnet_quorum, ENV_UNSAFE_SINGLE_REPLICA, UNSAFE_SINGLE_REPLICA_YES};
        let one = fixture_trust();
        let mut two = fixture_trust();
        two.keys.push([9; 32]);
        two.quorum = 2;
        // Review H3: one trusted replica (or a quorum of one) on mainnet
        // refuses to start, unless the override says it, exactly.
        let e = check_mainnet_quorum(&one, &get(&[]), true).unwrap_err();
        assert!(e.contains(ENV_UNSAFE_SINGLE_REPLICA), "{e}");
        let mut two_q1 = two.clone();
        two_q1.quorum = 1;
        assert!(check_mainnet_quorum(&two_q1, &get(&[]), true).is_err());
        assert!(check_mainnet_quorum(&one, &get(&[(ENV_UNSAFE_SINGLE_REPLICA, "yes")]), true).is_err());
        assert_eq!(check_mainnet_quorum(&one, &get(&[(ENV_UNSAFE_SINGLE_REPLICA, UNSAFE_SINGLE_REPLICA_YES)]), true), Ok(true));
        assert_eq!(check_mainnet_quorum(&two, &get(&[]), true), Ok(false));
        assert_eq!(check_mainnet_quorum(&one, &get(&[]), false), Ok(false), "testnet");
    }

    /// With a replica quorum of two, an exit is paid only when both replicas
    /// list it, whichever anchor each is at.
    #[test]
    fn a_replica_quorum_of_two_works() {
        let v = Vault::new();
        let second = ed25519_dalek::SigningKey::from_bytes(&[78u8; 32]);
        let (p, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let mut trust = fixture_trust();
        trust.keys.push(second.verifying_key().to_bytes());
        trust.quorum = 2;
        let mut p = p.with_trust(trust);
        let e = exit(t_dest(6), 400_000);
        let leaf = leaf_of;
        let by_second = |epoch: u64, leaves: Vec<[u8; 32]>| signed(CHAIN, epoch, NOW, leaves, &second);
        // Only one replica lists it: refused.
        let (_, req) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e.clone()], &[], crate::spend_request::SpendKind::Exit, Some(vec![attest(&[e.clone()], NOW), by_second(12, vec![])]));
        assert!(sign(&mut p, &v, &req, NOW).unwrap_err().0.contains("1 of 2 replica(s) list it"));
        // Both list it, the second one anchor ahead: signed.
        let (_, req) = pay(&v, ValuePool::Orchard, &[1_000_000], &[e.clone()], &[], crate::spend_request::SpendKind::Exit, Some(vec![attest(&[e.clone()], NOW), by_second(12, vec![leaf(&e)])]));
        sign(&mut p, &v, &req, NOW).unwrap();
    }
}

#[cfg(test)]
mod refusal_tags_tests {
    use super::*;

    #[test]
    fn tags_parse_strictly() {
        let t = format!("refused: x {} y {}", refusal_tag(RefusalCode::ExitToVault, 5), refusal_tag(RefusalCode::ExitPaid, 7));
        assert_eq!(refusal_tags(&t), vec![(RefusalCode::ExitToVault, 5), (RefusalCode::ExitPaid, 7)]);
        for junk in ["[zyn-refusal exit-to-vault exit=]", "[zyn-refusal nope exit=1]", "[zyn-refusal exit-paid exit=1 more]", "[zyn-refusal exit-paid exit=-1]", "[zyn-refusal exit-paid exit=99999999999]", "[zyn-refusal exit-paid exit=1", "exit 5 pays the vault's own address"] {
            assert!(refusal_tags(junk).is_empty(), "{junk}");
        }
    }
}

#[cfg(test)]
mod review_fuzz {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn mutated_requests_never_panic() {
        let v = Vault::new();
        let (mut p, _, _) = policy(&v, Mode::Enforce, Caps::default());
        let reqs = vec![orchard_exit(&v, 400_000).1, ironwood_exit(&v, 300_000).1, anchor(&v).1];
        let mut panics = 0;
        for base in &reqs {
            // 400 per request here (the review ran 4,000, in six minutes).
            for i in 0..400u32 {
                let mut b = base.clone();
                let n = 1 + (rand::random::<u8>() % 4) as usize;
                for _ in 0..n {
                    let at = rand::random::<usize>() % b.len();
                    b[at] = rand::random();
                }
                if i % 50 == 0 { b.truncate(rand::random::<usize>() % b.len()); }
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| { let _ = p.round1(&b, v.id, NOW); }));
                if r.is_err() { panics += 1; }
            }
        }
        assert_eq!(panics, 0);
    }
}
