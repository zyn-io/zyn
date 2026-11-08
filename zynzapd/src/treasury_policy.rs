//! The treasury custodian's policy (CU-1, spec task 10): it signs a Zyn
//! authorization payload only after computing it itself from the intent, and
//! only for the intents the treasury is for.
//!
//! | Intent | Limit |
//! |---|---|
//! | swap ledger `Transfer` of one item of a listed collection (the claims) | `ZYN_TREASURY_MAX_ITEMS_DAY` per 24 h |
//! | object ledger `TeamVote` by the treasury, NO | none |
//! | object ledger `TeamVote` by the treasury, YES | an approval: the custodian cannot see whether the proposal pays out of the treasury (review L3) |
//! | object ledger `Register` of exactly `ZYN_TREASURY_VIEWING_KEY` | none; any other key is refused (review M3) |
//! | anything else, fungible transfers included | an approval file for its digest |
//!
//! # Request
//!
//! ```text
//! "zyn.treasury.req.v1" ‖ vm u8 (0 swap ledger, 1 object ledger) ‖ chain u32
//!   ‖ valid_until u64 ‖ intent len u32 ‖ intent (that VM's canonical encoding)
//!   ‖ attestation count u16 ‖ (len u32 ‖ replica attestation)*
//! ```
//!
//! # Validity, and the custodian's view of the epoch
//!
//! A signature is good until `valid_until`. Unbounded, one could be kept and
//! used long after the day it was counted in. So the custodian refuses a
//! `valid_until` more than `ZYN_TREASURY_MAX_VALID_EPOCHS` past the newest
//! epoch its trusted replicas attest (`ZYN_CUSTODY_REPLICA_KEYS`, the same
//! attestations the vault custodian checks exits against), and refuses
//! outright when it has no such view. The ledger is keyed on the whole
//! signing payload — chain, ledger, validity and intent — so every distinct
//! signature counts against the daily cap.
//!
//! The viewing key is pinned: only `ZYN_TREASURY_VIEWING_KEY` is ever
//! registered, so a registration signed again (by this custodian or any
//! other) sets the same key, and "once" is a property of the vault, not of
//! one custodian's memory. From `objectvm::register_once_from` the ledger
//! itself refuses to replace a registered key. Without the setting every
//! registration needs an approval.
//!
//! The custodian decodes the intent, refuses one that does not re-encode to
//! the same bytes, and signs `signing_payload::<V>` under
//! `{chain, vm_id::<V>(), valid_until}` — the payload the chain verifies.

use std::path::Path;

use objectvm::{ObjectVm, Op};
use sha2::Digest;
use swapvm::state::SwapState;
use swapvm::tx::Intent;
use zyn_custody::custodian::solana::{Admission, MessagePolicy};
use zyn_custody::outflow::{Entry, Ledger};
use zyn_custody::spend_policy::{hex, Approvals, Log, Mode};
use zyn_vm::auth::{signing_payload, Authorization};
use zyn_vm::read::Decoder;
use zyn_vm::MicrochainVm;

pub const REQUEST_DOMAIN: &[u8] = b"zyn.treasury.req.v1";
pub const APPROVE_DOMAIN: &[u8] = b"zyn.treasury.approve.v1";
pub const ENV_COLLECTIONS: &str = "ZYN_TREASURY_COLLECTIONS";
pub const ENV_MAX_ITEMS_DAY: &str = "ZYN_TREASURY_MAX_ITEMS_DAY";
pub const ENV_MAX_SERIAL: &str = "ZYN_TREASURY_MAX_SERIAL";
/// A safe low default; a claims event sets its own.
pub const DEFAULT_MAX_ITEMS_DAY: u64 = 50;
pub const DEFAULT_MAX_SERIAL: u32 = 10_000;
pub const ENV_MAX_VALID_EPOCHS: &str = "ZYN_TREASURY_MAX_VALID_EPOCHS";
/// The treasury's viewing key (64 hex): the one key a `Register` may name.
pub const ENV_VIEWING_KEY: &str = "ZYN_TREASURY_VIEWING_KEY";
/// How far past the attested epoch a signature may stay valid. Generous,
/// because the attested epoch is the newest *anchored* one, which can lag.
pub const DEFAULT_MAX_VALID_EPOCHS: u64 = 10_000;
const MAX_ATTESTATIONS: usize = 16;

/// A treasury request, taken apart.
struct Parsed<'a> {
    vm: Vm,
    chain: u32,
    valid_until: u64,
    intent: &'a [u8],
    attestations: Vec<Vec<u8>>,
}

