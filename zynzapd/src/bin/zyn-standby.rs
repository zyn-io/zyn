//! `zyn-standby` — promote a caught-up replica to sequencer (rung 3, §32.8).
//!
//! ```text
//!   zyn-standby keygen <file>   a new Ed25519 key file (0600); prints its public half
//!   zyn-standby pubkey <file>   the public half of a key file
//!   zyn-standby terms           the handoffs the mirrors serve, verified
//!   zyn-standby plan            what a promotion would do; writes nothing
//!   zyn-standby promote         do it: sign the handoff, write the data directory,
//!                               publish the handoff to every mirror
//!   zyn-standby publish         publish a promoted data directory's handoffs again
//!                               and start its lease wait (after a failed publish)
//!   zyn-standby check-mirrors   every mirror refuses the retired sequencer's token
//!                               and takes the new one (promote and publish run it)
//!   zyn-standby check-notes     restored vault note trees (ZYN_VAULT_NOTES) against
//!                               a Zcash node's roots: resume from them, or not
//!
//!   ZYN_CHAIN_ID          the chain                                   (required)
//!   ZYN_REPLICA_DIR       the replica's ZYN_REPLICA_DIR: its verified anchors,
//!                         handoffs and bundles                        (plan, promote)
//!   ZYN_DATA_DIR          the new sequencer's data directory; must not hold the
//!                         chain yet                                   (promote, publish)
//!   ZYN_DA_KEY            opens sealed journals                       (if sealed)
//!   ZYN_FENCE_KEYS        fence public keys, hex, comma-separated     (required)
//!   ZYN_FENCE_KEY         the fence key FILE that signs the handoff   (promote)
//!   ZYN_SEQUENCER_KEY     the new sequencer's key FILE                (promote)
//!   ZYN_DA_MIRRORS        url|token,… the handoff is published to and read from,
//!                         with the NEW tokens
//!   ZYN_DA_MIRRORS_RETIRED url|token,… every mirror the old sequencer wrote to,
//!                         with the tokens it held: each must now refuse them (promote)
//!   ZYN_FENCE_TERM        <term>:<handoff id>, the latest term followers are
//!                         configured with: must be held before anything is planned
//!   ZYN_FENCE_MAX_LEASE_SECS  the longest lease any node may hold; what a
//!                         promotion waits out (600; fixed on 26460)
//!   ZYN_FENCE_MARGIN_SECS added to the lease before the first seal    (30)
//!   ZYN_EXTRA_JOURNAL     a journal/chain-<id> directory recovered from the old
//!                         sequencer: its sealed epochs past the last anchor are
//!                         adopted                                     (none)
//!   ZYN_MAX_IO            the chain's I/O limit                       (16)
//!   ZYN_VAULT_FVK, ZYN_ZEBRA_HOST, ZYN_ZEBRA_PORT, ZYN_ZEBRA_USER, ZYN_ZEBRA_PASSWORD,
//!   ZYN_NETWORK           a Zcash node and the vault's viewing key: scan from the
//!                         last anchor for vault sends this history does not explain
//!   ZYN_VAULT_NOTES       the directory holding the vault's note trees
//!                         (notes-<chain>-orchard.tree, notes-<chain>-ironwood.tree,
//!                         from a node's data directory or the backup): a spend of
//!                         a vault note is found by its nullifier, change or not
//!   ZYN_STANDBY_SKIP_ZCASH_CHECK=yes   promote without that scan (refused on 26460)
//! ```
//!
//! Plan and promote replay every anchored epoch from genesis, exactly as a
//! replica does, before writing anything: a promotion that trusted the
//! replica's copy would be trusting the conclusion it is meant to re-derive.

use std::path::{Path, PathBuf};

use zynzapd::standby::{self, hex, Terms};

