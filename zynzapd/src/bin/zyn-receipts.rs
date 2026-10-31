//! `zyn-receipts` — the Zyn app's service: deposit receipts, and the keyring
//! that lets several wallets open one Zyn account.
//!
//! **Receipts**: a record, as an NFT on the chain a deposit came from, that
//! it was made. One per deposit, minted only after the deposit is final on
//! that chain. See `zynzapd::receipt`.
//!
//! **Keyring**: a Zyn account's key, sealed under a key only a linked wallet
//! can make (from its signature), stored under an id only that wallet can
//! make (from the same signature). Nobody can look a wallet up, and the
//! service holds ciphertext only. The first write names the account's
//! public key and is signed by the account; replacing or removing an entry
//! takes that same account's signature.
//!
//! Anyone can make an account, so anyone can write entries. The keyring is
//! held in memory and read from there; a change writes the file once,
//! atomically. Changes share a budget per minute and the keyring a ceiling
//! on entries, both with a plain error when reached. The budget is the
//! service's, not a client's: the node forwards only the request body, so
//! there is no client address to count by (audit, 9 Oct 2026).
//!
//! ```text
//!   zyn-receipts serve      answer zyn_receiptInfo / zyn_receiptMint (the node forwards them)
//!   zyn-receipts status     the keys, the contract, what has been minted
//! ```
//!
//! **Transparent**: the deposit transaction must pay the bridge's vault; the
//! receipt goes to the address that sent it and shows the amount.
//! **Private**: the transaction must put a note into one of the pools; the
//! depositor's wallet must have signed `receipt::private_request_text` for
//! this deposit, this receiving address and this hash; the receipt goes to
//! that address and shows only the hash.
//!
//! ```text
//!   ZYN_RECEIPTS_LISTEN          where to answer                     (127.0.0.1:8494)
//!   ZYN_RECEIPTS_STATE           what has been minted     (/var/lib/zyn/receipts)
//!   ZYN_RECEIPTS_URI             base for the Solana metadata files
//!                                (https://lend.zyn-network.com/receipt)
//!   ZYN_RECEIPTS_SOL_RPC         Solana JSON-RPC            (https://api.devnet.solana.com)
//!   ZYN_RECEIPTS_SOL_KEY         keypair file: the receipts' authority and payer
//!   ZYN_RECEIPTS_SOL_VAULT       the SOL bridge's vault
//!   ZYN_RECEIPTS_SOL_POOLS       the private channel's pool program
//!   ZYN_RECEIPTS_SOL_NAME        the chain as a receipt names it          (Solana devnet)
//!   ZYN_RECEIPTS_EVM_RPC         Ethereum JSON-RPC
//!   ZYN_RECEIPTS_EVM_CHAIN_ID    the chain                                     (11155111)
//!   ZYN_RECEIPTS_EVM_CONTRACT    ZynReceipt
//!   ZYN_RECEIPTS_EVM_KEY         file with the minter's hex key
//!   ZYN_RECEIPTS_EVM_VAULT       the ETH bridge's vault
//!   ZYN_RECEIPTS_EVM_POOLS       the private channel's pools, comma-separated
//!   ZYN_RECEIPTS_EVM_NAME        the chain as a receipt names it                (Sepolia)
//!   ZYN_RECEIPTS_KEYRING_PER_MIN new keyring entries a minute, all callers, only
//!                                where ZYN_RECEIPTS_NODE is unset                    (30)
//!   ZYN_RECEIPTS_KEYRING_MAX     keyring records held at most                   (100000)
//!   ZYN_RECEIPTS_NODE            the object node that forwards to this service; a
//!                                new keyring entry needs an account registered on it
//!                                (unset: not checked, and the service says so)
//! ```
//!
//! Audit AUX-3: one client used to be able to spend a budget every caller
//! shared, and fill the keyring for good. Now every change is charged to its
//! own account only (6 a minute); each is one fsynced line in a write-ahead
//! log before its reply, and the snapshot is rewritten at most every 30 s
//! however many changes arrive (`Keyring::compact_if_due`); an account links
//! at most `MAX_ENTRIES_PER_ACCOUNT` wallets; a new entry's account must be
//! registered on the ledger, so every made-up key costs a ledger record
//! first; and every change carries its account's next number (`seq`) under
//! its signature, so an old request cannot be replayed to undo a newer one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use k256::ecdsa::SigningKey;
use serde_json::{json, Value};
use zynzapd::eth_bridge::{self as eth, Address20, Tx};
use zynzapd::evm_pool::{self, Event};
use zynzapd::receipt::{self, amount_text, private_request_text};
use zynzapd::sol_bridge::{decode_deposit, pool_events};
use zynzapd::sol_pool::{self, Signer};

fn env(k: &str, d: &str) -> String {
    std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| d.to_string())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim().trim_start_matches("0x");
    (s.len() % 2 == 0).then(|| (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect()).flatten()
}

fn qty(v: &Value) -> Option<u128> {
    u128::from_str_radix(v.as_str()?.trim_start_matches("0x"), 16).ok()
}

struct Sol {
    rpc: String,
    signer: Signer,
    vault: String,
    pools: String,
    name: String,
}

struct Evm {
    rpc: String,
    chain_id: u64,
    contract: Address20,
    key: SigningKey,
    vault: Address20,
    pools: Vec<Address20>,
    name: String,
}

/// Whether an account is registered on the ledger (by its ledger account id).
type Registered = Box<dyn Fn(&[u8; 32]) -> Result<bool, String> + Send + Sync>;

/// Wallets one account may link.
const MAX_ENTRIES_PER_ACCOUNT: usize = 8;
/// Changes an account may make to its own entries in a minute.
const ACCOUNT_CHANGES_PER_MIN: u32 = 6;
/// How often the keyring's snapshot is rewritten (and its log truncated)
/// when it has changed; sooner once the log has `COMPACT_AFTER_LINES`.
const KEYRING_COMPACT_EVERY: Duration = Duration::from_secs(30);
const COMPACT_AFTER_LINES: u64 = 10_000;

struct Service {
    agent: ureq::Agent,
    state: std::path::PathBuf,
    uri: String,
    sol: Option<Sol>,
    evm: Option<Evm>,
    /// One mint at a time: the record of what is minted, and the EVM nonce.
    lock: Mutex<()>,
    keyring: Keyring,
    /// Asked before a new keyring entry; `None` asks nobody.
    registered: Option<Registered>,
}

/// The keyring: served from memory, kept on disk as a snapshot
/// (`keyring.json`) plus a write-ahead log (`keyring.log`).
///
/// Every accepted change is one line appended to the log and fsynced before
/// the reply, so an acknowledged link or unlink survives a crash. Every
/// `compact_every` (and on shutdown, after requests stop being accepted)
/// the snapshot is rewritten, fsynced, and the log truncated; startup reads
/// the snapshot and replays the log. However many requests arrive, the disk
/// sees one small append each and a bounded number of rewrites, so no budget
/// shared between accounts is needed to protect it (audit AUX-3 and its
/// review).
///
/// Every account has one counter, the number of its last change. A change
/// names the next number and its signature covers it, so an old signed put
/// or delete cannot be replayed to undo a newer one; and since the counter
/// lives with the account, not with the link, a removed link is really
/// removed.
struct Keyring {
    path: std::path::PathBuf,
    state: Mutex<Ring>,
    /// Each account's changes in its current minute.
    accounts_window: Mutex<std::collections::HashMap<String, (Instant, u32)>>,
    /// New entries taken this minute, all callers: only where no ledger is
    /// asked (`Create::Budget`), as a fallback for a service without one.
    window: Mutex<(Instant, u32)>,
    per_minute: u32,
    /// Changes one account may make in a minute.
    account_per_minute: u32,
    /// Live links held at most.
    max_entries: usize,
    /// Accounts with a counter, held at most. Each needed a registered
    /// ledger account and a first link to get here.
    max_accounts: usize,
    last_compact: Mutex<Instant>,
    compact_every: Duration,
    /// fsync each log line before the reply. Off only in a test that makes
    /// twenty thousand changes to count records, not to test the disk.
    durable: bool,
    /// Snapshots written, for the record and the tests.
    compactions: std::sync::atomic::AtomicU64,
}

