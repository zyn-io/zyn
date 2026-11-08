//! `zyn-custodian` — holds one FROST share of a vault key and signs with it
//! on request, without the share ever leaving this machine.
//!
//! A coordinator (the sequencer's settler) drives two rounds; this daemon
//! answers them against its one share. It cannot pay the vault alone — a
//! threshold of custodians must each answer — and it is the piece that turns
//! "all shares in one directory" into "no machine holds a quorum".
//!
//! One daemon may hold a share of the Zcash vault, of the Solana vault, or of
//! both: they are separate ceremonies with separate shares, served over
//! separate ops on the one socket. At least one must be configured.
//!
//! ```text
//!   ZYN_CUSTODY_SHARE         a Zcash share directory: one share-*.bin + public.bin
//!   ZYN_CUSTODY_SOLANA_SHARE  a Solana share directory, same shape
//!   ZYN_CUSTODY_BITCOIN_SHARE a Bitcoin (Taproot) share directory, same shape
//!   ZYN_CUSTODY_LISTEN        host:port to serve on   (127.0.0.1:8110)
//!   ZYN_CUSTODY_COORDINATORS  the coordinator public keys it answers (hex,
//!                             comma-separated) — required; every request
//!                             not signed by one of them is refused
//!   ZYN_CUSTODY_CHAIN         the Zyn chain id it serves (26460 mainnet,
//!                             212 testnet) — required; requests for another
//!                             chain are refused
//! ```
//!
//! The Zcash share's spend policy (CU-1,
//! `docs/superpowers/specs/2026-10-31-custodian-spend-policy-design.md`):
//!
//! ```text
//!   ZYN_CUSTODY_POLICY         off | observe | enforce (off if unset). With a
//!                              policy the custodian reads every spend request
//!                              (ops 9/10) and checks every output and the caps
//!   ZYN_CUSTODY_BLIND          allow | refuse: whether the old blind ops (a bare
//!                              sighash) are served; refuse by default under
//!                              enforce, allow otherwise
//!   ZYN_CUSTODY_VAULT_FVK      the vault viewing key file (viewing.hex, 0600) —
//!                              required with a policy
//!   ZYN_CUSTODY_MAX_TX_ZAT     largest outflow (outputs + fee) per transaction
//!   ZYN_CUSTODY_MAX_DAY_ZAT    largest outflow in any rolling 24 h
//!   ZYN_CUSTODY_MAX_FEE_DAY_ZAT  largest total of fees in any rolling 24 h
//!   ZYN_CUSTODY_LEDGER_INIT    yes, on the first start only: create the empty
//!                              outflow ledger (<share>/outflow.jsonl)
//!   ZYN_CUSTODY_UNSAFE_BLIND_MAINNET
//!                              a mainnet (chain 26460) custodian refuses to start
//!                              with no policy unless this is exactly
//!                              yes-sign-anything-the-coordinator-sends
//! ```
//!
//! The coordinator side (the node, the bridges, `zyn-claim`, `zyn-team-vote`)
//! signs its requests with the key file named by `ZYN_CUSTODY_CLIENT_KEY`:
//!
//! ```text
//!   zyn-custodian keygen <file>   write a new coordinator key (0600) and
//!                                 print its public half for the custodians
//!   zyn-custodian pubkey <file>   print an existing key file's public half
//!   zyn-custodian approve <digest> [--hours N]
//!                                 allow one spend past the caps (the digest
//!                                 its refusal logged), once, for N hours (24)
//!   zyn-custodian outflow         the last 24 hours' outflow and fees, and
//!                                 the caps
//! ```

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use zyn_custody::ceremony::{Solana, Zcash};
use zyn_custody::custody_net::Custodian;

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Load exactly one share from a directory. More than one would mean this
/// machine could reach a threshold by itself, which is the thing custody is
/// for — so refuse rather than serve it.
fn one_share<C: zyn_custody::frost_core::Ciphersuite>(
    dir: &PathBuf,
    what: &str,
) -> (String, zyn_custody::ceremony::ThresholdKeys<C>) {
    let shares = match zyn_custody::shares::load::<C>(dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "zyn-custodian: cannot load the {} share from {}: {}",
                what,
                dir.display(),
                e
            );
            std::process::exit(1);
        }
    };
    if shares.len() != 1 {
        eprintln!(
            "zyn-custodian: {} holds {} {} shares — a custodian holds exactly one, so no machine ever has a quorum",
            dir.display(),
            shares.len(),
            what
        );
        std::process::exit(1);
    }
    let (id, keys) = shares.into_iter().next().unwrap();
    (
        AsRef::<[u8]>::as_ref(&id.serialize())
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect(),
        keys,
    )
}

