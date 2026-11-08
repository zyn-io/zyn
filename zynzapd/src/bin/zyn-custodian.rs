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
    let dir = share_dir().join("approvals");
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
            let sums = policy.ledger().sums(now_secs(), None);
            eprintln!(
                "zyn-custodian: spend policy {} — caps {} zat per transaction, {} per 24 h, fees {} per 24 h; last 24 h: {} out, {} in fees; blind requests {}",
                if mode == Mode::Enforce { "enforce" } else { "observe (signs what it would refuse, and logs it)" },
                caps.max_tx_zat,
                caps.max_day_zat,
                caps.max_fee_day_zat,
                sums.outflow,
                sums.fee,
                if settings.blind == sp::Blind::Allow { "served" } else { "refused" }
            );
            Some(policy)
        }
    };
    zyn_custody::custodian::Participant::with_policy(keys, policy, settings.blind)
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
        custodian.treasury = Some(zyn_custody::custodian::solana::Participant::new(keys));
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