/// What the keyring holds, and the log it appends to.
struct Ring {
    /// id → {account, blob}: live links only.
    entries: serde_json::Map<String, Value>,
    /// account → the number of its last change.
    counters: std::collections::BTreeMap<String, u64>,
    log: std::fs::File,
    /// Lines in the log since the last snapshot.
    logged: u64,
    /// No more changes: the service is stopping.
    closed: bool,
}

/// Whether a change may create an entry that has no record yet.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Create {
    /// The ledger was asked and knows the account.
    Ledger,
    /// No ledger is asked: the shared new-entry budget applies.
    Budget,
    /// The caller saw an entry here and asked nobody: creating one now
    /// would skip that check.
    No,
}

fn log_path(path: &std::path::Path) -> std::path::PathBuf {
    path.with_extension("log")
}

/// Apply one log line to `entries` and `counters`. Lines are written only
/// after a change is checked, so replay applies them as they are.
fn replay_line(entries: &mut serde_json::Map<String, Value>, counters: &mut std::collections::BTreeMap<String, u64>, line: &Value) {
    let (Some(id), Some(account), Some(seq)) = (line["id"].as_str(), line["account"].as_str(), line["seq"].as_u64()) else { return };
    match line["blob"].as_str() {
        Some(b) => entries.insert(id.to_string(), json!({ "account": account, "blob": b })),
        None => entries.remove(id),
    };
    counters.insert(account.to_string(), seq);
}

