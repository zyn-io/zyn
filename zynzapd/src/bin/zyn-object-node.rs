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
    let path = state_path(dir, chain);
    let tmp = path.with_extension("tmp");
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
    let tmp = path.with_extension("tmp");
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

/// Deposits the vault holds for accounts that have not registered yet.
static PENDING_ZAT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Exit destinations holders revealed over RPC, waiting for the settler to
/// pick them up, and the file they are also written to.
static NEW_REVEALS: Mutex<Vec<zynzapd::object_exit::Reveal>> = Mutex::new(Vec::new());
static REVEALS_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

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
/// door's registration budget and are always remembered.
const MAX_HANDED_OUT: usize = 200_000;

/// Remember that `account` was given an address, once. False when the
/// register is full and the account has not registered.
fn remember_issued(account: &zyn_vm::spec::AccountId, registered: bool) -> bool {
    let Some((register, path)) = ISSUED.get() else {
        return true;
    };
    remember_in(register, path, account, registered, MAX_HANDED_OUT)
}

fn remember_in(register: &AddressRegister, path: &std::path::Path, account: &zyn_vm::spec::AccountId, registered: bool, cap: usize) -> bool {
    let index = *zyn_custody::shielded::deposit_index(account).as_bytes();
    let Ok(mut map) = register.lock() else {
        return false;
    };
    if map.get(&index) == Some(account) {
        return true;
    }
    if !registered && map.len() >= cap {
        return false;
    }
    map.insert(index, *account);
    use std::io::Write as _;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{}", hex(account));
    }
    true
}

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
            if !remember_issued(&account, registered) {
                return err("this vault has handed out as many addresses to unregistered accounts as it keeps; register a viewing key first, then ask again");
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
            let Some(dest) = zynzapd::settle::parse_destination(address.trim(), consensus_network(keys.1)) else {
                return err("not a transparent or unified address for this network");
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
                n.state().exits.iter().any(|e| e.paid_by.is_none() && e.destination == commitment)
            };
            if !waiting {
                return err("no unpaid exit names that address and salt");
            }
            let reveal = zynzapd::object_exit::Reveal { address: dest, salt };
            if let Ok(mut v) = NEW_REVEALS.lock() {
                if !v.contains(&reveal) {
                    v.push(reveal);
                }
            }
            if let Some(path) = REVEALS_PATH.get() {
                use std::io::Write as _;
                let known = std::fs::read_to_string(path).unwrap_or_default();
                let line = format!("{} {}", address.trim(), hex(&salt));
                if !known.lines().any(|l| l.trim() == line) {
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                        let _ = writeln!(f, "{line}");
                    }
                }
            }
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"filed\":true}}".to_string()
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
         zyn_status, zyn_published, zyn_submitSigned, zyn_anchors, zyn_offers, zyn_market, zyn_tickets, zyn_saleDraw, zyn_bridged, zyn_waiting, zyn_bridgeReveal, zyn_lendMarkets, zyn_lendPositions, zyn_claims, zyn_depositAddress, zyn_resolveAddress, zyn_viewingKey, zyn_items, zyn_dao, zyn_memberPass, zyn_exitCommitment, zyn_exitReveal, zyn_program, zyn_code, zyn_programTerms, zyn_view and zyn_programEvents"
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

    // Retries go down the same road as live credits, deliberately: a retry
    // with its own path would be a path nothing tests.
    let decided = {
        let Ok(n) = node.lock() else {
            bridge.watcher = before;
            return Err("node lock poisoned".to_string());
        };
        let vm = n.state();
        refresh_deposit_addresses(&bridge.addresses, vm);
        actions.extend(bridge.pending.replayable(vm));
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
        zynzapd::object_bridge::decide(vm, &bridge.seed, bridge.zec, &actions, vault)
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
                credited += 1;
                eprintln!("zyn-object-node: credited deposit {}", hex(&txid));
            }
            zynzapd::object_bridge::Decided::Owed {
                account,
                amount,
                txid,
            } => {
                bridge.pending.owe(account, amount, txid, from);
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
            if let Err(err) = j.record(epoch_for_record, step.seq, &encoded) {
                halt(format!("could not journal seq {}: {err}", step.seq));
            }
            if step.sealed.is_some() {
                let seal = zyn_vm::verify::encode_authorized::<ObjectVm>(
                    &zyn_vm::verify::Authorized::operator(ObjectVm::seal_intent()),
                );
                if let Err(err) = j.record(epoch_for_record, step.seq.saturating_add(1), &seal) {
                    halt(format!("could not journal the seal of epoch {epoch_for_record}: {err}"));
                }
            }
            // Always. The writer buffers, so an intent recorded and not
            // flushed is one a verifier fetching this epoch will not find
            // — and the node had exactly that bug, leaving a file holding
            // nothing but its header.
            if let Err(err) = j.sync() {
                halt(format!("could not flush the journal at seq {}: {err}", step.seq));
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

    let vm = match load(&dir, chain) {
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
                            eprintln!("zyn-object-node: note tree catch-up stopped: {e:?}");
                            scan_err = Some(format!("note tree catch-up stopped: {e:?}"));
                            if let Ok(mut g) = sync_writer.lock() {
                                g.error = format!("catch-up stopped: {e:?}");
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
            let polled = settler.poll_once(&node, now_secs());
            if let Some(ex) = exits.as_mut() {
                if let Some((txid, covers)) = settler.take_carried() {
                    ex.carried(txid, covers);
                }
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
            assert!(remember_in(&register, &path, &[i; 32], false, 3));
        }
        assert!(!remember_in(&register, &path, &[9; 32], false, 3), "a fourth stranger is not kept");
        assert!(remember_in(&register, &path, &[0; 32], false, 3), "one already kept is still known");
        assert!(remember_in(&register, &path, &[10; 32], true, 3), "a registered account always is");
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