fn env(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

fn need(name: &str) -> Result<String, String> {
    std::env::var(name).ok().filter(|v| !v.is_empty()).ok_or_else(|| format!("{name} is required"))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        Some("keygen") => args.get(1).ok_or("keygen <file>".to_string()).and_then(|f| {
            standby::write_key_file(Path::new(f)).map(|pk| println!("{}", hex(&pk)))
        }),
        Some("pubkey") => args.get(1).ok_or("pubkey <file>".to_string()).and_then(|f| {
            standby::load_key_file(Path::new(f)).map(|k| println!("{}", hex(&k.verifying_key().to_bytes())))
        }),
        Some("terms") => terms_cmd(),
        Some("plan") => plan().map(|p| p.print(false)),
        Some("promote") => promote(),
        Some("publish") => publish_cmd(),
        Some("check-mirrors") => check_mirrors().map(|s| println!("{s}")),
        Some("check-notes") => check_notes().map(|s| println!("{s}")),
        _ => Err("usage: zyn-standby keygen <file> | pubkey <file> | terms | plan | promote | publish | check-mirrors | check-notes".into()),
    };
    if let Err(e) = r {
        eprintln!("zyn-standby: {e}");
        std::process::exit(1);
    }
}

fn chain() -> Result<u32, String> {
    need("ZYN_CHAIN_ID")?.parse().map_err(|_| "ZYN_CHAIN_ID is not a chain id".into())
}

fn mirrors() -> Vec<zynzapd::publish::Mirror> {
    zynzapd::publish::parse_mirrors(&env("ZYN_DA_MIRRORS", ""))
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(15)).build()
}

/// The handoffs the replica holds, then any later ones the mirrors serve.
fn load_terms(chain: u32, replica: Option<&Path>) -> Result<Terms, String> {
    let keys = standby::parse_keys(&need("ZYN_FENCE_KEYS")?)?;
    let mut terms = Terms::new(chain, keys);
    if let Some(r) = replica {
        terms.load_dir(&r.join("da").join(format!("chain-{chain}")).join("terms"))?;
    }
    let urls: Vec<String> = mirrors().into_iter().map(|m| m.url).collect();
    if !urls.is_empty() {
        let new = standby::fetch_handoffs(&agent(), &urls, &mut terms)?;
        if !new.is_empty() {
            eprintln!("zyn-standby: the mirrors hold {} handoff(s) the replica has not followed yet", new.len());
        }
    }
    // A mirror that lost the latest handoff must not make this look like an
    // earlier term: a promotion from there would sign a second successor.
    if let Some(pin) = standby::TermPin::from_env()? {
        pin.check(&terms)?;
    }
    Ok(terms)
}

/// Every mirror the retired sequencer wrote to must now refuse its token and
/// take the new one. A token the old box held can otherwise overwrite the
/// index, or anything else not written once, after the handoff.
fn check_mirrors() -> Result<String, String> {
    let new = mirrors();
    let retired = zynzapd::publish::parse_mirrors(&need("ZYN_DA_MIRRORS_RETIRED").map_err(|_| {
        "ZYN_DA_MIRRORS_RETIRED is required: url|token for every mirror the old sequencer wrote to, with the token it held, so each can be shown to refuse it".to_string()
    })?);
    let a = agent();
    // The probe is an empty file at a path a mirror treats as confidential:
    // a strict mirror checks the token first and then refuses the body (422),
    // so the probe tells whether the token is taken and writes nothing.
    let takes = |code: u16| (200..300).contains(&code) || code == 422;
    let probe = |url: &str, token: &str| -> Result<u16, String> {
        let r = a
            .put(&format!("{url}/probe/zyn-standby-token-check"))
            .set("Authorization", &format!("Bearer {token}"))
            .send_bytes(b"");
        match r {
            Ok(r) => Ok(r.status()),
            Err(ureq::Error::Status(code, _)) => Ok(code),
            Err(e) => Err(format!("{url} unreachable: {e}")),
        }
    };
    let mut lines = Vec::new();
    for m in &new {
        let t = m.token.as_deref().ok_or_else(|| format!("{} in ZYN_DA_MIRRORS has no |token", m.url))?;
        let code = probe(&m.url, t)?;
        if !takes(code) {
            return Err(format!("{} refuses the new token (HTTP {code}): the handoff could not be published there", m.url));
        }
    }
    for old in &retired {
        let Some(old_token) = old.token.as_deref() else {
            return Err(format!("{} in ZYN_DA_MIRRORS_RETIRED has no |token", old.url));
        };
        let Some(m) = new.iter().find(|m| m.url == old.url) else {
            return Err(format!("{} is a mirror the old sequencer wrote to, and ZYN_DA_MIRRORS does not include it: the handoff must reach it", old.url));
        };
        if m.token.as_deref() == Some(old_token) {
            return Err(format!("{}: the token in ZYN_DA_MIRRORS is the retired one. Rotate it on the mirror first", old.url));
        }
        match probe(&old.url, old_token)? {
            401 | 403 | 405 => lines.push(format!("  {}: refuses the retired token, takes the new one", old.url)),
            code if !takes(code) => return Err(format!("{} answered the retired token with HTTP {code}; cannot tell whether it is refused", old.url)),
            code => {
                return Err(format!(
                    "{} still accepts the retired sequencer's token (HTTP {code}). Rotate ZYN_MIRROR_TOKEN on that mirror and restart it",
                    old.url
                ))
            }
        }
    }
    if retired.is_empty() {
        return Err("ZYN_DA_MIRRORS_RETIRED lists no mirror".into());
    }
    Ok(format!("mirror tokens rotated on {} mirror(s):\n{}", retired.len(), lines.join("\n")))
}