impl Keyring {
    /// The keyring at `path` (and its log beside it); none there is an empty
    /// one. A snapshot that does not read as a keyring is refused: taken as
    /// empty, the next compaction would have written every entry away. The
    /// snapshot from before counters (a flat `id → entry` map) is read as
    /// entries with no counters; a torn last log line (a crash mid-append,
    /// never acknowledged) is dropped.
    fn open(path: std::path::PathBuf, per_minute: u32, max_entries: usize) -> Result<Keyring, String> {
        let (mut entries, mut counters) = match std::fs::read(&path) {
            Ok(b) => {
                let v: serde_json::Map<String, Value> = serde_json::from_slice(&b).map_err(|e| format!("{}: not a keyring ({e}); move it aside to start empty", path.display()))?;
                match (v.get("entries").and_then(Value::as_object), v.get("counters").and_then(Value::as_object)) {
                    (Some(e), Some(c)) => (e.clone(), c.iter().filter_map(|(k, n)| Some((k.clone(), n.as_u64()?))).collect()),
                    _ => (v, Default::default()),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let lp = log_path(&path);
        let mut logged = 0;
        if let Ok(text) = std::fs::read_to_string(&lp) {
            for l in text.lines() {
                if let Ok(v) = serde_json::from_str::<Value>(l) {
                    replay_line(&mut entries, &mut counters, &v);
                    logged += 1;
                }
            }
        }
        let log = std::fs::OpenOptions::new().create(true).append(true).open(&lp).map_err(|e| format!("{}: {e}", lp.display()))?;
        Ok(Keyring {
            path,
            state: Mutex::new(Ring { entries, counters, log, logged, closed: false }),
            accounts_window: Mutex::new(Default::default()),
            window: Mutex::new((Instant::now(), 0)),
            per_minute,
            account_per_minute: ACCOUNT_CHANGES_PER_MIN,
            max_entries,
            max_accounts: max_entries.saturating_mul(2),
            last_compact: Mutex::new(Instant::now()),
            compact_every: KEYRING_COMPACT_EVERY,
            durable: true,
            compactions: Default::default(),
        })
    }

    fn ring(&self) -> std::sync::MutexGuard<'_, Ring> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What a wallet reads: the blob at `id`, if linked; and with `account`,
    /// the number that account's next change must carry.
    fn get(&self, id: &str, account: Option<&str>) -> Value {
        let ring = self.ring();
        let mut out = match ring.entries.get(id) {
            Some(e) => json!({ "blob": e["blob"] }),
            None => Value::Null,
        };
        if let Some(a) = account {
            let next = ring.counters.get(a).copied().unwrap_or(0) + 1;
            if out.is_null() {
                out = json!({});
            }
            out["next"] = json!(next);
        }
        out
    }

    fn exists(&self, id: &str) -> bool {
        self.ring().entries.contains_key(id)
    }

    /// Store (`Some(blob)`) or remove (`None`) the entry at `id` for
    /// `account`, whose signature over `seq` the caller has checked. `seq`
    /// is `None` for an unnumbered (v1) put, taken only as an account's very
    /// first change to a link that does not exist. Whether the entry is new
    /// is decided here, under the lock; `create` is what the caller
    /// established before it. Returns once the change is on disk.
    fn change(&self, id: &str, account: &str, blob: Option<&str>, seq: Option<u64>, create: Create) -> Result<(), String> {
        let mut ring = self.ring();
        if ring.closed {
            return Err("the keyring is stopping; try again in a moment".into());
        }
        let before = ring.entries.get(id).cloned();
        if let Some(e) = &before {
            if e["account"].as_str() != Some(account) {
                return Err("that wallet is linked to another account; unlink it there first".into());
            }
        }
        let known = ring.counters.get(account).copied();
        let stored = known.unwrap_or(0);
        let next = match seq {
            Some(n) if n == stored + 1 => n,
            Some(n) if n <= stored => return Err(format!("that request is out of date (this account is at {stored}); read it and sign again")),
            Some(_) => return Err(format!("that request skips ahead (this account is at {stored}); read it and sign again")),
            // Unnumbered: only an account's first change, a new link, which
            // nothing older can undo.
            None if blob.is_some() && before.is_none() && known.is_none() => 1,
            None => return Err("this change needs a numbered request (seq); update the app and try again".into()),
        };
        // Nothing to remove: not an error, and nothing changes.
        if blob.is_none() && before.is_none() {
            return Ok(());
        }
        let new_link = blob.is_some() && before.is_none();
        if new_link {
            if create == Create::No {
                return Err("that link changed while this was being checked; try again".into());
            }
            if ring.entries.len() >= self.max_entries {
                return Err(format!("the keyring is full ({} entries); nothing was stored", self.max_entries));
            }
            if known.is_none() && ring.counters.len() >= self.max_accounts {
                return Err(format!("the keyring holds {} accounts already; nothing was stored", self.max_accounts));
            }
            if ring.entries.values().filter(|e| e["account"].as_str() == Some(account)).count() >= MAX_ENTRIES_PER_ACCOUNT {
                return Err(format!("this account already links {MAX_ENTRIES_PER_ACCOUNT} wallets; unlink one first"));
            }
        }
        self.spend_for(account, new_link && create == Create::Budget)?;
        // On disk before it is in memory, and before the reply.
        let line = match blob {
            Some(b) => json!({ "id": id, "account": account, "blob": b, "seq": next }),
            None => json!({ "id": id, "account": account, "seq": next }),
        };
        {
            use std::io::Write as _;
            let mut text = line.to_string();
            text.push('\n');
            let durable = self.durable;
            ring.log
                .write_all(text.as_bytes())
                .and_then(|_| if durable { ring.log.sync_data() } else { Ok(()) })
                .map_err(|e| format!("the keyring could not be written ({e}); nothing was changed"))?;
        }
        ring.logged += 1;
        let Ring { entries, counters, .. } = &mut *ring;
        replay_line(entries, counters, &line);
        Ok(())
    }

    /// One change out of `account`'s own budget this minute, and — for a new
    /// entry no ledger vouched for — out of the shared new-entry budget too;
    /// both or neither. Removing a link never touches a shared budget.
    fn spend_for(&self, account: &str, shared: bool) -> Result<(), String> {
        let mut all = self.accounts_window.lock().unwrap_or_else(|p| p.into_inner());
        // Forget minutes that are over, so the map holds only the active.
        all.retain(|_, w| w.0.elapsed() < Duration::from_secs(60));
        let w = all.entry(account.to_string()).or_insert((Instant::now(), 0));
        if w.1 >= self.account_per_minute {
            return Err("this account has changed its links enough for this minute; try again in a minute".into());
        }
        if shared {
            let mut g = self.window.lock().unwrap_or_else(|p| p.into_inner());
            if g.0.elapsed() >= Duration::from_secs(60) {
                *g = (Instant::now(), 0);
            }
            if g.1 >= self.per_minute {
                return Err("the keyring is taking no more changes this minute; try again in a minute".into());
            }
            g.1 += 1;
        }
        w.1 += 1;
        Ok(())
    }

    /// Compact if the log has lines and `compact_every` has passed, or the
    /// log has grown past `COMPACT_AFTER_LINES`. True when it compacted.
    fn compact_if_due(&self) -> Result<bool, String> {
        let logged = self.ring().logged;
        if logged == 0 {
            return Ok(false);
        }
        let mut last = self.last_compact.lock().unwrap_or_else(|p| p.into_inner());
        if last.elapsed() < self.compact_every && logged < COMPACT_AFTER_LINES {
            return Ok(false);
        }
        *last = Instant::now();
        drop(last);
        self.compact().map(|_| true)
    }

    /// Write the snapshot, fsync it, rename it over the old one, then
    /// truncate the log — under the lock, so no change lands in between.
    /// A failure leaves the log as it was, and so every change still on disk.
    fn compact(&self) -> Result<(), String> {
        let mut ring = self.ring();
        if ring.logged == 0 {
            return Ok(());
        }
        let snapshot = json!({ "entries": ring.entries, "counters": ring.counters });
        self.save(&snapshot)?;
        ring.log.set_len(0).and_then(|_| ring.log.sync_all()).map_err(|e| format!("{}: {e}", log_path(&self.path).display()))?;
        ring.logged = 0;
        self.compactions.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Take no more changes, then compact: what shutdown does.
    fn close(&self) -> Result<(), String> {
        self.ring().closed = true;
        self.compact()
    }

    /// The snapshot to a file beside it, flushed to disk, then renamed over
    /// it: a crash leaves the old file or the new, never half of one.
    fn save(&self, snapshot: &Value) -> Result<(), String> {
        use std::io::Write as _;
        let tmp = self.path.with_extension("tmp");
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            serde_json::to_writer(&mut f, snapshot)?;
            f.flush()?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)?;
            // The rename itself, on disk: before the log is truncated.
            if let Some(dir) = self.path.parent() {
                std::fs::File::open(dir)?.sync_all()?;
            }
            Ok(())
        };
        write().map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

fn rpc(agent: &ureq::Agent, url: &str, method: &str, params: Value) -> Result<Value, String> {
    let r = agent.post(url).send_json(json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })).map_err(|e| format!("{method}: {e}"))?;
    let v: Value = r.into_json().map_err(|_| "the chain answered something that is not JSON".to_string())?;
    if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
        return Err(format!("{method}: {}", e["message"].as_str().map_or_else(|| e.to_string(), String::from)));
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

fn service() -> Result<Service, String> {
    let sol = match env("ZYN_RECEIPTS_SOL_KEY", "") {
        k if k.is_empty() => None,
        k => Some(Sol {
            rpc: env("ZYN_RECEIPTS_SOL_RPC", "https://api.devnet.solana.com"),
            signer: Signer::load(&k)?,
            vault: env("ZYN_RECEIPTS_SOL_VAULT", ""),
            pools: env("ZYN_RECEIPTS_SOL_POOLS", ""),
            name: env("ZYN_RECEIPTS_SOL_NAME", "Solana devnet"),
        }),
    };
    let evm = match env("ZYN_RECEIPTS_EVM_KEY", "") {
        k if k.is_empty() => None,
        k => {
            let raw = std::fs::read_to_string(&k).map_err(|e| format!("{k}: {e}"))?;
            let key = unhex(&raw).filter(|b| b.len() == 32).and_then(|b| SigningKey::from_slice(&b).ok()).ok_or("ZYN_RECEIPTS_EVM_KEY is not a 32-byte hex key")?;
            let addr = |s: &str| unhex(s).and_then(|b| <Address20>::try_from(b).ok());
            Some(Evm {
                rpc: env("ZYN_RECEIPTS_EVM_RPC", "https://ethereum-sepolia-rpc.publicnode.com"),
                chain_id: env("ZYN_RECEIPTS_EVM_CHAIN_ID", "11155111").parse().map_err(|_| "ZYN_RECEIPTS_EVM_CHAIN_ID")?,
                contract: addr(&env("ZYN_RECEIPTS_EVM_CONTRACT", "")).ok_or("set ZYN_RECEIPTS_EVM_CONTRACT")?,
                key,
                vault: addr(&env("ZYN_RECEIPTS_EVM_VAULT", "")).ok_or("set ZYN_RECEIPTS_EVM_VAULT")?,
                pools: env("ZYN_RECEIPTS_EVM_POOLS", "").split(',').filter(|s| !s.is_empty()).map(|s| addr(s).ok_or_else(|| format!("{s} is not a 0x address"))).collect::<Result<_, _>>()?,
                name: env("ZYN_RECEIPTS_EVM_NAME", "Sepolia"),
            })
        }
    };
    if sol.is_none() && evm.is_none() {
        return Err("set ZYN_RECEIPTS_SOL_KEY and/or ZYN_RECEIPTS_EVM_KEY".into());
    }
    let state = std::path::PathBuf::from(env("ZYN_RECEIPTS_STATE", "/var/lib/zyn/receipts"));
    std::fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    let keyring = Keyring::open(
        state.join("keyring.json"),
        env("ZYN_RECEIPTS_KEYRING_PER_MIN", "30").parse().map_err(|_| "ZYN_RECEIPTS_KEYRING_PER_MIN: a number")?,
        env("ZYN_RECEIPTS_KEYRING_MAX", "100000").parse().map_err(|_| "ZYN_RECEIPTS_KEYRING_MAX: a number")?,
    )?;
    Ok(Service {
        agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).build(),
        state,
        uri: env("ZYN_RECEIPTS_URI", "https://lend.zyn-network.com/receipt"),
        sol,
        evm,
        lock: Mutex::new(()),
        keyring,
        registered: registered_on(&env("ZYN_RECEIPTS_NODE", "")),
    })
}

/// Asks `node` whether an account has registered where it is paid: the
/// same public `zyn_viewingKey` a payer asks. Empty `node` asks nobody.
fn registered_on(node: &str) -> Option<Registered> {
    if node.is_empty() {
        eprintln!("zyn-receipts: ZYN_RECEIPTS_NODE is not set — new keyring entries are not checked against the ledger");
        return None;
    }
    let node = node.to_string();
    Some(Box::new(move |account: &[u8; 32]| {
        match zynzapd::object_client::call(&node, "zyn_viewingKey", json!({ "account": hex(account) })) {
            Ok(v) => Ok(v.get("viewing").is_some()),
            Err(e) if e.contains("has not registered") => Ok(false),
            Err(e) => Err(format!("cannot ask the ledger whether this account is registered ({e}); try again shortly")),
        }
    }))
}

impl Service {
    fn ledger_path(&self) -> std::path::PathBuf {
        self.state.join("minted.json")
    }

    fn minted(&self) -> serde_json::Map<String, Value> {
        std::fs::read(self.ledger_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    fn record(&self, key: &str, v: &Value) -> Result<(), String> {
        let mut m = self.minted();
        m.insert(key.to_string(), v.clone());
        let tmp = self.ledger_path().with_extension("tmp");
        std::fs::write(&tmp, Value::Object(m).to_string()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, self.ledger_path()).map_err(|e| e.to_string())
    }

    fn handle(&self, body: &Value) -> Result<Value, String> {
        match body["method"].as_str().unwrap_or("") {
            "zyn_receiptInfo" => Ok(json!({
                "sol": self.sol.as_ref().map(|s| json!({ "authority": zyn_custody::solana::base58_encode(&s.signer.pubkey()), "chain": s.name })),
                "evm": self.evm.as_ref().map(|e| json!({ "contract": eth::checksummed(&e.contract), "chain_id": e.chain_id, "chain": e.name })),
            })),
            "zyn_receiptMint" => {
                let chain = body["chain"].as_str().unwrap_or("");
                let kind = body["kind"].as_str().unwrap_or("");
                let tx = body["tx"].as_str().unwrap_or("").trim().to_string();
                if !matches!(kind, "transparent" | "private") {
                    return Err("kind: transparent or private".into());
                }
                let key = format!("{chain}:{kind}:{}", tx.to_ascii_lowercase());
                let _turn = self.lock.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(done) = self.minted().get(&key) {
                    return Ok(done.clone());
                }
                let out = match chain {
                    "sol" => self.mint_sol(kind, &tx, body)?,
                    "evm" => self.mint_evm(kind, &tx, body)?,
                    _ => return Err("chain: sol or evm".into()),
                };
                self.record(&key, &out)?;
                println!("receipt: {key} → {out}");
                Ok(out)
            }
            // With `account` (the account's public key, hex), also the number
            // its next change must carry.
            "zyn_keyringGet" => {
                let id = keyring_id(body)?;
                let account = match body.get("account").and_then(Value::as_str) {
                    None => None,
                    Some(a) => Some(unhex(a).filter(|b| b.len() == 32).map(|b| hex(&b)).ok_or("account: the account's 32-byte public key, hex")?),
                };
                Ok(self.keyring.get(&id, account.as_deref()))
            }
            "zyn_keyringPut" | "zyn_keyringDelete" => {
                let id = keyring_id(body)?;
                let account: [u8; 32] = body["account"].as_str().and_then(unhex).and_then(|b| b.try_into().ok()).ok_or("account: the account's 32-byte public key, hex")?;
                let sig: [u8; 64] = body["signature"].as_str().and_then(unhex).and_then(|b| b.try_into().ok()).ok_or("signature: 64 bytes of hex")?;
                let put = body["method"] == "zyn_keyringPut";
                let blob = if put { body["blob"].as_str().and_then(unhex).filter(|b| (40..=512).contains(&b.len())).ok_or("blob: 40 to 512 bytes of hex")? } else { Vec::new() };
                // Numbered (v2) when `seq` is given: the account's next
                // number. The unnumbered (v1) form is taken only as an
                // account's first change (see `Keyring::change`).
                let seq = match body.get("seq") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_u64().ok_or("seq: a whole number")?),
                };
                let what = match (put, seq) {
                    (true, Some(n)) => keyring_put_digest_v2(&id, n, &blob),
                    (false, Some(n)) => keyring_delete_digest_v2(&id, n),
                    (true, None) => keyring_put_digest(&id, &blob),
                    (false, None) => keyring_delete_digest(&id),
                };
                let vk = ed25519_dalek::VerifyingKey::from_bytes(&account).map_err(|_| "account: not an ed25519 key")?;
                vk.verify_strict(&what, &ed25519_dalek::Signature::from_bytes(&sig)).map_err(|_| "the account did not sign this")?;
                // A new entry: its account must be one the ledger knows. Asked
                // outside the keyring's lock, since it is a call to the node;
                // `change` then refuses to create the entry unless this said
                // yes, so an entry that vanishes meanwhile is not let through.
                let create = match &self.registered {
                    None => Create::Budget,
                    Some(_) if !put || self.keyring.exists(&id) => Create::No,
                    Some(check) => {
                        let ledger = zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, &account);
                        if !check(&ledger)? {
                            return Err("that account is not registered on the ledger yet; open it first, then link".into());
                        }
                        Create::Ledger
                    }
                };
                self.keyring.change(&id, &hex(&account), put.then(|| hex(&blob)).as_deref(), seq, create)?;
                Ok(json!({ "ok": true }))
            }
            other => Err(format!("no method {other}")),
        }
    }

    /// The hash and receiving address a private request names, checked
    /// against the depositor's signature by `verify`.
    fn private_parts(body: &Value) -> Result<([u8; 32], String, Vec<u8>), String> {
        let hash: [u8; 32] = body["hash"].as_str().and_then(unhex).and_then(|b| b.try_into().ok()).ok_or("hash: 32 bytes of hex")?;
        let to = body["to"].as_str().unwrap_or("").trim().to_string();
        let sig = body["signature"].as_str().and_then(unhex).ok_or("signature: hex")?;
        Ok((hash, to, sig))
    }

    fn mint_sol(&self, kind: &str, sig: &str, body: &Value) -> Result<Value, String> {
        let s = self.sol.as_ref().ok_or("no Solana receipts here")?;
        let tx = rpc(&self.agent, &s.rpc, "getTransaction", json!([sig, { "encoding": "jsonParsed", "maxSupportedTransactionVersion": 0, "commitment": "finalized" }]))?;
        if tx.is_null() {
            return Err("that transaction is not final on Solana yet; try again in a minute".into());
        }
        let first = &tx["transaction"]["message"]["accountKeys"][0];
        let depositor = first["pubkey"].as_str().or(first.as_str()).ok_or("the transaction names no payer")?.to_string();
        let (owner, name, attrs): (String, String, Vec<(String, String)>) = if kind == "transparent" {
            let (lamports, _) = decode_deposit(&tx, &s.vault).ok_or("that transaction is not a deposit into the SOL bridge")?;
            let amount = amount_text(lamports as u128, 9);
            (depositor, format!("Zyn deposit: {amount} SOL"), vec![("Channel".into(), "Transparent".into()), ("Asset".into(), "SOL".into()), ("Amount".into(), amount), ("Chain".into(), s.name.clone())])
        } else {
            if !pool_events(&tx, &s.pools).iter().any(|e| e.first().map(|n| n.as_slice()) == Some(&b"deposit"[..])) {
                return Err("that transaction puts no note into a pool".into());
            }
            let (hash, to, signature) = Self::private_parts(body)?;
            zyn_custody::solana::pubkey(&to).ok_or("to: a Solana address")?;
            let text = private_request_text("sol", sig, &to, &hash);
            let pk = zyn_custody::solana::pubkey(&depositor).ok_or("the payer is not a Solana address")?;
            let vk = ed25519_dalek::VerifyingKey::from_bytes(&pk).map_err(|_| "the payer is not an ed25519 key")?;
            let sg = ed25519_dalek::Signature::from_slice(&signature).map_err(|_| "signature: 64 bytes")?;
            vk.verify_strict(text.as_bytes(), &sg).map_err(|_| "the depositing wallet did not sign this request")?;
            (to, "Zyn private deposit".into(), vec![("Channel".into(), "Private".into()), ("Hash".into(), format!("0x{}", hex(&hash))), ("Chain".into(), s.name.clone())])
        };
        let owner_key = zyn_custody::solana::pubkey(&owner).ok_or("the owner is not a Solana address")?;
        // The receipt's address follows from this service's key and the
        // deposit, so a second mint for the same deposit fails on-chain
        // (the account exists) even if the record of the first is lost.
        let asset = ed25519_dalek::SigningKey::from_bytes(&s.signer.derive(format!("receipt:{kind}:{sig}").as_bytes()));
        let asset_pk = asset.verifying_key().to_bytes();
        let uri = format!("{}/{}.json", self.uri, kind);
        let a: Vec<(&str, &str)> = attrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let ix = receipt::core_create(&asset_pk, &s.signer.pubkey(), &owner_key, &name, &uri, &a);
        let bh = rpc(&self.agent, &s.rpc, "getLatestBlockhash", json!([{ "commitment": "finalized" }]))?;
        let blockhash: [u8; 32] = bh["value"]["blockhash"].as_str().and_then(zyn_custody::solana::pubkey).ok_or("no blockhash")?;
        let msg = sol_pool::message(&s.signer.pubkey(), &[sol_pool::compute_limit(200_000), ix], &blockhash);
        use ed25519_dalek::Signer as _;
        let payer_sig = s.signer.sign(&msg);
        let asset_sig = asset.sign(&msg).to_bytes();
        let raw = receipt::signed(&msg, &[payer_sig, asset_sig]);
        let b64 = zynzapd::sol_bridge::base64_encode(&raw);
        let sent = rpc(&self.agent, &s.rpc, "sendTransaction", json!([b64, { "encoding": "base64", "preflightCommitment": "confirmed" }]))?;
        Ok(json!({ "chain": "sol", "kind": kind, "receipt": zyn_custody::solana::base58_encode(&asset_pk), "tx": sent, "owner": owner }))
    }

    fn mint_evm(&self, kind: &str, txh: &str, body: &Value) -> Result<Value, String> {
        let e = self.evm.as_ref().ok_or("no Ethereum receipts here")?;
        let deposit_tx: [u8; 32] = unhex(txh).and_then(|b| b.try_into().ok()).ok_or("tx: a 32-byte transaction hash")?;
        let rcpt = rpc(&self.agent, &e.rpc, "eth_getTransactionReceipt", json!([txh]))?;
        if rcpt.is_null() || qty(&rcpt["status"]) != Some(1) {
            return Err("that transaction has not succeeded on this chain".into());
        }
        let fin = rpc(&self.agent, &e.rpc, "eth_getBlockByNumber", json!(["finalized", false]))?;
        if qty(&rcpt["blockNumber"]).unwrap_or(u128::MAX) > qty(&fin["number"]).unwrap_or(0) {
            return Err("that transaction is not final yet; try again in a few minutes".into());
        }
        let from: Address20 = rcpt["from"].as_str().and_then(unhex).and_then(|b| b.try_into().ok()).ok_or("the receipt names no sender")?;
        let logs: Vec<(Address20, Vec<[u8; 32]>, Vec<u8>)> = rcpt["logs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| {
                let at: Address20 = unhex(l["address"].as_str()?)?.try_into().ok()?;
                let topics = l["topics"].as_array()?.iter().filter_map(|t| unhex(t.as_str()?)?.try_into().ok()).collect();
                Some((at, topics, unhex(l["data"].as_str().unwrap_or("0x"))?))
            })
            .collect();
        let data = if kind == "transparent" {
            let wad = logs
                .iter()
                .filter(|(at, _, _)| *at == e.vault)
                .find_map(|(_, t, d)| eth::decode_deposited(t, d).map(|(_, _, wad, _)| wad))
                .ok_or("that transaction is not a deposit into the ETH bridge")?;
            receipt::mint_transparent_call(&from, &deposit_tx, "ETH", &e.name, wad, 18)
        } else {
            let in_pool = logs.iter().any(|(at, t, d)| e.pools.contains(at) && matches!(evm_pool::decode(t, d), Some(Event::Note { exit: false, .. })));
            if !in_pool {
                return Err("that transaction puts no note into a pool".into());
            }
            let (hash, to, signature) = Self::private_parts(body)?;
            let to_addr: Address20 = unhex(&to).and_then(|b| b.try_into().ok()).ok_or("to: a 0x address")?;
            let text = private_request_text("evm", txh, &to, &hash);
            if recover_personal(text.as_bytes(), &signature)? != from {
                return Err("the depositing wallet did not sign this request".into());
            }
            receipt::mint_private_call(&to_addr, &hash, &e.name)
        };
        let me = format!("0x{}", hex(&eth::address_of(&e.key)));
        let to = format!("0x{}", hex(&e.contract));
        let gas = qty(&rpc(&self.agent, &e.rpc, "eth_estimateGas", json!([{ "from": me, "to": to, "data": format!("0x{}", hex(&data)) }]))?).ok_or("no gas estimate")?;
        let price = qty(&rpc(&self.agent, &e.rpc, "eth_gasPrice", json!([]))?).ok_or("no gas price")?;
        let nonce = qty(&rpc(&self.agent, &e.rpc, "eth_getTransactionCount", json!([me, "pending"]))?).ok_or("no nonce")?;
        let raw = Tx { nonce: nonce as u64, gas_price: price * 12 / 10, gas: (gas * 13 / 10) as u64, to: e.contract, value: 0, data, chain_id: e.chain_id }.signed(&e.key)?;
        let sent = rpc(&self.agent, &e.rpc, "eth_sendRawTransaction", json!([format!("0x{}", hex(&raw))]))?;
        Ok(json!({ "chain": "evm", "kind": kind, "contract": eth::checksummed(&e.contract), "tx": sent }))
    }
}