fn keytool(args: &[String]) -> bool {
    use zyn_custody::custody_auth::ClientKey;
    match (args.get(1).map(String::as_str), args.get(2)) {
        (Some("keygen"), Some(path)) => {
            let k = ClientKey::generate(&mut rand::rngs::OsRng);
            if let Err(e) = k.save_new(std::path::Path::new(path)) {
                eprintln!("zyn-custodian: cannot write {}: {}", path, e);
                std::process::exit(1);
            }
            eprintln!("zyn-custodian: coordinator key written to {} (mode 600); set ZYN_CUSTODY_CLIENT_KEY={} on the coordinator, and add the line below to ZYN_CUSTODY_COORDINATORS on every custodian:", path, path);
            println!("{}", k.public_hex());
            true
        }
        (Some("pubkey"), Some(path)) => match ClientKey::load(std::path::Path::new(path)) {
            Ok(k) => {
                println!("{}", k.public_hex());
                true
            }
            Err(e) => {
                eprintln!("zyn-custodian: {}", e);
                std::process::exit(1);
            }
        },
        (Some("approve"), Some(flag)) if flag == "--treasury" => {
            match args.get(3) {
                Some(digest) => approve_in("ZYN_CUSTODY_TREASURY_SHARE", digest, &args[4..]),
                None => die("usage: zyn-custodian approve --treasury <digest> [--hours N]"),
            }
            true
        }
        (Some("approve"), Some(digest)) => {
            approve(digest, &args[3..]);
            true
        }
        (Some("outflow"), None) => {
            outflow();
            true
        }
        (Some(_), _) => {
            eprintln!("usage: zyn-custodian [keygen <file> | pubkey <file> | approve <digest> [--hours N] | outflow]  (no arguments: serve)");
            std::process::exit(2);
        }
        _ => false,
    }
}

fn die(msg: &str) -> ! {
    eprintln!("zyn-custodian: {}", msg);
    std::process::exit(1);
}

fn share_dir() -> PathBuf {
    std::env::var("ZYN_CUSTODY_SHARE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| die("ZYN_CUSTODY_SHARE (the Zcash share directory) is not set"))
}

/// `approve <digest> [--hours N]`: write `<share>/approvals/<digest>`.
fn approve(digest: &str, rest: &[String]) {
    approve_in("ZYN_CUSTODY_SHARE", digest, rest)
}

fn approve_in(share_env: &str, digest: &str, rest: &[String]) {
    use zyn_custody::spend_policy::{unhex32, Approvals, MAX_APPROVAL_HOURS};
    let Some(d) = unhex32(digest) else { die("the digest is 64 hex characters, as the refusal logged it") };
    let hours = match rest {
        [] => 24,
        [flag, n] if flag == "--hours" => n.parse::<u64>().unwrap_or_else(|_| die("--hours takes a whole number")),
        _ => die("usage: zyn-custodian approve <digest> [--hours N]"),
    };
    if hours == 0 || hours > MAX_APPROVAL_HOURS {
        die(&format!("an approval lasts 1 to {} hours", MAX_APPROVAL_HOURS));
    }
    let dir = std::env::var(share_env)
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| die(&format!("{share_env} (the share directory) is not set")))
        .join("approvals");
    match Approvals::new(dir).approve(&d, hours, now_secs()) {
        Ok(p) => {
            eprintln!(
                "zyn-custodian: approved {} for {} hour(s), once: {}. The vault needs a second custodian's approval for the same digest.",
                digest.trim(),
                hours,
                p.display()
            );
        }
        Err(e) => die(&e),
    }
}