fn terms_cmd() -> Result<(), String> {
    let chain = chain()?;
    let terms = load_terms(chain, None)?;
    if terms.current() == 0 {
        println!("term 0: no handoff on the mirrors");
    }
    for h in terms.handoffs() {
        println!(
            "term {} from epoch {}: sequencer {}, base root {} seq {}, signed by {}",
            h.term,
            h.from_epoch,
            hex(&h.sequencer),
            hex(&h.base_root),
            h.base_seq,
            hex(&h.signer)
        );
    }
    if let Some(h) = terms.handoffs().last() {
        println!("{}={}", standby::TERM_PIN_ENV, standby::TermPin::of(h).render());
    }
    Ok(())
}

struct Plan {
    chain: u32,
    terms: Terms,
    bundles: Vec<standby::Bundled>,
    rebuilt: standby::Rebuilt,
    adopted: usize,
    dropped: Option<String>,
    zcash: String,
    sequencer: Option<[u8; 32]>,
    /// Exit payments found on Zcash that the rebuilt state still owes: the
    /// new node follows them instead of paying again (review S-1).
    paid: Vec<zynzapd::object_exit::InFlight>,
    /// The last anchor's height on this host's Zebra, when checked.
    anchor_height: Option<u64>,
}

impl Plan {
    fn print(&self, writing: bool) {
        let last = self.bundles.last().map(|b| &b.entry);
        println!("chain {}", self.chain);
        println!("  current term          {}", self.terms.current());
        match last {
            Some(e) => println!("  last anchor           epoch {} root {} txid {} height {}", e.epoch, hex(&e.root), e.txid, e.height),
            None => println!("  last anchor           none"),
        }
        println!("  anchors replayed      {} (every root reproduced from genesis)", self.bundles.len());
        println!("  adopted past anchor   {} sealed epoch(s) from ZYN_EXTRA_JOURNAL", self.adopted);
        if let Some(d) = &self.dropped {
            println!("  NOT adopted           {d}");
        }
        println!(
            "  base                  epoch {} root {} seq {}",
            self.rebuilt.base.epoch,
            hex(&self.rebuilt.base.state_root),
            self.rebuilt.base.seq
        );
        println!("  new term              {} from epoch {}", self.terms.current() + 1, self.rebuilt.base.epoch + 1);
        match self.sequencer {
            Some(k) => println!("  new sequencer key     {}", hex(&k)),
            None => println!("  new sequencer key     (ZYN_SEQUENCER_KEY not set)"),
        }
        println!("  zcash check           {}", self.zcash);
        if !writing {
            println!("DRY RUN: nothing was written or published. `zyn-standby promote` does it.");
        }
    }
}