fn keyring_id(body: &Value) -> Result<String, String> {
    // `key`, not `id`: a JSON-RPC request's `id` is the request's own.
    body["key"].as_str().filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).map(|s| s.to_ascii_lowercase()).ok_or_else(|| "key: 32 bytes of hex".to_string())
}

/// What an account signs to store `blob` under `id` as its change number
/// `seq` (`zyn-keyring.put.v2` ‖ id ‖ seq, 8 bytes big-endian ‖ blob,
/// hashed). The number is the account's, one past its last change: what
/// makes an old signature useless once a newer change is in.
fn keyring_put_digest_v2(id: &str, seq: u64, blob: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    h.update(b"zyn-keyring.put.v2");
    h.update(unhex(id).unwrap_or_default());
    h.update(seq.to_be_bytes());
    h.update(blob);
    h.finalize().into()
}

/// What an account signs to remove the entry at `id` as its change number `seq`.
fn keyring_delete_digest_v2(id: &str, seq: u64) -> [u8; 32] {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    h.update(b"zyn-keyring.delete.v2");
    h.update(unhex(id).unwrap_or_default());
    h.update(seq.to_be_bytes());
    h.finalize().into()
}

/// The unnumbered form apps before v2 sign (`zyn-keyring.put.v1` ‖ id ‖
/// blob, hashed): taken only for a first-ever put.
fn keyring_put_digest(id: &str, blob: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    h.update(b"zyn-keyring.put.v1");
    h.update(unhex(id).unwrap_or_default());
    h.update(blob);
    h.finalize().into()
}