fn parse(request: &[u8]) -> Result<Parsed<'_>, String> {
    let d = REQUEST_DOMAIN.len();
    let take = |p: usize, n: usize| p.checked_add(n).and_then(|e| request.get(p..e)).ok_or_else(|| refused("it ends early"));
    if request.get(..d) != Some(REQUEST_DOMAIN) {
        return Err(refused("it is not a treasury request"));
    }
    let vm = match take(d, 1)?[0] {
        0 => Vm::Swap,
        1 => Vm::Object,
        v => return Err(refused(format!("ledger {v} is neither the swap (0) nor the object ledger (1)"))),
    };
    let chain = u32::from_be_bytes(take(d + 1, 4)?.try_into().map_err(|_| refused("chain"))?);
    let valid_until = u64::from_be_bytes(take(d + 5, 8)?.try_into().map_err(|_| refused("valid until"))?);
    let n = u32::from_be_bytes(take(d + 13, 4)?.try_into().map_err(|_| refused("length"))?) as usize;
    let intent = take(d + 17, n)?;
    let mut p = d + 17 + n;
    let count = u16::from_be_bytes(take(p, 2)?.try_into().map_err(|_| refused("count"))?) as usize;
    p += 2;
    if count > MAX_ATTESTATIONS {
        return Err(refused("too many attestations"));
    }
    let mut attestations = Vec::with_capacity(count);
    for _ in 0..count {
        let len = u32::from_be_bytes(take(p, 4)?.try_into().map_err(|_| refused("length"))?) as usize;
        attestations.push(take(p + 4, len)?.to_vec());
        p += 4 + len;
    }
    if p != request.len() {
        return Err(refused("bytes follow the request"));
    }
    Ok(Parsed { vm, chain, valid_until, intent, attestations })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vm {
    Swap,
    Object,
}

/// A treasury request, as the coordinator sends it.
pub fn encode_request(vm: Vm, chain: u32, valid_until: u64, intent: &[u8], attestations: &[Vec<u8>]) -> Vec<u8> {
    let mut b = REQUEST_DOMAIN.to_vec();
    b.push(match vm {
        Vm::Swap => 0,
        Vm::Object => 1,
    });
    b.extend_from_slice(&chain.to_be_bytes());
    b.extend_from_slice(&valid_until.to_be_bytes());
    b.extend_from_slice(&(intent.len() as u32).to_be_bytes());
    b.extend_from_slice(intent);
    b.extend_from_slice(&(attestations.len().min(MAX_ATTESTATIONS) as u16).to_be_bytes());
    for a in attestations.iter().take(MAX_ATTESTATIONS) {
        b.extend_from_slice(&(a.len() as u32).to_be_bytes());
        b.extend_from_slice(a);
    }
    b
}

/// An object-ledger intent as a request, and the payload it signs.
pub fn object_request(chain: u32, valid_until: u64, op: &Op, attestations: &[Vec<u8>]) -> (Vec<u8>, Vec<u8>) {
    let auth = Authorization { chain_id: chain, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: valid_until };
    (encode_request(Vm::Object, chain, valid_until, &<ObjectVm as MicrochainVm>::encode_intent(op), attestations), signing_payload::<ObjectVm>(&auth, op))
}

/// A swap-ledger intent as a request, and the payload it signs.
pub fn swap_request(chain: u32, valid_until: u64, intent: &Intent, attestations: &[Vec<u8>]) -> (Vec<u8>, Vec<u8>) {
    let auth = Authorization { chain_id: chain, vm_id: zyn_vm::zvm::vm_id::<SwapState>(), valid_until_epoch: valid_until };
    (encode_request(Vm::Swap, chain, valid_until, &<SwapState as MicrochainVm>::encode_intent(intent), attestations), signing_payload::<SwapState>(&auth, intent))
}

/// The replicas' attestations, for a coordinator to carry with a treasury
/// request (`ZYN_CUSTODY_REPLICA_KEYS`, `ZYN_DA_MIRRORS`). None found means
/// the custodians refuse: they have no view of the epoch.
pub fn attestations_now(chain: u32) -> Vec<Vec<u8>> {
    match crate::exit_attest::Source::from_env(chain) {
        Ok(Some(src)) => {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            src.now(now).0
        }
        Ok(None) => Vec::new(),
        Err(e) => {
            eprintln!("zyn-custody: {e}");
            Vec::new()
        }
    }
}

/// What one admitted request is, for the record at round two.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Item,
    Vote,
    Register,
    Approved,
}

impl Kind {
    fn byte(&self) -> u8 {
        match self {
            Kind::Item => 0,
            Kind::Vote => 1,
            Kind::Register => 2,
            Kind::Approved => 3,
        }
    }
    fn from(b: u8) -> Option<Kind> {
        Some(match b {
            0 => Kind::Item,
            1 => Kind::Vote,
            2 => Kind::Register,
            3 => Kind::Approved,
            _ => return None,
        })
    }
}