/// `executing`: a promotion, not a dry run. The custody rotation's height is
/// then required on mainnet.
fn plan_for(executing: bool) -> Result<Plan, String> {
    let chain = chain()?;
    let replica = PathBuf::from(need("ZYN_REPLICA_DIR")?);
    let key = match std::env::var("ZYN_DA_KEY").ok().filter(|k| !k.is_empty()) {
        Some(k) => Some(zynzapd::dacrypt::key_from_hex(&k)?),
        None => None,
    };
    let max_io: u32 = env("ZYN_MAX_IO", &zynzapd::object_verify::DEFAULT_MAX_IO.to_string()).parse().map_err(|_| "ZYN_MAX_IO")?;
    let terms = load_terms(chain, Some(&replica))?;
    let bundles = standby::read_da_root(&replica.join("da"), chain, key.as_ref())?;
    // Review S-6: the kept index must reach what the replica verified. A
    // shorter one is a mirror that was behind (or truncated): promoting from
    // it would re-sequence anchored epochs.
    let seen = standby::Seen::load(&standby::Seen::path(&replica, chain))?;
    if let Some(top) = seen.last() {
        let kept = bundles.last().map(|b| b.entry.epoch);
        if kept != Some(top) {
            return Err(format!(
                "the replica verified through epoch {top}, and its kept index ends at {}: refusing to promote from a shorter history",
                kept.map(|e| e.to_string()).unwrap_or_else(|| "nothing".into())
            ));
        }
    }
    let next = bundles.last().map(|b| b.entry.epoch + 1).unwrap_or(0);
    let (extra, dropped) = match std::env::var("ZYN_EXTRA_JOURNAL").ok().filter(|d| !d.is_empty()) {
        Some(d) => standby::read_extra_journal(Path::new(&d), chain, next)?,
        None => (Vec::new(), None),
    };
    let rebuilt = standby::rebuild(chain, max_io, &bundles, &extra, &terms)?;
    let (zcash, paid, anchor_height) = zcash_check(chain, &bundles, &rebuilt, executing)?;
    let sequencer = match std::env::var("ZYN_SEQUENCER_KEY").ok().filter(|p| !p.is_empty()) {
        Some(p) => Some(standby::load_key_file(Path::new(&p))?.verifying_key().to_bytes()),
        None => None,
    };
    if let Some(k) = sequencer {
        if terms.handoffs().iter().any(|h| h.sequencer == k) {
            return Err(format!("ZYN_SEQUENCER_KEY ({}) already sequenced a term; every term gets a new key", hex(&k)));
        }
    }
    Ok(Plan { chain, terms, bundles, rebuilt, adopted: extra.len(), dropped, zcash, sequencer, paid, anchor_height })
}

fn plan() -> Result<Plan, String> {
    plan_for(false)
}

/// The height at which an anchor's transaction is mined, from this host's
/// own Zebra, after checking that the transaction is the vault's and carries
/// that anchor's memo (review S-2: the index's txid and height are a file
/// anyone with a mirror token can rewrite).
fn anchor_height(zebra: &zyn_custody::zebra::Zebra, keys: &zyn_custody::shielded::VaultKeys, chain: u32, b: &standby::Bundled) -> Result<u64, String> {
    let txid = b.entry.txid.to_ascii_lowercase();
    let mut internal = standby::unhex32(&txid).ok_or_else(|| format!("the index's txid for epoch {} is not 32 hex bytes", b.entry.epoch))?;
    internal.reverse();
    let height = match zebra.transaction_height(&txid).map_err(|e| format!("looking up {txid}: {e:?}"))? {
        Some(Some(h)) if h > 0 => h,
        _ => return Err(format!("the anchor for epoch {} names transaction {txid}, which this Zcash node has not mined", b.entry.epoch)),
    };
    let raw = zebra.raw_transaction_bytes(&txid).map_err(|e| format!("fetching {txid}: {e:?}"))?;
    let view = standby::TxView::parse(keys, &raw, internal, height)?;
    if !view.by_vault || !view.anchors.contains(&(chain, b.anchor.checkpoint.epoch, b.anchor.id())) {
        return Err(format!(
            "transaction {txid}, which the index gives for epoch {}, does not carry that anchor from the vault: the index was rewritten",
            b.entry.epoch
        ));
    }
    Ok(height)
}

/// Scan Zcash for vault sends this history does not explain, from before the
/// oldest exit the rebuilt state still owes (or the last anchor, if earlier).
/// Refuses on any; returns the exit payments it found to follow.
type Checked = (String, Vec<zynzapd::object_exit::InFlight>, Option<u64>);