/// `outflow`: the rolling sums against the caps.
fn outflow() {
    let path = share_dir().join("outflow.jsonl");
    let ledger = zyn_custody::outflow::Ledger::open(&path, false, now_secs()).unwrap_or_else(|e| die(&e));
    let caps = zyn_custody::spend_policy::Caps::from_env().unwrap_or_else(|e| die(&e));
    let s = ledger.sums(now_secs(), None);
    println!("outflow last 24 h: {} zat of {} (per transaction {})", s.outflow, caps.max_day_zat, caps.max_tx_zat);
    println!("fees last 24 h:    {} zat of {}", s.fee, caps.max_fee_day_zat);
    println!("ledger lines:      {}", ledger.entries().len());
}

/// The Zcash participant, with the spend policy its environment names.
fn zcash_participant(
    dir: &PathBuf,
    keys: zyn_custody::ceremony::ThresholdKeys<Zcash>,
    chain: u32,
) -> zyn_custody::custodian::Participant {
    use zyn_custody::spend_policy::{self as sp, Approvals, Caps, Mode, SpendPolicy};
    let get = |k: &str| std::env::var(k).ok();
    let settings = sp::settings(&get, chain).unwrap_or_else(|e| die(&e));
    let policy = match settings.policy {
        None => {
            if settings.unsafe_blind_mainnet {
                eprintln!("zyn-custodian: WARNING: mainnet custodian with NO SPEND POLICY ({} is set) — it signs any transaction the coordinator sends", sp::ENV_UNSAFE_BLIND_MAINNET);
            } else {
                eprintln!("zyn-custodian: no spend policy ({} unset): this custodian signs blind requests and refuses spend requests", sp::ENV_POLICY);
            }
            None
        }
        Some(mode) => {
            let fvk_path = std::env::var(sp::ENV_VAULT_FVK)
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| die(&format!("{} is required with {} (the vault viewing key file, viewing.hex)", sp::ENV_VAULT_FVK, sp::ENV_POLICY)));
            let fvk = sp::load_fvk(std::path::Path::new(&fvk_path)).unwrap_or_else(|e| die(&e));
            let group = *keys.public_package.verifying_key();
            // Everything checked before the ledger is touched: a start that
            // fails must not leave a ledger behind for the next one.
            sp::fvk_matches(&fvk, &group).unwrap_or_else(|e| die(&e));
            let caps = Caps::from_env().unwrap_or_else(|e| die(&e));
            let init = std::env::var(sp::ENV_LEDGER_INIT).map(|v| v.trim() == "yes").unwrap_or(false);
            let ledger = zyn_custody::outflow::Ledger::open(&dir.join("outflow.jsonl"), init, now_secs()).unwrap_or_else(|e| die(&e));
            let policy = SpendPolicy::new(
                mode,
                fvk,
                &group,
                chain,
                caps,
                ledger,
                Approvals::new(dir.join("approvals")),
                Box::new(|s: &str| eprintln!("{}", s)),
            )
            .unwrap_or_else(|e| die(&e));
            let policy = round2_wiring(policy, dir, chain);
            let sums = policy.ledger().sums(now_secs(), None);
            eprintln!(
                "zyn-custodian: spend policy {} — caps {} zat per transaction, {} per 24 h, fees {} per 24 h, anchor fees {} per 24 h; last 24 h: {} out, {} in fees; blind requests {}",
                if mode == Mode::Enforce { "enforce" } else { "observe (signs what it would refuse, and logs it)" },
                caps.max_tx_zat,
                caps.max_day_zat,
                caps.max_fee_day_zat,
                caps.max_anchor_fee_day_zat,
                sums.outflow,
                sums.fee,
                if settings.blind == sp::Blind::Allow { "served" } else { "refused" }
            );
            Some(policy)
        }
    };
    zyn_custody::custodian::Participant::with_policy(keys, policy, settings.blind)
}

