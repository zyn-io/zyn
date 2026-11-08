//! `zyn-object-replica` — the object ledger, checked by someone who does not
//! trust us.
//!
//! The sequencer says a root. This rebuilds that root from the published
//! intents and the Zcash transaction that carries it, and says whether the two
//! agree. It holds no key, sequences nothing, and asks the sequencer for
//! nothing — everything it reads comes from a data-availability mirror and
//! from a Zcash node of the operator's own choosing.
//!
//! ```text
//!   ZYN_CHAIN_ID       the chain to verify              (212)
//!   ZYN_DA_MIRRORS     base URLs to fetch bundles from  (required)
//!   ZYN_ZEBRA_HOST     a Zcash node                     (127.0.0.1)
//!   ZYN_ZEBRA_PORT                                      (18232)
//!   ZYN_NETWORK        mainnet | testnet                (testnet)
//!   ZYN_REPLICA_ONCE   verify once and exit             (unset = keep watching)
//!   ZYN_DA_KEY         opens sealed journals            (unset = cannot read them)
//!   ZYN_MAX_IO         the chain's I/O limit, part of its root (default 16, as the node)
//! ```
//!
//! # What "verified" means here, exactly
//!
//! Three separate claims, and the value is that they are checked against three
//! different sources:
//!
//! 1. **The intents produce the root.** Replay every published intent from
//!    genesis through `ObjectVm` and recompute `state_root`. This is the
//!    claim that the operator applied the rules they said they did.
//! 2. **Every epoch was sealed.** An epoch whose last record is not a seal is
//!    one the operator could still be adding to, and a root over it means
//!    nothing.
//! 3. **Zcash carries that root.** The anchor names a transaction; the memo of
//!    that transaction must commit to the same root. This is what makes the
//!    first two claims expensive to lie about — rewriting them means rewriting
//!    Zcash.
//!
//! Failing any one of them is a finding, not a retry. A replica that quietly
//! re-fetched and moved on would be a replica that verifies nothing.

use std::collections::BTreeMap;

use objectvm::ObjectVm;

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// What one anchor's verification concluded.
#[derive(Debug)]
enum Verdict {
    /// Replayed, sealed, and the root is on Zcash.
    Verified { epoch: u64, root: [u8; 32] },
    /// The bundle could not be fetched. Not a disagreement — a gap.
    Unavailable { epoch: u64, why: String },
    /// The chain says one thing and the evidence says another.
    Disagrees { epoch: u64, why: String },
}