fn zcash_check(chain: u32, bundles: &[standby::Bundled], rebuilt: &standby::Rebuilt, executing: bool) -> Result<Checked, String> {
    let Some(fvk_hex) = std::env::var("ZYN_VAULT_FVK").ok().filter(|v| !v.is_empty()) else {
        if chain == 26460 {
            return Err("chain 26460: the Zcash check is required (ZYN_VAULT_FVK and ZYN_ZEBRA_HOST) — a vault send the standby does not know is an exit it pays twice".into());
        }
        if env("ZYN_STANDBY_SKIP_ZCASH_CHECK", "") == "yes" {
            return Ok(("SKIPPED (ZYN_STANDBY_SKIP_ZCASH_CHECK=yes)".into(), Vec::new(), None));
        }
        return Err("no ZYN_VAULT_FVK: cannot check Zcash for vault sends past the last anchor (ZYN_STANDBY_SKIP_ZCASH_CHECK=yes for a devnet)".into());
    };
    let birth: u64 = env("ZYN_BRIDGE_FROM_HEIGHT", "0").parse().unwrap_or(0);
    let bytes: Vec<u8> = (0..fvk_hex.len() / 2)
        .map(|i| u8::from_str_radix(fvk_hex.get(i * 2..i * 2 + 2).unwrap_or("zz"), 16).ok())
        .collect::<Option<Vec<u8>>>()
        .ok_or("ZYN_VAULT_FVK is not hex")?;
    let fvk = orchard::keys::FullViewingKey::from_bytes(&bytes.try_into().map_err(|_| "ZYN_VAULT_FVK is not 96 bytes")?)
        .ok_or("ZYN_VAULT_FVK is not a viewing key")?;
    let keys = zyn_custody::shielded::VaultKeys::from_full_viewing_key(fvk.clone());
    use zyn_custody::zebra::{Network, Zebra};
    let network = if chain == 26460 || matches!(env("ZYN_NETWORK", "testnet").as_str(), "mainnet" | "main") { Network::Mainnet } else { Network::Testnet };
    let port: u16 = env("ZYN_ZEBRA_PORT", if network == Network::Mainnet { "8232" } else { "18232" }).parse().map_err(|_| "ZYN_ZEBRA_PORT")?;
    let auth = match (std::env::var("ZYN_ZEBRA_USER"), std::env::var("ZYN_ZEBRA_PASSWORD")) {
        (Ok(u), Ok(p)) => Some((u, p)),
        _ => None,
    };
    let zebra = Zebra::connect_reader(&env("ZYN_ZEBRA_HOST", "127.0.0.1"), port, auth.as_ref().map(|(u, p)| (u.as_str(), p.as_str())), network)
        .map_err(|e| format!("the Zcash node: {e:?}"))?;
    zebra.verify_network().map_err(|e| format!("the Zcash node is not on this network: {e:?}"))?;
    let tip = zebra.block_count().map_err(|e| format!("the Zcash tip: {e:?}"))?;
    // Review S-5: a payment or anchor the old box broadcast just before the
    // custody rotation can still be mined until its expiry. The scan waits
    // until none can.
    let confirmations: u64 = env("ZYN_CONFIRMATIONS", "6").parse().map_err(|_| "ZYN_CONFIRMATIONS")?;
    let expiry = u64::from(zyn_custody::payout::EXPIRY_DELTA.max(zyn_custody::payout::EXPIRY_DELTA_NU7));
    match std::env::var("ZYN_STANDBY_ROTATED_AT").ok().filter(|v| !v.is_empty()) {
        Some(h) => {
            let rotated: u64 = h.trim().parse().map_err(|_| "ZYN_STANDBY_ROTATED_AT must be a Zcash height")?;
            let ready = rotated + expiry + confirmations;
            if tip < ready {
                return Err(format!(
                    "the custody rotation finished at height {rotated}; a transaction the old sequencer signed before it can land until {}. Run again at height {ready} or later (now {tip})",
                    rotated + expiry
                ));
            }
        }
        None if executing && chain == 26460 => {
            return Err("ZYN_STANDBY_ROTATED_AT (the Zcash height at which the custody rotation finished) is required to promote on 26460: the scan must wait until nothing the old sequencer signed can still land".into())
        }
        None => {}
    }
    // Heights from this host's Zebra, never the index (review S-2).
    let last = bundles.last().map(|b| anchor_height(&zebra, &keys, chain, b)).transpose()?;
    // Review S-1: an exit can be paid from the anchor before it was
    // recorded on (blind or observe mode pays before attesting). Start no
    // later than that anchor for the oldest exit still owed.
    let oldest_owed = rebuilt.vm.exits.iter().filter(|e| e.paid_by.is_none()).map(|e| e.since_epoch).min();
    let owed_from = match oldest_owed {
        None => None,
        Some(since) => match bundles.iter().rev().find(|b| b.anchor.checkpoint.epoch < since) {
            Some(b) => Some(anchor_height(&zebra, &keys, chain, b)?),
            None => Some(birth),
        },
    };
    let from = [last, owed_from].into_iter().flatten().min().unwrap_or(birth);
    let max: u64 = env("ZYN_STANDBY_SCAN_MAX", "20000").parse().unwrap_or(20000);
    if tip.saturating_sub(from) > max {
        return Err(format!("{} blocks to scan from {from} (the last anchor, or the anchor before the oldest exit still owed); more than ZYN_STANDBY_SCAN_MAX ({max})", tip - from));
    }
    let mut scan = vault_notes(chain, fvk.clone())?;
    let synced = scan.synced_to().ok_or("the vault note trees have no synced height")?;
    // From the last anchor, or from where the trees stop if that is earlier:
    // a note paid in between must be seen to be recognised when it is spent.
    let from = from.min(synced.saturating_add(1));
    if tip.saturating_sub(from) > max {
        return Err(format!("{} blocks to scan from {from}; more than ZYN_STANDBY_SCAN_MAX ({max}). Use newer note trees", tip - from));
    }
    scan.scan(&keys, from, tip, |h| zebra.block_transactions(h).map_err(|e| format!("{e:?}")))
        .map_err(|e| format!("the Zcash check stops: {e}. A transaction that cannot be read could be a vault spend, so nothing is promoted"))?;
    // Review S-5: nothing in the mempool spends the vault.
    let pool = zebra.mempool_txids().map_err(|e| format!("the mempool: {e:?}"))?;
    for t in &pool {
        let Ok(raw) = zebra.raw_transaction_bytes(t) else { continue };
        let mut internal = standby::unhex32(t).ok_or("a mempool txid is not 32 hex bytes")?;
        internal.reverse();
        let view = standby::TxView::parse(&keys, &raw, internal, tip + 1)?;
        if scan.spends_vault(&view) || view.by_vault {
            return Err(format!("the mempool holds {t}, which spends the vault: wait until it is mined or expires, then run again"));
        }
    }
    let sends = scan.sends.clone();
    let bad = standby::unexplained_sends(chain, &sends, bundles);
    if !bad.is_empty() {
        return Err(format!(
            "Zcash holds vault sends this history does not explain — promoting would pay them again. Recover the old sequencer's journal (ZYN_EXTRA_JOURNAL) or reconcile by hand:\n  {}",
            bad.join("\n  ")
        ));
    }
    let owed: std::collections::BTreeSet<u32> =
        rebuilt.vm.exits.iter().enumerate().filter(|(_, e)| e.paid_by.is_none()).map(|(i, _)| i as u32).collect();
    let paid = standby::paid_exits(chain, &sends, &owed);
    Ok((
        format!(
            "{} block(s), {} transaction(s) from {from} to {tip}, against {} vault note(s): {} vault send(s), all explained; {} exit payment(s) the new node follows; mempool clear",
            tip - from + 1,
            scan.transactions,
            scan.notes_known(),
            sends.len(),
            paid.iter().map(|f| f.covers.len()).sum::<usize>()
        ),
        paid,
        last,
    ))
}

