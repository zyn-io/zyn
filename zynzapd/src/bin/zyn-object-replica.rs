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
//!   ZYN_DA_KEY_FILE, ZYN_VAULT_FVK_FILE
//!                      the same, read from a file (what `zyn-verifier open-keys`
//!                      writes); set either form, not both
//!   ZYN_MAX_IO         the chain's I/O limit, part of its root (default 16, as the node)
//!   ZYN_REPLICA_DIR    keeps what it verified: the anchors (`chain-<id>.seen`),
//!                      the handoffs, and a copy of every verified bundle under
//!                      `da/` — what `zyn-standby promote` starts a sequencer
//!                      from                          (unset = memory only)
//!   ZYN_FENCE_KEYS     fence keys that sign sequencer handoffs (hex, comma-
//!                      separated); with them, an anchor past a handoff must be
//!                      signed by that term's sequencer (unset = terms not checked)
//!   ZYN_REPLICA_ATTEST_KEY      a key file (`zyn-standby keygen`): after every
//!                      pass that verified, sign the unpaid ZEC exits of the
//!                      newest verified anchor's state for the custodians
//!                      (CU-1 round 2); written to `<ZYN_REPLICA_DIR>/chain-<id>.exits.att`
//!   ZYN_REPLICA_ATTEST_MIRRORS  url|token,… to PUT that attestation to, as
//!                      `chain-<id>/attest/<key>.bin` (unset = local file only)
//!   ZYN_ZEC_ASSET      the ZEC asset id, as the node's (default XZEC)
//!   ZYN_FENCE_TERM     <term>:<handoff id>, the latest handoff, given here so
//!                      a mirror that lost or withholds it cannot roll this
//!                      replica back to an earlier term (`zyn-standby promote`
//!                      prints it)                    (unset = none)
//! ```
//!
//! # A second history
//!
//! Every anchor verified is remembered, and an index that later shows a
//! different root at one of those epochs — or skips one to go past it — is a
//! second history: the replica stops on it, as on any disagreement. With
//! fence keys it also follows the sequencer handoffs (§32.8): an anchor at an
//! epoch past a handoff that is not signed by that term's sequencer is the
//! retired sequencer still writing, and is refused.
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

/// `NAME_FILE` names a file holding `NAME`'s value, so a secret lives in a
/// file of its own (mode 600) rather than in an environment file or a
/// command line: what `zyn-verifier open-keys` writes. Setting both is
/// refused, so it is never unclear which one is in use.
fn secret_from_file(name: &str) -> Result<(), String> {
    let file_var = format!("{name}_FILE");
    let Some(path) = std::env::var(&file_var).ok().filter(|p| !p.is_empty()) else { return Ok(()) };
    if std::env::var(name).is_ok_and(|v| !v.is_empty()) {
        return Err(format!("{name} and {file_var} are both set; set one"));
    }
    let value = std::fs::read_to_string(&path).map_err(|e| format!("{file_var}: cannot read {path}: {e}"))?;
    let value = value.trim();
    if name == "ZYN_DA_KEY" {
        zynzapd::dacrypt::key_from_hex(value).map_err(|e| format!("{file_var} ({path}): {e}"))?;
    }
    // Single-threaded here, before anything else reads the environment.
    std::env::set_var(name, value);
    Ok(())
}

/// What the last completed pass established, beside the anchors it
/// remembers: `zyn-verifier attest` signs from this.
fn write_status(dir: &std::path::Path, chain: u32, through: u64, zcash: bool, terms: Option<u64>) -> Result<(), String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let text = format!(
        "through {through}\nzcash {}\nterms {}\nat {now}\n",
        if zcash { "yes" } else { "no" },
        terms.map(|t| t.to_string()).unwrap_or_else(|| "off".into())
    );
    write_file(&dir.join(format!("chain-{chain}.status")), text.as_bytes())
}