pub struct TreasuryPolicy {
    mode: Mode,
    chain: u32,
    account: [u8; 32],
    collections: Vec<[u8; 32]>,
    max_serial: u32,
    max_items_day: u64,
    ledger: Ledger,
    approvals: Approvals,
    log: Log,
    trust: zyn_custody::exit_evidence::Trust,
    max_valid_epochs: u64,
    /// `treasury.registered`: a record that this custodian signed the
    /// registration, written atomically. No longer what decides anything.
    registered: std::path::PathBuf,
    /// `ZYN_TREASURY_VIEWING_KEY`: the only key a registration may name.
    viewing_key: Option<[u8; 32]>,
}

fn refused(why: impl std::fmt::Display) -> String {
    format!("zyn-custodian: refused a treasury request: {why}")
}

impl TreasuryPolicy {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mode: Mode,
        chain: u32,
        account: [u8; 32],
        collections: Vec<[u8; 32]>,
        max_serial: u32,
        max_items_day: u64,
        ledger: Ledger,
        dir: &Path,
        trust: zyn_custody::exit_evidence::Trust,
        max_valid_epochs: u64,
        log: Log,
    ) -> TreasuryPolicy {
        TreasuryPolicy {
            mode,
            chain,
            account,
            collections,
            max_serial,
            max_items_day,
            ledger,
            approvals: Approvals::new(dir.join("approvals")),
            log,
            trust,
            max_valid_epochs,
            registered: dir.join("treasury.registered"),
            viewing_key: None,
        }
    }

    /// Pin the viewing key a registration may name.
    pub fn with_viewing_key(mut self, key: Option<[u8; 32]>) -> TreasuryPolicy {
        self.viewing_key = key;
        self
    }

    /// `ZYN_TREASURY_COLLECTIONS` (hex, comma-separated),
    /// `ZYN_TREASURY_MAX_ITEMS_DAY`, `ZYN_TREASURY_MAX_SERIAL`; the ledger
    /// (`treasury.jsonl`) and approvals beside the treasury share.
    pub fn from_env(mode: Mode, chain: u32, account: [u8; 32], dir: &Path, now: u64, log: Log) -> Result<TreasuryPolicy, String> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let collections = get(ENV_COLLECTIONS)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|h| crate::standby::unhex32(h).ok_or_else(|| format!("{ENV_COLLECTIONS}: {h:?} is not 64 hex characters")))
            .collect::<Result<Vec<_>, _>>()?;
        let num = |k: &str, d: u64| -> Result<u64, String> {
            get(k).map(|v| v.trim().parse::<u64>().map_err(|_| format!("{k} must be a whole number, not {v:?}"))).unwrap_or(Ok(d))
        };
        let max_items_day = num(ENV_MAX_ITEMS_DAY, DEFAULT_MAX_ITEMS_DAY)?;
        let max_serial = u32::try_from(num(ENV_MAX_SERIAL, u64::from(DEFAULT_MAX_SERIAL))?).map_err(|_| format!("{ENV_MAX_SERIAL} is too large"))?;
        let max_valid_epochs = num(ENV_MAX_VALID_EPOCHS, DEFAULT_MAX_VALID_EPOCHS)?;
        let trust = zyn_custody::exit_evidence::Trust::from_lookup(&|k| std::env::var(k).ok(), chain == zyn_custody::spend_policy::MAINNET_CHAIN)?;
        if trust.keys.is_empty() && trust.local.is_empty() {
            return Err(format!(
                "{}: the treasury custodian needs trusted replicas for its view of the epoch; with none it signs nothing",
                zyn_custody::exit_evidence::ENV_REPLICA_KEYS
            ));
        }
        let viewing_key = match get(ENV_VIEWING_KEY) {
            None => None,
            Some(h) => Some(crate::standby::unhex32(h.trim()).ok_or_else(|| format!("{ENV_VIEWING_KEY}: {h:?} is not 64 hex characters"))?),
        };
        let init = std::env::var(zyn_custody::spend_policy::ENV_LEDGER_INIT).map(|v| v.trim() == "yes").unwrap_or(false);
        let ledger = Ledger::open(&dir.join("treasury.jsonl"), init, now)?;
        Ok(TreasuryPolicy::new(mode, chain, account, collections, max_serial, max_items_day, ledger, dir, trust, max_valid_epochs, log).with_viewing_key(viewing_key))
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Whether `asset` is an item of a listed collection.
    fn is_item(&self, asset: &[u8; 32]) -> bool {
        self.collections.iter().any(|c| (0..self.max_serial).any(|s| zyn_vm::item_address(zyn_vm::derive::ADDRESS_SCOPE_V1, c, s) == *asset))
    }

    /// Decode, compute the payload, and classify. `Err` is a refusal.
    fn judge(&self, request: &[u8], now: u64) -> Result<(Vec<u8>, Kind, [u8; 32]), String> {
        let Parsed { vm, chain, valid_until, intent, attestations } = parse(request)?;
        if chain != self.chain {
            return Err(refused(format!("it is for chain {chain}, this custodian serves {}", self.chain)));
        }
        // The custodian's own view of the epoch: what its replicas attest.
        let attested = self.trust.admit(chain, &attestations, now);
        let Some(epoch) = attested.anchors().iter().map(|a| a.0).max() else {
            return Err(refused(format!(
                "this custodian has no view of the current epoch (no fresh attestation from a trusted replica{}), so it cannot bound the signature's validity",
                if attested.why.is_empty() { String::new() } else { format!(": {}", attested.why.join("; ")) }
            )));
        };
        if valid_until > epoch.saturating_add(self.max_valid_epochs) {
            return Err(refused(format!(
                "it stays valid until epoch {valid_until}, more than {} epochs past the attested epoch {epoch} ({ENV_MAX_VALID_EPOCHS})",
                self.max_valid_epochs
            )));
        }
        let (payload, kind) = match vm {
            Vm::Object => {
                let op = <ObjectVm as MicrochainVm>::decode_intent(&mut Decoder::new(intent)).ok_or_else(|| refused("the intent does not decode"))?;
                if <ObjectVm as MicrochainVm>::encode_intent(&op) != intent {
                    return Err(refused("the intent is not in its canonical encoding"));
                }
                let auth = Authorization { chain_id: chain, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: valid_until };
                let kind = match &op {
                    // A NO is free; a YES can carry a payment out of the
                    // treasury under the weighted rule, which this custodian
                    // cannot see from the vote, so it needs an approval.
                    Op::TeamVote { team, choice, .. } if *team == self.account && *choice != objectvm::dao::YES => Kind::Vote,
                    // Exactly the pinned key, any number of times: the same
                    // key again changes nothing. Any other key never.
                    Op::Register { account, viewing, .. } if *account == self.account => match self.viewing_key {
                        Some(k) if k == *viewing => Kind::Register,
                        Some(k) => {
                            return Err(refused(format!(
                                "it registers viewing key {}… for the treasury, and the only key this custodian registers is {}… ({ENV_VIEWING_KEY})",
                                &hex(viewing)[..16],
                                &hex(&k)[..16]
                            )))
                        }
                        None => Kind::Approved,
                    },
                    _ => Kind::Approved,
                };
                (signing_payload::<ObjectVm>(&auth, &op), kind)
            }
            Vm::Swap => {
                let i = <SwapState as MicrochainVm>::decode_intent(&mut Decoder::new(intent)).ok_or_else(|| refused("the intent does not decode"))?;
                if <SwapState as MicrochainVm>::encode_intent(&i) != intent {
                    return Err(refused("the intent is not in its canonical encoding"));
                }
                let auth = Authorization { chain_id: chain, vm_id: zyn_vm::zvm::vm_id::<SwapState>(), valid_until_epoch: valid_until };
                let kind = match &i {
                    Intent::Transfer { from, asset, amount, .. } if *from == self.account && *amount == swapvm::fixed::Fixed::ONE && self.is_item(asset) => Kind::Item,
                    _ => Kind::Approved,
                };
                (signing_payload::<SwapState>(&auth, &i), kind)
            }
        };
        // Keyed on the whole payload: every distinct signature is counted.
        let key: [u8; 32] = sha2::Sha256::digest(&payload).into();
        if kind == Kind::Item {
            let candidate = self.entry(&Kind::Item, key, now, false);
            let n = self.ledger.sums(now, Some(&candidate)).outflow;
            if n > self.max_items_day {
                return Err(refused(format!("{} item transfers in 24 hours is over the cap of {} ({ENV_MAX_ITEMS_DAY})", n, self.max_items_day)));
            }
        }
        if kind == Kind::Approved {
            let digest = approval_digest(&payload);
            match self.approvals.valid(&digest, now) {
                Ok(true) => {}
                _ => {
                    return Err(refused(format!(
                        "this intent is outside the treasury's list (item claims, NO team votes, registering {ENV_VIEWING_KEY}{})\n  \
                         approval digest {}\n  after checking the intent, approve with: zyn-custodian approve --treasury {} [--hours 24]",
                        if self.viewing_key.is_none() { ", which is not set" } else { "" },
                        hex(&digest),
                        hex(&digest)
                    )))
                }
            }
        }
        self.ledger.check_clock(now).map_err(refused)?;
        Ok((payload, kind, key))
    }

    fn entry(&self, kind: &Kind, key: [u8; 32], now: u64, approved: bool) -> Entry {
        Entry {
            t: now,
            kind: match kind {
                Kind::Item => "item",
                Kind::Register => "register",
                Kind::Vote | Kind::Approved => "approved",
            }
            .into(),
            nullifiers: vec![key],
            outflow: u64::from(*kind == Kind::Item),
            fee: 0,
            digest: key,
            expiry: 0,
            approved,
            lapsed: false,
            exits: Vec::new(),
            txid: None,
        }
    }
}