fn keyring_delete_digest(id: &str) -> [u8; 32] {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    h.update(b"zyn-keyring.delete.v1");
    h.update(unhex(id).unwrap_or_default());
    h.finalize().into()
}

/// The address that signed `msg` with `personal_sign` (EIP-191).
fn recover_personal(msg: &[u8], sig: &[u8]) -> Result<Address20, String> {
    use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
    if sig.len() != 65 {
        return Err("signature: 65 bytes".into());
    }
    let prefix = format!("\x19Ethereum Signed Message:\n{}", msg.len());
    let digest = zyn_vm::eip712::keccak(&[prefix.as_bytes(), msg]);
    let s = Signature::from_slice(&sig[..64]).map_err(|_| "a malformed signature")?;
    let v = if sig[64] >= 27 { sig[64] - 27 } else { sig[64] };
    let id = RecoveryId::from_byte(v).ok_or("a malformed recovery id")?;
    let vk = VerifyingKey::recover_from_prehash(&digest, &s, id).map_err(|_| "the signature does not recover")?;
    let point = vk.to_encoded_point(false);
    let h = zyn_vm::eip712::keccak(&[&point.as_bytes()[1..]]);
    Ok(h[12..].try_into().unwrap())
}

/// Requests answered at once. A mint waits on its chain for seconds; a
/// keyring request should not wait behind it.
const IN_FLIGHT: usize = 32;