fn main() -> Result<(), String> {
    secret_from_file("ZYN_DA_KEY")?;
    secret_from_file("ZYN_VAULT_FVK")?;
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

    let mut follow = Follow::from_env(chain)?;
    let attest = Attest::from_env(chain, follow.dir.clone())?;
    let mut verified_through: u64 = 0;
    // Behind: a published epoch this replica cannot get or check, for this
    // long. A replica that quietly stops verifying is a replica that agrees
    // with everything.
    let mut behind = zynzapd::alert::Stall::new(env("ZYN_REPLICA_BEHIND_SECS", "900").parse().unwrap_or(900));
    loop {
        follow.latest = None;
        UNAVAILABLE.store(false, std::sync::atomic::Ordering::SeqCst);
        let result = pass(&agent, &mirrors, chain, verified_through, zcash.as_ref(), clock.as_ref(), &mut clock_state, &mut follow);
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
                if let Some(dir) = follow.dir.clone() {
                    if let Err(e) = write_status(&dir, chain, through, zcash.is_some(), follow.terms.as_ref().map(|t| t.current())) {
                        eprintln!("zyn-object-replica: cannot write its status: {e}");
                    }
                }
                if through > verified_through {
                    eprintln!(
                        "zyn-object-replica: chain {chain} verified through epoch {through}"
                    );
                    verified_through = through;
                }
                if let Some(a) = &attest {
                    a.publish(&agent, chain, &follow, zcash.is_some());
                }
            }
            // A disagreement attests nothing: the custodians' copy ages out
            // and every exit waits, which is the point.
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

/// What this replica keeps between passes (and, with `ZYN_REPLICA_DIR`,
/// between runs): the anchors it verified, the handoffs it accepted, and
/// where it copies verified bundles.
struct Follow {
    seen: zynzapd::standby::Seen,
    dir: Option<std::path::PathBuf>,
    terms: Option<zynzapd::standby::Terms>,
    /// The newest anchor verified in the last pass, and the leaves of the
    /// exits its state owes: what this replica attests.
    latest: Option<(u64, [u8; 32], [u8; 32], Vec<[u8; 32]>)>,
    /// The term this follower must hold (`ZYN_FENCE_TERM`), whatever the
    /// mirrors serve.
    pin: Option<zynzapd::standby::TermPin>,
}

impl Follow {
    fn from_env(chain: u32) -> Result<Follow, String> {
        let dir = std::env::var("ZYN_REPLICA_DIR").ok().filter(|d| !d.is_empty()).map(std::path::PathBuf::from);
        let keys = zynzapd::standby::parse_keys(&env("ZYN_FENCE_KEYS", "")).map_err(|e| format!("ZYN_FENCE_KEYS: {e}"))?;
        let seen = match &dir {
            Some(d) => {
                std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
                zynzapd::standby::Seen::load(&zynzapd::standby::Seen::path(d, chain))?
            }
            None => zynzapd::standby::Seen::default(),
        };
        let pin = zynzapd::standby::TermPin::from_env()?;
        if pin.is_some() && keys.is_empty() {
            return Err("ZYN_FENCE_TERM is set and ZYN_FENCE_KEYS is not: a pinned term cannot be checked without the fence keys".into());
        }
        let terms = if keys.is_empty() {
            eprintln!("zyn-object-replica: no ZYN_FENCE_KEYS — sequencer handoffs are not followed, so anchors are not checked for who published them");
            None
        } else {
            let mut t = zynzapd::standby::Terms::new(chain, keys);
            if let Some(d) = &dir {
                t.load_dir(&d.join("da").join(format!("chain-{chain}")).join("terms"))?;
            }
            eprintln!("zyn-object-replica: following sequencer handoffs; term {} held", t.current());
            Some(t)
        };
        if let Some(d) = &dir {
            eprintln!(
                "zyn-object-replica: keeping verified anchors and bundles in {} ({} anchor(s) remembered)",
                d.display(),
                seen.len()
            );
        }
        if let Some(p) = &pin {
            eprintln!("zyn-object-replica: ZYN_FENCE_TERM pins term {}; nothing is followed until that handoff is held", p.term);
        }
        Ok(Follow { seen, dir, terms, latest: None, pin })
    }

    fn cache_root(&self) -> Option<std::path::PathBuf> {
        self.dir.as_ref().map(|d| d.join("da"))
    }

    /// Remember a verified anchor and copy its files.
    fn keep(&mut self, chain: u32, e: &zynzapd::publish::IndexEntry, files: &[(String, Vec<u8>)], verified: &[zynzapd::publish::IndexEntry]) -> Result<(), String> {
        // The txid and height too: a later index that rewrites either is a
        // second history (review S-2).
        let new = self.seen.record_on(e.epoch, e.root, e.anchor_id, Some((&e.txid, e.height)))?;
        let Some(dir) = self.dir.clone() else { return Ok(()) };
        if new {
            self.seen.save(&zynzapd::standby::Seen::path(&dir, chain))?;
        }
        let root = dir.join("da");
        for (rel, bytes) in files {
            write_file(&root.join(rel), bytes)?;
        }
        // Never shorter than what was verified (review S-6): the kept index
        // is every anchor this replica holds, not this pass's view of a
        // mirror that may be behind.
        let kept = std::fs::read_to_string(root.join(zynzapd::publish::index_rel(chain))).map(|t| zynzapd::publish::parse_index(&t)).unwrap_or_default();
        let fallback: Vec<zynzapd::publish::IndexEntry> = verified.iter().cloned().chain(kept).collect();
        let index: String = self
            .seen
            .as_index(&fallback)
            .iter()
            .map(|v| format!("{} {} {} {} {}\n", v.epoch, hex(&v.root), hex(&v.anchor_id), v.txid, v.height))
            .collect();
        write_file(&root.join(zynzapd::publish::index_rel(chain)), index.as_bytes())
    }
}

fn zec_asset() -> [u8; 32] {
    std::env::var("ZYN_ZEC_ASSET")
        .ok()
        .and_then(|h| zynzapd::standby::unhex32(&h))
        .unwrap_or(swapvm::types::XZEC)
}

/// This replica's attestations for the custodians (CU-1 round 2).
struct Attest {
    key: ed25519_dalek::SigningKey,
    dir: Option<std::path::PathBuf>,
    mirrors: Vec<zynzapd::publish::Mirror>,
}

impl Attest {
    fn from_env(chain: u32, dir: Option<std::path::PathBuf>) -> Result<Option<Attest>, String> {
        let Some(path) = std::env::var("ZYN_REPLICA_ATTEST_KEY").ok().filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let key = zynzapd::standby::load_key_file(std::path::Path::new(&path)).map_err(|e| format!("ZYN_REPLICA_ATTEST_KEY: {e}"))?;
        let mirrors = zynzapd::publish::parse_mirrors(&env("ZYN_REPLICA_ATTEST_MIRRORS", ""));
        if dir.is_none() && mirrors.is_empty() {
            return Err("ZYN_REPLICA_ATTEST_KEY needs ZYN_REPLICA_DIR or ZYN_REPLICA_ATTEST_MIRRORS: somewhere to put the attestation".into());
        }
        eprintln!(
            "zyn-object-replica: attesting chain {chain}'s unpaid exits as replica {} (give this key to the custodians in ZYN_CUSTODY_REPLICA_KEYS)",
            hex(&key.verifying_key().to_bytes())
        );
        Ok(Some(Attest { key, dir, mirrors }))
    }

    fn publish(&self, agent: &ureq::Agent, chain: u32, follow: &Follow, zcash_checked: bool) {
        let Some((epoch, root, id, leaves)) = &follow.latest else { return };
        // Review S-6: never attest an older state than one already verified
        // (a mirror serving a shorter index). The last attestation ages out
        // instead, and the custodians refuse until this replica is current.
        if follow.seen.last().is_some_and(|top| top > *epoch) {
            eprintln!(
                "zyn-object-replica: not attesting epoch {epoch}: epoch {} was verified before and this pass did not reach it (a mirror behind?)",
                follow.seen.last().unwrap_or(0)
            );
            return;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let a = zyn_custody::exit_evidence::Attestation::sign(chain, *epoch, *root, *id, zcash_checked, now, leaves.clone(), &self.key).encode();
        // The leaves first: an attestation whose leaves are not yet beside it
        // proves nothing for a pass, while leaves without it are harmless.
        let l = zyn_custody::exit_evidence::Leaves::new(leaves.clone()).encode();
        if let Some(d) = &self.dir {
            if let Err(e) = write_file(&zynzapd::exit_attest::local_leaves_path(d, chain), &l).and_then(|_| write_file(&zynzapd::exit_attest::local_path(d, chain), &a)) {
                eprintln!("zyn-object-replica: attestation not written: {e}");
            }
        }
        let key = self.key.verifying_key().to_bytes();
        for m in &self.mirrors {
            for (rel, body, what) in [(zynzapd::exit_attest::leaves_rel(chain, &key), &l, "leaves"), (zynzapd::exit_attest::attest_rel(chain, &key), &a, "attestation")] {
                let mut req = agent.put(&format!("{}/{}", m.url, rel)).set("Content-Type", "application/octet-stream");
                if let Some(t) = &m.token {
                    req = req.set("Authorization", &format!("Bearer {t}"));
                }
                if let Err(e) = req.send_bytes(body) {
                    eprintln!("zyn-object-replica: {what} not published to {}: {e}", m.url);
                }
            }
        }
    }
}

fn write_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("no parent")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let tmp = parent.join(".replica.tmp");
    std::fs::write(&tmp, bytes)
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Set when a pass stopped at an epoch it could not fetch or check.
static UNAVAILABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[allow(clippy::too_many_arguments)]
fn pass(
    agent: &ureq::Agent,
    mirrors: &[String],
    chain: u32,
    from: u64,
    zcash: Option<&Zcash>,
    clock: Option<&zyn_custody::zebra::Zebra>,
    clock_state: &mut zynzapd::object_verify::ClockState,
    follow: &mut Follow,
) -> Result<u64, String> {
    // Handoffs first: whose anchors to accept is decided before any anchor.
    if let Some(terms) = follow.terms.as_mut() {
        let new = zynzapd::standby::fetch_handoffs(agent, mirrors, terms)
            .map_err(|e| format!("chain {chain} rejected: {e}"))?;
        for h in new {
            eprintln!(
                "zyn-object-replica: term {} — sequencer {} from epoch {} (base root {})",
                h.term,
                hex(&h.sequencer),
                h.from_epoch,
                hex(&h.base_root)
            );
            if let Some(root) = follow.cache_root() {
                write_file(&root.join(zynzapd::standby::terms_rel(chain, h.term)), &h.encode())?;
            }
        }
    }
    if let (Some(pin), Some(terms)) = (follow.pin.as_ref(), follow.terms.as_ref()) {
        pin.check(terms).map_err(|e| {
            eprintln!("zyn-object-replica: {e}");
            format!("chain {chain} rejected: {e}")
        })?;
    }
    let index = fetch(agent, mirrors, &zynzapd::publish::index_rel(chain))
        .map_err(|e| format!("cannot read the index: {e}"))?;
    let entries = zynzapd::publish::parse_index(
        &String::from_utf8(index).map_err(|_| "the index is not text".to_string())?,
    );
    if entries.is_empty() {
        return Ok(from);
    }
    // Before anything is replayed: does this index keep what was verified?
    if let Err(why) = follow.seen.check_index(&entries) {
        eprintln!("zyn-object-replica: DISAGREES: {why}");
        return Err(format!("chain {chain} rejected: a second history"));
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
    let mut prev_root = [0u8; 32];
    let mut verified: Vec<zynzapd::publish::IndexEntry> = Vec::new();
    for e in &entries {
        if e.epoch < next_epoch {
            eprintln!("zyn-object-replica: DISAGREES at epoch {}: the index is not in epoch order", e.epoch);
            return Err(format!("chain {chain} rejected at epoch {}", e.epoch));
        }
        let covered = next_epoch..=e.epoch;
        next_epoch = e.epoch.saturating_add(1);
        let cache = follow.dir.is_some();
        let kept = follow.cache_root().filter(|_| follow.seen.get(e.epoch) == Some(&(e.root, e.anchor_id)));
        let (verdict, files) = verify_one(agent, mirrors, chain, e, covered, key.as_ref(), &mut vm, &mut seq, zcash, clock, clock_state, follow.terms.as_ref(), prev_root, cache, kept.as_deref());
        match verdict {
            Verdict::Verified { epoch, root } => {
                through = epoch;
                prev_root = root;
                follow.latest = Some((epoch, root, e.anchor_id, zynzapd::exit_attest::leaves(chain, &vm.exits, &zec_asset())));
                verified.push(e.clone());
                if let Err(why) = follow.keep(chain, e, &files, &verified) {
                    eprintln!("zyn-object-replica: DISAGREES at epoch {epoch}: {why}");
                    return Err(format!("chain {chain} rejected at epoch {epoch}"));
                }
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

/// Fetch one path, or `None` when no mirror holds it.
fn fetch_optional(agent: &ureq::Agent, mirrors: &[String], rel: &str) -> Result<Option<Vec<u8>>, String> {
    let mut last = String::new();
    for m in mirrors {
        match agent.get(&format!("{m}/{rel}")).call() {
            Ok(r) => {
                let mut buf = Vec::new();
                let mut reader = std::io::Read::take(r.into_reader(), 1 << 20);
                std::io::Read::read_to_end(&mut reader, &mut buf).map_err(|e| e.to_string())?;
                return Ok(Some(buf));
            }
            Err(ureq::Error::Status(404, _)) => {}
            Err(e) => last = e.to_string(),
        }
    }
    if last.is_empty() {
        Ok(None)
    } else {
        Err(last)
    }
}

/// Fetch one anchor's epoch and hand it to the verifier. Returns the files
/// it verified, as fetched, for a replica that keeps them.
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
    terms: Option<&zynzapd::standby::Terms>,
    prev_root: [u8; 32],
    keep: bool,
    kept: Option<&std::path::Path>,
) -> (Verdict, Vec<(String, Vec<u8>)>) {
    let mut files = Vec::new();
    // What this replica already verified it reads from its own copy: a
    // mirror can be overwritten by anyone holding its token, and a verified
    // bundle does not change (32.7: replicas re-serve what they verified).
    let fetch = |agent: &ureq::Agent, mirrors: &[String], rel: &str| -> Result<Vec<u8>, String> {
        if let Some(b) = kept.and_then(|k| std::fs::read(k.join(rel)).ok()) {
            return Ok(b);
        }
        fetch(agent, mirrors, rel)
    };
    let fetch_optional = |agent: &ureq::Agent, mirrors: &[String], rel: &str| -> Result<Option<Vec<u8>>, String> {
        if let Some(b) = kept.and_then(|k| std::fs::read(k.join(rel)).ok()) {
            return Ok(Some(b));
        }
        fetch_optional(agent, mirrors, rel)
    };
    let unavailable = |why: String| (Verdict::Unavailable { epoch: e.epoch, why }, Vec::new());
    let disagrees = |why: String| (Verdict::Disagrees { epoch: e.epoch, why }, Vec::new());
    // The same layout the sequencer wrote: every covered epoch's journal sits
    // under the anchored epoch's directory. A replica reading a different path
    // would be reading a different chain.
    let dir = zynzapd::publish::rel_dir(chain, e.epoch);
    // The anchor itself: what the index line claims must be what the file
    // hashes to, or the bundle is not the one the index (and Zcash) names.
    let a_rel = format!("{dir}/anchor.bin");
    let a_bytes = match fetch(agent, mirrors, &a_rel) {
        Ok(b) => b,
        Err(why) => return unavailable(format!("anchor.bin: {why}")),
    };
    match zyn::anchor::Anchor::decode(&a_bytes) {
        Some(a) if a.id() == e.anchor_id && a.checkpoint.state_root == e.root && a.checkpoint.epoch == e.epoch && a.checkpoint.chain_id == chain => {}
        Some(_) => return disagrees("anchor.bin is not the anchor the index lists".into()),
        None => return disagrees("anchor.bin does not decode".into()),
    }
    files.push((a_rel, a_bytes));
    // Who published it: past a handoff, the term in force must have signed.
    let s_rel = zynzapd::standby::term_sig_rel(chain, e.epoch);
    let sig_bytes = match fetch_optional(agent, mirrors, &s_rel) {
        Ok(b) => b,
        Err(why) => return unavailable(format!("sequencer.bin: {why}")),
    };
    if let Some(terms) = terms {
        let sig = match sig_bytes.as_deref().map(zynzapd::standby::TermSig::decode) {
            Some(None) => return disagrees("sequencer.bin does not decode".into()),
            Some(Some(s)) => Some(s),
            None => None,
        };
        if let Err(why) = terms.check_anchor(e.epoch, &e.anchor_id, sig.as_ref()) {
            return disagrees(why);
        }
    }
    if let Some(b) = sig_bytes {
        files.push((s_rel, b));
    }
    if keep {
        for name in ["certificate.bin", "published.bin"] {
            let rel = format!("{dir}/{name}");
            match fetch(agent, mirrors, &rel) {
                Ok(b) => files.push((rel, b)),
                Err(why) => return unavailable(format!("{name}: {why}")),
            }
        }
    }
    let first = *covered.start();
    let mut epochs = Vec::new();
    for n in covered {
        let rel = format!("{dir}/intents/epoch-{n}.intents");
        let raw = match fetch(agent, mirrors, &rel) {
            Ok(b) => b,
            Err(why) => return unavailable(format!("epoch {n}: {why}")),
        };
        match zynzapd::object_verify::open_journal(raw.clone(), &rel, chain, key) {
            Ok(plain) => epochs.push(plain),
            // Not a disagreement: the chain may be fine and this verifier is
            // not one of those allowed to read it.
            Err(why) => return unavailable(format!("epoch {n}: {why}")),
        }
        files.push((rel, raw));
    }
    // A handoff's base inside this range is a root the replay must pass
    // through on its way: the new term continues from exactly that state, or
    // it continues from a history this replica never had.
    let mut stops: Vec<(usize, [u8; 32], u64, u64)> = Vec::new();
    if let Some(terms) = terms {
        for h in terms.handoffs() {
            let Some(base) = h.from_epoch.checked_sub(1) else { continue };
            if base < first || base > e.epoch {
                continue;
            }
            // The last anchor at or before the base is what the new term's
            // first anchor continues: this one, or the one before it.
            let anchored = if base == e.epoch { e.root } else { prev_root };
            if h.anchor_root != anchored {
                return disagrees(format!("term {} says the last anchor before it is root {}, and this history has {}", h.term, hex(&h.anchor_root), hex(&anchored)));
            }
            stops.push(((base - first) as usize, h.base_root, h.base_seq, h.term));
        }
        stops.sort();
    }
    let run = |slice: &[Vec<u8>], expected: &[u8; 32], vm: &mut ObjectVm, seq: &mut u64, clock_state: &mut zynzapd::object_verify::ClockState| match clock {
        Some(z) => zynzapd::object_verify::verify_anchor_clocked(slice, expected, vm, seq, z, clock_state),
        None => zynzapd::object_verify::verify_anchor(slice, expected, vm, seq),
    };
    // `(index reached, root there, seq there)`: where the replay stands.
    let mut start = 0usize;
    let mut reached: Option<([u8; 32], u64)> = None;
    let mut at_end: Vec<([u8; 32], u64, u64)> = Vec::new();
    for (at, base_root, base_seq, term) in stops {
        if at + 1 == epochs.len() {
            // The base is the anchored epoch: checked once the replay is there.
            at_end.push((base_root, base_seq, term));
            continue;
        }
        if at + 1 == start {
            // A second handoff from the same base.
            if reached != Some((base_root, base_seq)) {
                return disagrees(format!("term {term} continues from root {} seq {base_seq}, which this replay did not reach", hex(&base_root)));
            }
            continue;
        }
        match run(&epochs[start..=at], &base_root, vm, seq, clock_state) {
            zynzapd::object_verify::Verdict::Verified { .. } => start = at + 1,
            zynzapd::object_verify::Verdict::Disagrees { why } => return disagrees(format!("term {term}'s base: {why}")),
            zynzapd::object_verify::Verdict::NotYet { why } => return unavailable(why),
        }
        if *seq != base_seq {
            return disagrees(format!("term {term} continues from seq {base_seq}, and the replay is at {}", *seq));
        }
        reached = Some((base_root, base_seq));
    }
    // With a Zcash node, every clock post the ledger accepted is held to it,
    // and a post it cannot check yet leaves this replica where it was.
    let verdict = run(&epochs[start..], &e.root, vm, seq, clock_state);
    match verdict {
        zynzapd::object_verify::Verdict::Verified { root } => {
            for (base_root, base_seq, term) in at_end {
                if base_root != root || base_seq != *seq {
                    return disagrees(format!(
                        "term {term} continues from root {} seq {base_seq} at epoch {}, and the anchor there is root {} seq {}",
                        hex(&base_root),
                        e.epoch,
                        hex(&root),
                        *seq
                    ));
                }
            }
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
                    zynzapd::object_verify::OnChain::Missing { why } => return disagrees(why),
                }
            }
            (Verdict::Verified { epoch: e.epoch, root }, files)
        }
        zynzapd::object_verify::Verdict::Disagrees { why } => disagrees(why),
        zynzapd::object_verify::Verdict::NotYet { why } => unavailable(why),
    }
}

/// Unused today, kept because the map is what a Zcash check will key on.
#[allow(dead_code)]
fn by_txid(entries: &[zynzapd::publish::IndexEntry]) -> BTreeMap<&str, u64> {
    entries.iter().map(|e| (e.txid.as_str(), e.epoch)).collect()
}