/// The digest an operator approves for an intent outside the list.
pub fn approval_digest(payload: &[u8]) -> [u8; 32] {
    let mut h = sha2::Sha256::new();
    h.update(APPROVE_DOMAIN);
    h.update(payload);
    h.finalize().into()
}

impl MessagePolicy for TreasuryPolicy {
    fn admit(&mut self, request: &[u8], now: u64) -> Result<Admission, String> {
        match self.judge(request, now) {
            Ok((message, kind, key)) => {
                let mut note = vec![kind.byte()];
                note.extend_from_slice(&key);
                Ok(Admission { message, note })
            }
            Err(e) if self.mode == Mode::Observe => {
                // Observe: sign what can be read at all, and say what would
                // have been refused.
                match self.readable(request) {
                    Some(message) => {
                        (self.log)(&format!("zyn-custodian: observe mode — would refuse, signing anyway: {e}"));
                        Ok(Admission { message, note: vec![0xff] })
                    }
                    None => {
                        (self.log)(&e);
                        Err(e)
                    }
                }
            }
            Err(e) => {
                (self.log)(&e);
                Err(e)
            }
        }
    }

    fn record(&mut self, a: &Admission, now: u64) -> Result<(), String> {
        let Some(kind) = a.note.first().and_then(|b| Kind::from(*b)) else {
            // Observe mode signed something it would refuse: nothing to record.
            return Ok(());
        };
        let key: [u8; 32] = a.note.get(1..33).and_then(|k| k.try_into().ok()).ok_or_else(|| refused("a damaged admission"))?;
        // Again, against the ledger as it is now.
        if kind == Kind::Register {
            // A record, written whole (tmp, fsync, rename) before release.
            zyn_custody::shares::write_private_atomic(&self.registered, now.to_string().as_bytes())
                .map_err(|e| {
                    let e = refused(format!("the registration could not be recorded, so no share is released: {e}"));
                    (self.log)(&e);
                    e
                })?;
        }
        if kind == Kind::Item {
            let n = self.ledger.sums(now, Some(&self.entry(&kind, key, now, false))).outflow;
            if n > self.max_items_day {
                let e = refused(format!("{} item transfers in 24 hours is over the cap of {}", n, self.max_items_day));
                (self.log)(&e);
                return Err(e);
            }
        }
        let approved = kind == Kind::Approved || kind == Kind::Vote;
        self.ledger.record(self.entry(&kind, key, now, approved)).map_err(|e| {
            let e = refused(format!("it could not be recorded, so no share is released: {e}"));
            (self.log)(&e);
            e
        })?;
        if kind == Kind::Approved {
            let digest = approval_digest(&a.message);
            self.approvals.consume(&digest).map_err(|e| {
                let e = refused(format!("the approval could not be consumed: {e}"));
                (self.log)(&e);
                e
            })?;
        }
        (self.log)(&format!("zyn-custodian: signed a treasury request ({})", match kind {
            Kind::Item => "an item transfer",
            Kind::Vote => "a team vote",
            Kind::Register => "registering the viewing key",
            Kind::Approved => "approved",
        }));
        Ok(())
    }
}