fn zebra_from_env(chain: u32) -> Result<zyn_custody::zebra::Zebra, String> {
    use zyn_custody::zebra::{Network, Zebra};
    let network = if chain == 26460 || matches!(env("ZYN_NETWORK", "testnet").as_str(), "mainnet" | "main") { Network::Mainnet } else { Network::Testnet };
    let port: u16 = env("ZYN_ZEBRA_PORT", if network == Network::Mainnet { "8232" } else { "18232" }).parse().map_err(|_| "ZYN_ZEBRA_PORT")?;
    let auth = match (std::env::var("ZYN_ZEBRA_USER"), std::env::var("ZYN_ZEBRA_PASSWORD")) {
        (Ok(u), Ok(p)) => Some((u, p)),
        _ => None,
    };
    let zebra = Zebra::connect_reader(&env("ZYN_ZEBRA_HOST", "127.0.0.1"), port, auth.as_ref().map(|(u, p)| (u.as_str(), p.as_str())), network)
        .map_err(|e| format!("the Zcash node: {e:?}"))?;
    zebra.verify_network().map_err(|e| format!("the Zcash node is not on this network: {e:?}"))?;
    Ok(zebra)
}

/// Restored note trees, checked against Zcash: what a promoted node resumes
/// from instead of a rebuild from the vault's birth.
fn check_notes() -> Result<String, String> {
    let chain = chain()?;
    let dir = need("ZYN_VAULT_NOTES")?;
    let read = |pool: orchard::ValuePool| -> Result<zyn_custody::notes::NoteStore, String> {
        let p = zynzapd::boot::note_tree_path(Path::new(&dir), chain, pool);
        let bytes = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        zyn_custody::notes::NoteStore::decode(&bytes).ok_or_else(|| format!("{} is not a note tree", p.display()))
    };
    let (o, i) = (read(orchard::ValuePool::Orchard)?, read(orchard::ValuePool::Ironwood)?);
    let zebra = zebra_from_env(chain)?;
    let c = standby::check_trees(&o, &i, |h, pool| zebra.tree_state_of(h, pool).map(|t| t.final_root).map_err(|e| format!("{e:?}")))?;
    let tip = zebra.block_count().map_err(|e| format!("the Zcash tip: {e:?}"))?;
    Ok(format!(
        "note trees at height {}: both roots match Zcash; {} vault note(s), {} zat held; {} block(s) behind the tip ({tip}). A node started on them resumes there",
        c.synced_to,
        c.notes,
        c.held_zat,
        tip.saturating_sub(c.synced_to)
    ))
}

