//! A node that runs the object ledger.
//!
//! `zynzapd` is wired to swapvm across thirteen files, and porting it is not
//! what the object ledger needs to become real — it needs a chain it runs on.
//! This is that: a sequencer, a place to send intents, and state that survives
//! a restart. No bridge, no Solana, no feeds, no launchpad, and deliberately
//! no anchoring — chains 11 and 26460 keep all of that and keep running while
//! this one is free to break (DECISIONS §133).
//!
//! ```text
//!   ZYN_CHAIN_ID       the chain                       (212)
//!   ZYN_DA_MIRRORS     url[|token],… to PUT bundles to (none)
//!   ZYN_BRIDGE_SEED    hex, ≥32 bytes; turns deposits on (off)
//!   ZYN_BRIDGE_FROM_HEIGHT  where the replaced chain stopped; deposits
//!                      below it are not this chain's       (vault birth)
//!   ZYN_ZEC_ASSET      the asset bridged ZEC becomes    (XZEC)
//!   ZYN_EXIT_REVEALS   where exits say to pay           (/etc/zyn/zcash-exit-reveals)
//!   ZYN_SCAN_STEP      blocks per scan step             (25)
//!   ZYN_LISTEN         JSON-RPC, read and write        (127.0.0.1:8399)
//!   ZYN_DATA_DIR       where state is kept             (./object-data)
//!   ZYN_EPOCH_SECS     seal at least this often        (10)
//!   ZYN_ANCHOR_IDLE_SECS  a standalone anchor after this long without
//!                      one; 0 = only on Zcash requests (§164)   (0)
//!   ZYN_MAX_IO         objects per spend               (16)
//! ```
//!
//! # What it does not do, and why that is on purpose
//!
//! It does not anchor. An anchor is a Zcash transaction signed by a threshold
//! of custodians, and giving a development chain the ability to spend from a
//! vault is the wrong trade entirely. Roots here are sealed and served and go
//! no further, which the status output says in as many words so that nobody
//! reads a devnet root as a settled one.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use objectvm::{Limits, ObjectVm, Op};
use zyn::epoch::EpochPolicy;
use zyn::journal::Journal;
use zyn::{Economics, Node};
use zyn_vm::read::Decoder;
use zyn_vm::spec::MicrochainVm;
use zynzapd::anchor::Chain as _;
use zynzapd::lend_view::{lend_markets_json, lend_position_json, quantize, sig_step};

/// Everything the chain needs to reach Zcash. Absent means this is a devnet
/// and says so — a root that reaches no chain is a claim, not a settlement.
struct Anchoring {
    /// Walks the vault's note trees forward. Without it the trees stay at the
    /// height they were seeded and the vault's notes -- which exist on chain
    /// -- are invisible, so every anchor fails with "waiting for a spendable
    /// Ironwood note" while the money is sitting right there.
    scanner: zyn_custody::shielded::Scanner,
    notes: zyn_custody::shielded::PoolStores,
    zebra: zyn_custody::zebra::Zebra,
    confirmations: u64,
    settler: zynzapd::anchor::AnchorSettler<zyn_custody::zebra::Zebra, zynzapd::anchor::ZcashBuilder>,
    da_dir: std::path::PathBuf,
    da_key: Option<[u8; 32]>,
    data_dir: std::path::PathBuf,
    /// `diversifier index -> account`: the deposit addresses that exist.
    ///
    /// Derived, not stored. `deposit_index` is a pure function of the account
    /// id, so every registered account already *has* a deposit address —
    /// this register is just the scanner being told which ones to recognise.
    addresses: std::sync::Arc<Mutex<std::collections::BTreeMap<[u8; 11], zyn_vm::spec::AccountId>>>,
    /// Enough to derive an address, and nothing that can spend.
    keys: zyn_custody::shielded::VaultKeys,
    network: zyn_custody::zebra::Network,
    /// Pays exits out of the vault, when there is somewhere to pay them.
    exits: Option<zynzapd::object_exit::ExitSettler>,
}

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn state_path(dir: &str, chain: u32) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("chain-{}.object-state", chain))
}

/// Holder intents one account may have sequenced in one epoch.
const PER_ACCOUNT_PER_EPOCH: u32 = 12;
/// Searched on every submit, so a map rather than a list a flood of fresh
/// keys would make long (RPC-3).
static ADMITTED: Mutex<(u64, std::collections::BTreeMap<[u8; 32], u32>)> = Mutex::new((0, std::collections::BTreeMap::new()));

/// Count this intent against its signers' share of the epoch; why not, if not.
fn admit(epoch: u64, signers: &[[u8; 32]]) -> Option<&'static str> {
    let mut g = ADMITTED.lock().unwrap();
    if g.0 != epoch {
        *g = (epoch, std::collections::BTreeMap::new());
    }
    if signers.iter().any(|s| g.1.get(s).is_some_and(|n| *n >= PER_ACCOUNT_PER_EPOCH)) {
        return Some("this account has sent its share of this epoch's intents; try again next epoch");
    }
    for s in signers {
        *g.1.entry(*s).or_insert(0) += 1;
    }
    None
}

/// The longest a holder's frame may stay valid, in epochs (RPC-3): six hours
/// at 15-second epochs. Nap signs for 100. A frame valid for ever kept its
/// replay entry for ever, and could be held back and applied at any time.
const MAX_FRAME_WINDOW: u64 = 1_440;

/// Intents per epoch the door takes that cost nothing and leave state behind
/// for good: a registration, or a launch or curve that puts nothing up (RPC-3,
/// VM-5). Fewer than an epoch's 64, so fresh keys alone can never seal an
/// epoch early, and the state they add grows at most this much per epoch.
/// Inclusion, not consensus.
const FREE_PER_EPOCH: u32 = 32;
/// Of those, what one client may take in an epoch, so a single sender cannot
/// spend everyone's budget. A client is the visitor the Nap relay vouches for
/// with `ZYN_RELAY_KEY`, else the connection's address.
const FREE_PER_CLIENT: u32 = 4;
/// Beside the budget, not out of it: an account with a deposit waiting for it
/// registering its first viewing key. That account has money held for it, so
/// a flood of free intents must never keep it from claiming it.
const FIRST_REGISTER_LANE: u32 = 8;

/// One epoch's free intents at one node: in all, by client, and in the lane.
#[derive(Default)]
struct FreeBudget {
    epoch: u64,
    used: u32,
    lane: u32,
    by_client: std::collections::BTreeMap<String, u32>,
}

/// Per node (its directory), so test rigs in one process do not share it.
static FREE_ADMITTED: Mutex<std::collections::BTreeMap<String, FreeBudget>> = Mutex::new(std::collections::BTreeMap::new());

/// Accounts with a deposit held for them until they register, as the bridge
/// pass last recorded them.
static PENDING_ACCOUNTS: Mutex<std::collections::BTreeSet<[u8; 32]>> = Mutex::new(std::collections::BTreeSet::new());

fn costs_nothing(op: &Op) -> bool {
    matches!(op, Op::Register { .. } | Op::CreateLaunch { .. })
        || matches!(op, Op::CreateCurve { inputs, .. } if inputs.is_empty())
        // Where the terms price nothing, a program op that spends no note is
        // free and can still leave state (storage) and burn cycles: it takes
        // a free intent. Where they price cycles, it is refused before it
        // runs ("nothing funds it"), and never reaches this budget's count.
        || matches!(op, Op::Call { inputs, .. } | Op::Deploy { inputs, .. } | Op::FundProgram { inputs, .. } | Op::Upgrade { inputs, .. } | Op::UploadCode { inputs, .. } if inputs.is_empty())
}

/// What a free intent was charged to, so a later refusal can give it back.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FreeCharge {
    /// Not a free intent: nothing was charged.
    Nothing,
    Budget { dir: String, epoch: u64, client: String },
    Lane { dir: String, epoch: u64 },
}

/// Charge a free intent to this epoch's budget, once every other check on it
/// has passed. `first_register` is a Register for an account not yet
/// registered that has a deposit waiting.
fn charge_free(dir: &str, epoch: u64, client: &str, op: &Op, first_register: bool) -> Result<FreeCharge, &'static str> {
    if !costs_nothing(op) {
        return Ok(FreeCharge::Nothing);
    }
    let mut g = FREE_ADMITTED.lock().unwrap();
    let b = g.entry(dir.to_string()).or_default();
    if b.epoch != epoch {
        *b = FreeBudget { epoch, ..FreeBudget::default() };
    }
    if first_register && b.lane < FIRST_REGISTER_LANE {
        b.lane += 1;
        return Ok(FreeCharge::Lane { dir: dir.to_string(), epoch });
    }
    let mine = b.by_client.get(client).copied().unwrap_or(0);
    if mine >= FREE_PER_CLIENT {
        return Err("this client has sent its share of this epoch's registrations and launches; try again next epoch");
    }
    if b.used >= FREE_PER_EPOCH {
        return Err("this epoch has taken all the registrations and launches it can; try again next epoch");
    }
    b.used += 1;
    b.by_client.insert(client.to_string(), mine + 1);
    Ok(FreeCharge::Budget { dir: dir.to_string(), epoch, client: client.to_string() })
}

/// Give back what [`charge_free`] took, for an intent that was then refused.
fn refund_free(charge: &FreeCharge) {
    let mut g = FREE_ADMITTED.lock().unwrap();
    match charge {
        FreeCharge::Nothing => {}
        FreeCharge::Budget { dir, epoch, client } => {
            if let Some(b) = g.get_mut(dir).filter(|b| b.epoch == *epoch) {
                b.used = b.used.saturating_sub(1);
                if let Some(n) = b.by_client.get_mut(client) {
                    *n = n.saturating_sub(1);
                }
            }
        }
        FreeCharge::Lane { dir, epoch } => {
            if let Some(b) = g.get_mut(dir).filter(|b| b.epoch == *epoch) {
                b.lane = b.lane.saturating_sub(1);
            }
        }
    }
}

/// Who a request is from, for the free budget: the visitor the Nap relay
/// names in `x-zyn-client`, when the request carries the relay's key, else
/// the connection's address (an IPv6 address by its /64). `head` is the
/// request's headers, lower-cased.
fn client_of(head: &str, peer: Option<std::net::IpAddr>, relay_key: Option<&str>) -> String {
    let header = |name: &str| {
        head.lines().find_map(|l| l.strip_prefix(name).and_then(|r| r.strip_prefix(':')).map(|v| v.trim().to_string()))
    };
    if let (Some(want), Some(given), Some(client)) = (relay_key, header("x-zyn-relay-key"), header("x-zyn-client")) {
        if !client.is_empty() && client.len() <= 64 && token_matches(&given, &want.to_lowercase()) {
            return format!("relay:{client}");
        }
    }
    match peer {
        Some(std::net::IpAddr::V6(v6)) => {
            let g = v6.segments();
            format!("ip:{:x}:{:x}:{:x}:{:x}::/64", g[0], g[1], g[2], g[3])
        }
        Some(ip) => format!("ip:{ip}"),
        None => "ip:unknown".to_string(),
    }
}

/// The relay's key, from `ZYN_RELAY_KEY`; unset means no relay is trusted.
fn relay_key() -> Option<&'static str> {
    static KEY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    KEY.get_or_init(|| std::env::var("ZYN_RELAY_KEY").ok().filter(|k| !k.trim().is_empty()).map(|k| k.trim().to_string())).as_deref()
}

/// What the holders' door refuses before anything is counted or journalled
/// (inclusion, not consensus: replicas never see these). Each is something
/// the VM applies, or applied before `hardening_from`, that no honest wallet
/// sends and that costs the node or the chain for good.
fn door_refusal(vm: &ObjectVm, op: &Op, expiry: u64) -> Option<&'static str> {
    // C-2: an op added after the hardening build (the witness ops, tags
    // 80–85) is refused here while this chain does not take it, before
    // anything is counted, recorded in the replay index or journalled. A
    // follower still on that build cannot decode such a record, so one in the
    // journal would stop it; and its activation epoch is set only once every
    // follower runs a build that can.
    if let Some(why) = vm.not_yet_active(op) {
        return Some(why);
    }
    // A witnessed spend is signed offline and queued until someone syncs, so
    // its frame runs to its lock's expiry; only once witnesses are active,
    // which the check above holds. It cannot apply twice: its notes are gone
    // once it has. Its replay entry is still kept only for the ordinary
    // window (`replay_until`, C-3).
    if matches!(op, Op::WitnessedSpend { .. }) {
        if expiry > vm.epoch.saturating_add(objectvm::witness::MAX_LOCK_EPOCHS) {
            return Some("a witnessed spend's frame may be valid for at most a lock's 241,920 epochs");
        }
    } else if expiry > vm.epoch.saturating_add(MAX_FRAME_WINDOW) {
        return Some("a frame may be valid for at most 1,440 epochs; sign it again with a nearer expiry");
    }
    // RPC-2: a note's ciphertext is a sealed note, and the published log
    // keeps whatever it is sent.
    if ObjectVm::carries_long_ciphertext(op) {
        return Some("a note's ciphertext is at most 144 bytes");
    }
    match op {
        // RPC-1 / VM-1: no price that the sums over it cannot carry.
        Op::List { price_amount, .. } | Op::PlaceOffer { price_amount, .. } if price_amount.0 > objectvm::MAX_LISTING_PRICE => {
            Some("a listing's price is at most 10^15 whole units")
        }
        // RPC-3: a registration that changes nothing is only an intent.
        Op::Register { account, viewing, .. } if vm.viewing.get(account) == Some(viewing) => {
            Some("that viewing key is already registered for this account")
        }
        _ => None,
    }
}

/// Why the node stopped taking intents, if it has (audit, 6 Oct 2026). A write
/// that failed, or a seal after which the books do not balance, means the
/// next receipt would describe a chain no replica can rebuild — so the node
/// refuses every intent and every seal until an operator fixes the cause and
/// restarts it. Reads keep working.
static HALT: std::sync::OnceLock<Mutex<Option<String>>> = std::sync::OnceLock::new();

fn halt(reason: String) {
    halt_with(reason, true);
}

/// `announce` false when the caller posts the alert itself, synchronously
/// (`stop_for_good`, which exits right after and must not lose the post).
fn halt_with(reason: String, announce: bool) {
    let h = HALT.get_or_init(|| Mutex::new(None));
    let mut g = h.lock().unwrap_or_else(|p| p.into_inner());
    if g.is_none() {
        eprintln!("zyn-object-node: HALTED — {reason}. No intent is accepted and no epoch seals until an operator fixes this and restarts the node.");
        if announce {
            zynzapd::alert::raise("sequencer HALT", &format!("{reason}. No intent is accepted and no epoch seals until an operator fixes this and restarts the node."));
        }
        *g = Some(reason);
    }
}

fn halted() -> Option<String> {
    HALT.get().and_then(|h| h.lock().unwrap().clone())
}

/// Which of the node's shared locks a panicking thread left poisoned, if any:
/// the node, the journal, the published log, and the vault's two note stores
/// the scanner holds while it walks blocks (Rhalt-1).
///
/// A panic while one is held leaves it poisoned, and every later `lock()`
/// then fails: before, each thread that touched it died on its `unwrap()` and
/// the process stayed up doing nothing, so nothing restarted it (RPC-1). The
/// state may be half-applied when that happens, so it is never unpoisoned
/// and carried on with: [`watch_locks`] stops the node for good instead (see
/// [`stop_for_good`]). The real fix is that apply, the handlers and the scan
/// do not panic on what they are sent; this is the guarantee that if one ever
/// does, the node says so and stays stopped where a human can see why.
fn poisoned(node: &Mutex<Node<ObjectVm>>, journal: &Mutex<Journal>, pub_log: &Mutex<Published>, notes: Option<&zyn_custody::shielded::PoolStores>) -> Option<&'static str> {
    if node.is_poisoned() {
        Some("the node lock")
    } else if journal.is_poisoned() {
        Some("the journal lock")
    } else if pub_log.is_poisoned() {
        Some("the published log's lock")
    } else if notes.is_some_and(|n| n.orchard.is_poisoned()) {
        Some("the vault's Orchard note store")
    } else if notes.is_some_and(|n| n.ironwood.is_poisoned()) {
        Some("the vault's Ironwood note store")
    } else {
        None
    }
}

/// Where a stop for good is written down: `chain-<id>.halted`.
fn halt_file(dir: &str, chain: u32) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("chain-{chain}.halted"))
}

/// Record why the node stopped, once: the first reason stays, because it is
/// the one a human needs.
fn write_halt_file(dir: &str, chain: u32, reason: &str, at: Option<(u64, u64)>) -> std::io::Result<()> {
    let path = halt_file(dir, chain);
    if path.exists() {
        return Ok(());
    }
    let at = at.map_or("seq and epoch unknown".to_string(), |(seq, epoch)| format!("at seq {seq}, epoch {epoch}"));
    std::fs::write(&path, format!("{reason} ({at}, unix time {}). Delete this file once the cause is fixed and the journal and state agree again.\n", now_secs()))
}

/// Why an earlier run stopped for good, if it did.
fn halt_file_reason(dir: &str, chain: u32) -> Option<String> {
    std::fs::read_to_string(halt_file(dir, chain)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Stop the node for good, loudly (Rhalt-1, Rhalt-2): no more intents or
/// seals (`halt`), an ALERT line and the `ZYN_ALERT_URL` webhook, and the halt
/// file, which every later start honours until a human deletes it. A restart
/// therefore comes back halted, serving reads from the last saved state,
/// rather than running into the same panic again in a loop.
fn stop_for_good(dir: &str, chain: u32, reason: &str, at: Option<(u64, u64)>) {
    if let Err(e) = write_halt_file(dir, chain, reason, at) {
        eprintln!("zyn-object-node: ALERT could not write {}: {e}", halt_file(dir, chain).display());
    }
    halt_with(reason.to_string(), false);
    eprintln!("zyn-object-node: ALERT chain {chain} stopped: {reason}");
    if let Some(url) = std::env::var("ZYN_ALERT_URL").ok().filter(|u| !u.is_empty()) {
        use zynzapd::alert::Sink as _;
        let mut fields = std::collections::BTreeMap::new();
        fields.insert("chain", chain.to_string());
        fields.insert("halt_file", halt_file(dir, chain).display().to_string());
        zynzapd::alert::Webhook::new(&url).send(&format!("zyn-object-node chain {chain} stopped: {reason}"), &fields);
    }
}

/// Check the shared locks once a second. On a poisoned one: stop for good,
/// then exit, so the service manager restarts the process from its saved
/// state — which the halt file keeps halted, with reads working.
fn watch_locks(node: Arc<Mutex<Node<ObjectVm>>>, journal: Arc<Mutex<Journal>>, pub_log: Arc<Mutex<Published>>, dir: String, chain: u32) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        if let Some(which) = poisoned(&node, &journal, &pub_log, VAULT_NOTES.get()) {
            // Read only, from a lock that may be poisoned: where it stopped.
            let at = {
                let n = node.lock().unwrap_or_else(|p| p.into_inner());
                (n.state().seq(), n.state().epoch)
            };
            stop_for_good(&dir, chain, &format!("a thread panicked while holding {which}"), Some(at));
            eprintln!("zyn-object-node: exiting; the restart comes back halted from the saved state");
            std::process::exit(70);
        }
    });
}

// ---------------------------------------------------------------------------
// The fence: one sequencer per term (§32.8, docs/superpowers/specs/
// 2026-11-08-standby-sequencer-design.md)
// ---------------------------------------------------------------------------

/// What this node knows about who may sequence.
///
/// Off unless `ZYN_FENCE_KEYS` is set: then the node reads the handoffs off
/// its own DA mirrors, stops for good on one naming a later term, and — with
/// the lease on — stops sealing while it cannot confirm that none exists.
struct Fence {
    enabled: bool,
    /// The handoffs this node accepts; `current()` is its own term.
    terms: zynzapd::standby::Terms,
    /// Signs this term's anchors (`ZYN_SEQUENCER_KEY`). None at term 0.
    key: Option<ed25519_dalek::SigningKey>,
    mirrors: Vec<String>,
    quorum: usize,
    lease: zynzapd::standby::Lease,
    /// A promoted node's first seal waits for the previous sequencer's
    /// lease to run out (`chain-<id>.promoted`).
    not_before: u64,
    /// Set once a later term is seen; the halt file makes it permanent.
    fenced: Option<String>,
    /// The last reason a check could not renew the lease, said once.
    last_unknown: Option<String>,
}

static FENCE: std::sync::OnceLock<Mutex<Fence>> = std::sync::OnceLock::new();

/// Why this node may not take intents or seal right now, if it may not.
/// `None` when fencing is off.
fn fence_gate() -> Option<String> {
    let lock = FENCE.get()?;
    // A poisoned fence fails closed (review S-9), never open.
    let Ok(f) = lock.lock() else {
        return Some("the fence state is poisoned (a thread panicked holding it); nothing is taken until a restart".into());
    };
    if !f.enabled {
        return None;
    }
    if let Some(why) = &f.fenced {
        return Some(why.clone());
    }
    if now_secs() < f.not_before {
        return Some(format!(
            "promoted to term {}: waiting until unix time {} for the previous sequencer's lease to run out",
            f.terms.current(),
            f.not_before
        ));
    }
    if !f.lease.held(zynzapd::standby::Stamp::now()) {
        return Some(format!(
            "the fence lease lapsed: fewer than {} DA mirror(s) confirmed in the last {} s that no later term exists",
            f.quorum, f.lease.secs
        ));
    }
    None
}

/// `term` and `fence` for the status document.
fn fence_status() -> (u64, String) {
    match FENCE.get().and_then(|f| f.lock().ok()) {
        None => (0, "off".into()),
        Some(f) if !f.enabled => (f.terms.current(), "off".into()),
        Some(f) => {
            let state = if f.fenced.is_some() {
                "fenced".to_string()
            } else if now_secs() < f.not_before {
                "waiting".to_string()
            } else if f.lease.held(zynzapd::standby::Stamp::now()) {
                "held".to_string()
            } else {
                "lapsed".to_string()
            };
            (f.terms.current(), state)
        }
    }
}

/// Read the fence configuration and this data directory's handoffs. Exits on
/// a configuration that cannot be right: a fence that is silently not there
/// is the failure this exists to prevent.
fn fence_setup(dir: &str, chain: u32) {
    let fail = |why: String| -> ! {
        eprintln!("zyn-object-node: {why}; refusing to start");
        std::process::exit(2);
    };
    let keys = zynzapd::standby::parse_keys(&env("ZYN_FENCE_KEYS", "")).unwrap_or_else(|e| fail(format!("ZYN_FENCE_KEYS: {e}")));
    let local = zynzapd::standby::local_terms_dir(std::path::Path::new(dir), chain);
    let has_local = std::fs::read_dir(&local).map(|mut d| d.next().is_some()).unwrap_or(false);
    let key = std::env::var("ZYN_SEQUENCER_KEY")
        .ok()
        .filter(|p| !p.is_empty())
        .map(|p| zynzapd::standby::load_key_file(std::path::Path::new(&p)).unwrap_or_else(|e| fail(format!("ZYN_SEQUENCER_KEY: {e}"))));
    let mut terms = zynzapd::standby::Terms::new(chain, keys.clone());
    if keys.is_empty() {
        if std::env::var(zynzapd::standby::TERM_PIN_ENV).is_ok_and(|v| !v.trim().is_empty()) {
            fail("ZYN_FENCE_TERM is set and ZYN_FENCE_KEYS is not".into());
        }
        if has_local || key.is_some() {
            fail(format!("{} holds sequencer handoffs or ZYN_SEQUENCER_KEY is set, and ZYN_FENCE_KEYS is not", local.display()));
        }
        eprintln!("zyn-object-node: fencing OFF (no ZYN_FENCE_KEYS) — nothing stops a second sequencer of this chain");
        let _ = FENCE.set(Mutex::new(Fence {
            enabled: false,
            terms,
            key: None,
            mirrors: Vec::new(),
            quorum: 0,
            lease: zynzapd::standby::Lease::new(0),
            not_before: 0,
            fenced: None,
            last_unknown: None,
        }));
        return;
    }
    terms.load_dir(&local).unwrap_or_else(|e| fail(format!("the handoffs in {}: {e}", local.display())));
    let pin = zynzapd::standby::TermPin::from_env().unwrap_or_else(|e| fail(e));
    // This node's term is the latest handoff to its own key; 0 without one.
    let own = match &key {
        Some(k) => {
            let pk = k.verifying_key().to_bytes();
            match terms.handoffs().iter().rev().find(|h| h.sequencer == pk) {
                Some(h) => h.term,
                None if terms.current() == 0 => 0,
                None => fail(format!("ZYN_SEQUENCER_KEY ({}) is not the sequencer of any term in {}", zynzapd::standby::hex(&pk), local.display())),
            }
        }
        None => 0,
    };
    // The pin is the operator's word on the latest term, independent of the
    // mirrors: a node below it is retired, whatever the mirrors serve.
    if let Some(p) = pin {
        if p.term > own {
            fail(format!(
                "ZYN_FENCE_TERM names term {} and this data directory sequences term {own}: this sequencer is retired",
                p.term
            ));
        }
        p.check(&terms).unwrap_or_else(|e| fail(e));
    }
    let mirrors: Vec<String> = zynzapd::publish::parse_mirrors(&env("ZYN_DA_MIRRORS", "")).into_iter().map(|m| m.url).collect();
    if mirrors.is_empty() {
        fail("fencing (ZYN_FENCE_KEYS) reads the handoffs off the DA mirrors, and ZYN_DA_MIRRORS is empty".into());
    }
    let quorum: usize = env("ZYN_FENCE_QUORUM", &mirrors.len().to_string()).parse().unwrap_or_else(|_| fail("ZYN_FENCE_QUORUM is not a number".into()));
    if quorum == 0 || quorum > mirrors.len() {
        fail(format!("ZYN_FENCE_QUORUM must be between 1 and the {} mirror(s)", mirrors.len()));
    }
    let lease_secs: u64 = env("ZYN_FENCE_LEASE_SECS", "120").parse().unwrap_or_else(|_| fail("ZYN_FENCE_LEASE_SECS is not a number".into()));
    // Review S-8: a promotion waits out the cap, not this node's setting, so
    // a lease above it would let two sequencers seal.
    let cap = zynzapd::standby::max_lease(chain).unwrap_or_else(|e| fail(e));
    if lease_secs > cap {
        fail(format!("ZYN_FENCE_LEASE_SECS is {lease_secs}, above the {cap} s a promotion waits out ({}); lower it", zynzapd::standby::ENV_MAX_LEASE));
    }
    let not_before = zynzapd::standby::promoted_not_before(std::path::Path::new(dir), chain).unwrap_or(0);
    let mut fenced = None;
    let mut own_terms = zynzapd::standby::Terms::new(chain, keys);
    for h in terms.handoffs().iter().take(own as usize) {
        let _ = own_terms.accept(*h);
    }
    if let Some(later) = terms.handoff(own + 1) {
        fenced = Some(fence_reason(later));
    }
    eprintln!(
        "zyn-object-node: fencing ON — term {own}{}, handoffs read from {} mirror(s) (quorum {quorum}), lease {}",
        if key.is_some() && own > 0 { ", anchors signed with ZYN_SEQUENCER_KEY" } else { "" },
        mirrors.len(),
        if lease_secs == 0 { "off".to_string() } else { format!("{lease_secs} s") },
    );
    if not_before > now_secs() {
        eprintln!(
            "zyn-object-node: promoted to term {own}: no intent is taken and nothing seals for {} s, while the previous sequencer's lease runs out",
            not_before - now_secs()
        );
    }
    let _ = FENCE.set(Mutex::new(Fence {
        enabled: true,
        terms: own_terms,
        key: if own > 0 { key } else { None },
        mirrors,
        quorum,
        lease: zynzapd::standby::Lease::new(lease_secs),
        not_before,
        fenced: fenced.clone(),
        last_unknown: None,
    }));
    if let Some(why) = fenced {
        stop_for_good(dir, chain, &why, None);
    }
}

fn fence_reason(h: &zynzapd::standby::Handoff) -> String {
    format!(
        "fenced: term {} (sequencer key {}) took over this chain from epoch {}; this sequencer is retired and must not seal again",
        h.term,
        zynzapd::standby::hex(&h.sequencer),
        h.from_epoch
    )
}

/// One look at the mirrors: renew the lease, or stop for good on a later
/// term. Returns whether this node is fenced.
fn fence_check(agent: &ureq::Agent, dir: &str, chain: u32, at: Option<(u64, u64)>) -> bool {
    let Some(lock) = FENCE.get() else { return false };
    let (terms, mirrors, quorum) = match lock.lock() {
        Ok(f) if f.enabled && f.fenced.is_none() => (f.terms.clone(), f.mirrors.clone(), f.quorum),
        Ok(f) => return f.fenced.is_some(),
        Err(_) => return false,
    };
    let started = zynzapd::standby::Stamp::now();
    let answers = zynzapd::standby::ask_mirrors(agent, &mirrors, &zynzapd::standby::terms_rel(chain, terms.current() + 1));
    let view = zynzapd::standby::judge(&terms, &answers, quorum);
    let Ok(mut f) = lock.lock() else { return false };
    match view {
        zynzapd::standby::FenceView::Clear => {
            f.lease.renew(started);
            if f.last_unknown.take().is_some() {
                eprintln!("zyn-object-node: fence check clear again; the lease is renewed");
            }
            false
        }
        zynzapd::standby::FenceView::Unknown(why) => {
            if f.last_unknown.as_deref() != Some(why.as_str()) {
                eprintln!("zyn-object-node: fence check could not renew the lease: {why}");
                f.last_unknown = Some(why);
            }
            false
        }
        zynzapd::standby::FenceView::Fenced(h) => {
            let why = fence_reason(&h);
            f.fenced = Some(why.clone());
            drop(f);
            // Kept beside the state, so the record of who took over survives
            // as long as the halt file it caused.
            let local = zynzapd::standby::local_terms_dir(std::path::Path::new(dir), chain);
            let _ = std::fs::create_dir_all(&local).and_then(|_| std::fs::write(local.join(format!("term-{}.bin", h.term)), h.encode()));
            stop_for_good(dir, chain, &why, at);
            true
        }
    }
}

/// The signature beside an anchor this node publishes, when it has a term.
fn term_sig_file(chain: u32, anchor: &zyn::anchor::Anchor) -> Option<(String, Vec<u8>)> {
    let f = FENCE.get()?.lock().ok()?;
    let key = f.key.as_ref()?;
    let sig = zynzapd::standby::TermSig::sign(chain, f.terms.current(), anchor.id(), key);
    Some((zynzapd::standby::term_sig_rel(chain, anchor.checkpoint.epoch), sig.encode()))
}

/// Write the term signature beside a bundle just written and put it in the
/// files to push, ahead of the index: a follower that finds the index line
/// must be able to find the signature.
fn sign_bundle(da_dir: &std::path::Path, chain: u32, anchor: &zyn::anchor::Anchor, files: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    let Some((rel, bytes)) = term_sig_file(chain, anchor) else { return Ok(()) };
    let path = da_dir.join(&rel);
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let at = files.iter().position(|(r, _)| r == &zynzapd::publish::index_rel(chain)).unwrap_or(files.len());
    files.insert(at, (rel, bytes));
    Ok(())
}

/// After a seal: the books must balance, or the node stops.
fn check_books(vm: &ObjectVm) {
    if let Err(e) = vm.conserved() {
        halt(format!("conservation failed after sealing epoch {}: {e}", vm.epoch));
    }
    if let Err(e) = vm.reconciled() {
        halt(format!("reconciliation failed after sealing epoch {}: {e}", vm.epoch));
    }
}

/// Save the whole state under a temporary name and rename it into place.
///
/// A half-written state file is worse than none: the node would come back
/// believing a prefix of itself. Rename is atomic on the filesystems this
/// runs on, so a crash leaves either the old state or the new one.
fn save(dir: &str, chain: u32, vm: &ObjectVm) {
    // Halted, the state on disk stays the last one the journal agrees with:
    // the restart replays the journal from there (`replay_journal_tail`).
    // On 21 Nov 2026 testnet's node saved, while halted, a state holding an
    // intent its journal had refused, and the two disagreed at seq 766,487.
    if halted().is_some() {
        return;
    }
    let path = state_path(dir, chain);
    let tmp = zynzapd::object_exit::temp_beside(&path);
    // Synced before the rename, so a crash cannot leave the new name on
    // contents that never reached the disk.
    let wrote = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&vm.encode())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    if let Err(e) = wrote {
        halt(format!("could not save state at seq {}: {e}", vm.seq));
    }
}

/// What anchoring needs to survive a restart: the lineage, the sealed epochs
/// waiting on an anchor, the signatures gathered and the proposal in flight.
/// Without them a restart while an anchor is on its way leaves the node unable
/// to accept it when Zcash confirms, and anchoring stops (§157.15).
fn save_anchoring(dir: &std::path::Path, n: &Node<ObjectVm>) {
    let Ok(store) = zyn::store::FileStore::new(dir) else {
        eprintln!("zyn-object-node: cannot open the anchoring store");
        return;
    };
    let chain = n.state().chain_id();
    let saved = store
        .save_ledger(n.ledger())
        .and_then(|_| store.save_certificates(chain, n.pending_certificates()))
        .and_then(|_| store.save_pending(chain, n.pending()))
        .and_then(|_| match n.proposal() {
            Some((a, covered)) => store.save_proposal(chain, &a, covered),
            None => store.clear_proposal(chain),
        });
    if let Err(e) = saved {
        eprintln!("zyn-object-node: anchoring save failed: {e:?}");
    }
}

/// The other half of [`save_anchoring`], for a node just resumed from `vm`.
fn restore_anchoring(dir: &str, chain: u32, vm: ObjectVm, policy: EpochPolicy, now: u64) -> Node<ObjectVm> {
    let fail = |what: &str| -> ! {
        eprintln!("zyn-object-node: {what}");
        std::process::exit(1);
    };
    let store = zyn::store::FileStore::new(dir).unwrap_or_else(|e| fail(&format!("cannot open the anchoring store: {e:?}")));
    let ledger = store
        .load_ledger(chain)
        .unwrap_or_else(|e| fail(&format!("the anchor ledger on disk is unreadable: {e:?}")))
        .unwrap_or_else(|| zyn::anchor::Ledger::new(chain));
    if let Some(last) = ledger.last() {
        // A sealed epoch N leaves the state in epoch N+1.
        if last.checkpoint.epoch >= vm.epoch {
            fail(&format!(
                "the saved state (epoch {}) is older than the last anchor (epoch {}) — a stale state file; refusing to re-anchor settled history",
                vm.epoch, last.checkpoint.epoch
            ));
        }
    }
    let mut node = Node::resume_with_ledger(vm, policy, Economics::flat(1), ledger, now);
    let pending = store
        .load_pending::<ObjectVm>(chain)
        .unwrap_or_else(|e| fail(&format!("the pending epochs on disk are unreadable: {e:?}")));
    if !pending.is_empty() {
        eprintln!("zyn-object-node: {} sealed epoch(s) waiting on an anchor, restored from disk", pending.len());
    }
    node.restore_pending(pending);
    for c in store.load_certificates(chain) {
        node.submit_certificate(c);
    }
    match store.load_proposal(chain) {
        Ok(Some((a, covered))) => match node.restore_proposal(a, covered) {
            Ok(()) => eprintln!("zyn-object-node: anchor proposal for epoch {} restored; waiting for Zcash to confirm it", a.checkpoint.epoch),
            // The settler still finds it by id among the pending epochs, or
            // says plainly that it cannot.
            Err(e) => eprintln!("zyn-object-node: the anchor proposal on disk (epoch {}) cannot be restored: {e}", a.checkpoint.epoch),
        },
        Ok(None) => {}
        Err(e) => fail(&format!("the proposal on disk is unreadable: {e:?}")),
    }
    node
}

fn published_path(dir: &str, chain: u32) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("chain-{}.published", chain))
}

/// One record per line: `o commitment epk ciphertext` or `n nullifier`. A
/// text format on purpose — this is the file a wallet author debugs against,
/// and being able to read it with `cat` is worth more than the bytes it costs.
fn save_published(dir: &str, chain: u32, p: &Published) {
    let out = zynzapd::published_log::encode(&p.outputs, &p.nullifiers);
    let path = published_path(dir, chain);
    let tmp = zynzapd::object_exit::temp_beside(&path);
    if std::fs::write(&tmp, out)
        .and_then(|_| std::fs::rename(&tmp, &path))
        .is_err()
    {
        eprintln!("zyn-object-node: could not save the published log");
    }
}

fn load_published(dir: &str, chain: u32) -> Published {
    let mut p = Published::default();
    let Ok(text) = std::fs::read_to_string(published_path(dir, chain)) else {
        return p;
    };
    for line in text.lines() {
        let mut f = line.split_whitespace();
        match (f.next(), f.next(), f.next(), f.next()) {
            (Some("o"), Some(c), Some(e), Some(x)) => {
                p.outputs.push((c.into(), e.into(), x.into()))
            }
            (Some("n"), Some(n), None, None) => p.nullifiers.push(n.into()),
            _ => {} // a damaged line loses one record, not the file
        }
    }
    p
}

fn load(dir: &str, chain: u32) -> Option<ObjectVm> {
    let path = state_path(dir, chain);
    let bytes = std::fs::read(&path).ok()?;
    // A state file that exists and does not read is never "no chain yet":
    // starting over would begin a new genesis beside a history that exists
    // (a binary older than the state's format does exactly this). Stop.
    let Some(vm) = ObjectVm::decode(&bytes) else {
        eprintln!("zyn-object-node: {} does not decode — a binary older than the state's format, or a damaged file. Refusing to start a new chain over it.", path.display());
        std::process::exit(1);
    };
    // A state file from another chain is not a state file for this one, and
    // continuing from it would produce a chain whose history never happened.
    if vm.chain_id != chain {
        eprintln!("zyn-object-node: {} is chain {}, not {chain}. Refusing to start.", path.display(), vm.chain_id);
        std::process::exit(1);
    }
    Some(vm)
}

/// The saved state is written after the journal, so a crash or a full disk
/// between the two leaves the journal one or two records ahead (testnet, 17
/// Nov 2026: seq 766,487 journalled, the state not saved). Apply those records
/// before anything new is sequenced, exactly as a replica would. A seal in
/// that tail, a journal behind the state, or a record that does not decode
/// stops the node: those need an operator, not a guess.
fn replay_journal_tail(mut vm: ObjectVm, dir: &str, chain: u32) -> Result<(ObjectVm, usize), String> {
    let jdir = zyn::journal::dir_for(dir, chain);
    // Nothing may be journalled beyond the epoch the state is in.
    if let Ok(entries) = std::fs::read_dir(&jdir) {
        for e in entries.flatten() {
            let name = e.file_name();
            let later = name
                .to_str()
                .and_then(|n| n.strip_prefix("epoch-")?.strip_suffix(".intents")?.parse::<u64>().ok())
                .is_some_and(|n| n > vm.epoch);
            if later {
                return Err(format!("the journal holds {} but the saved state is in epoch {}", name.to_string_lossy(), vm.epoch));
            }
        }
    }
    let path = zyn::journal::epoch_path(dir, chain, vm.epoch);
    let Ok(raw) = std::fs::read(&path) else {
        return Ok((vm, 0)); // nothing journalled in this epoch yet
    };
    let file = zyn::journal::read_epoch(&raw).map_err(|e| format!("{} does not read: {e:?}", path.display()))?;
    if let Some((last, _)) = file.records.last() {
        if *last < vm.seq {
            return Err(format!("the saved state is at seq {} but the journal ends at {last}: the state holds intents the journal lacks", vm.seq));
        }
    }
    let mut applied = 0;
    let saved = vm.seq;
    for (at, bytes) in file.records.iter().filter(|(s, _)| *s > saved) {
        if *at != vm.seq + 1 {
            return Err(format!("the journal jumps from seq {} to {at}", vm.seq));
        }
        let op = zyn_vm::verify::decode_committed_intent::<ObjectVm>(bytes).map_err(|e| format!("journal record {at} does not decode: {e:?}"))?;
        if <ObjectVm as MicrochainVm>::is_seal(&op) {
            return Err(format!("journal record {at} is a seal the saved state never took; its checkpoint is not in the anchoring store"));
        }
        vm.apply(*at, &op);
        applied += 1;
    }
    Ok((vm, applied))
}

/// Pools and sales, public by design. Amounts are raw WAD integers as
/// strings: a wallet computes prices from them in `BigInt` and must never
/// round a reserve through a double.
fn market_json(vm: &ObjectVm, epoch_seconds: u64) -> String {
    use objectvm::market::{lp_asset, LaunchState};
    let pools: Vec<String> = vm
        .market
        .pools
        .iter()
        .map(|(id, p)| {
            format!(
                "{{\"id\":\"{}\",\"a\":\"{}\",\"b\":\"{}\",\"reserve_a\":\"{}\",\"reserve_b\":\"{}\",\"shares\":\"{}\",\"locked\":\"{}\",\"fee_bps\":{},\"lp\":\"{}\",\"pending\":{}}}",
                hex(id),
                hex(&p.a),
                hex(&p.b),
                p.reserve_a.0,
                p.reserve_b.0,
                p.shares.0,
                p.locked.0,
                p.fee_bps,
                hex(&lp_asset(id)),
                vm.market.orders.iter().filter(|o| &o.pool == id).count()
            )
        })
        .collect();
    let launches: Vec<String> = vm
        .market
        .launches
        .iter()
        .map(|(t, l)| {
            format!(
                "{{\"token\":\"{}\",\"quote\":\"{}\",\"total_supply\":\"{}\",\"sale_supply\":\"{}\",\"pool_supply\":\"{}\",\"soft_cap\":\"{}\",\"hard_cap\":\"{}\",\"pool_bps\":{},\"fee_bps\":{},\"closes_at_epoch\":{},\"meta\":\"{}\",\"raised\":\"{}\",\"state\":\"{}\"}}",
                hex(t),
                hex(&l.quote),
                l.total_supply.0,
                l.sale_supply.0,
                l.pool_supply.0,
                l.soft_cap.0,
                l.hard_cap.0,
                l.pool_bps,
                l.fee_bps,
                l.closes_at_epoch,
                hex(&l.meta),
                l.raised.0,
                match l.state {
                    LaunchState::Open => "open",
                    LaunchState::Graduated => "graduated",
                    LaunchState::Failed => "failed",
                }
            )
        })
        .collect();
    // What the chain charges and what it has kept — public, like every
    // keyless pot, so anyone can check the fee against the pot. To three
    // significant figures: lending's reserve lands here as interest accrues,
    // and the exact figure would give the pools' exact debt away (§157.16).
    let pot: Vec<String> = vm
        .market
        .pol
        .iter()
        .map(|(a, v)| format!("{{\"asset\":\"{}\",\"amount\":\"{}\"}}", hex(a), quantize(v.0, sig_step(v.0, 3))))
        .collect();
    let collections: Vec<String> = vm
        .market
        .collections
        .iter()
        .map(|(a, c)| {
            format!(
                "{{\"asset\":\"{}\",\"creator\":\"{}\",\"quote\":\"{}\",\"fee_bps\":{},\"floor\":\"{}\",\"outstanding\":\"{}\",\"minted\":{},\"cap\":{}}}",
                hex(a),
                hex(&c.creator),
                hex(&c.quote),
                c.fee_bps,
                c.floor.0,
                // Items that exist and can still be redeemed — the count a
                // redemption divides the floor by. (It once read the issued
                // amount of the collection's own address, which is never
                // issued, so every collection looked empty and nobody could
                // redeem.)
                c.outstanding,
                c.minted,
                c.cap
            )
        })
        .collect();
    // Bonding curves: everything the state root already makes public — lots
    // sold, what the curve holds, what it will graduate with, the next price.
    // The creator is not here, as with launches.
    let curves: Vec<String> = vm
        .market
        .curves
        .values()
        .map(|c| {
            let pool = objectvm::market::pool_id(&c.token, &c.quote);
            format!(
                "{{\"token\":\"{}\",\"quote\":\"{}\",\"meta\":\"{}\",\"created_at\":{},\"fee_bps\":{},\"sold\":{},\"lots\":{},\"graduate_at\":{},\"reserve\":\"{}\",\"graduation\":\"{}\",\"creator_fees\":\"{}\",\"bond\":\"{}\",\"price_per_token\":\"{}\",\"graduated\":{},\"pool\":\"{}\",\"pending\":{},\"unit\":\"{}\",\"min_buy\":\"{}\",\"raise\":\"{}\"}}",
                hex(&c.token),
                hex(&c.quote),
                hex(&c.meta),
                c.created_at,
                c.fee_bps,
                c.sold,
                objectvm::curve::LOTS,
                objectvm::curve::GRADUATE_AT,
                c.reserve.0,
                c.graduation.0,
                c.creator_fees.0,
                c.bond.0,
                c.price_per_token().0,
                c.graduated,
                if c.graduated { hex(&pool) } else { String::new() },
                vm.market.curve_orders.iter().filter(|o| o.token == c.token).count(),
                c.unit,
                c.min_buy().0,
                // What the whole curve raises to graduation, at its size.
                objectvm::curve::cost_at(0, objectvm::curve::GRADUATE_AT, c.unit)
            )
        })
        .collect();
    // Primary sales (§144): prices, phase, tickets sold and the posted roots —
    // all in the state root already. Which tickets are whose is not here.
    let sales: Vec<String> = vm
        .market
        .sales
        .values()
        .map(|s| {
            serde_json::json!({
                "collection": hex(&s.collection),
                "ticket_price": s.ticket_price.0.to_string(),
                "claim_price": s.claim_price.0.to_string(),
                "open_price": s.open_price.0.to_string(),
                "treasury_bps": s.treasury_bps,
                "phase": format!("{:?}", s.phase).to_lowercase(),
                "tickets": s.tickets,
                "close_zcash_height": s.close_zcash_height,
                "close_zcash_hash": hex(&s.close_zcash_hash),
                "draw_root": hex(&s.draw_root),
                "open_root": hex(&s.open_root),
                "open_count": s.open_count,
                "open_next": s.open_next,
                "voucher_cap": s.voucher_cap,
                "voucher_tickets": s.voucher_tickets,
                // A gated sale (§168): who is on the list stays blinded; how
                // many are, and the price rule, are public.
                "gate": vm.market.sale_gates.get(&s.collection).map(|g| serde_json::json!({ "base": g.base, "listed": g.allowed.len() })),
                // Open-mint terms (§187): the listed price and the cap per account.
                "open_terms": vm.market.open_terms.get(&s.collection).map(|o| serde_json::json!({ "listed_price": o.listed_price.0.to_string(), "cap": o.cap, "unbacked_credit": o.unbacked_credit })),
                // Sale credit (§182): what the team's funding still covers.
                "credit_budget": vm.market.credits.budgets.get(&s.collection).map_or(0, |b| b.0).to_string(),
            })
            .to_string()
        })
        .collect();
    let terms = vm.market.curve_terms.unwrap_or_default();
    // The assets coins launch in (§166) and each one's size: empty until the
    // operator names one, when any deposited asset prices at ZEC's size.
    let quotes: Vec<String> = vm
        .market
        .curve_quotes
        .iter()
        .map(|(a, q)| {
            serde_json::json!({
                "asset": hex(a),
                "unit": q.unit.to_string(),
                "bond": q.bond.0.to_string(),
                "graduation_mc": (q.unit * objectvm::curve::GRADUATION_MC_UNITS).to_string(),
                "raise": objectvm::curve::cost_at(0, objectvm::curve::GRADUATE_AT, q.unit).to_string(),
                "min_buy": (objectvm::curve::MIN_BUY_UNITS * q.unit).to_string(),
            })
            .to_string()
        })
        .collect();
    format!(
        "{{\"epoch\":{},\"epoch_seconds\":{},\"fees\":{{\"bridge_bps\":{}}},\"curve_terms\":{{\"set\":{},\"fee_bps\":{},\"bond\":\"{}\"}},\"curve_quotes\":[{}],\"zyn_pot\":[{}],\"collections\":[{}],\"pools\":[{}],\"launches\":[{}],\"curves\":[{}],\"sales\":[{}]}}",
        vm.epoch,
        epoch_seconds,
        vm.market.bridge_bps(),
        vm.market.curve_terms.is_some(),
        terms.fee_bps,
        terms.bond.0,
        quotes.join(","),
        pot.join(","),
        collections.join(","),
        pools.join(","),
        launches.join(","),
        curves.join(","),
        sales.join(",")
    )
}

/// The one-line JSON the status op answers with.
/// The recent anchors this node has published, oldest first.
///
/// Read from the published index rather than from memory: that file is what
/// `zyn-object-publish` and every replica already treat as the truth, so an
/// answer given here cannot drift from the one given there.
fn recent_anchors(da_dir: Option<&std::path::Path>, chain: u32, limit: usize) -> Vec<zynzapd::publish::IndexEntry> {
    let Some(dir) = da_dir else { return Vec::new() };
    let text = std::fs::read_to_string(dir.join(zynzapd::publish::index_rel(chain))).unwrap_or_default();
    let all = zynzapd::publish::parse_index(&text);
    let from = all.len().saturating_sub(limit);
    all[from..].to_vec()
}

/// The root and the reconciliation, per (seq, epoch): both walk the whole
/// state, and the public polls this every second. Nothing they read changes
/// until the next intent or seal, which moves seq or epoch.
static STATUS_CACHE: Mutex<Option<((u64, u64), bool, String)>> = Mutex::new(None);

fn status_json(
    vm: &ObjectVm,
    anchoring: bool,
    last: Option<&zynzapd::publish::IndexEntry>,
    sync: &SyncProgress,
) -> String {
    let key = (vm.seq, vm.epoch);
    let (reconciled, root) = {
        let mut c = STATUS_CACHE.lock().unwrap();
        match c.as_ref() {
            Some((k, r, h)) if *k == key => (*r, h.clone()),
            _ => {
                let v = (vm.reconciled().is_ok(), hex(&vm.state_root()));
                *c = Some((key, v.0, v.1.clone()));
                v
            }
        }
    };
    format!(
        concat!(
            "{{\"chain\":{},\"epoch\":{},\"seq\":{},\"accounts\":{},",
            "\"commitments\":{},\"live\":{},\"nullifiers\":{},\"reconciled\":{},",
            "\"offers\":{},\"exits\":{},",
            "\"anchored_epoch\":{},\"anchored_height\":{},\"anchor_txid\":\"{}\",",
            "\"issued\":{},\"deposits_credited\":{},\"owed_zatoshi\":{},",
            "\"synced_to\":{},\"sync_target\":{},\"sync_error\":\"{}\",",
            "\"state_root\":\"{}\",\"anchoring\":\"{}\",",
            "\"term\":{},\"fence\":\"{}\"}}"
        ),
        vm.chain_id,
        vm.epoch,
        vm.seq,
        vm.accounts.len(),
        vm.commitments.len(),
        // `live` and `reconciled` are here so the double-spend check can be
        // run by anyone reading this endpoint: every object ever created is
        // either still held or retired exactly once, and the counts say so
        // without needing a key (A120).
        vm.live.len(),
        vm.nullifiers.len(),
        reconciled,
        vm.offers.len(),
        vm.exits.len(),
        last.map(|a| a.epoch).unwrap_or(0),
        last.map(|a| a.height).unwrap_or(0),
        last.map(|a| a.txid.as_str()).unwrap_or(""),
        // What the ledger claims the vault owes it, per asset. A reader
        // comparing this with the vault's balance on Zcash is doing the same
        // check the bridge does every pass, without needing a key. Never
        // summed across assets: two different assets share no unit, and one
        // number covering both would be a number that means nothing.
        issued_json(vm),
        vm.deposits.len(),
        // What the ledger still owes and has not paid, in zatoshi. Counts
        // exits nobody has revealed a destination for, because an unrevealed
        // exit is still a debt — a vault sized only for the revealed ones is
        // a vault that runs out.
        zynzapd::object_exit::owed(vm, &zec_asset()),
        sync.synced_to,
        sync.target,
        // A JSON string, so a scanner error with a quote in it cannot break
        // the document it is being reported in.
        escape(&sync.error),
        root,
        // The status is what a reader believes without asking anyone. It said
        // "devnet" while the node was carrying roots to Zcash, which is the
        // wrong lie to tell in either direction.
        if anchoring {
            "on — roots are carried to Zcash and settle there"
        } else {
            "none — devnet, roots reach no chain"
        },
        fence_status().0,
        fence_status().1,
    )
}

/// A string safe to drop inside the hand-rolled JSON above.
///
/// The scanner's errors carry txids and operator prose, and one unescaped
/// quote in a status document is a status document nothing can parse — which
/// looks exactly like the node being down.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// `{"<asset hex>": "<amount>"}` — what the ledger has issued, per asset.
fn issued_json(vm: &ObjectVm) -> String {
    let rows: Vec<String> = vm
        .issued
        .iter()
        .map(|(asset, amount)| format!("\"{}\":\"{}\"", hex(asset), amount))
        .collect();
    format!("{{{}}}", rows.join(","))
}

/// One Zyn Pay schedule as `zyn_paySchedules` serves it. Never the payer.
/// `planned`: for a public lock or grant, the releases its terms name (the
/// intake's `periods`), when this node holds the intake.
fn pay_schedule_json(id: &[u8; 32], s: &objectvm::pay::Schedule, planned: Option<u32>) -> serde_json::Value {
    use objectvm::pay::{due_at, Every, ScheduleState};
    let (unit, count) = match s.every {
        Every::Days(n) => ("days", n),
        Every::Months(n) => ("months", n),
    };
    // Only a schedule that can still pay has a next due date.
    let next = match s.state {
        ScheduleState::Active | ScheduleState::Unfunded => due_at(s.first_due, s.every, s.index),
        ScheduleState::Ended | ScheduleState::Cancelled => None,
    };
    let mut row = serde_json::json!({
        "id": hex(id),
        "payee": hex(&s.payee),
        "asset": hex(&s.asset),
        "amount": s.amount.0.to_string(),
        "every": { "unit": unit, "count": count },
        "firstDue": s.first_due,
        "nextDue": next,
        "index": s.index,
        "remaining": s.remaining,
        "pot": s.pot.0.to_string(),
        "reference": hex(&s.reference),
        "state": match s.state {
            ScheduleState::Active => "active",
            ScheduleState::Unfunded => "unfunded",
            ScheduleState::Ended => "ended",
            ScheduleState::Cancelled => "cancelled",
        },
        "public": s.ext.map(|x| x.public).unwrap_or(false),
        "stop": s.ext.map(|x| match x.stop {
            objectvm::pay::Stop::Payer => "payer",
            objectvm::pay::Stop::Nobody => "nobody",
        }),
        "released": (i128::from(s.index) * s.amount.0).to_string(),
        "exit": s.ext.is_some(),
    });
    // A schedule paid out through a vault exit has no Zyn payee, and never
    // shows where it pays: only that it does.
    if s.ext.is_some() {
        if let Some(o) = row.as_object_mut() {
            o.remove("payee");
        }
    }
    // A public lock or grant also names its payer (the hidden account that
    // may stop it, zero for none) and how many releases its terms plan, so
    // a page can say "funded n of planned". `planned` is null when this node
    // does not hold the intake. Never for a private schedule.
    if s.ext.is_some_and(|x| x.public) {
        if let Some(o) = row.as_object_mut() {
            o.insert("payer".into(), serde_json::json!(hex(&s.payer)));
            o.insert("planned".into(), serde_json::json!(planned));
        }
    }
    row
}

/// One Zyn Pay payment as `zyn_payPayments` serves it. Never the payer.
fn pay_payment_json(id: &[u8; 32], r: &objectvm::pay::PaymentRecord) -> serde_json::Value {
    serde_json::json!({
        "id": hex(id),
        "payee": hex(&r.payee),
        "asset": hex(&r.asset),
        "amount": r.amount.0.to_string(),
        "fee": r.fee.0.to_string(),
        "refunded": r.refunded.0.to_string(),
        "refunds": r.refunds,
        "at": r.at,
        "reference": hex(&r.reference),
    })
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect()
}

/// Everything published since genesis, so a wallet can scan without being
/// given anything privileged.
///
/// A real deployment serves this from the data-availability bundles. This
/// node keeps its own copy and **persists it**, because a wallet that cannot
/// rebuild after the node restarts is not a wallet — the whole point is that
/// discovery needs nothing but published data and a key, and published data
/// that evaporates is not published.
#[derive(Default)]
struct Published {
    outputs: Vec<(String, String, String)>, // commitment, epk, ciphertext
    nullifiers: Vec<String>,
}

fn record(pub_log: &mut Published, op: &Op) {
    // One definition of what an intent publishes, shared with the standby
    // that rebuilds this log from a journal (`zyn-standby promote`).
    let e = zynzapd::published_log::entries(op);
    pub_log.outputs.extend(e.outputs);
    pub_log.nullifiers.extend(e.nullifiers);
}

/// Signed frames already applied, so the same authorization cannot run twice.
///
/// A spend replays harmlessly — its inputs are gone — but not everything a
/// holder signs consumes something. A `PlaceOffer` replayed after its
/// `CancelOffer` re-lists an item its owner withdrew, and somebody can then
/// take it; a `Register` replayed after a key rotation points future payments
/// back at the old key. Keyed by a hash of the whole frame, which covers the
/// signature: Ed25519 is deterministic, so re-submitting the identical signed
/// intent produces the identical frame, while a fresh authorization with a new
/// expiry is a different frame and a deliberate act. Pruned at expiry, when
/// the envelope check would refuse the frame anyway.
static REPLAY: std::sync::OnceLock<Mutex<zyn::replay::ReplayIndex>> = std::sync::OnceLock::new();

/// Programs' events (`zynzapd::program_rpc`): derived from receipts, kept in
/// `chain-<id>.events`. Opened at start; empty in tests that never open it.
static PROGRAM_EVENTS: std::sync::OnceLock<Mutex<zynzapd::program_rpc::Events>> = std::sync::OnceLock::new();

/// What views read (`ObjectVm::view_state`), copied after every intent that
/// changed programs, posted prices or the Zcash clock, and at every seal: a
/// view runs on this copy and never holds the node, so views cannot keep
/// intents waiting. It is only ever written while the node is held (lock
/// order: the node, then this), so copies land in the order intents apply
/// and an older one never replaces a newer one.
static VIEW_STATE: Mutex<Option<Arc<ObjectVm>>> = Mutex::new(None);

fn refresh_views(vm: &ObjectVm) {
    if !vm.programs.is_empty() {
        *VIEW_STATE.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(vm.view_state()));
    }
}

/// Whether these receipts changed what views read.
fn touches_programs(receipts: &[objectvm::Receipt]) -> bool {
    use objectvm::Receipt::*;
    receipts.iter().any(|r| {
        matches!(
            r,
            ProgramTermsSet { .. } | Deployed { .. } | Called { .. } | CallFailed { .. } | ProgramCharged { .. } | ProgramFunded { .. }
                | ProgramUpgraded { .. } | CodeUploaded { .. } | Sealed(_)
        )
    })
}

/// Cycles views have spent this second (`program_rpc::ViewBudget`).
static VIEW_BUDGET: Mutex<zynzapd::program_rpc::ViewBudget> = Mutex::new(zynzapd::program_rpc::ViewBudget::new());

fn program_events() -> std::sync::MutexGuard<'static, zynzapd::program_rpc::Events> {
    PROGRAM_EVENTS.get_or_init(|| Mutex::new(zynzapd::program_rpc::Events::default())).lock().unwrap_or_else(|p| p.into_inner())
}

type AddressRegister = std::sync::Arc<Mutex<std::collections::BTreeMap<[u8; 11], zyn_vm::spec::AccountId>>>;

/// Every deposit address this node has handed out, and where the list lives.
///
/// An address is a pure function of the account, and the scanner recognised
/// only those of accounts that had *registered*. Someone who asked for an
/// address and paid before registering sent ZEC the scanner could not place:
/// it fell through to the memo rules, had no memo, and stopped the vault's
/// scan until an operator attributed it by hand — which is what happened on
/// testnet. Remembering every address given out makes that payment a debt to
/// its account instead, credited when the account registers.
static ISSUED: std::sync::OnceLock<(AddressRegister, std::path::PathBuf)> = std::sync::OnceLock::new();

/// Deposit codes being watched, as `network commitment` lines (§154).
static WATCHED: std::sync::OnceLock<Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();

/// New deposit watches one client may add in a day (RPC-6). The list is open
/// and capped at 200,000, so without a share per client one sender could fill
/// it and every later depositor's address would go unwatched.
const WATCHES_PER_CLIENT_PER_DAY: u32 = 32;
static WATCH_QUOTA: Mutex<(u64, std::collections::BTreeMap<String, u32>)> = Mutex::new((0, std::collections::BTreeMap::new()));

/// Take one of `client`'s watches for `day`, or say why not.
fn take_watch(client: &str, day: u64) -> Result<(), &'static str> {
    let mut g = WATCH_QUOTA.lock().unwrap();
    if g.0 != day {
        *g = (day, std::collections::BTreeMap::new());
    }
    let n = g.1.entry(client.to_string()).or_insert(0);
    if *n >= WATCHES_PER_CLIENT_PER_DAY {
        return Err("this client has asked for as many deposit addresses as it may today; try again tomorrow");
    }
    *n += 1;
    Ok(())
}

/// Zatoshi the vault holds for other people. Kept current by the anchoring
/// loop, read by the anchor builder, which refuses a fee that would dip into it.
static BACKING_FLOOR: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicU64>> = std::sync::OnceLock::new();

/// The height the deposit bridge has judged up to, and the vault's note
/// stores. Anything the vault received above that height is a deposit nobody
/// has credited or refused yet, and until then it is not the operator's to
/// spend: an anchor that paid its fee from one left the vault short of the
/// deposit it was about to credit (23 Sep, testnet — the bridge was hours
/// behind, the fee reserve was empty, and two anchors spent from 0.003 ZEC
/// that arrived meanwhile). `u64::MAX` until a bridge starts: with no bridge
/// there are no deposits to protect.
static BRIDGE_JUDGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
static VAULT_NOTES: std::sync::OnceLock<zyn_custody::shielded::PoolStores> = std::sync::OnceLock::new();

/// Zatoshi in vault notes that arrived above `judged`.
fn unjudged_zat(notes: &zyn_custody::shielded::PoolStores, judged: u64) -> u64 {
    let mut total: u64 = 0;
    for pool in [orchard::ValuePool::Orchard, orchard::ValuePool::Ironwood] {
        if let Ok(store) = notes.of(pool).lock() {
            for h in store.held() {
                if h.height > judged {
                    total = total.saturating_add(h.value());
                }
            }
        }
    }
    total
}

/// Launchpad price history for charts (`zynzapd::market_history`): derived
/// from this node's own state after each epoch, kept in the data dir.
static HISTORY: std::sync::OnceLock<Mutex<zynzapd::market_history::History>> = std::sync::OnceLock::new();
/// Zyn Lend's public figures as of the last seal, not live: actions inside
/// an epoch mix before anyone sees a total move (`lend_markets_json`).
static LEND_SNAPSHOT: Mutex<Option<(u64, serde_json::Value)>> = Mutex::new(None);
/// Where the snapshot is kept, so a restart serves the last seal's figures
/// rather than live ones (or none) until its first seal.
static LEND_SNAPSHOT_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Take the public lending figures from a state that has just been sealed.
/// Called at every seal — by the policy inside a submission, or on the
/// timer — so the figures never lag the chain, however busy.
fn take_lend_snapshot(st: &ObjectVm) {
    if st.market.lend.listed.is_empty() {
        return;
    }
    let v = lend_markets_json(st);
    if let Some(path) = LEND_SNAPSHOT_PATH.get() {
        let _ = std::fs::write(path, serde_json::json!({ "epoch": st.epoch, "figures": v }).to_string());
    }
    *LEND_SNAPSHOT.lock().unwrap() = Some((st.epoch, v));
}

/// The snapshot a previous run saved, if it is this chain's.
fn load_lend_snapshot(path: &std::path::Path) -> Option<(u64, serde_json::Value)> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some((v.get("epoch")?.as_u64()?, v.get("figures")?.clone()))
}

/// How often, at most, the ledger's lending clock is posted on its own
/// under rules v2 (`LendTime`); price posts move it too.
const LEND_TICK_SECS: u64 = 10;

/// The lending clock's next post: now, but never more than the ledger's
/// step past where it stands (§179.6) — a node back from a long gap catches
/// up an hour at a time, every tick, instead of being refused.
fn lend_clock_next(time: u64) -> u64 {
    let now = now_secs();
    if time == 0 {
        now
    } else {
        now.min(time.saturating_add(objectvm::lend::MAX_CLOCK_STEP_SECS))
    }
}

/// Zyn Pay is the operator's to switch on: the node posts the pay clock only
/// with `ZYN_PAY=on`. Until then it never posts, so a chain keeps every root
/// it had, and pay ops are refused because the clock has not started.
fn pay_switched_on(v: Option<&str>) -> bool {
    v.is_some_and(|v| v.trim() == "on")
}

/// The pay clock's next post, or `None` when it would not move: now on the
/// first post (that is how the clock leaves 0), then never more than the
/// ledger's hour past where it stands, so a node back from downtime catches
/// up an hour per post.
fn pay_clock_next(last: u64, now: u64) -> Option<u64> {
    let at = if last == 0 { now } else { now.min(last.saturating_add(objectvm::pay::MAX_PAY_CLOCK_STEP_SECS)) };
    (at > last).then_some(at)
}

/// Deposits the vault holds for accounts that have not registered yet.
static PENDING_ZAT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Exit destinations holders revealed over RPC, waiting for the settler to
/// pick them up, and the file they are also written to.
static NEW_REVEALS: Mutex<Vec<zynzapd::object_exit::Reveal>> = Mutex::new(Vec::new());
static REVEALS_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// One destination of an intake, held until a deposit funds it: the canonical
/// address string, what it parses to, and the salt its commitment was made with.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Lodging {
    address: String,
    dest: zyn_custody::payout::Destination,
    salt: [u8; 32],
}

impl Lodging {
    fn reveal(&self) -> zynzapd::object_exit::Reveal {
        zynzapd::object_exit::Reveal { address: self.dest, salt: self.salt }
    }
    /// The line `zyn_exitReveal` files: `<address> <salt hex>`.
    fn line(&self) -> String {
        format!("{} {}", self.address, hex(&self.salt))
    }
}

/// A scheduled-ZEC intake: its terms and the two destinations to reveal to the
/// settler once a deposit has funded it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PayIntake {
    terms: objectvm::pay::PayTerms,
    payout: Lodging,
    refund: Lodging,
    /// When the node handed it out, in unix seconds; an unfunded intake
    /// leaves memory [`INTAKE_EXPIRY_SECS`] later.
    created: u64,
}

/// Scheduled-ZEC intakes handed out, by intake id: a deposit to one funds the
/// lock or vesting grant its terms describe. Loaded at start from
/// `chain-{chain}.pay-intakes`, one intake per line:
/// `<terms hex> <payout address> <payout salt hex> <refund address> <refund salt hex> <created>`
/// (lines written before `<created>` existed have five fields). The bridge
/// pass reads it under its lock.
///
/// An intake with no deposit after [`INTAKE_EXPIRY_SECS`] leaves memory for
/// `chain-{chain}.pay-intakes.archive` (audit, 27 Oct 2026). Its id stays in
/// the deposit-accounts register, so a late deposit is still attributed: an
/// id handed out and not live is looked up in the archive (read line by line
/// with no lock held), made live again and funded as usual. New intakes are limited at the door ([`IntakeRate`], and a
/// ceiling on how many are live).
static PAY_INTAKES: std::sync::OnceLock<Mutex<std::collections::BTreeMap<zyn_vm::spec::AccountId, PayIntake>>> =
    std::sync::OnceLock::new();

/// The most intakes the node holds in memory.
const MAX_PAY_INTAKES: usize = 1_000_000;

fn pay_intakes() -> &'static Mutex<std::collections::BTreeMap<zyn_vm::spec::AccountId, PayIntake>> {
    PAY_INTAKES.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
}

fn pay_intakes_path(dir: &str, chain: u32) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("chain-{chain}.pay-intakes"))
}

fn pay_archive_path(dir: &str, chain: u32) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("chain-{chain}.pay-intakes.archive"))
}

/// How long an intake with no deposit stays live: 14 days.
const INTAKE_EXPIRY_SECS: u64 = 14 * 86_400;

/// How often the node looks for expired intakes, and how often at most it
/// rewrites the intakes file without the archived ones.
const INTAKE_EXPIRY_EVERY_SECS: u64 = 3_600;
const INTAKE_COMPACT_EVERY_SECS: u64 = 86_400;

/// Where the intake files are and how to read them, set once at start.
struct PayFiles {
    live: std::path::PathBuf,
    archive: std::path::PathBuf,
    /// `chain-{chain}.pay-kept`: one intake id per line (see [`PAY_KEPT`]).
    kept: std::path::PathBuf,
    network: zcash_protocol::consensus::Network,
}

/// Intakes whose deposit the ledger kept whole: below 0.001 ZEC and short
/// of one release, so no schedule and no exit exist, and the ledger records
/// nothing a status call could find (the deposit set holds the Zcash txid,
/// not the intake). The bridge writes the id down when such a PayFund is
/// credited; `zyn_payIntakeStatus` answers "kept" for it. Bounded by real
/// deposits, each a Zcash transaction.
static PAY_KEPT: Mutex<std::collections::BTreeSet<zyn_vm::spec::AccountId>> = Mutex::new(std::collections::BTreeSet::new());

fn pay_kept_path(dir: &str, chain: u32) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("chain-{chain}.pay-kept"))
}

/// Whether a PayFund for `terms`, just credited, left nothing behind: no
/// schedule under its id and no exit to its refund. Under the node lock.
fn pay_fund_kept(vm: &ObjectVm, terms: &objectvm::pay::PayTerms) -> bool {
    !vm.market.pay.schedules.contains_key(&objectvm::pay::intake_id(terms)) && exits_to(vm, &terms.ext.refund).is_empty()
}

/// Remember that an intake's deposit was kept: in memory, and appended to
/// the kept file whole and synced. A failed write is logged; the status then
/// reads "waiting" after a restart, as it did before this existed.
fn record_kept(id: &zyn_vm::spec::AccountId) {
    if !PAY_KEPT.lock().unwrap().insert(*id) {
        return;
    }
    if let Some(files) = PAY_FILES.get() {
        if let Err(e) = append_whole_lines(&files.kept, &format!("{}\n", hex(id)), |l| l.trim().len() == 64 && unhex(l.trim()).is_some()) {
            eprintln!("zyn-object-node: could not record kept intake {}: {e}", hex(id));
        }
    }
}

static PAY_FILES: std::sync::OnceLock<PayFiles> = std::sync::OnceLock::new();

/// One writer at a time on the intakes file: an append (a new intake, a
/// restore) or the daily rewrite. Taken before the intakes lock, never
/// after it, so the file's IO never runs under the intakes lock that the
/// node-lock holders (the bridge pass, `zyn_paySchedules`) wait on.
static PAY_FILE_WRITE: Mutex<()> = Mutex::new(());

/// Debt accounts already looked up in the archive this run: a debt is
/// checked once, not on every bridge pass.
static PAY_DEBTS_CHECKED: Mutex<std::collections::BTreeSet<zyn_vm::spec::AccountId>> =
    Mutex::new(std::collections::BTreeSet::new());

/// Whether an intake was funded: a schedule under its id, or an exit (paid
/// or not) to either of its destinations.
fn intake_was_funded(vm: &ObjectVm, id: &zyn_vm::spec::AccountId, i: &PayIntake, exit_to: &impl Fn(&[u8; 32]) -> bool) -> bool {
    vm.market.pay.schedules.contains_key(id) || exit_to(&i.terms.ext.payout) || exit_to(&i.terms.ext.refund)
}

/// The intakes created more than [`INTAKE_EXPIRY_SECS`] before `now` with
/// no deposit: what [`expire_pay_intakes`] moves to the archive. No IO, so
/// it can run under the node lock and the intakes lock.
fn expire_intakes(
    vm: &ObjectVm,
    live: &std::collections::BTreeMap<zyn_vm::spec::AccountId, PayIntake>,
    now: u64,
) -> Vec<PayIntake> {
    live.iter()
        .filter(|(_, i)| i.created.saturating_add(INTAKE_EXPIRY_SECS) <= now)
        .filter(|(id, i)| !intake_was_funded(vm, id, i, &|c| !exits_to(vm, c).is_empty()))
        .map(|(_, i)| i.clone())
        .collect()
}

/// Rewrite the intakes file with `lines` (the live intakes) and the lines
/// in it that do not decode: a temporary file, synced, renamed over it, and
/// the directory synced. Takes no lock; the caller holds [`PAY_FILE_WRITE`]
/// so nothing is appended meanwhile.
fn compact_intakes(lines: &[String], path: &std::path::Path, network: zcash_protocol::consensus::Network) -> std::io::Result<()> {
    use std::io::Write as _;
    // Lines this build cannot decode are carried through unchanged: the
    // live map never held them, and they may be the only copy of an intake
    // (audit, 27 Oct 2026). A last line without its newline was never
    // acknowledged and is not.
    let old = std::fs::read_to_string(path).unwrap_or_default();
    let mut body = String::new();
    for line in old.split_inclusive('\n') {
        let whole = line.ends_with('\n');
        let text = line.trim_end_matches('\n');
        let decodes = parse_intake_line(text, network).is_some();
        if whole && !text.trim().is_empty() && !decodes {
            body.push_str(line);
        }
    }
    for l in lines {
        body.push_str(l);
        body.push('\n');
    }
    let tmp = zynzapd::object_exit::temp_beside(path);
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(body.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// The archived intakes among `wanted`, read from the archive line by line
/// and stopping once all are found. Takes no lock: the archive can be large,
/// and nothing else waits on this read.
fn find_archived(
    archive: &std::path::Path,
    network: zcash_protocol::consensus::Network,
    wanted: &std::collections::BTreeSet<zyn_vm::spec::AccountId>,
) -> Vec<PayIntake> {
    use std::io::BufRead as _;
    let mut found = Vec::new();
    if wanted.is_empty() {
        return found;
    }
    let Ok(f) = std::fs::File::open(archive) else {
        return found;
    };
    let mut seen = std::collections::BTreeSet::new();
    for line in std::io::BufReader::new(f).lines() {
        let Ok(line) = line else {
            break;
        };
        // The terms alone say whose line it is; the addresses are parsed
        // only for a match.
        let Some(terms) = line
            .split_whitespace()
            .next()
            .and_then(unhex)
            .and_then(|b| objectvm::pay::decode_terms(&mut zyn_vm::read::Decoder::new(&b)))
        else {
            continue;
        };
        let id = objectvm::pay::intake_id(&terms);
        if wanted.contains(&id) && !seen.contains(&id) {
            if let Some(i) = parse_intake_line(&line, network) {
                seen.insert(id);
                found.push(i);
                if seen.len() == wanted.len() {
                    break;
                }
            }
        }
    }
    found
}

/// Make archived intakes live again, for deposits that reached them late:
/// each line is appended to the intakes file whole and synced, and the
/// intake is back in `live` with a fresh `created`. One already live is
/// left as it is. Run under [`PAY_FILE_WRITE`]; `live` is locked only to
/// check and to insert, never across the write. Returns how many came back.
fn restore_intakes(
    found: Vec<PayIntake>,
    live: &Mutex<std::collections::BTreeMap<zyn_vm::spec::AccountId, PayIntake>>,
    files: &PayFiles,
    now: u64,
) -> usize {
    let mut n = 0;
    for mut i in found {
        let id = objectvm::pay::intake_id(&i.terms);
        if live.lock().unwrap().contains_key(&id) {
            continue;
        }
        i.created = now;
        // Live again in memory even if the intakes file cannot take the line:
        // a deposit has reached it, and its reveals must reach the settler
        // this run. The archive still holds the line, and the start-up
        // reconciliation looks there for funded intakes.
        if let Err(e) = append_whole_lines(&files.live, &format!("{}\n", intake_line(&i)), |l| parse_intake_line(l, files.network).is_some()) {
            eprintln!("zyn-object-node: archived intake {} is live again in memory only: {e}", hex(&id));
        } else {
            eprintln!("zyn-object-node: a deposit reached archived intake {}; it is live again", hex(&id));
        }
        live.lock().unwrap().insert(id, i);
        n += 1;
    }
    n
}

/// The archived intakes `funded` accepts, read line by line with no lock
/// held: at start, the ones a schedule or an unpaid exit names, which a race
/// between expiry and a credit can leave in the archive (final review m2).
fn archived_funded(
    archive: &std::path::Path,
    network: zcash_protocol::consensus::Network,
    funded: impl Fn(&zyn_vm::spec::AccountId, &objectvm::pay::PayTerms) -> bool,
) -> Vec<PayIntake> {
    use std::io::BufRead as _;
    let Ok(f) = std::fs::File::open(archive) else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for line in std::io::BufReader::new(f).lines() {
        let Ok(line) = line else {
            break;
        };
        let Some(terms) = line
            .split_whitespace()
            .next()
            .and_then(unhex)
            .and_then(|b| objectvm::pay::decode_terms(&mut zyn_vm::read::Decoder::new(&b)))
        else {
            continue;
        };
        let id = objectvm::pay::intake_id(&terms);
        if funded(&id, &terms) && seen.insert(id) {
            if let Some(i) = parse_intake_line(&line, network) {
                out.push(i);
            }
        }
    }
    out
}

/// Bring back from the archive whichever of `ids` were handed out (in the
/// deposit-accounts register) and are not live. The archive is read with
/// no lock held; the intakes lock is taken again to restore, and an id that
/// became live meanwhile is left alone.
fn restore_archived(ids: impl IntoIterator<Item = zyn_vm::spec::AccountId>) {
    let Some(files) = PAY_FILES.get() else {
        return;
    };
    let issued = |a: &zyn_vm::spec::AccountId| {
        ISSUED.get().is_some_and(|(reg, _)| {
            reg.lock().is_ok_and(|m| m.get(zyn_custody::shielded::deposit_index(a).as_bytes()) == Some(a))
        })
    };
    let wanted: std::collections::BTreeSet<_> = {
        let live = pay_intakes().lock().unwrap();
        ids.into_iter().filter(|a| !live.contains_key(a)).collect()
    };
    let wanted: std::collections::BTreeSet<_> = wanted.into_iter().filter(issued).collect();
    if wanted.is_empty() {
        return;
    }
    let found = find_archived(&files.archive, files.network, &wanted);
    if !found.is_empty() {
        let _file = PAY_FILE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
        restore_intakes(found, pay_intakes(), files, now_secs());
    }
}

/// One expiry pass over the registry: under the node lock, then the intakes
/// lock. Compacts the intakes file at most once a day after archiving.
fn expire_pay_intakes(node: &Arc<Mutex<Node<ObjectVm>>>) {
    static LAST_COMPACT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(files) = PAY_FILES.get() else {
        return;
    };
    // A line that did not decode keeps the bridge off; nothing rewrites the
    // file around it until the operator repairs it.
    if PAY_INTAKES_UNREADABLE.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    // 1. Under the locks, choose; no IO.
    let chosen = match node.lock() {
        Ok(n) => expire_intakes(n.state(), &pay_intakes().lock().unwrap(), now_secs()),
        Err(_) => return,
    };
    if chosen.is_empty() {
        return;
    }
    // 2. Archive them, holding no lock.
    let body: String = chosen.iter().map(|i| format!("{}\n", intake_line(i))).collect();
    if let Err(e) = append_whole_lines(&files.archive, &body, |l| parse_intake_line(l, files.network).is_some()) {
        eprintln!("zyn-object-node: could not archive {} expired intake(s): {e}", chosen.len());
        return;
    }
    // 3. Out of memory, under the locks again, unless one was funded
    // meanwhile (it stays live; its archived line is never read).
    let live_after = match node.lock() {
        Ok(n) => {
            let mut live = pay_intakes().lock().unwrap();
            for i in &chosen {
                let id = objectvm::pay::intake_id(&i.terms);
                if !intake_was_funded(n.state(), &id, i, &|c| !exits_to(n.state(), c).is_empty()) {
                    live.remove(&id);
                }
            }
            live.len()
        }
        Err(_) => return,
    };
    eprintln!("zyn-object-node: {} unfunded intake(s) older than 14 days archived; {live_after} live", chosen.len());
    // 4. At most daily, rewrite the intakes file without them: a snapshot of
    // the live lines under the intakes lock, the rewrite under the file lock
    // alone, so appends wait and nothing else does.
    let now = now_secs();
    if now.saturating_sub(LAST_COMPACT.load(std::sync::atomic::Ordering::SeqCst)) >= INTAKE_COMPACT_EVERY_SECS {
        let _file = PAY_FILE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
        let lines: Vec<String> = pay_intakes().lock().unwrap().values().map(intake_line).collect();
        match compact_intakes(&lines, &files.live, files.network) {
            Ok(()) => LAST_COMPACT.store(now, std::sync::atomic::Ordering::SeqCst),
            Err(e) => eprintln!("zyn-object-node: could not compact {}: {e}", files.live.display()),
        }
    }
}

/// Whether this node's deposit bridge and exit settler are running: an
/// intake is a promise to credit a deposit and to pay its releases, and the
/// node takes none it cannot carry out (audit, 27 Oct 2026).
static PAY_BRIDGE_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PAY_SETTLER_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
thread_local! {
    /// Per test thread, so tests that need the services on or off do not
    /// race over the process-wide flags.
    static PAY_SERVICES_TEST: std::cell::Cell<Option<(bool, bool)>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn set_pay_services_for_test(bridge: bool, settler: bool) {
    PAY_SERVICES_TEST.with(|c| c.set(Some((bridge, settler))));
}

/// The bridge's and the settler's state, as [`intake_services`] reads it.
fn pay_services() -> (bool, bool) {
    #[cfg(test)]
    if let Some(v) = PAY_SERVICES_TEST.with(|c| c.get()) {
        return v;
    }
    (
        PAY_BRIDGE_ON.load(std::sync::atomic::Ordering::SeqCst),
        PAY_SETTLER_ON.load(std::sync::atomic::Ordering::SeqCst),
    )
}

/// Whether the node takes intakes with its bridge and settler as given.
fn intake_services((bridge, settler): (bool, bool)) -> Result<(), &'static str> {
    if bridge && settler {
        Ok(())
    } else {
        Err("this node is not taking scheduled payments right now")
    }
}

/// A node-wide limit on new intakes: at most `max` in any `window`. The
/// clock is monotonic (audit, 27 Oct 2026): with wall-clock stamps, a clock
/// stepped backwards kept every stamp inside the window and refused all
/// intakes until it caught up. It is passed in, so the limit is testable.
struct IntakeRate {
    stamps: std::collections::VecDeque<std::time::Instant>,
}

impl IntakeRate {
    const MAX: usize = 30;
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

    const fn new() -> Self {
        IntakeRate { stamps: std::collections::VecDeque::new() }
    }

    /// Record one intake at `now` if the limit allows it.
    fn allow(&mut self, now: std::time::Instant) -> bool {
        while self.stamps.front().is_some_and(|t| now.saturating_duration_since(*t) >= Self::WINDOW) {
            self.stamps.pop_front();
        }
        if self.stamps.len() >= Self::MAX {
            return false;
        }
        self.stamps.push_back(now);
        true
    }
}

static INTAKE_RATE: Mutex<IntakeRate> = Mutex::new(IntakeRate::new());

/// An address a caller gave, as one canonical string and its destination. The
/// string is a re-encoding of what it parsed to, never the caller's own text:
/// a unified address may carry unknown receivers up to the request size, and
/// the settler's file must not grow by the caller's choice.
fn canonical_destination(
    address: &str,
    network: zcash_protocol::consensus::Network,
) -> Result<(String, zyn_custody::payout::Destination), String> {
    let address = address.trim();
    if address.len() > 256 {
        return Err("that address is too long".to_string());
    }
    let Some(dest) = zynzapd::settle::parse_destination(address, network) else {
        if shielded_without_orchard(address, network) {
            return Err(NO_ORCHARD.to_string());
        }
        return Err("not a transparent or unified address for this network".to_string());
    };
    let kind = match network {
        zcash_protocol::consensus::Network::MainNetwork => zcash_protocol::consensus::NetworkType::Main,
        zcash_protocol::consensus::Network::TestNetwork => zcash_protocol::consensus::NetworkType::Test,
    };
    Ok((zyn_custody::payout::encode_destination(&dest, kind), dest))
}

/// Why a shielded address the vault cannot pay is refused.
const NO_ORCHARD: &str = "use a unified address with an Orchard receiver";

/// Whether `address` is a shielded address for `network` that the vault
/// cannot pay: a Sapling address, or a unified address with no Orchard
/// receiver (audit, 27 Oct 2026). Said plainly rather than as "not an
/// address", since the holder's wallet gave it to them as one.
fn shielded_without_orchard(address: &str, network: zcash_protocol::consensus::Network) -> bool {
    use zcash_protocol::PoolType;
    let ours = match network {
        zcash_protocol::consensus::Network::MainNetwork => ["zs1", "u1"],
        zcash_protocol::consensus::Network::TestNetwork => ["ztestsapling1", "utest1"],
    };
    ours.iter().any(|p| address.starts_with(p))
        && zcash_address::ZcashAddress::try_from_encoded(address).is_ok_and(|a| {
            a.can_receive_as(PoolType::SAPLING) && !a.can_receive_as(PoolType::ORCHARD)
        })
}

/// The store format of one intake.
fn intake_line(i: &PayIntake) -> String {
    let mut e = zyn_vm::commit::Encoder::new();
    objectvm::pay::encode_terms(&mut e, &i.terms);
    format!("{} {} {} {}", hex(&e.finish()), i.payout.line(), i.refund.line(), i.created)
}

/// Read one store line back, or `None` if it does not decode. A line from
/// before `<created>` existed reads as created at 0; the loader dates it.
fn parse_intake_line(line: &str, network: zcash_protocol::consensus::Network) -> Option<PayIntake> {
    let f: Vec<&str> = line.split_whitespace().collect();
    let created = match f.len() {
        5 => 0,
        6 => f[5].parse::<u64>().ok()?,
        _ => return None,
    };
    let bytes = unhex(f[0])?;
    let terms = objectvm::pay::decode_terms(&mut zyn_vm::read::Decoder::new(&bytes))?;
    let lodging = |address: &str, salt: &str| -> Option<Lodging> {
        let (address, dest) = canonical_destination(address, network).ok()?;
        let salt = <[u8; 32]>::try_from(unhex(salt)?).ok()?;
        Some(Lodging { address, dest, salt })
    };
    Some(PayIntake { terms, payout: lodging(f[1], f[2])?, refund: lodging(f[3], f[4])?, created })
}

/// Read the intakes file into the registry and return how many there are.
/// A final line with no newline that does not decode is a write that never
/// finished (the node writes each line whole and answers only after it is
/// synced), so it is skipped with a warning. Any other line that does not
/// decode is an error: the caller keeps the bridge off, because a deposit to
/// that intake would be owed to an id nobody can credit (audit, 27 Oct 2026).
/// The lines that do decode are loaded either way.
fn load_pay_intakes(path: &std::path::Path, network: zcash_protocol::consensus::Network) -> Result<usize, String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let torn = !text.is_empty() && !text.ends_with('\n');
    let count = text.lines().count();
    let mut map = pay_intakes().lock().unwrap();
    let mut bad = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_intake_line(line, network) {
            Some(mut i) => {
                // A line from before `<created>`: dated now, so it gets its
                // full 14 days from this start.
                if i.created == 0 {
                    i.created = now_secs();
                }
                map.insert(objectvm::pay::intake_id(&i.terms), i);
            }
            None if torn && n + 1 == count => {
                eprintln!("zyn-object-node: {} ends in an unfinished line {}; skipped", path.display(), n + 1);
            }
            None => bad.push(n + 1),
        }
    }
    if !bad.is_empty() {
        return Err(format!("{} has {} line(s) that do not decode, first line {}", path.display(), bad.len(), bad[0]));
    }
    Ok(map.len())
}

/// Set when the intakes file had a line that does not decode: the bridge
/// stays off until the operator repairs it and restarts.
static PAY_INTAKES_UNREADABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// One writer at a time on the reveals file, across the bridge pass, the
/// start-up reconciliation and `zyn_exitReveal` (audit, 27 Oct 2026): each
/// reads the file to skip lines it already has, then appends.
static REVEALS_WRITE: Mutex<()> = Mutex::new(());

/// Append `body` (whole lines, each ending in a newline) to the file at
/// `path` in one `write_all`, then `sync_data`. Split writes could interleave
/// two writers' lines, and a crash between them left a line without its
/// newline. A file whose tail lacks its newline is repaired first: a tail
/// `valid` accepts was a whole line and gets its newline; anything else is a
/// write that never finished and is cut off, so it cannot end up in the
/// middle of the file.
fn append_whole_lines(path: &std::path::Path, body: &str, valid: impl Fn(&str) -> bool) -> std::io::Result<()> {
    use std::io::{Read as _, Seek as _, Write as _};
    let mut f = std::fs::OpenOptions::new().create(true).read(true).append(true).open(path)?;
    let len = f.metadata()?.len();
    let mut lead = "";
    if len > 0 {
        let window = len.min(64 * 1024);
        f.seek(std::io::SeekFrom::Start(len - window))?;
        let mut tail = Vec::new();
        f.read_to_end(&mut tail)?;
        let mut base = len - window;
        if tail.last() != Some(&b'\n') && !tail.contains(&b'\n') && window < len {
            f.seek(std::io::SeekFrom::Start(0))?;
            tail.clear();
            f.read_to_end(&mut tail)?;
            base = 0;
        }
        if tail.last() != Some(&b'\n') {
            let start = tail.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            if std::str::from_utf8(&tail[start..]).is_ok_and(&valid) {
                lead = "\n";
            } else {
                eprintln!(
                    "zyn-object-node: {} ended in {} byte(s) of an unfinished line; cut off",
                    path.display(),
                    tail.len() - start
                );
                f.set_len(base + start as u64)?;
            }
        }
    }
    f.write_all(format!("{lead}{body}").as_bytes())?;
    f.sync_data()
}

/// Whether `line` is a whole reveals-file line: `<address> <salt hex>`, or a
/// comment.
fn reveal_line_whole(line: &str) -> bool {
    let line = line.split('#').next().unwrap_or("").trim();
    let f: Vec<&str> = line.split_whitespace().collect();
    line.is_empty() || (f.len() == 2 && f[1].len() == 64 && unhex(f[1]).is_some())
}

/// Hand the destinations of funded intakes to the settler: into the reveals
/// file, in the format `zyn_exitReveal` uses, and into the queue the settler
/// drains. The file is read once; only the lines it lacks are appended (in one
/// pass, after a newline if the file lacks its last one) and only those are
/// queued, since the settler loaded the file's own reveals when it started.
/// With no file, everything is queued. Returns each intake whose write failed,
/// with the error; the reconciliation at the next start retries those.
fn lodge_many(intakes: &[PayIntake], file: Option<&std::path::Path>) -> Vec<([u8; 32], String)> {
    // Held from the read to the write, so two lodgers never add one line twice.
    let _w = REVEALS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let mut have: std::collections::HashSet<String> = file
        .map(|p| std::fs::read_to_string(p).unwrap_or_default())
        .map(|t| t.lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default();
    let mut body = String::new();
    let mut wrote = Vec::new();
    let mut queue = Vec::new();
    for i in intakes {
        let mut new = false;
        for l in [&i.payout, &i.refund] {
            let line = l.line();
            if !have.insert(line.clone()) {
                continue;
            }
            queue.push(l.reveal());
            body.push_str(&line);
            body.push('\n');
            new = true;
        }
        if new {
            wrote.push(objectvm::pay::intake_id(&i.terms));
        }
    }
    let mut failures = Vec::new();
    if let (Some(p), false) = (file, body.is_empty()) {
        if let Err(e) = append_whole_lines(p, &body, reveal_line_whole) {
            failures = wrote.into_iter().map(|id| (id, e.to_string())).collect();
        }
    }
    if let Ok(mut v) = NEW_REVEALS.lock() {
        v.extend(queue);
    }
    failures
}

/// One intake's reveals, as [`lodge_many`] does for many.
fn lodge_reveals(i: &PayIntake, file: Option<&std::path::Path>) -> Result<(), String> {
    match lodge_many(std::slice::from_ref(i), file).pop() {
        Some((_, e)) => Err(e),
        None => Ok(()),
    }
}

/// Lodge the reveals of an intake and say so loudly if the file write fails.
fn lodge_funded(id: &zyn_vm::spec::AccountId) {
    // Restored from the archive if it expired between the decision and the
    // credit: a funded intake's reveals must reach the settler.
    restore_archived([*id]);
    let intake = pay_intakes().lock().unwrap().get(id).cloned();
    if let Some(i) = intake {
        if let Err(e) = lodge_reveals(&i, REVEALS_PATH.get().map(|p| p.as_path())) {
            eprintln!("zyn-object-node: could not lodge the reveals for intake {}: {e}", hex(id));
        }
    }
}

/// After a start: the intakes the ledger shows as funded. Funded means its id
/// is a schedule, or an unpaid exit pays one of its two destinations (a fund
/// that created no schedule, only a refund). Cheap, and meant to run under the
/// node lock; the lodging itself ([`lodge_many`]) is not.
fn funded_intakes(
    vm: &ObjectVm,
    intakes: &std::collections::BTreeMap<zyn_vm::spec::AccountId, PayIntake>,
) -> Vec<PayIntake> {
    let owed: std::collections::HashSet<[u8; 32]> =
        vm.exits.iter().filter(|e| e.paid_by.is_none()).map(|e| e.destination).collect();
    intakes
        .iter()
        .filter(|(id, i)| {
            vm.market.pay.schedules.contains_key(*id)
                || owed.contains(&i.terms.ext.payout)
                || owed.contains(&i.terms.ext.refund)
        })
        .map(|(_, i)| i.clone())
        .collect()
}

/// Lodge the reveals of every funded intake and log any failure by intake id.
/// Covers a crash between the credit and the lodge. Returns how many intakes
/// were funded. The node does the same in two steps, so the lodging runs
/// after the locks are released.
#[cfg(test)]
fn reconcile_pay_reveals(
    vm: &ObjectVm,
    intakes: &std::collections::BTreeMap<zyn_vm::spec::AccountId, PayIntake>,
    file: Option<&std::path::Path>,
) -> usize {
    let funded = funded_intakes(vm, intakes);
    log_lodge_failures(lodge_many(&funded, file));
    funded.len()
}

fn log_lodge_failures(failures: Vec<([u8; 32], String)>) {
    for (id, e) in failures {
        eprintln!("zyn-object-node: could not lodge the reveals for intake {}: {e}", hex(&id));
    }
}

/// The ledger's exits by destination commitment, kept beside the node and
/// extended with the exits added since the last look (audit, 27 Oct 2026):
/// a status call or a reveal check reads it instead of scanning every exit
/// under the node lock. `exits` only grows; a shorter list, or a last
/// scanned exit that no longer matches, means another ledger, and the index
/// is rebuilt.
#[derive(Default)]
struct ExitIndex {
    scanned: usize,
    last: Option<([u8; 32], i128)>,
    by_destination: std::collections::BTreeMap<[u8; 32], Vec<u32>>,
}

impl ExitIndex {
    fn catch_up(&mut self, exits: &[objectvm::PendingExit]) {
        let same = exits.len() >= self.scanned
            && match (self.scanned.checked_sub(1).and_then(|i| exits.get(i)), self.last) {
                (Some(e), Some((d, a))) => e.destination == d && e.amount.0 == a,
                (None, None) => true,
                _ => false,
            };
        if !same {
            *self = ExitIndex::default();
        }
        for (i, e) in exits.iter().enumerate().skip(self.scanned) {
            self.by_destination.entry(e.destination).or_default().push(i as u32);
        }
        self.scanned = exits.len();
        self.last = exits.last().map(|e| (e.destination, e.amount.0));
    }
}

#[cfg(not(test))]
static EXIT_INDEX: Mutex<ExitIndex> = Mutex::new(ExitIndex { scanned: 0, last: None, by_destination: std::collections::BTreeMap::new() });

#[cfg(test)]
thread_local! {
    /// Per test thread: tests run many ledgers side by side.
    static EXIT_INDEX_TEST: std::cell::RefCell<ExitIndex> = std::cell::RefCell::new(ExitIndex::default());
}

/// The indices of the exits to `destination`, in ledger order. Call it with
/// the node lock held, so `vm` is the ledger's current state.
fn exits_to(vm: &ObjectVm, destination: &[u8; 32]) -> Vec<u32> {
    let look = |ix: &mut ExitIndex| {
        ix.catch_up(&vm.exits);
        ix.by_destination.get(destination).cloned().unwrap_or_default()
    };
    #[cfg(test)]
    return EXIT_INDEX_TEST.with(|ix| look(&mut ix.borrow_mut()));
    #[cfg(not(test))]
    return look(&mut EXIT_INDEX.lock().unwrap_or_else(|e| e.into_inner()));
}

/// Public extended schedules (locks and vesting grants) by payer, for
/// `zyn_payByPayer`, newest first: the ledger keeps no creation time, so
/// "newest" is the latest first release, then the id. Schedules are never
/// removed, so the index is current while the schedule count matches; a
/// PayFund the node applies adds its schedule here directly, and any other
/// change in the count rebuilds the index on the next call.
#[derive(Default)]
struct PayerIndex {
    seen: usize,
    by_payer: std::collections::BTreeMap<[u8; 32], std::collections::BTreeSet<(std::cmp::Reverse<u64>, std::cmp::Reverse<[u8; 32]>)>>,
}

impl PayerIndex {
    const fn new() -> Self {
        PayerIndex { seen: 0, by_payer: std::collections::BTreeMap::new() }
    }

    fn add(&mut self, id: &[u8; 32], s: &objectvm::pay::Schedule) {
        if s.ext.is_some_and(|x| x.public) {
            self.by_payer.entry(s.payer).or_default().insert((std::cmp::Reverse(s.first_due), std::cmp::Reverse(*id)));
        }
    }

    fn catch_up(&mut self, pay: &objectvm::pay::Pay) {
        if pay.schedules.len() != self.seen {
            *self = PayerIndex::new();
            for (id, s) in &pay.schedules {
                self.add(id, s);
            }
            self.seen = pay.schedules.len();
        }
    }

    /// A PayFund just applied: its schedule, if it made one, is the only
    /// new one.
    fn note(&mut self, pay: &objectvm::pay::Pay, op: &Op) {
        let Op::PayFund { terms, .. } = op else {
            return;
        };
        let id = objectvm::pay::intake_id(terms);
        if pay.schedules.len() == self.seen + 1 {
            if let Some(s) = pay.schedules.get(&id) {
                self.add(&id, s);
                self.seen += 1;
            }
        }
    }

    fn of(&self, payer: &[u8; 32], max: usize) -> Vec<[u8; 32]> {
        self.by_payer.get(payer).map_or_else(Vec::new, |set| set.iter().take(max).map(|(_, id)| id.0).collect())
    }
}

#[cfg(not(test))]
static PAYER_INDEX: Mutex<PayerIndex> = Mutex::new(PayerIndex::new());

#[cfg(test)]
thread_local! {
    static PAYER_INDEX_TEST: std::cell::RefCell<PayerIndex> = const { std::cell::RefCell::new(PayerIndex::new()) };
}

fn with_payer_index<R>(f: impl FnOnce(&mut PayerIndex) -> R) -> R {
    #[cfg(test)]
    return PAYER_INDEX_TEST.with(|ix| f(&mut ix.borrow_mut()));
    #[cfg(not(test))]
    return f(&mut PAYER_INDEX.lock().unwrap_or_else(|e| e.into_inner()));
}

/// The most ids `zyn_payByPayer` returns.
const PAY_BY_PAYER_MAX: usize = 100;

/// Where an intake stands, as `zyn_payIntakeStatus` says it: never an
/// address, a commitment or an amount.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IntakeStatus {
    /// No schedule, and nothing sent back. Also what an unknown id gets, so
    /// the answer does not say which ids exist.
    Waiting,
    /// A schedule exists under the id.
    Scheduled,
    /// No schedule, and an exit pays the intake's refund destination: the
    /// payment did not set up the schedule and goes back. `paid` once every
    /// such exit is settled.
    Returned { paid: bool },
    /// Funded, but below 0.001 ZEC and short of a release: no schedule, no
    /// exit, the whole deposit went to the pot.
    Kept,
}

/// The funded test of [`funded_intakes`] for one intake, with whether the
/// refund was settled: a schedule under its id, or an exit to its refund.
/// `kept`: the bridge recorded the intake's deposit as kept whole.
fn intake_status(vm: &ObjectVm, id: &zyn_vm::spec::AccountId, intake: Option<&PayIntake>, kept: bool) -> IntakeStatus {
    if vm.market.pay.schedules.contains_key(id) {
        return IntakeStatus::Scheduled;
    }
    let none = if kept { IntakeStatus::Kept } else { IntakeStatus::Waiting };
    let Some(i) = intake else {
        return none;
    };
    let back = exits_to(vm, &i.terms.ext.refund);
    if back.is_empty() {
        return none;
    }
    IntakeStatus::Returned { paid: back.iter().all(|x| vm.exits[*x as usize].paid_by.is_some()) }
}

/// How far the pay clock may fall behind the wall clock before the node stops
/// handing out intakes: a clock that stood still would let a deposit fund a
/// lock whose dates the clock no longer checks.
const PAY_CLOCK_STALE_SECS: u64 = 120;

/// The most releases one intake may have.
const MAX_INTAKE_PERIODS: u32 = 1200;
/// The longest step between releases, in days (`d:N`) and months (`m:N`).
const MAX_INTAKE_DAYS: u32 = 3660;
const MAX_INTAKE_MONTHS: u32 = 120;
/// How far after now an intake's last release may fall: 100 years.
const MAX_INTAKE_HORIZON_SECS: u64 = 36_525 * 86_400;
const TOO_LONG: &str = "the schedule is too long";

/// Whether an intake's last release falls within [`MAX_INTAKE_HORIZON_SECS`]
/// of `now`. Pure, so the handler runs it before it takes the node lock.
fn intake_horizon(terms: &objectvm::pay::PayTerms, now: u64) -> Result<(), &'static str> {
    let last = terms.periods.unwrap_or(1).saturating_sub(1);
    match objectvm::pay::due_at(terms.first_due, terms.every, last) {
        Some(t) if t <= now.saturating_add(MAX_INTAKE_HORIZON_SECS) => Ok(()),
        _ => Err(TOO_LONG),
    }
}

/// Whether the node takes a new intake with its pay clock at `pay_time` and
/// the wall clock at `now`.
fn intake_clock(pay_time: u64, now: u64) -> Result<(), &'static str> {
    if pay_time == 0 {
        return Err("the pay clock has not started");
    }
    if pay_clock_stale(pay_time, now) {
        return Err("scheduled payments are paused on this node");
    }
    Ok(())
}

/// Whether the pay clock at `pay_time` stands more than
/// [`PAY_CLOCK_STALE_SECS`] behind the wall clock at `now`.
fn pay_clock_stale(pay_time: u64, now: u64) -> bool {
    now > pay_time.saturating_add(PAY_CLOCK_STALE_SECS)
}

/// Why a stop is refused while the pay clock catches up.
const PAY_CATCHING_UP: &str = "scheduled payments are catching up; try again in a few minutes";

/// Whether the node sequences `op` now, for the pay clock's sake (audit, 27
/// Oct 2026). A stop decides what is due by the pay clock, so one sequenced
/// while the clock catches up after an outage would send releases that fell
/// due meanwhile back to the payer. Stops on extended schedules wait until
/// the clock is within [`PAY_CLOCK_STALE_SECS`] of the wall clock.
fn pay_stop_clock(vm: &ObjectVm, op: &Op, now: u64) -> Result<(), &'static str> {
    let Op::PayCancel { schedule, .. } = op else {
        return Ok(());
    };
    let pay = &vm.market.pay;
    if pay.schedules.get(schedule).is_some_and(|s| s.ext.is_some()) && pay_clock_stale(pay.time, now) {
        return Err(PAY_CATCHING_UP);
    }
    Ok(())
}

/// The terms and the two destinations a `zyn_payIntake` request describes.
/// Parses and commits; whether the terms may be funded, and when, is the
/// caller's.
fn intake_terms(
    body: &str,
    zec: [u8; 32],
    network: zcash_protocol::consensus::Network,
    salts: [[u8; 32]; 2],
) -> Result<PayIntake, String> {
    use objectvm::pay::{Every, PayTerms, ScheduleExt, Stop};
    let num = |name: &str| -> Result<u64, String> {
        field(body, name)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .ok_or_else(|| format!("{name} is not a whole number"))
    };
    let hash = |name: &str| -> Result<[u8; 32], String> {
        field(body, name)
            .and_then(|h| unhex(h.trim()))
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .ok_or_else(|| format!("{name} is not 32 hex bytes"))
    };
    let zat = num("amount")?;
    let amount = zyn_vm::Fixed::raw(
        i128::from(zat)
            .checked_mul(10_000_000_000)
            .ok_or_else(|| "amount is too large".to_string())?,
    );
    let every = field(body, "every").unwrap_or_default();
    let every = match every.trim().split_once(':') {
        Some(("d", n)) => n.parse::<u32>().ok().map(Every::Days),
        Some(("m", n)) => n.parse::<u32>().ok().map(Every::Months),
        _ => None,
    }
    .ok_or_else(|| "every is d:N for days or m:N for months".to_string())?;
    let first_due = num("first_due")?;
    let periods = u32::try_from(num("periods")?).map_err(|_| "periods is too large".to_string())?;
    // Caps at the door (audit, 27 Oct 2026): nothing a request names reaches
    // the calendar maths at sizes no lock or grant needs.
    let long = match every {
        Every::Days(n) => n > MAX_INTAKE_DAYS,
        Every::Months(n) => n > MAX_INTAKE_MONTHS,
    };
    if long || periods > MAX_INTAKE_PERIODS {
        return Err(TOO_LONG.to_string());
    }
    let stop = match field(body, "stop").unwrap_or_default().trim() {
        "payer" => Stop::Payer,
        "nobody" => Stop::Nobody,
        _ => return Err("stop is payer or nobody".to_string()),
    };
    let payer = match field(body, "payer").map(|p| p.trim().to_string()).filter(|p| !p.is_empty()) {
        None => [0; 32],
        Some(_) => hash("payer")?,
    };
    let nonce = hash("nonce")?;
    let lodging = |name: &str, salt: &[u8; 32]| -> Result<Lodging, String> {
        let (address, dest) = canonical_destination(&field(body, name).unwrap_or_default(), network)
            .map_err(|e| if e.starts_with("not a") { format!("{name} is not a transparent or unified address for this network") } else { e })?;
        Ok(Lodging { address, dest, salt: *salt })
    };
    let payout = lodging("payout_address", &salts[0])?;
    // The pages promise a shielded payout; a refund may go back anywhere.
    if matches!(payout.dest, zyn_custody::payout::Destination::Transparent(_)) {
        return Err("use a shielded address for the beneficiary".to_string());
    }
    let refund = lodging("refund_address", &salts[1])?;
    let terms = PayTerms {
        payer,
        asset: zec,
        amount,
        every,
        first_due,
        periods: Some(periods),
        reference: [0; 32],
        nonce,
        ext: ScheduleExt {
            payout: zynzapd::settle::zcash_commitment(&payout.dest, &salts[0]),
            refund: zynzapd::settle::zcash_commitment(&refund.dest, &salts[1]),
            stop,
            public: true,
        },
    };
    Ok(PayIntake { terms, payout, refund, created: 0 })
}

fn issued_path(dir: &str, chain: u32) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("chain-{chain}.deposit-accounts"))
}

/// Load the accounts that have been given addresses into the scanner's map.
fn load_issued(register: &AddressRegister, path: &std::path::Path) -> usize {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut map = register.lock().unwrap();
    let mut n = 0;
    for line in text.lines() {
        if let Some(account) = unhex(line.trim()).and_then(|b| <[u8; 32]>::try_from(b).ok()) {
            map.insert(*zyn_custody::shielded::deposit_index(&account).as_bytes(), account);
            n += 1;
        }
    }
    n
}

/// Addresses handed out to accounts that have not registered, at most: past
/// this, an unregistered account is asked to register first (RPC-5). The
/// method is open, and every address it remembers is a line on disk and an
/// entry the scanner checks, for good; registered accounts are bounded by the
/// door's registration budget and are always remembered, as are the node's
/// own scheduled-payment intakes (bounded by the intake caps).
const MAX_HANDED_OUT: usize = 200_000;

/// Remember that `account` was given an address, once: the line is appended
/// whole and synced before this returns. `Ok(false)` when the register is full
/// and the account has not registered. The scanner recognises the address
/// from now on even if the write fails; the error says the file lacks it.
fn remember_issued(account: &zyn_vm::spec::AccountId, registered: bool) -> Result<bool, String> {
    let Some((register, path)) = ISSUED.get() else {
        return Ok(true);
    };
    remember_in(register, path, account, registered, MAX_HANDED_OUT)
}

fn remember_in(register: &AddressRegister, path: &std::path::Path, account: &zyn_vm::spec::AccountId, registered: bool, cap: usize) -> Result<bool, String> {
    let index = *zyn_custody::shielded::deposit_index(account).as_bytes();
    {
        let Ok(mut map) = register.lock() else {
            return Ok(false);
        };
        if map.get(&index) == Some(account) {
            return Ok(true);
        }
        if !registered && map.len() >= cap {
            return Ok(false);
        }
        map.insert(index, *account);
    }
    // The append and its fsync run off the register lock, which the bridge
    // pass takes under the node lock (final review N-1); its own lock keeps
    // one writer on the file.
    let _write = ISSUED_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    append_whole_lines(path, &format!("{}\n", hex(account)), |l| l.trim().len() == 64 && unhex(l.trim()).is_some())
        .map(|()| true)
        .map_err(|e| format!("could not record deposit account {}: {e}", hex(account)))
}

/// One writer at a time on the deposit-accounts file.
static ISSUED_WRITE: Mutex<()> = Mutex::new(());

/// The zatoshi the vault holds for others: issued ZEC.zy, exits owed, and
/// deposits waiting for their account to register.
/// What the ledger owes in zatoshi: issued plus unpaid exits. Read under the
/// node lock — and nothing else is, see [`backing_zat`].
fn ledger_owed_zat(vm: &ObjectVm, zec: &[u8; 32]) -> u64 {
    let issued = vm.issued.get(zec).map(|f| (f.0.max(0) / 10_000_000_000) as u64).unwrap_or(0);
    issued.saturating_add(zynzapd::object_exit::owed(vm, zec))
}

/// The floor the vault must keep: what the ledger owes, what is pending, and
/// deposits the bridge has not judged yet.
///
/// Takes the ledger's figure, not the ledger: the unjudged part reads the
/// vault's note stores, which the note scan holds for a whole step — minutes
/// while the node catches up. Reading them under the node lock stalled every
/// RPC for a step's length on 24 Sep (BACKLOG A162), so the caller reads the
/// ledger under its lock, lets go, and only then comes here.
fn backing_zat(ledger_owed: u64) -> u64 {
    let unjudged = VAULT_NOTES
        .get()
        .map(|n| unjudged_zat(n, BRIDGE_JUDGED.load(std::sync::atomic::Ordering::SeqCst)))
        .unwrap_or(0);
    ledger_owed
        .saturating_add(PENDING_ZAT.load(std::sync::atomic::Ordering::SeqCst))
        .saturating_add(unjudged)
}

fn consensus_network(n: zcash_protocol::consensus::NetworkType) -> zcash_protocol::consensus::Network {
    match n {
        zcash_protocol::consensus::NetworkType::Main => zcash_protocol::consensus::Network::MainNetwork,
        _ => zcash_protocol::consensus::Network::TestNetwork,
    }
}

/// `valid_until_epoch` from a signed frame: `ZYNAUTH1 ‖ kind ‖ chain u32 ‖
/// vm_id [32] ‖ valid_until u64 ‖ …`, big-endian. Only called after
/// `decode_authorized` has accepted the frame, so the layout is known good.
fn frame_expiry(frame: &[u8]) -> Option<u64> {
    let at = 8 + 1 + 4 + 32;
    Some(u64::from_be_bytes(frame.get(at..at + 8)?.try_into().ok()?))
}

/// Marks a replay index whose act keys were rebuilt from the journal.
fn backfill_marker() -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(b"zyn.replay.v1.backfilled").into()
}

/// Give the replay index an act key for every signed record in the journal
/// whose window is still open, once.
///
/// Indexes written before act keys existed hold only frame hashes, and a
/// re-encoded copy of an applied frame (an Ethereum `v` given the other way)
/// has a new frame hash — so until its window closed it would have passed.
/// The journal holds every applied frame; reading it once closes that. If any
/// file cannot be read the marker is not set and the next start tries again.
///
/// After that first pass, every start reads the journal's recent epochs again
/// (RPC-7): the journal is fsynced on every intent and the index is not, so a
/// crash between the two left the last applied frames out of the index, open
/// to a replay inside their window. A frame's window is at most
/// [`MAX_FRAME_WINDOW`] since the door caps it, so older epochs hold nothing
/// still open that the full pass did not already record.
fn backfill_act_keys(r: &mut zyn::replay::ReplayIndex, dir: &str, chain: u32, now_epoch: u64) {
    let from_epoch = if r.contains(&backfill_marker()) { now_epoch.saturating_sub(MAX_FRAME_WINDOW) } else { 0 };
    let jdir = zyn::journal::dir_for(dir, chain);
    let Ok(entries) = std::fs::read_dir(&jdir) else {
        // No journal yet: nothing was ever applied here.
        r.fresh(backfill_marker(), u64::MAX);
        let _ = r.save(std::path::Path::new(dir), chain);
        return;
    };
    let (mut records, mut added, mut unreadable) = (0usize, 0usize, 0usize);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(epoch) = name.strip_prefix("epoch-").and_then(|n| n.strip_suffix(".intents")).and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        if epoch < from_epoch {
            continue;
        }
        let Ok(file) = std::fs::read(entry.path())
            .map_err(|_| ())
            .and_then(|b| zyn::journal::read_epoch(&b).map_err(|_| ()))
        else {
            unreadable += 1;
            continue;
        };
        if file.version < 2 {
            continue; // bare intents: nothing signed to replay
        }
        for (_, bytes) in &file.records {
            records += 1;
            match zyn_vm::verify::committed_replay_key::<ObjectVm>(bytes) {
                Ok(Some((k, until))) if replay_until(epoch, until) >= now_epoch => {
                    if r.fresh(k, replay_until(epoch, until)) {
                        added += 1;
                    }
                }
                Ok(_) => {}
                Err(_) => unreadable += 1,
            }
        }
    }
    if unreadable == 0 {
        r.fresh(backfill_marker(), u64::MAX);
    }
    if let Err(e) = r.save(std::path::Path::new(dir), chain) {
        eprintln!("zyn-object-node: cannot save the replay index: {e}");
    }
    eprintln!(
        "zyn-object-node: replay index: {added} act key(s) rebuilt from {records} journal record(s){}",
        if unreadable == 0 { String::new() } else { format!("; {unreadable} unreadable, will retry at the next start") }
    );
}

/// The last epoch a frame's replay entry is kept (C-3): its own expiry, but
/// never more than [`MAX_FRAME_WINDOW`] past the epoch it arrived in. Every
/// frame but a witnessed spend expires inside that window anyway (the door
/// caps it). A witnessed spend's frame may run to its lock's expiry, but
/// once applied its notes are gone, so after the window the VM itself
/// refuses a second application; holding its entry for 28 days bought
/// nothing and let one frame pin 40 bytes of index for 168 times the window.
/// So the index holds at most the entries of the last `MAX_FRAME_WINDOW`
/// epochs, and the journal's last `MAX_FRAME_WINDOW` epochs rebuild it.
fn replay_until(epoch: u64, expiry: u64) -> u64 {
    expiry.min(epoch.saturating_add(MAX_FRAME_WINDOW))
}

/// Prune the replay index once per epoch, not on every submission: an entry
/// expires only when the epoch moves.
fn prune_replay(r: &mut zyn::replay::ReplayIndex, epoch: u64) {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    if LAST.swap(epoch, std::sync::atomic::Ordering::Relaxed) != epoch {
        r.prune(epoch);
    }
}

/// Submissions between two writes of the replay index file, at most.
const REPLAY_SAVE_EVERY: u64 = 256;
/// Seconds between two writes of the replay index file, at most, while
/// submissions arrive.
const REPLAY_SAVE_SECS: u64 = 30;

/// Write the replay index when [`REPLAY_SAVE_EVERY`] submissions or
/// [`REPLAY_SAVE_SECS`] seconds have gone by since the last write (C-3). What
/// a crash loses between two writes, the next start rebuilds from the
/// journal, which holds every frame applied (`backfill_act_keys`).
fn save_replay_batched(r: &zyn::replay::ReplayIndex, dir: &std::path::Path, chain: u32) -> Result<bool, String> {
    static STATE: Mutex<(u64, u64)> = Mutex::new((0, 0));
    let mut g = STATE.lock().unwrap_or_else(|p| p.into_inner());
    g.0 += 1;
    let now = now_secs();
    if !replay_save_due(g.0, g.1, now) {
        return Ok(false);
    }
    r.save(dir, chain)?;
    *g = (0, now);
    Ok(true)
}

/// Whether the index file is due a write: `unsaved` submissions since the
/// last one, made at `last` (unix seconds).
fn replay_save_due(unsaved: u64, last: u64, now: u64) -> bool {
    unsaved >= REPLAY_SAVE_EVERY || now >= last.saturating_add(REPLAY_SAVE_SECS)
}

/// Where the sequencer reads the activation proposal it must not run past
/// (C-6): `ZYN_ACTIVATION_PROPOSAL`, else `<data>/activation-proposal-<chain>.txt`.
fn activation_proposal_path(dir: &str, chain: u32) -> std::path::PathBuf {
    match std::env::var("ZYN_ACTIVATION_PROPOSAL") {
        Ok(p) if !p.trim().is_empty() => std::path::PathBuf::from(p.trim()),
        _ => std::path::Path::new(dir).join(format!("activation-proposal-{chain}.txt")),
    }
}

/// The epoch this build must stop before, given an activation proposal
/// (C-6): the earliest epoch the proposal activates a rule at that this
/// build would activate later (its constant is larger). `None` when this
/// build carries every activation the proposal names (it is the new build),
/// or names none. A proposal for another chain, or one that does not parse,
/// holds from epoch 0: the sequencer stops rather than guess.
fn activation_hold_epoch(text: &str, chain: u32) -> Option<u64> {
    let kv = |k: &str| text.lines().find_map(|l| l.trim().strip_prefix(k)?.strip_prefix('=').map(|v| v.trim().to_string()));
    if kv("format").as_deref() != Some("1") || kv("chain").and_then(|c| c.parse::<u32>().ok()) != Some(chain) {
        return Some(0);
    }
    let net = if chain == 26460 { "MAINNET" } else { "TESTNET" };
    let compiled = [
        ("HARDENING_FROM", objectvm::hardening_from(chain)),
        ("EXIT_RULES_FROM", objectvm::exit_rules_from(chain)),
        ("WITNESS_FROM", objectvm::witness::witness_from(chain)),
        ("TYPED_FROM", objectvm::typed::typed_from(chain)),
        ("BONSAI_FROM", objectvm::bonsai_from(chain)),
    ];
    let mut hold: Option<u64> = None;
    for (name, here) in compiled {
        let Some(v) = kv(&format!("{net}_{name}")) else { continue };
        let Ok(want) = v.parse::<u64>() else { return Some(0) };
        if want < here {
            hold = Some(hold.map_or(want, |h| h.min(want)));
        }
    }
    hold
}

/// C-6: why this sequencer must not apply or seal anything now, if it must
/// not. During phase 5 of the rollout the followers run the build with the
/// activation constants first and the sequencer last; an activation is
/// counted in epochs, and anyone with funds can make epochs seal faster.
/// Were the old sequencer still running when the epoch arrived, it would
/// journal a record the followers refuse. With the proposal in its data
/// directory, it stops one epoch short instead: nothing it applies or seals
/// is in an epoch the new rules govern, however fast epochs seal, and the
/// chain waits for the new build. Read at most once a second.
fn activation_hold(vm: &ObjectVm, dir: &str, chain: u32) -> Option<String> {
    static CACHE: Mutex<Option<(std::path::PathBuf, u64, Option<u64>)>> = Mutex::new(None);
    let now = now_secs();
    let path = activation_proposal_path(dir, chain);
    let hold = {
        let mut g = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        match &*g {
            Some((p, at, h)) if *at == now && p == &path => *h,
            _ => {
                let h = match std::fs::read_to_string(&path) {
                    Ok(text) => activation_hold_epoch(&text, chain),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(_) => Some(0),
                };
                *g = Some((path.clone(), now, h));
                h
            }
        }
    }?;
    (vm.epoch.saturating_add(1) >= hold).then(|| {
        format!(
            "the activation proposal at {} turns rules on at epoch {hold}, which this build does not carry; it stops at epoch {} until the build that does replaces it",
            path.display(),
            hold.saturating_sub(1)
        )
    })
}

fn frame_key(frame: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"objectvm.frame.v1");
    h.update(frame);
    h.finalize().into()
}

/// The operator's credential for `zyn_submit`, from `ZYN_SUBMIT_TOKEN`.
///
/// `zyn_submit` wraps whatever it is given as `Authorized::operator` and
/// applies it. Nothing checks a signature, because nothing *can*: the VM trusts
/// an operator intent by definition. Reachable from the public gateway, that
/// made every caller the operator — able to mint unbacked ZEC, credit a deposit
/// that never happened, mark an exit paid, or spend any note whose owner they
/// could guess. So it is closed unless the caller presents this token, and it
/// is closed when no token is configured at all: a console with no lock should
/// not open because somebody forgot to set one.
///
/// Holders' own intents need a different door — one that checks *their*
/// signature — and are refused here until that door exists.
static SUBMIT_TOKEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

fn submit_token() -> Option<&'static str> {
    SUBMIT_TOKEN
        .get_or_init(|| {
            std::env::var("ZYN_SUBMIT_TOKEN")
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| t.len() >= 32)
        })
        .as_deref()
}

/// Tickers a launchpad coin may not wear: the chain's own names and the
/// bridged bases, so "ZEC" on a curve is never mistaken for ZEC (LF-11).
/// Inclusion, not consensus; curves launched before keep their names.
const RESERVED_TICKERS: &[&str] = &[
    "ZEC", "TAZ", "ZYN", "ZCAVE", "REGI", "SOL", "ETH", "BTC", "BOLD", "USDC", "USDT", "USDE", "DAI",
    // ZEAL's wrapped ZEC on Robinhood Chain.
    "ZZEC",
];

/// Why a launch's meta may not be admitted, if it may not. Its ticker (the
/// first 8 bytes) must be 1-8 capitals or digits and then zeros — the form
/// Nap and the app write — so no lower case, stray byte or padding trick
/// can look like a reserved name on screen and not to this check. Then it
/// must not be reserved: on the list, ending in ZY (the bridged `.zy`
/// family), or on the node's own list.
fn ticker_refusal(meta: &[u8; 32], extra: &[String]) -> Option<String> {
    let len = meta[..8].iter().take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit()).count();
    if len == 0 || meta[len..8].iter().any(|b| *b != 0) {
        return Some("a ticker is 1-8 capitals or digits".into());
    }
    let t = std::str::from_utf8(&meta[..len]).expect("ASCII");
    // Wrapped and staked forms of a reserved name too: WETH, STETH, WZEC.
    let base = |t: &str| RESERVED_TICKERS.contains(&t);
    let reserved = base(t)
        || t.strip_prefix('W').is_some_and(base)
        || t.strip_prefix("ST").is_some_and(base)
        || t.ends_with("ZY")
        || extra.iter().any(|e| e == t);
    reserved.then(|| format!("the ticker {t} is reserved for the chain's own assets"))
}

/// More reserved tickers from `ZYN_RESERVED_SYMBOLS`, comma-separated.
fn reserved_extra() -> &'static [String] {
    static EXTRA: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    EXTRA.get_or_init(|| {
        std::env::var("ZYN_RESERVED_SYMBOLS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// What `zyn_submit` will not apply. On mainnet nothing it takes may issue on
/// the caller's word alone (audit M1 of LF-9): ZEC is credited by the node's
/// own bridge pass from what the vault scanner saw, items by `zyn_mintItem`,
/// and the bridges send `DepositCommitted`.
fn operator_door_refusal(chain: u32, op: &Op) -> Option<&'static str> {
    (issues_on_its_word(op) && !objectvm::faucet_open(chain))
        .then_some("on mainnet this door issues nothing: deposits are credited by the bridge from what Zcash shows")
}

/// Whether an operator op makes supply on the submitter's word, with nothing
/// on the ledger behind it. Every op is named and there is no wildcard: a new
/// one does not compile until someone decides whether it issues.
fn issues_on_its_word(op: &Op) -> bool {
    match op {
        Op::Mint { .. } | Op::Deposit { .. } | Op::DepositWithFee { .. } | Op::MintItem { .. } => true,
        // Attested by a bridge daemon watching its own chain, by design; the
        // SOL, ETH, BTC and EVM bridges credit this way through this door.
        Op::DepositCommitted { .. } => false,
        // A holder's own op (refused here anyway, LF-3), or one that
        // configures, settles or moves what already exists.
        Op::Spend { .. } | Op::SettleExit { .. } | Op::Register { .. } | Op::Withdraw { .. } | Op::PlaceOffer { .. }
        | Op::CancelOffer { .. } | Op::TakeOffer { .. } | Op::CreatePool { .. } | Op::AddLiquidity { .. }
        | Op::RemoveLiquidity { .. } | Op::Swap { .. } | Op::Claim { .. } | Op::CreateLaunch { .. } | Op::Commit { .. }
        | Op::SetFees { .. } | Op::RegisterCollection { .. } | Op::List { .. } | Op::Redeem { .. } | Op::CreateCurve { .. }
        | Op::CurveTrade { .. } | Op::SetCurveTerms { .. } | Op::Route { .. } | Op::GateSale { .. } | Op::AllowBuyers { .. }
        | Op::SetDao { .. } | Op::DaoClock { .. } | Op::SetDaoTerms { .. } | Op::MemberPass { .. } | Op::Propose { .. }
        | Op::Vote { .. } | Op::SetZynTrack { .. } | Op::ProposeZyn { .. } | Op::TeamVote { .. } | Op::SetCurveQuote { .. }
        | Op::SetSale { .. } | Op::BuyTickets { .. } | Op::CloseSale { .. } | Op::PostDraw { .. } | Op::ClaimItems { .. }
        | Op::PostOpenMint { .. } | Op::SetOpenTerms { .. } | Op::MintOpen { .. } | Op::SetVoucherCap { .. }
        | Op::FundSaleCredit { .. } | Op::PostCredit { .. } | Op::RedeemCredit { .. } | Op::PostVoucher { .. }
        | Op::ClaimVoucherItems { .. } | Op::RegisterBridged { .. } | Op::ClaimDeposit { .. } | Op::LendList { .. }
        | Op::LendPrices { .. } | Op::LendSupply { .. } | Op::LendWithdraw { .. } | Op::LendOpen { .. } | Op::LendRepay { .. }
        | Op::LendAddCollateral { .. } | Op::LendRemoveCollateral { .. } | Op::LendLimits { .. } | Op::LendRules { .. }
        | Op::LendTime { .. } | Op::LendInsure { .. } | Op::LendBid { .. } | Op::Seal => false,
        // Witnessed notes move what exists, under a holder's signature.
        Op::WitnessBond { .. } | Op::ReleaseBond { .. } | Op::Lock { .. } | Op::Unlock { .. }
        | Op::WitnessedSpend { .. } | Op::ClaimEquivocation { .. } | Op::CloseBond { .. } => false,
        // Programs issue only their own assets, from value already on the
        // ledger or by their own rules, never on the submitter's word.
        Op::SetProgramTerms { .. } | Op::Deploy { .. } | Op::Call { .. } | Op::FundProgram { .. } | Op::Upgrade { .. }
        | Op::UploadCode { .. } => false,
        // Zyn Pay moves a payer's own notes into and out of a schedule, and
        // the clock pays what is due from it.
        Op::PayCreate { .. } | Op::PayTopUp { .. } | Op::PayCancel { .. } | Op::PayOnce { .. } | Op::PayRefund { .. }
        | Op::PayClock { .. } => false,
        // Funds a schedule from a vault deposit: the deposit bridge sends it
        // from what Zcash shows; through this door it would be the word alone.
        Op::PayFund { .. } => true,
    }
}

/// Equal-time comparison, so the check does not leak the token a byte at a
/// time to someone timing refusals.
fn token_matches(given: &str, want: &str) -> bool {
    let (a, b) = (given.as_bytes(), want.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn handle(
    body: &str,
    node: &Arc<Mutex<Node<ObjectVm>>>,
    journal: &Arc<Mutex<Journal>>,
    anchoring: bool,
    pub_log: &Arc<Mutex<Published>>,
    dir: &str,
    chain: u32,
    da_dir: Option<&std::path::Path>,
    sync: &Arc<Mutex<SyncProgress>>,
    vault: Option<&(
        zyn_custody::shielded::VaultKeys,
        zcash_protocol::consensus::NetworkType,
    )>,
    client: &str,
) -> String {
    let method = field(body, "method").unwrap_or_default();
    match method.as_str() {
        // Programs (`zynzapd::program_rpc`): records, code, terms, read-only
        // views and events. Public reads, like the market's.
        "zyn_program" => {
            let program = field(body, "program");
            let n = node.lock().unwrap();
            program_reply(zynzapd::program_rpc::rpc_program(n.state(), program.as_deref()))
        }
        "zyn_code" => {
            let code = field(body, "code");
            let n = node.lock().unwrap();
            program_reply(zynzapd::program_rpc::rpc_code(n.state(), code.as_deref()))
        }
        "zyn_programTerms" => {
            let n = node.lock().unwrap();
            program_reply(Ok(zynzapd::program_rpc::terms(n.state())))
        }
        "zyn_view" => {
            let (program, input, max_cycles) = (field(body, "program"), field(body, "input"), field(body, "max_cycles"));
            // Views hold the node while they run: their cycles are budgeted
            // per client and in all, per second.
            // Reserved before waiting on the node, so views waiting together
            // cannot overspend; what a view did not use is handed back.
            let Some((budget, second)) = VIEW_BUDGET.lock().unwrap_or_else(|p| p.into_inner()).take(client, now_secs()) else {
                return err("too many views this second; try again shortly");
            };
            // On the copy views read, not the node: a view never holds it.
            let snapshot = VIEW_STATE.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let vm = match snapshot {
                Some(v) => v,
                None => {
                    // The first view before any copy: make it with the node
                    // held, and keep one another thread made meanwhile.
                    let n = node.lock().unwrap();
                    let mut g = VIEW_STATE.lock().unwrap_or_else(|p| p.into_inner());
                    g.get_or_insert_with(|| Arc::new(n.state().view_state())).clone()
                }
            };
            let r = zynzapd::program_rpc::rpc_view(&vm, program.as_deref(), input.as_deref(), max_cycles.as_deref(), budget);
            // A view that failed in its program keeps its whole budget spent;
            // one refused before running spent nothing.
            let used = match &r {
                Ok(v) => v["cycles"].as_u64().unwrap_or(budget),
                Err(_) => 0,
            };
            VIEW_BUDGET.lock().unwrap_or_else(|p| p.into_inner()).refund(client, second, budget.saturating_sub(used));
            program_reply(r)
        }
        "zyn_programEvents" => {
            let (program, after_seq, topic, limit) = (field(body, "program"), field(body, "after_seq"), field(body, "topic"), field(body, "limit"));
            program_reply(zynzapd::program_rpc::rpc_events(&program_events(), program.as_deref(), after_seq.as_deref(), topic.as_deref(), limit.as_deref()))
        }
        "zyn_status" => {
            let n = node.lock().unwrap();
            let anchors = recent_anchors(da_dir, chain, 1);
            let sync = sync.lock().map(|g| SyncProgress {
                synced_to: g.synced_to,
                target: g.target,
                error: g.error.clone(),
            }).unwrap_or_default();
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}",
                status_json(n.state(), anchoring, anchors.last(), &sync)
            )
        }
        // The epoch-to-Zcash mapping. This is the one thing worth checking
        // from away from a desk: whether roots are still landing.
        "zyn_anchors" => {
            let rows: Vec<String> = recent_anchors(da_dir, chain, 10)
                .iter()
                .map(|a| {
                    format!(
                        "{{\"epoch\":{},\"height\":{},\"txid\":\"{}\",\"root\":\"{}\"}}",
                        a.epoch,
                        a.height,
                        escape(&a.txid),
                        hex(&a.root)
                    )
                })
                .collect();
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":[{}]}}",
                rows.join(",")
            )
        }
        // Resting listings. A listing is already public — it is an offer to
        // the world — so serving it discloses nothing the marketplace does
        // not. The seller is not named: that stays with the operator.
        "zyn_offers" => {
            let n = node.lock().unwrap();
            let vm = n.state();
            let rows: Vec<String> = vm
                .offers
                .iter()
                .take(1000)
                .map(|(item, o)| {
                    let asset = vm.live.get(item).map(|x| x.asset).unwrap_or([0u8; 32]);
                    let info = vm.market.items.get(&asset);
                    let fee = vm
                        .market
                        .terms_for(&asset)
                        .and_then(|(_, t)| objectvm::market::fee_of(o.price_amount, t.fee_bps))
                        .unwrap_or(zyn_vm::Fixed::ZERO);
                    let listing = vm.market.listings.get(item);
                    format!(
                        "{{\"item\":\"{}\",\"asset\":\"{}\",\"collection\":\"{}\",\"serial\":{},\"price_asset\":\"{}\",\"price\":\"{}\",\"price_raw\":\"{}\",\"fee_raw\":\"{}\",\"pay_raw\":{},\"nullifier\":\"{}\",\"expires_at_epoch\":{}}}",
                        hex(item),
                        hex(&asset),
                        info.map(|i| hex(&i.collection)).unwrap_or_default(),
                        info.map(|i| i.serial as i64).unwrap_or(-1),
                        hex(&o.price_asset),
                        o.price_amount,
                        o.price_amount.0,
                        fee.0,
                        // Checked: the price is the seller's to choose, and a
                        // sum that overflowed here panicked holding the node
                        // lock, which stopped every thread after it (RPC-1).
                        o.price_amount.0.checked_add(fee.0).map_or("null".to_string(), |t| format!("\"{t}\"")),
                        listing.map(|l| hex(&l.nullifier)).unwrap_or_default(),
                        o.expires_at_epoch
                    )
                })
                .collect();
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"total\":{},\"offers\":[{}]}}}}",
                vm.offers.len(),
                rows.join(",")
            )
        }
        // Which collection and serial an item asset is. Public: an item's
        // identity is in the collection's manifest already.
        "zyn_items" => {
            let Some(list) = field(body, "assets") else {
                return err("no assets");
            };
            let n = node.lock().unwrap();
            let vm = n.state();
            let mut rows = Vec::new();
            for a in list.split(',').filter(|s| !s.is_empty()).take(512) {
                let Some(asset) = unhex(a).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                    return err("an asset is not 32 hex bytes");
                };
                if let Some(i) = vm.market.items.get(&asset) {
                    rows.push(format!(
                        "{{\"asset\":\"{}\",\"collection\":\"{}\",\"serial\":{}}}",
                        hex(&asset),
                        hex(&i.collection),
                        i.serial
                    ));
                }
            }
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":[{}]}}", rows.join(","))
        }
        // The primary sale's delivery, on the operator's token: mint one item
        // to a buyer, sealed to the viewing key they registered.
        "zyn_mintItem" => {
            match submit_token() {
                Some(want) if token_matches(&field(body, "token").unwrap_or_default(), want) => {}
                _ => return err("zyn_mintItem is the operator's and needs the operator's token"),
            }
            let (Some(collection), Some(owner)) = (
                field(body, "collection").and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok()),
                field(body, "owner").and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok()),
            ) else {
                return err("collection and owner are 32 hex bytes");
            };
            let Some(serial) = field(body, "serial").and_then(|s| s.parse::<u32>().ok()) else {
                return err("serial is a number, as a string");
            };
            let op = {
                use rand::RngCore;
                let (mut nonce, mut eph) = ([0u8; 32], [0u8; 32]);
                rand::rngs::OsRng.fill_bytes(&mut nonce);
                rand::rngs::OsRng.fill_bytes(&mut eph);
                let n = node.lock().unwrap();
                match objectvm::primary::mint_item(
                    n.state(),
                    collection,
                    serial,
                    owner,
                    nonce,
                    zyn_vm::note_enc::StaticSecret::from(eph),
                ) {
                    Ok(op) => op,
                    Err(e) => return err(e),
                }
            };
            let receipts = apply_operator(&op, node, journal, pub_log, dir, chain);
            zynzapd::object_receipts::result_body(&receipts)
        }
        // The market's public face: every pool's reserves and every sale's
        // terms and raise. What a market cannot work without, and nothing
        // about who is in it (`objectvm::market`).
        // A launchpad token's price points, for its chart and fill feed.
        "zyn_history" => {
            let Some(token) = field(body, "token").and_then(|h| unhex(&h)).and_then(|v| <[u8; 32]>::try_from(v).ok()) else {
                return err("zyn_history needs the token's 64-hex address");
            };
            let since = field(body, "since").and_then(|s| s.parse().ok()).unwrap_or(0u64);
            let rows: Vec<String> = HISTORY
                .get()
                .and_then(|h| h.lock().ok())
                .map(|h| h.for_token(&token, since, 5_000).into_iter().map(|p| p.json().to_string()).collect())
                .unwrap_or_default();
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":[{}]}}", rows.join(","))
        }
        // Per token: first seen, last moved, price an hour and a day ago, a
        // day's volume. What a gallery sorts by.
        "zyn_curveStats" => {
            // Every point of every coin, so once per 10 s, not per visitor.
            static STATS: Mutex<Option<(u64, String)>> = Mutex::new(None);
            let now = now_secs();
            let cached = STATS.lock().unwrap().as_ref().filter(|(at, _)| now < at + 10).map(|(_, v)| v.clone());
            let stats = match cached {
                Some(v) => v,
                None => {
                    let v = HISTORY.get().and_then(|h| h.lock().ok()).map(|h| h.stats(now)).unwrap_or(serde_json::json!([])).to_string();
                    *STATS.lock().unwrap() = Some((now, v.clone()));
                    v
                }
            };
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", stats)
        }
        // Zyn Lend, public: pools, rates, posted prices and open auction lots
        // (a lot never names whose position it was).
        // Only ever the last seal's figures: the live state would show one
        // action's effect on its own. A node that has not sealed since it
        // first started says so for the seconds until it does.
        "zyn_lendMarkets" => {
            let snap = LEND_SNAPSHOT.lock().unwrap().as_ref().map(|(_, v)| v.clone());
            // Nothing listed (mainnet before its first deposit): no snapshot
            // is ever taken, and an empty market has nothing to hide, so it
            // is answered as it is — `guarded: false`, no pools.
            let snap = snap.or_else(|| node.lock().ok().filter(|n| n.state().market.lend.listed.is_empty()).map(|n| lend_markets_json(n.state())));
            match snap {
                Some(v) => format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", v),
                None => "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32000,\"message\":\"lending figures are published at the next seal\"}}".to_string(),
            }
        }
        // Positions by id. An id is `lend_source(owner, nonce)`, which only
        // its owner can derive, so asking reveals nothing to anyone else.
        "zyn_lendPositions" => {
            let Some(list) = field(body, "ids") else {
                return err("no ids");
            };
            let n = node.lock().unwrap();
            let mut rows = Vec::new();
            for id in list.split(',').filter(|s| !s.is_empty()).take(256) {
                let Some(key) = unhex(id).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                    return err("an id is not 32 hex bytes");
                };
                if let Some(v) = lend_position_json(n.state(), &key) {
                    rows.push(v);
                }
            }
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", serde_json::Value::Array(rows))
        }
        // Zyn Pay, by id. A schedule id is `schedule_id(payer, nonce)` and a
        // payment id derives from it or from the payer's nonce, so only the
        // payer and the payee it was handed to can ask. The payer is never
        // in the answer.
        // The public locks and vesting grants a payer (a hidden account)
        // made, by id, newest first: what lets the holder of a stop key find
        // their grants again. Open: public schedules are public by id
        // already, and a private one is never listed.
        "zyn_payByPayer" => {
            let Some(payer) = field(body, "payer")
                .map(|p| p.trim().to_string())
                .filter(|p| p.len() == 64)
                .and_then(|p| unhex(&p))
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
            else {
                return err("payer must be 64 hex characters");
            };
            let ids = {
                let n = node.lock().unwrap();
                with_payer_index(|ix| {
                    ix.catch_up(&n.state().market.pay);
                    ix.of(&payer, PAY_BY_PAYER_MAX)
                })
            };
            let ids: Vec<String> = ids.iter().map(|id| hex(id)).collect();
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", serde_json::json!({ "ids": ids }))
        }
        "zyn_paySchedules" | "zyn_payPayments" => {
            let Some(list) = field(body, "ids") else {
                return err("no ids");
            };
            let n = node.lock().unwrap();
            let pay = &n.state().market.pay;
            // After the node lock, as the bridge pass takes them.
            let intakes = pay_intakes().lock().unwrap();
            let mut rows = Vec::new();
            for id in list.split(',').filter(|s| !s.is_empty()).take(256) {
                let Some(key) = unhex(id).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                    return err("an id is not 32 hex bytes");
                };
                if method == "zyn_paySchedules" {
                    if let Some(s) = pay.schedules.get(&key) {
                        let planned = intakes.get(&key).and_then(|i| i.terms.periods);
                        rows.push(pay_schedule_json(&key, s, planned));
                    }
                } else if let Some(r) = pay.payments.get(&key) {
                    rows.push(pay_payment_json(&key, r));
                }
            }
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", serde_json::Value::Array(rows))
        }
        "zyn_market" => {
            let n = node.lock().unwrap();
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}",
                market_json(n.state(), n.policy().max_seconds_per_epoch)
            )
        }
        // Where to pay an account: its registered viewing key. Public by
        // design — it is in the state root already, and a payer who cannot
        // read it cannot address a note to anyone.
        // Offline payments: a locked note's proof against the latest
        // snapshot root. Asked with the note's opening, which only its
        // holder and its sender know, so a stranger holding a published
        // commitment cannot learn whose it is.
        "zyn_witnessProof" => {
            let get = |k: &str| field(body, k).and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok());
            let (Some(asset), Some(owner), Some(nonce)) = (get("asset"), get("owner"), get("nonce")) else {
                return err("asset, owner and nonce are 32 hex bytes each");
            };
            let Some(amount) = field(body, "amount").and_then(|a| a.parse::<i128>().ok()) else {
                return err("amount is a decimal string of base units");
            };
            let note = zyn_vm::object::Note { asset, amount: zyn_vm::Fixed(amount), owner, nonce };
            let Ok(c) = zyn_vm::object::commitment(&note) else {
                return err("that is not a note");
            };
            match witness_proof_cache(node).and_then(|cache| cache.prove(&c)) {
                Some(p) => format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", zynzapd::witness::lock_proof_json(&p)),
                None => err("that note was not locked at the latest snapshot; snapshots are every 360 epochs"),
            }
        }
        // The recent snapshot roots, oldest first: what a recipient holds to
        // check a lock proof offline.
        "zyn_witnessRoots" => {
            let n = node.lock().unwrap();
            let vm = n.state();
            let rows: Vec<String> = vm.witness.roots.iter().map(|(e, r)| format!("{{\"epoch\":{e},\"root\":\"{}\"}}", hex(r))).collect();
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"epoch\":{},\"active\":{},\"roots\":[{}]}}}}",
                vm.epoch,
                vm.witness_active(),
                rows.join(",")
            )
        }
        "zyn_viewingKey" => {
            let Some(account) = field(body, "account")
                .and_then(|h| unhex(&h))
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
            else {
                return err("account is not 32 hex bytes");
            };
            let n = node.lock().unwrap();
            match n.state().viewing.get(&account) {
                Some(v) => format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"viewing\":\"{}\"}}}}",
                    hex(v)
                ),
                None => err("that account has not registered where to be paid, so nothing can be sent to it yet"),
            }
        }
        // What the ledger owes, by claim id. Ids derive from a nonce only
        // the owner holds, so this answers the owner and nobody else — there
        // is deliberately no "claims for this account" to ask.
        // A sale's tickets (§144). By `collection`: every ticket in the order
        // the draw runs over — ids only, which nobody but each buyer can link
        // to anyone. By `ids`: just those, for a wallet finding its own.
        // An account's place on a gated sale's list, by its blinded key
        // (`sale::allow_key`): listed or not, and tickets bought so far — what
        // a wallet needs to price its next ticket.
        "zyn_saleAllow" => {
            let get = |k: &str| field(body, k).and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok());
            let (Some(collection), Some(key)) = (get("collection"), get("key")) else {
                return err("zyn_saleAllow needs a collection and a key");
            };
            let n = node.lock().unwrap();
            let market = &n.state().market;
            let gate = market.sale_gates.get(&collection);
            let on_list = gate.is_some_and(|g| g.allowed.contains_key(&key));
            // Open-mint terms (§187): this account's price there, and how many
            // it has minted of the most one account may.
            let open = market.open_terms.get(&collection).map(|o| {
                let open_price = market.sales.get(&collection).map_or(0, |s| s.open_price.0);
                serde_json::json!({
                    "price": (if on_list { o.listed_price.0 } else { open_price }).to_string(),
                    "minted": o.minted.get(&key).copied().unwrap_or(0),
                    "cap": o.cap,
                })
            });
            let v = serde_json::json!({
                "gated": gate.is_some(),
                "listed": gate.is_none_or(|g| g.allowed.contains_key(&key)),
                "bought": gate.and_then(|g| g.allowed.get(&key)).copied().unwrap_or(0),
                "base": gate.map(|g| g.base),
                "open": open,
            });
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{v}}}")
        }
        // Sale credit (§182), by the blinded keys only the wallet can derive:
        // what it holds (`credit_key`) and which of its burns' credit waits
        // (`credit_pending_key`, comma-separated, at most 64).
        "zyn_saleCredit" => {
            let get = |k: &str| field(body, k).and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok());
            let Some(collection) = get("collection") else {
                return err("zyn_saleCredit needs a collection");
            };
            let pending: Vec<[u8; 32]> = field(body, "pending")
                .unwrap_or_default()
                .split(',')
                .filter(|k| !k.is_empty())
                .take(64)
                .filter_map(|k| unhex(k).and_then(|b| <[u8; 32]>::try_from(b).ok()))
                .collect();
            let n = node.lock().unwrap();
            let c = &n.state().market.credits;
            let v = serde_json::json!({
                "budget": c.budgets.get(&collection).map_or(0, |b| b.0).to_string(),
                "held": get("key").and_then(|k| c.held.get(&k)).map_or(0, |h| h.0).to_string(),
                "pending": pending.iter().filter_map(|k| c.pending.get(k).map(|a| serde_json::json!({ "key": hex(k), "amount": a.0.to_string() }))).collect::<Vec<_>>(),
            });
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{v}}}")
        }
        // A collection's DAO (§172): terms, treasury, how many passes are live,
        // and every proposal with its tallies. Which items voted or hold a
        // pass is not in it.
        "zyn_dao" => {
            let Some(collection) = field(body, "collection").and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                return err("zyn_dao needs a collection");
            };
            let n = node.lock().unwrap();
            let st = n.state();
            let Some(d) = st.market.daos.get(&collection) else {
                return format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", serde_json::json!({ "set": false }));
            };
            let proposals: Vec<serde_json::Value> = d.proposals.iter().rev().map(|(id, p)| {
                let until = match p.state { objectvm::dao::State::Backing { until } | objectvm::dao::State::Voting { until } => Some(until), _ => None };
                // A strict proposal's own terms: what it needs, against the
                // items outstanding when its vote opened (§173).
                let terms = p.terms.map(|t| serde_json::json!({
                    "backers": t.backers, "window_blocks": t.window, "quorum_bps": t.quorum_bps, "base": t.base,
                    "quorum": ((t.base as u64 * t.quorum_bps as u64).div_ceil(10_000)).max(1),
                }));
                serde_json::json!({
                    "id": id, "text": hex(&p.text), "state": p.state.word(), "until": until, "strict": p.terms.is_some(), "terms": terms,
                    "pay": p.pay.map(|x| serde_json::json!({ "asset": hex(&x.asset), "amount": x.amount.0.to_string(), "to": hex(&x.to) })),
                    "backers": p.backers.len(), "yes": p.yes.len(), "no": p.no.len(),
                    // The Zyn track (§176): which track, and the team's vote so far.
                    "track": if p.zyn.is_some() { "zyn" } else { "collection" },
                    "team": p.zyn.map(|t| match t { objectvm::dao::YES => "yes", objectvm::dao::NO => "no", _ => "none" }),
                })
            }).collect();
            let v = serde_json::json!({
                "set": true, "epoch": st.epoch, "epoch_seconds": n.policy().max_seconds_per_epoch,
                "strict": d.strict.is_some(), "frozen": d.strict.is_some_and(|x| x.frozen),
                "clock": st.market.dao_clock.map(|(h, x)| serde_json::json!({ "height": h, "hash": hex(&x) })),
                // 75 s a block before NU7, 25 s from it on (§196), at the clock's height.
                "block_seconds": 75 / st.market.dao_clock.map_or(1, |(h, _)| objectvm::dao::blocks_per_old_block(st.chain_id(), h as u64)),
                "backers": d.backers, "voting_epochs": d.voting_epochs, "quorum_bps": d.quorum_bps,
                "outstanding": st.market.collections.get(&collection).map(|t| t.outstanding),
                "treasury": d.treasury.iter().map(|(a, v)| serde_json::json!({ "asset": hex(a), "amount": v.0.to_string() })).collect::<Vec<_>>(),
                "passes": d.passes.keys().filter(|c| st.live.contains_key(*c)).count(),
                "proposals": proposals,
                "zyn": d.zyn.map(|z| serde_json::json!({
                    "team": hex(&z.team), "rule": if z.rule == objectvm::dao::RULE_WEIGHTED { "weighted" } else { "veto" },
                    "share_bps": z.share_bps, "frozen": z.frozen,
                })),
            });
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{v}}}")
        }
        // Whether a pass hash is a live member pass: what the members' chat
        // checks, given the token's hash and nothing else.
        "zyn_memberPass" => {
            let get = |k: &str| field(body, k).and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok());
            let (Some(collection), Some(pass)) = (get("collection"), get("pass")) else {
                return err("zyn_memberPass needs a collection and a pass");
            };
            let n = node.lock().unwrap();
            let v = serde_json::json!({ "member": n.state().pass_valid(&collection, &pass) });
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{v}}}")
        }
        "zyn_tickets" => {
            let n = node.lock().unwrap();
            let tickets = &n.state().market.tickets;
            let row = |id: &[u8; 32], t: &objectvm::sale::Ticket| {
                serde_json::json!({ "ticket": hex(id), "collection": hex(&t.collection), "index": t.index, "epoch": t.epoch, "claimed": t.claimed })
            };
            let rows: Vec<serde_json::Value> = if let Some(list) = field(body, "ids") {
                let mut out = Vec::new();
                for id in list.split(',').filter(|s| !s.is_empty()).take(512) {
                    let Some(key) = unhex(id).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                        return err("an id is not 32 hex bytes");
                    };
                    if let Some(t) = tickets.get(&key) {
                        out.push(row(&key, t));
                    }
                }
                out
            } else if let Some(c) = field(body, "collection").and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok()) {
                let mut all: Vec<(&[u8; 32], &objectvm::sale::Ticket)> = tickets.iter().filter(|(_, t)| t.collection == c).collect();
                all.sort_by_key(|(_, t)| t.index);
                all.into_iter().map(|(id, t)| row(id, t)).collect()
            } else {
                return err("zyn_tickets needs a collection or ids");
            };
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", serde_json::Value::Array(rows))
        }
        // The posted draw and open-mint order (§144), as `zyn-sale-draw`
        // wrote them beside the chain. The chain holds only their roots; a
        // wallet checks what it reads here against those roots before it
        // claims, so this file is a convenience, never a trust.
        "zyn_saleDraw" => {
            let Some(c) = field(body, "collection").and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                return err("zyn_saleDraw needs a collection");
            };
            let kind = match field(body, "kind").as_deref() {
                None | Some("draw") => "draw",
                Some("open") => "open",
                Some(_) => return err("kind is draw or open"),
            };
            let path = std::path::Path::new(dir).join(format!("sale-{}-{kind}.json", hex(&c)));
            match std::fs::read_to_string(&path) {
                Ok(doc) if serde_json::from_str::<serde_json::Value>(&doc).is_ok() => {
                    format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{doc}}}")
                }
                Ok(_) => err("the posted file is damaged"),
                Err(_) => format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}}"),
            }
        }
        // Assets bridged from other chains beside ZEC (§146): what each is,
        // from public facts, so a wallet names and scales it without a list.
        // Committed deposits waiting to be claimed (§146), asked by key. A key
        // derives from a commitment only its depositor can make, so this
        // answers them and nobody else — there is no "deposits for this
        // account" to ask.
        "zyn_waiting" => {
            let Some(list) = field(body, "ids") else {
                return err("no ids");
            };
            let n = node.lock().unwrap();
            let mut rows = Vec::new();
            for id in list.split(',').filter(|s| !s.is_empty()).take(512) {
                let Some(key) = unhex(id).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                    return err("an id is not 32 hex bytes");
                };
                if let Some(w) = n.state().market.waiting.get(&key) {
                    rows.push(serde_json::json!({ "key": hex(&key), "asset": hex(&w.asset), "amount": w.amount.0.to_string() }));
                }
            }
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", serde_json::Value::Array(rows))
        }
        "zyn_bridged" => {
            let n = node.lock().unwrap();
            let rows: Vec<serde_json::Value> = n
                .state()
                .market
                .bridged
                .iter()
                .map(|(a, o)| {
                    serde_json::json!({
                        "asset": hex(a),
                        "network": String::from_utf8_lossy(&o.network),
                        "origin": hex(&o.asset),
                        "decimals": o.decimals,
                        "issued": n.state().issued.get(a).map_or(0, |f| f.0).to_string(),
                    })
                })
                .collect();
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", serde_json::Value::Array(rows))
        }
        // A holder saying where their exit of a bridged asset goes (§146):
        // `keccak(address ‖ salt)` must be what their withdrawal committed
        // to, for an unpaid exit of that asset, or nothing is written. The
        // bridge for that chain reads these through `zyn_bridgeExits`.
        // The private channel's relayers (§158.6): the pools' notes (public:
        // they are on their chains), and a spend relayed so no wallet of the
        // holder's pays for it. Solana's runs in the SOL bridge; each EVM
        // chain's in its `zyn-evm-pool`, chosen by `chain` ("eip155:<id>",
        // listed in ZYN_POOL_RELAYS as chain=url,…). Forwarded as it came;
        // the relayer checks everything it signs.
        "zyn_poolInfo" | "zyn_poolLeaves" | "zyn_poolRelay" => {
            let url = match field(body, "chain").filter(|c| !c.is_empty() && c != "solana") {
                None => std::env::var("ZYN_POOL_RELAY_URL").unwrap_or_else(|_| "http://127.0.0.1:8497".into()),
                Some(c) => {
                    let relays = std::env::var("ZYN_POOL_RELAYS").unwrap_or_default();
                    match relays.split(',').filter_map(|kv| kv.split_once('=')).find(|(k, _)| k.trim() == c) {
                        Some((_, u)) => u.trim().to_string(),
                        None => return err("no private channel for that chain here"),
                    }
                }
            };
            let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(90)).build();
            match agent.post(&url).set("content-type", "application/json").send_string(body) {
                Ok(r) => match r.into_string() {
                    Ok(t) if serde_json::from_str::<serde_json::Value>(&t).is_ok() => format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{t}}}"),
                    _ => err("the pool relayer answered something that is not JSON"),
                },
                Err(ureq::Error::Status(_, r)) => {
                    let why = r.into_string().unwrap_or_default();
                    err(why.chars().take(240).collect::<String>().as_str())
                }
                Err(_) => err("the pool relayer is not running"),
            }
        }
        // The Zyn app's service (zyn-receipts on this host): deposit receipts
        // (a record of a deposit, as an NFT on the chain it came from) and the
        // keyring (an account's key sealed for each linked wallet). Forwarded
        // as it came; the service checks everything itself.
        "zyn_receiptInfo" | "zyn_receiptMint" | "zyn_keyringGet" | "zyn_keyringPut" | "zyn_keyringDelete" => {
            let url = std::env::var("ZYN_RECEIPTS_URL").unwrap_or_else(|_| "http://127.0.0.1:8494".into());
            let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(90)).build();
            match agent.post(&url).set("content-type", "application/json").send_string(body) {
                Ok(r) => match r.into_string() {
                    Ok(t) if serde_json::from_str::<serde_json::Value>(&t).is_ok() => format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{t}}}"),
                    _ => err("the receipt service answered something that is not JSON"),
                },
                Err(ureq::Error::Status(_, r)) => {
                    let why = r.into_string().unwrap_or_default();
                    err(why.chars().take(240).collect::<String>().as_str())
                }
                Err(_) => err("the receipt service is not running"),
            }
        }
        "zyn_bridgeReveal" => {
            let (Some(asset), Some(address), Some(salt)) = (
                field(body, "asset").and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok()),
                field(body, "address").and_then(|h| unhex(h.trim_start_matches("0x"))),
                field(body, "salt").and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok()),
            ) else {
                return err("give the asset, the address (hex) and the salt");
            };
            let commitment = zyn_vm::eip712::keccak(&[&address[..], &salt[..]]);
            let known = {
                let n = node.lock().unwrap();
                let st = n.state();
                let Some(o) = st.market.bridged.get(&asset) else {
                    return err("that asset is not bridged here");
                };
                // Bitcoin exits reveal the output script itself (§154): any
                // standard kind, 22–42 bytes, never an OP_RETURN.
                let ok = if o.network.starts_with(b"bitcoin") {
                    (22..=42).contains(&address.len()) && address[0] != 0x6a
                } else if o.network.starts_with(b"eip155:") {
                    // An address, or a note for that chain's pool (§158.4).
                    address.len() == 20 || zynzapd::sol_bridge::as_pool_destination(&address).is_some()
                } else {
                    // Solana: an address, or a note for the private channel's
                    // pool (§158.4), which the bridge inserts instead of paying.
                    address.len() == 32 || zynzapd::sol_bridge::as_pool_destination(&address).is_some()
                };
                if !ok {
                    return err("that address is the wrong length for its chain");
                }
                st.exits.iter().any(|e| e.paid_by.is_none() && e.asset == asset && e.destination == commitment)
            };
            if !known {
                return err("no unpaid exit names that address and salt");
            }
            let path = std::path::Path::new(dir).join(format!("chain-{chain}.bridge-reveals"));
            let line = format!("{} {} {}", hex(&asset), hex(&address), hex(&salt));
            let have = std::fs::read_to_string(&path).unwrap_or_default();
            if !have.lines().any(|l| l == line) {
                use std::io::Write as _;
                let mut f = match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                    Ok(f) => f,
                    Err(_) => return err("the node could not record that reveal"),
                };
                if writeln!(f, "{line}").is_err() {
                    return err("the node could not record that reveal");
                }
            }
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"revealed\":true}}".to_string()
        }
        // The unpaid exits of one bridged asset, with where each goes when
        // its holder has said (§146). Operator only: a revealed address is
        // for the bridge that pays it, not for the public.
        // Deposit codes a bridge should watch (§154). Bitcoin wallets cannot
        // attach a memo, so each code has its own address — derived from the
        // vault's key and the code — and the bridge needs to know which codes
        // exist. A code names no account; saying "watch this" reveals nothing
        // but that a deposit may come. Public, bounded, remembered on disk.
        "zyn_depositWatch" => {
            let network = field(body, "network").unwrap_or_default();
            let Some(commitment) = field(body, "commitment").and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                return err("give the network and the deposit commitment (64 hex)");
            };
            let known = {
                let n = node.lock().unwrap();
                n.state().market.bridged.values().any(|o| o.network == network.as_bytes() && o.network.starts_with(b"bitcoin"))
            };
            if !known {
                return err("that network has no address-per-deposit bridge here");
            }
            let path = std::path::Path::new(dir).join(format!("chain-{chain}.deposit-watch"));
            let set = WATCHED.get_or_init(|| {
                Mutex::new(std::fs::read_to_string(&path).unwrap_or_default().lines().map(str::to_string).collect())
            });
            let line = format!("{network} {}", hex(&commitment));
            let mut w = set.lock().unwrap();
            if !w.contains(&line) {
                if w.len() >= 200_000 {
                    return err("the deposit watch list is full; try again later");
                }
                if let Err(why) = take_watch(client, now_secs() / 86_400) {
                    return err(why);
                }
                use std::io::Write as _;
                let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else {
                    return err("cannot record the watch");
                };
                if writeln!(f, "{line}").is_err() {
                    return err("cannot record the watch");
                }
                w.insert(line);
            }
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":true}".to_string()
        }
        "zyn_depositWatched" => {
            match submit_token() {
                Some(want) if token_matches(&field(body, "token").unwrap_or_default(), want) => {}
                _ => return err("zyn_depositWatched is the bridge's, and needs the operator's token"),
            }
            let network = field(body, "network").unwrap_or_default();
            let path = std::path::Path::new(dir).join(format!("chain-{chain}.deposit-watch"));
            let rows: Vec<String> = std::fs::read_to_string(&path)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.strip_prefix(&format!("{network} ")).map(|c| format!("\"{c}\"")))
                .collect();
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":[{}]}}", rows.join(","))
        }
        "zyn_bridgeExits" => {
            match submit_token() {
                Some(want) if token_matches(&field(body, "token").unwrap_or_default(), want) => {}
                _ => return err("zyn_bridgeExits is the bridge's, and needs the operator's token"),
            }
            let Some(asset) = field(body, "asset").and_then(|h| unhex(&h)).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                return err("give the asset");
            };
            let path = std::path::Path::new(dir).join(format!("chain-{chain}.bridge-reveals"));
            let reveals: Vec<(Vec<u8>, [u8; 32])> = std::fs::read_to_string(&path)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| {
                    let mut f = l.split_whitespace();
                    let a = unhex(f.next()?)?;
                    if a != asset {
                        return None;
                    }
                    Some((unhex(f.next()?)?, <[u8; 32]>::try_from(unhex(f.next()?)?).ok()?))
                })
                .collect();
            let n = node.lock().unwrap();
            let rows: Vec<serde_json::Value> = n
                .state()
                .exits
                .iter()
                .enumerate()
                .filter(|(_, e)| e.paid_by.is_none() && e.asset == asset)
                .map(|(i, e)| {
                    let to = reveals.iter().find(|(a, s)| zyn_vm::eip712::keccak(&[&a[..], &s[..]]) == e.destination).map(|(a, _)| hex(a));
                    serde_json::json!({ "index": i, "amount": e.amount.0.to_string(), "to": to, "since_epoch": e.since_epoch })
                })
                .collect();
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}}", serde_json::Value::Array(rows))
        }
        "zyn_claims" => {
            let Some(list) = field(body, "ids") else {
                return err("no ids");
            };
            let n = node.lock().unwrap();
            let mut rows = Vec::new();
            for id in list.split(',').filter(|s| !s.is_empty()).take(256) {
                let Some(key) = unhex(id).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                    return err("an id is not 32 hex bytes");
                };
                if let Some(c) = n.state().market.claims.get(&key) {
                    rows.push(format!(
                        "{{\"id\":\"{}\",\"asset\":\"{}\",\"amount\":\"{}\"}}",
                        hex(&key),
                        hex(&c.asset),
                        c.amount.0
                    ));
                }
            }
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":[{}]}}",
                rows.join(",")
            )
        }
        // Everything a wallet needs to rebuild itself, and nothing else.
        "zyn_published" => {
            let p = pub_log.lock().unwrap();
            let outs: Vec<String> = p
                .outputs
                .iter()
                .map(|(c, e, x)| {
                    format!(
                        "{{\"commitment\":\"{}\",\"epk\":\"{}\",\"ciphertext\":\"{}\"}}",
                        c, e, x
                    )
                })
                .collect();
            let nulls: Vec<String> = p.nullifiers.iter().map(|n| format!("\"{}\"", n)).collect();
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"outputs\":[{}],\"nullifiers\":[{}]}}}}",
                outs.join(","),
                nulls.join(",")
            )
        }
        // An intent as `encode_intent` produced it. Hex because this is a
        // devnet console, not a wire protocol.
        "zyn_submit" => {
            match submit_token() {
                None => {
                    return err(
                        "zyn_submit is closed: it applies intents as the operator's, and this \
                         node has no ZYN_SUBMIT_TOKEN configured",
                    )
                }
                Some(want) => {
                    if !token_matches(&field(body, "token").unwrap_or_default(), want) {
                        return err(
                            "zyn_submit applies intents as the operator's and needs the \
                             operator's token",
                        );
                    }
                }
            }
            let Some(hexed) = field(body, "intent") else {
                return err("no intent");
            };
            let Some(bytes) = unhex(&hexed) else {
                return err("intent is not hex");
            };
            let mut d = Decoder::new(&bytes);
            let Some(op) = ObjectVm::decode_intent(&mut d) else {
                return err("intent did not decode");
            };
            if let Some(why) = operator_door_refusal(chain, &op) {
                return err(why);
            }
            // C-2: never journal an op this chain does not take yet.
            if let Some(why) = node.lock().unwrap().state().not_yet_active(&op) {
                return err(why);
            }
            let receipts = apply_operator(&op, node, journal, pub_log, dir, chain);
            zynzapd::object_receipts::result_body(&receipts)
        }
        // Where to send Zcash so it becomes an object for this account.
        //
        // One address per account, so **no memo is needed**: the address is
        // the attribution. That matters because the things people actually
        // pay from -- faucets, exchange withdrawals, most wallets -- cannot
        // set one, and a deposit with no memo is not credited at all.
        //
        // Open rather than signature-gated. The address is derived from the
        // account id by a pure function, so anyone holding the id can already
        // compute it given the vault's public key; gating would protect
        // nothing and would stop a wallet showing a holder where to deposit.
        "zyn_depositAddress" => {
            let Some(keys) = vault.as_ref() else {
                return err("this node custodies no vault, so it has no deposit address");
            };
            let Some(hexed) = field(body, "account") else {
                return err("no account");
            };
            let Some(account) = unhex(&hexed).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                return err("account is not 32 hex bytes");
            };
            // Said plainly, because a deposit to an unregistered account is
            // held rather than credited and a holder should know that before
            // they send rather than after.
            let registered = {
                let n = node.lock().unwrap();
                n.state().viewing.contains_key(&account)
            };
            match remember_issued(&account, registered) {
                Ok(true) => {}
                Ok(false) => {
                    return err("this vault has handed out as many addresses to unregistered accounts as it keeps; register a viewing key first, then ask again")
                }
                Err(e) => eprintln!("zyn-object-node: {e}"),
            }
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"address\":\"{}\",\"registered\":{},\"note\":\"{}\"}}}}",
                keys.0.deposit_address(&account, keys.1),
                registered,
                if registered {
                    "send Zcash here and it becomes an object for this account; no memo needed"
                } else {
                    "this account has not registered a viewing key, so a deposit here is held as owed and credited the moment it does"
                }
            )
        }
        // Which Zyn account a Zcash address belongs to, when it is one of the
        // deposit addresses this vault handed out. What lets a wallet pay a
        // Zyn account by the one address its owner shares for everything:
        // ZEC sent there from Zcash is a deposit, and ZEC.zy or an item sent
        // to it from Zyn is a private transfer to the same account.
        "zyn_resolveAddress" => {
            let Some(keys) = vault.as_ref() else {
                return err("this node custodies no vault, so it hands out no addresses");
            };
            let Some(address) = field(body, "address") else {
                return err("no address");
            };
            let account = match zynzapd::settle::parse_destination(address.trim(), consensus_network(keys.1)) {
                Some(zynzapd::settle::ZcashDestination::Shielded(a)) => keys
                    .0
                    .index_of_address(&a)
                    .and_then(|i| ISSUED.get().and_then(|(reg, _)| reg.lock().ok().and_then(|m| m.get(&i).copied()))),
                Some(_) => None,
                None => return err("not a transparent or unified address for this network"),
            };
            match account {
                Some(a) => format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"account\":\"{}\"}}}}", hex(&a)),
                None => "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"account\":null}}".to_string(),
            }
        }
        // The commitment a withdrawal names, for an address and a salt the
        // holder chose. A pure function, served here because parsing a
        // unified address takes the same Zcash libraries the vault pays with;
        // the address is not stored and says nothing the payout will not.
        "zyn_exitCommitment" | "zyn_exitReveal" => {
            let Some(keys) = vault.as_ref() else {
                return err("this node custodies no vault, so it pays no exits");
            };
            let (Some(address), Some(salt)) = (field(body, "address"), field(body, "salt")) else {
                return err("give an address and a salt");
            };
            let Some(salt) = unhex(&salt).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                return err("the salt is not 32 hex bytes");
            };
            // The canonical form, as for intakes: capped, re-encoded from what
            // it parses to, so the reveals file never holds the caller's own
            // text. The commitment is over the destination, which the
            // re-encoding does not change.
            let (canon, dest) = match canonical_destination(&address, consensus_network(keys.1)) {
                Ok(c) => c,
                Err(e) => return err(&e),
            };
            // The vault's own address can never be paid: its payment would be
            // change, which no custodian counts as the exit (review H1).
            if zynzapd::object_exit::pays_the_vault(keys.0.fvk(), &dest) {
                return err("that is this vault's own address; an exit cannot be paid to it");
            }
            let commitment = zynzapd::settle::zcash_commitment(&dest, &salt);
            if method == "zyn_exitCommitment" {
                return format!(
                    "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"destination\":\"{}\"}}}}",
                    hex(&commitment)
                );
            }
            // A reveal is accepted only for an exit already waiting on it, so
            // this cannot be used to write arbitrary lines into the file the
            // vault pays from — and a reveal is proof, not instruction: it
            // must reproduce the commitment the holder already signed.
            let waiting = {
                let n = node.lock().unwrap();
                exits_to(n.state(), &commitment).iter().any(|i| n.state().exits[*i as usize].paid_by.is_none())
            };
            if !waiting {
                return err("no unpaid exit names that address and salt");
            }
            let reveal = zynzapd::object_exit::Reveal { address: dest, salt };
            if let Some(path) = REVEALS_PATH.get() {
                let _w = REVEALS_WRITE.lock().unwrap_or_else(|e| e.into_inner());
                let known = std::fs::read_to_string(path).unwrap_or_default();
                let line = format!("{canon} {}", hex(&salt));
                if !known.lines().any(|l| l.trim() == line)
                    && append_whole_lines(path, &format!("{line}\n"), reveal_line_whole).is_err()
                {
                    return err("the node could not record that reveal; try again");
                }
            }
            if let Ok(mut v) = NEW_REVEALS.lock() {
                if !v.contains(&reveal) {
                    v.push(reveal);
                }
            }
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"filed\":true}}".to_string()
        }
        // Where a lock or vesting intake stands, for its page: waiting for
        // the payment, scheduled, or sent back to the refund address (and
        // whether that has been paid). Public: it never says an address, a
        // commitment or an amount, and an unknown id reads as waiting.
        "zyn_payIntakeStatus" => {
            let Some(id) = field(body, "intake").and_then(|h| unhex(h.trim())).and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
                return err("intake is not 32 hex bytes");
            };
            let intake = pay_intakes().lock().unwrap().get(&id).cloned();
            let kept = PAY_KEPT.lock().unwrap().contains(&id);
            let status = intake_status(node.lock().unwrap().state(), &id, intake.as_ref(), kept);
            let result = match status {
                IntakeStatus::Waiting => "{\"state\":\"waiting\"}".to_string(),
                IntakeStatus::Scheduled => "{\"state\":\"scheduled\"}".to_string(),
                IntakeStatus::Returned { paid } => format!("{{\"state\":\"returned\",\"paid\":{paid}}}"),
                IntakeStatus::Kept => "{\"state\":\"kept\"}".to_string(),
            };
            format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{result}}}")
        }
        // A lock or vesting grant from any Zcash wallet (scheduled ZEC). The
        // caller names the terms and two destinations; the node commits to
        // both with fresh salts, derives the intake's own deposit address, and
        // files the reveals so the settler can pay them. ZEC sent to that
        // address funds the schedule. Open: it creates no money, only an
        // address and two lines in files bounded below.
        "zyn_payIntake" => {
            use rand::RngCore as _;
            let Some(keys) = vault.as_ref() else {
                return err("this node custodies no vault, so it takes no scheduled payments");
            };
            if let Err(why) = intake_services(pay_services()) {
                return err(why);
            }
            let mut salts = [[0u8; 32]; 2];
            for s in salts.iter_mut() {
                rand::rngs::OsRng.fill_bytes(s);
            }
            let intake = match intake_terms(body, zec_asset(), consensus_network(keys.1), salts) {
                Ok(t) => t,
                Err(e) => return err(&e),
            };
            let intake = PayIntake { created: now_secs(), ..intake };
            let terms = intake.terms;
            if let Err(why) = intake_horizon(&terms, now_secs()) {
                return err(why);
            }
            {
                let n = node.lock().unwrap();
                let now = n.state().market.pay.time;
                if let Err(why) = intake_clock(now, now_secs()) {
                    return err(why);
                }
                if terms.first_due < now {
                    return err("the first release is already past");
                }
                if let Err(why) = n.state().check_terms(&terms) {
                    return err(why);
                }
            }
            let id = objectvm::pay::intake_id(&terms);
            // The file lock first and held to the insert, so the daily rewrite
            // never sees the line without the intake or the intake without the
            // line; the intakes lock only briefly, so the fsync below never
            // holds up the bridge pass.
            let file = PAY_FILE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
            if pay_intakes().lock().unwrap().len() >= MAX_PAY_INTAKES {
                return err("the node holds as many scheduled payments as it can");
            }
            if !INTAKE_RATE.lock().unwrap().allow(std::time::Instant::now()) {
                return err("too many scheduled payments are being set up; try again in a minute");
            }
            // The file first, whole and synced: an address handed out that the
            // node could not remember would take a deposit it cannot attribute.
            let network = consensus_network(keys.1);
            let line = format!("{}\n", intake_line(&intake));
            if append_whole_lines(&pay_intakes_path(dir, chain), &line, |l| parse_intake_line(l, network).is_some()).is_err() {
                return err("the node could not record that scheduled payment");
            }
            // The settler hears of the destinations only once a deposit has
            // funded the intake (see `lodge_funded`).
            pay_intakes().lock().unwrap().insert(id, intake);
            drop(file);
            if let Err(e) = remember_issued(&id, true) {
                eprintln!("zyn-object-node: {e}");
                return err("the node could not record that scheduled payment");
            }
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"intake\":\"{}\",\"address\":\"{}\",\"payout\":\"{}\"}}}}",
                hex(&id),
                keys.0.deposit_address(&id, keys.1),
                hex(&terms.ext.payout)
            )
        }
        // The holders' door. A frame is a signed envelope around one intent,
        // exactly as the journal will record it: `decode_authorized` checks
        // the envelope is for this chain, this program and not expired, that
        // every signature verifies, and that together they cover every
        // account the intent names. A replica runs the same check on the same
        // bytes, so nothing here is taken on the sequencer's word.
        "zyn_submitSigned" => {
            let Some(hexed) = field(body, "frame") else {
                return err("no frame");
            };
            let Some(frame) = unhex(&hexed) else {
                return err("frame is not hex");
            };
            let authorized = {
                let n = node.lock().unwrap();
                match zyn_vm::verify::decode_authorized::<ObjectVm>(&frame, n.state()) {
                    Ok(a) => a,
                    Err(e) => return err(&format!("refused: {e:?}")),
                }
            };
            // An operator frame decodes too, for intents nobody signs. This
            // door is for signatures; the operator's is `zyn_submit`.
            if matches!(authorized.authority(), zyn_vm::verify::Authority::Operator) {
                return err("this door takes a holder's signature, not an operator frame");
            }
            let Some(expiry) = frame_expiry(&frame) else {
                return err("frame is truncated");
            };
            let epoch_now = node.lock().unwrap().state().epoch;
            // A replay is refused before admission, so re-sending someone's
            // applied frames cannot use up their intents for the epoch.
            let act_key = zyn_vm::verify::replay_key::<ObjectVm>(&authorized);
            if let Some(r) = REPLAY.get() {
                let r = r.lock().unwrap();
                if r.contains(&frame_key(&frame)) || r.contains(&act_key) {
                    return err("already applied: this exact authorization has been used");
                }
            }
            if let Op::CreateCurve { meta, .. } | Op::CreateLaunch { meta, .. } = authorized.intent() {
                if let Some(why) = ticker_refusal(meta, reserved_extra()) {
                    return err(&why);
                }
            }
            let refusal = {
                let n = node.lock().unwrap();
                door_refusal(n.state(), authorized.intent(), expiry)
            };
            if let Some(why) = refusal {
                return err(why);
            }
            // Inclusion, not consensus (VM-2, BR-15): an exit the settler
            // cannot pay — a fraction of the asset's unit, or ZEC too small
            // to pay its share of the network fee — is turned away here,
            // before anything is burned. The VM takes the same rule at
            // `exit_rules_from(chain)`; this door applies it now.
            if let Op::Withdraw { asset, amount, .. } = authorized.intent() {
                let why = node.lock().unwrap().state().exit_refusal(asset, *amount);
                if let Some(why) = why {
                    return err(why);
                }
            }
            // Inclusion, not consensus (audit, 6 Oct 2026): an order refunded at
            // the seal costs nothing, so one account could fill a curve's,
            // pool's or the routes' batch with dust every epoch. The
            // sequencer takes at most PER_ACCOUNT_PER_EPOCH intents from one
            // account in one epoch.
            if let Some(why) = admit(epoch_now, &ObjectVm::intent_authorities(authorized.intent())) {
                return err(why);
            }
            // Inclusion, not consensus (§179.6): prices age by the lending
            // clock, so a clock that stopped (its thread down, the host
            // stuck) would keep old prices fresh. Borrowing and taking
            // collateral out wait until it moves again.
            if matches!(authorized.intent(), Op::LendOpen { .. } | Op::LendRemoveCollateral { .. }) {
                let stood = {
                    let n = node.lock().unwrap();
                    let l = &n.state().market.lend;
                    l.v2() && now_secs() > l.time.saturating_add(objectvm::lend::MAX_PRICE_AGE_SECS)
                };
                if stood {
                    return err("lending waits: the lending clock has not moved for five minutes; try again shortly");
                }
            }
            if let Err(why) = pay_stop_clock(node.lock().unwrap().state(), authorized.intent(), now_secs()) {
                return err(why);
            }
            // The free budget is charged last, once every check above has
            // passed, and given back if the replay index or the VM refuses:
            // a refused frame must not spend a slot someone else needed.
            let first_register = match authorized.intent() {
                Op::Register { account, .. } => {
                    !node.lock().unwrap().state().viewing.contains_key(account)
                        && PENDING_ACCOUNTS.lock().map(|p| p.contains(account)).unwrap_or(false)
                }
                _ => false,
            };
            let charge = match charge_free(dir, epoch_now, client, authorized.intent(), first_register) {
                Ok(c) => c,
                Err(why) => return err(why),
            };
            if let Some(r) = REPLAY.get() {
                let mut r = r.lock().unwrap();
                prune_replay(&mut r, epoch_now);
                // Keyed by what was signed, not the signature bytes, so a
                // re-encoded copy of an applied action is the same action.
                // The frame hash stays checked too: entries written before
                // this key existed are frame hashes, and must still refuse.
                // Kept for the ordinary window at most (C-3).
                let until = replay_until(epoch_now, expiry);
                let fresh_frame = r.fresh(frame_key(&frame), until);
                let fresh_act = r.fresh(act_key, until);
                if !fresh_frame || !fresh_act {
                    refund_free(&charge);
                    return err("already applied: this exact authorization has been used");
                }
                // Nothing is applied that the index could forget (RPC-7). The
                // journal is that record: it is fsynced on every intent, and a
                // start reads its last `MAX_FRAME_WINDOW` epochs back into the
                // index (`backfill_act_keys`), which holds every entry still
                // open. So the index file is written in batches (C-3), not on
                // every submission; a save that fails stops the node, as a
                // journal write does.
                if let Err(e) = save_replay_batched(&r, std::path::Path::new(dir), chain) {
                    refund_free(&charge);
                    halt(format!("cannot save the replay index: {e}"));
                    return err("the node could not record this authorization; nothing was applied");
                }
            }
            let receipts = apply_authorized(authorized, node, journal, pub_log, dir, chain);
            // A refusal hands a free intent back, unless a program ran first:
            // that cost the node its cycles, so the slot stays spent.
            let ran = receipts.iter().any(|r| matches!(r, objectvm::Receipt::ProgramFailed { .. }));
            if !receipts.is_empty() && receipts.iter().all(ObjectVm::rejected) && !ran {
                refund_free(&charge);
            }
            zynzapd::object_receipts::result_body(&receipts)
        }
        // Name what this chain serves rather than saying "unknown method".
        // A wallet built for the AMM chains reaches here the moment it asks
        // for `zyn_assets` or `zyn_account`, and a bare refusal reads as an
        // outage; this reads as what it is — a different ledger with a
        // different method table.
        other => err(&unknown_method(other)),
    }
}

/// The latest snapshot's lock and bond trees, built once per snapshot (C-4).
/// The node lock is held only to compare the snapshot's epoch and root and,
/// once per snapshot, to copy it; the trees are built and every proof is
/// answered outside it, in O(log n) hashes. Concurrent askers wait on the
/// cache, never on the node.
fn witness_proof_cache(node: &Arc<Mutex<Node<ObjectVm>>>) -> Option<Arc<objectvm::witness::ProofCache>> {
    static CACHE: Mutex<Option<Arc<objectvm::witness::ProofCache>>> = Mutex::new(None);
    let mut g = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let snapshot = {
        let n = node.lock().unwrap();
        let s = n.state().witness.snapshot.as_ref()?;
        if let Some(c) = g.as_ref().filter(|c| c.is_for(s)) {
            return Some(Arc::clone(c));
        }
        s.clone()
    };
    let built = Arc::new(objectvm::witness::ProofCache::new(&snapshot));
    *g = Some(Arc::clone(&built));
    Some(built)
}

/// Why a method this ledger does not serve was refused.
///
/// A wallet built for the AMM chains reaches here the moment it asks for
/// `zyn_assets` or `zyn_account`, and shows the holder whatever this says. A
/// bare "unknown method" reads as an outage and sends someone looking for a
/// fault that does not exist; naming the ledger and its method table says what
/// actually happened — they reached a different chain.
fn unknown_method(method: &str) -> String {
    let named = if method.is_empty() {
        "that method".to_string()
    } else {
        escape(method)
    };
    format!(
        "this chain is an object ledger and does not serve {named}. It serves \
         zyn_status, zyn_published, zyn_submitSigned, zyn_anchors, zyn_offers, zyn_market, zyn_tickets, zyn_saleDraw, zyn_bridged, zyn_waiting, zyn_bridgeReveal, zyn_lendMarkets, zyn_lendPositions, zyn_claims, zyn_depositAddress, zyn_resolveAddress, zyn_viewingKey, zyn_items, zyn_dao, zyn_memberPass, zyn_paySchedules, zyn_payPayments, zyn_payByPayer, zyn_payIntake, zyn_payIntakeStatus, zyn_exitCommitment, zyn_exitReveal, zyn_program, zyn_code, zyn_programTerms, zyn_view and zyn_programEvents"
    )
}





fn program_reply(r: Result<serde_json::Value, String>) -> String {
    match r {
        Ok(v) => format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{v}}}"),
        Err(why) => err(&why),
    }
}

fn err(why: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{{\"code\":-32600,\"message\":\"{}\"}}}}",
        why
    )
}

/// Pull one string field out of a JSON body without a parser.
fn field(body: &str, name: &str) -> Option<String> {
    let key = format!("\"{}\"", name);
    let at = body.find(&key)? + key.len();
    let rest = &body[at..];
    let colon = rest.find(':')? + 1;
    let rest = rest[colon..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// The most a request may be. An intent is a few hundred bytes; this is
/// generous and still small enough that a thousand of them cannot matter.
const MAX_REQUEST: usize = 256 * 1024;

/// How long one connection may take. Without it a client that opens a socket
/// and says nothing holds a thread forever, and enough of them hold all of
/// them. nginx caps the public route, but this process also listens on
/// loopback and should not depend on something in front of it.
const CONN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The deposit bridge's own state: where it has looked, and what it owes.
///
/// Opt-in and all-or-nothing, like anchoring. Without `ZYN_BRIDGE_SEED` there
/// is no bridge and the banner says objects are unbacked — which was true and
/// said so for as long as the bridge did not exist. Turning it on with a seed
/// that is not the one previous deposits used would rebuild *different*
/// objects for them, so the seed is as much a part of the chain's identity as
/// its id (see `object_ingress`).
struct Bridge {
    seed: Vec<u8>,
    zec: zyn_custody::watcher::AssetId,
    addresses: std::sync::Arc<
        Mutex<std::collections::BTreeMap<[u8; 11], zyn_vm::spec::AccountId>>,
    >,
    watcher: zyn_custody::watcher::Watcher,
    pending: zynzapd::object_ingress::pending::Pending,
}

fn bridge_cursor_path(dir: &str, chain: u32) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("chain-{chain}.bridge"))
}

fn bridge_pending_path(dir: &str, chain: u32) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("chain-{chain}.pending"))
}

/// Write down and announce the notes the vault holds and could not credit to
/// anyone (BR-2) — `chain-<id>.unattributed`, an ALERT line, and the
/// `ZYN_ALERT_URL` webhook when one is set. Every scan result carries its
/// held notes; every one goes through here.
fn record_held(dir: &str, chain: u32, held: &[zyn_custody::shielded::Unattributed]) {
    if held.is_empty() {
        return;
    }
    let path = std::path::Path::new(dir).join(format!("chain-{chain}.unattributed"));
    let mut hook = std::env::var("ZYN_ALERT_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .map(|u| zynzapd::alert::Webhook::new(&u));
    zynzapd::alert::held_notes(hook.as_mut(), chain, &path, held);
}

/// Bridge passes run back to back before the tip is read again.
const BRIDGE_BURST: usize = 400;

/// Where the deposit bridge starts looking.
///
/// Three inputs, and the rule is that the highest wins:
///
/// - **the vault's birth** (`from_height`): nothing below it can be a deposit
///   to this vault. Starting at zero instead means millions of empty steps.
/// - **the floor** (`ZYN_BRIDGE_FROM_HEIGHT`): where the chain this one
///   *replaced* stopped scanning. A vault outlives the ledgers that custody it
///   — chain 11 handed this vault to chain 212, and the AMM mainnet will hand
///   its vault to the object ledger — and every deposit below the handover was
///   the old ledger's to credit. Scanning them again issues them twice: the
///   old chain's holders are owed on both, and each ledger's solvency check
///   passes on its own because each counts only what it issued.
/// - **a saved cursor**: where this bridge got to last time. Above the floor it
///   is simply progress; below it, it predates the floor being set and is
///   raised, because the floor is a statement about ownership and a cursor is
///   only a statement about work.
///
/// The value is the last height already handled, so the first height looked
/// at is one above it.
fn bridge_start(saved: Option<u64>, floor: Option<u64>, from_height: u64) -> u64 {
    let birth = from_height.saturating_sub(1);
    let floor = floor.map(|f| f.saturating_sub(1)).unwrap_or(0);
    saved.unwrap_or(birth).max(birth).max(floor)
}

/// Wire the bridge, if this deployment has a seed to derive from.
///
/// `next_index` comes from the ledger rather than from the cursor file: the
/// VM is the authority on what it has already credited, and a cursor that
/// disagreed with it would be the one thing that could double-credit.
fn build_bridge(
    dir: &str,
    chain: u32,
    confirmations: u64,
    vm: &ObjectVm,
    from_height: u64,
    addresses: std::sync::Arc<
        Mutex<std::collections::BTreeMap<[u8; 11], zyn_vm::spec::AccountId>>,
    >,
) -> Option<Bridge> {
    let seed_hex = std::env::var("ZYN_BRIDGE_SEED").ok().filter(|s| !s.is_empty())?;
    if PAY_INTAKES_UNREADABLE.load(std::sync::atomic::Ordering::SeqCst) {
        eprintln!("zyn-object-node: the scheduled-payment intakes file has a line that does not decode — the bridge stays off");
        return None;
    }
    let Some(seed) = unhex(&seed_hex) else {
        eprintln!("zyn-object-node: ZYN_BRIDGE_SEED is not hex — the bridge stays off");
        return None;
    };
    if seed.len() < 32 {
        eprintln!(
            "zyn-object-node: ZYN_BRIDGE_SEED is {} bytes; 32 or more, or the derived \
             nonces are guessable — the bridge stays off",
            seed.len()
        );
        return None;
    }
    // The same asset id the AMM chains use for bridged ZEC, so one wallet
    // recognises it on either ledger. Overridable, because a chain that
    // custodies a different asset should say so rather than inherit a name.
    let zec = match std::env::var("ZYN_ZEC_ASSET").ok().filter(|s| !s.is_empty()) {
        None => swapvm::types::XZEC,
        Some(h) => match unhex(&h).and_then(|b| <[u8; 32]>::try_from(b).ok()) {
            Some(a) => a,
            None => {
                eprintln!("zyn-object-node: ZYN_ZEC_ASSET is not 32 hex bytes — the bridge stays off");
                return None;
            }
        },
    };

    let saved = std::fs::read_to_string(bridge_cursor_path(dir, chain))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok());
    let floor = std::env::var("ZYN_BRIDGE_FROM_HEIGHT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok());
    let scanned_to = bridge_start(saved, floor, from_height);
    if let Some(f) = floor {
        eprintln!(
            "zyn-object-node: deposits below height {f} belong to the chain this one replaced \
             and are not credited here"
        );
    }
    let pending = std::fs::read(bridge_pending_path(dir, chain))
        .ok()
        .and_then(|b| zynzapd::object_ingress::pending::Pending::decode(&b))
        .unwrap_or_default();

    // A debt below the cursor is one the watcher will never report again, so
    // the cursor must not run ahead of what is still owed.
    let from = match pending.earliest_height() {
        Some(h) => scanned_to.min(h.saturating_sub(1)),
        None => scanned_to,
    };
    if from != scanned_to {
        eprintln!(
            "zyn-object-node: bridge cursor {scanned_to} is ahead of an unpaid debt at \
             {}; rewinding to {from}",
            pending.earliest_height().unwrap_or(0)
        );
    }

    // From here the anchor keeps its hands off anything the bridge has not
    // reached yet (see `BRIDGE_JUDGED`).
    BRIDGE_JUDGED.store(from.saturating_sub(1), std::sync::atomic::Ordering::SeqCst);
    eprintln!(
        "zyn-object-node: deposit bridge ON — scanning from {from}, {} debt(s) outstanding, \
         asset {}",
        pending.len(),
        hex(&zec)
    );
    // Every account already registered gets its deposit address recognised
    // before the first pass, not after it.
    let known = refresh_deposit_addresses(&addresses, vm);
    eprintln!("zyn-object-node: {known} deposit address(es) recognised");
    Some(Bridge {
        seed,
        zec,
        addresses,
        watcher: zyn_custody::watcher::Watcher::resume(
            confirmations,
            vm.deposits.len() as u64,
            from,
        ),
        pending,
    })
}

/// Teach the scanner every registered account's deposit address.
///
/// Derived from the ledger rather than remembered: `deposit_index` is a pure
/// function of the account id, so an account that has registered a viewing key
/// already has a deposit address whether anyone asked for it or not. Rebuilt
/// each pass because accounts register while the node runs, and an address the
/// scanner does not know is a deposit that falls through to the memo rules.
fn refresh_deposit_addresses(
    register: &Mutex<std::collections::BTreeMap<[u8; 11], zyn_vm::spec::AccountId>>,
    vm: &ObjectVm,
) -> usize {
    let Ok(mut map) = register.lock() else {
        return 0;
    };
    for account in vm.viewing.keys() {
        let index = *zyn_custody::shielded::deposit_index(account).as_bytes();
        map.insert(index, *account);
    }
    map.len()
}

/// What the vault holds, unspent, across every pool it uses.
///
/// Summed from the note stores rather than from a scan range: these are the
/// notes the vault still has, so anchors that spent from it are already
/// accounted for. A range sum is not a balance (see `object_bridge`).
fn vault_balance(notes: &zyn_custody::shielded::PoolStores) -> Result<zyn_vm::Fixed, String> {
    let mut held = Vec::new();
    for pool in [
        orchard::ValuePool::Orchard,
        orchard::ValuePool::Ironwood,
    ] {
        held.push(
            notes
                .of(pool)
                .lock()
                .map_err(|_| "note store lock poisoned".to_string())?
                .balance(),
        );
    }
    zatoshi_as_fixed(&held)
}

/// Zatoshi held, summed, in the ledger's own scale — the one every
/// attestation and every issued amount is in (`Fixed`, 1e18 per ZEC, so 1e10
/// per zatoshi). Comparing a raw zatoshi count against those read the vault
/// as ten billion times poorer than it was, and refused the first real
/// deposit as an insolvency (23 Sep, testnet).
fn zatoshi_as_fixed(zatoshi: &[u64]) -> Result<zyn_vm::Fixed, String> {
    const PER_ZAT: i128 = 10_000_000_000;
    let mut total: i128 = 0;
    for z in zatoshi {
        total = total
            .checked_add(*z as i128)
            .ok_or_else(|| "vault balance overflowed".to_string())?;
    }
    total
        .checked_mul(PER_ZAT)
        .map(zyn_vm::Fixed)
        .ok_or_else(|| "vault balance overflowed".to_string())
}

/// One pass of the deposit bridge: look at Zcash, credit what is backed.
///
/// Returns the number of deposits credited. An insolvent vault returns an
/// error and advances nothing — the cursor stays where it was, so the next
/// pass looks at the same range rather than stepping over the evidence.
#[allow(clippy::too_many_arguments)]
fn bridge_pass(
    bridge: &mut Bridge,
    scanner: &zyn_custody::shielded::Scanner,
    notes: &zyn_custody::shielded::PoolStores,
    zebra: &zyn_custody::zebra::Zebra,
    node: &Arc<Mutex<Node<ObjectVm>>>,
    journal: &Arc<Mutex<Journal>>,
    pub_log: &Arc<Mutex<Published>>,
    dir: &str,
    chain: u32,
) -> Result<usize, String> {
    // The height this pass starts at. Debts are recorded against it rather
    // than against where the pass ended: a rewind has to re-cover the whole
    // range a debt could have been in, and the watcher's actions do not carry
    // per-deposit heights.
    let from = bridge.watcher.scanned_to().saturating_add(1);
    let zyn_custody::shielded::Seen { observed, held } = scanner
        .observe(zebra, from)
        .map_err(|e| format!("scan failed: {e:?}"))?;
    // Held, not credited, and not a reason to stop (BR-2): written down and
    // announced before anything else in the pass can fail.
    record_held(dir, chain, &held);
    // `poll` moves the watcher on — its height, the txids it has reported,
    // its credit index — before anything here decides whether to credit. A
    // pass refused below must put all of that back, or the deposit it refused
    // is marked seen and never offered again: a refusal meant to wait became
    // one that skipped (23 Sep, testnet, 0.003 TAZ).
    let before = bridge.watcher.clone();
    let mut actions = bridge
        .watcher
        .poll(&observed)
        .map_err(|e| format!("watcher refused the range: {e:?}"))?;

    // What the vault actually holds, unspent, across both pools. Not the
    // watcher's attestation: that sums one scan range (see `object_bridge`).
    // This figure accounts for the anchors that spent from the vault, which
    // is the whole reason a range sum cannot stand in for it.
    let vault = match vault_balance(notes) {
        Ok(v) => v,
        Err(e) => {
            bridge.watcher = before;
            return Err(e);
        }
    };

    // A deposit to an intake that expired to the archive, or a debt owed to
    // one, brings it back before the pass decides. Accounts with a viewing
    // key are not intakes; the archive is read with no lock held, and each
    // debt is looked up once per run.
    {
        let mut ids: Vec<zyn_vm::spec::AccountId> = actions
            .iter()
            .filter_map(|a| match a {
                zyn_custody::watcher::WatcherAction::Credit { account, .. } => Some(*account),
                _ => None,
            })
            .collect();
        let mut checked = PAY_DEBTS_CHECKED.lock().unwrap();
        ids.extend(bridge.pending.debts().iter().map(|d| d.account).filter(|a| checked.insert(*a)));
        drop(checked);
        if let Ok(n) = node.lock() {
            ids.retain(|a| !n.state().viewing.contains_key(a));
        }
        if !ids.is_empty() {
            restore_archived(ids);
        }
    }

    // Retries go down the same road as live credits, deliberately: a retry
    // with its own path would be a path nothing tests.
    let decided = {
        let Ok(n) = node.lock() else {
            bridge.watcher = before;
            return Err("node lock poisoned".to_string());
        };
        let vm = n.state();
        refresh_deposit_addresses(&bridge.addresses, vm);
        // Debts owed to an intake id replay too, once the intake is known
        // (a repaired intakes file brings its deposit back to PayFund).
        {
            let known = pay_intakes().lock().unwrap();
            actions.extend(bridge.pending.replayable_with(vm, |a| known.contains_key(a)));
        }
        if actions.is_empty() {
            // Nothing to credit, but the watcher still moved. Writing the
            // cursor down here is what stops a restart from rescanning every
            // empty block since the last deposit — which on a quiet chain is
            // all of them.
            let _ = std::fs::write(
                bridge_cursor_path(dir, chain),
                bridge.watcher.scanned_to().to_string(),
            );
            return Ok(0);
        }
        {
            // Only the intakes these actions credit, not the whole registry.
            let intakes: std::collections::BTreeMap<_, _> = {
                let all = pay_intakes().lock().unwrap();
                actions
                    .iter()
                    .filter_map(|a| match a {
                        zyn_custody::watcher::WatcherAction::Credit { account, .. } => {
                            all.get(account).map(|i| (*account, i.terms))
                        }
                        _ => None,
                    })
                    .collect()
            };
            zynzapd::object_bridge::decide(vm, &bridge.seed, bridge.zec, &actions, vault, &intakes)
        }
    };

    let items = match decided {
        zynzapd::object_bridge::Pass::Insolvent {
            asset,
            observed,
            issued,
        } => {
            // No intent repairs this, and crediting on would deepen a hole
            // rather than fill it. The watcher goes back to where this pass
            // began, so the same range is judged again once the vault covers
            // it. Both figures in the message, always: which side is short
            // is the whole diagnosis.
            bridge.watcher = before;
            return Err(format!(
                "INSOLVENT: the check saw {observed:?} of asset {} against a vault holding \
                 {vault:?} and {issued:?} issued. Nothing was credited and the cursor did not move",
                hex(&asset.unwrap_or(bridge.zec))
            ));
        }
        zynzapd::object_bridge::Pass::Unverifiable { asset } => {
            bridge.watcher = before;
            return Err(format!(
                "a deposit arrived in asset {} whose backing this bridge cannot check. \
                 Nothing was credited",
                hex(&asset)
            ));
        }
        zynzapd::object_bridge::Pass::Apply(items) => items,
    };

    let mut credited = 0usize;
    for item in items {
        match item {
            zynzapd::object_bridge::Decided::Credit { op, txid } => {
                let receipts = apply_operator(&op, node, journal, pub_log, dir, chain);
                if receipts.iter().any(ObjectVm::rejected) {
                    eprintln!(
                        "zyn-object-node: the ledger refused the credit for {}: {receipts:?}",
                        hex(&txid)
                    );
                    continue;
                }
                // Settled against a receipt, never against having built the
                // intent: dropping a debt in that window is the loss this
                // whole list exists to prevent.
                bridge.pending.settle(&txid);
                // A funded intake: its destinations go to the settler now, and
                // a deposit the ledger kept whole is written down for its status.
                if let Op::PayFund { terms, .. } = &*op {
                    if node.lock().is_ok_and(|n| pay_fund_kept(n.state(), terms)) {
                        record_kept(&objectvm::pay::intake_id(terms));
                    }
                    lodge_funded(&objectvm::pay::intake_id(terms));
                }
                credited += 1;
                eprintln!("zyn-object-node: credited deposit {}", hex(&txid));
            }
            zynzapd::object_bridge::Decided::Owed {
                account,
                amount,
                txid,
                asset,
            } => {
                bridge.pending.owe_in(account, amount, txid, from, asset);
                eprintln!(
                    "zyn-object-node: deposit {} is owed to an account that has not \
                     registered a viewing key — the ZEC stays in the vault and nothing \
                     expires it",
                    hex(&txid)
                );
            }
            zynzapd::object_bridge::Decided::AlreadyCredited { txid } => {
                // On the ledger already, so the debt (if any) is discharged.
                bridge.pending.settle(&txid);
            }
            zynzapd::object_bridge::Decided::Held { account, amount, txid, asset, why } => {
                if !bridge.pending.owes(&txid) {
                    eprintln!(
                        "zyn-object-node: deposit {} to intake {} is held as owed: {why}",
                        hex(&txid),
                        hex(&account)
                    );
                }
                bridge.pending.owe_in(account, amount, txid, from, asset);
            }
            zynzapd::object_bridge::Decided::Rejected { txid, why } => {
                eprintln!(
                    "zyn-object-node: refused deposit {}: {why}",
                    hex(&txid)
                );
            }
        }
    }

    // Persist the debts before the cursor. If only one of the two survives a
    // crash it must be the list of what is owed: a cursor that is behind
    // costs a rescan, and the VM refuses the duplicate credit anyway.
    let _ = std::fs::write(bridge_pending_path(dir, chain), bridge.pending.encode());
    if let Ok(mut p) = PENDING_ACCOUNTS.lock() {
        *p = bridge.pending.debts().iter().map(|d| d.account).collect();
    }
    PENDING_ZAT.store(
        bridge
            .pending
            .debts()
            .iter()
            .map(|d| (d.amount.0.max(0) / 10_000_000_000) as u64)
            .sum(),
        std::sync::atomic::Ordering::SeqCst,
    );
    let _ = std::fs::write(
        bridge_cursor_path(dir, chain),
        bridge.watcher.scanned_to().to_string(),
    );
    Ok(credited)
}

/// Apply one operator-authorised intent: journal it, apply it, publish it.
///
/// Every intent the node accepts goes through here, whichever door it came in
/// by — the RPC, or the deposit bridge. The bridge could have called
/// `submit_operator` directly and written its own journal record, and it would
/// have worked until the two copies drifted; the journal accounting here is
/// subtle enough (which epoch a record belongs to, the seal that must follow
/// it, the flush that must not be skipped) that a second implementation is a
/// second set of those bugs.
/// Zyn Lend: list one asset named in ZYN_LEND_ASSETS at the design's risk
/// (zyn_lend::params; under rules v2 its v2 numbers, and an asset listed at
/// other numbers is listed again — that changes its risk, never its pool),
/// then set its limits if they differ from the chain's. False while the asset
/// does not exist on Zyn yet: the ledger lends only what it has issued, and a
/// refusal would only fill the journal.
#[allow(clippy::too_many_arguments)]
fn lend_list_named(
    sym: &str,
    asset: &[u8; 32],
    rules_v2: bool,
    limits: Option<objectvm::lend::Limits>,
    node: &Arc<Mutex<Node<ObjectVm>>>,
    journal: &Arc<Mutex<Journal>>,
    pub_log: &Arc<Mutex<Published>>,
    dir: &str,
    chain: u32,
) -> bool {
    use objectvm::zyn_lend::params;
    let risk = match (sym, rules_v2) {
        ("ZEC", false) => params::ZEC,
        ("ETH", false) => params::ETH,
        ("SOL", false) => params::SOL,
        ("ZEC", true) => params::v2::ZEC,
        ("ETH", true) => params::v2::ETH,
        ("SOL", true) => params::v2::SOL,
        ("BOLD", true) => params::v2::BOLD,
        (other, v2) => {
            eprintln!("zyn-object-node: no lending risk defined for {other} under rules {}; not listed", if v2 { 2 } else { 1 });
            return true;
        }
    };
    let (have, issued) = match node.lock() {
        Ok(n) => (n.state().market.lend.listed.get(asset).map(|l| l.risk), n.state().issued.contains_key(asset)),
        Err(_) => return false,
    };
    if have.is_none() && !issued {
        return false;
    }
    if have.is_none() || (rules_v2 && have != Some(risk)) {
        let op = Op::LendList {
            program: zyn_vm::program::lend_list(),
            asset: *asset,
            max_ltv_bps: risk.max_ltv_bps,
            liquidation_bps: risk.liquidation_bps,
            penalty_bps: risk.penalty_bps,
        };
        for r in apply_operator(&op, node, journal, pub_log, dir, chain) {
            match r {
                objectvm::Receipt::Refused(why) => eprintln!("zyn-object-node: listing {sym} for lending refused: {why}"),
                _ => eprintln!("zyn-object-node: {sym} listed for lending"),
            }
        }
    }
    let Some(want) = limits else { return true };
    let have = node.lock().ok().and_then(|n| n.state().market.lend.limits.get(asset).copied());
    if have == Some(want) {
        return true;
    }
    let op = Op::LendLimits { program: zyn_vm::program::lend_list(), asset: *asset, collateral_cap: want.collateral_cap, borrow_cap: want.borrow_cap, min_borrow_usd: want.min_borrow_usd };
    for r in apply_operator(&op, node, journal, pub_log, dir, chain) {
        match r {
            objectvm::Receipt::Refused(why) => eprintln!("zyn-object-node: lending limits for {sym} refused: {why}"),
            _ => eprintln!("zyn-object-node: lending limits set for {sym} (guarded)"),
        }
    }
    true
}

/// Rules v2 are due when they are wanted, guarded mode is on (the ledger
/// refuses them before the first `LendLimits`) and they are not in force yet.
/// On a chain that has issued nothing — mainnet before its first deposit —
/// nothing is listed, so nothing is guarded and nothing is sent: a refused
/// `LendRules` would be journaled at every restart and move the root.
fn lend_rules_due(lend: &objectvm::lend::Lend, wanted: bool) -> bool {
    wanted && lend.guarded && !lend.v2()
}

/// Send `LendRules { version: 2 }` once [`lend_rules_due`]; called at start
/// and again whenever the price thread lists an asset that was waiting.
fn lend_rules_v2_once(
    wanted: bool,
    node: &Arc<Mutex<Node<ObjectVm>>>,
    journal: &Arc<Mutex<Journal>>,
    pub_log: &Arc<Mutex<Published>>,
    dir: &str,
    chain: u32,
) {
    if !node.lock().map(|n| lend_rules_due(&n.state().market.lend, wanted)).unwrap_or(false) {
        return;
    }
    let op = Op::LendRules { program: zyn_vm::program::lend_list(), version: objectvm::lend::RULES_V2 };
    for r in apply_operator(&op, node, journal, pub_log, dir, chain) {
        match r {
            objectvm::Receipt::Refused(why) => eprintln!("zyn-object-node: lending rules v2 refused: {why}"),
            _ => eprintln!("zyn-object-node: lending rules v2 in force"),
        }
    }
}

/// Why a PayFund is not sequenced, if it is one whose terms name another
/// asset than the vault's ZEC.
fn pay_fund_asset(op: &Op, zec: &[u8; 32]) -> Option<&'static str> {
    match op {
        Op::PayFund { terms, .. } if terms.asset != *zec => Some("a scheduled payment is funded only in ZEC"),
        _ => None,
    }
}

fn apply_operator(
    op: &Op,
    node: &Arc<Mutex<Node<ObjectVm>>>,
    journal: &Arc<Mutex<Journal>>,
    pub_log: &Arc<Mutex<Published>>,
    dir: &str,
    chain: u32,
) -> Vec<objectvm::Receipt> {
    apply_authorized(
        zyn_vm::verify::Authorized::operator(op.clone()),
        node,
        journal,
        pub_log,
        dir,
        chain,
    )
}

/// [`apply_operator`] for an intent whose authority has already been
/// established — the operator's, or a holder's verified signature.
///
/// The journal records the envelope exactly as it was authorized. That is what
/// lets a replica re-check a holder's signature rather than take the
/// sequencer's word for it: an operator envelope around a holder's intent is
/// one `decode_authorized` refuses outright.
fn apply_authorized(
    authorized: zyn_vm::verify::Authorized<Op>,
    node: &Arc<Mutex<Node<ObjectVm>>>,
    journal: &Arc<Mutex<Journal>>,
    pub_log: &Arc<Mutex<Published>>,
    dir: &str,
    chain: u32,
) -> Vec<objectvm::Receipt> {
        if let Some(why) = halted() {
            eprintln!("zyn-object-node: refused an intent while halted ({why})");
            return vec![objectvm::Receipt::Refused("the node has stopped taking intents while the operator fixes a fault; nothing was applied")];
        }
        if let Some(why) = fence_gate() {
            eprintln!("zyn-object-node: refused an intent: {why}");
            return vec![objectvm::Receipt::Refused("this sequencer may not sequence right now (fenced, or waiting on its lease); nothing was applied")];
        }
        // The ledger cannot tell ZEC from any other deposited coin, so the
        // node is the guard: a PayFund issues its asset against the vault's
        // ZEC, and none for another asset is ever sequenced, whichever door
        // it came in by (audit, 27 Oct 2026).
        if let Some(why) = pay_fund_asset(authorized.intent(), &zec_asset()) {
            eprintln!("zyn-object-node: refused a PayFund: {why}");
            return vec![objectvm::Receipt::Refused(why)];
        }
        let op = authorized.intent().clone();
        let encoded = zyn_vm::verify::encode_authorized::<ObjectVm>(&authorized);
        let mut n = node.lock().unwrap();
        // What a replica checks, against the state it applies to, under the
        // lock it is applied under. Admission checked a holder's frame
        // earlier, but a seal in between can expire it; and an operator
        // envelope around a holder's intent fails here whichever door it
        // came in by (LF-3). Either way it is never journalled, so no replica
        // is left disagreeing with the sequencer.
        if let Err(e) = zyn_vm::verify::decode_authorized::<ObjectVm>(&encoded, n.state()) {
            eprintln!("zyn-object-node: refused an intent that does not verify where it would apply: {e:?}");
            return vec![objectvm::Receipt::Refused(
                "the authorization does not hold where the intent would apply; nothing was applied",
            )];
        }
        // C-2, whichever door it came in by: an op this chain does not take
        // yet is never journalled, so no follower meets a record it cannot
        // decode. C-6: nor is anything applied past an activation this build
        // does not carry.
        if let Some(why) = n.state().not_yet_active(&op) {
            return vec![objectvm::Receipt::Refused(why)];
        }
        // A program op the VM would refuse before running anything is not
        // journalled either: its payload (up to 96 KiB of code) would stay
        // in the journal for good at nobody's cost. Inclusion, not
        // consensus: the VM makes the same checks (`program_refusal`).
        if let Some(why) = n.state().program_refusal(&op) {
            return vec![objectvm::Receipt::Refused(why)];
        }
        if let Some(why) = activation_hold(n.state(), dir, chain) {
            eprintln!("zyn-object-node: refused an intent: {why}");
            return vec![objectvm::Receipt::Refused("this sequencer waits for the build that carries the next activation; nothing was applied")];
        }
        let step = n.submit(authorized, now_secs());
        with_payer_index(|ix| ix.note(&n.state().market.pay, &op));
        
        // Write the intent down before anything derived from it is served.
        // A chain nobody can replay is a chain nobody can check, and the
        // published root is only meaningful next to the intents that
        // produced it. The seal is recorded too: an epoch whose last
        // record is not a seal is one a verifier refuses, and refusing
        // *here* costs one pass where publishing it halts every replica
        // that reads the bundle.
        {
            // The epoch this intent belongs to, read *before* a seal moves
            // the state on. Taking it afterwards files the intent under
            // the epoch that follows it, and the one it actually closed
            // ends up empty.
            let epoch_for_record = if step.sealed.is_some() {
                n.state().epoch.saturating_sub(1)
            } else {
                n.state().epoch
            };
            let mut j = journal.lock().unwrap();
            // A v2 journal holds *authorized* intents, not raw ones: a
            // replica decodes the envelope and re-checks the authority
            // before applying anything, so writing a bare intent produces
            // a file that reads as unsealed and a bundle no verifier will
            // take. These arrive over the operator's own RPC, so
            // `Authorized::operator` is the honest envelope — it says who
            // vouched for the intent rather than implying a signature
            // nobody made.
            // Applied in memory, maybe not on disk. Whichever write fails,
            // nothing after it is written (no seal, no published outputs, no
            // saved state: `save` does nothing while halted), and the caller
            // is not told it was kept. Whatever did reach the journal is
            // applied at the restart (`replay_journal_tail`).
            const UNRECORDED: &str = "the node stopped before this was safely recorded; whether it applied shows once the node is back";
            if let Err(err) = j.record(epoch_for_record, step.seq, &encoded) {
                halt(format!("could not journal seq {}: {err}", step.seq));
                return vec![objectvm::Receipt::Refused(UNRECORDED)];
            }
            if step.sealed.is_some() {
                let seal = zyn_vm::verify::encode_authorized::<ObjectVm>(
                    &zyn_vm::verify::Authorized::operator(ObjectVm::seal_intent()),
                );
                if let Err(err) = j.record(epoch_for_record, step.seq.saturating_add(1), &seal) {
                    halt(format!("could not journal the seal of epoch {epoch_for_record}: {err}"));
                    return vec![objectvm::Receipt::Refused(UNRECORDED)];
                }
            }
            // Always. The writer buffers, so an intent recorded and not
            // flushed is one a verifier fetching this epoch will not find
            // — and the node had exactly that bug, leaving a file holding
            // nothing but its header.
            if let Err(err) = j.sync() {
                halt(format!("could not flush the journal at seq {}: {err}", step.seq));
                return vec![objectvm::Receipt::Refused(UNRECORDED)];
            }
        }
        // `submit` seals itself when the policy is due, so most seals
        // happen here rather than on the timer. Log from both, or a chain
        // that is working looks like one that is asleep — which cost most
        // of 21 Sep to learn on testnet (A115).
        if step.sealed.is_some() {
            eprintln!(
                "zyn-object-node: sealed epoch {} — root {}",
                n.state().epoch,
                hex(&n.state().state_root())
            );
            take_lend_snapshot(n.state());
            check_books(n.state());
        }
        if !step.receipts.iter().any(ObjectVm::rejected) {
            let mut p = pub_log.lock().unwrap();
            record(&mut p, &op);
            save_published(dir, chain, &p);
        }
        // An intent that sealed applied in the epoch before the seal.
        let applied_in = if step.sealed.is_some() { n.state().epoch.saturating_sub(1) } else { n.state().epoch };
        program_events().record(step.seq, applied_in, &step.receipts);
        // Views also read posted prices and the Zcash clock.
        if step.sealed.is_some() || touches_programs(&step.receipts) || matches!(op, Op::LendPrices { .. } | Op::DaoClock { .. }) {
            refresh_views(n.state());
        }
        save(dir, chain, n.state());
    step.receipts
}

fn serve(mut s: TcpStream, node: Arc<Mutex<Node<ObjectVm>>>, journal: Arc<Mutex<Journal>>, pub_log: Arc<Mutex<Published>>, dir: String, chain: u32, anchoring: bool, da_dir: Option<std::path::PathBuf>, sync: Arc<Mutex<SyncProgress>>, vault: Option<(zyn_custody::shielded::VaultKeys, zcash_protocol::consensus::NetworkType)>) {
    let _ = s.set_read_timeout(Some(CONN_TIMEOUT));
    let _ = s.set_write_timeout(Some(CONN_TIMEOUT));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let Ok(n) = s.read(&mut chunk) else { return };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        // Read no more than could ever be a request. This grew without a
        // ceiling, so a declared Content-Length of a terabyte — or headers
        // that simply never end — grew it until the box ran out of memory,
        // and the box runs the mainnet sequencer too.
        if buf.len() > MAX_REQUEST {
            let _ = s.write_all(
                b"HTTP/1.1 413 Payload Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return;
        }
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
            let want = head
                .split("content-length:")
                .nth(1)
                .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).find(|x| !x.is_empty()))
                .and_then(|d| d.parse::<usize>().ok())
                .unwrap_or(0);
            if want > MAX_REQUEST {
                let _ = s.write_all(
                    b"HTTP/1.1 413 Payload Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                );
                return;
            }
            if buf.len() >= pos + 4 + want {
                let body = String::from_utf8_lossy(&buf[pos + 4..pos + 4 + want]).to_string();
                let client = client_of(&head, s.peer_addr().ok().map(|a| a.ip()), relay_key());
                let out = with_request_id(
                    &body,
                    handle(
                        &body, &node, &journal, anchoring, &pub_log, &dir, chain,
                        da_dir.as_deref(), &sync, vault.as_ref(), &client,
                    ),
                );
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        out.len(),
                        out
                    )
                    .as_bytes(),
                );
                return;
            }
        }
        if buf.len() > 1 << 20 {
            return; // a devnet console does not accept a megabyte
        }
    }
}

/// Answer with the id the request asked under.
///
/// JSON-RPC says a response carries its request's id, and the wallet checks
/// it — an answer to some other question is refused, which is the point. This
/// node answered every request as id 1, so the browser wallet refused every
/// answer an object ledger gave it. Only a number or a plain token string is
/// echoed; anything else keeps 1 rather than splicing caller bytes into JSON.
fn with_request_id(body: &str, out: String) -> String {
    let Some(id) = request_id(body) else {
        return out;
    };
    out.replacen("\"id\":1,", &format!("\"id\":{id},"), 1)
}

fn request_id(body: &str) -> Option<String> {
    let at = body.find("\"id\"")? + 4;
    let rest = body[at..].trim_start().strip_prefix(':')?.trim_start();
    if let Some(q) = rest.strip_prefix('"') {
        let end = q.find('"')?;
        let v = &q[..end];
        let plain = !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        return plain.then(|| format!("\"{v}\""));
    }
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty() && digits.len() <= 15).then_some(digits)
}

fn find(h: &[u8], needle: &[u8]) -> Option<usize> {
    h.windows(needle.len()).position(|w| w == needle)
}

/// `<txid> <account-hex>` per line, `#` comments allowed.
///
/// A shielded deposit with no Zyn memo cannot be credited to anyone, and the
/// scanner refuses to guess. This is where an operator says, out of band, who
/// one belongs to.
fn load_attributions(
    path: &std::path::Path,
) -> Result<std::collections::BTreeMap<[u8; 32], [u8; 32]>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let mut out = std::collections::BTreeMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() != 2 {
            return Err(format!(
                "{} line {}: expected `<txid> <account-hex>`",
                path.display(),
                n + 1
            ));
        }
        let parse = |h: &str| -> Option<[u8; 32]> {
            if h.len() != 64 {
                return None;
            }
            (0..32)
                .map(|i| u8::from_str_radix(h.get(i * 2..i * 2 + 2)?, 16).ok())
                .collect::<Option<Vec<u8>>>()?
                .try_into()
                .ok()
        };
        let (txid, account) = (parse(f[0]), parse(f[1]));
        match (txid, account) {
            (Some(t), Some(a)) => {
                out.insert(t, a);
            }
            _ => {
                return Err(format!(
                    "{} line {}: both fields must be 32 bytes of hex",
                    path.display(),
                    n + 1
                ))
            }
        }
    }
    Ok(out)
}

/// What the note-tree walker has learned, for anyone who asks.
///
/// The walker prints its progress and the settler prints its anchors, which
/// means the one question worth asking from a phone — "is the chain still
/// reaching Zcash, and if not how far behind is it" — could only be answered
/// by reading journald over ssh. The sync thread owns the writes; the RPC
/// reads. Anchors are not duplicated here: they are already on disk in the
/// published index, and a second copy is a second thing that can disagree.
#[derive(Default)]
struct SyncProgress {
    synced_to: u64,
    target: u64,
    /// Why the walk stopped, empty while it is walking. This is the field
    /// that turns "no anchors yet" from a mystery into a cause.
    error: String,
}

/// The asset id this chain custodies as bridged ZEC.
///
/// One definition, read by both the deposit bridge and the exit settler: if
/// they disagreed, money would enter as one asset and be owed as another.
fn zec_asset() -> [u8; 32] {
    match std::env::var("ZYN_ZEC_ASSET").ok().filter(|s| !s.is_empty()) {
        None => swapvm::types::XZEC,
        Some(h) => unhex(&h)
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .unwrap_or(swapvm::types::XZEC),
    }
}

/// Wire the settler, if this deployment has a vault to anchor from.
///
/// Every piece is required: a Zcash node to watch, the vault's viewing key to
/// find its notes, and a custodian quorum to authorise the spend. Missing any
/// one of them is a devnet, not a misconfiguration, so this returns `None`
/// rather than failing — and the caller says which it got.
/// How far under the Zcash tip the DAO clock reads, so a reorg near the tip
/// cannot leave a height on the ledger whose hash Zcash no longer has.
const DAO_CLOCK_DEPTH: u64 = 10;
/// Blocks between clock posts: windows close within about 20 minutes of due.
/// `ZYN_DAO_CLOCK_EVERY` may set it lower (testnet ticks every block).
const DAO_CLOCK_EVERY: u64 = 16;

/// A Zcash node for the DAO clock, from the same settings the bridge uses.
fn dao_clock_zebra() -> Option<zyn_custody::zebra::Zebra> {
    use zyn_custody::zebra::{Network, Zebra};
    let host = std::env::var("ZYN_ZEBRA_HOST").ok()?;
    let port: u16 = std::env::var("ZYN_ZEBRA_PORT").ok()?.parse().ok()?;
    let network = match env("ZYN_NETWORK", "testnet").as_str() {
        "mainnet" => Network::Mainnet,
        _ => Network::Testnet,
    };
    let user = std::env::var("ZYN_ZEBRA_USER").ok();
    let pass = std::env::var("ZYN_ZEBRA_PASSWORD").ok();
    let auth = match (&user, &pass) {
        (Some(u), Some(p)) => Some((u.as_str(), p.as_str())),
        _ => None,
    };
    Zebra::connect(&host, port, auth, network).ok()
}

fn build_anchoring(chain: u32, dir: &str) -> Option<Anchoring> {
    use zyn_custody::zebra::{Network, Zebra};

    let host = std::env::var("ZYN_ZEBRA_HOST").ok()?;
    let port: u16 = std::env::var("ZYN_ZEBRA_PORT").ok()?.parse().ok()?;
    let fvk_hex = std::env::var("ZYN_VAULT_FVK").ok()?;
    let custodians: Vec<String> = std::env::var("ZYN_CUSTODIANS")
        .ok()?
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if custodians.is_empty() {
        return None;
    }
    let threshold: u16 = env("ZYN_CUSTODY_THRESHOLD", "2").parse().ok()?;
    let network = match env("ZYN_NETWORK", "testnet").as_str() {
        "mainnet" => Network::Mainnet,
        _ => Network::Testnet,
    };
    let from_height: u64 = env("ZYN_FROM_HEIGHT", "0").parse().unwrap_or(0);
    let confirmations: u64 = env("ZYN_CONFIRMATIONS", "6").parse().unwrap_or(6);

    let bytes = (0..fvk_hex.len() / 2)
        .map(|i| u8::from_str_radix(fvk_hex.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let fvk = orchard::keys::FullViewingKey::from_bytes(&bytes.try_into().ok()?)?;
    let public = zyn_custody::shares::load_public::<zyn_custody::ceremony::Zcash>(
        std::path::Path::new(&env("ZYN_VAULT_PUBLIC", "/var/lib/zyn/vault-public")),
    )
    .ok()?;
    // Zebra's RPC credentials, if it wants any.
    let user = std::env::var("ZYN_ZEBRA_USER").ok();
    let pass = std::env::var("ZYN_ZEBRA_PASSWORD").ok();
    let auth = match (&user, &pass) {
        (Some(u), Some(p)) => Some((u.as_str(), p.as_str())),
        _ => None,
    };
    // The same trees the account ledger uses, opened by the same code.
    let zebra = Zebra::connect(&host, port, auth.clone(), network).ok()?;
    let notes =
        zynzapd::boot::open_note_trees(std::path::Path::new(dir), chain, &zebra, from_height)
            .map_err(|e| eprintln!("zyn-object-node: {e}"))
            .ok()?;

    // Which account a memo-less shielded deposit belongs to.
    //
    // Without these the tree walk stops dead at the first such deposit —
    // `Unattributable` — and every anchor then fails for want of a note that
    // is sitting on chain a few blocks further on. The vault's own faucet
    // funding is exactly that kind of deposit, so this is not an edge case
    // here, it is the first block that matters.
    let attributions = std::env::var("ZYN_ATTRIBUTIONS")
        .ok()
        .map(|p| load_attributions(std::path::Path::new(&p)))
        .transpose()
        .map_err(|e: String| eprintln!("zyn-object-node: {e}"))
        .ok()
        .flatten()
        .unwrap_or_default();

    let builder = zynzapd::anchor::ZcashBuilder::new(
        // The builder speaks `zcash_protocol`'s network, the RPC client ours.
        match network {
            Network::Mainnet => zcash_protocol::consensus::Network::MainNetwork,
            _ => zcash_protocol::consensus::Network::TestNetwork,
        },
        Vec::new(), // no local shares: this box signs through custodians
        threshold,
        fvk.clone(),
        notes.clone(),
        zebra,
        from_height,
        confirmations,
        attributions.clone(),
        public.clone(),
        Some(custodians.clone()),
    )
    .ok()?
    .with_backing_floor(BACKING_FLOOR.get_or_init(Default::default).clone());
    // CU-1 round 2: what the custodians are shown with each spend request —
    // the replicas' exit attestations, and the anchor lineage from the DA
    // copy (each anchor with its term signature).
    let attest_source = || match zynzapd::exit_attest::Source::from_env(chain) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("zyn-object-node: {e}; no exit is paid until it is fixed");
            None
        }
    };
    let builder = match attest_source() {
        Some(src) => builder.with_attestations(src),
        None => builder,
    };
    let lineage_dir = std::path::PathBuf::from(env("ZYN_DA_DIR", &format!("{dir}/da")));
    let builder = builder.with_lineage(Box::new(move |a: &zyn::anchor::Anchor| {
        let sig = term_sig_file(chain, a).map(|(_, b)| b);
        zynzapd::custody_fence::lineage_from_da(&lineage_dir, chain, 256, a, sig)
    }));
    let settler = zynzapd::anchor::AnchorSettler::new(
        Zebra::connect(&host, port, auth, network).ok()?,
        builder,
        confirmations,
        std::path::Path::new(dir),
        chain,
    )
    .ok()?
    // Anchors on Zcash requests (§159, §164): with ZEC exits to carry, after a
    // ZEC deposit is credited, or — only if ZYN_ANCHOR_IDLE_SECS is set — once
    // the chain has been idle that long since the last one.
    .on_demand();

    eprintln!(
        "zyn-object-node: {} shielded deposit(s) attributed out of band",
        attributions.len()
    );
    let keys = zyn_custody::shielded::VaultKeys::from_full_viewing_key(fvk.clone());
    let addresses: std::sync::Arc<
        Mutex<std::collections::BTreeMap<[u8; 11], zyn_vm::spec::AccountId>>,
    > = std::sync::Arc::new(Mutex::new(std::collections::BTreeMap::new()));
    let given = load_issued(&addresses, &issued_path(dir, chain));
    eprintln!("zyn-object-node: {given} deposit address(es) handed out before, recognised whether or not their account has registered");
    let _ = ISSUED.set((addresses.clone(), issued_path(dir, chain)));
    let _ = PROGRAM_EVENTS.set(Mutex::new(zynzapd::program_rpc::Events::open(std::path::Path::new(dir), chain)));
    let intakes = match load_pay_intakes(
        &pay_intakes_path(dir, chain),
        match network {
            Network::Mainnet => zcash_protocol::consensus::Network::MainNetwork,
            _ => zcash_protocol::consensus::Network::TestNetwork,
        },
    ) {
        Ok(n) => n,
        Err(e) => {
            eprintln!(
                "zyn-object-node: {e}. The deposit bridge stays OFF so no deposit to that intake \
                 is credited to an id nobody can fund; repair the line and restart"
            );
            PAY_INTAKES_UNREADABLE.store(true, std::sync::atomic::Ordering::SeqCst);
            pay_intakes().lock().unwrap().len()
        }
    };
    let pay_network = match network {
        Network::Mainnet => zcash_protocol::consensus::Network::MainNetwork,
        _ => zcash_protocol::consensus::Network::TestNetwork,
    };
    let _ = PAY_FILES.set(PayFiles {
        live: pay_intakes_path(dir, chain),
        archive: pay_archive_path(dir, chain),
        kept: pay_kept_path(dir, chain),
        network: pay_network,
    });
    {
        let text = std::fs::read_to_string(pay_kept_path(dir, chain)).unwrap_or_default();
        let mut kept = PAY_KEPT.lock().unwrap();
        kept.extend(text.lines().filter_map(|l| unhex(l.trim())).filter_map(|b| <[u8; 32]>::try_from(b).ok()));
    }
    let ids: Vec<_> = pay_intakes().lock().unwrap().keys().copied().collect();
    for id in &ids {
        if let Err(e) = remember_issued(id, true) {
            eprintln!("zyn-object-node: {e}");
        }
    }
    eprintln!("zyn-object-node: {intakes} scheduled-payment intake(s) loaded, each address recognised");
    // How many blocks one scan step covers before the trees are written down.
    //
    // Smaller is not slower: the work per block is the same, and the batch
    // size only decides how much is lost when the process stops. A 200-block
    // step on this hardware can run for the better part of an hour, and a
    // restart inside one throws all of it away -- which is how a catch-up can
    // run for hours and save nothing.
    let step: u64 = env("ZYN_SCAN_STEP", "25").parse().unwrap_or(25).max(1);
    let _ = VAULT_NOTES.set(notes.clone());
    let scanner = zyn_custody::shielded::Scanner::new(keys.clone(), from_height, step)
        .with_stable_refs_from(zynzapd::object_ingress::output_refs_from(chain))
        .with_notes(notes.clone())
        .with_attributions(attributions.clone())
        // Without this the scanner has no idea an account's own deposit
        // address exists, so a payment to one falls through to the memo rules
        // and a depositor who cannot set a memo -- a faucet, most wallets --
        // has no way to be credited at all.
        .with_addresses(addresses.clone())
        // Feed the note trees only with blocks `confirmations` deep. The
        // deposit bridge's `observe` advances the trees as a side effect, and
        // without a lag it fed them to the tip -- into blocks a reorg can take
        // away, leaving a tree whose root the chain never had and whose
        // witnesses Zcash refuses. The AMM node has carried this since §32.11;
        // the object node's scanner was built without it, which showed as a
        // status reading "-12 blocks behind" the moment the bridge first ran.
        .with_tree_lag(confirmations);

    // Say where to pay this vault, at startup, in the log.
    //
    // The address is public — it is what a depositor is given — and having it
    // only in a config file meant the answer to "where do I send it" was a
    // key nobody should be reading. Index 0 is the vault's own address:
    // change, anchors and top-ups arrive here, and so does a deposit that
    // names its account in a `ZYN1:<hex>` memo.
    eprintln!(
        "zyn-object-node: vault address ({}) {}",
        std::env::var("ZYN_NETWORK").unwrap_or_else(|_| "testnet".into()),
        scanner.address(
            0,
            match network {
                Network::Mainnet => zcash_protocol::consensus::NetworkType::Main,
                _ => zcash_protocol::consensus::NetworkType::Test,
            },
        )
    );

    // Exits. Opt-in on a reveal file, because an exit cannot be paid until
    // its holder says where -- the chain carries a commitment, not an address.
    let exits = {
        let path = env("ZYN_EXIT_REVEALS", "/etc/zyn/zcash-exit-reveals");
        let _ = REVEALS_PATH.set(std::path::PathBuf::from(&path));
        let path = std::path::Path::new(&path);
        let network_c = match network {
            Network::Mainnet => zcash_protocol::consensus::Network::MainNetwork,
            _ => zcash_protocol::consensus::Network::TestNetwork,
        };
        let reveals = if path.exists() {
            match zynzapd::object_exit::load_reveals(path, network_c) {
                Ok(r) => r,
                Err(e) => {
                    // Refused rather than started with a partial list: paying
                    // some exits while silently ignoring a line the operator
                    // believes they filed is worse than paying none.
                    eprintln!("zyn-object-node: {e} — exit payments stay off");
                    return None;
                }
            }
        } else {
            Vec::new()
        };
        // `zyn_exitReveal` must append here before it answers (audit N2). A
        // unit with ProtectSystem=strict and no ReadWritePaths for this file
        // refuses every holder's reveal, and their exits wait unpaid (testnet,
        // 18 Dec 2026): say so now rather than at the first withdrawal.
        if let Err(e) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            eprintln!(
                "zyn-object-node: WARNING cannot write {} ({e}): every exit reveal will be refused until it is writable (create it and add it to the unit's ReadWritePaths, or set ZYN_EXIT_REVEALS inside the data directory)",
                path.display()
            );
        }
        eprintln!(
            "zyn-object-node: exit payments ON — {} reveal(s) filed at {}",
            reveals.len(),
            path.display()
        );
        Some(zynzapd::object_exit::ExitSettler::new(
            Zebra::connect(&host, port, auth.clone(), network).ok()?,
            network_c,
            public.clone(),
            custodians.clone(),
            threshold,
            fvk.clone(),
            notes.clone(),
            reveals,
            zec_asset(),
            confirmations,
            std::path::Path::new(dir),
            chain,
        ))
        .map(|x| match attest_source() {
            Some(src) => x.with_attestations(src),
            None => x,
        })
    };

    Some(Anchoring {
        addresses,
        keys,
        network,
        exits,
        scanner,
        notes: notes.clone(),
        zebra: Zebra::connect(&host, port, auth, network).ok()?,
        confirmations,
        settler,
        da_dir: std::path::PathBuf::from(env("ZYN_DA_DIR", &format!("{dir}/da"))),
        // By chain id as well as network name: a 26460 node with
        // ZYN_NETWORK unset or misspelt is still mainnet (audit L4).
        da_key: da_key(chain == 26460 || matches!(network, Network::Mainnet)),
        data_dir: std::path::PathBuf::from(dir),
    })
}

/// The key the published journals are sealed under. A key that is set but
/// unreadable stops the node: falling back to publishing in the clear would
/// hand every holder's intents to the public.
fn da_key(mainnet: bool) -> Option<[u8; 32]> {
    let key = std::env::var("ZYN_DA_KEY").ok();
    let plaintext = std::env::var("ZYN_DA_PLAINTEXT").ok();
    match da_key_from(key.as_deref(), plaintext.as_deref(), mainnet) {
        Ok(None) => {
            eprintln!("zyn-object-node: no ZYN_DA_KEY — journals will be published UNSEALED");
            None
        }
        Ok(k) => k,
        Err(why) => {
            eprintln!("zyn-object-node: {why}; refusing to start");
            std::process::exit(2);
        }
    }
}

/// [`da_key`] without the environment. No key on mainnet is a refusal unless
/// `ZYN_DA_PLAINTEXT=yes`: a missing key used to publish every holder's
/// intents in the clear and carry on (LF-6).
fn da_key_from(key: Option<&str>, plaintext: Option<&str>, mainnet: bool) -> Result<Option<[u8; 32]>, &'static str> {
    match key.map(str::trim).filter(|s| !s.is_empty()) {
        Some(v) => zynzapd::dacrypt::key_from_hex(v)
            .map(Some)
            .map_err(|_| "ZYN_DA_KEY is set but is not 64 hex characters"),
        None if mainnet && plaintext.map(str::trim) != Some("yes") => {
            Err("no ZYN_DA_KEY on mainnet: journals would be published unsealed (ZYN_DA_PLAINTEXT=yes allows it)")
        }
        None => Ok(None),
    }
}

/// The node's epoch policy. Epochs seal on the clock; anchors are never due
/// by count, and by time only when `anchor_idle` is above 0 (§164) — so with
/// the default a quiet chain proposes nothing and waits for a Zcash request.
fn anchor_policy(epoch_secs: u64, anchor_idle: u64, anchoring: bool) -> EpochPolicy {
    EpochPolicy {
        intents_per_epoch: 64,
        epochs_per_anchor: u64::MAX, // never by count
        max_seconds_per_epoch: epoch_secs,
        max_seconds_per_anchor: if anchoring { anchor_idle } else { 0 },
    }
}

/// Write both note trees where the next boot will look for them.
fn save_note_trees(dir: &str, chain: u32, notes: &zyn_custody::shielded::PoolStores) {
    for (pool, store) in [
        (orchard::ValuePool::Orchard, &notes.orchard),
        (orchard::ValuePool::Ironwood, &notes.ironwood),
    ] {
        let path = zynzapd::boot::note_tree_path(std::path::Path::new(dir), chain, pool);
        if let Ok(s) = store.lock() {
            if let Err(e) = std::fs::write(&path, s.encode()) {
                eprintln!("zyn-object-node: cannot save the {pool:?} note tree: {e}");
            }
        }
    }
}

fn main() {
    let chain: u32 = env("ZYN_CHAIN_ID", "212").parse().unwrap_or(212);
    zynzapd::alert::init(chain);
    if let Ok(l) = std::env::var("ZYN_HEALTH_LISTEN") {
        zynzapd::alert::serve_health(&l);
    }
    let listen = env("ZYN_LISTEN", "127.0.0.1:8399");
    let dir = env("ZYN_DATA_DIR", "./object-data");
    let epoch_secs: u64 = env("ZYN_EPOCH_SECS", "10").parse().unwrap_or(10);
    let max_io: u32 = std::env::var("ZYN_MAX_IO")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(zynzapd::object_verify::DEFAULT_MAX_IO);

    // Anchoring is opt-in and all-or-nothing. Without a vault to pay from and
    // a Zcash node to watch, a root reaches nothing and the banner below says
    // so — being loudly a devnet is better than being quietly one.
    let anchoring = build_anchoring(chain, &dir);
    // Local anchors for a devnet (`ZYN_DEVNET_ANCHOR_EVERY` sealed epochs
    // each): the node's own trusted-operator anchor, bundled and pushed to the
    // DA mirrors exactly as a confirmed one is, so a replica, a standby and a
    // promotion can be rehearsed on one machine. Never with Zcash anchoring,
    // never on mainnet.
    let devnet_every: u64 = env("ZYN_DEVNET_ANCHOR_EVERY", "0").parse().unwrap_or(0);
    if devnet_every > 0
        && (anchoring.is_some() || chain == 26460 || matches!(env("ZYN_NETWORK", "testnet").as_str(), "mainnet" | "main"))
    {
        eprintln!("zyn-object-node: ZYN_DEVNET_ANCHOR_EVERY is for a devnet: not with Zcash anchoring, not on mainnet; refusing to start");
        std::process::exit(2);
    }

    if std::fs::create_dir_all(&dir).is_err() {
        eprintln!("zyn-object-node: cannot use {}", dir);
        std::process::exit(1);
    }

    // Anchors go out on Zcash requests (§164): every ZEC exit carries one, and
    // a ZEC deposit calls for one. ZYN_ANCHOR_IDLE_SECS > 0 adds a standalone
    // anchor after that long without one; 0, the default, means never.
    let anchor_idle: u64 = env("ZYN_ANCHOR_IDLE_SECS", "0").parse().unwrap_or(0);
    let policy = anchor_policy(epoch_secs, anchor_idle, anchoring.is_some());

    let vm = match load(&dir, chain).map(|v| match replay_journal_tail(v, &dir, chain) {
        Ok((v, 0)) => v,
        Ok((v, n)) => {
            eprintln!("zyn-object-node: applied {n} journal record(s) the saved state did not hold");
            save(&dir, chain, &v);
            v
        }
        Err(why) => {
            eprintln!("zyn-object-node: {why}. Refusing to start; see RUNBOOK (the journal and the saved state).");
            std::process::exit(1);
        }
    }) {
        Some(v) => {
            eprintln!(
                "zyn-object-node: resumed chain {} at epoch {} seq {} with {} object(s)",
                chain,
                v.epoch,
                v.seq,
                v.live.len()
            );
            if anchoring.is_some() || devnet_every > 0 {
                restore_anchoring(&dir, chain, v, policy, now_secs())
            } else {
                Node::resume(v, policy, Economics::flat(1), now_secs())
            }
        }
        None => {
            // No state, but a journal: the state was lost, not never made.
            // Starting a genesis here would append a second history to the
            // first one's epoch files (audit, 6 Oct 2026).
            let jdir = std::path::Path::new(&dir).join("journal").join(format!("chain-{chain}"));
            let has_journal = std::fs::read_dir(&jdir).map(|mut d| d.next().is_some()).unwrap_or(false);
            if has_journal && std::env::var("ZYN_ALLOW_NEW_CHAIN").as_deref() != Ok("1") {
                eprintln!("zyn-object-node: no state file but {} holds a journal — restore the state (or replay the journal) instead of starting over. Refusing to start a new chain.", jdir.display());
                std::process::exit(1);
            }
            eprintln!("zyn-object-node: new chain {}", chain);
            Node::new(chain, Limits { max_io }, policy, Economics::flat(1))
        }
    };
    // Refused intents do not hurry a seal (§160): lending counts time, and
    // nobody should be able to end epochs with intents that do nothing.
    // A full batch seals no sooner than the floor after the last seal, so an
    // offline witness or wallet can bound the epoch by its clock (WAL-5).
    let node = Arc::new(Mutex::new(
        vm.with_manual_anchoring().with_refusals_uncounted().with_min_seconds_per_epoch(zynzapd::epoch_floor::min_epoch_secs(chain)),
    ));
    // The public lending figures as the last run left them; or, from a state
    // saved at a seal, taken now.
    let _ = LEND_SNAPSHOT_PATH.set(std::path::Path::new(&dir).join(format!("chain-{chain}.lend-snapshot.json")));
    {
        let n = node.lock().unwrap();
        let st = n.state();
        if st.epoch_intents == 0 {
            take_lend_snapshot(st);
        } else if let Some(s) = LEND_SNAPSHOT_PATH.get().and_then(|p| load_lend_snapshot(p)).filter(|s| s.0 <= st.epoch) {
            *LEND_SNAPSHOT.lock().unwrap() = Some(s);
        }
        refresh_views(st);
    }
    // The journal is what makes this chain checkable by anyone else: a root
    // is only meaningful next to the intents that produced it.
    let journal = match Journal::open(&dir, chain) {
        Ok(j) => Arc::new(Mutex::new(j)),
        Err(e) => {
            eprintln!("zyn-object-node: cannot open the journal in {}: {}", dir, e);
            std::process::exit(1);
        }
    };
    eprintln!("zyn-object-node: journalling intents to {}/journal/chain-{}", dir, chain);
    // The replay index outlives a restart, or a restart reopens every window
    // it was closing. A corrupt index stops the node rather than starting
    // empty: an empty one would accept every replay it had refused.
    match zyn::replay::ReplayIndex::load(std::path::Path::new(&dir), chain) {
        Ok(mut r) => {
            let now = node.lock().unwrap().state().epoch;
            backfill_act_keys(&mut r, &dir, chain, now);
            let _ = REPLAY.set(Mutex::new(r));
        }
        Err(e) => {
            eprintln!("zyn-object-node: {e}");
            std::process::exit(1);
        }
    }
    let pub_log = Arc::new(Mutex::new(load_published(&dir, chain)));
    watch_locks(Arc::clone(&node), Arc::clone(&journal), Arc::clone(&pub_log), dir.clone(), chain);
    // An earlier run stopped for good (Rhalt-2): stay stopped, serve reads.
    if let Some(why) = halt_file_reason(&dir, chain) {
        halt(format!("an earlier run stopped for good: {why}"));
    }
    // Who may sequence (§32.8): checked against the mirrors once before any
    // intent is taken, then on a timer.
    fence_setup(&dir, chain);
    if FENCE.get().is_some_and(|f| f.lock().map(|f| f.enabled).unwrap_or(false)) {
        let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(5)).build();
        let at = node.lock().ok().map(|n| (n.state().seq(), n.state().epoch));
        fence_check(&agent, &dir, chain, at);
        let every: u64 = env("ZYN_FENCE_CHECK_SECS", "").parse().unwrap_or_else(|_| {
            let lease = FENCE.get().and_then(|f| f.lock().ok().map(|f| f.lease.secs)).unwrap_or(0);
            if lease == 0 { 20 } else { (lease / 4).clamp(1, 20) }
        });
        // A promotion counts on a check at least this often (S-8).
        let every = every.min(zynzapd::standby::MAX_CHECK_SECS);
        let node = Arc::clone(&node);
        let dir = dir.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(every.max(1)));
            let at = node.lock().ok().map(|n| (n.state().seq(), n.state().epoch));
            if fence_check(&agent, &dir, chain, at) {
                return;
            }
        });
    }
    {
        let p = pub_log.lock().unwrap();
        if !p.outputs.is_empty() {
            eprintln!(
                "zyn-object-node: {} published output(s) and {} nullifier(s) restored",
                p.outputs.len(),
                p.nullifiers.len()
            );
        }
    }

    // Which Zcash this chain settles on, and whether it settles at all. These
    // are two facts and the banner said one: it read "TESTNET" whenever
    // anchoring was on, so a **mainnet** object ledger announced itself as a
    // testnet. A node that misnames the network it holds money on is the one
    // line of output nobody re-reads.
    eprintln!(
        "zyn-object-node: chain {} listening on {} — {} ({})",
        chain,
        listen,
        match env("ZYN_NETWORK", "testnet").as_str() {
            "mainnet" | "main" => "MAINNET",
            _ => "TESTNET",
        },
        if anchoring.is_some() {
            "anchoring"
        } else {
            "devnet, anchoring off"
        }
    );
    // Say which one it is, and never say the better one by default. A node
    // that claims to anchor and does not is worse than one that admits it.
    if anchoring.is_some() {
        eprintln!(
            "zyn-object-node: anchoring ON — roots are carried to Zcash and settle there"
        );
        // When, in one line (§164): the state a reader of the log wants first.
        match policy.max_seconds_per_anchor {
            0 => eprintln!("zyn-object-node: anchors go out on Zcash requests only — ZEC exits and deposits; none on a timer"),
            idle => eprintln!("zyn-object-node: anchors go out on Zcash requests — ZEC exits and deposits — and after {idle} s without one"),
        }
        // Anchoring a root and backing an object are different promises, and
        // the banner keeps saying them separately. This line was
        // unconditional for as long as no bridge existed; now it reports
        // which of the two is true rather than assuming the worse one.
        if std::env::var("ZYN_BRIDGE_SEED").ok().filter(|v| !v.is_empty()).is_some() {
            eprintln!(
                "zyn-object-node: deposit bridge configured — confirmed ZEC becomes an object, \
                 and every pass checks the vault still holds what the ledger issued"
            );
        } else {
            eprintln!(
                "zyn-object-node: objects are still unbacked: no deposit bridge credits real ZEC yet"
            );
        }
    } else {
        eprintln!(
            "zyn-object-node: anchoring OFF — roots are sealed and served, and reach no chain"
        );
    }
    eprintln!("zyn-object-node: state in {}", dir);

    // Chart history: look at the state every couple of seconds and record
    // what each launchpad token did in the epochs since the last look.
    {
        let path = std::path::Path::new(&dir).join(format!("chain-{chain}.history"));
        let _ = HISTORY.set(Mutex::new(zynzapd::market_history::History::load(Some(&path))));
        let node = Arc::clone(&node);
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            // The history first, then the node: waiting on the history (a
            // stats read) while holding the node would stall sealing (audit,
            // 6 Oct 2026). The node is held only while it is looked at.
            let Some(Ok(mut h)) = HISTORY.get().map(|h| h.lock()) else { continue };
            let Ok(n) = node.lock() else { continue };
            h.observe(n.state(), now_secs());
        });
    }

    // Zyn Lend's prices: at start and then every ZYN_LEND_PRICE_SECS (30),
    // for each listed asset the median of Coinbase, Kraken and CoinGecko
    // (BOLD: CoinGecko and DefiLlama — feeds::lending_sources), posted with
    // the time. Interest accrues to that time. At least two
    // sources must agree within 2% of their median, or that asset posts
    // nothing that round (and goes stale after five minutes under rules v2).
    //   ZYN_LEND_ASSETS  ZEC=<asset hex>,ETH=<asset hex>,SOL=<asset hex>,BOLD=<asset hex>
    //   ZYN_LEND_RULES   2 switches the chain to rules v2 (§160), once
    if let Ok(spec) = std::env::var("ZYN_LEND_ASSETS") {
        let assets: Vec<(String, [u8; 32])> = spec
            .split(',')
            .filter_map(|kv| {
                let (sym, h) = kv.split_once('=')?;
                Some((sym.trim().to_uppercase(), <[u8; 32]>::try_from(unhex(h.trim())?).ok()?))
            })
            .collect();
        // Rules v2 wanted, or already in force: then v2's risk numbers, and
        // an asset listed at other numbers is listed again (that changes its
        // risk, never its pool) — before the switch, which requires them.
        let rules_v2 = std::env::var("ZYN_LEND_RULES").ok().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0) >= objectvm::lend::RULES_V2
            || node.lock().map(|n| n.state().market.lend.v2()).unwrap_or(false);
        // Caps and the smallest loan per asset (guarded lending). The first
        // set turns guarded mode on for good; a set equal to the chain's is
        // not sent again.
        //   ZYN_LEND_LIMITS  SOL=<collateral cap>:<borrow cap>:<min loan $>,…
        let mut limits: std::collections::BTreeMap<String, objectvm::lend::Limits> = std::collections::BTreeMap::new();
        if let Ok(spec) = std::env::var("ZYN_LEND_LIMITS") {
            let whole = |v: &str| v.trim().parse::<f64>().ok().filter(|x| *x >= 0.0).and_then(|x| zynzapd::feeds::to_fixed(x.max(1e-18)));
            for kv in spec.split(',') {
                let Some((sym, rest)) = kv.split_once('=') else { continue };
                let sym = sym.trim().to_uppercase();
                let parts: Vec<&str> = rest.split(':').collect();
                // A limit that does not land would leave lending unguarded:
                // the node does not start on one it cannot read (§179.6).
                let (true, [c, b, m]) = (assets.iter().any(|(s, _)| s == &sym), parts.as_slice()) else {
                    eprintln!("zyn-object-node: ZYN_LEND_LIMITS entry {kv:?} not understood (SYM=<collateral cap>:<borrow cap>:<min loan $>, SYM in ZYN_LEND_ASSETS); not starting");
                    std::process::exit(2);
                };
                let (Some(c), Some(b), Some(m)) = (whole(c), whole(b), whole(m)) else {
                    eprintln!("zyn-object-node: ZYN_LEND_LIMITS entry {kv:?} has a number that is not one; not starting");
                    std::process::exit(2);
                };
                limits.insert(sym, objectvm::lend::Limits { collateral_cap: c, borrow_cap: b, min_borrow_usd: m });
            }
        }
        // List what is named and not listed yet, at the design's risk
        // (zyn_lend::params), then set its limits. An asset Zyn has not issued
        // yet — a bridged one before its first deposit — cannot be listed; it
        // waits, and the price thread lists it once it exists.
        let mut waiting: Vec<(String, [u8; 32])> = Vec::new();
        for (sym, asset) in &assets {
            if !lend_list_named(sym, asset, rules_v2, limits.get(sym).copied(), &node, &journal, &pub_log, &dir, chain) {
                eprintln!("zyn-object-node: {sym} is not issued on Zyn yet; listed for lending once it is");
                waiting.push((sym.clone(), *asset));
            }
        }
        // Rules v2, once: guarded mode must already be on (the limits above).
        // Nothing listed yet (nothing issued): they wait for the first
        // listing, which the price thread makes and follows with them.
        lend_rules_v2_once(rules_v2, &node, &journal, &pub_log, &dir, chain);
        if rules_v2 && !node.lock().map(|n| n.state().market.lend.v2()).unwrap_or(true) {
            eprintln!("zyn-object-node: lending rules v2 wait for the first listed asset's limits");
        }
        // Under v2 the clock moves first, before any holder's intent: after
        // a restart, prices from before it are as old as they really are.
        if node.lock().map(|n| n.state().market.lend.v2()).unwrap_or(false) {
            let at = node.lock().map(|n| lend_clock_next(n.state().market.lend.time)).unwrap_or_else(|_| now_secs());
            let op = Op::LendTime { program: zyn_vm::program::lend_prices(), at };
            for r in apply_operator(&op, &node, &journal, &pub_log, &dir, chain) {
                if let objectvm::Receipt::Refused(why) = r {
                    eprintln!("zyn-object-node: lending clock refused: {why}");
                }
            }
        }
        let every: u64 = std::env::var("ZYN_LEND_PRICE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(30).max(5);
        eprintln!("zyn-object-node: lending prices every {every}s for {}", assets.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>().join(", "));
        let node = Arc::clone(&node);
        let journal = Arc::clone(&journal);
        let pub_log = Arc::clone(&pub_log);
        let dir = dir.clone();
        std::thread::spawn(move || {
            use zynzapd::feeds::{aggregate_quorum, to_fixed, Fetcher, Http, Source};
            let http = Http::default();
            // A failing source is said once, then at most every ten minutes.
            let mut said: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
            let mut say = |key: String, line: String| {
                let now = now_secs();
                if said.get(&key).is_none_or(|t| now >= t + 600) {
                    eprintln!("zyn-object-node: {line}");
                    said.insert(key, now);
                }
            };
            // The first post goes out at once, not a period after start.
            let mut first = true;
            loop {
                if !std::mem::take(&mut first) {
                    std::thread::sleep(std::time::Duration::from_secs(every));
                }
                waiting.retain(|(sym, asset)| !lend_list_named(sym, asset, rules_v2, limits.get(sym).copied(), &node, &journal, &pub_log, &dir, chain));
                // The first listing turns guarded mode on; rules v2 follow it
                // before any price is posted.
                lend_rules_v2_once(rules_v2, &node, &journal, &pub_log, &dir, chain);
                let listed: Vec<[u8; 32]> = node.lock().map(|n| n.state().market.lend.listed.keys().copied().collect()).unwrap_or_default();
                if listed.is_empty() {
                    continue;
                }
                let gecko: Vec<String> = assets
                    .iter()
                    .flat_map(|(s, _)| zynzapd::feeds::lending_sources(s))
                    .filter_map(|src| match src {
                        Source::CoinGecko(id) => Some(id),
                        _ => None,
                    })
                    .collect();
                http.prime(&gecko);
                let mut prices = Vec::new();
                for (sym, asset) in &assets {
                    if !listed.contains(asset) {
                        continue;
                    }
                    // Coinbase and Kraken take the bare symbol; the request
                    // adds the quote currency.
                    let mut samples = Vec::new();
                    for src in zynzapd::feeds::lending_sources(sym) {
                        match http.fetch(&src) {
                            Ok(x) => samples.push(x),
                            Err(e) => say(format!("{sym}/{}", src.name()), format!("lending price source {} for {sym} failed: {}", src.name(), e.chars().take(160).collect::<String>())),
                        }
                    }
                    match aggregate_quorum(samples.clone(), 0.02, 2).and_then(to_fixed) {
                        Some(p) => prices.push((*asset, p)),
                        None => say(format!("{sym}/agree"), format!("no two lending price sources agree for {sym} this round ({samples:?})")),
                    }
                }
                if prices.is_empty() {
                    continue;
                }
                // Never behind the clock the timer may have just posted, and
                // never while it is still catching up after a gap: these are
                // today's prices, not an hour-old step's (§179.6).
                let time = node.lock().map(|n| n.state().market.lend.time).unwrap_or(0);
                if time > 0 && now_secs() > time.saturating_add(objectvm::lend::MAX_CLOCK_STEP_SECS) {
                    continue;
                }
                let at = now_secs().max(time);
                let op = Op::LendPrices { program: zyn_vm::program::lend_prices(), at, prices };
                for r in apply_operator(&op, &node, &journal, &pub_log, &dir, chain) {
                    if let objectvm::Receipt::Refused(why) = r {
                        eprintln!("zyn-object-node: lending prices refused: {why}");
                    }
                }
            }
        });
    }

    // The Zcash clock DAOs' strict windows run on (§173): a height 10 blocks
    // under the tip and its hash, posted every 16 blocks (about 20 minutes)
    // while any DAO exists. Anyone with a Zcash node can check each one.
    if let Some(zebra) = dao_clock_zebra() {
        let every: u64 = env("ZYN_DAO_CLOCK_EVERY", &DAO_CLOCK_EVERY.to_string()).parse().unwrap_or(DAO_CLOCK_EVERY).max(1);
        let node = Arc::clone(&node);
        let journal = Arc::clone(&journal);
        let pub_log = Arc::clone(&pub_log);
        let dir = dir.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            if halted().is_some() {
                continue;
            }
            let (has_dao, clock) = match node.lock() {
                Ok(n) => (!n.state().market.daos.is_empty(), n.state().clock_height()),
                Err(_) => continue,
            };
            if !has_dao {
                continue;
            }
            let height = match zebra.block_count() {
                Ok(t) => t.saturating_sub(DAO_CLOCK_DEPTH),
                Err(e) => {
                    eprintln!("zyn-object-node: the Zcash clock cannot read the tip: {e:?}");
                    continue;
                }
            };
            if clock.is_some_and(|c| height < c + every) {
                continue;
            }
            let Ok(hash) = zebra.block_hash(height) else { continue };
            let op = Op::DaoClock { program: zyn_vm::program::dao_configure(), height: height as u32, hash };
            for r in apply_operator(&op, &node, &journal, &pub_log, &dir, chain) {
                if let objectvm::Receipt::Refused(why) = r {
                    eprintln!("zyn-object-node: Zcash clock at {height} refused: {why}");
                }
            }
        });
    }

    // Zyn Pay: with ZYN_PAY=on, the pay clock is posted at startup and then
    // every ZYN_PAY_TICK_SECS (default 10 s, at least 5), whether or not the
    // chain has pay state yet: the first post starts the clock, and pay ops
    // are refused until it has. Each post moves it at most an hour, so after
    // downtime it catches up over several posts, paying each due period in
    // order. Without ZYN_PAY=on it never posts, and the chain keeps its roots.
    if pay_switched_on(std::env::var("ZYN_PAY").ok().as_deref()) {
        let every: u64 = std::env::var("ZYN_PAY_TICK_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(10).max(5);
        let node = Arc::clone(&node);
        let journal = Arc::clone(&journal);
        let pub_log = Arc::clone(&pub_log);
        let dir = dir.clone();
        eprintln!("zyn-object-node: Zyn Pay on; the pay clock posts every {every} s");
        std::thread::spawn(move || {
            let mut first = true;
            loop {
                if !std::mem::take(&mut first) {
                    std::thread::sleep(std::time::Duration::from_secs(every));
                }
                if halted().is_some() {
                    continue;
                }
                let Ok(last) = node.lock().map(|n| n.state().market.pay.time) else {
                    continue;
                };
                let Some(at) = pay_clock_next(last, now_secs()) else {
                    continue;
                };
                let op = Op::PayClock { program: zyn_vm::program::pay_clock(), at };
                for r in apply_operator(&op, &node, &journal, &pub_log, &dir, chain) {
                    if let objectvm::Receipt::Refused(why) = r {
                        eprintln!("zyn-object-node: pay clock refused: {why}");
                    }
                }
            }
        });
    }

    // Seal on a timer, so a chain with no traffic still advances and a wallet
    // scanning it sees epochs go by rather than wondering if it is alive.
    {
        let node = Arc::clone(&node);
        let journal = Arc::clone(&journal);
        let pub_log = Arc::clone(&pub_log);
        let dir = dir.clone();
        let anchoring_on = anchoring.is_some();
        let tick_secs = epoch_secs.clamp(1, LEND_TICK_SECS);
        let devnet_da = (devnet_every > 0).then(|| {
            let da = std::path::PathBuf::from(env("ZYN_DA_DIR", &format!("{dir}/da")));
            let publisher = zynzapd::publish::Publisher::new(zynzapd::publish::parse_mirrors(&env("ZYN_DA_MIRRORS", "")));
            eprintln!(
                "zyn-object-node: DEVNET anchors every {devnet_every} sealed epoch(s), trusted-operator, bundled to {} and {} mirror(s) — no Zcash",
                da.display(),
                publisher.mirrors().len()
            );
            (da, da_key(false), publisher)
        });
        let mut devnet_da = devnet_da;
        let mut saved_pending = usize::MAX;
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            // Rules v2: the lending clock, posted whenever nothing has moved
            // it for a tick — so prices age and auctions step in seconds even
            // when the price feed is down, and spammed epochs move neither.
            let tick = node.lock().map(|n| {
                let l = &n.state().market.lend;
                l.v2() && now_secs() >= l.time.saturating_add(tick_secs)
            });
            if tick.unwrap_or(false) {
                let at = node.lock().map(|n| lend_clock_next(n.state().market.lend.time)).unwrap_or_else(|_| now_secs());
                let op = Op::LendTime { program: zyn_vm::program::lend_prices(), at };
                for r in apply_operator(&op, &node, &journal, &pub_log, &dir, chain) {
                    if let objectvm::Receipt::Refused(why) = r {
                        eprintln!("zyn-object-node: lending clock refused: {why}");
                    }
                }
            }
            let mut n = node.lock().unwrap();
            // Only fires for an epoch that had traffic and then went quiet:
            // `seal_if_due` refuses an empty epoch, and a submission that was
            // already due sealed itself above.
            // A sale closes at an epoch, so while one is open the clock has
            // to move epochs even when nobody trades.
            let sale_open = n
                .state()
                .market
                .launches
                .values()
                .any(|l| l.state == objectvm::market::LaunchState::Open);
            // Likewise lending: auctions settle and lots open at seals (and,
            // before rules v2, prices aged and auctions stepped per epoch),
            // so while anything is listed epochs keep sealing on the clock.
            let lending = !n.state().market.lend.listed.is_empty();
            if halted().is_some() || fence_gate().is_some() || activation_hold(n.state(), &dir, chain).is_some() {
                continue;
            }
            let sealed = n.seal_if_due(now_secs()).is_some()
                || ((sale_open || lending) && n.seal_on_clock(now_secs()).is_some());
            // The public lending figures move only at a seal.
            if sealed {
                take_lend_snapshot(n.state());
            }
            if sealed {
                // No proposal here (§164): the settler proposes when an anchor
                // is wanted — exits, a ZEC deposit, the optional idle interval
                // — and only once the fee can be paid, so a proposal made here
                // could only sit unsent.
                // The seal belongs in the journal wherever it happens. Sealing
                // here and recording it only on the submit path left the epoch
                // closed in memory and open on disk, which every verifier
                // reads as an epoch that was never finished.
                let closed = n.state().epoch.saturating_sub(1);
                if let Ok(mut j) = journal.lock() {
                    let seal = zyn_vm::verify::encode_authorized::<ObjectVm>(
                        &zyn_vm::verify::Authorized::operator(ObjectVm::seal_intent()),
                    );
                    if let Err(e) = j.record(closed, n.state().seq(), &seal) {
                        halt(format!("could not journal the timer seal of epoch {closed}: {e}"));
                    }
                    if let Err(e) = j.sync() {
                        halt(format!("could not flush the journal after the timer seal: {e}"));
                    }
                }
                check_books(n.state());
                refresh_views(n.state());
                eprintln!(
                    "zyn-object-node: sealed epoch {} on the timer — root {}",
                    n.state().epoch,
                    hex(&n.state().state_root())
                );
                save(&dir, chain, n.state());
                if anchoring_on {
                    save_anchoring(std::path::Path::new(&dir), &n);
                }
            }
            if let Some((da, key, publisher)) = devnet_da.as_mut() {
                if n.pending().len() as u64 >= devnet_every {
                    if let Some(a) = n.anchor_now(now_secs()) {
                        let built = zynzapd::publish::bundle_for::<ObjectVm>(&n, std::path::Path::new(&dir), chain, &a, "devnet", a.checkpoint.epoch + 1)
                            .and_then(|b| zynzapd::publish::write_local_sealed(da, chain, &b, key.as_ref()))
                            .and_then(|mut files| sign_bundle(da, chain, &a, &mut files).map(|_| files));
                        match built {
                            Ok(files) => {
                                eprintln!(
                                    "zyn-object-node: DEVNET anchor for epoch {} — root {}",
                                    a.checkpoint.epoch,
                                    hex(&a.checkpoint.state_root)
                                );
                                publisher.queue(files);
                            }
                            Err(e) => eprintln!("zyn-object-node: devnet bundle for epoch {}: {e}", a.checkpoint.epoch),
                        }
                    }
                }
                if n.pending().len() != saved_pending || sealed {
                    save_anchoring(std::path::Path::new(&dir), &n);
                    saved_pending = n.pending().len();
                }
                if publisher.pending_len() > 0 {
                    if let Err(e) = publisher.poll_once() {
                        eprintln!("zyn-object-node: DA mirror push failed: {e}");
                    }
                }
            }
        });
    }

    // Walk the vault's note trees forward, before and during anchoring.
    //
    // Seeding a tree only fixes where it starts. Until it is fed the blocks
    // since, the vault's notes are on chain and invisible, and every anchor
    // fails with "waiting for a spendable Ironwood note" while the money sits
    // right there. Each batch is persisted: catch-up can take hours, and a
    // restart that discarded it would begin again from the same stale
    // position (A115).
    // Remembered before `anchoring` is consumed below, so the status can say
    // which mode this node is in.
    let anchors = anchoring.is_some();
    // Where the published index lives, kept for the RPC: the settler thread
    // takes ownership of the same path below, and a reader that has to wait
    // on the settler's lock to answer "how far along are we" is a reader that
    // blocks exactly when the settler is busy.
    let rpc_da_dir: Option<std::path::PathBuf> = anchoring
        .as_ref()
        .map(|a| a.da_dir.clone())
        .or_else(|| (devnet_every > 0).then(|| std::path::PathBuf::from(env("ZYN_DA_DIR", &format!("{dir}/da")))));
    // Enough to derive a deposit address and nothing that can spend, kept for
    // the RPC because the scanner itself moves into the sync thread.
    let rpc_vault: Option<(
        zyn_custody::shielded::VaultKeys,
        zcash_protocol::consensus::NetworkType,
    )> = anchoring.as_ref().map(|a| {
        (
            a.keys.clone(),
            match a.network {
                zyn_custody::zebra::Network::Mainnet => {
                    zcash_protocol::consensus::NetworkType::Main
                }
                _ => zcash_protocol::consensus::NetworkType::Test,
            },
        )
    });
    let sync_progress = Arc::new(Mutex::new(SyncProgress::default()));
    let sync_writer = Arc::clone(&sync_progress);
    let anchoring = anchoring.map(|a| {
        // Split it: the scanner and its Zcash connection go to the sync
        // thread, the settler to the anchoring one. Neither type is `Clone`,
        // and neither should be — two scanners feeding one tree would walk
        // the same blocks into it twice.
        let (scanner, notes, zebra, confirmations) =
            (a.scanner, a.notes, a.zebra, a.confirmations);
        // A credited ZEC deposit calls for an anchor (§164).
        let demand = a.settler.demand();
        if let Some(seq) = demand.through() {
            eprintln!("zyn-object-node: ZEC deposits through seq {seq} are waiting on an anchor");
        }
        let addresses = a.addresses.clone();
        let dir2 = dir.clone();
        // The bridge shares this thread with the note walk on purpose. Both
        // want the scanner, and `observe` advances the note trees as a side
        // effect of looking for deposits — two threads holding it would walk
        // the same blocks into one tree twice.
        let bridge_node = Arc::clone(&node);
        let bridge_journal = Arc::clone(&journal);
        let bridge_pub = Arc::clone(&pub_log);
        let mut bridge = {
            let n = bridge_node.lock().unwrap();
            build_bridge(
                &dir2,
                chain,
                confirmations,
                n.state(),
                scanner.from_height(),
                addresses.clone(),
            )
        };
        PAY_BRIDGE_ON.store(bridge.is_some(), std::sync::atomic::Ordering::SeqCst);
        if bridge.is_none() {
            eprintln!(
                "zyn-object-node: deposit bridge OFF — no ZYN_BRIDGE_SEED, so no Zcash \
                 deposit becomes an object and the ledger's objects stay unbacked"
            );
        }
        // One pass at a time, caught (Rhalt-1): a panic anywhere in the scan —
        // a block's parsing, the post-scan bookkeeping under the note stores,
        // a bridge pass — used to kill this thread alone, and deposits,
        // anchors and exits stopped with nothing said. Now it stops the node
        // for good, loudly, with the halt file a restart honours.
        std::thread::spawn(move || loop {
            let pass = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut scan_err: Option<String> = None;
                let tip = match zebra.tip() {
                    Ok(t) => t,
                    Err(e) => {
                        eprintln!("zyn-object-node: cannot read the Zcash tip: {e}");
                        zynzapd::alert::report("vault scan", Err(format!("cannot read the Zcash tip: {e}")));
                        std::thread::sleep(std::time::Duration::from_secs(30));
                        return;
                    }
                };
                let target = tip.saturating_sub(confirmations);
                let mut synced = notes.synced_to().unwrap_or(0);
                if let Ok(mut g) = sync_writer.lock() {
                    g.target = target;
                    g.synced_to = synced;
                }
                while synced < target {
                    match scanner.sync_notes(&zebra, target) {
                        Ok(step) => {
                            synced = step.to;
                            save_note_trees(&dir2, chain, &notes);
                            record_held(&dir2, chain, &step.held);
                            if let Ok(mut g) = sync_writer.lock() {
                                g.synced_to = synced;
                                g.error.clear();
                            }
                            eprintln!("zyn-object-node: note trees synced to {synced} of {target}");
                        }
                        Err(e) => {
                            eprintln!("zyn-object-node: note tree catch-up stopped: {e}");
                            scan_err = Some(format!("note tree catch-up stopped: {e}"));
                            if let Ok(mut g) = sync_writer.lock() {
                                g.error = format!("catch-up stopped: {e}");
                            }
                            break;
                        }
                    }
                }
                // Deposits, once the trees are at the tip. Before that the vault's
                // own notes are still invisible, so the balance the watcher would
                // attest to is not the vault's balance -- and attesting to a
                // number that is too low is exactly what the solvency gate treats
                // as an emergency. Wait, rather than raise a false alarm.
                if let Some(b) = bridge.as_mut() {
                    // Not while the node refuses intents: a credit it refused
                    // would still move the cursor past its deposit.
                    if synced >= target && halted().is_none() && fence_gate().is_none() {
                        // Passes back to back while the bridge is behind, not one
                        // per sleep. A pass reports the end of its own range as the
                        // tip, so it keeps the last `confirmations` blocks back for
                        // the next pass and nets about half a step — one of those
                        // every thirty seconds turns an hour of catch-up into a
                        // day. The cap hands control back to refresh the tip.
                        for _ in 0..BRIDGE_BURST {
                            let before = b.watcher.scanned_to();
                            match bridge_pass(
                                b,
                                &scanner,
                                &notes,
                                &zebra,
                                &bridge_node,
                                &bridge_journal,
                                &bridge_pub,
                                &dir2,
                                chain,
                            ) {
                                Ok(0) => {}
                                Ok(n) => {
                                    eprintln!("zyn-object-node: bridge credited {n} deposit(s)");
                                    // Read after the credits: whatever epoch they
                                    // landed in, the next seal covers this seq.
                                    if let Ok(seq) = bridge_node.lock().map(|n| n.state().seq()) {
                                        demand.want_through(seq);
                                    }
                                }
                                Err(e) => {
                                    eprintln!("zyn-object-node: BRIDGE PASS FAILED: {e}");
                                    scan_err = Some(format!("deposit bridge pass failed: {e}"));
                                    if let Ok(mut g) = sync_writer.lock() {
                                        g.error = e.chars().take(200).collect();
                                    }
                                    break;
                                }
                            }
                            let after = b.watcher.scanned_to();
                            BRIDGE_JUDGED.store(after, std::sync::atomic::Ordering::SeqCst);
                            // Caught up, or not moving: either way the next thing
                            // worth doing is reading the tip again.
                            if after >= target || after == before {
                                break;
                            }
                        }
                    }
                }
                zynzapd::alert::report("vault scan", match scan_err {
                    Some(e) => Err(e),
                    None => Ok(synced),
                });
                std::thread::sleep(std::time::Duration::from_secs(30));
            }));
            if pass.is_err() {
                stop_for_good(&dir2, chain, "the note scan thread panicked: deposits, the vault's note trees and exits have stopped", None);
                return;
            }
        });
        (a.settler, a.da_dir, a.da_key, a.data_dir, a.exits)
    });

    // Carry roots to Zcash, and publish what lets anyone check them.
    if let Some((mut settler, da_dir, da_key, data_dir, mut exits)) = anchoring {
        PAY_SETTLER_ON.store(exits.is_some(), std::sync::atomic::Ordering::SeqCst);
        // Repair, deliberately awkward to reach (§50.6), as on the retired
        // chain: when a fork took a settled anchor off Zcash, the operator
        // names its epoch here and restarts. The anchor is re-sent from the
        // epoch's own published bundle once the vault has a spendable note;
        // until then the lineage stays refused, never silently extended.
        if let Ok(list) = std::env::var("ZYN_REANCHOR_EPOCHS") {
            for epoch in list.split(',').filter_map(|e| e.trim().parse::<u64>().ok()) {
                match zynzapd::publish::read_local(&da_dir, chain, epoch) {
                    Err(e) => eprintln!("zyn-object-node: re-anchor {epoch}: cannot read the published bundle: {e}"),
                    Ok(b) => {
                        settler.queue_reanchor(b.anchor);
                        eprintln!("zyn-object-node: re-anchor of epoch {epoch} queued; it goes out when the vault has a spendable note");
                    }
                }
            }
        }
        // Bundles written only to this box are bundles that die with it. The
        // retired chain pushed its DA to the mirror so a third party could
        // verify a root without asking us; the object ledger had no such push
        // at all, so its bundles would have existed in exactly one place.
        let mut publisher = zynzapd::publish::Publisher::new(zynzapd::publish::parse_mirrors(
            &std::env::var("ZYN_DA_MIRRORS").unwrap_or_default(),
        ));
        match publisher.mirrors().len() {
            0 => eprintln!(
                "zyn-object-node: DA bundles are written to {} only — set ZYN_DA_MIRRORS \
                 so a root outlives this box and someone else can check it",
                da_dir.display()
            ),
            n => eprintln!("zyn-object-node: DA bundles publish to {n} mirror(s)"),
        }
        let node = Arc::clone(&node);
        let journal = Arc::clone(&journal);
        // The settled-exit intents go through the same publish path every
        // other intent does, so this thread needs the published log too.
        let pub_log = Arc::clone(&pub_log);
        // An exit that rode on an anchor abandoned before a restart is
        // payable again.
        if let Some(ex) = exits.as_mut() {
            ex.dropped(&settler.abandoned());
        }
        // The last anchor failure logged: the same one again is not news.
        let mut last_failure: Option<String> = None;
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(20));
            // A fenced sequencer, or one whose lease lapsed, neither anchors
            // nor pays: that is the vault side of a split brain (§32.8).
            if let Some(why) = fence_gate() {
                if last_failure.as_deref() != Some(why.as_str()) {
                    eprintln!("zyn-object-node: anchors and exits paused: {why}");
                    last_failure = Some(why);
                }
                continue;
            }
            if let Some(floor) = BACKING_FLOOR.get() {
                // The ledger's part under the node lock; the note stores after
                // it is released (A162).
                let owed = node.lock().map(|n| ledger_owed_zat(n.state(), &zec_asset()));
                if let Ok(owed) = owed {
                    floor.store(backing_zat(owed), std::sync::atomic::Ordering::SeqCst);
                }
            }
            // Once per start: reveals owed to funded scheduled payments.
            static PAY_RECONCILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            // Unfunded intakes older than 14 days go to the archive: at the
            // first pass after a start, then hourly.
            static PAY_EXPIRED_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if now_secs().saturating_sub(PAY_EXPIRED_AT.load(std::sync::atomic::Ordering::SeqCst)) >= INTAKE_EXPIRY_EVERY_SECS {
                PAY_EXPIRED_AT.store(now_secs(), std::sync::atomic::Ordering::SeqCst);
                expire_pay_intakes(&node);
            }
            if exits.is_some() && !PAY_RECONCILED.swap(true, std::sync::atomic::Ordering::SeqCst) {
                // A funded intake that a race left in the archive comes back
                // first: the ids with an extended schedule and the unpaid exit
                // destinations, under the node lock; the archive read without.
                if let Some(files) = PAY_FILES.get() {
                    let marks = node.lock().map(|n| {
                        let vm = n.state();
                        let schedules: std::collections::BTreeSet<[u8; 32]> =
                            vm.market.pay.schedules.iter().filter(|(_, s)| s.ext.is_some()).map(|(id, _)| *id).collect();
                        let owed: std::collections::BTreeSet<[u8; 32]> =
                            vm.exits.iter().filter(|e| e.paid_by.is_none()).map(|e| e.destination).collect();
                        (schedules, owed)
                    });
                    if let Ok((schedules, owed)) = marks {
                        let back = archived_funded(&files.archive, files.network, |id, t| {
                            schedules.contains(id) || owed.contains(&t.ext.payout) || owed.contains(&t.ext.refund)
                        });
                        if !back.is_empty() {
                            let _file = PAY_FILE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
                            let n = restore_intakes(back, pay_intakes(), files, now_secs());
                            eprintln!("zyn-object-node: {n} funded intake(s) found in the archive and made live again");
                        }
                    }
                }
                // Only the cheap selection under the locks (node, then
                // intakes), cloning the funded intakes alone; the lodging
                // after both are released.
                let funded = node
                    .lock()
                    .map(|n| funded_intakes(n.state(), &pay_intakes().lock().unwrap()))
                    .unwrap_or_default();
                log_lodge_failures(lodge_many(&funded, REVEALS_PATH.get().map(|p| p.as_path())));
                eprintln!("zyn-object-node: {} funded scheduled payment(s) have their reveals lodged", funded.len());
            }
            // ZEC exits ready to pay ride on the next anchor (§159).
            let mut waiting_exits = false;
            if let Some(ex) = exits.as_mut() {
                for r in NEW_REVEALS.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default() {
                    ex.add_reveal(r);
                }
                let riders = node.lock().map(|n| ex.riders(&n.state().exits)).unwrap_or_default();
                waiting_exits = !riders.is_empty();
                // Offered whatever is in flight: the settler only sends once
                // nothing is, which may be later this same pass (an anchor
                // confirming now leaves the way clear for one carrying these).
                settler.offer_riders(riders);
                // Both spend the vault's notes, and a note an unconfirmed
                // transaction spent is still in the store: no anchor goes out
                // while an exit payment is confirming.
                settler.hold_sends(ex.paying());
            }
            // The exits an anchor carries are recorded by the exit settler
            // before the anchor is broadcast; a record that fails sends no
            // anchor.
            let polled = settler.poll_once_recording(&node, now_secs(), &mut |txid, covers, expiry| match exits.as_mut() {
                Some(ex) => ex.carried(txid, covers, expiry),
                None => Err("exit payments are off, so no exit can ride".to_string()),
            });
            if let Some(ex) = exits.as_mut() {
                // Recorded already, above.
                let _ = settler.take_carried();
                if let Some((riders, why)) = settler.take_refused() {
                    let offered: Vec<_> = riders.iter().map(|r| (r.index, r.to)).collect();
                    ex.refused(&offered, &why, now_secs());
                }
                let dropped = settler.take_dropped();
                if !dropped.is_empty() {
                    ex.dropped(&dropped);
                }
            }
            // An anchor still on its way carries waiting exits when it lands.
            // They wait for it whatever the time: paying alone would spend the
            // note the anchor already spent, which Zcash refuses as a double
            // spend. An anchor in flight always ends — confirmed, or abandoned
            // and released (§159.4).
            // The pass an anchor confirms sends nothing new; the next one
            // carries them, so they wait that pass too.
            let just_confirmed = matches!(polled, Ok(Some(_)));
            let pass_ok = polled.is_ok();
            zynzapd::alert::report("anchor pass", polled.as_ref().map(|c| c.as_ref().map_or(0, |c| c.height)).map_err(|e| e.clone()));
            // Whatever is waiting: an exit paid alone while an anchor is in
            // flight would spend the note that anchor spent.
            let _ = waiting_exits;
            let hold = settler.in_flight().is_some() || just_confirmed;
            // A pass can propose, confirm or drop epochs: keep disk in step.
            if let Ok(n) = node.lock() {
                save_anchoring(&data_dir, &n);
            }
            match polled {
                Ok(Some(c)) => {
                    eprintln!(
                        "zyn-object-node: anchor for epoch {} CONFIRMED on Zcash in {} at height {} — root {} is now something anyone can check",
                        c.anchor.checkpoint.epoch,
                        c.txid,
                        c.height,
                        hex(&c.anchor.checkpoint.state_root),
                    );
                    // Flush first: the bundle is read back off disk, and an
                    // epoch still buffered would publish without its seal.
                    if let Ok(mut j) = journal.lock() {
                        let _ = j.sync();
                    }
                    let built = node
                        .lock()
                        .map_err(|_| "node lock poisoned".to_string())
                        .and_then(|n| {
                            zynzapd::publish::bundle_for::<ObjectVm>(
                                &n,
                                &data_dir,
                                chain,
                                &c.anchor,
                                &c.txid,
                                c.height,
                            )
                        })
                        .and_then(|b| {
                            zynzapd::publish::write_local_sealed(
                                &da_dir,
                                chain,
                                &b,
                                da_key.as_ref(),
                            )
                        })
                        .and_then(|mut files| sign_bundle(&da_dir, chain, &c.anchor, &mut files).map(|_| files));
                    match built {
                        Ok(files) => {
                            eprintln!(
                                "zyn-object-node: DA bundle for epoch {} written ({} files)",
                                c.anchor.checkpoint.epoch,
                                files.len()
                            );
                            publisher.queue(files);
                        }
                        Err(e) => {
                            eprintln!(
                                "zyn-object-node: could not write the bundle for epoch {}: {e}",
                                c.anchor.checkpoint.epoch
                            );
                            zynzapd::alert::raise("DA bundle", &format!("could not write the bundle for anchored epoch {}: {e}", c.anchor.checkpoint.epoch));
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    if last_failure.as_deref() != Some(e.as_str()) {
                        eprintln!("zyn-object-node: anchor pass failed: {e}");
                    }
                    last_failure = Some(e);
                }
            }
            if pass_ok && last_failure.take().is_some() {
                eprintln!("zyn-object-node: anchor pass ok again");
            }
            // Exits, after anchoring. Both spend from the same vault, and
            // running the anchor first keeps the chain's own settlement ahead
            // of payouts when notes are scarce -- a chain that cannot anchor
            // is one whose exits nobody can verify anyway.
            if let Some(ex) = exits.as_mut() {
                let ops = {
                    // A copy of the exits under the lock; paying after it is
                    // released, since paying waits on the note stores (A162).
                    let vm_ops = node
                        .lock()
                        .map(|n| n.state().exits.clone())
                        .map_err(|_| "node lock poisoned".to_string())
                        .and_then(|exits| ex.poll_once(&exits, hold));
                    match vm_ops {
                        Ok(ops) => {
                            // Good only on the success branch: a failed pass
                            // must stay failed, not be cleared on the next line.
                            zynzapd::alert::report("zcash exits", Ok(0));
                            ops
                        }
                        Err(e) => {
                            eprintln!("zyn-object-node: exit pass failed: {e}");
                            zynzapd::alert::report("zcash exits", Err(e));
                            Vec::new()
                        }
                    }
                };
                for op in &ops {
                    let receipts =
                        apply_operator(
                            op,
                            &node,
                            &journal,
                            &pub_log,
                            &data_dir.to_string_lossy(),
                            chain,
                        );
                    // A settlement offered again after the ledger took the
                    // first is refused as already settled: expected, not news.
                    let repeat = format!("{receipts:?}").contains("already settled");
                    if receipts.iter().any(ObjectVm::rejected) && !repeat {
                        // The vault paid and the ledger refused to record it.
                        // Loud, because the two now disagree about a debt that
                        // has actually been settled on Zcash.
                        eprintln!(
                            "zyn-object-node: SETTLEMENT REFUSED by the ledger: {receipts:?} — \
                             Zcash has paid this exit and the chain still says it is owed"
                        );
                        zynzapd::alert::raise("zcash exits", &format!("SETTLEMENT REFUSED by the ledger: {receipts:?} — Zcash has paid this exit and the chain still says it is owed"));
                    }
                }
                if !ops.is_empty() {
                    eprintln!("zyn-object-node: recorded {} settled exit(s)", ops.len());
                }
            }
            // Drained on every pass, not only after a confirmation: a mirror
            // that was down when a bundle was written must still receive it,
            // and the queue is what remembers that.
            if !publisher.mirrors().is_empty() && publisher.pending_len() > 0 {
                match publisher.poll_once() {
                    Ok(n) if n > 0 => eprintln!(
                        "zyn-object-node: pushed {n} DA file(s); {} still queued",
                        publisher.pending_len()
                    ),
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("zyn-object-node: DA mirror push failed: {e}");
                        zynzapd::alert::report("da mirrors", Err(e.to_string()));
                    }
                }
                if publisher.pending_len() == 0 {
                    zynzapd::alert::report("da mirrors", Ok(0));
                }
            }
        });
    }

    // Two clocks the other threads cannot see: a seal that has not come
    // though intents were accepted, and epochs sealed that no anchor has
    // carried to Zcash. Neither is a failing pass; each is work waiting while
    // nothing moves. A halted node says so itself (`halt`), so it is skipped
    // here rather than announced twice.
    {
        let node = Arc::clone(&node);
        let seal_secs: u64 = env("ZYN_SEAL_STALL_SECS", "300").parse().unwrap_or(300);
        let anchor_secs: u64 = env("ZYN_ANCHOR_STALL_SECS", "3600").parse().unwrap_or(3600);
        std::thread::spawn(move || {
            let mut seal = zynzapd::alert::Stall::new(seal_secs);
            let mut anchor = zynzapd::alert::Stall::new(anchor_secs);
            loop {
                std::thread::sleep(std::time::Duration::from_secs(10));
                if halted().is_some() {
                    continue;
                }
                let now = now_secs();
                let Ok(n) = node.lock() else { continue };
                let (epoch, unsealed, waiting) = (n.state().epoch, n.unsealed(), n.pending().len() as u64);
                drop(n);
                zynzapd::alert::report("seal", seal.observe(epoch, unsealed > 0, now));
                if anchors {
                    zynzapd::alert::report("anchor lag", anchor.observe(epoch.saturating_sub(waiting), waiting > 0, now));
                }
            }
        });
    }

    let Ok(l) = TcpListener::bind(&listen) else {
        eprintln!("zyn-object-node: cannot bind {}", listen);
        std::process::exit(1);
    };
    let mut _backlog: VecDeque<()> = VecDeque::new();
    for s in l.incoming().flatten() {
        let journal = Arc::clone(&journal);
        let node = Arc::clone(&node);
        let pub_log = Arc::clone(&pub_log);
        let dir = dir.clone();
        let da_dir = rpc_da_dir.clone();
        let sync = Arc::clone(&sync_progress);
        let vault = rpc_vault.clone();
        std::thread::spawn(move || {
            serve(s, node, journal, pub_log, dir, chain, anchors, da_dir, sync, vault)
        });
    }
}

#[cfg(test)]
mod tests {
    /// Mainnet before its first deposit: ZYN_LEND_RULES=2 sends nothing until
    /// a listing has turned guarded mode on, then once, then never again.
    #[test]
    fn rules_v2_wait_for_guarded_mode_and_go_once() {
        let mut lend = objectvm::lend::Lend::default();
        assert!(!super::lend_rules_due(&lend, true), "nothing issued, nothing listed: nothing sent");
        assert!(!super::lend_rules_due(&lend, false));
        lend.guarded = true;
        assert!(super::lend_rules_due(&lend, true), "the first limits are in: rules v2 follow");
        assert!(!super::lend_rules_due(&lend, false), "not wanted, not sent");
        lend.rules = objectvm::lend::RULES_V2;
        assert!(!super::lend_rules_due(&lend, true), "in force: never sent again");
    }

    #[test]
    fn deposits_the_bridge_has_not_reached_are_not_the_operators() {
        // An empty store has nothing unjudged, whatever the height.
        let notes = zyn_custody::shielded::PoolStores {
            orchard: std::sync::Arc::new(std::sync::Mutex::new(zyn_custody::notes::NoteStore::new())),
            ironwood: std::sync::Arc::new(std::sync::Mutex::new(zyn_custody::notes::NoteStore::new())),
        };
        assert_eq!(super::unjudged_zat(&notes, 0), 0);
        assert_eq!(super::unjudged_zat(&notes, u64::MAX), 0);
        // With no bridge, the judged height stays at MAX and nothing is held back.
        assert_eq!(super::BRIDGE_JUDGED.load(std::sync::atomic::Ordering::SeqCst), u64::MAX);
    }

    #[test]
    fn the_vault_balance_is_in_the_ledgers_scale() {
        // 0.003 ZEC held, as the bridge's attestation of a 0.003 deposit
        // states it: the two must compare equal, or every deposit reads as
        // more than the vault holds.
        let held = super::zatoshi_as_fixed(&[100_000, 200_000]).unwrap();
        assert_eq!(held, zyn_vm::Fixed::raw(3_000_000_000_000_000)); // 0.003 × 1e18
        assert_eq!(super::zatoshi_as_fixed(&[]).unwrap(), zyn_vm::Fixed::ZERO);
        assert!(super::zatoshi_as_fixed(&[u64::MAX, u64::MAX]).is_ok());
    }
    use super::*;

    /// The status document is hand-rolled JSON, and the one failure mode that
    /// matters is a document nothing can parse — which a reader cannot tell
    /// apart from the node being down. The scanner's errors are operator prose
    /// carrying txids, so they are the field most likely to contain a quote.
    #[test]
    fn a_scanner_error_with_a_quote_still_leaves_parseable_json() {
        let vm = ObjectVm::genesis(212, objectvm::Limits { max_io: 8 });
        let sync = SyncProgress {
            synced_to: 10,
            target: 20,
            error: "stopped: \"abc\" carries no memo\nadd it\tsomewhere".into(),
        };
        let out = status_json(&vm, true, None, &sync);
        let v: serde_json::Value =
            serde_json::from_str(&out).expect("the status must stay parseable");
        assert_eq!(
            v["sync_error"], "stopped: \"abc\" carries no memo\nadd it\tsomewhere",
            "and must round-trip the message rather than mangle it"
        );
        assert_eq!(v["synced_to"], 10);
        assert_eq!(v["sync_target"], 20);
    }

    /// A node that has never anchored must say so as zero rather than omit the
    /// field: the bot reads "no anchor yet" from it, and a missing key would
    /// read as the same zero for the wrong reason.
    #[test]
    fn a_chain_with_no_anchors_reports_zero_not_a_missing_field() {
        let vm = ObjectVm::genesis(212, objectvm::Limits { max_io: 8 });
        let out = status_json(&vm, true, None, &SyncProgress::default());
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["anchored_epoch"], 0);
        assert_eq!(v["anchored_height"], 0);
        assert_eq!(v["anchor_txid"], "");
        assert!(v["anchoring"].as_str().unwrap().starts_with("on"));
    }

    /// The backing claim is the number that matters once real money is in:
    /// a reader compares it against the vault's balance on Zcash and is doing
    /// the same check the bridge does every pass, without needing a key. A
    /// chain that has issued nothing must still emit a valid empty object,
    /// not a bare `{}`-shaped hole that breaks the whole document.
    #[test]
    fn the_status_reports_what_the_ledger_has_issued_per_asset() {
        let vm = ObjectVm::genesis(212, objectvm::Limits { max_io: 8 });
        let out = status_json(&vm, true, None, &SyncProgress::default());
        let v: serde_json::Value = serde_json::from_str(&out).expect("valid JSON when nothing is issued");
        assert_eq!(v["issued"], serde_json::json!({}));
        assert_eq!(v["deposits_credited"], 0);
    }

    /// The debt figure. It counts exits nobody has revealed a destination
    /// for, because an unrevealed exit is still owed — a vault sized only for
    /// the revealed ones is a vault that runs out.
    #[test]
    fn the_status_reports_what_is_still_owed() {
        let mut vm = ObjectVm::genesis(212, objectvm::Limits { max_io: 8 });
        let v: serde_json::Value =
            serde_json::from_str(&status_json(&vm, true, None, &SyncProgress::default())).unwrap();
        assert_eq!(v["owed_zatoshi"], 0, "a chain owing nothing says zero");

        vm.exits.push(objectvm::PendingExit {
            asset: zec_asset(),
            amount: zynzapd::object_exit::from_zatoshi(5),
            destination: [0x01; 32],
            since_epoch: 1,
            paid_by: None,
        });
        vm.exits.push(objectvm::PendingExit {
            asset: zec_asset(),
            amount: zynzapd::object_exit::from_zatoshi(9),
            destination: [0x02; 32],
            since_epoch: 1,
            paid_by: Some([0xD1; 32]),
        });
        let v: serde_json::Value =
            serde_json::from_str(&status_json(&vm, true, None, &SyncProgress::default())).unwrap();
        assert_eq!(v["owed_zatoshi"], 5, "a paid exit is no longer owed");
    }

    /// Two assets are never added together: they share no unit, and one
    /// number covering both would mean nothing.
    #[test]
    fn issued_is_reported_per_asset_and_never_summed() {
        let mut vm = ObjectVm::genesis(212, objectvm::Limits { max_io: 8 });
        vm.issued.insert([0xAA; 32], zyn_vm::Fixed::whole(3));
        vm.issued.insert([0xBB; 32], zyn_vm::Fixed::whole(4));
        let v: serde_json::Value =
            serde_json::from_str(&status_json(&vm, true, None, &SyncProgress::default())).unwrap();
        let issued = v["issued"].as_object().expect("an object keyed by asset");
        assert_eq!(issued.len(), 2, "each asset stands alone: {issued:?}");
        assert!(issued.contains_key(&"aa".repeat(32)));
        assert!(issued.contains_key(&"bb".repeat(32)));
    }

    /// A vault outlives the ledgers that custody it. Every deposit below the
    /// handover was the old ledger's to credit, and scanning it again issues
    /// it twice — with each ledger's solvency check passing on its own.
    #[test]
    fn the_bridge_does_not_start_below_the_chain_it_replaced() {
        // Chain 11 stopped scanning at 4,380,197 and handed the vault on.
        assert_eq!(bridge_start(None, Some(4_380_198), 4_354_600), 4_380_197);
    }

    /// With no handover, the vault's birth — not zero, which is millions of
    /// empty steps the scanner would clamp away anyway.
    #[test]
    fn with_no_floor_the_bridge_starts_at_the_vaults_birth() {
        assert_eq!(bridge_start(None, None, 4_354_600), 4_354_599);
    }

    /// A saved cursor above the floor is progress and is kept.
    #[test]
    fn a_saved_cursor_above_the_floor_is_kept() {
        assert_eq!(bridge_start(Some(4_381_000), Some(4_380_198), 4_354_600), 4_381_000);
    }

    /// A saved cursor below the floor predates the floor being set. The floor
    /// is a statement about ownership and a cursor only about work, so the
    /// cursor is raised rather than trusted.
    #[test]
    fn a_saved_cursor_below_the_floor_is_raised_to_it() {
        assert_eq!(bridge_start(Some(4_360_000), Some(4_380_198), 4_354_600), 4_380_197);
    }

    /// A floor below the vault's birth means nothing: there were no deposits
    /// to this vault before it existed.
    #[test]
    fn a_floor_below_the_vaults_birth_is_the_birth() {
        assert_eq!(bridge_start(None, Some(100), 4_354_600), 4_354_599);
    }

    /// Equal-time, and length is not enough to match.
    #[test]
    fn the_operator_token_must_match_exactly() {
        let want = "k".repeat(40);
        assert!(token_matches(&want, &want));
        assert!(!token_matches(&"k".repeat(39), &want));
        assert!(!token_matches(&format!("{}x", "k".repeat(39)), &want));
        assert!(!token_matches("", &want));
    }

    /// What a wallet shows its holder when it reaches the wrong ledger.
    #[test]
    fn a_method_this_ledger_does_not_serve_says_which_ledger_this_is() {
        let msg = unknown_method("zyn_assets");
        assert!(msg.contains("object ledger"), "{msg}");
        assert!(msg.contains("zyn_assets"), "it must name what was asked: {msg}");
        assert!(msg.contains("zyn_status"), "and what it does serve: {msg}");
        // It goes into a JSON error field, so a method name with a quote in it
        // must not end the document early.
        let sneaky = unknown_method("a\"b");
        assert!(
            serde_json::from_str::<serde_json::Value>(&err(&sneaky)).is_ok(),
            "the refusal must stay parseable: {sneaky}"
        );
        // A body with no method at all still gets a sentence, not a blank.
        assert!(unknown_method("").contains("that method"));
    }

    /// And when one has landed, the status carries the mapping rather than
    /// making a reader go and find the index themselves.
    #[test]
    fn a_landed_anchor_is_reported_with_its_zcash_transaction() {
        let vm = ObjectVm::genesis(212, objectvm::Limits { max_io: 8 });
        let last = zynzapd::publish::IndexEntry {
            epoch: 7,
            root: [0xAB; 32],
            anchor_id: [0xCD; 32],
            txid: "deadbeef".into(),
            height: 4_380_000,
        };
        let out = status_json(&vm, true, Some(&last), &SyncProgress::default());
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["anchored_epoch"], 7);
        assert_eq!(v["anchored_height"], 4_380_000u64);
        assert_eq!(v["anchor_txid"], "deadbeef");
    }

    /// Mainnet publishes sealed, or the operator says in writing that it
    /// does not (LF-6). Testnet keeps the old default.
    #[test]
    fn the_operator_door_issues_nothing_on_mainnet() {
        use zyn_vm::Fixed;
        let enc = zyn_vm::note_enc::EncryptedNote { epk: [1; 32], ciphertext: vec![1] };
        let p = zyn_vm::program::deposit();
        let ops = [
            Op::Mint { asset: [3; 32], amount: Fixed::whole(1), owner: [7; 32], nonce: [5; 32] },
            Op::Deposit { program: p, asset: [3; 32], amount: Fixed::whole(1), owner: [7; 32], nonce: [5; 32], enc: enc.clone(), external_ref: [9; 32] },
            Op::DepositWithFee { program: p, asset: [3; 32], gross: Fixed::whole(1), amount: Fixed::whole(1), owner: [7; 32], nonce: [5; 32], enc: enc.clone(), external_ref: [9; 32] },
            Op::MintItem { program: zyn_vm::program::mint_item(), collection: [4; 32], serial: 1, owner: [7; 32], nonce: [5; 32], enc },
        ];
        for op in &ops {
            assert!(operator_door_refusal(26460, op).is_some(), "{op:?}");
            assert!(operator_door_refusal(212, op).is_none(), "testnet keeps its faucet: {op:?}");
        }
        assert!(operator_door_refusal(26460, &ObjectVm::seal_intent()).is_none());
        let bridged = Op::DepositCommitted { program: p, asset: [3; 32], gross: Fixed::whole(1), external_ref: [9; 32], commitment: [8; 32] };
        assert!(operator_door_refusal(26460, &bridged).is_none(), "the bridges credit this way");
    }

    #[test]
    fn mainnet_will_not_publish_unsealed_by_default() {
        let key = "ab".repeat(32);
        assert_eq!(da_key_from(Some(&key), None, true), Ok(Some([0xAB; 32])));
        assert!(da_key_from(None, None, true).unwrap_err().contains("no ZYN_DA_KEY on mainnet"));
        assert!(da_key_from(Some("  "), Some("no"), true).is_err(), "blank is no key");
        assert_eq!(da_key_from(None, Some("yes"), true), Ok(None), "chosen in writing");
        assert_eq!(da_key_from(None, None, false), Ok(None), "testnet");
        assert!(da_key_from(Some("abc"), Some("yes"), true).unwrap_err().contains("not 64 hex"));
    }
}

#[cfg(test)]
mod signed_door {
    //! The holders' door, driven through the real handler.
    //!
    //! Every refusal here is a way somebody could otherwise act on an account
    //! they do not control, and one test proves the door opens at all — without
    //! it the rest would pass for a door that is simply shut.
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use zyn_vm::auth::{signing_payload, Authorization};
    use zyn_vm::spec::MicrochainVm;
    use zyn_vm::verify::{authorize_intent, encode_authorized, Credential};

    const CHAIN: u32 = 212;

    struct Rig {
        node: Arc<Mutex<Node<ObjectVm>>>,
        journal: Arc<Mutex<Journal>>,
        pub_log: Arc<Mutex<Published>>,
        sync: Arc<Mutex<SyncProgress>>,
        dir: String,
    }

    fn rig(name: &str) -> Rig {
        let dir = std::env::temp_dir().join(format!("zyn-door-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _ = REPLAY.set(Mutex::new(zyn::replay::ReplayIndex::default()));
        let policy = EpochPolicy {
            intents_per_epoch: 64,
            epochs_per_anchor: u64::MAX,
            max_seconds_per_epoch: 3600,
            max_seconds_per_anchor: u64::MAX,
        };
        Rig {
            node: Arc::new(Mutex::new(Node::new(
                CHAIN,
                objectvm::Limits { max_io: 8 },
                policy,
                Economics::flat(1),
            ))),
            journal: Arc::new(Mutex::new(Journal::open(&dir, CHAIN).unwrap())),
            pub_log: Arc::new(Mutex::new(Published::default())),
            sync: Arc::new(Mutex::new(SyncProgress::default())),
            dir: dir.to_string_lossy().to_string(),
        }
    }

    /// Public lending figures keep two significant figures of the pool, and
    /// borrowed goes to the same step: a loan small next to the pool leaves
    /// no trace in them.
    #[test]
    fn public_lending_figures_hide_a_small_loan() {
        const W: i128 = 1_000_000_000_000_000_000;
        let supplied = 2_600_000_000_000_000_000; // 2.6
        let step = sig_step(supplied, 2);
        assert_eq!(step, W / 10);
        let before = quantize(70_000_000_000_000_000, step); // 0.07 borrowed
        let after = quantize(90_000_000_000_000_000, step); // then a 0.02 loan
        assert_eq!(before, after, "the 0.02 loan does not show");
        assert_eq!(quantize(supplied + 20_000_000_000_000_000, step), quantize(supplied, step));
        assert_eq!(sig_step(999, 3), 1);
        assert_eq!(quantize(123_456, sig_step(123_456, 3)), 123_000);
    }

    /// 30 Sep: a restart while an anchor was in flight lost the epochs it
    /// covered, and the node could never accept it when Zcash confirmed it.
    #[test]
    fn anchoring_survives_a_restart() {
        let r = rig("anchoring");
        let policy = EpochPolicy { intents_per_epoch: 64, epochs_per_anchor: u64::MAX, max_seconds_per_epoch: 3600, max_seconds_per_anchor: u64::MAX };
        let mut n = Node::new(CHAIN, objectvm::Limits { max_io: 8 }, policy, Economics::flat(1)).with_manual_anchoring();
        // Epochs sealed on the clock, as the node does while lending is listed.
        n.seal_on_clock(3600).unwrap();
        n.seal_on_clock(7200).unwrap();
        let a = n.propose_anchor(7200).unwrap();
        n.seal_on_clock(10800).unwrap(); // sealed while the anchor is in flight
        save_anchoring(std::path::Path::new(&r.dir), &n);
        let back = restore_anchoring(&r.dir, CHAIN, n.state().clone(), policy, 5);
        assert_eq!(back.proposal(), Some((a, 2)), "the proposal in flight, over the epochs it covered");
        assert_eq!(back.pending().len(), 3);
        let mut back = back;
        assert_eq!(back.confirm_anchor(a.id(), None, 6).unwrap(), a);
        assert_eq!(back.pending().len(), 1);
        // And the lineage: the next anchor builds on the one just accepted.
        save_anchoring(std::path::Path::new(&r.dir), &back);
        let mut again = restore_anchoring(&r.dir, CHAIN, back.state().clone(), policy, 7);
        assert_eq!(again.propose_anchor(8).unwrap().previous_root, a.checkpoint.state_root);
    }

    /// §164: with ZYN_ANCHOR_IDLE_SECS at its default (0) the node never
    /// finds an anchor due, however many epochs seal or however long it waits
    /// — the settler anchors on Zcash requests only. A value above 0 is still
    /// a fallback cadence; with anchoring off nothing is ever due.
    #[test]
    fn anchors_are_never_due_by_time_unless_an_idle_interval_is_set() {
        let quiet = anchor_policy(15, 0, true);
        assert!(quiet.validate().is_ok());
        let mut n: Node<ObjectVm> = Node::new(CHAIN, objectvm::Limits { max_io: 8 }, quiet, Economics::flat(1)).with_manual_anchoring();
        for i in 1..=200u64 {
            n.seal_on_clock(i * 15).unwrap();
        }
        assert_eq!(n.pending().len(), 200);
        for now in [0, 3_600, 86_400, 365 * 86_400] {
            assert!(!n.anchor_due(now), "no anchor is due by time at {now}");
        }

        let daily = anchor_policy(15, 86_400, true);
        assert!(daily.validate().is_ok());
        let mut n: Node<ObjectVm> = Node::new(CHAIN, objectvm::Limits { max_io: 8 }, daily, Economics::flat(1)).with_manual_anchoring();
        n.seal_on_clock(15).unwrap();
        assert!(!n.anchor_due(3_600));
        assert!(n.anchor_due(86_400), "a set interval still anchors");

        let off = anchor_policy(15, 86_400, false);
        let mut n: Node<ObjectVm> = Node::new(CHAIN, objectvm::Limits { max_io: 8 }, off, Economics::flat(1)).with_manual_anchoring();
        n.seal_on_clock(15).unwrap();
        assert!(!n.anchor_due(365 * 86_400), "no vault, no anchors");
    }

    impl Rig {
        fn submit(&self, frame: &[u8]) -> serde_json::Value {
            let body = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"zyn_submitSigned\",\"frame\":\"{}\"}}",
                hex(frame)
            );
            let out = handle(
                &body, &self.node, &self.journal, false, &self.pub_log, &self.dir, CHAIN, None,
                &self.sync, None, "ip:127.0.0.1",
            );
            serde_json::from_str(&out).expect("the door answers JSON")
        }
    }

    /// A Register intent for `key`'s own account, signed by `signer`.
    fn register_frame(key: &SigningKey, signer: &SigningKey, expiry: u64) -> Vec<u8> {
        let account = zyn_vm::auth::account_of(
            zyn_vm::auth::Scheme::Ed25519,
            key.verifying_key().as_bytes(),
        );
        let intent = Op::Register {
            account,
            program: zyn_vm::program::register_viewing_key(),
            viewing: [0x42; 32],
        };
        let auth = Authorization {
            chain_id: CHAIN,
            vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(),
            valid_until_epoch: expiry,
        };
        let sig = signer.sign(&signing_payload::<ObjectVm>(&auth, &intent));
        let cred = Credential::Ed25519 {
            key: signer.verifying_key().to_bytes(),
            signature: sig.to_bytes(),
        };
        // Built the long way round when the signer is not the account's key,
        // because `authorize_intent` rightly refuses to make one of those.
        match authorize_intent::<ObjectVm>(&[cred.clone()], &auth, intent.clone(), &ObjectVm::genesis(CHAIN, objectvm::Limits { max_io: 8 })) {
            Ok(a) => encode_authorized::<ObjectVm>(&a),
            Err(_) => {
                let mut e = zyn_vm::commit::Encoder::new();
                e.bytes(b"ZYNAUTH1").u8(1).u32(auth.chain_id).bytes(&auth.vm_id)
                    .u64(auth.valid_until_epoch).u8(1).u8(zyn_vm::auth::Scheme::Ed25519.tag())
                    .bytes(&signer.verifying_key().to_bytes()).bytes(&sig.to_bytes());
                let i = <ObjectVm as MicrochainVm>::encode_intent(&intent);
                e.u32(i.len() as u32).bytes(&i);
                e.finish().to_vec()
            }
        }
    }

    #[test]
    fn a_reply_carries_the_id_it_was_asked_under() {
        let out = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_string();
        let uuid = r#"{"jsonrpc":"2.0","id":"0b5c9f3e-1d2a-4c55-9a51-7e1c2f0b9d11","method":"zyn_status"}"#;
        assert!(with_request_id(uuid, out.clone()).contains(r#""id":"0b5c9f3e-1d2a-4c55-9a51-7e1c2f0b9d11""#));
        assert!(with_request_id(r#"{"id": 42,"method":"x"}"#, out.clone()).contains(r#""id":42,"#));
        // Caller bytes are not spliced into JSON.
        assert!(with_request_id(r#"{"id":"a\",\"b","method":"x"}"#, out.clone()).contains(r#""id":1,"#));
        assert_eq!(with_request_id(r#"{"method":"x"}"#, out.clone()), out);
    }

    #[test]
    fn a_holders_own_signature_opens_it() {
        let r = rig("opens");
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let v = r.submit(&register_frame(&key, &key, 1_000));
        assert!(v.get("error").is_none(), "a valid signature must apply: {v}");
        assert!(v["result"]["receipts"].as_str().unwrap().contains("Registered"), "{v}");
        // The structured form beside the deprecated text, and they agree.
        assert_eq!(v["result"]["receipts_json"]["version"], 1, "{v}");
        assert_eq!(v["result"]["receipts_json"]["items"][0]["type"], "Registered", "{v}");
        let account = zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, key.verifying_key().as_bytes());
        let hexed: String = account.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(v["result"]["receipts_json"]["items"][0]["account"], hexed.as_str(), "{v}");
        assert!(v["result"]["receipts"].as_str().unwrap().starts_with("[Registered { account: ["), "{v}");
        assert_eq!(r.node.lock().unwrap().state().viewing.len(), 1);
    }

    /// RPC-5: an open method cannot grow the address register without bound;
    /// past the cap only registered accounts are remembered.
    #[test]
    fn the_address_register_keeps_strangers_only_up_to_its_cap() {
        let r = rig("handed-out");
        let path = std::path::Path::new(&r.dir).join("issued");
        let register: AddressRegister = Arc::new(Mutex::new(std::collections::BTreeMap::new()));
        for i in 0..3u8 {
            assert!(remember_in(&register, &path, &[i; 32], false, 3).unwrap());
        }
        assert!(!remember_in(&register, &path, &[9; 32], false, 3).unwrap(), "a fourth stranger is not kept");
        assert!(remember_in(&register, &path, &[0; 32], false, 3).unwrap(), "one already kept is still known");
        assert!(remember_in(&register, &path, &[10; 32], true, 3).unwrap(), "a registered account always is");
        assert_eq!(register.lock().unwrap().len(), 4);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 4);
    }

    /// RPC-6: one client adds at most its share of deposit watches a day;
    /// another client, or the next day, is unaffected.
    #[test]
    fn one_client_cannot_fill_the_deposit_watch_list() {
        for _ in 0..WATCHES_PER_CLIENT_PER_DAY {
            assert!(take_watch("ip:watcher", 9).is_ok());
        }
        assert!(take_watch("ip:watcher", 9).is_err());
        assert!(take_watch("relay:other", 9).is_ok());
        assert!(take_watch("ip:watcher", 10).is_ok(), "a new day");
    }

    /// The catch-all: a panic while the node lock is held is seen, so the
    /// watchdog can stop the process instead of leaving it hung.
    #[test]
    fn a_panic_holding_the_node_lock_is_seen() {
        let r = rig("poison");
        assert_eq!(poisoned(&r.node, &r.journal, &r.pub_log, None), None);
        let node = Arc::clone(&r.node);
        let _ = std::thread::spawn(move || {
            let _g = node.lock().unwrap();
            panic!("a handler bug");
        })
        .join();
        assert_eq!(poisoned(&r.node, &r.journal, &r.pub_log, None), Some("the node lock"));
    }

    /// Rhalt-1: a panic in the scanner while it holds a note store is seen
    /// too, not only the three locks the RPC path uses.
    #[test]
    fn a_panic_holding_a_note_store_is_seen() {
        let r = rig("poison-notes");
        let notes = zyn_custody::shielded::PoolStores {
            orchard: Arc::new(Mutex::new(zyn_custody::notes::NoteStore::new())),
            ironwood: Arc::new(Mutex::new(zyn_custody::notes::NoteStore::new())),
        };
        assert_eq!(poisoned(&r.node, &r.journal, &r.pub_log, Some(&notes)), None);
        let ironwood = Arc::clone(&notes.ironwood);
        let _ = std::thread::spawn(move || {
            let _g = ironwood.lock().unwrap();
            panic!("a tree bug");
        })
        .join();
        assert_eq!(poisoned(&r.node, &r.journal, &r.pub_log, Some(&notes)), Some("the vault's Ironwood note store"));
    }

    /// Rhalt-2: a stop for good is written down once, with where it stopped,
    /// and read back at the next start, which then stays halted.
    #[test]
    fn a_stop_for_good_is_honoured_by_the_next_start() {
        let r = rig("halt-file");
        assert_eq!(halt_file_reason(&r.dir, CHAIN), None);
        write_halt_file(&r.dir, CHAIN, "a thread panicked while holding the node lock", Some((41, 7))).unwrap();
        write_halt_file(&r.dir, CHAIN, "a later reason", None).unwrap();
        let why = halt_file_reason(&r.dir, CHAIN).unwrap();
        assert!(why.contains("node lock") && why.contains("seq 41, epoch 7"), "{why}");
        assert!(!why.contains("later"), "the first reason stays");
    }

    /// RPC-3: a frame signed to stay valid for ever is refused at the door;
    /// one within the window opens it.
    #[test]
    fn a_frame_valid_past_the_window_is_refused() {
        let r = rig("window");
        let key = SigningKey::from_bytes(&[17u8; 32]);
        let v = r.submit(&register_frame(&key, &key, u64::MAX));
        assert!(v["error"]["message"].as_str().unwrap_or_default().contains("at most 1,440 epochs"), "{v}");
        assert!(r.submit(&register_frame(&key, &key, MAX_FRAME_WINDOW)).get("error").is_none());
    }

    /// RPC-3: registering the key an account already has is only an intent,
    /// so the door does not take it.
    #[test]
    fn a_registration_that_changes_nothing_is_refused() {
        let r = rig("noop-register");
        let key = SigningKey::from_bytes(&[18u8; 32]);
        assert!(r.submit(&register_frame(&key, &key, 500)).get("error").is_none());
        let v = r.submit(&register_frame(&key, &key, 501));
        assert!(v["error"]["message"].as_str().unwrap_or_default().contains("already registered"), "{v}");
    }

    fn free_used(dir: &str) -> (u64, u32, u32) {
        FREE_ADMITTED.lock().unwrap().get(dir).map(|b| (b.epoch, b.used, b.lane)).unwrap_or_default()
    }

    /// RPC-3: intents that cost nothing and leave state behind get at most
    /// `FREE_PER_EPOCH` an epoch, fewer than seal one, and one client at most
    /// `FREE_PER_CLIENT` of them; an account with a deposit waiting has its
    /// own lane for its first registration; the next epoch starts afresh.
    #[test]
    fn free_intents_are_capped_per_epoch_and_per_client() {
        let register = Op::Register { account: [1; 32], program: zyn_vm::program::register_viewing_key(), viewing: [2; 32] };
        let dir = "free-budget-test";
        for i in 0..FREE_PER_CLIENT {
            assert!(charge_free(dir, 5, "ip:a", &register, false).is_ok(), "free intent {i}");
        }
        let one = charge_free(dir, 5, "ip:a", &register, false);
        assert!(one.is_err_and(|w| w.contains("this client")), "one client is capped");
        assert!(charge_free(dir, 5, "relay:b", &register, false).is_ok(), "another still gets through");
        for c in 0..(FREE_PER_EPOCH - FREE_PER_CLIENT - 1) {
            assert!(charge_free(dir, 5, &format!("relay:c{}", c / FREE_PER_CLIENT), &register, false).is_ok());
        }
        let all = charge_free(dir, 5, "relay:z", &register, false);
        assert!(all.is_err_and(|w| w.contains("this epoch")), "the epoch's budget is spent");
        for _ in 0..FIRST_REGISTER_LANE {
            assert!(matches!(charge_free(dir, 5, "relay:z", &register, true), Ok(FreeCharge::Lane { .. })), "a waiting deposit's account still registers");
        }
        assert!(charge_free(dir, 5, "relay:z", &register, true).is_err(), "the lane has a size too");
        assert!(charge_free(dir, 6, "ip:a", &register, false).is_ok(), "a new epoch, a new budget");
        let spend = Op::Spend { spender: [1; 32], program: zyn_vm::program::private_transfer(), inputs: vec![], outputs: vec![] };
        assert_eq!(charge_free(dir, 6, "ip:a", &spend, false), Ok(FreeCharge::Nothing), "only free intents count");
        assert!(FREE_PER_EPOCH < 64);
    }

    /// RPC-3: a free frame the replay index or the VM refuses gives its slot
    /// back, so refused or replayed frames cannot drain the budget.
    #[test]
    fn refused_or_replayed_free_frames_spend_no_budget() {
        let r = rig("free-refund");
        // Refused by the VM: a zero viewing key.
        let key = SigningKey::from_bytes(&[0x51u8; 32]);
        let account = zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, key.verifying_key().as_bytes());
        let intent = Op::Register { account, program: zyn_vm::program::register_viewing_key(), viewing: [0; 32] };
        let auth = Authorization { chain_id: CHAIN, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: 1_000 };
        let cred = Credential::Ed25519 { key: key.verifying_key().to_bytes(), signature: key.sign(&signing_payload::<ObjectVm>(&auth, &intent)).to_bytes() };
        let a = authorize_intent::<ObjectVm>(&[cred], &auth, intent, r.node.lock().unwrap().state()).unwrap();
        let v = r.submit(&encode_authorized::<ObjectVm>(&a));
        assert!(v["result"]["receipts"].as_str().unwrap_or_default().contains("Refused"), "{v}");
        assert_eq!(v["result"]["receipts_json"]["items"][0]["type"], "Refused", "{v}");
        assert!(v["result"]["receipts_json"]["items"][0]["reason"].as_str().is_some_and(|r| !r.is_empty()), "{v}");
        assert_eq!(free_used(&r.dir).1, 0, "a refused registration gave its slot back");

        // Applied once, then replayed.
        let key = SigningKey::from_bytes(&[0x52u8; 32]);
        let frame = register_frame(&key, &key, 1_000);
        assert!(r.submit(&frame).get("error").is_none());
        let after = free_used(&r.dir);
        assert_eq!(after.1, 1);
        assert!(r.submit(&frame)["error"]["message"].as_str().unwrap().contains("already applied"));
        assert_eq!(free_used(&r.dir), after, "a replay is refused before it is charged");

        let mut charge = charge_free("refund-unit", 1, "ip:x", &Op::Register { account: [3; 32], program: zyn_vm::program::register_viewing_key(), viewing: [4; 32] }, false).unwrap();
        refund_free(&charge);
        assert_eq!(free_used("refund-unit").1, 0);
        charge = FreeCharge::Nothing;
        refund_free(&charge);
    }

    /// Who a request is from: the relay's visitor only with the relay's
    /// key, else the connection (an IPv6 address by its /64).
    #[test]
    fn the_client_is_the_relays_visitor_only_with_the_relays_key() {
        let key = "ab".repeat(32);
        let head = format!("post / http/1.1\r\nx-zyn-relay-key: {key}\r\nx-zyn-client: 203.0.113.0/24\r\n").to_lowercase();
        let peer: Option<std::net::IpAddr> = "127.0.0.1".parse().ok();
        assert_eq!(client_of(&head, peer, Some(&key)), "relay:203.0.113.0/24");
        assert_eq!(client_of(&head, peer, Some(&"cd".repeat(32))), "ip:127.0.0.1", "a wrong key is not the relay");
        assert_eq!(client_of(&head, peer, None), "ip:127.0.0.1", "no key configured, no relay trusted");
        let v6: Option<std::net::IpAddr> = "2001:db8:1:2:3:4:5:6".parse().ok();
        assert_eq!(client_of("", v6, None), "ip:2001:db8:1:2::/64");
    }

    #[test]
    fn the_same_authorization_cannot_run_twice() {
        let r = rig("replay");
        let key = SigningKey::from_bytes(&[8u8; 32]);
        let frame = register_frame(&key, &key, 1_000);
        assert!(r.submit(&frame).get("error").is_none());
        let again = r.submit(&frame);
        assert!(
            again["error"]["message"].as_str().unwrap().contains("already applied"),
            "{again}"
        );
    }

    /// The same authorisation re-encoded — its credential listed twice — is a
    /// new frame but the same act, and is refused as one.
    #[test]
    fn a_reencoded_copy_of_an_applied_authorization_is_refused() {
        let r = rig("reencoded");
        let key = SigningKey::from_bytes(&[9u8; 32]);
        let frame = register_frame(&key, &key, 1_000);
        assert!(r.submit(&frame).get("error").is_none());
        // Credential count is the byte after magic, kind and the envelope.
        let at = 8 + 1 + 4 + 32 + 8;
        assert_eq!(frame[at], 1);
        let cred_len = 1 + 32 + 64;
        let mut twice = frame[..at].to_vec();
        twice.push(2);
        twice.extend_from_slice(&frame[at + 1..at + 1 + cred_len]);
        twice.extend_from_slice(&frame[at + 1..]);
        assert_ne!(twice, frame);
        let again = r.submit(&twice);
        assert!(
            again["error"]["message"].as_str().unwrap_or("").contains("already applied"),
            "{again}"
        );
    }

    /// An index from before act keys gets one for each signed record still in
    /// its window, read from the journal once.
    #[test]
    fn act_keys_are_rebuilt_from_the_journal_once() {
        let dir = std::env::temp_dir().join(format!("zyn-backfill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let key = SigningKey::from_bytes(&[10u8; 32]);
        let live = register_frame(&key, &key, 1_000);
        let gone = register_frame(&key, &key, 5);
        {
            let mut j = Journal::open(d, CHAIN).unwrap();
            j.record(1, 1, &live).unwrap();
            j.record(1, 2, &gone).unwrap();
        }
        let (k_live, _) = zyn_vm::verify::committed_replay_key::<ObjectVm>(&live).unwrap().unwrap();
        let (k_gone, _) = zyn_vm::verify::committed_replay_key::<ObjectVm>(&gone).unwrap().unwrap();
        let mut idx = zyn::replay::ReplayIndex::default();
        backfill_act_keys(&mut idx, d, CHAIN, 10);
        assert!(idx.contains(&k_live), "a record still in its window is remembered");
        assert!(!idx.contains(&k_gone), "an expired one is not");
        assert!(idx.contains(&backfill_marker()));
        let saved = zyn::replay::ReplayIndex::load(&dir, CHAIN).unwrap();
        assert_eq!(saved, idx, "and the result is saved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// RPC-7: an index saved before the last frames were applied (a crash
    /// between the journal's fsync and the index's) catches up from the
    /// journal at the next start, although the one-time backfill ran long ago;
    /// epochs older than any open window are not read again.
    #[test]
    fn the_replay_index_catches_up_from_the_journal_after_a_lost_save() {
        let dir = std::env::temp_dir().join(format!("zyn-catchup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let key = SigningKey::from_bytes(&[11u8; 32]);
        let recent = register_frame(&key, &key, 3_000);
        let ancient = register_frame(&key, &key, 4_000);
        {
            let mut j = Journal::open(d, CHAIN).unwrap();
            j.record(2_000, 1, &recent).unwrap();
            j.record(10, 2, &ancient).unwrap();
        }
        let (k_recent, _) = zyn_vm::verify::committed_replay_key::<ObjectVm>(&recent).unwrap().unwrap();
        let (k_ancient, _) = zyn_vm::verify::committed_replay_key::<ObjectVm>(&ancient).unwrap().unwrap();
        // What the disk held: backfilled once, and saved before `recent`.
        let mut idx = zyn::replay::ReplayIndex::default();
        idx.fresh(backfill_marker(), u64::MAX);
        backfill_act_keys(&mut idx, d, CHAIN, 2_100);
        assert!(idx.contains(&k_recent), "the frame applied after the last save is remembered again");
        assert!(!idx.contains(&k_ancient), "an epoch older than any window is not read again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A frame for `intent`, signed by `key`, valid until `expiry`.
    fn frame_for(key: &SigningKey, intent: Op, expiry: u64) -> (Vec<u8>, [u8; 32]) {
        let auth = Authorization { chain_id: CHAIN, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: expiry };
        let cred = Credential::Ed25519 { key: key.verifying_key().to_bytes(), signature: key.sign(&signing_payload::<ObjectVm>(&auth, &intent)).to_bytes() };
        let a = authorize_intent::<ObjectVm>(&[cred], &auth, intent, &ObjectVm::genesis(CHAIN, objectvm::Limits { max_io: 8 })).expect("authorizes");
        (encode_authorized::<ObjectVm>(&a), zyn_vm::verify::replay_key::<ObjectVm>(&a))
    }

    /// Every record in a rig's journal, decoded.
    fn journalled(dir: &str) -> Vec<Op> {
        let mut out = Vec::new();
        let jdir = zyn::journal::dir_for(dir, CHAIN);
        let mut files: Vec<_> = std::fs::read_dir(&jdir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        files.sort();
        for f in files {
            let file = zyn::journal::read_epoch(&std::fs::read(&f).unwrap()).unwrap();
            for (_, bytes) in &file.records {
                out.push(zyn_vm::verify::decode_committed_intent::<ObjectVm>(bytes).unwrap());
            }
        }
        out
    }

    /// C-2: before witnesses are active on a chain, no door journals a
    /// witness op (tags 80–85), so a follower still on the hardening build
    /// (b8c44d8), whose decoder knows tags 0–68, never meets a record it
    /// cannot decode. C-3: nor does a refused frame leave a replay entry, the
    /// 28-day window of a witnessed spend included.
    #[test]
    fn a_pre_activation_witness_op_is_never_journalled_nor_remembered() {
        use objectvm::witness;
        let r = rig("witness-pre-activation");
        let k = SigningKey::from_bytes(&[0x42; 32]);
        let me = zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, k.verifying_key().as_bytes());
        // Something ordinary, journalled.
        let v = r.submit(&register_frame(&k, &k, 1_000));
        assert!(v.get("error").is_none(), "{v}");
        let body = witness::Body { spender: me, witness: [2; 32], inputs: vec![([3; 32], [4; 32])], outputs: vec![] };
        let payout = objectvm::Output {
            note: zyn_vm::object::Note { asset: [0x0e; 32], amount: zyn_vm::Fixed::whole(1), owner: me, nonce: [5; 32] },
            enc: zyn_vm::note_enc::EncryptedNote { epk: [6; 32], ciphertext: vec![7; 144] },
        };
        let ops = vec![
            Op::WitnessBond { operator: me, program: witness::bond_program(), keys: vec![[9; 32]], threshold: 1, asset: [0x0e; 32], amount: zyn_vm::Fixed::whole(1), until_epoch: 10, inputs: vec![], change: vec![] },
            Op::ReleaseBond { operator: me, program: witness::bond_program(), witness: [2; 32], payout: payout.clone() },
            Op::Lock { owner: me, program: witness::lock_program(), witness: [2; 32], expires_at_epoch: 100, notes: vec![([3; 32], [4; 32])] },
            Op::Unlock { owner: me, program: witness::lock_program(), notes: vec![[3; 32]] },
            Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert: vec![] },
            Op::ClaimEquivocation { claimant: me, program: witness::claim_program(), body, cert: vec![], payout, deposit_inputs: vec![([8; 32], [9; 32])], deposit_change: vec![] },
            Op::CloseBond { closer: me, program: witness::bond_program(), witness: [2; 32] },
        ];
        for (i, op) in ops.into_iter().enumerate() {
            let tag = <ObjectVm as MicrochainVm>::encode_intent(&op)[0];
            assert!(!ObjectVm::is_b8c44d8_tag(tag));
            for expiry in [100u64, 200_000] {
                let (frame, act_key) = frame_for(&k, op.clone(), expiry + i as u64);
                let v = r.submit(&frame);
                assert_eq!(v["error"]["message"].as_str(), Some("witnessed notes are not active on this chain"), "tag {tag}: {v}");
                assert!(!REPLAY.get().unwrap().lock().unwrap().contains(&act_key), "tag {tag}: no replay entry");
            }
            // The operator's own door, and the shared apply path under it.
            let receipts = apply_operator(&op, &r.node, &r.journal, &r.pub_log, &r.dir, CHAIN);
            assert!(receipts.iter().all(ObjectVm::rejected), "{receipts:?}");
        }
        let records = journalled(&r.dir);
        let held: Vec<&Op> = records.iter().filter(|op| !matches!(op, Op::Seal)).collect();
        assert_eq!(held.len(), 1, "only the registration (and seals): {records:?}");
        for op in &records {
            let tag = <ObjectVm as MicrochainVm>::encode_intent(op)[0];
            assert!(ObjectVm::is_b8c44d8_tag(tag), "a b8c44d8 follower decodes tag {tag}");
        }
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    /// C-3: every replay entry lives at most the ordinary window from the
    /// epoch it was recorded in, at the door and when a start rebuilds the
    /// index from the journal; and the index file is written in batches.
    #[test]
    fn replay_entries_are_bounded_by_the_window_and_saved_in_batches() {
        assert_eq!(replay_until(10, 50), 50);
        assert_eq!(replay_until(10, 241_920), 10 + MAX_FRAME_WINDOW);
        assert_eq!(replay_until(u64::MAX - 1, u64::MAX), u64::MAX);
        let dir = std::env::temp_dir().join(format!("zyn-replay-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let key = SigningKey::from_bytes(&[12u8; 32]);
        let long = register_frame(&key, &key, 200_000);
        {
            let mut j = Journal::open(d, CHAIN).unwrap();
            j.record(3, 1, &long).unwrap();
        }
        let (k_long, _) = zyn_vm::verify::committed_replay_key::<ObjectVm>(&long).unwrap().unwrap();
        let mut idx = zyn::replay::ReplayIndex::default();
        backfill_act_keys(&mut idx, d, CHAIN, 10);
        assert!(idx.contains(&k_long));
        let enc = idx.encode();
        let until = (0..u32::from_be_bytes(enc[8..12].try_into().unwrap()) as usize)
            .map(|i| &enc[12 + i * 40..12 + i * 40 + 40])
            .find(|e| e[..32] == k_long)
            .map(|e| u64::from_be_bytes(e[32..].try_into().unwrap()))
            .unwrap();
        assert_eq!(until, 3 + MAX_FRAME_WINDOW, "rebuilt with the capped window");
        idx.prune(3 + MAX_FRAME_WINDOW + 1);
        assert!(!idx.contains(&k_long));
        // Batches: a write every REPLAY_SAVE_EVERY submissions or REPLAY_SAVE_SECS.
        assert!(!replay_save_due(1, 1_000, 1_001));
        assert!(replay_save_due(REPLAY_SAVE_EVERY, 1_000, 1_001));
        assert!(replay_save_due(1, 1_000, 1_000 + REPLAY_SAVE_SECS));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// C-6: with an activation proposal in its data directory, a sequencer
    /// whose build does not carry it stops one epoch short of it, applying
    /// and sealing nothing, however fast epochs sealed; the build that
    /// carries it is not held.
    #[test]
    fn a_sequencer_stops_short_of_an_activation_its_build_does_not_carry() {
        let p = |body: &str| format!("format=1\nchain=212\nverdict=clean\n{body}");
        assert_eq!(activation_hold_epoch(&p("TESTNET_HARDENING_FROM=5000\nTESTNET_EXIT_RULES_FROM=5000\nTESTNET_WITNESS_FROM=18446744073709551615\nTESTNET_TYPED_FROM=4000\n"), 212), Some(4000));
        assert_eq!(activation_hold_epoch(&p("TESTNET_WITNESS_FROM=18446744073709551615\n"), 212), None, "nothing this build lacks");
        assert_eq!(activation_hold_epoch(&p("MAINNET_HARDENING_FROM=5000\n"), 212), None, "another network's keys");
        assert_eq!(activation_hold_epoch(&p("TESTNET_HARDENING_FROM=50x0\n"), 212), Some(0), "unparsable: stop");
        assert_eq!(activation_hold_epoch(&p("TESTNET_HARDENING_FROM=5000\n"), 26460), Some(0), "another chain's proposal: stop");
        assert_eq!(activation_hold_epoch("junk", 212), Some(0));

        let r = rig("activation-hold");
        let vm = ObjectVm::genesis(CHAIN, objectvm::Limits { max_io: 8 });
        assert_eq!(activation_hold(&vm, &r.dir, CHAIN), None, "no proposal, no hold");
        std::fs::write(activation_proposal_path(&r.dir, CHAIN), p("TESTNET_HARDENING_FROM=1\n")).unwrap();
        // The hold is read at most once a second.
        std::thread::sleep(std::time::Duration::from_millis(1_100));
        assert!(activation_hold(&vm, &r.dir, CHAIN).is_some(), "epoch 0 is one short of 1");
        let key = SigningKey::from_bytes(&[13u8; 32]);
        let v = r.submit(&register_frame(&key, &key, 100));
        assert!(v.to_string().contains("waits for the build"), "{v}");
        assert!(journalled(&r.dir).iter().all(|op| matches!(op, Op::Seal)) && journalled(&r.dir).is_empty(), "nothing applied, nothing journalled");
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    /// The attack the door exists to stop: a valid signature, from the wrong
    /// key, over an intent naming someone else's account.
    #[test]
    fn a_signature_from_someone_else_is_refused() {
        let r = rig("stranger");
        let victim = SigningKey::from_bytes(&[9u8; 32]);
        let thief = SigningKey::from_bytes(&[10u8; 32]);
        let v = r.submit(&register_frame(&victim, &thief, 1_000));
        let msg = v["error"]["message"].as_str().unwrap_or_default().to_string();
        // Refused on *authority* — the victim's account never signed — and not
        // because the frame was malformed, which would make this test pass for
        // nothing. (It did, until the credential's scheme tag was encoded right.)
        assert!(msg.contains("Authority("), "wrong reason: {v}");
        assert!(!msg.contains("Malformed") && !msg.contains("BadSignature"), "wrong reason: {v}");
        assert!(r.node.lock().unwrap().state().viewing.is_empty());
    }

    #[test]
    fn a_tampered_frame_is_refused() {
        let r = rig("tamper");
        let key = SigningKey::from_bytes(&[11u8; 32]);
        let mut frame = register_frame(&key, &key, 1_000);
        let last = frame.len() - 1;
        frame[last] ^= 0x01; // the viewing key the signature covered
        let v = r.submit(&frame);
        assert!(v["error"]["message"].as_str().unwrap_or_default().contains("BadSignature"), "wrong reason: {v}");
        assert!(r.node.lock().unwrap().state().viewing.is_empty());
    }

    /// An operator frame decodes for intents nobody signs — a Mint among them.
    /// This door takes signatures and nothing else.
    #[test]
    fn an_operator_frame_is_refused_here() {
        let r = rig("operator");
        let mint = encode_authorized::<ObjectVm>(&zyn_vm::verify::Authorized::operator(Op::Mint {
            asset: [0x0e; 32],
            amount: zyn_vm::Fixed::whole(1_000),
            owner: [0xAA; 32],
            nonce: [0x01; 32],
        }));
        let v = r.submit(&mint);
        assert!(v["error"]["message"].as_str().unwrap().contains("operator frame"), "{v}");
        assert!(r.node.lock().unwrap().state().issued.is_empty(), "nothing may be minted");
    }

    #[test]
    fn an_expired_authorization_is_refused() {
        let r = rig("expired");
        let key = SigningKey::from_bytes(&[12u8; 32]);
        // Sealed past epoch 0 first, so an envelope valid until 0 has expired.
        r.node.lock().unwrap().submit_operator(ObjectVm::seal_intent(), now_secs());
        let v = r.submit(&register_frame(&key, &key, 0));
        assert!(v["error"]["message"].as_str().unwrap_or_default().contains("Expired"), "wrong reason: {v}");
    }

    /// What `zyn_submit` and every internal door call: the operator's
    /// envelope. Around a holder's intent it is never journalled, so the
    /// sequencer cannot sign for anyone and no replica is left to disagree.
    #[test]
    fn the_operator_door_will_not_carry_a_holders_intent() {
        let r = rig("operator-holder");
        let key = SigningKey::from_bytes(&[13u8; 32]);
        let account = zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, key.verifying_key().as_bytes());
        let op = Op::Register { account, program: zyn_vm::program::register_viewing_key(), viewing: [0x42; 32] };
        let receipts = apply_operator(&op, &r.node, &r.journal, &r.pub_log, &r.dir, CHAIN);
        assert!(receipts.iter().all(ObjectVm::rejected), "{receipts:?}");
        let n = r.node.lock().unwrap();
        assert!(n.state().viewing.is_empty(), "nothing was registered");
        assert_eq!(n.state().seq, 0, "nothing was sequenced or journalled");
    }

    /// Admitted while valid, applied after a seal moved the epoch past its
    /// expiry: a replica checks it against the state it applies to and would
    /// refuse it, so the sequencer checks it there too.
    #[test]
    fn a_frame_that_expired_after_admission_is_not_applied() {
        let r = rig("expired-late");
        let key = SigningKey::from_bytes(&[14u8; 32]);
        let frame = register_frame(&key, &key, 0);
        let authorized = zyn_vm::verify::decode_authorized::<ObjectVm>(&frame, r.node.lock().unwrap().state())
            .expect("valid at admission");
        r.node.lock().unwrap().submit_operator(ObjectVm::seal_intent(), now_secs());
        let seq = r.node.lock().unwrap().state().seq;
        let receipts = apply_authorized(authorized, &r.node, &r.journal, &r.pub_log, &r.dir, CHAIN);
        assert!(receipts.iter().all(ObjectVm::rejected), "{receipts:?}");
        let n = r.node.lock().unwrap();
        assert!(n.state().viewing.is_empty());
        assert_eq!(n.state().seq, seq, "nothing was sequenced or journalled");
    }
}

#[cfg(test)]
mod market_door {
    //! The market through the node: signed intents in, public state and
    //! claims out, and every created object published for its owner to find.
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use objectvm::market;
    use zyn_vm::auth::{signing_payload, Authorization};
    use zyn_vm::spec::MicrochainVm;
    use zyn_vm::verify::{authorize_intent, encode_authorized, Credential};
    use zyn_vm::Fixed;

    const CHAIN: u32 = 212;
    const ZEC: [u8; 32] = [0x10; 32];
    const USD: [u8; 32] = [0xF0; 32];

    struct Rig {
        node: Arc<Mutex<Node<ObjectVm>>>,
        journal: Arc<Mutex<Journal>>,
        pub_log: Arc<Mutex<Published>>,
        sync: Arc<Mutex<SyncProgress>>,
        dir: String,
    }

    fn rig(name: &str) -> Rig {
        let dir = std::env::temp_dir().join(format!("zyn-market-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _ = REPLAY.set(Mutex::new(zyn::replay::ReplayIndex::default()));
        let policy = EpochPolicy {
            intents_per_epoch: 1_000,
            epochs_per_anchor: u64::MAX,
            max_seconds_per_epoch: 3600,
            max_seconds_per_anchor: u64::MAX,
        };
        Rig {
            node: Arc::new(Mutex::new(Node::new(
                CHAIN,
                objectvm::Limits { max_io: 8 },
                policy,
                Economics::flat(1),
            ))),
            journal: Arc::new(Mutex::new(Journal::open(&dir, CHAIN).unwrap())),
            pub_log: Arc::new(Mutex::new(Published::default())),
            sync: Arc::new(Mutex::new(SyncProgress::default())),
            dir: dir.to_string_lossy().to_string(),
        }
    }

    impl Rig {
        fn call(&self, body: &str) -> serde_json::Value {
            let out = handle(
                body, &self.node, &self.journal, false, &self.pub_log, &self.dir, CHAIN, None,
                &self.sync, None, "ip:127.0.0.1",
            );
            serde_json::from_str(&out).expect("JSON")
        }

        fn signed(&self, key: &SigningKey, intent: Op) -> serde_json::Value {
            let auth = Authorization {
                chain_id: CHAIN,
                vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(),
                valid_until_epoch: 1_000,
            };
            let cred = Credential::Ed25519 {
                key: key.verifying_key().to_bytes(),
                signature: key.sign(&signing_payload::<ObjectVm>(&auth, &intent)).to_bytes(),
            };
            let a = {
                let n = self.node.lock().unwrap();
                authorize_intent::<ObjectVm>(&[cred], &auth, intent, n.state()).expect("authorizes")
            };
            self.call(&format!(
                "{{\"method\":\"zyn_submitSigned\",\"frame\":\"{}\"}}",
                hex(&encode_authorized::<ObjectVm>(&a))
            ))
        }

        fn operator(&self, op: Op) {
            let r = apply_operator(&op, &self.node, &self.journal, &self.pub_log, &self.dir, CHAIN);
            assert!(!r.iter().any(ObjectVm::rejected), "{r:?}");
        }

        fn live(&self, owner: &[u8; 32], asset: [u8; 32]) -> Vec<([u8; 32], zyn_vm::object::Note)> {
            let n = self.node.lock().unwrap();
            n.state()
                .live
                .iter()
                .filter(|(_, v)| &v.owner == owner && v.asset == asset)
                .map(|(c, v)| (*c, *v))
                .collect()
        }
    }

    fn account(key: &SigningKey) -> [u8; 32] {
        zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, key.verifying_key().as_bytes())
    }

    fn output(owner: [u8; 32], asset: [u8; 32], amount: Fixed, nonce: u8) -> objectvm::Output {
        use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
        objectvm::Output {
            note: zyn_vm::object::Note { asset, amount, owner, nonce: [nonce; 32] },
            enc: seal(&viewing_public(&StaticSecret::from([1; 32])), StaticSecret::from([nonce; 32]), b"x").unwrap(),
        }
    }

    /// Zyn Pay through the door: a schedule and a one-off payment are read
    /// back by id, with the payee and never the payer; unknown ids are skipped.
    #[test]
    fn pay_schedules_and_payments_by_id_never_the_payer() {
        use objectvm::pay;
        let r = rig("pay");
        let alice = SigningKey::from_bytes(&[23u8; 32]);
        let a = account(&alice);
        // A registration is the account's own act (LF-3): the shop signs it.
        let shop_key = SigningKey::from_bytes(&[24u8; 32]);
        let shop = account(&shop_key);
        let v = r.signed(&shop_key, Op::Register { account: shop, program: zyn_vm::program::register_viewing_key(), viewing: [0x42; 32] });
        assert!(v["error"].is_null(), "{v}");
        r.operator(Op::Mint { asset: ZEC, amount: Fixed::whole(100), owner: a, nonce: [1; 32] });
        // Pay ops wait for the operator's first pay clock post.
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: 1_793_491_200 - 86_400 });
        let (c, _) = r.live(&a, ZEC)[0];
        let v = r.signed(&alice, Op::PayCreate {
            payer: a,
            program: zyn_vm::program::pay_create(),
            payee: shop,
            asset: ZEC,
            amount: Fixed::whole(10),
            every: pay::Every::Months(1),
            first_due: 1_793_491_200,
            periods: Some(12),
            fund_periods: 2,
            reference: [0xEF; 32],
            nonce: [0x71; 32],
            inputs: vec![(c, zyn_vm::object::nullifier(&[1; 32], &c))],
            change: vec![output(a, ZEC, Fixed::whole(80), 0x62)],
        });
        assert!(v["result"]["receipts"].as_str().unwrap().contains("Paid"), "{v}");
        let (c, _) = r.live(&a, ZEC)[0];
        let v = r.signed(&alice, Op::PayOnce {
            payer: a,
            program: zyn_vm::program::pay_once(),
            payee: shop,
            asset: ZEC,
            amount: Fixed::whole(5),
            reference: [0xEE; 32],
            nonce: [0x72; 32],
            inputs: vec![(c, zyn_vm::object::nullifier(&[1; 32], &c))],
            change: vec![output(a, ZEC, Fixed::whole(75), 0x63)],
        });
        assert!(v["result"]["receipts"].as_str().unwrap().contains("Paid"), "{v}");

        let schedule = pay::schedule_id(&a, &[0x71; 32]);
        let v = r.call(&format!("{{\"method\":\"zyn_paySchedules\",\"ids\":\"{},{}\"}}", hex(&schedule), hex(&[0x99; 32])));
        let rows = v["result"].as_array().expect("rows");
        assert_eq!(rows.len(), 1, "{v}");
        assert_eq!(rows[0]["id"], hex(&schedule));
        assert_eq!(rows[0]["payee"], hex(&shop));
        assert_eq!(rows[0]["pot"], Fixed::whole(20).0.to_string());
        assert_eq!(rows[0]["state"], "active");
        assert_eq!(rows[0]["nextDue"], 1_793_491_200u64);
        assert!(!v.to_string().contains(&hex(&a)), "the payer must not appear: {v}");

        let once = pay::pay_once_id(&a, &[0x72; 32]);
        let v = r.call(&format!("{{\"method\":\"zyn_payPayments\",\"ids\":\"{}\"}}", hex(&once)));
        let rows = v["result"].as_array().expect("rows");
        assert_eq!(rows.len(), 1, "{v}");
        assert_eq!(rows[0]["amount"], Fixed::whole(5).0.to_string());
        assert_eq!(rows[0]["reference"], hex(&[0xEE; 32]));
        assert!(rows[0].get("payer").is_none());
        assert!(!v.to_string().contains(&hex(&a)), "the payer must not appear: {v}");

        // A schedule id is not a payment id, and a malformed id is refused.
        let v = r.call(&format!("{{\"method\":\"zyn_payPayments\",\"ids\":\"{}\"}}", hex(&schedule)));
        assert_eq!(v["result"], serde_json::json!([]));
        let v = r.call("{\"method\":\"zyn_paySchedules\",\"ids\":\"abcd\"}");
        assert!(v["error"]["message"].as_str().unwrap().contains("32 hex bytes"), "{v}");
    }

    /// `zyn_payIntake` through the door, with a vault: bad terms are refused
    /// in plain sentences; good ones return the per-intake deposit address,
    /// remember the terms, and lodge both reveals for the settler.
    #[test]
    fn intake_refuses_bad_terms_and_returns_an_address() {
        use zcash_protocol::consensus::NetworkType;
        let r = rig("intake");
        set_pay_services_for_test(true, true);
        let keys = (zyn_custody::shielded::VaultKeys::from_spending_key([7u8; 32]).unwrap(), NetworkType::Test);
        let call = |body: &str| -> serde_json::Value {
            let out = handle(body, &r.node, &r.journal, false, &r.pub_log, &r.dir, CHAIN, None, &r.sync, Some(&keys), "ip:127.0.0.1");
            serde_json::from_str(&out).expect("JSON")
        };
        let payout = keys.0.address(21, keys.1);
        let refund = keys.0.address(22, keys.1);
        let body = |amount: &str, first_due: u64| format!(
            "{{\"method\":\"zyn_payIntake\",\"amount\":\"{amount}\",\"every\":\"d:30\",\"first_due\":\"{first_due}\",\"periods\":\"4\",\"stop\":\"nobody\",\"payer\":\"\",\"nonce\":\"{}\",\"payout_address\":\"{payout}\",\"refund_address\":\"{refund}\"}}",
            hex(&[0x44; 32])
        );
        let msg = |v: &serde_json::Value| v["error"]["message"].as_str().unwrap_or_default().to_string();

        // The clock is the wall clock's, since a stale one pauses intakes.
        let t0 = now_secs();
        let due = t0 + 86_400;
        // The pay clock has not started.
        let v = call(&body("2000000", due));
        assert!(msg(&v).contains("pay clock"), "{v}");

        // Started, but standing more than two minutes behind: paused.
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: t0 - 600 });
        let v = call(&body("2000000", due));
        assert_eq!(msg(&v), "scheduled payments are paused on this node", "{v}");
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: t0 });
        // Below the minimum: check_terms' own sentence.
        let v = call(&body("999999", due));
        assert!(msg(&v).contains("below the minimum"), "{v}");
        // A first release already in the past.
        let v = call(&body("2000000", t0 - 1));
        assert!(msg(&v).contains("first release"), "{v}");
        // Not an address.
        let v = call(&body("2000000", due).replace(&payout, "nonsense"));
        assert!(msg(&v).contains("address"), "{v}");
        // A transparent beneficiary: the pages promise a shielded payout.
        let v = call(&body("2000000", due).replace(&payout, T_ADDR));
        assert_eq!(msg(&v), "use a shielded address for the beneficiary", "{v}");

        let v = call(&body("2000000", due));
        assert!(v["error"].is_null(), "{v}");
        let intake = v["result"]["intake"].as_str().expect("intake");
        assert_eq!(intake.len(), 64);
        assert!(v["result"]["address"].as_str().unwrap().starts_with("utest"), "{v}");
        assert_eq!(v["result"]["payout"].as_str().unwrap().len(), 64);
        // The address is the vault's deposit address for the intake id.
        let id: [u8; 32] = unhex(intake).unwrap().try_into().unwrap();
        assert_eq!(v["result"]["address"].as_str().unwrap(), keys.0.deposit_address(&id, keys.1));
        // Remembered, so the bridge pass funds a deposit to it.
        assert!(pay_intakes().lock().unwrap().contains_key(&id));
        // Nothing is handed to the settler yet: no deposit has funded it.
        let dest = zynzapd::settle::parse_destination(&payout, consensus_network(keys.1)).unwrap();
        assert!(!NEW_REVEALS.lock().unwrap().iter().any(|r| r.address == dest), "reveals wait for the funding");
        // The intakes file holds terms, then both destinations with their salts.
        let file = std::fs::read_to_string(pay_intakes_path(&r.dir, CHAIN)).unwrap();
        assert_eq!(file.lines().count(), 1);
        let f: Vec<&str> = file.lines().next().unwrap().split(' ').collect();
        assert_eq!((f.len(), f[1], f[3]), (6, payout.as_str(), refund.as_str()));
        assert!(f[5].parse::<u64>().unwrap() >= t0, "dated when handed out");
        // Funded: the reveals reach the settler, and reproduce the commitments.
        let intake = pay_intakes().lock().unwrap().get(&id).cloned().unwrap();
        lodge_reveals(&intake, None).unwrap();
        assert!(NEW_REVEALS.lock().unwrap().iter().any(|r| {
            zynzapd::settle::zcash_commitment(&r.address, &r.salt) == intake.terms.ext.payout
        }));

        // Without a vault there is nothing to deposit to.
        let out = handle(&body("2000000", due), &r.node, &r.journal, false, &r.pub_log, &r.dir, CHAIN, None, &r.sync, None, "ip:127.0.0.1");
        assert!(out.contains("custodies no vault, so it takes no scheduled payments"), "{out}");
    }

    /// The request becomes terms and reveal lines, as a pure function: the
    /// destinations are commitments to the addresses under the salts.
    #[test]
    fn intake_terms_commit_to_both_destinations() {
        use zcash_protocol::consensus::NetworkType;
        let keys = (zyn_custody::shielded::VaultKeys::from_spending_key([7u8; 32]).unwrap(), NetworkType::Test);
        let payout = keys.0.address(11, keys.1);
        let refund = keys.0.address(12, keys.1);
        let payer = hex(&[0xA1; 32]);
        let body = format!(
            "{{\"amount\":\"2000000\",\"every\":\"m:1\",\"first_due\":\"1793491200\",\"periods\":\"12\",\"stop\":\"payer\",\"payer\":\"{payer}\",\"nonce\":\"{}\",\"payout_address\":\"{payout}\",\"refund_address\":\"{refund}\"}}",
            hex(&[0x44; 32])
        );
        let zec = [0x10; 32];
        let PayIntake { terms: t, payout: pl, refund: rl, .. } = intake_terms(&body, zec, consensus_network(keys.1), [[1; 32], [2; 32]]).unwrap();
        let lines = [pl.line(), rl.line()];
        assert_eq!(t.asset, zec);
        assert_eq!(t.payer, [0xA1; 32]);
        assert_eq!(t.amount, Fixed::raw(2_000_000 * 10_000_000_000));
        assert_eq!(t.every, objectvm::pay::Every::Months(1));
        assert_eq!(t.periods, Some(12));
        assert_eq!(t.reference, [0; 32]);
        assert!(t.ext.public);
        assert_eq!(t.ext.stop, objectvm::pay::Stop::Payer);
        let dest = zynzapd::settle::parse_destination(&payout, consensus_network(keys.1)).unwrap();
        assert_eq!(t.ext.payout, zynzapd::settle::zcash_commitment(&dest, &[1; 32]));
        assert_eq!(lines[0], format!("{payout} {}", hex(&[1; 32])));
        assert_eq!(lines[1], format!("{refund} {}", hex(&[2; 32])));
        // A stoppable grant names its payer; a bad `every` is said plainly.
        let v = intake_terms(&body.replace(&payer, ""), zec, consensus_network(keys.1), [[1; 32], [2; 32]]);
        assert!(v.is_ok(), "check_terms, not the parser, refuses a missing payer");
        let e = intake_terms(&body.replace("m:1", "weekly"), zec, consensus_network(keys.1), [[1; 32], [2; 32]]).unwrap_err();
        assert!(e.contains("every"), "{e}");
    }

    /// A transparent testnet address.
    const T_ADDR: &str = "tm9iMLAuYMzJ6jtFLcA7rzUmfreGuKvr7Ma";

    /// A `zyn_payIntake` body for the door or for `intake_terms`.
    #[allow(clippy::too_many_arguments)]
    fn intake_body(payout: &str, refund: &str, stop: &str, payer: &str, nonce: u8, first_due: u64, periods: u32, zat: u64) -> String {
        format!(
            "{{\"method\":\"zyn_payIntake\",\"amount\":\"{zat}\",\"every\":\"d:1\",\"first_due\":\"{first_due}\",\"periods\":\"{periods}\",\"stop\":\"{stop}\",\"payer\":\"{payer}\",\"nonce\":\"{}\",\"payout_address\":\"{payout}\",\"refund_address\":\"{refund}\"}}",
            hex(&[nonce; 32])
        )
    }

    /// The whole money path offline (final review F4): intake terms through
    /// the store line, a deposit credited by `object_bridge::decide`, the
    /// PayFund applied, the reveals lodged, the clock past the first release,
    /// and the settler's own `payable_from` naming the beneficiary's address
    /// with the release less its fee. Then a stoppable grant: the hidden
    /// account's signed stop makes the refund payable.
    #[test]
    fn the_money_path_from_intake_to_a_payable_exit() {
        // A PayFund is sequenced only in the node's ZEC.
        let zec = zec_asset();
        use objectvm::pay::{fee_of_exit, intake_id};
        use zyn_custody::watcher::WatcherAction;
        use zynzapd::object_exit::{load_reveals, payable_from, Payable};
        const ZAT: i128 = 10_000_000_000;
        let r = rig("moneypath");
        let keys = test_keys();
        let net = consensus_network(keys.1);
        // Relative to now: a cancel waits while the pay clock is more than
        // PAY_CLOCK_STALE_SECS behind the wall clock, so a fixed date here
        // stopped passing once it was in the past.
        let first_due: u64 = now_secs() + 3_600;
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: first_due - 600 });
        let dir = std::path::PathBuf::from(&r.dir);
        let reveals_file = dir.join("reveals");

        // Credit a deposit to an intake through the bridge's own decision.
        let credit = |terms: &objectvm::pay::PayTerms, gross_zat: i128, txid: u8| {
            let id = intake_id(terms);
            let op = {
                let n = r.node.lock().unwrap();
                let vm = n.state();
                let vault = Fixed::raw(vm.issued.get(&zec).map_or(0, |v| v.0) + gross_zat * ZAT);
                let actions = [WatcherAction::Credit { account: id, amount: Fixed::raw(gross_zat * ZAT), index: 0, external_ref: [txid; 32], asset: None }];
                let intakes = std::collections::BTreeMap::from([(id, *terms)]);
                match zynzapd::object_bridge::decide(vm, b"a bridge seed", zec, &actions, vault, &intakes) {
                    zynzapd::object_bridge::Pass::Apply(d) => match &d[..] {
                        [zynzapd::object_bridge::Decided::Credit { op, txid: t }] if *t == [txid; 32] => (**op).clone(),
                        other => panic!("expected one credit: {other:?}"),
                    },
                    other => panic!("expected Apply: {other:?}"),
                }
            };
            assert!(matches!(op, Op::PayFund { .. }), "{op:?}");
            r.operator(op);
        };

        // 1. A lock: terms from a request, through the store line and back.
        let payout = keys.0.address(41, keys.1);
        let refund = keys.0.address(42, keys.1);
        let made = intake_terms(&intake_body(&payout, &refund, "nobody", "", 0x61, first_due, 4, 2_000_000), zec, net, [[0x51; 32], [0x52; 32]]).unwrap();
        let lock = parse_intake_line(&intake_line(&made), net).expect("the store line decodes");
        assert_eq!(lock, made);
        let id = intake_id(&lock.terms);
        // 2-3. The deposit, decided and applied as the operator.
        credit(&lock.terms, 8_000_000, 0x71);
        assert!(r.node.lock().unwrap().state().market.pay.schedules.contains_key(&id));
        // 4. Both reveals lodged, once each.
        assert!(lodge_many(std::slice::from_ref(&lock), Some(&reveals_file)).is_empty());
        let reveals = load_reveals(&reveals_file, net).unwrap();
        assert_eq!(reveals.len(), 2);
        // 5. The clock past the first release.
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: first_due + 1 });
        // 6. The settler would pay the beneficiary the release less its fee.
        let amount = lock.terms.amount;
        let net_zat = ((amount.0 - fee_of_exit(amount).0) / ZAT) as u64;
        assert_eq!(net_zat, 2_000_000 - 10_000);
        let exits = r.node.lock().unwrap().state().exits.clone();
        let (ready, blocked) = payable_from(&exits, &zec, &reveals);
        assert!(blocked.is_empty(), "{blocked:?}");
        let to_payout = zynzapd::settle::parse_destination(&payout, net).unwrap();
        assert_eq!(ready, vec![Payable { index: 0, zatoshi: net_zat, to: to_payout }]);

        // 7. A stoppable grant: the hidden account signs the stop.
        let hidden = SigningKey::from_bytes(&[0x31; 32]);
        let payer = account(&hidden);
        let payout2 = keys.0.address(43, keys.1);
        let refund2 = keys.0.address(44, keys.1);
        let grant = intake_terms(
            &intake_body(&payout2, &refund2, "payer", &hex(&payer), 0x62, first_due + 86_400, 4, 2_000_000),
            zec,
            net,
            [[0x53; 32], [0x54; 32]],
        )
        .unwrap();
        let grant = parse_intake_line(&intake_line(&grant), net).unwrap();
        credit(&grant.terms, 8_000_000, 0x72);
        assert!(lodge_many(std::slice::from_ref(&grant), Some(&reveals_file)).is_empty());
        let reveals = load_reveals(&reveals_file, net).unwrap();
        assert_eq!(reveals.len(), 4);
        let v = r.signed(&hidden, Op::PayCancel { payer, program: zyn_vm::program::pay_manage(), schedule: intake_id(&grant.terms) });
        assert!(v["error"].is_null(), "{v}");
        assert!(!v["result"]["receipts"].as_str().unwrap().contains("Refused"), "{v}");
        let exits = r.node.lock().unwrap().state().exits.clone();
        let (ready, _) = payable_from(&exits, &zec, &reveals);
        let to_refund = zynzapd::settle::parse_destination(&refund2, net).unwrap();
        assert_eq!(ready, vec![Payable { index: 0, zatoshi: net_zat, to: to_payout }, Payable { index: 1, zatoshi: 8_000_000, to: to_refund }]);
        assert_eq!(r.node.lock().unwrap().state().conserved(), Ok(()));
    }

    /// `zyn_payIntakeStatus`: waiting, scheduled, or returned (and whether
    /// the return is paid); an unknown id reads as waiting, and no answer
    /// carries an address, a commitment or an amount.
    #[test]
    fn intake_status_says_waiting_scheduled_or_returned() {
        // A PayFund is sequenced only in the node's ZEC.
        let zec = zec_asset();
        use objectvm::pay::intake_id;
        let r = rig("intakestatus");
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let first_due: u64 = 1_793_491_200;
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: first_due - 600 });
        let status = |id: &[u8; 32]| r.call(&format!("{{\"method\":\"zyn_payIntakeStatus\",\"intake\":\"{}\"}}", hex(id)));
        let make = |nonce: u8| {
            let i = intake_terms(
                &intake_body(&keys.0.address(45, keys.1), &keys.0.address(46, keys.1), "nobody", "", nonce, first_due, 2, 2_000_000),
                zec,
                net,
                [[nonce; 32], [nonce ^ 0xFF; 32]],
            )
            .unwrap();
            pay_intakes().lock().unwrap().insert(intake_id(&i.terms), i.clone());
            i
        };
        let fund = |i: &PayIntake, zat: i128, txid: u8| {
            r.operator(Op::PayFund { program: zyn_vm::program::pay_fund(), terms: i.terms, gross: Fixed::raw(zat * 10_000_000_000), external_ref: [txid; 32] });
        };
        let short = make(0x81);
        let full = make(0x82);
        let (sid, fid) = (intake_id(&short.terms), intake_id(&full.terms));
        let state = |v: serde_json::Value| v["result"].clone();

        assert_eq!(state(status(&[0x99; 32])), serde_json::json!({ "state": "waiting" }));
        assert_eq!(state(status(&sid)), serde_json::json!({ "state": "waiting" }));
        // Under one release: no schedule, everything goes back.
        fund(&short, 1_000_000, 0x91);
        assert_eq!(state(status(&sid)), serde_json::json!({ "state": "returned", "paid": false }));
        let index = r.node.lock().unwrap().state().exits.iter().position(|e| e.destination == short.terms.ext.refund).unwrap() as u32;
        r.operator(Op::SettleExit { program: zyn_vm::program::settle_exit(), index, txid: [0xEE; 32] });
        assert_eq!(state(status(&sid)), serde_json::json!({ "state": "returned", "paid": true }));
        // Enough for the lock: scheduled, whatever its refund exits.
        fund(&full, 4_000_000, 0x92);
        assert_eq!(state(status(&fid)), serde_json::json!({ "state": "scheduled" }));
        // Below 0.001 ZEC: no schedule, no exit; the bridge records it as
        // kept and the status says so (audit N10). An unknown id still waits.
        let dust = make(0x83);
        let did = intake_id(&dust.terms);
        fund(&dust, 50_000, 0x93);
        assert_eq!(state(status(&did)), serde_json::json!({ "state": "waiting" }), "nothing on the ledger says it");
        assert!(pay_fund_kept(r.node.lock().unwrap().state(), &dust.terms));
        assert!(!pay_fund_kept(r.node.lock().unwrap().state(), &short.terms), "sent back");
        assert!(!pay_fund_kept(r.node.lock().unwrap().state(), &full.terms), "scheduled");
        record_kept(&did);
        assert_eq!(state(status(&did)), serde_json::json!({ "state": "kept" }));
        assert_eq!(state(status(&[0x98; 32])), serde_json::json!({ "state": "waiting" }));
        // Not an id.
        let v = r.call("{\"method\":\"zyn_payIntakeStatus\",\"intake\":\"abcd\"}");
        assert!(v["error"]["message"].as_str().unwrap().contains("32 hex bytes"), "{v}");
        // The pure decision agrees, and needs the intake to say "returned".
        let n = r.node.lock().unwrap();
        assert_eq!(intake_status(n.state(), &sid, None, false), IntakeStatus::Waiting);
        assert_eq!(intake_status(n.state(), &sid, Some(&short), false), IntakeStatus::Returned { paid: true });
    }

    /// Reveals from many writers at once land as whole lines, each once
    /// (audit N2): the bridge's lodging and `zyn_exitReveal` share one lock
    /// and write each batch in one call.
    #[test]
    fn concurrent_reveal_writers_leave_only_whole_lines() {
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let dir = std::env::temp_dir().join(format!("zyn-reveals-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("reveals");
        let intakes: Vec<PayIntake> = (0..48u8)
            .map(|k| {
                intake_terms(
                    &intake_body(&keys.0.address(60, keys.1), T_ADDR, "nobody", "", k, 1_793_491_200, 2, 2_000_000),
                    ZEC,
                    net,
                    [[k; 32], [k ^ 0x80; 32]],
                )
                .unwrap()
            })
            .collect();
        std::thread::scope(|sc| {
            for chunk in intakes.chunks(6) {
                let file = &file;
                sc.spawn(move || {
                    for i in chunk {
                        assert!(lodge_many(std::slice::from_ref(i), Some(file)).is_empty());
                        // The same lines again, as a reconciliation would.
                        assert!(lodge_many(std::slice::from_ref(i), Some(file)).is_empty());
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.ends_with('\n'));
        assert!(text.lines().all(reveal_line_whole), "a torn or joined line");
        assert_eq!(text.lines().count(), 96);
        assert_eq!(zynzapd::object_exit::load_reveals(&file, net).unwrap().len(), 96);
    }

    /// An append after a crash: a whole last line missing only its newline
    /// gets one; a line cut off mid-write is removed, so it can never end up
    /// in the middle of the file.
    #[test]
    fn an_append_repairs_an_unfinished_tail() {
        let dir = std::env::temp_dir().join(format!("zyn-append-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let line = |b: u8| format!("{T_ADDR} {}", hex(&[b; 32]));
        let whole = dir.join("whole");
        std::fs::write(&whole, line(1)).unwrap();
        append_whole_lines(&whole, &format!("{}\n", line(2)), reveal_line_whole).unwrap();
        assert_eq!(std::fs::read_to_string(&whole).unwrap(), format!("{}\n{}\n", line(1), line(2)));
        let torn = dir.join("torn");
        std::fs::write(&torn, format!("{}\n{}", line(1), &line(3)[..50])).unwrap();
        append_whole_lines(&torn, &format!("{}\n", line(2)), reveal_line_whole).unwrap();
        assert_eq!(std::fs::read_to_string(&torn).unwrap(), format!("{}\n{}\n", line(1), line(2)));
        let only = dir.join("only");
        std::fs::write(&only, &line(3)[..20]).unwrap();
        append_whole_lines(&only, &format!("{}\n", line(2)), reveal_line_whole).unwrap();
        assert_eq!(std::fs::read_to_string(&only).unwrap(), format!("{}\n", line(2)));
    }

    /// Unfunded intakes older than 14 days move to the archive (audit N7):
    /// the line is appended there and the intake leaves the live map; a
    /// funded one and a young one stay. A late deposit to an archived intake
    /// restores it and still funds it. The ceiling counts live intakes.
    #[test]
    fn expired_intakes_move_to_the_archive_and_a_late_deposit_still_funds() {
        use zyn_custody::watcher::WatcherAction;
        use zynzapd::object_bridge::{decide, Decided, Pass};
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let dir = std::env::temp_dir().join(format!("zyn-expiry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files = PayFiles { live: dir.join("chain-212.pay-intakes"), archive: dir.join("chain-212.pay-intakes.archive"), kept: dir.join("chain-212.pay-kept"), network: net };
        let now = 1_800_000_000;
        let make = |nonce: u8, created: u64| {
            let mut i = intake_terms(
                &intake_body(&keys.0.address(70, keys.1), T_ADDR, "nobody", "", nonce, 1_793_491_200, 2, 2_000_000),
                ZEC,
                net,
                [[nonce; 32], [nonce ^ 0x80; 32]],
            )
            .unwrap();
            i.created = created;
            i
        };
        let stale = make(0x91, now - INTAKE_EXPIRY_SECS);
        let funded = make(0x92, now - INTAKE_EXPIRY_SECS - 1);
        let refunded = make(0x93, now - 2 * INTAKE_EXPIRY_SECS);
        let young = make(0x94, now - INTAKE_EXPIRY_SECS + 1);
        let mut vm = ObjectVm::genesis(CHAIN, objectvm::Limits { max_io: 8 });
        vm.market.pay.schedules.insert(objectvm::pay::intake_id(&funded.terms), objectvm::pay::Schedule {
            payer: [0; 32], payee: [0; 32], asset: ZEC, amount: funded.terms.amount, every: funded.terms.every,
            first_due: funded.terms.first_due, index: 0, remaining: Some(2), pot: Fixed::ZERO, reference: [0; 32],
            state: objectvm::pay::ScheduleState::Active, ext: Some(funded.terms.ext),
        });
        // A refund already paid still marks the intake as funded.
        vm.exits.push(objectvm::PendingExit { asset: ZEC, amount: Fixed::whole(1), destination: refunded.terms.ext.refund, since_epoch: 0, paid_by: Some([1; 32]) });
        let mut live: std::collections::BTreeMap<_, _> =
            [&stale, &funded, &refunded, &young].into_iter().map(|i| (objectvm::pay::intake_id(&i.terms), i.clone())).collect();
        let sid = objectvm::pay::intake_id(&stale.terms);

        let gone = expire_intakes(&vm, &live, now);
        assert_eq!(gone, vec![stale.clone()]);
        // What expire_pay_intakes does with them: archived (no lock held),
        // then out of memory.
        append_whole_lines(&files.archive, &format!("{}\n", intake_line(&stale)), |l| parse_intake_line(l, net).is_some()).unwrap();
        live.remove(&sid);
        assert_eq!(live.len(), 3, "the ceiling counts these three");
        let text = std::fs::read_to_string(&files.archive).unwrap();
        assert_eq!(text, format!("{}\n", intake_line(&stale)), "the same line format");
        // A second pass chooses nothing more.
        assert!(expire_intakes(&vm, &live, now).is_empty());
        // Compacting leaves only the live lines.
        let all: Vec<String> = [&stale, &funded, &refunded, &young].iter().map(|i| intake_line(i)).collect();
        std::fs::write(&files.live, all.join("\n") + "\n").unwrap();
        let lines: Vec<String> = live.values().map(intake_line).collect();
        compact_intakes(&lines, &files.live, net).unwrap();
        let kept = std::fs::read_to_string(&files.live).unwrap();
        assert_eq!(kept.lines().count(), 3);
        assert!(!kept.contains(&intake_line(&stale)));

        // A late deposit: the archive has it, it is live again (in memory
        // and in the intakes file), and the bridge funds it.
        // The lookup takes no lock and reads a large archive line by line:
        // 20,000 other lines before the one wanted.
        let filler: String = (0..20_000u32).map(|_| format!("{}\n", intake_line(&young))).collect();
        let text = std::fs::read_to_string(&files.archive).unwrap();
        std::fs::write(&files.archive, format!("{filler}{text}")).unwrap();
        let found = find_archived(&files.archive, net, &std::collections::BTreeSet::from([sid]));
        assert_eq!(found.len(), 1);
        assert!(find_archived(&files.archive, net, &std::collections::BTreeSet::from([[0x55; 32]])).is_empty(), "an id the archive lacks");
        let live = Mutex::new(live);
        assert_eq!(restore_intakes(found.clone(), &live, &files, now + 5), 1);
        assert_eq!(restore_intakes(found, &live, &files, now + 6), 0, "already live");
        let back = live.lock().unwrap()[&sid].clone();
        assert_eq!(back.terms, stale.terms);
        assert_eq!(back.created, now + 5);
        assert!(std::fs::read_to_string(&files.live).unwrap().lines().any(|l| parse_intake_line(l, net).is_some_and(|i| i.terms == stale.terms)));
        let gross = Fixed::raw(4_000_000 * 10_000_000_000);
        let credit = [WatcherAction::Credit { account: sid, amount: gross, index: 0, external_ref: [0x76; 32], asset: None }];
        let intakes = std::collections::BTreeMap::from([(sid, back.terms)]);
        match decide(&vm, b"a bridge seed", ZEC, &credit, gross, &intakes) {
            Pass::Apply(d) => assert!(matches!(&d[..], [Decided::Credit { op, .. }] if matches!(**op, Op::PayFund { .. })), "{d:?}"),
            other => panic!("{other:?}"),
        }
    }

    /// A funded intake that a race left in the archive is found at start
    /// and made live again, even when the intakes file cannot take its line
    /// (final review m2).
    #[test]
    fn a_funded_intake_in_the_archive_is_found_and_restored() {
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let dir = std::env::temp_dir().join(format!("zyn-archived-funded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("archive");
        let funded = PayIntake { created: 5, ..sample_intake(&keys, false) };
        let mut idle = PayIntake { created: 6, ..sample_intake(&keys, true) };
        idle.terms.ext.refund = [0x33; 32];
        let fid = objectvm::pay::intake_id(&funded.terms);
        std::fs::write(&archive, format!("{}\n{}\n{}\n", intake_line(&idle), intake_line(&funded), intake_line(&funded))).unwrap();
        let back = archived_funded(&archive, net, |id, _| *id == fid);
        assert_eq!(back, vec![funded.clone()], "once, and only the funded one");
        // By its refund commitment too (a fund that made only a refund).
        let refund = funded.terms.ext.refund;
        assert_eq!(archived_funded(&archive, net, |_, t| t.ext.refund == refund).len(), 1);
        // The intakes file cannot be written: live in memory all the same.
        let files = PayFiles { live: dir.join("no-such-dir").join("live"), archive, kept: dir.join("kept"), network: net };
        let live = Mutex::new(std::collections::BTreeMap::new());
        assert_eq!(restore_intakes(back, &live, &files, 99), 1);
        assert_eq!(live.lock().unwrap()[&fid].created, 99);
    }

    /// The intakes rewrite never deletes a line it cannot decode (final
    /// review I-3): such a line is the only copy of that intake. A last line
    /// cut off before its newline was never acknowledged and is not kept.
    /// The rewrite takes no lock (final review m1).
    #[test]
    fn the_intakes_rewrite_keeps_lines_it_cannot_decode() {
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let dir = std::env::temp_dir().join(format!("zyn-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("chain-212.pay-intakes");
        let a = intake_line(&PayIntake { created: 5, ..sample_intake(&keys, false) });
        let b = intake_line(&PayIntake { created: 6, ..sample_intake(&keys, true) });
        let future = "ff00 a line a later build wrote";
        std::fs::write(&path, format!("{a}\n{future}\n{b}\n{}", &a[..40])).unwrap();
        // Only `b` is live now.
        compact_intakes(std::slice::from_ref(&b), &path, net).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, format!("{future}\n{b}\n"));
    }

    /// A stop on an extended schedule waits while the pay clock is more than
    /// two minutes behind the wall clock (audit N1): the releases that fell
    /// due meanwhile are the beneficiary's.
    #[test]
    fn a_stop_waits_while_the_pay_clock_catches_up() {
        use objectvm::pay::intake_id;
        let r = rig("stopclock");
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let t0 = now_secs();
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: t0 - 600 });
        let hidden = SigningKey::from_bytes(&[0x32; 32]);
        let payer = account(&hidden);
        let grant = intake_terms(
            &intake_body(&keys.0.address(47, keys.1), &keys.0.address(48, keys.1), "payer", &hex(&payer), 0x63, t0 + 86_400, 4, 2_000_000),
            zec_asset(),
            net,
            [[0x55; 32], [0x56; 32]],
        )
        .unwrap();
        r.operator(Op::PayFund { program: zyn_vm::program::pay_fund(), terms: grant.terms, gross: Fixed::raw(8_000_000 * 10_000_000_000), external_ref: [0x73; 32] });
        let schedule = intake_id(&grant.terms);
        let stop = || r.signed(&hidden, Op::PayCancel { payer, program: zyn_vm::program::pay_manage(), schedule });
        let v = stop();
        assert_eq!(v["error"]["message"], "scheduled payments are catching up; try again in a few minutes", "{v}");
        assert!(r.node.lock().unwrap().state().market.pay.schedules[&schedule].state == objectvm::pay::ScheduleState::Active);
        // Caught up: the stop goes through.
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: t0 });
        let v = stop();
        assert!(v["error"].is_null(), "{v}");
        assert!(!v["result"]["receipts"].as_str().unwrap().contains("Refused"), "{v}");
        // The pure rule: only extended schedules, and only a stale clock.
        let n = r.node.lock().unwrap();
        let cancel = Op::PayCancel { payer, program: zyn_vm::program::pay_manage(), schedule: [0x99; 32] };
        assert_eq!(pay_stop_clock(n.state(), &cancel, t0 + 3600), Ok(()), "no such schedule: the ledger refuses it");
        let cancel = Op::PayCancel { payer, program: zyn_vm::program::pay_manage(), schedule };
        assert_eq!(pay_stop_clock(n.state(), &cancel, t0 + PAY_CLOCK_STALE_SECS), Ok(()));
        assert_eq!(pay_stop_clock(n.state(), &cancel, t0 + PAY_CLOCK_STALE_SECS + 1), Err(PAY_CATCHING_UP));
    }

    /// No intakes unless the deposit bridge and the exit settler both run
    /// (audit N8): a deposit would not be credited, or a release not paid.
    #[test]
    fn intakes_wait_for_the_bridge_and_the_settler() {
        let r = rig("intakeservices");
        let keys = test_keys();
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: now_secs() });
        let body = intake_body(&keys.0.address(80, keys.1), &keys.0.address(81, keys.1), "nobody", "", 0x47, now_secs() + 86_400, 2, 2_000_000);
        let call = || -> serde_json::Value {
            serde_json::from_str(&handle(&body, &r.node, &r.journal, false, &r.pub_log, &r.dir, CHAIN, None, &r.sync, Some(&keys), "ip:127.0.0.1")).unwrap()
        };
        for (bridge, settler) in [(false, false), (true, false), (false, true)] {
            set_pay_services_for_test(bridge, settler);
            assert_eq!(call()["error"]["message"], "this node is not taking scheduled payments right now");
        }
        set_pay_services_for_test(true, true);
        let v = call();
        assert!(v["error"].is_null(), "{v}");
    }

    /// A PayFund whose terms name another asset than the node's ZEC is never
    /// sequenced, by any door (audit N9): refused before the journal, with
    /// no schedule, no supply and no exit.
    #[test]
    fn a_pay_fund_in_another_asset_is_never_sequenced() {
        let r = rig("payfundasset");
        let keys = test_keys();
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: 1_793_491_200 - 600 });
        let other = intake_terms(
            &intake_body(&keys.0.address(82, keys.1), T_ADDR, "nobody", "", 0x48, 1_793_491_200, 2, 2_000_000),
            [0x10; 32],
            consensus_network(keys.1),
            [[0x57; 32], [0x58; 32]],
        )
        .unwrap();
        assert_ne!(other.terms.asset, zec_asset());
        let fund = Op::PayFund { program: zyn_vm::program::pay_fund(), terms: other.terms, gross: Fixed::raw(4_000_000 * 10_000_000_000), external_ref: [0x77; 32] };
        let seq = r.node.lock().unwrap().state().seq;
        let receipts = apply_operator(&fund, &r.node, &r.journal, &r.pub_log, &r.dir, CHAIN);
        assert_eq!(receipts, vec![objectvm::Receipt::Refused("a scheduled payment is funded only in ZEC")]);
        let n = r.node.lock().unwrap();
        assert_eq!(n.state().seq, seq, "nothing sequenced");
        assert!(n.state().market.pay.schedules.is_empty());
        assert!(n.state().issued.get(&[0x10; 32]).is_none() && n.state().exits.is_empty());
        assert_eq!(pay_fund_asset(&fund, &zec_asset()), Some("a scheduled payment is funded only in ZEC"));
        let zec_terms = objectvm::pay::PayTerms { asset: zec_asset(), ..other.terms };
        assert_eq!(pay_fund_asset(&Op::PayFund { program: zyn_vm::program::pay_fund(), terms: zec_terms, gross: Fixed::raw(1), external_ref: [1; 32] }, &zec_asset()), None);
    }

    /// The exit index answers what a full scan answers, as exits are added
    /// (audit N11), and starts again for another ledger.
    #[test]
    fn the_exit_index_matches_a_full_scan() {
        let exit = |d: u8, paid: bool| objectvm::PendingExit {
            asset: ZEC, amount: Fixed::whole(1), destination: [d; 32], since_epoch: 0, paid_by: paid.then_some([9; 32]),
        };
        let mut vm = ObjectVm::genesis(CHAIN, objectvm::Limits { max_io: 8 });
        let scan = |vm: &ObjectVm, d: u8| -> Vec<u32> {
            vm.exits.iter().enumerate().filter(|(_, e)| e.destination == [d; 32]).map(|(i, _)| i as u32).collect()
        };
        for round in 0..5u8 {
            for k in 0..40u8 {
                vm.exits.push(exit(k % 7, (k + round) % 3 == 0));
            }
            for d in 0..9u8 {
                assert_eq!(exits_to(&vm, &[d; 32]), scan(&vm, d), "round {round} destination {d}");
            }
        }
        // Another ledger, shorter or with a different last exit: rebuilt.
        let mut other = ObjectVm::genesis(CHAIN, objectvm::Limits { max_io: 8 });
        other.exits.push(exit(3, false));
        assert_eq!(exits_to(&other, &[3; 32]), vec![0]);
        for _ in 0..300 {
            other.exits.push(exit(8, false));
        }
        assert_eq!(exits_to(&other, &[3; 32]), vec![0]);
        assert_eq!(exits_to(&other, &[8; 32]).len(), 300);
    }

    /// A Sapling address, or a unified address with no Orchard receiver, is
    /// refused with what to use instead (audit N13).
    #[test]
    fn a_shielded_address_without_orchard_says_what_to_use() {
        use zcash_address::unified::{Address as Ua, Encoding, Receiver};
        use zcash_address::ToAddress as _;
        use zcash_protocol::consensus::{Network, NetworkType};
        let net = Network::TestNetwork;
        let sapling = zcash_address::ZcashAddress::from_sapling(NetworkType::Test, [7; 43]).encode();
        assert!(sapling.starts_with("ztestsapling1"), "{sapling}");
        assert_eq!(canonical_destination(&sapling, net).unwrap_err(), "use a unified address with an Orchard receiver");
        let ua = Ua::try_from_items(vec![Receiver::Sapling([7; 43]), Receiver::P2pkh([1; 20])]).unwrap().encode(&NetworkType::Test);
        assert_eq!(canonical_destination(&ua, net).unwrap_err(), "use a unified address with an Orchard receiver");
        // Through the door's parser too, for the payout and the refund.
        let keys = test_keys();
        let ok = keys.0.address(11, keys.1);
        let body = intake_body(&sapling, &ok, "nobody", "", 0x49, 1_793_491_200, 2, 2_000_000);
        assert_eq!(intake_terms(&body, ZEC, net, [[1; 32], [2; 32]]).unwrap_err(), "use a unified address with an Orchard receiver");
        // A mainnet Sapling address on testnet, or nonsense, is not an address here.
        let main = zcash_address::ZcashAddress::from_sapling(NetworkType::Main, [7; 43]).encode();
        assert_eq!(canonical_destination(&main, net).unwrap_err(), "not a transparent or unified address for this network");
        assert_eq!(canonical_destination("nonsense", net).unwrap_err(), "not a transparent or unified address for this network");
    }

    /// `zyn_payByPayer` (audit N14): a payer's public extended schedules,
    /// newest first; private ones and other payers' are absent; bad hex is
    /// an error.
    #[test]
    fn pay_by_payer_lists_a_payers_public_grants_only() {
        use objectvm::pay::intake_id;
        let r = rig("paybypayer");
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let t0: u64 = 1_793_491_200;
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: t0 - 600 });
        let (alice, bob) = ([0xA7; 32], [0xB7; 32]);
        let fund = |payer: [u8; 32], nonce: u8, first_due: u64, public: bool| {
            let mut i = intake_terms(
                &intake_body(&keys.0.address(90, keys.1), T_ADDR, "payer", &hex(&payer), nonce, first_due, 2, 2_000_000),
                zec_asset(),
                net,
                [[nonce; 32], [nonce ^ 0x80; 32]],
            )
            .unwrap();
            i.terms.ext.public = public;
            r.operator(Op::PayFund { program: zyn_vm::program::pay_fund(), terms: i.terms, gross: Fixed::raw(4_000_000 * 10_000_000_000), external_ref: [nonce; 32] });
            pay_intakes().lock().unwrap().insert(intake_id(&i.terms), i.clone());
            intake_id(&i.terms)
        };
        let call = |payer: &str| r.call(&format!("{{\"method\":\"zyn_payByPayer\",\"payer\":\"{payer}\"}}"));
        let ids = |v: serde_json::Value| -> Vec<String> {
            v["result"]["ids"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect()
        };
        // Asked before any schedule exists: the index starts empty.
        assert!(ids(call(&hex(&alice))).is_empty());
        let early = fund(alice, 0xC1, t0 + 86_400, true);
        let late = fund(alice, 0xC2, t0 + 10 * 86_400, true);
        let private = fund(alice, 0xC3, t0 + 20 * 86_400, false);
        let other = fund(bob, 0xC4, t0 + 86_400, true);
        assert!(r.node.lock().unwrap().state().market.pay.schedules.contains_key(&private));
        assert_eq!(ids(call(&hex(&alice))), vec![hex(&late), hex(&early)]);
        assert_eq!(ids(call(&hex(&bob))), vec![hex(&other)]);
        assert!(ids(call(&hex(&[0xC0; 32]))).is_empty());
        // Built from scratch, it says the same.
        let mut fresh = PayerIndex::new();
        fresh.catch_up(&r.node.lock().unwrap().state().market.pay);
        assert_eq!(fresh.of(&alice, 100), vec![late, early]);
        for bad in ["abcd", &"zz".repeat(32), &"ab".repeat(33)] {
            assert_eq!(call(bad)["error"]["message"], "payer must be 64 hex characters");
        }
        let v = r.call("{\"method\":\"zyn_payByPayer\"}");
        assert_eq!(v["error"]["message"], "payer must be 64 hex characters");
        // zyn_paySchedules names the payer and the planned releases of a
        // public grant (round 2, F3), and neither for a private one.
        let v = r.call(&format!("{{\"method\":\"zyn_paySchedules\",\"ids\":\"{},{}\"}}", hex(&late), hex(&private)));
        let rows = v["result"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{v}");
        let row = |id: &[u8; 32]| rows.iter().find(|x| x["id"] == hex(id)).unwrap().clone();
        assert_eq!(row(&late)["payer"], hex(&alice));
        assert_eq!(row(&late)["planned"], 2);
        assert!(row(&private).get("payer").is_none() && row(&private).get("planned").is_none());
    }

    /// `zyn_exitReveal` files the canonical address (round 2, F2): a padded
    /// unified address reproduces the same commitment and is written as its
    /// Orchard-only re-encoding; one past the cap is refused.
    #[test]
    fn an_exit_reveal_is_filed_in_canonical_form() {
        use zcash_address::unified::{Address as Ua, Container, Encoding, Receiver};
        let r = rig("revealcanon");
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let t0: u64 = 1_793_491_200;
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: t0 - 600 });
        // A holder's own wallet: an exit to the vault's own address is refused.
        let user = zyn_custody::shielded::VaultKeys::from_spending_key([0x31; 32]).unwrap();
        let plain = user.address(95, keys.1);
        let salt = [0x5C; 32];
        let i = intake_terms(&intake_body(&keys.0.address(94, keys.1), &plain, "nobody", "", 0x4A, t0, 2, 2_000_000), zec_asset(), net, [[0x5B; 32], salt]).unwrap();
        // Under one release: everything goes back to the refund, as an exit.
        r.operator(Op::PayFund { program: zyn_vm::program::pay_fund(), terms: i.terms, gross: Fixed::raw(1_000_000 * 10_000_000_000), external_ref: [0x78; 32] });
        let (_, ua) = <Ua as Encoding>::decode(&plain).unwrap();
        let mut items = ua.items();
        items.push(Receiver::Unknown { typecode: 0xC0, data: vec![0x5A; 60] });
        let padded = Ua::try_from_items(items.clone()).unwrap().encode(&keys.1);
        let path = std::env::temp_dir().join(format!("zyn-reveal-canon-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let _ = REVEALS_PATH.set(path);
        let path = REVEALS_PATH.get().unwrap().clone();
        let call = |method: &str, address: &str| -> serde_json::Value {
            let body = format!("{{\"method\":\"{method}\",\"address\":\"{address}\",\"salt\":\"{}\"}}", hex(&salt));
            serde_json::from_str(&handle(&body, &r.node, &r.journal, false, &r.pub_log, &r.dir, CHAIN, None, &r.sync, Some(&keys), "ip:127.0.0.1")).unwrap()
        };
        // The same commitment either way, and the one the exit carries.
        assert_eq!(call("zyn_exitCommitment", &padded)["result"], call("zyn_exitCommitment", &plain)["result"]);
        assert_eq!(call("zyn_exitCommitment", &plain)["result"]["destination"], hex(&i.terms.ext.refund));
        let v = call("zyn_exitReveal", &padded);
        assert_eq!(v["result"]["filed"], true, "{v}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.lines().any(|l| l == format!("{plain} {}", hex(&salt))), "{text}");
        assert!(!text.contains(&padded));
        // Past the cap: refused, nothing filed.
        items.push(Receiver::Unknown { typecode: 0xC1, data: vec![0x5A; 600] });
        let huge = Ua::try_from_items(items).unwrap().encode(&keys.1);
        assert_eq!(call("zyn_exitReveal", &huge)["error"]["message"], "that address is too long");
    }

    /// Caps at the door (audit N0): releases, the step between them and the
    /// last release's distance from now are bounded, in one sentence.
    #[test]
    fn intake_caps_refuse_a_schedule_that_is_too_long() {
        use objectvm::pay::Every;
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let (payout, refund) = (keys.0.address(11, keys.1), keys.0.address(12, keys.1));
        let body = |every: &str, periods: u32| {
            intake_body(&payout, &refund, "nobody", "", 0x44, 1_793_491_200, periods, 2_000_000).replace("d:1", every)
        };
        let parse = |every: &str, periods: u32| intake_terms(&body(every, periods), ZEC, net, [[1; 32], [2; 32]]);
        for (every, periods) in [("d:3661", 2), ("m:121", 2), ("d:1", 1201), ("m:4294967295", 80_000_001)] {
            assert_eq!(parse(every, periods).unwrap_err(), "the schedule is too long", "{every} {periods}");
        }
        for (every, periods) in [("d:3660", 2), ("m:120", 2), ("d:1", 1200)] {
            assert!(parse(every, periods).is_ok(), "{every} {periods}");
        }
        // The last release at most 100 years after now.
        let now = 1_793_491_200;
        let mut t = parse("d:3650", 11).unwrap().terms;
        t.first_due = now;
        assert_eq!(intake_horizon(&t, now), Ok(()), "10 x 3650 days is under 100 years");
        t.every = Every::Days(3660);
        assert_eq!(intake_horizon(&t, now), Err("the schedule is too long"));
        t.every = Every::Months(120);
        t.periods = Some(12);
        assert_eq!(intake_horizon(&t, now), Err("the schedule is too long"), "1320 months");
        t.periods = Some(10);
        assert_eq!(intake_horizon(&t, now), Ok(()), "1080 months");
    }

    /// The audit's request (`m:4294967295`, 80000001 releases) is refused, and
    /// the node keeps answering: its lock is not poisoned. The ledger's own
    /// check of such terms, under the lock, is an error and not a panic.
    #[test]
    fn the_audits_calendar_request_is_refused_and_the_node_keeps_answering() {
        let r = rig("intakecal");
        let keys = test_keys();
        set_pay_services_for_test(true, true);
        r.operator(Op::PayClock { program: zyn_vm::program::pay_clock(), at: now_secs() });
        let (payout, refund) = (keys.0.address(11, keys.1), keys.0.address(12, keys.1));
        let call = |body: &str| -> serde_json::Value {
            let out = handle(body, &r.node, &r.journal, false, &r.pub_log, &r.dir, CHAIN, None, &r.sync, Some(&keys), "ip:127.0.0.1");
            serde_json::from_str(&out).expect("JSON")
        };
        let body = intake_body(&payout, &refund, "nobody", "", 0x44, now_secs() + 86_400, 80_000_001, 2_000_000)
            .replace("d:1", "m:4294967295");
        let v = call(&body);
        assert_eq!(v["error"]["message"], "the schedule is too long", "{v}");
        // The terms past the door's caps still get an error from the ledger.
        let mut t = intake_terms(&intake_body(&payout, &refund, "nobody", "", 0x44, now_secs() + 86_400, 2, 2_000_000), ZEC, consensus_network(keys.1), [[1; 32], [2; 32]]).unwrap().terms;
        t.every = objectvm::pay::Every::Months(u32::MAX);
        t.periods = Some(80_000_001);
        assert!(r.node.lock().unwrap().state().check_terms(&t).is_err());
        assert!(!r.node.is_poisoned());
        let v = call("{\"method\":\"zyn_status\"}");
        assert!(v["error"].is_null(), "{v}");
    }

    /// The beneficiary must be shielded; the refund may go to either kind.
    #[test]
    fn intake_terms_refuse_a_transparent_payout_but_not_a_transparent_refund() {
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let shielded = keys.0.address(11, keys.1);
        let body = |payout: &str, refund: &str| format!(
            "{{\"amount\":\"2000000\",\"every\":\"d:30\",\"first_due\":\"1793491200\",\"periods\":\"4\",\"stop\":\"nobody\",\"payer\":\"\",\"nonce\":\"{}\",\"payout_address\":\"{payout}\",\"refund_address\":\"{refund}\"}}",
            hex(&[0x44; 32])
        );
        let e = intake_terms(&body(T_ADDR, &shielded), [0x10; 32], net, [[1; 32], [2; 32]]).unwrap_err();
        assert_eq!(e, "use a shielded address for the beneficiary");
        let ok = intake_terms(&body(&shielded, T_ADDR), [0x10; 32], net, [[1; 32], [2; 32]]).unwrap();
        assert!(matches!(ok.refund.dest, zyn_custody::payout::Destination::Transparent(_)));
        assert!(matches!(ok.payout.dest, zyn_custody::payout::Destination::Shielded(_)));
    }

    /// Intakes need a pay clock that has started and is at most two minutes
    /// behind the wall clock.
    #[test]
    fn intakes_pause_while_the_pay_clock_is_stale() {
        let now = 1_800_000_000;
        assert_eq!(intake_clock(0, now), Err("the pay clock has not started"));
        assert_eq!(intake_clock(now, now), Ok(()));
        assert_eq!(intake_clock(now - PAY_CLOCK_STALE_SECS, now), Ok(()));
        assert_eq!(intake_clock(now - PAY_CLOCK_STALE_SECS - 1, now), Err("scheduled payments are paused on this node"));
        // A clock ahead of the wall clock (a node whose own clock lags) is not stale.
        assert_eq!(intake_clock(now + 30, now), Ok(()));
    }

    fn test_keys() -> (zyn_custody::shielded::VaultKeys, zcash_protocol::consensus::NetworkType) {
        (zyn_custody::shielded::VaultKeys::from_spending_key([7u8; 32]).unwrap(), zcash_protocol::consensus::NetworkType::Test)
    }

    fn sample_intake(keys: &(zyn_custody::shielded::VaultKeys, zcash_protocol::consensus::NetworkType), payer_stop: bool) -> PayIntake {
        let payout = keys.0.address(11, keys.1);
        let refund = keys.0.address(12, keys.1);
        let body = format!(
            "{{\"amount\":\"2000000\",\"every\":\"d:30\",\"first_due\":\"1793491200\",\"periods\":\"4\",\"stop\":\"{}\",\"payer\":\"{}\",\"nonce\":\"{}\",\"payout_address\":\"{payout}\",\"refund_address\":\"{refund}\"}}",
            if payer_stop { "payer" } else { "nobody" },
            if payer_stop { hex(&[0xA1; 32]) } else { String::new() },
            hex(&[0x44; 32])
        );
        intake_terms(&body, [0x10; 32], consensus_network(keys.1), [[5; 32], [6; 32]]).unwrap()
    }

    /// An intake survives the store format: same id, same reveals.
    #[test]
    fn an_intake_line_round_trips_through_the_store() {
        let keys = test_keys();
        let net = consensus_network(keys.1);
        for stop in [true, false] {
            let i = sample_intake(&keys, stop);
            let back = parse_intake_line(&intake_line(&i), net).expect("decodes");
            assert_eq!(objectvm::pay::intake_id(&back.terms), objectvm::pay::intake_id(&i.terms));
            assert_eq!(back, i);
            assert_eq!(back.payout.reveal(), i.payout.reveal());
            assert_eq!(back.refund.line(), i.refund.line());
        }
        assert!(parse_intake_line("zz", net).is_none());
        assert!(parse_intake_line(&format!("{} a b c", intake_line(&sample_intake(&keys, true)).split(' ').next().unwrap()), net).is_none());
        // Loading: a line that does not decode is an error (the bridge stays
        // off), and the lines that decode are still loaded.
        let path = std::env::temp_dir().join(format!("zyn-intakes-{}", std::process::id()));
        let i = PayIntake { created: 1_793_000_000, ..sample_intake(&keys, true) };
        std::fs::write(&path, format!("{}\nnot a line\n", intake_line(&i))).unwrap();
        assert!(load_pay_intakes(&path, net).unwrap_err().contains("line 2"));
        assert_eq!(pay_intakes().lock().unwrap().get(&objectvm::pay::intake_id(&i.terms)), Some(&i));
        // A final line cut off before its newline was never acknowledged:
        // skipped, and the rest loads.
        let line = intake_line(&i);
        std::fs::write(&path, format!("{line}\n{}", &line[..line.len() / 2])).unwrap();
        assert!(load_pay_intakes(&path, net).is_ok());
        // A five-field line from before `<created>` is dated at load.
        let old = intake_line(&PayIntake { created: 0, ..i.clone() });
        let old = old.rsplit_once(' ').unwrap().0;
        std::fs::write(&path, format!("{old}\n")).unwrap();
        assert!(load_pay_intakes(&path, net).is_ok());
        assert!(pay_intakes().lock().unwrap()[&objectvm::pay::intake_id(&i.terms)].created >= 1_793_000_000);
        let _ = std::fs::remove_file(&path);
    }

    /// A deposit to an intake the node did not know (its line lost) is owed
    /// to the intake id; once the intake is known again, the debt replays
    /// through PayFund (audit N3).
    #[test]
    fn a_debt_to_an_intake_replays_once_the_intake_is_known() {
        use zyn_custody::watcher::WatcherAction;
        use zynzapd::object_bridge::{decide, Decided, Pass};
        let keys = test_keys();
        let i = sample_intake(&keys, false);
        let id = objectvm::pay::intake_id(&i.terms);
        let vm = ObjectVm::genesis(CHAIN, objectvm::Limits { max_io: 8 });
        let gross = Fixed::raw(4_000_000 * 10_000_000_000);
        let credit = [WatcherAction::Credit { account: id, amount: gross, index: 0, external_ref: [0x75; 32], asset: None }];
        // Not known: owed to the id, as an unregistered account would be.
        let mut pending = zynzapd::object_ingress::pending::Pending::default();
        match decide(&vm, b"a bridge seed", ZEC, &credit, gross, &Default::default()) {
            Pass::Apply(d) => match &d[..] {
                [Decided::Owed { account, amount, txid, asset }] => pending.owe_in(*account, *amount, *txid, 100, *asset),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
        assert!(pending.replayable(&vm).is_empty(), "an intake id has no viewing key");
        assert!(pending.replayable_with(&vm, |_| false).is_empty());
        // Known again: replayed, and the bridge funds it.
        let replay = pending.replayable_with(&vm, |a| *a == id);
        assert_eq!(replay.len(), 1);
        let intakes = std::collections::BTreeMap::from([(id, i.terms)]);
        match decide(&vm, b"a bridge seed", ZEC, &replay, gross, &intakes) {
            Pass::Apply(d) => match &d[..] {
                [Decided::Credit { op, txid }] => {
                    assert_eq!(*txid, [0x75; 32]);
                    assert!(matches!(**op, Op::PayFund { gross: g, .. } if g == gross), "{op:?}");
                }
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    /// What reaches the settler's file reproduces the commitments the terms
    /// carry, once and only once.
    #[test]
    fn lodged_reveals_reproduce_both_commitments_without_duplicates() {
        let keys = test_keys();
        let i = sample_intake(&keys, false);
        let path = std::env::temp_dir().join(format!("zyn-reveals-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        lodge_reveals(&i, Some(&path)).unwrap();
        lodge_reveals(&i, Some(&path)).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        let revealed = zynzapd::object_exit::load_reveals(&path, consensus_network(keys.1)).unwrap();
        let commitments: Vec<[u8; 32]> = revealed.iter().map(|r| zynzapd::settle::zcash_commitment(&r.address, &r.salt)).collect();
        assert_eq!(commitments, vec![i.terms.ext.payout, i.terms.ext.refund]);
        let _ = std::fs::remove_file(&path);
    }

    /// A unified address padded with unknown receivers is stored as the
    /// Orchard-only re-encoding, and one too long to be real is refused.
    #[test]
    fn a_padded_address_is_stored_canonically_or_refused() {
        use zcash_address::unified::{Address as Ua, Encoding, Receiver};
        let keys = test_keys();
        let net = consensus_network(keys.1);
        let plain = keys.0.address(11, keys.1);
        let (_, parsed) = <Ua as Encoding>::decode(&plain).unwrap();
        let orchard = <Ua as zcash_address::unified::Container>::items(&parsed);
        let mut items = orchard.clone();
        items.push(Receiver::Unknown { typecode: 0xC0, data: vec![0x5A; 60] });
        let padded = Ua::try_from_items(items).unwrap().encode(&keys.1);
        assert!(padded.len() > plain.len() && padded.len() <= 256, "{}", padded.len());
        let (canon, dest) = canonical_destination(&padded, net).unwrap();
        assert_eq!(canon, plain);
        assert_eq!(Some(dest), zynzapd::settle::parse_destination(&plain, net));
        // The commitment is over the destination, so it does not change.
        assert_eq!(
            zynzapd::settle::zcash_commitment(&dest, &[1; 32]),
            zynzapd::settle::zcash_commitment(&zynzapd::settle::parse_destination(&padded, net).unwrap(), &[1; 32])
        );
        let mut items = orchard;
        items.push(Receiver::Unknown { typecode: 0xC0, data: vec![0x5A; 600] });
        let huge = Ua::try_from_items(items).unwrap().encode(&keys.1);
        assert!(huge.len() > 256);
        assert_eq!(canonical_destination(&huge, net).unwrap_err(), "that address is too long");
    }

    #[test]
    fn new_intakes_are_limited_to_thirty_a_minute() {
        let t0 = std::time::Instant::now();
        let at = |s: u64| t0 + std::time::Duration::from_secs(s);
        let mut r = IntakeRate::new();
        for _ in 0..30 {
            assert!(r.allow(at(1_000)));
        }
        assert!(!r.allow(at(1_000)));
        assert!(!r.allow(at(1_059)));
        assert!(r.allow(at(1_060)), "the window rolls");
    }

    /// The limiter runs on a monotonic clock (audit N12): stamps are
    /// `Instant`s, so a wall clock stepped back an hour changes nothing, and
    /// an instant earlier than a stamp (which a monotonic clock never gives)
    /// still cannot hold the window shut past a minute of real time.
    #[test]
    fn a_wall_clock_stepped_back_cannot_lock_intakes() {
        let t0 = std::time::Instant::now();
        let at = |s: u64| t0 + std::time::Duration::from_secs(s);
        let mut r = IntakeRate::new();
        for _ in 0..30 {
            assert!(r.allow(at(3_600)));
        }
        // An earlier instant: refused, not recorded.
        assert!(!r.allow(at(10)));
        assert_eq!(r.stamps.len(), 30);
        // A minute of monotonic time after the stamps, the window is open.
        assert!(r.allow(at(3_660)));
    }

    /// After a crash between credit and lodge, the next start lodges the
    /// reveals of every funded intake, and only those.
    #[test]
    fn reconciliation_lodges_reveals_for_funded_intakes_only() {
        let keys = test_keys();
        let funded = sample_intake(&keys, false);
        let refund_only = {
            let mut i = sample_intake(&keys, true);
            i.terms.nonce = [0x45; 32];
            i.payout = Lodging { salt: [9; 32], ..i.payout };
            i.refund = Lodging { salt: [10; 32], ..i.refund };
            i.terms.ext.payout = zynzapd::settle::zcash_commitment(&i.payout.dest, &[9; 32]);
            i.terms.ext.refund = zynzapd::settle::zcash_commitment(&i.refund.dest, &[10; 32]);
            i
        };
        let idle = {
            let mut i = sample_intake(&keys, true);
            i.terms.nonce = [0x46; 32];
            i.payout = Lodging { salt: [11; 32], ..i.payout };
            i.terms.ext.payout = zynzapd::settle::zcash_commitment(&i.payout.dest, &[11; 32]);
            i
        };
        let mut vm = ObjectVm::genesis(212, objectvm::Limits { max_io: 8 });
        vm.market.pay.schedules.insert(objectvm::pay::intake_id(&funded.terms), objectvm::pay::Schedule {
            payer: [0; 32], payee: [0; 32], asset: [0x10; 32], amount: funded.terms.amount, every: funded.terms.every,
            first_due: funded.terms.first_due, index: 0, remaining: Some(4), pot: zyn_vm::Fixed::ZERO, reference: [0; 32],
            state: objectvm::pay::ScheduleState::Active, ext: Some(funded.terms.ext),
        });
        vm.exits.push(objectvm::PendingExit {
            asset: [0x10; 32], amount: zyn_vm::Fixed::whole(1), destination: refund_only.terms.ext.refund, since_epoch: 0, paid_by: None,
        });
        let all: std::collections::BTreeMap<_, _> = [&funded, &refund_only, &idle]
            .into_iter()
            .map(|i| (objectvm::pay::intake_id(&i.terms), i.clone()))
            .collect();
        let path = std::env::temp_dir().join(format!("zyn-reconcile-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert_eq!(reconcile_pay_reveals(&vm, &all, Some(&path)), 2);
        let text = std::fs::read_to_string(&path).unwrap();
        for l in [&funded.payout, &funded.refund, &refund_only.payout, &refund_only.refund] {
            assert!(text.lines().any(|x| x == l.line()), "{text}");
        }
        assert!(!text.contains(&idle.payout.line()));
        assert_eq!(reconcile_pay_reveals(&vm, &all, Some(&path)), 2);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 4, "a second start adds nothing");
        // A reveals file that cannot be written is reported, not swallowed.
        let bad = std::path::Path::new("/nonexistent-dir/reveals");
        assert!(lodge_reveals(&funded, Some(bad)).is_err());
        let _ = std::fs::remove_file(&path);
    }

    /// Reconciling many intakes with some reveals already filed appends only
    /// the missing lines, once each, and queues only those.
    #[test]
    fn reconciliation_appends_only_the_missing_reveals_once() {
        let keys = test_keys();
        let mut vm = ObjectVm::genesis(212, objectvm::Limits { max_io: 8 });
        let mut all = std::collections::BTreeMap::new();
        for n in 0..6u8 {
            let mut i = sample_intake(&keys, false);
            i.terms.nonce = [0x80 + n; 32];
            i.payout = Lodging { salt: [0x80 + n; 32], ..i.payout };
            i.refund = Lodging { salt: [0x90 + n; 32], ..i.refund };
            i.terms.ext.payout = zynzapd::settle::zcash_commitment(&i.payout.dest, &i.payout.salt);
            i.terms.ext.refund = zynzapd::settle::zcash_commitment(&i.refund.dest, &i.refund.salt);
            let id = objectvm::pay::intake_id(&i.terms);
            vm.market.pay.schedules.insert(id, objectvm::pay::Schedule {
                payer: [0; 32], payee: [0; 32], asset: [0x10; 32], amount: i.terms.amount, every: i.terms.every,
                first_due: i.terms.first_due, index: 0, remaining: Some(4), pot: zyn_vm::Fixed::ZERO, reference: [0; 32],
                state: objectvm::pay::ScheduleState::Active, ext: Some(i.terms.ext),
            });
            all.insert(id, i);
        }
        let list: Vec<&PayIntake> = all.values().collect();
        let path = std::env::temp_dir().join(format!("zyn-reconcile-many-{}", std::process::id()));
        // Two intakes already filed, and the file lacks its final newline.
        let pre = format!("{}\n{}\n{}", list[0].payout.line(), list[0].refund.line(), list[1].payout.line());
        std::fs::write(&path, &pre).unwrap();
        assert_eq!(reconcile_pay_reveals(&vm, &all, Some(&path)), 6);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 12, "{text}");
        let mut seen = std::collections::HashSet::new();
        assert!(text.lines().all(|l| seen.insert(l.to_string())), "no line twice");
        assert!(text.starts_with(&pre) && list.iter().all(|i| text.lines().any(|l| l == i.refund.line())));
        {
            // Other tests share the queue, so look for these reveals, not a count.
            let q = NEW_REVEALS.lock().unwrap();
            let queued = |l: &Lodging| q.iter().filter(|r| **r == l.reveal()).count();
            assert_eq!(queued(&list[0].payout) + queued(&list[0].refund) + queued(&list[1].payout), 0, "already filed: not queued");
            assert_eq!(queued(&list[1].refund) + queued(&list[5].payout) + queued(&list[5].refund), 3, "missing: queued once");
        }
        assert_eq!(reconcile_pay_reveals(&vm, &all, Some(&path)), 6);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "a second start changes nothing");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_pool_and_a_swap_through_the_door() {
        let r = rig("swap");
        let alice = SigningKey::from_bytes(&[21u8; 32]);
        let bob = SigningKey::from_bytes(&[22u8; 32]);
        let (a, b) = (account(&alice), account(&bob));
        for (owner, asset, n) in [(a, ZEC, 1u8), (a, USD, 2), (b, ZEC, 3)] {
            r.operator(Op::Mint { asset, amount: Fixed::whole(100), owner, nonce: [n; 32] });
        }

        let ins: Vec<_> = [r.live(&a, ZEC), r.live(&a, USD)]
            .concat()
            .into_iter()
            .map(|(c, _)| (c, zyn_vm::object::nullifier(&[1; 32], &c)))
            .collect();
        let v = r.signed(&alice, Op::CreatePool {
            provider: a,
            program: zyn_vm::program::add_liquidity(),
            asset_a: ZEC,
            asset_b: USD,
            amount_a: Fixed::whole(100),
            amount_b: Fixed::whole(100),
            fee_bps: 30,
            inputs: ins,
            change: vec![],
            nonce: [0x51; 32],
        });
        assert!(v["result"]["receipts"].as_str().unwrap().contains("Pooled"), "{v}");

        let pool = market::pool_id(&ZEC, &USD);
        let (c, _) = r.live(&b, ZEC)[0];
        let v = r.signed(&bob, Op::Swap {
            trader: b,
            program: zyn_vm::program::amm_swap(),
            pool,
            sell_a: true,
            amount_in: Fixed::whole(40),
            min_out: Fixed::ZERO,
            inputs: vec![(c, zyn_vm::object::nullifier(&[2; 32], &c))],
            change: vec![output(b, ZEC, Fixed::whole(60), 0x61)],
            nonce: [0x52; 32],
        });
        assert!(v["result"]["receipts"].as_str().unwrap().contains("Ordered"), "{v}");

        // Bob's change is published for him to find, and his input retired.
        {
            let p = r.pub_log.lock().unwrap();
            let change = zyn_vm::object::commitment(&output(b, ZEC, Fixed::whole(60), 0x61).note).unwrap();
            assert!(p.outputs.iter().any(|(cm, _, _)| cm == &hex(&change)));
            assert!(p.nullifiers.contains(&hex(&zyn_vm::object::nullifier(&[2; 32], &c))));
        }

        let m = r.call("{\"method\":\"zyn_market\"}");
        assert_eq!(m["result"]["pools"][0]["pending"], 1, "{m}");
        assert_eq!(m["result"]["pools"][0]["reserve_a"], Fixed::whole(100).0.to_string());

        r.operator(ObjectVm::seal_intent());
        let m = r.call("{\"method\":\"zyn_market\"}");
        assert_eq!(m["result"]["pools"][0]["pending"], 0);
        assert_eq!(m["result"]["pools"][0]["reserve_a"], Fixed::whole(140).0.to_string());

        // Bob, and only somebody holding his nonce, finds what he is owed.
        let proceeds = market::claim_id(&market::order_id(&b, &[0x52; 32]), 0);
        let v = r.call(&format!("{{\"method\":\"zyn_claims\",\"ids\":\"{}\"}}", hex(&proceeds)));
        let row = &v["result"][0];
        assert_eq!(row["asset"], hex(&USD));
        let owed: i128 = row["amount"].as_str().unwrap().parse().unwrap();
        assert!(owed > 0);

        let v = r.signed(&bob, Op::Claim {
            owner: b,
            program: zyn_vm::program::claim(),
            claims: vec![proceeds],
            outputs: vec![output(b, USD, Fixed(owed), 0x71)],
        });
        assert!(v["result"]["receipts"].as_str().unwrap().contains("Claimed"), "{v}");
        let v = r.call(&format!("{{\"method\":\"zyn_claims\",\"ids\":\"{}\"}}", hex(&proceeds)));
        assert_eq!(v["result"].as_array().unwrap().len(), 0, "redeemed once");
    }

    /// The NFT cycle through the node: mint, a signed listing that names no
    /// seller, a buyer who pays price plus fee from what `zyn_offers` says,
    /// and a seller who finds the proceeds by their own nonce.
    #[test]
    fn an_item_sells_through_the_door() {
        let r = rig("nft");
        let alice = SigningKey::from_bytes(&[31u8; 32]);
        let bob = SigningKey::from_bytes(&[32u8; 32]);
        let (a, b) = (account(&alice), account(&bob));
        const CAVE: [u8; 32] = [0xCA; 32];
        let view = |k: u8| zyn_vm::note_enc::viewing_public(&zyn_vm::note_enc::StaticSecret::from([k; 32]));
        for (key, who, k) in [(&alice, a, 1), (&bob, b, 2)] {
            let v = r.signed(key, Op::Register { account: who, program: zyn_vm::program::register_viewing_key(), viewing: view(k) });
            assert!(v.get("error").is_none(), "{v}");
        }
        r.operator(Op::Mint { asset: ZEC, amount: Fixed::whole(50), owner: b, nonce: [9; 32] });
        r.operator(Op::RegisterCollection {
            program: zyn_vm::program::register_collection(),
            asset: CAVE,
            creator: [0x7E; 32],
            quote: ZEC,
            fee_bps: 100,
            cap: 10,
        });
        let mint = {
            let n = r.node.lock().unwrap();
            objectvm::primary::mint_item(n.state(), CAVE, 4, a, [0x44; 32], zyn_vm::note_enc::StaticSecret::from([5; 32])).unwrap()
        };
        r.operator(mint);
        let asset = market::item_asset(&CAVE, 4);
        let (item, _) = r.live(&a, asset)[0];
        let nf = zyn_vm::object::nullifier(&[1; 32], &item);

        let v = r.signed(&alice, Op::List {
            seller: a,
            program: zyn_vm::program::place_offer(),
            item,
            item_nullifier: nf,
            price_asset: ZEC,
            price_amount: Fixed::whole(10),
            expires_at_epoch: 1_000,
            nonce: [0x61; 32],
        });
        assert!(v["result"]["receipts"].as_str().unwrap().contains("Listed"), "{v}");

        let offers = r.call("{\"method\":\"zyn_offers\"}");
        let o = &offers["result"]["offers"][0];
        assert_eq!(o["serial"], 4);
        assert_eq!(o["collection"], hex(&CAVE));
        assert_eq!(o["nullifier"], hex(&nf));
        assert!(!offers.to_string().contains(&hex(&a)), "a listing names no seller");
        let pay: i128 = o["pay_raw"].as_str().unwrap().parse().unwrap();
        assert_eq!(pay, Fixed(10_100_000_000_000_000_000).0);
        let items = r.call(&format!("{{\"method\":\"zyn_items\",\"assets\":\"{}\"}}", hex(&asset)));
        assert_eq!(items["result"][0]["serial"], 4);

        let (c, _) = r.live(&b, ZEC)[0];
        let v = r.signed(&bob, Op::TakeOffer {
            buyer: b,
            program: zyn_vm::program::take_offer(),
            item,
            item_nullifier: nf,
            payment: vec![(c, zyn_vm::object::nullifier(&[2; 32], &c))],
            outputs: vec![
                output(b, asset, market::ITEM_UNIT, 0x81),
                output(b, ZEC, Fixed(Fixed::whole(50).0 - pay), 0x82),
            ],
        });
        assert!(v["result"]["receipts"].as_str().unwrap().contains("Taken"), "{v}");
        assert_eq!(r.live(&b, asset).len(), 1, "Bob holds serial 4");

        let proceeds = market::claim_id(&market::listing_source(&a, &[0x61; 32]), 0);
        let v = r.call(&format!("{{\"method\":\"zyn_claims\",\"ids\":\"{}\"}}", hex(&proceeds)));
        assert_eq!(v["result"][0]["amount"], Fixed(9_900_000_000_000_000_000).0.to_string());
    }

    #[test]
    fn a_payer_can_look_up_where_to_pay_a_registered_account() {
        let r = rig("viewing");
        let key = SigningKey::from_bytes(&[0x77; 32]);
        let who = account(&key);
        let v = r.call(&format!("{{\"method\":\"zyn_viewingKey\",\"account\":\"{}\"}}", hex(&who)));
        assert!(v["error"]["message"].as_str().unwrap().contains("not registered"), "{v}");
        let v = r.signed(&key, Op::Register { account: who, program: zyn_vm::program::register_viewing_key(), viewing: [0x42; 32] });
        assert!(v.get("error").is_none(), "{v}");
        let v = r.call(&format!("{{\"method\":\"zyn_viewingKey\",\"account\":\"{}\"}}", hex(&who)));
        assert_eq!(v["result"]["viewing"], hex(&[0x42; 32]));
    }

    /// Only the account an intent names can sign it — including a claim,
    /// which would otherwise let anyone who learned an id collect it.
    #[test]
    fn a_claim_needs_its_owners_signature() {
        let r = rig("claimsig");
        let bob = SigningKey::from_bytes(&[23u8; 32]);
        let eve = SigningKey::from_bytes(&[24u8; 32]);
        let intent = Op::Claim {
            owner: account(&bob),
            program: zyn_vm::program::claim(),
            claims: vec![[1; 32]],
            outputs: vec![output(account(&eve), USD, Fixed::whole(1), 0x72)],
        };
        let auth = Authorization {
            chain_id: CHAIN,
            vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(),
            valid_until_epoch: 1_000,
        };
        let cred = Credential::Ed25519 {
            key: eve.verifying_key().to_bytes(),
            signature: eve.sign(&signing_payload::<ObjectVm>(&auth, &intent)).to_bytes(),
        };
        let n = r.node.lock().unwrap();
        let refused = authorize_intent::<ObjectVm>(&[cred], &auth, intent, n.state());
        assert!(format!("{refused:?}").contains("MissingSignature"), "{refused:?}");
    }

    fn meta(ticker: &str) -> [u8; 32] {
        let mut m = [0u8; 32];
        m[..ticker.len()].copy_from_slice(ticker.as_bytes());
        m[8..12].copy_from_slice(b"Name");
        m
    }

    /// The chain's own names and the bridged bases are not for a launchpad
    /// coin to wear (LF-11).
    #[test]
    fn reserved_tickers() {
        for t in ["ZEC", "TAZ", "ZYN", "ZCAVE", "REGI", "SOL", "ETH", "BTC", "BOLD", "USDC", "USDT", "USDE", "DAI", "SOLZY", "ZY", "WETH", "STETH", "WBTC", "WZEC", "ZZEC"] {
            assert!(ticker_refusal(&meta(t), &[]).unwrap().contains("reserved"), "{t}");
        }
        for t in ["CAVE", "ZECA", "ZYNX", "MOON", "ZYA", "A1", "WAVE", "STAR"] {
            assert_eq!(ticker_refusal(&meta(t), &[]), None, "{t}");
        }
        assert!(ticker_refusal(&meta("MOON"), &["MOON".to_string()]).is_some(), "and the node's own list");
        // Not the form Nap writes, so not admitted at all: lower case, a byte
        // after the padding, a leading zero byte, punctuation.
        let mut after = meta("ZEC");
        after[5] = b'X';
        for m in [meta("zec"), after, meta("\0ZEC"), meta("ZE.C"), [0u8; 32]] {
            assert!(ticker_refusal(&m, &[]).unwrap().contains("1-8 capitals"), "{m:?}");
        }
    }

    #[test]
    fn a_curve_with_a_reserved_ticker_is_not_admitted() {
        let r = rig("reserved");
        let key = SigningKey::from_bytes(&[41u8; 32]);
        let curve = |t: &str| Op::CreateCurve {
            creator: account(&key),
            program: zyn_vm::program::curve_create(),
            nonce: [7; 32],
            quote: ZEC,
            meta: meta(t),
            inputs: vec![],
            change: vec![],
        };
        let v = r.signed(&key, curve("ZEC"));
        assert!(v["error"]["message"].as_str().unwrap_or_default().contains("ZEC is reserved"), "{v}");
        let launch = Op::CreateLaunch {
            creator: account(&key),
            program: zyn_vm::program::launch_create(),
            nonce: [8; 32],
            quote: ZEC,
            total_supply: Fixed::whole(1_000),
            sale_supply: Fixed::whole(500),
            pool_supply: Fixed::whole(500),
            soft_cap: Fixed::whole(1),
            hard_cap: Fixed::whole(2),
            pool_bps: 5_000,
            fee_bps: 100,
            closes_at_epoch: 10,
            meta: meta("ETH"),
        };
        let v = r.signed(&key, launch);
        assert!(v["error"]["message"].as_str().unwrap_or_default().contains("ETH is reserved"), "{v}");
        let v = r.signed(&key, curve("MOON"));
        assert!(!v.to_string().contains("reserved"), "{v}");
    }

    /// An item of Cave (100 bps a side) minted to `a`, and its commitment.
    fn cave_item(r: &Rig, a: [u8; 32]) -> ([u8; 32], [u8; 32]) {
        const CAVE: [u8; 32] = [0xCA; 32];
        r.operator(Op::RegisterCollection {
            program: zyn_vm::program::register_collection(),
            asset: CAVE,
            creator: [0x7E; 32],
            quote: ZEC,
            fee_bps: 100,
            cap: 10,
        });
        let mint = {
            let n = r.node.lock().unwrap();
            objectvm::primary::mint_item(n.state(), CAVE, 4, a, [0x44; 32], zyn_vm::note_enc::StaticSecret::from([5; 32])).unwrap()
        };
        r.operator(mint);
        let asset = market::item_asset(&CAVE, 4);
        (r.live(&a, asset)[0].0, asset)
    }

    fn authorized(r: &Rig, key: &SigningKey, intent: Op) -> zyn_vm::verify::Authorized<Op> {
        let auth = Authorization { chain_id: CHAIN, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: 1_000 };
        let cred = Credential::Ed25519 {
            key: key.verifying_key().to_bytes(),
            signature: key.sign(&signing_payload::<ObjectVm>(&auth, &intent)).to_bytes(),
        };
        let n = r.node.lock().unwrap();
        authorize_intent::<ObjectVm>(&[cred], &auth, intent, n.state()).expect("authorizes")
    }

    /// RPC-1 / VM-1: a listing at `i128::MAX` already in the state (chain
    /// 212 took such listings before the cap) neither breaks `zyn_offers`
    /// nor, when taken with no payment, the apply path; the node lock is
    /// never poisoned, and the door refuses a new one.
    #[test]
    fn a_listing_at_the_largest_price_poisons_nothing() {
        let r = rig("max-price");
        let alice = SigningKey::from_bytes(&[41u8; 32]);
        let mallory = SigningKey::from_bytes(&[42u8; 32]);
        let (a, m) = (account(&alice), account(&mallory));
        let view = zyn_vm::note_enc::viewing_public(&zyn_vm::note_enc::StaticSecret::from([1; 32]));
        let v = r.signed(&alice, Op::Register { account: a, program: zyn_vm::program::register_viewing_key(), viewing: view });
        assert!(v.get("error").is_none(), "{v}");
        let (item, asset) = cave_item(&r, a);
        let nf = zyn_vm::object::nullifier(&[1; 32], &item);
        let list = |price: i128| Op::List {
            seller: a,
            program: zyn_vm::program::place_offer(),
            item,
            item_nullifier: nf,
            price_asset: ZEC,
            price_amount: Fixed(price),
            expires_at_epoch: 1_000,
            nonce: [0x61; 32],
        };
        let v = r.signed(&alice, list(i128::MAX));
        assert!(v["error"]["message"].as_str().unwrap_or_default().contains("at most 10^15"), "the door refuses it: {v}");

        // Straight into the node, as history put one there.
        let auth = authorized(&r, &alice, list(i128::MAX));
        let step = r.node.lock().unwrap().submit(auth, 0);
        assert!(!step.receipts.iter().any(ObjectVm::rejected), "{:?}", step.receipts);

        let offers = r.call("{\"method\":\"zyn_offers\"}");
        assert!(offers["result"]["offers"][0]["pay_raw"].is_null(), "an unrepresentable total is null: {offers}");
        assert!(!r.node.is_poisoned());

        let v = r.signed(&mallory, Op::TakeOffer {
            buyer: m,
            program: zyn_vm::program::take_offer(),
            item,
            item_nullifier: nf,
            payment: vec![],
            outputs: vec![output(m, asset, market::ITEM_UNIT, 0x91)],
        });
        assert!(v["result"]["receipts"].as_str().unwrap_or_default().contains("fee overflow"), "{v}");
        assert!(!r.node.is_poisoned());
        assert_eq!(r.live(&a, asset).len(), 1, "the item stays Alice's");
    }

    /// RPC-2: the door takes no note whose ciphertext is longer than a
    /// sealed note, even on a chain whose VM has not taken that rule yet.
    #[test]
    fn the_door_refuses_a_ciphertext_longer_than_a_sealed_note() {
        let r = rig("long-ciphertext");
        let bob = SigningKey::from_bytes(&[43u8; 32]);
        let b = account(&bob);
        r.operator(Op::Mint { asset: ZEC, amount: Fixed::whole(1), owner: b, nonce: [7; 32] });
        let (c, _) = r.live(&b, ZEC)[0];
        let mut out = output(b, ZEC, Fixed::whole(1), 0x92);
        assert_eq!(out.enc.ciphertext.len(), objectvm::MAX_NOTE_CIPHERTEXT);
        out.enc.ciphertext = vec![1; 120_000];
        let v = r.signed(&bob, Op::Spend {
            spender: b,
            program: zyn_vm::program::private_transfer(),
            inputs: vec![(c, zyn_vm::object::nullifier(&[3; 32], &c))],
            outputs: vec![out],
        });
        assert!(v["error"]["message"].as_str().unwrap_or_default().contains("at most 144 bytes"), "{v}");
        assert_eq!(r.live(&b, ZEC).len(), 1, "nothing was applied");
    }
}

/// Offline payments at the node: the door's frame window for a witnessed
/// spend, and the two reads a wallet needs to pay and be paid offline.
#[cfg(test)]
mod witness_door {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use objectvm::witness;
    use zyn_vm::auth::{signing_payload, Authorization};
    use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
    use zyn_vm::object::{commitment, nullifier, Note};
    use zyn_vm::verify::{authorize_intent, Credential};
    use zyn_vm::Fixed;

    const CHAIN: u32 = 7;
    const ZEC: [u8; 32] = [0x0e; 32];

    fn account(key: &SigningKey) -> [u8; 32] {
        zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, key.verifying_key().as_bytes())
    }

    fn signed(node: &mut Node<ObjectVm>, key: &SigningKey, intent: Op) {
        let auth = Authorization { chain_id: CHAIN, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: 1_000 };
        let cred = Credential::Ed25519 { key: key.verifying_key().to_bytes(), signature: key.sign(&signing_payload::<ObjectVm>(&auth, &intent)).to_bytes() };
        let a = authorize_intent::<ObjectVm>(&[cred], &auth, intent, node.state()).expect("authorizes");
        let step = node.submit(a, 0);
        assert!(!step.receipts.iter().any(ObjectVm::rejected), "{:?}", step.receipts);
    }

    #[test]
    fn a_witnessed_spend_frame_may_run_to_a_lock_and_no_other_frame_may() {
        let vm = ObjectVm::genesis(CHAIN, Limits { max_io: 8 });
        let body = witness::Body { spender: [1; 32], witness: [2; 32], inputs: vec![], outputs: vec![] };
        let spend = Op::WitnessedSpend { program: witness::spend_program(), body, cert: vec![] };
        assert_eq!(door_refusal(&vm, &spend, 100_000), None);
        assert!(door_refusal(&vm, &spend, witness::MAX_LOCK_EPOCHS + 1).is_some());
        let unlock = Op::Unlock { owner: [1; 32], program: witness::lock_program(), notes: vec![] };
        assert!(door_refusal(&vm, &unlock, 100_000).is_some(), "every other frame keeps the 1,440-epoch window");
        assert!(!issues_on_its_word(&spend));
        // C-2/C-3: where witnesses are not active, every witness op is refused
        // at the door, the long window included, before it is recorded.
        for chain in [212u32, 26460, 99] {
            let off = ObjectVm::genesis(chain, Limits { max_io: 8 });
            for op in [&spend, &unlock] {
                assert_eq!(door_refusal(&off, op, 10), Some("witnessed notes are not active on this chain"));
                assert_eq!(door_refusal(&off, op, 100_000), Some("witnessed notes are not active on this chain"));
            }
        }
    }

    #[test]
    fn a_lock_proof_is_served_only_to_whoever_can_open_the_note() {
        let dir = std::env::temp_dir().join(format!("zyn-witness-rpc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let policy = EpochPolicy { intents_per_epoch: 1_000, epochs_per_anchor: u64::MAX, max_seconds_per_epoch: 3600, max_seconds_per_anchor: u64::MAX };
        let mut node = Node::new(CHAIN, Limits { max_io: 8 }, policy, Economics::flat(1));
        let (operator, alice) = (SigningKey::from_bytes(&[0x0F; 32]), SigningKey::from_bytes(&[0xA1; 32]));
        let mut wkeys: Vec<[u8; 32]> = [0x71u8, 0x72, 0x73].iter().map(|t| SigningKey::from_bytes(&[*t; 32]).verifying_key().to_bytes()).collect();
        wkeys.sort();
        let w = witness::set_id(&wkeys, 2);
        let mut notes = Vec::new();
        for (key, whole, t) in [(&operator, 20, 1u8), (&alice, 10, 3)] {
            let who = account(key);
            signed(&mut node, key, Op::Register { account: who, program: zyn_vm::program::register_viewing_key(), viewing: viewing_public(&StaticSecret::from([t; 32])) });
            let op = objectvm::ingress::credit(node.state(), ZEC, Fixed::whole(whole), who, [t; 32], [t + 1; 32], StaticSecret::from([0x33; 32])).unwrap();
            node.submit_operator(op, 0);
            let note = Note { asset: ZEC, amount: Fixed::whole(whole), owner: who, nonce: [t + 1; 32] };
            notes.push((commitment(&note).unwrap(), note));
        }
        let (bc, _) = notes[0];
        signed(&mut node, &operator, Op::WitnessBond {
            operator: account(&operator), program: witness::bond_program(), keys: wkeys, threshold: 2, asset: ZEC,
            amount: Fixed::whole(20), until_epoch: 20_000, inputs: vec![(bc, nullifier(&[9; 32], &bc))], change: vec![],
        });
        let (ac, note) = notes[1];
        signed(&mut node, &alice, Op::Lock { owner: account(&alice), program: witness::lock_program(), witness: w, expires_at_epoch: 1_000, notes: vec![(ac, nullifier(&[8; 32], &ac))] });
        let _ = seal;
        let node = Arc::new(Mutex::new(node));
        let journal = Arc::new(Mutex::new(Journal::open(&dir, CHAIN).unwrap()));
        let pub_log = Arc::new(Mutex::new(Published::default()));
        let sync = Arc::new(Mutex::new(SyncProgress::default()));
        let call = |body: String| -> serde_json::Value {
            serde_json::from_str(&handle(&body, &node, &journal, false, &pub_log, &dir.to_string_lossy(), CHAIN, None, &sync, None, "ip:127.0.0.1")).unwrap()
        };
        let ask = |nonce: [u8; 32]| call(format!(
            "{{\"method\":\"zyn_witnessProof\",\"asset\":\"{}\",\"amount\":\"{}\",\"owner\":\"{}\",\"nonce\":\"{}\"}}",
            hex(&note.asset), note.amount.0, hex(&note.owner), hex(&nonce)
        ));
        // Before the first snapshot seal there is no proof to give.
        assert!(ask(note.nonce).get("error").is_some());
        node.lock().unwrap().seal_now(0).expect("sealed");
        let roots = call("{\"method\":\"zyn_witnessRoots\"}".into());
        let root = roots["result"]["roots"][0]["root"].as_str().unwrap().to_string();
        assert_eq!(roots["result"]["active"], true);
        let proof = ask(note.nonce);
        assert_eq!(proof["result"]["root"].as_str(), Some(root.as_str()), "{proof}");
        assert_eq!(proof["result"]["lock"]["witness"].as_str(), Some(hex(&w).as_str()));
        // A stranger with the commitment but not the opening learns nothing.
        assert!(ask([0x77; 32]).get("error").is_some());
        let p = objectvm::witness::prove_lock(node.lock().unwrap().state(), &ac).unwrap();
        assert_eq!(p.verify(), Ok(()));
    }
}

#[cfg(test)]
mod pay_rpc_tests {
    use super::*;
    use objectvm::pay::{Every, PaymentRecord, Schedule, ScheduleState};

    #[test]
    fn schedule_json_omits_the_payer_and_shows_the_next_due() {
        let s = Schedule {
            payer: [0xA1; 32], payee: [0x5E; 32], asset: [0xB1; 32], amount: zyn_vm::Fixed(10), every: Every::Months(1),
            first_due: 1_793_491_200, index: 1, remaining: Some(11), pot: zyn_vm::Fixed(20), reference: [1; 32], state: ScheduleState::Active, ext: None,
        };
        let v = pay_schedule_json(&[9; 32], &s, None);
        assert!(v.get("payer").is_none());
        assert_eq!(v["state"], "active");
        assert_eq!(v["every"]["unit"], "months");
        assert_eq!(v["nextDue"], objectvm::pay::due_at(s.first_due, s.every, 1).unwrap());
    }

    #[test]
    fn schedule_json_for_a_lock_hides_payee_and_destinations_and_names_its_payer() {
        use objectvm::pay::{ScheduleExt, Stop};
        let s = Schedule {
            payer: [0xA1; 32], payee: [0x5E; 32], asset: [0xB1; 32], amount: zyn_vm::Fixed(10), every: Every::Days(30),
            first_due: 1_793_491_200, index: 3, remaining: Some(9), pot: zyn_vm::Fixed(0), reference: [1; 32], state: ScheduleState::Active,
            ext: Some(ScheduleExt { payout: [0x91; 32], refund: [0x92; 32], stop: Stop::Nobody, public: true }),
        };
        let v = pay_schedule_json(&[9; 32], &s, Some(12));
        let text = v.to_string();
        for key in ["payee", "payout", "refund"] {
            assert!(v.get(key).is_none(), "{key} in {text}");
        }
        for hidden in [[0x5E; 32], [0x91; 32], [0x92; 32]] {
            assert!(!text.contains(&hex(&hidden)), "{text}");
        }
        // A public lock or grant names its payer and its planned releases
        // (round 2, F3); unknown planned is null.
        assert_eq!(v["payer"], hex(&[0xA1; 32]));
        assert_eq!(v["planned"], 12);
        assert!(pay_schedule_json(&[9; 32], &s, None)["planned"].is_null());
        assert!(pay_schedule_json(&[9; 32], &s, None).get("planned").is_some());
        // A private one names neither.
        let private = Schedule { ext: Some(ScheduleExt { public: false, ..s.ext.unwrap() }), ..s };
        let hidden = pay_schedule_json(&[9; 32], &private, Some(12));
        assert!(hidden.get("payer").is_none() && hidden.get("planned").is_none(), "{hidden}");
        assert!(!hidden.to_string().contains(&hex(&[0xA1; 32])));
        assert_eq!(v["public"], true);
        assert_eq!(v["stop"], "nobody");
        assert_eq!(v["released"], "30");
        assert_eq!(v["exit"], true);
        // A plain schedule still names its payee, and has no stop.
        let plain = Schedule { ext: None, ..s };
        let v = pay_schedule_json(&[9; 32], &plain, None);
        assert!(v.get("payer").is_none() && v.get("planned").is_none());
        assert_eq!(v["payee"], hex(&[0x5E; 32]));
        assert_eq!(v["exit"], false);
        assert_eq!(v["public"], false);
        assert!(v["stop"].is_null());
    }

    #[test]
    fn the_pay_clock_runs_only_when_switched_on() {
        assert!(pay_switched_on(Some("on")));
        assert!(pay_switched_on(Some(" on\n")));
        for v in [None, Some(""), Some("off"), Some("1"), Some("ON?")] {
            assert!(!pay_switched_on(v), "{v:?}");
        }
    }

    #[test]
    fn the_pay_clock_starts_at_now_then_steps_an_hour_at_most() {
        let now = 1_793_491_200;
        // Time 0 with no pay state: the first post is what starts it.
        assert_eq!(pay_clock_next(0, now), Some(now));
        assert_eq!(pay_clock_next(now - 10, now), Some(now));
        assert_eq!(pay_clock_next(now - 86_400, now), Some(now - 86_400 + 3600));
        assert_eq!(pay_clock_next(now, now), None);
        assert_eq!(pay_clock_next(now + 5, now), None);
    }

    #[test]
    fn payment_json_omits_the_payer() {
        let r = PaymentRecord { payer: [0xA1; 32], payee: [0x5E; 32], asset: [0xB1; 32], amount: zyn_vm::Fixed(10), fee: zyn_vm::Fixed(0), refunded: zyn_vm::Fixed(0), refunds: 3, at: 5, reference: [0xEE; 32] };
        let v = pay_payment_json(&[8; 32], &r);
        assert_eq!(v["refunds"], 3);
        assert!(v.get("payer").is_none());
        assert_eq!(v["at"], 5);
        assert_eq!(v["reference"], hex(&[0xEE; 32]));
    }
}

/// The journal and the saved state after a failed write (testnet 212, 17 and
/// 21 Nov 2026).
#[cfg(test)]
mod journal_tail {
    use super::*;
    use zyn_vm::verify::{encode_authorized, Authorized};
    use zyn_vm::Fixed;

    const CHAIN: u32 = 212;

    fn mint(n: u8) -> Op {
        Op::Mint { asset: [0x0e; 32], amount: Fixed::whole(1), owner: [n; 32], nonce: [n; 32] }
    }

    /// A fresh data directory with `ops` journalled in epoch 0, and the
    /// state saved after the first `saved` of them.
    fn chain(name: &str, ops: &[Op], saved: usize) -> (String, ObjectVm) {
        let dir = std::env::temp_dir().join(format!("zyn-tail-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.to_string_lossy().into_owned();
        let mut j = Journal::open(&dir, CHAIN).unwrap();
        let mut vm = ObjectVm::genesis(CHAIN, objectvm::Limits { max_io: 16 });
        let mut full = vm.clone();
        for (i, op) in ops.iter().enumerate() {
            let seq = i as u64 + 1;
            j.record(0, seq, &encode_authorized::<ObjectVm>(&Authorized::operator(op.clone()))).unwrap();
            full.apply(seq, op);
            if i < saved {
                vm.apply(seq, op);
            }
        }
        j.sync().unwrap();
        save(&dir, CHAIN, &vm);
        (dir, full)
    }

    #[test]
    fn a_record_the_state_never_saved_is_applied_before_anything_new() {
        let (dir, full) = chain("ahead", &[mint(1), mint(2)], 1);
        let (vm, n) = replay_journal_tail(load(&dir, CHAIN).unwrap(), &dir, CHAIN).unwrap();
        assert_eq!(n, 1);
        assert_eq!(vm.seq, 2);
        assert_eq!(vm, full, "the same state a replica reaches from the journal");
        // Nothing to do when the two agree.
        let (dir, _) = chain("level", &[mint(1), mint(2)], 2);
        assert_eq!(replay_journal_tail(load(&dir, CHAIN).unwrap(), &dir, CHAIN).unwrap().1, 0);
    }

    #[test]
    fn a_state_ahead_of_its_journal_refuses_to_start() {
        let (dir, _) = chain("behind", &[mint(1), mint(2)], 2);
        // The journal loses its last record: the state now holds seq 2 alone.
        let path = zyn::journal::epoch_path(&dir, CHAIN, 0);
        let raw = std::fs::read(&path).unwrap();
        let file = zyn::journal::read_epoch(&raw).unwrap();
        std::fs::remove_file(&path).unwrap();
        let mut j = Journal::open(&dir, CHAIN).unwrap();
        j.record(0, 1, &file.records[0].1).unwrap();
        j.sync().unwrap();
        let why = replay_journal_tail(load(&dir, CHAIN).unwrap(), &dir, CHAIN).unwrap_err();
        assert!(why.contains("the state holds intents the journal lacks"), "{why}");
    }

    #[test]
    fn a_seal_the_state_never_took_or_a_later_epoch_refuses_to_start() {
        let (dir, _) = chain("seal", &[mint(1), ObjectVm::seal_intent()], 1);
        let why = replay_journal_tail(load(&dir, CHAIN).unwrap(), &dir, CHAIN).unwrap_err();
        assert!(why.contains("is a seal"), "{why}");
        let (dir, _) = chain("later", &[mint(1)], 1);
        let mut j = Journal::open(&dir, CHAIN).unwrap();
        j.record(1, 2, &encode_authorized::<ObjectVm>(&Authorized::operator(mint(2)))).unwrap();
        j.sync().unwrap();
        let why = replay_journal_tail(load(&dir, CHAIN).unwrap(), &dir, CHAIN).unwrap_err();
        assert!(why.contains("epoch-1.intents"), "{why}");
    }
}