impl TreasuryPolicy {
    /// The payload of a request that decodes, whatever its intent.
    fn readable(&self, request: &[u8]) -> Option<Vec<u8>> {
        let Parsed { vm, chain, valid_until, intent, .. } = parse(request).ok()?;
        if chain != self.chain {
            return None;
        }
        match vm {
            Vm::Object => {
                let op = <ObjectVm as MicrochainVm>::decode_intent(&mut Decoder::new(intent))?;
                (<ObjectVm as MicrochainVm>::encode_intent(&op) == intent).then(|| object_request(chain, valid_until, &op, &[]).1)
            }
            Vm::Swap => {
                let i = <SwapState as MicrochainVm>::decode_intent(&mut Decoder::new(intent))?;
                (<SwapState as MicrochainVm>::encode_intent(&i) == intent).then(|| swap_request(chain, valid_until, &i, &[]).1)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zyn_custody::spend_policy::Blind;

    const CHAIN: u32 = 26460;
    const NOW: u64 = 1_790_000_000;
    const TREASURY: [u8; 32] = [1; 32];
    const COLLECTION: [u8; 32] = [7; 32];

    type Logged = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    fn tmp(n: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("zyn-treasury-{n}-{}-{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn replica() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[77; 32])
    }

    /// The replicas' view: epoch 100, attested now.
    fn att(epoch: u64, at: u64) -> Vec<Vec<u8>> {
        vec![zyn_custody::exit_evidence::Attestation::sign(CHAIN, epoch, [1; 32], [2; 32], true, at, vec![], &replica()).encode()]
    }

    fn trust() -> zyn_custody::exit_evidence::Trust {
        zyn_custody::exit_evidence::Trust {
            keys: vec![replica().verifying_key().to_bytes()],
            quorum: 1,
            max_age: 365 * 86_400,
            require_zcash: true,
            local: Vec::new(),
        }
    }

    fn policy_in(dir: &std::path::Path, mode: Mode, max_items: u64, now: u64) -> (TreasuryPolicy, Logged) {
        let logged: Logged = Default::default();
        let l = logged.clone();
        let ledger = Ledger::open(&dir.join("treasury.jsonl"), true, now).unwrap();
        let p = TreasuryPolicy::new(mode, CHAIN, TREASURY, vec![COLLECTION], 400, max_items, ledger, dir, trust(), 1_000, Box::new(move |s: &str| l.lock().unwrap().push(s.into())));
        (p, logged)
    }

    fn policy(mode: Mode, max_items: u64) -> (TreasuryPolicy, Logged, std::path::PathBuf) {
        let dir = tmp("p");
        let (p, l) = policy_in(&dir, mode, max_items, NOW);
        (p, l, dir)
    }

    fn sreq(valid_until: u64, i: &Intent) -> (Vec<u8>, Vec<u8>) {
        swap_request(CHAIN, valid_until, i, &att(100, NOW))
    }

    fn oreq(valid_until: u64, op: &Op) -> (Vec<u8>, Vec<u8>) {
        object_request(CHAIN, valid_until, op, &att(100, NOW))
    }

    fn item(serial: u32, to: u8) -> Intent {
        Intent::Transfer {
            from: TREASURY,
            to: [to; 32],
            asset: zyn_vm::item_address(zyn_vm::derive::ADDRESS_SCOPE_V1, &COLLECTION, serial),
            amount: swapvm::fixed::Fixed::ONE,
        }
    }

    fn sign(p: &mut TreasuryPolicy, req: &[u8], now: u64) -> Result<Vec<u8>, String> {
        let a = p.admit(req, now)?;
        p.record(&a, now)?;
        Ok(a.message)
    }

    #[test]
    fn the_custodian_computes_the_payload_the_chain_verifies() {
        let (mut p, _, _) = policy(Mode::Enforce, 10);
        let i = item(3, 9);
        let (req, msg) = sreq(140, &i);
        assert_eq!(msg, crate::treasury::payload(CHAIN, 40, &i).1, "the same payload zyn-claim signs");
        assert_eq!(sign(&mut p, &req, NOW).unwrap(), msg);
        let vote = Op::TeamVote { team: TREASURY, program: zyn_vm::program::dao(), collection: COLLECTION, proposal: 4, choice: objectvm::dao::NO };
        let (req, msg) = oreq(99, &vote);
        let auth = Authorization { chain_id: CHAIN, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: 99 };
        assert_eq!(msg, signing_payload::<ObjectVm>(&auth, &vote));
        assert_eq!(sign(&mut p, &req, NOW).unwrap(), msg);
    }

    #[test]
    fn treasury_item_transfers_stop_at_the_daily_cap() {
        let (mut p, logged, _) = policy(Mode::Enforce, 3);
        for s in 0..3 {
            sign(&mut p, &sreq(140, &item(s, 9)).0, NOW + u64::from(s)).unwrap();
        }
        // A retry of a transfer already signed counts once…
        sign(&mut p, &sreq(140, &item(0, 9)).0, NOW + 5).unwrap();
        // …a fourth item does not fit.
        let e = sign(&mut p, &sreq(140, &item(3, 9)).0, NOW + 6).unwrap_err();
        assert!(e.contains("over the cap"), "{e}");
        assert!(logged.lock().unwrap().iter().any(|l| l.starts_with("zyn-custodian: refused a treasury request:")));
        // A day later it does.
        sign(&mut p, &sreq(140, &item(3, 9)).0, NOW + 86_401).unwrap();
    }

    #[test]
    fn treasury_custodian_refuses_an_op_outside_its_list() {
        let (mut p, _, dir) = policy(Mode::Enforce, 10);
        // A fungible transfer out of the treasury.
        let coins = Intent::Transfer { from: TREASURY, to: [9; 32], asset: swapvm::types::XZEC, amount: swapvm::fixed::Fixed(5 * swapvm::fixed::Fixed::ONE.0) };
        let (req, msg) = sreq(140, &coins);
        let e = sign(&mut p, &req, NOW).unwrap_err();
        assert!(e.contains("outside the treasury's list") && e.contains("approval digest"), "{e}");
        // An item of a collection not listed; two of an item; another team's vote.
        let other = Intent::Transfer { from: TREASURY, to: [9; 32], asset: zyn_vm::item_address(zyn_vm::derive::ADDRESS_SCOPE_V1, &[8; 32], 1), amount: swapvm::fixed::Fixed::ONE };
        assert!(sign(&mut p, &sreq(140, &other).0, NOW).is_err());
        let two = match item(1, 9) {
            Intent::Transfer { from, to, asset, .. } => Intent::Transfer { from, to, asset, amount: swapvm::fixed::Fixed(2 * swapvm::fixed::Fixed::ONE.0) },
            _ => unreachable!(),
        };
        assert!(sign(&mut p, &sreq(140, &two).0, NOW).is_err());
        let theirs = Op::TeamVote { team: [2; 32], program: zyn_vm::program::dao(), collection: COLLECTION, proposal: 4, choice: 1 };
        assert!(sign(&mut p, &oreq(99, &theirs).0, NOW).is_err());
        // With an approval for exactly that payload it signs, once.
        Approvals::new(dir.join("approvals")).approve(&approval_digest(&msg), 1, NOW).unwrap();
        assert_eq!(sign(&mut p, &req, NOW + 1).unwrap(), msg);
        assert!(sign(&mut p, &req, NOW + 2).is_err(), "the approval was used");
    }

    #[test]
    fn only_the_pinned_viewing_key_is_registered_and_again_changes_nothing() {
        let dir = tmp("pinned");
        let (p, _) = policy_in(&dir, Mode::Enforce, 10, NOW);
        let mut p = p.with_viewing_key(Some([5; 32]));
        let reg = Op::Register { account: TREASURY, program: zyn_vm::program::register_viewing_key(), viewing: [5; 32] };
        sign(&mut p, &oreq(99, &reg).0, NOW).unwrap();
        // The same key again (a retry, or another custodian's pair): harmless.
        sign(&mut p, &oreq(99, &reg).0, NOW + 1).unwrap();
        let again = Op::Register { account: TREASURY, program: zyn_vm::program::register_viewing_key(), viewing: [6; 32] };
        let (req, msg) = oreq(99, &again);
        let e = sign(&mut p, &req, NOW + 2).unwrap_err();
        assert!(e.contains(ENV_VIEWING_KEY), "{e}");
        // Not even an approval moves it: the pin is the setting.
        Approvals::new(dir.join("approvals")).approve(&approval_digest(&msg), 1, NOW).unwrap();
        assert!(sign(&mut p, &req, NOW + 3).is_err());
        // The record was written whole.
        assert!(dir.join("treasury.registered").exists());
        assert!(!dir.join(".treasury.registered.tmp").exists());
    }

    #[test]
    fn without_a_pinned_key_a_registration_needs_an_approval() {
        let (mut p, _, dir) = policy(Mode::Enforce, 10);
        let reg = Op::Register { account: TREASURY, program: zyn_vm::program::register_viewing_key(), viewing: [5; 32] };
        let (req, msg) = oreq(99, &reg);
        let e = sign(&mut p, &req, NOW).unwrap_err();
        assert!(e.contains("outside the treasury's list") && e.contains("which is not set"), "{e}");
        Approvals::new(dir.join("approvals")).approve(&approval_digest(&msg), 1, NOW).unwrap();
        assert!(sign(&mut p, &req, NOW + 1).is_ok());
    }

    #[test]
    fn a_yes_team_vote_needs_an_approval_and_a_no_does_not() {
        let (mut p, _, dir) = policy(Mode::Enforce, 10);
        let vote = |choice| Op::TeamVote { team: TREASURY, program: zyn_vm::program::dao(), collection: COLLECTION, proposal: 4, choice };
        assert!(sign(&mut p, &oreq(99, &vote(objectvm::dao::NO)).0, NOW).is_ok());
        let (req, msg) = oreq(99, &vote(objectvm::dao::YES));
        assert!(sign(&mut p, &req, NOW).unwrap_err().contains("outside the treasury's list"));
        Approvals::new(dir.join("approvals")).approve(&approval_digest(&msg), 1, NOW).unwrap();
        assert!(sign(&mut p, &req, NOW + 1).is_ok());
    }

    #[test]
    fn a_signature_cannot_outlive_the_custodians_view_of_the_epoch() {
        let (mut p, _, _) = policy(Mode::Enforce, 10);
        // Within the window past the attested epoch 100.
        assert!(sign(&mut p, &sreq(1_100, &item(1, 9)).0, NOW).is_ok());
        // Past it.
        let e = sign(&mut p, &sreq(1_101, &item(2, 9)).0, NOW).unwrap_err();
        assert!(e.contains("more than 1000 epochs past the attested epoch 100"), "{e}");
        assert!(sign(&mut p, &swap_request(CHAIN, u64::MAX, &item(2, 9), &att(100, NOW)).0, NOW).is_err());
        // No view at all: refused.
        let e = sign(&mut p, &swap_request(CHAIN, 140, &item(2, 9), &[]).0, NOW).unwrap_err();
        assert!(e.contains("no view of the current epoch"), "{e}");
        // A stale or untrusted view is no view.
        let stranger = zyn_custody::exit_evidence::Attestation::sign(CHAIN, 100, [1; 32], [2; 32], true, NOW, vec![], &ed25519_dalek::SigningKey::from_bytes(&[3; 32])).encode();
        assert!(sign(&mut p, &swap_request(CHAIN, 140, &item(2, 9), &[stranger]).0, NOW).is_err());
    }

    #[test]
    fn one_intent_under_different_validities_counts_each_time() {
        // Security review: keyed on the intent alone, several signatures of
        // one intent counted once.
        let (mut p, _, _) = policy(Mode::Enforce, 2);
        sign(&mut p, &sreq(140, &item(1, 9)).0, NOW).unwrap();
        sign(&mut p, &sreq(141, &item(1, 9)).0, NOW).unwrap();
        assert!(sign(&mut p, &sreq(142, &item(1, 9)).0, NOW).unwrap_err().contains("over the cap"));
        // The same payload again (a retry) is the same signature: once.
        sign(&mut p, &sreq(141, &item(1, 9)).0, NOW).unwrap();
    }

    #[test]
    fn malformed_or_foreign_requests_are_refused_without_panicking() {
        let (mut p, _, _) = policy(Mode::Enforce, 10);
        let (req, _) = sreq(140, &item(1, 9));
        for n in 0..req.len() {
            assert!(p.admit(&req[..n], NOW).is_err());
        }
        assert!(p.admit(&swap_request(212, 140, &item(1, 9), &att(100, NOW)).0, NOW).unwrap_err().contains("chain 212"));
        let mut junk = req.clone();
        junk.push(0);
        assert!(p.admit(&junk, NOW).is_err());
        // An intent that decodes but is not canonical: extra bytes inside.
        let mut body = <SwapState as MicrochainVm>::encode_intent(&item(1, 9));
        body.push(0);
        assert!(p.admit(&encode_request(Vm::Swap, CHAIN, 140, &body, &att(100, NOW)), NOW).is_err());
        for _ in 0..300 {
            let n = rand::random::<usize>() % 200;
            let mut b = REQUEST_DOMAIN.to_vec();
            b.extend((0..n).map(|_| rand::random::<u8>()));
            let _ = p.admit(&b, NOW);
        }
    }

    #[test]
    fn observe_mode_signs_and_logs_a_would_refuse() {
        let (mut p, logged, _) = policy(Mode::Observe, 0);
        let (req, msg) = sreq(140, &item(1, 9));
        assert_eq!(sign(&mut p, &req, NOW).unwrap(), msg);
        assert!(logged.lock().unwrap().iter().any(|l| l.contains("observe mode — would refuse")));
        assert!(p.admit(b"junk", NOW).is_err(), "nothing readable is signed");
    }

    #[test]
    fn a_treasury_share_signs_only_what_its_policy_computed() {
        use zyn_custody::custodian::solana::Participant;
        let keys: Vec<_> = zyn_custody::solana::custody::ceremony(2, 3, &mut rand::rngs::OsRng).unwrap().into_values().collect();
        let (pol, _, _) = policy(Mode::Enforce, 10);
        let mut part = Participant::with_policy(keys[0].clone(), Some(Box::new(pol)), Blind::Refuse);
        // A blind request is refused.
        assert!(part.round1(1, b"any payload".to_vec(), NOW, &mut rand::rngs::OsRng).is_err());
        // A request: round two must be over the computed payload.
        let (req, msg) = sreq(140, &item(1, 9));
        let c = part.policy_round1(2, &req, NOW, &mut rand::rngs::OsRng).unwrap();
        let mut others = std::collections::BTreeMap::new();
        others.insert(*keys[0].key_package.identifier(), c);
        let mut p2 = Participant::new(keys[1].clone());
        others.insert(*keys[1].key_package.identifier(), p2.round1(2, b"another payload".to_vec(), NOW, &mut rand::rngs::OsRng).unwrap());
        let wrong = zyn_custody::frost_core::SigningPackage::<zyn_custody::ceremony::Solana>::new(others.clone(), b"another payload");
        assert!(part.round2_at(2, &wrong, NOW).is_err());
        let c = part.policy_round1(3, &req, NOW, &mut rand::rngs::OsRng).unwrap();
        others.insert(*keys[0].key_package.identifier(), c);
        let right = zyn_custody::frost_core::SigningPackage::<zyn_custody::ceremony::Solana>::new(others, &msg);
        assert!(part.round2_at(3, &right, NOW).is_ok());
    }

    /// PoC E (review M3), now a regression test: a custodian that has signed
    /// no registration (a fresh policy, or the one left out of the first
    /// pair) refuses a Register naming any key but the pinned one.
    #[test]
    fn poc_a_fresh_custodian_signs_a_registration_of_any_viewing_key() {
        let (p, _, _) = policy(Mode::Enforce, 50);
        let mut p = p.with_viewing_key(Some([5; 32]));
        let attacker = Op::Register { account: TREASURY, program: zyn_vm::program::register_viewing_key(), viewing: [0xEE; 32] };
        assert!(sign(&mut p, &oreq(140, &attacker).0, NOW).is_err());
        // With no key pinned it is not signed either, without an approval.
        let (mut q, _, _) = policy(Mode::Enforce, 50);
        assert!(sign(&mut q, &oreq(140, &attacker).0, NOW).is_err());
    }
}