/// The vault's note trees, from `ZYN_VAULT_NOTES`. Required: without the
/// notes the vault holds, a payment that spends one exactly (no change, no
/// output the vault can see) is invisible to the scan.
fn vault_notes(chain: u32, fvk: orchard::keys::FullViewingKey) -> Result<standby::VaultSpendScan, String> {
    let dir = need("ZYN_VAULT_NOTES").map_err(|_| {
        "ZYN_VAULT_NOTES is required with the Zcash check: the directory holding notes-<chain>-orchard.tree and notes-<chain>-ironwood.tree (restore them from the backup, RUNBOOK §5h-ter)".to_string()
    })?;
    let read = |pool: orchard::ValuePool| -> Result<zyn_custody::notes::NoteStore, String> {
        let p = zynzapd::boot::note_tree_path(Path::new(&dir), chain, pool);
        let bytes = std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        zyn_custody::notes::NoteStore::decode(&bytes).ok_or_else(|| format!("{} is not a note tree", p.display()))
    };
    Ok(standby::VaultSpendScan::new(fvk, read(orchard::ValuePool::Orchard)?, read(orchard::ValuePool::Ironwood)?))
}

fn promote() -> Result<(), String> {
    let p = plan_for(true)?;
    let out = PathBuf::from(need("ZYN_DATA_DIR")?);
    let fence = standby::load_key_file(Path::new(&need("ZYN_FENCE_KEY")?))?;
    if !p.terms.fence_keys().contains(&fence.verifying_key().to_bytes()) {
        return Err("ZYN_FENCE_KEY is not one of ZYN_FENCE_KEYS: followers would refuse the handoff it signs".into());
    }
    let sequencer = p.sequencer.ok_or("ZYN_SEQUENCER_KEY is required to promote")?;
    if mirrors().is_empty() {
        return Err("ZYN_DA_MIRRORS is empty: the handoff must reach the mirrors the old sequencer reads".into());
    }
    println!("{}", check_mirrors()?);
    p.print(true);
    let h = standby::next_handoff(p.chain, &p.terms, &p.rebuilt, sequencer, now_secs()).signed(&fence);
    let mut terms = p.terms.clone();
    terms.accept(h)?;
    // Written with no start time: the node takes no intent until the handoff
    // is on every mirror and the old lease has had time to run out.
    standby::write_data_dir_following(&out, p.chain, &p.rebuilt, &terms, &p.bundles, u64::MAX, &p.paid)?;
    println!("wrote {} (term {}, from epoch {})", out.display(), h.term, h.from_epoch);
    // The deposit bridge resumes from before the base anchor, never from a
    // cursor a backup carries past deposits this ledger never credited
    // (review S-3). Replays are safe: each transaction is credited once.
    if let Some(at) = p.anchor_height {
        let confirmations: u64 = env("ZYN_CONFIRMATIONS", "6").parse().map_err(|_| "ZYN_CONFIRMATIONS")?;
        let replay: u64 = env("ZYN_STANDBY_BRIDGE_REPLAY_BLOCKS", "288").parse().map_err(|_| "ZYN_STANDBY_BRIDGE_REPLAY_BLOCKS")?;
        let cursor = at.saturating_sub(confirmations + replay);
        let path = out.join(format!("chain-{}.bridge", p.chain));
        std::fs::write(&path, format!("{cursor}\n")).map_err(|e| format!("{}: {e}", path.display()))?;
        println!("  bridge cursor         {cursor} ({replay} blocks before the base anchor's height {at}, less the confirmation depth)");
    }
    publish(&out, p.chain, &terms)?;
    println!(
        "set in every replica's, signer's and node's configuration (it is public):\n  {}={}",
        standby::TERM_PIN_ENV,
        standby::TermPin::of(&h).render()
    );
    Ok(())
}