fn serve(svc: Service, at: &str) {
    use std::io::Write;
    let listener = match std::net::TcpListener::bind(at) {
        Ok(l) => l,
        Err(e) => return eprintln!("zyn-receipts: cannot listen on {at}: {e}"),
    };
    println!("receipts: listening on {at}");
    // One thread a request, at most IN_FLIGHT of them. Requests were
    // answered one after another, so a mint (or a client that sent its body
    // slowly) held up every keyring read behind it (audit, 9 Oct 2026).
    let svc = Arc::new(svc);
    // The keyring's compactor: every change is already in its log; this
    // rewrites the snapshot now and then, and on SIGTERM/SIGINT closes the
    // keyring to changes before the last one.
    install_signal_handlers();
    {
        let svc = svc.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(200));
            if STOPPING.load(Ordering::SeqCst) {
                match svc.keyring.close() {
                    Ok(()) => eprintln!("zyn-receipts: keyring compacted; stopping"),
                    Err(e) => eprintln!("zyn-receipts: keyring not compacted on stop ({e}); its log holds every change"),
                }
                std::process::exit(0);
            }
            if let Err(e) = svc.keyring.compact_if_due() {
                eprintln!("zyn-receipts: keyring compaction failed, will retry (the log holds every change): {e}");
            }
        });
    }
    let busy = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming().flatten() {
        if busy.fetch_add(1, Ordering::SeqCst) >= IN_FLIGHT {
            busy.fetch_sub(1, Ordering::SeqCst);
            let text = "busy; try again in a moment";
            let mut s = &stream;
            let _ = write!(s, "HTTP/1.1 503 Service Unavailable\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
            continue;
        }
        let (svc, busy) = (svc.clone(), busy.clone());
        std::thread::spawn(move || {
            let _slot = Slot(busy);
            answer(&svc, &stream);
        });
    }
}

static STOPPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    // Async-signal-safe: set a flag and return; the writer thread does the rest.
    STOPPING.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