/// CU-1 round 2: the replicas whose attestations decide which exits are
/// owed, the anchor fence, and the Zcash view for lapses.
fn round2_wiring(policy: zyn_custody::spend_policy::SpendPolicy, dir: &std::path::Path, chain: u32) -> zyn_custody::spend_policy::SpendPolicy {
    use zyn_custody::exit_evidence as ev;
    use zyn_custody::spend_policy as sp;
    let mainnet = chain == sp::MAINNET_CHAIN;
    let get = |k: &str| std::env::var(k).ok();
    let trust = ev::Trust::from_lookup(&get, mainnet).unwrap_or_else(|e| die(&e));
    if trust.keys.is_empty() {
        if mainnet {
            die(&format!(
                "{} is empty: with no trusted replica no exit can be checked against the ledger. Set the replicas' \
                 attestation keys (zyn-object-replica prints its key at start)",
                ev::ENV_REPLICA_KEYS
            ));
        }
        eprintln!("zyn-custodian: no trusted replica ({} unset): every exit is refused; anchors only", ev::ENV_REPLICA_KEYS);
    } else {
        eprintln!(
            "zyn-custodian: exits must be attested by {} of {} trusted replica(s), no older than {} s{}",
            trust.quorum,
            trust.keys.len(),
            trust.max_age,
            if trust.require_zcash { ", checked on Zcash" } else { "" }
        );
    }
    // Review H3: on mainnet, one replica (or a quorum of one) lets that
    // replica's host and the coordinator invent exits up to the caps.
    if !trust.keys.is_empty() && ev::check_mainnet_quorum(&trust, &get, mainnet).unwrap_or_else(|e| die(&e)) {
        eprintln!(
            "zyn-custodian: WARNING: {} is set — this mainnet custodian trusts {} replica key(s) with quorum {}: that replica's host and the coordinator together can invent exits up to the caps",
            ev::ENV_UNSAFE_SINGLE_REPLICA,
            trust.keys.len(),
            trust.quorum
        );
    }
    let signers = sp::exit_signers(&get).unwrap_or_else(|e| die(&e));
    match signers {
        sp::ExitSigners::All => eprintln!("zyn-custodian: an exit payment is signed by every custodian of the vault ({}=all)", sp::ENV_EXIT_SIGNERS),
        sp::ExitSigners::Threshold => eprintln!(
            "zyn-custodian: WARNING: {}=threshold — an exit payment needs only the threshold, so each exit can be paid once per honest custodian (inside the caps)",
            sp::ENV_EXIT_SIGNERS
        ),
    }
    let fence_keys = zynzapd::standby::parse_keys(&get("ZYN_FENCE_KEYS").unwrap_or_default()).unwrap_or_else(|e| die(&format!("ZYN_FENCE_KEYS: {e}")));
    if fence_keys.is_empty() {
        // Review L2: without fence keys only the lineage links are checked,
        // which a sequencer can fabricate; a retired one is not fenced.
        if mainnet {
            die("ZYN_FENCE_KEYS is empty on a mainnet custodian: anchor term signatures would not be checked, so a retired sequencer is not fenced. Set the fence keys (zyn-standby pubkey)");
        }
        eprintln!("zyn-custodian: no ZYN_FENCE_KEYS: anchor term signatures are not checked (the memo and the lineage still are)");
    }
    let extra = get(zynzapd::custody_fence::ENV_TERMS_DIR).filter(|s| !s.is_empty()).map(PathBuf::from);
    let fence = zynzapd::custody_fence::Fence::open(chain, &dir.join("fence"), fence_keys, extra.as_deref()).unwrap_or_else(|e| die(&e));
    let mut policy = policy.with_trust(trust).with_fence(Box::new(fence)).with_exit_signers(signers);
    match get("ZYN_CUSTODY_ZEBRA").filter(|s| !s.is_empty()) {
        None => eprintln!("zyn-custodian: no Zcash view (ZYN_CUSTODY_ZEBRA unset): signed spends count their full 24 hours"),
        Some(hp) => {
            let (host, port) = hp.rsplit_once(':').unwrap_or_else(|| die("ZYN_CUSTODY_ZEBRA is host:port"));
            let port: u16 = port.parse().unwrap_or_else(|_| die("ZYN_CUSTODY_ZEBRA's port is not a number"));
            let user = get("ZYN_CUSTODY_ZEBRA_USER").unwrap_or_default();
            let pass = get("ZYN_CUSTODY_ZEBRA_PASSWORD").unwrap_or_default();
            let auth = (!user.is_empty()).then_some((user.as_str(), pass.as_str()));
            let network = if mainnet { zyn_custody::zebra::Network::Mainnet } else { zyn_custody::zebra::Network::Testnet };
            let zebra = zyn_custody::zebra::Zebra::connect(host, port, auth, network).unwrap_or_else(|e| die(&e.to_string()));
            // A view of the wrong chain would mark real spends lapsed.
            match zebra.verify_network() {
                Err(zyn_custody::zebra::RpcError::WrongChain { want, got }) => {
                    die(&format!("ZYN_CUSTODY_ZEBRA is on the {got} chain, not {want}"))
                }
                Err(e) => eprintln!("zyn-custodian: the Zcash view at {hp} does not answer yet ({e}); lines keep counting until it does"),
                Ok(()) => eprintln!("zyn-custodian: reconciling signed spends against the Zcash view at {hp}"),
            }
            policy = policy.with_view(Box::new(sp::ZebraView(zebra)));
        }
    }
    policy
}