/// Push every handoff to every mirror, read each back, then set the time the
/// node may first seal: the lease plus a margin from now.
fn publish(out: &Path, chain: u32, terms: &Terms) -> Result<(), String> {
    let ms = mirrors();
    let mut publisher = zynzapd::publish::Publisher::new(ms.clone());
    publisher.queue(terms.handoffs().iter().map(|h| (standby::terms_rel(chain, h.term), h.encode())).collect());
    publisher.poll_once().map_err(|e| format!("publishing the handoff: {e}. Nothing will seal until `zyn-standby publish` succeeds"))?;
    let latest = terms.handoffs().last().ok_or("no handoff to publish")?;
    let a = agent();
    for m in &ms {
        match standby::ask_mirrors(&a, std::slice::from_ref(&m.url), &standby::terms_rel(chain, latest.term)).pop() {
            Some(standby::MirrorAnswer::Found(b)) if b == latest.encode() => println!("  {}: holds term {}", m.url, latest.term),
            other => return Err(format!("{} does not serve the term {} handoff back ({other:?}); nothing will seal until `zyn-standby publish` succeeds", m.url, latest.term)),
        }
    }
    // Review S-8: the old node's lease is not this host's to assume. Every
    // node refuses a lease above the cap, so the cap is what is waited out.
    let lease = standby::promotion_wait(chain)?;
    if let Some(v) = std::env::var("ZYN_FENCE_LEASE_SECS").ok().filter(|v| !v.is_empty()) {
        let said: u64 = v.parse().map_err(|_| "ZYN_FENCE_LEASE_SECS")?;
        if said > lease {
            return Err(format!("ZYN_FENCE_LEASE_SECS ({said}) is above the cap ({lease} s) every node refuses to exceed"));
        }
    }
    let margin: u64 = env("ZYN_FENCE_MARGIN_SECS", "30").parse().map_err(|_| "ZYN_FENCE_MARGIN_SECS")?;
    let not_before = now_secs() + lease + margin;
    let path = standby::promoted_path(out, chain);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let rest: String = text.lines().filter(|l| !l.starts_with("not_before ")).map(|l| format!("{l}\n")).collect();
    std::fs::write(&path, format!("not_before {not_before}\n{rest}")).map_err(|e| format!("{}: {e}", path.display()))?;
    println!("handoff published; the node may first seal at unix time {not_before} ({} s from now)", lease + margin);
    Ok(())
}

fn publish_cmd() -> Result<(), String> {
    let chain = chain()?;
    let out = PathBuf::from(need("ZYN_DATA_DIR")?);
    let mut terms = Terms::new(chain, standby::parse_keys(&need("ZYN_FENCE_KEYS")?)?);
    terms.load_dir(&standby::local_terms_dir(&out, chain))?;
    println!("{}", check_mirrors()?);
    publish(&out, chain, &terms)
}