/// A request's place among the IN_FLIGHT, given back however the request
/// ends, a panic included.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Read one request from `stream` and answer it.
fn answer(svc: &Service, stream: &std::net::TcpStream) {
    use std::io::{BufRead, BufReader, Read, Write};
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(stream);
    let mut len = 0usize;
    let mut line = String::new();
    let mut ok = reader.read_line(&mut line).is_ok();
    while ok {
        line.clear();
        if reader.read_line(&mut line).map(|n| n == 0).unwrap_or(true) || line == "\r\n" {
            break;
        }
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; len.min(64 * 1024)];
    ok &= reader.read_exact(&mut body).is_ok();
    let (status, text) = match serde_json::from_slice::<Value>(&body) {
        Ok(v) if ok => match svc.handle(&v) {
            Ok(r) => ("200 OK", r.to_string()),
            Err(e) => ("400 Bad Request", e),
        },
        _ => ("400 Bad Request", "a JSON request".into()),
    };
    let mut s = stream;
    let _ = write!(s, "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
}

fn main() {
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "status".into());
    let result = service().and_then(|svc| match cmd.as_str() {
        "serve" => {
            serve(svc, &env("ZYN_RECEIPTS_LISTEN", "127.0.0.1:8494"));
            Ok(())
        }
        "status" => {
            println!("{}", svc.handle(&json!({ "method": "zyn_receiptInfo" }))?);
            println!("minted {}", svc.minted().len());
            Ok(())
        }
        other => Err(format!("unknown command {other}: serve | status")),
    });
    if let Err(e) = result {
        eprintln!("zyn-receipts {cmd}: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer as _;

    fn svc(dir: &str) -> Service {
        let state = std::env::temp_dir().join(format!("zyn-keyring-{dir}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        std::fs::create_dir_all(&state).unwrap();
        let keyring = Keyring::open(state.join("keyring.json"), 1_000, 1_000).unwrap();
        Service { agent: ureq::AgentBuilder::new().build(), state, uri: String::new(), sol: None, evm: None, lock: Mutex::new(()), keyring, registered: None }
    }

    fn key(n: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[n; 32])
    }

    /// An unnumbered (v1) put, as apps before v2 send for a first link.
    fn put_by(k: &ed25519_dalek::SigningKey, id: &str, blob: &[u8]) -> Value {
        json!({ "method": "zyn_keyringPut", "key": id, "blob": hex(blob), "account": hex(&k.verifying_key().to_bytes()), "signature": hex(&k.sign(&keyring_put_digest(id, blob)).to_bytes()) })
    }

    /// A numbered put: change `seq` of the entry at `id`.
    fn put_n(k: &ed25519_dalek::SigningKey, id: &str, seq: u64, blob: &[u8]) -> Value {
        json!({ "method": "zyn_keyringPut", "key": id, "seq": seq, "blob": hex(blob), "account": hex(&k.verifying_key().to_bytes()), "signature": hex(&k.sign(&keyring_put_digest_v2(id, seq, blob)).to_bytes()) })
    }

    fn delete_n(k: &ed25519_dalek::SigningKey, id: &str, seq: u64) -> Value {
        json!({ "method": "zyn_keyringDelete", "key": id, "seq": seq, "account": hex(&k.verifying_key().to_bytes()), "signature": hex(&k.sign(&keyring_delete_digest_v2(id, seq)).to_bytes()) })
    }

    fn get(s: &Service, id: &str) -> Value {
        s.handle(&json!({ "method": "zyn_keyringGet", "key": id })).unwrap()
    }

    /// The number `k`'s next change must carry, as a wallet reads it.
    fn next(s: &Service, k: &ed25519_dalek::SigningKey) -> u64 {
        s.handle(&json!({ "method": "zyn_keyringGet", "key": "00".repeat(32), "account": hex(&k.verifying_key().to_bytes()) })).unwrap()["next"].as_u64().unwrap()
    }

    /// The keyring stores ciphertext under an id, signed by the account; only
    /// that account replaces or removes it; anyone with the id reads it.
    #[test]
    fn a_link_is_written_and_removed_only_by_its_account() {
        let s = svc("link");
        let (a, b) = (key(1), key(2));
        let id = "ab".repeat(32);
        let blob = vec![7u8; 72];
        assert!(get(&s, &id).is_null());
        // Signed by someone else than the account it names: refused.
        let mut forged = put_by(&a, &id, &blob);
        forged["account"] = json!(hex(&b.verifying_key().to_bytes()));
        assert!(s.handle(&forged).is_err());
        s.handle(&put_by(&a, &id, &blob)).unwrap();
        assert_eq!(get(&s, &id), json!({ "blob": hex(&blob) }));
        assert_eq!(next(&s, &a), 2);
        // Another account cannot take it over.
        assert!(s.handle(&put_n(&b, &id, 1, &[9u8; 72])).unwrap_err().contains("another account"));
        // Its own account replaces it, then removes it — really removes it.
        s.handle(&put_n(&a, &id, 2, &[8u8; 72])).unwrap();
        s.handle(&delete_n(&a, &id, 3)).unwrap();
        assert!(get(&s, &id).is_null());
        // Unlinked, the wallet may be linked to another account.
        s.handle(&put_by(&b, &id, &[9u8; 72])).unwrap();
        assert_eq!(get(&s, &id)["blob"], json!(hex(&[9u8; 72])));
    }

    /// A personal_sign signature recovers to the address that made it.
    #[test]
    fn a_personal_signature_recovers_its_signer() {
        let key = SigningKey::from_slice(&[7u8; 32]).unwrap();
        let msg = b"Zyn private receipt";
        let prefix = format!("\x19Ethereum Signed Message:\n{}", msg.len());
        let digest = zyn_vm::eip712::keccak(&[prefix.as_bytes(), msg]);
        let sig = eth::sign(&key, &digest).unwrap();
        assert_eq!(recover_personal(msg, &sig).unwrap(), eth::address_of(&key));
        assert_ne!(recover_personal(b"another message", &sig).unwrap(), eth::address_of(&key));
    }

    /// A signed request said what it did once. Replayed later — to put back
    /// a link its holder removed, or remove one they made again — it is
    /// refused, numbered or not, though the removed link left no record
    /// (AUX-3 review).
    #[test]
    fn a_replayed_old_signature_is_refused() {
        let s = svc("replay");
        let a = key(1);
        let id = "ab".repeat(32);
        let first = put_by(&a, &id, &[7u8; 72]);
        s.handle(&first).unwrap();
        let second = put_n(&a, &id, 2, &[8u8; 72]);
        s.handle(&second).unwrap();
        let unlink = delete_n(&a, &id, 3);
        s.handle(&unlink).unwrap();
        // The holder unlinked (a lost phone, say). Someone with old requests:
        let e = s.handle(&second).unwrap_err();
        assert!(e.contains("out of date"), "{e}");
        let e = s.handle(&first).unwrap_err();
        assert!(e.contains("numbered request"), "{e}");
        assert!(get(&s, &id).is_null(), "still unlinked");
        // Linked again; the old unlink cannot undo that.
        s.handle(&put_n(&a, &id, 4, &[9u8; 72])).unwrap();
        assert!(s.handle(&unlink).unwrap_err().contains("out of date"));
        assert_eq!(get(&s, &id)["blob"], json!(hex(&[9u8; 72])));
        // Nor can a number be skipped, or a signature moved to another one.
        assert!(s.handle(&put_n(&a, &id, 9, &[9u8; 72])).unwrap_err().contains("skips ahead"));
        let mut moved = put_n(&a, &id, 4, &[1u8; 72]);
        moved["seq"] = json!(5);
        assert!(s.handle(&moved).unwrap_err().contains("did not sign"));
    }

    /// However many accounts change their links at once, the snapshot is
    /// written at most once per `compact_every`: each change costs one log
    /// line, and the rewrites are bounded by time, not by a budget anyone
    /// could fill (AUX-3 review).
    #[test]
    fn many_accounts_changing_links_in_one_second_cause_at_most_one_rewrite() {
        let s = svc("coalesce");
        // As if the last compaction were long ago: the first is due at once.
        *s.keyring.last_compact.lock().unwrap() = Instant::now() - Duration::from_secs(60);
        let start = Instant::now();
        for i in 0..50u8 {
            s.handle(&put_by(&key(10 + i), &format!("{:02x}", i).repeat(32), &[7u8; 72])).unwrap();
            s.keyring.compact_if_due().unwrap();
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(s.keyring.compactions.load(Ordering::SeqCst), 1, "fifty changes, one snapshot");
        assert_eq!(get(&s, &"31".repeat(32))["blob"], json!(hex(&[7u8; 72])));
        // Nothing logged since, nothing written.
        s.keyring.compact().unwrap();
        s.keyring.compact().unwrap();
        assert_eq!(s.keyring.compactions.load(Ordering::SeqCst), 2);
    }

    /// An unlink is on disk before its reply: a crash right after it (no
    /// compaction, the process simply gone) and a restart still find it
    /// unlinked, and the account's number where it was.
    #[test]
    fn an_unlink_survives_a_crash_right_after_its_reply() {
        let s = svc("crash");
        let path = s.state.join("keyring.json");
        let a = key(1);
        let id = "ab".repeat(32);
        s.handle(&put_by(&a, &id, &[7u8; 72])).unwrap();
        s.keyring.compact().unwrap();
        s.handle(&delete_n(&a, &id, 2)).unwrap();
        // The crash: everything in memory gone, no compaction.
        drop(s);
        let again = Keyring::open(path.clone(), 1_000, 1_000).unwrap();
        assert!(again.get(&id, None).is_null(), "the unlink was kept");
        assert_eq!(again.get(&id, Some(&hex(&a.verifying_key().to_bytes())))["next"], 3);
        // A line torn by a crash mid-append (never acknowledged) is dropped.
        use std::io::Write as _;
        std::fs::OpenOptions::new().append(true).open(log_path(&path)).unwrap().write_all(b"{\"id\":\"cd").unwrap();
        drop(again);
        assert!(Keyring::open(path, 1_000, 1_000).unwrap().get(&id, None).is_null());
    }

    /// Linking and unlinking one wallet ten thousand times leaves one
    /// account counter, no link records, and a snapshot and log of bounded
    /// size: nothing is kept per change.
    #[test]
    fn deleting_and_relinking_ten_thousand_times_stays_bounded() {
        let mut s = svc("churn");
        s.keyring.account_per_minute = u32::MAX;
        s.keyring.compact_every = Duration::from_secs(3600);
        s.keyring.durable = false;
        let path = s.state.join("keyring.json");
        let a = key(1);
        let id = "ab".repeat(32);
        s.handle(&put_by(&a, &id, &[7u8; 72])).unwrap();
        let mut n = 1;
        for _ in 0..10_000 {
            n += 1;
            s.keyring.change(&id, &hex(&a.verifying_key().to_bytes()), None, Some(n), Create::Ledger).unwrap();
            n += 1;
            s.keyring.change(&id, &hex(&a.verifying_key().to_bytes()), Some(&hex(&[7u8; 72])), Some(n), Create::Ledger).unwrap();
            s.keyring.compact_if_due().unwrap();
        }
        let ring = s.keyring.ring();
        assert_eq!(ring.entries.len(), 1);
        assert_eq!(ring.counters.len(), 1);
        assert_eq!(ring.counters[&hex(&a.verifying_key().to_bytes())], n);
        assert!(ring.logged < COMPACT_AFTER_LINES, "the log is compacted as it grows");
        drop(ring);
        s.keyring.compact().unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() < 4096, "one link, one counter");
        assert_eq!(std::fs::metadata(log_path(&path)).unwrap().len(), 0);
    }

    /// Every account has its own budget: one at its limit, or a flood of new
    /// entries filling the shared fallback budget, never stops another
    /// account removing (or replacing) its own link.
    #[test]
    fn a_delete_still_works_while_another_account_is_at_its_limit() {
        let mut s = svc("unlink");
        s.keyring.per_minute = 2;
        let holder = key(1);
        let mine = "aa".repeat(32);
        s.handle(&put_by(&holder, &mine, &[7u8; 72])).unwrap();
        // Another account spends its whole minute.
        let busy = key(2);
        for i in 0..ACCOUNT_CHANGES_PER_MIN as u8 {
            let _ = s.handle(&put_by(&busy, &format!("{:02x}", 0xb0 + i).repeat(32), &[1u8; 72]));
        }
        // And a crowd of new accounts takes the shared new-entry budget.
        for i in 0..5u8 {
            let _ = s.handle(&put_by(&key(100 + i), &format!("{:02x}", 0xc0 + i).repeat(32), &[1u8; 72]));
        }
        assert!(s.handle(&put_by(&key(200), &"dd".repeat(32), &[1u8; 72])).unwrap_err().contains("no more changes this minute"));
        // The holder still replaces and removes their own.
        s.handle(&put_n(&holder, &mine, 2, &[8u8; 72])).unwrap();
        s.handle(&delete_n(&holder, &mine, 3)).unwrap();
        assert!(get(&s, &mine).get("blob").is_none());
    }

    /// One account's own budget bounds what it can do in a minute.
    #[test]
    fn an_account_makes_at_most_six_changes_a_minute() {
        let s = svc("per-minute");
        let a = key(1);
        let id = "aa".repeat(32);
        s.handle(&put_by(&a, &id, &[7u8; 72])).unwrap();
        for n in 2..=ACCOUNT_CHANGES_PER_MIN as u64 {
            s.handle(&put_n(&a, &id, n, &[n as u8; 72])).unwrap();
        }
        let e = s.handle(&put_n(&a, &id, ACCOUNT_CHANGES_PER_MIN as u64 + 1, &[0u8; 72])).unwrap_err();
        assert!(e.contains("enough for this minute"), "{e}");
        // A new minute, a new budget.
        s.keyring.accounts_window.lock().unwrap().values_mut().for_each(|w| w.0 = Instant::now() - Duration::from_secs(61));
        s.handle(&put_n(&a, &id, ACCOUNT_CHANGES_PER_MIN as u64 + 1, &[0u8; 72])).unwrap();
    }

    /// The keyring holds at most so many records; a new one past that is
    /// refused, while an entry already held can still be replaced or removed.
    #[test]
    fn a_full_keyring_refuses_new_entries_only() {
        let mut s = svc("full");
        s.keyring.max_entries = 2;
        let a = key(1);
        let (x, y, z) = ("aa".repeat(32), "bb".repeat(32), "cc".repeat(32));
        s.handle(&put_by(&a, &x, &[7u8; 72])).unwrap();
        s.handle(&put_n(&a, &y, 2, &[7u8; 72])).unwrap();
        assert!(s.handle(&put_n(&a, &z, 3, &[7u8; 72])).unwrap_err().contains("the keyring is full (2 entries)"));
        s.handle(&put_n(&a, &x, 3, &[8u8; 72])).unwrap();
        s.handle(&delete_n(&a, &y, 4)).unwrap();
        // Only live links count: a removed one makes room.
        s.handle(&put_n(&a, &z, 5, &[7u8; 72])).unwrap();
    }

    /// An account links a handful of wallets, not a keyring's worth.
    #[test]
    fn an_account_holds_at_most_eight_entries() {
        let mut s = svc("per-account");
        s.keyring.account_per_minute = u32::MAX;
        let a = key(1);
        s.handle(&put_by(&a, &"00".repeat(32), &[7u8; 72])).unwrap();
        for i in 1..MAX_ENTRIES_PER_ACCOUNT as u8 {
            s.handle(&put_n(&a, &format!("{i:02x}").repeat(32), i as u64 + 1, &[7u8; 72])).unwrap();
        }
        let e = s.handle(&put_n(&a, &"ee".repeat(32), next(&s, &a), &[7u8; 72])).unwrap_err();
        assert!(e.contains("already links 8 wallets"), "{e}");
        // Another account is not affected, and the full one still replaces.
        s.handle(&put_by(&key(2), &"ee".repeat(32), &[7u8; 72])).unwrap();
        s.handle(&put_n(&a, &"00".repeat(32), next(&s, &a), &[9u8; 72])).unwrap();
    }

    /// A new entry needs an account the ledger knows: every account Zyn Lend
    /// opens registers where it is paid before it can link a wallet, so a
    /// key made up for the purpose costs a ledger record first.
    #[test]
    fn an_unregistered_account_cannot_put() {
        let mut s = svc("registered");
        let (known, stranger) = (key(1), key(2));
        let known_account = zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, &known.verifying_key().to_bytes());
        s.registered = Some(Box::new(move |a: &[u8; 32]| Ok(*a == known_account)));
        let e = s.handle(&put_by(&stranger, &"aa".repeat(32), &[7u8; 72])).unwrap_err();
        assert!(e.contains("not registered"), "{e}");
        assert!(get(&s, &"aa".repeat(32)).is_null());
        s.handle(&put_by(&known, &"aa".repeat(32), &[7u8; 72])).unwrap();
        // A ledger that cannot be asked is not taken as a yes.
        s.registered = Some(Box::new(|_: &[u8; 32]| Err("node down".into())));
        assert!(s.handle(&put_by(&known, &"bb".repeat(32), &[7u8; 72])).is_err());
        // Changing an entry that exists does not ask.
        s.handle(&put_n(&known, &"aa".repeat(32), 2, &[8u8; 72])).unwrap();
    }

    /// Wallets made before numbering (v1) and keyrings written before
    /// counters still read; such a link's first change needs the new app.
    #[test]
    fn a_keyring_from_before_counters_still_reads() {
        let s = svc("old-format");
        let path = s.state.join("keyring.json");
        let id = "ab".repeat(32);
        let a = key(1);
        std::fs::write(&path, json!({ &id: { "account": hex(&a.verifying_key().to_bytes()), "blob": hex(&[7u8; 72]) } }).to_string()).unwrap();
        let mut s = s;
        s.keyring = Keyring::open(path, 1_000, 1_000).unwrap();
        assert_eq!(get(&s, &id)["blob"], json!(hex(&[7u8; 72])));
        // The old app's unnumbered put on an existing link is refused...
        assert!(s.handle(&put_by(&a, &id, &[8u8; 72])).unwrap_err().contains("numbered request"));
        // ...the new app's numbered one goes through.
        s.handle(&put_n(&a, &id, 1, &[8u8; 72])).unwrap();
    }

    /// The race the ledger check opens: a put sees the entry, so it skips
    /// the check; the entry is removed; the put then writes. It must not
    /// create the entry it never checked. Played in that order here.
    #[test]
    fn an_entry_removed_between_check_and_write_is_not_created_unchecked() {
        let s = svc("race");
        let a = hex(&[1u8; 32]);
        let id = "aa".repeat(32);
        s.keyring.change(&id, &a, Some(&hex(&[7u8; 72])), None, Create::Ledger).unwrap();
        // The put's check ran here and saw the entry: Create::No.
        s.keyring.change(&id, &a, None, Some(2), Create::No).unwrap();
        let e = s.keyring.change(&id, &a, Some(&hex(&[8u8; 72])), Some(3), Create::No).unwrap_err();
        assert!(e.contains("changed while this was being checked"), "{e}");
        assert!(!s.keyring.exists(&id));
        // And a keyring that is stopping takes nothing.
        s.keyring.close().unwrap();
        assert!(s.keyring.change(&id, &a, Some(&hex(&[8u8; 72])), Some(3), Create::Ledger).unwrap_err().contains("stopping"));
    }

    /// Reads come from memory and write nothing; a change is one log line;
    /// a compaction replaces the snapshot whole, leaves no temporary file,
    /// empties the log, and reads back after a restart. A snapshot that is
    /// not a keyring stops the service rather than being taken as empty.
    #[test]
    fn the_keyring_file_is_written_whole_on_changes_only() {
        let s = svc("file");
        let path = s.state.join("keyring.json");
        let id = "ab".repeat(32);
        assert!(get(&s, &id).is_null());
        s.keyring.compact().unwrap();
        assert!(!path.exists(), "a read wrote nothing");
        assert_eq!(std::fs::metadata(log_path(&path)).unwrap().len(), 0);
        s.handle(&put_by(&key(1), &id, &[7u8; 72])).unwrap();
        assert_eq!(std::fs::read_to_string(log_path(&path)).unwrap().lines().count(), 1, "one line per change");
        s.keyring.compact().unwrap();
        assert!(!path.with_extension("tmp").exists());
        assert_eq!(std::fs::metadata(log_path(&path)).unwrap().len(), 0);
        let on_disk: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["entries"][&id]["blob"], json!(hex(&[7u8; 72])));
        let again = Keyring::open(path.clone(), 1, 1).unwrap();
        assert_eq!(again.get(&id, None)["blob"], json!(hex(&[7u8; 72])));
        drop(again);
        std::fs::write(&path, b"{ half a keyr").unwrap();
        assert!(Keyring::open(path, 1, 1).err().unwrap().contains("not a keyring"));
    }
}