/// The treasury participant, with the treasury policy its environment names.
fn treasury_participant(dir: &PathBuf, keys: zyn_custody::ceremony::ThresholdKeys<Solana>, chain: u32) -> zyn_custody::custodian::solana::Participant {
    use zyn_custody::spend_policy as sp;
    let get = |k: &str| std::env::var(k).ok();
    let settings = sp::settings_for(&get, chain, &sp::TREASURY).unwrap_or_else(|e| die(&e));
    let policy: Option<Box<dyn zyn_custody::custodian::solana::MessagePolicy>> = match settings.policy {
        None => {
            if settings.unsafe_blind_mainnet {
                eprintln!("zyn-custodian: WARNING: mainnet treasury share with NO POLICY ({} is set) — it signs any payload the coordinator sends", sp::ENV_UNSAFE_BLIND_TREASURY_MAINNET);
            } else {
                eprintln!("zyn-custodian: no treasury policy ({} unset): this custodian signs opaque treasury payloads", sp::ENV_TREASURY_POLICY);
            }
            None
        }
        Some(mode) => {
            let account = zyn_custody::treasury::account_of_group(&keys.public_package).unwrap_or_else(|_| die("cannot derive the treasury account"));
            let p = zynzapd::treasury_policy::TreasuryPolicy::from_env(mode, chain, account, dir, now_secs(), Box::new(|s: &str| eprintln!("{}", s)))
                .unwrap_or_else(|e| die(&e));
            eprintln!(
                "zyn-custodian: treasury policy {} — item claims, team votes and one viewing-key registration; opaque payloads {}",
                if mode == sp::Mode::Enforce { "enforce" } else { "observe" },
                if settings.blind == sp::Blind::Allow { "served" } else { "refused" }
            );
            Some(Box::new(p))
        }
    };
    zyn_custody::custodian::solana::Participant::with_policy(keys, policy, settings.blind)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if keytool(&args) {
        return;
    }
    // Who it answers, before anything else: a custodian that would answer
    // anyone is the thing this refuses to be.
    let gate = match zyn_custody::custody_auth::Gate::from_env() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("zyn-custodian: {}", e);
            std::process::exit(1);
        }
    };
    let zcash_dir = std::env::var("ZYN_CUSTODY_SHARE").ok().map(PathBuf::from);
    let solana_dir = std::env::var("ZYN_CUSTODY_SOLANA_SHARE")
        .ok()
        .map(PathBuf::from);
    // The Zyn treasury share. Same ciphersuite as the Solana vault's, a
    // different key and a different authority — acting as the treasury is not
    // spending the vault, so it gets its own directory and its own slot.
    let treasury_dir = std::env::var("ZYN_CUSTODY_TREASURY_SHARE")
        .ok()
        .map(PathBuf::from);
    let bitcoin_dir = std::env::var("ZYN_CUSTODY_BITCOIN_SHARE").ok().map(PathBuf::from);
    if zcash_dir.is_none() && solana_dir.is_none() && treasury_dir.is_none() && bitcoin_dir.is_none() {
        eprintln!("zyn-custodian: set ZYN_CUSTODY_SHARE, ZYN_CUSTODY_SOLANA_SHARE, ZYN_CUSTODY_TREASURY_SHARE and/or ZYN_CUSTODY_BITCOIN_SHARE (a directory with one share-*.bin and public.bin)");
        std::process::exit(1);
    }
    let listen = std::env::var("ZYN_CUSTODY_LISTEN").unwrap_or_else(|_| "127.0.0.1:8110".into());
    // The replay mark lives beside the first share: the newest request this
    // custodian accepted, so a restart (even with the clock stepped back)
    // never accepts a frame the last process may have.
    let mark_dir = [&zcash_dir, &solana_dir, &treasury_dir, &bitcoin_dir]
        .into_iter()
        .flatten()
        .next()
        .cloned()
        .expect("at least one share directory is set");
    let gate = match gate.with_mark(&mark_dir.join("custody-replay.mark")) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("zyn-custodian: {}", e);
            std::process::exit(1);
        }
    };

    let mut custodian = Custodian::default();
    let mut held = Vec::new();
    if let Some(dir) = &zcash_dir {
        let (id, keys) = one_share::<Zcash>(dir, "zcash");
        held.push(format!("zcash {}", id));
        custodian.zcash = Some(zcash_participant(dir, keys, gate.chain()));
    }
    if solana_dir.is_some() || bitcoin_dir.is_some() {
        let get = |k: &str| std::env::var(k).ok();
        match zyn_custody::spend_policy::sol_btc_allowed(&get, gate.chain()) {
            Err(e) => die(&e),
            Ok(true) => eprintln!(
                "zyn-custodian: WARNING: Solana/Bitcoin share on mainnet ({} is set) — no policy reads those transactions",
                zyn_custody::spend_policy::ENV_UNSAFE_BLIND_SOL_BTC_MAINNET
            ),
            Ok(false) => {}
        }
    }
    if let Some(dir) = &solana_dir {
        let (id, keys) = one_share::<Solana>(dir, "solana");
        held.push(format!("solana {}", id));
        custodian.solana = Some(zyn_custody::custodian::solana::Participant::new(keys));
    }
    if let Some(dir) = &bitcoin_dir {
        let (id, keys) = one_share::<zyn_custody::bitcoin::Bitcoin>(dir, "bitcoin");
        held.push(format!("bitcoin {}", id));
        custodian.bitcoin = Some(zyn_custody::bitcoin::participant::Participant::new(keys));
    }
    if let Some(dir) = &treasury_dir {
        let (id, keys) = one_share::<Solana>(dir, "treasury");
        held.push(format!("treasury {}", id));
        custodian.treasury = Some(treasury_participant(dir, keys, gate.chain()));
    }

    let listener = match std::net::TcpListener::bind(&listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("zyn-custodian: cannot bind {}: {}", listen, e);
            std::process::exit(1);
        }
    };
    eprintln!(
        "zyn-custodian: share {} serving on {} — it signs a share on request and holds no quorum",
        held.join(", "),
        listen
    );
    eprintln!(
        "zyn-custodian: answering only chain {} requests signed by coordinator {}",
        gate.chain(),
        gate.trusted().join(", ")
    );
    zyn_custody::custody_net::serve(Arc::new(Mutex::new(custodian)), gate, listener, now_secs);
}