fn main() -> Result<(), String> {
    let chain: u32 = env("ZYN_CHAIN_ID", "212").parse().map_err(|_| "ZYN_CHAIN_ID")?;
    zynzapd::alert::init(chain);
    if let Ok(l) = std::env::var("ZYN_HEALTH_LISTEN") {
        zynzapd::alert::serve_health(&l);
    }
    let mirrors: Vec<String> = env("ZYN_DA_MIRRORS", "")
        .split(',')
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        // A mirror URL may carry a `|token` for writing. A replica only reads,
        // so the token is dropped rather than sent somewhere it is not needed.
        .map(|s| s.split('|').next().unwrap_or("").to_string())
        .collect();
    if mirrors.is_empty() {
        return Err("ZYN_DA_MIRRORS is required: at least one base URL to fetch bundles from".into());
    }
    let once = std::env::var("ZYN_REPLICA_ONCE").is_ok();

    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(30))
        .build();

    // The Zcash half. Optional, and its absence is stated rather than
    // glossed: without it this verifies that the operator applied the rules
    // they published, and not that they published them when they said.
    let zcash = build_zcash();
    match &zcash {
        Some(_) => eprintln!(
            "zyn-object-replica: anchors will be checked against Zcash as well as replayed"
        ),
        None => eprintln!(
            "zyn-object-replica: no ZYN_VAULT_FVK — replaying only. Roots are checked against \
             the published intents and NOT against Zcash, so this cannot tell a chain that was \
             rewritten from one that was not"
        ),
    }

    // The Zcash clock DAO windows run on (LF-7). Needs a Zcash node and no
    // key; the same node the anchor check uses, when there is one.
    let clock = build_clock(chain)?;
    let mut clock_state = zynzapd::object_verify::ClockState {
        from: env("ZYN_CLOCK_FROM", "0").parse().map_err(|_| "ZYN_CLOCK_FROM is not a height")?,
        ..Default::default()
    };
    match &clock {
        Some(_) => eprintln!(
            "zyn-object-replica: Zcash clock posts are checked against this replica's Zcash node{}",
            if clock_state.from > 0 { format!(" from height {}", clock_state.from) } else { String::new() }
        ),
        None => eprintln!(
            "zyn-object-replica: no Zcash node (ZYN_ZEBRA_HOST or ZYN_VAULT_FVK) — the operator's \
             Zcash clock posts are NOT checked, so a clock jumped ahead to close a DAO window early \
             would pass"
        ),
    }

    eprintln!(
        "zyn-object-replica: verifying chain {chain} from {} mirror(s)",
        mirrors.len()
    );

    let mut verified_through: u64 = 0;
    // Behind: a published epoch this replica cannot get or check, for this
    // long. A replica that quietly stops verifying is a replica that agrees
    // with everything.
    let mut behind = zynzapd::alert::Stall::new(env("ZYN_REPLICA_BEHIND_SECS", "900").parse().unwrap_or(900));
    loop {
        UNAVAILABLE.store(false, std::sync::atomic::Ordering::SeqCst);
        let result = pass(&agent, &mirrors, chain, verified_through, zcash.as_ref(), clock.as_ref(), &mut clock_state);
        if !once {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            zynzapd::alert::report("replica verification", result.clone());
            if let Ok(through) = &result {
                let waiting = UNAVAILABLE.load(std::sync::atomic::Ordering::SeqCst);
                zynzapd::alert::report("replica behind", behind.observe(*through, waiting, now));
            }
        }
        match result {
            Ok(through) => {
                if through > verified_through {
                    eprintln!(
                        "zyn-object-replica: chain {chain} verified through epoch {through}"
                    );
                    verified_through = through;
                }
            }
            Err(e) => eprintln!("zyn-object-replica: {e}"),
        }
        if once {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

/// Verify every anchor the index names, in order.
///
/// Returns the highest epoch verified. Stops at the first disagreement: past
/// it, every later root is built on something this replica does not accept, so
/// continuing would report agreement about a chain it has already rejected.
type Zcash = (
    zyn_custody::shielded::Scanner,
    zyn_custody::zebra::Zebra,
);

/// Set when a pass stopped at an epoch it could not fetch or check.
static UNAVAILABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn pass(
    agent: &ureq::Agent,
    mirrors: &[String],
    chain: u32,
    from: u64,
    zcash: Option<&Zcash>,
    clock: Option<&zyn_custody::zebra::Zebra>,
    clock_state: &mut zynzapd::object_verify::ClockState,
) -> Result<u64, String> {
    let index = fetch(agent, mirrors, &zynzapd::publish::index_rel(chain))
        .map_err(|e| format!("cannot read the index: {e}"))?;
    let entries = zynzapd::publish::parse_index(
        &String::from_utf8(index).map_err(|_| "the index is not text".to_string())?,
    );
    if entries.is_empty() {
        return Ok(from);
    }

    // Replay is from genesis every pass. It is the honest thing: a replica
    // that trusted its own previous state would be trusting a conclusion it
    // is supposed to be re-deriving, and an object ledger's whole history is
    // small enough that there is no reason to.
    let max_io: u32 = std::env::var("ZYN_MAX_IO")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(zynzapd::object_verify::DEFAULT_MAX_IO);
    let mut vm = zynzapd::object_verify::fresh(chain, max_io);
    let mut seq = 0u64;
    let mut through = from;

    let key = da_key();
    // An anchor covers every epoch since the previous one; the first covers
    // from genesis. Only the anchored epoch's root is in the index -- the
    // epochs before it are what get the state there.
    let mut next_epoch = 0u64;
    for e in &entries {
        let covered = next_epoch..=e.epoch;
        next_epoch = e.epoch.saturating_add(1);
        match verify_one(agent, mirrors, chain, e, covered, key.as_ref(), &mut vm, &mut seq, zcash, clock, clock_state) {
            Verdict::Verified { epoch, root } => {
                through = epoch;
                if epoch > from {
                    println!("epoch {epoch} root {} OK", hex(&root));
                }
            }
            Verdict::Unavailable { epoch, why } => {
                eprintln!("zyn-object-replica: epoch {epoch} unavailable: {why}");
                UNAVAILABLE.store(true, std::sync::atomic::Ordering::SeqCst);
                break;
            }
            Verdict::Disagrees { epoch, why } => {
                // The whole reason this binary exists.
                eprintln!("zyn-object-replica: DISAGREES at epoch {epoch}: {why}");
                zynzapd::alert::raise("replica ROOT MISMATCH", &format!("chain {chain} epoch {epoch}: {why}. This replica does not accept the operator's root."));
                return Err(format!("chain {chain} rejected at epoch {epoch}"));
            }
        }
    }
    Ok(through)
}


/// The DA key, when this verifier is one of those allowed to read journals.
/// Tier 2's sentence is "private from the public; the operator and its
/// verifiers see activity" — this key is what makes a replica a verifier.
fn da_key() -> Option<[u8; 32]> {
    std::env::var("ZYN_DA_KEY")
        .ok()
        .and_then(|k| zynzapd::dacrypt::key_from_hex(&k).ok())
}

/// This replica's Zcash node, one configuration for the anchor check and the
/// clock check: `ZYN_ZEBRA_HOST` (127.0.0.1 when only `ZYN_VAULT_FVK` is
/// set), `ZYN_ZEBRA_PORT` (the network's default), `ZYN_ZEBRA_USER` and
/// `ZYN_ZEBRA_PASSWORD`. Mainnet by `ZYN_NETWORK` or by chain id 26460. A
/// port that does not parse stops the replica rather than quietly turning
/// the checks off (audit L5).
struct ZebraConfig {
    host: String,
    port: u16,
    auth: Option<(String, String)>,
    network: zyn_custody::zebra::Network,
}

fn zebra_config(chain: u32) -> Result<Option<ZebraConfig>, String> {
    use zyn_custody::zebra::Network;
    let fvk_set = std::env::var("ZYN_VAULT_FVK").ok().is_some_and(|s| !s.is_empty());
    let host = match std::env::var("ZYN_ZEBRA_HOST").ok().filter(|s| !s.is_empty()) {
        Some(h) => h,
        None if fvk_set => "127.0.0.1".to_string(),
        None => return Ok(None),
    };
    let network = if chain == 26460 || matches!(env("ZYN_NETWORK", "testnet").as_str(), "mainnet" | "main") {
        Network::Mainnet
    } else {
        Network::Testnet
    };
    let default_port = if network == Network::Mainnet { "8232" } else { "18232" };
    let port = env("ZYN_ZEBRA_PORT", default_port)
        .parse()
        .map_err(|_| "ZYN_ZEBRA_PORT is not a port".to_string())?;
    let auth = match (std::env::var("ZYN_ZEBRA_USER"), std::env::var("ZYN_ZEBRA_PASSWORD")) {
        (Ok(u), Ok(p)) => Some((u, p)),
        _ => None,
    };
    Ok(Some(ZebraConfig { host, port, auth, network }))
}

/// The Zcash side, if this replica was given a viewing key to use.
fn build_zcash() -> Option<Zcash> {
    use zyn_custody::zebra::Zebra;
    let fvk_hex = std::env::var("ZYN_VAULT_FVK").ok().filter(|s| !s.is_empty())?;
    let bytes = (0..fvk_hex.len() / 2)
        .map(|i| u8::from_str_radix(fvk_hex.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let fvk = orchard::keys::FullViewingKey::from_bytes(&bytes.try_into().ok()?)?;
    let chain: u32 = env("ZYN_CHAIN_ID", "212").parse().ok()?;
    let c = zebra_config(chain).ok()??;
    let auth = c.auth.as_ref().map(|(u, p)| (u.as_str(), p.as_str()));
    let from: u64 = env("ZYN_FROM_HEIGHT", "0").parse().unwrap_or(0);
    let zebra = Zebra::connect(&c.host, c.port, auth, c.network).ok()?;
    let scanner = zyn_custody::shielded::Scanner::new(
        zyn_custody::shielded::VaultKeys::from_full_viewing_key(fvk),
        from,
        64,
    );
    Some((scanner, zebra))
}

/// The Zcash node clock posts are held to: read only, so mainnet is allowed,
/// and it must say it is on this replica's network.
fn build_clock(chain: u32) -> Result<Option<zyn_custody::zebra::Zebra>, String> {
    let Some(c) = zebra_config(chain)? else { return Ok(None) };
    let auth = c.auth.as_ref().map(|(u, p)| (u.as_str(), p.as_str()));
    let zebra = zyn_custody::zebra::Zebra::connect_reader(&c.host, c.port, auth, c.network)
        .map_err(|e| format!("cannot reach the Zcash node for the clock check: {e:?}"))?;
    zebra
        .verify_network()
        .map_err(|e| format!("the Zcash node for the clock check is not on this network: {e:?}"))?;
    Ok(Some(zebra))
}

/// Fetch one path from the first mirror that serves it.
fn fetch(agent: &ureq::Agent, mirrors: &[String], rel: &str) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for m in mirrors {
        match agent.get(&format!("{m}/{rel}")).call() {
            Ok(r) => {
                let mut buf = Vec::new();
                // Bounded: a mirror is not trusted, and an unbounded read from
                // an untrusted source is a way to be shut down by one.
                let mut reader = std::io::Read::take(r.into_reader(), 64 << 20);
                std::io::Read::read_to_end(&mut reader, &mut buf)
                    .map_err(|e| e.to_string())?;
                return Ok(buf);
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(if last.is_empty() {
        "no mirror answered".into()
    } else {
        last
    })
}

/// Fetch one anchor's epoch and hand it to the verifier.
#[allow(clippy::too_many_arguments)]
fn verify_one(
    agent: &ureq::Agent,
    mirrors: &[String],
    chain: u32,
    e: &zynzapd::publish::IndexEntry,
    covered: std::ops::RangeInclusive<u64>,
    key: Option<&[u8; 32]>,
    vm: &mut ObjectVm,
    seq: &mut u64,
    zcash: Option<&Zcash>,
    clock: Option<&zyn_custody::zebra::Zebra>,
    clock_state: &mut zynzapd::object_verify::ClockState,
) -> Verdict {
    // The same layout the sequencer wrote: every covered epoch's journal sits
    // under the anchored epoch's directory. A replica reading a different path
    // would be reading a different chain.
    let dir = zynzapd::publish::rel_dir(chain, e.epoch);
    let mut epochs = Vec::new();
    for n in covered {
        let rel = format!("{dir}/intents/epoch-{n}.intents");
        let raw = match fetch(agent, mirrors, &rel) {
            Ok(b) => b,
            Err(why) => {
                return Verdict::Unavailable {
                    epoch: e.epoch,
                    why: format!("epoch {n}: {why}"),
                }
            }
        };
        match zynzapd::object_verify::open_journal(raw, &rel, chain, key) {
            Ok(plain) => epochs.push(plain),
            // Not a disagreement: the chain may be fine and this verifier is
            // not one of those allowed to read it.
            Err(why) => {
                return Verdict::Unavailable {
                    epoch: e.epoch,
                    why: format!("epoch {n}: {why}"),
                }
            }
        }
    }
    // With a Zcash node, every clock post the ledger accepted is held to it,
    // and a post it cannot check yet leaves this replica where it was.
    let verdict = match clock {
        Some(z) => zynzapd::object_verify::verify_anchor_clocked(&epochs, &e.root, vm, seq, z, clock_state),
        None => zynzapd::object_verify::verify_anchor(&epochs, &e.root, vm, seq),
    };
    match verdict {
        zynzapd::object_verify::Verdict::Verified { root } => {
            // The replay agrees. Now: does Zcash say this root existed when
            // the chain says it did?
            if let Some((scanner, zebra)) = zcash {
                match zynzapd::object_verify::anchor_on_zcash(scanner, zebra, chain, e, 12) {
                    zynzapd::object_verify::OnChain::Carried { height } => {
                        if height != e.height {
                            eprintln!(
                                "zyn-object-replica: epoch {} anchored at height {height}, index \
                                 says {} — a reorg moved it, which is not a disagreement",
                                e.epoch, e.height
                            );
                        }
                    }
                    zynzapd::object_verify::OnChain::Missing { why } => {
                        return Verdict::Disagrees {
                            epoch: e.epoch,
                            why,
                        }
                    }
                }
            }
            Verdict::Verified {
                epoch: e.epoch,
                root,
            }
        }
        zynzapd::object_verify::Verdict::Disagrees { why } => Verdict::Disagrees {
            epoch: e.epoch,
            why,
        },
        zynzapd::object_verify::Verdict::NotYet { why } => Verdict::Unavailable {
            epoch: e.epoch,
            why,
        },
    }
}

/// Unused today, kept because the map is what a Zcash check will key on.
#[allow(dead_code)]
fn by_txid(entries: &[zynzapd::publish::IndexEntry]) -> BTreeMap<&str, u64> {
    entries.iter().map(|e| (e.txid.as_str(), e.epoch)).collect()
}
