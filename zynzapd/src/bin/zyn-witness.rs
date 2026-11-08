//! `zyn-witness`: one key of an offline-payment witness (`zynzapd::witness`).
//!
//! ```text
//!   zyn-witness keygen <key file>          write a new key (0600); print its public key
//!   zyn-witness id <k> <key>,<key>,...     the witness id of a k-of-n set
//!   zyn-witness serve                      countersign over local HTTP
//!   zyn-witness cosign <request file>      ask the peers for a quorum; print the certificate
//! ```
//!
//! `serve` and `cosign` read:
//!
//! ```text
//!   ZYN_WITNESS_CHAIN       chain id                               (required)
//!   ZYN_WITNESS_KEYS        the set's public keys, hex, comma-separated, sorted
//!   ZYN_WITNESS_THRESHOLD   k                                      (required)
//!   ZYN_WITNESS_KEY_FILE    this key's secret, hex                 (serve)
//!   ZYN_WITNESS_STATE       the nullifier log                      (serve; default ./witness.log)
//!   ZYN_WITNESS_LISTEN      where to listen                        (serve; default 127.0.0.1:8740)
//!   ZYN_WITNESS_ROOTS       file of `epoch root` lines: snapshot roots it accepts, and a
//!                           `now <chain epoch> <unix secs>` line (serve; required; ops/witness-roots.sh)
//!   ZYN_WITNESS_MARGIN      epochs of lock a payment must have left (serve; default 100)
//!   ZYN_WITNESS_MAX_IO      the chain's notes per intent           (serve; default 16)
//!   ZYN_WITNESS_MIN_EPOCH_MS the shortest an epoch can take: time since the roots
//!                           were fetched counts at this rate (serve; default the
//!                           node's floor, zynzapd::epoch_floor::min_epoch_ms)
//!   ZYN_WITNESS_MAX_ROOTS_AGE  seconds since the roots were fetched before the
//!                           witness refuses   (serve; default margin × min epoch)
//!   ZYN_WITNESS_ORIGINS     browser origins allowed, comma-separated (serve; default none)
//!   ZYN_WITNESS_PEERS       peer base URLs, comma-separated        (cosign)
//! ```
//!
//! The witness countersigns only an owner-signed spend of a note locked to
//! it under a root in `ZYN_WITNESS_ROOTS`. Refresh that file from the node's
//! `zyn_witnessRoots` whenever the witness is online.
//!
//! ```text
//! ```
//!
//! The secret is never printed. `keygen` refuses to overwrite a file.

use std::io::Write;

use ed25519_dalek::SigningKey;
use objectvm::witness::WitnessSet;
use objectvm::witness::CosignRequest;
use zynzapd::witness::{collect, hex, unhex, witness_id, Roots, ServeLimits, Store, Witness};

fn env(k: &str) -> Result<String, String> {
    std::env::var(k).map_err(|_| format!("{k} is not set"))
}

fn keys(list: &str) -> Result<Vec<[u8; 32]>, String> {
    list.split(',')
        .map(|k| unhex(k.trim()).and_then(|b| <[u8; 32]>::try_from(b).ok()).ok_or_else(|| format!("{k} is not a 32-byte hex key")))
        .collect()
}

fn set() -> Result<(u32, WitnessSet), String> {
    let chain = env("ZYN_WITNESS_CHAIN")?.parse::<u32>().map_err(|_| "ZYN_WITNESS_CHAIN is not a chain id")?;
    let threshold = env("ZYN_WITNESS_THRESHOLD")?.parse::<u8>().map_err(|_| "ZYN_WITNESS_THRESHOLD is not a number")?;
    let set = WitnessSet { keys: keys(&env("ZYN_WITNESS_KEYS")?)?, threshold };
    set.check().map_err(|e| e.to_string())?;
    Ok((chain, set))
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("keygen") => {
            let path = args.get(1).ok_or("keygen <key file>")?;
            let mut seed = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut seed);
            let key = SigningKey::from_bytes(&seed);
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(path).map_err(|e| format!("{path}: {e}"))?;
            f.write_all(hex(&seed).as_bytes()).and_then(|_| f.sync_all()).map_err(|e| format!("{path}: {e}"))?;
            println!("{}", hex(&key.verifying_key().to_bytes()));
            Ok(())
        }
        Some("id") => {
            let k = args.get(1).and_then(|k| k.parse::<u8>().ok()).ok_or("id <k> <key>,<key>,...")?;
            let mut ks = keys(args.get(2).ok_or("id <k> <key>,<key>,...")?)?;
            ks.sort();
            let set = WitnessSet { keys: ks.clone(), threshold: k };
            set.check().map_err(|e| e.to_string())?;
            println!("witness {}", hex(&witness_id(&ks, k)));
            println!("keys    {}", ks.iter().map(|k| hex(k)).collect::<Vec<_>>().join(","));
            Ok(())
        }
        Some("serve") => {
            let (chain, set) = set()?;
            let key_file = env("ZYN_WITNESS_KEY_FILE")?;
            let seed = std::fs::read_to_string(&key_file).map_err(|e| format!("{key_file}: {e}"))?;
            let seed = unhex(seed.trim()).and_then(|b| <[u8; 32]>::try_from(b).ok()).ok_or("the key file is not 32 hex bytes")?;
            let state = std::env::var("ZYN_WITNESS_STATE").unwrap_or_else(|_| "witness.log".into());
            let store = Store::open(std::path::Path::new(&state))?;
            let signed = store.len();
            let roots = Roots { file: Some(env("ZYN_WITNESS_ROOTS")?.into()), fixed: Vec::new() };
            let mut w = Witness::new(chain, set, SigningKey::from_bytes(&seed), store, roots)?;
            if let Ok(m) = std::env::var("ZYN_WITNESS_MARGIN") {
                w.margin = m.parse().map_err(|_| "ZYN_WITNESS_MARGIN is not a number")?;
            }
            if let Ok(m) = std::env::var("ZYN_WITNESS_MAX_IO") {
                w.max_io = m.parse().map_err(|_| "ZYN_WITNESS_MAX_IO is not a number")?;
            }
            if let Ok(m) = std::env::var("ZYN_WITNESS_MIN_EPOCH_MS") {
                w.min_epoch_ms = m.parse().ok().filter(|n| *n > 0).ok_or("ZYN_WITNESS_MIN_EPOCH_MS is not a positive number")?;
            }
            if let Ok(m) = std::env::var("ZYN_WITNESS_MAX_ROOTS_AGE") {
                w.max_roots_age_secs = Some(m.parse().map_err(|_| "ZYN_WITNESS_MAX_ROOTS_AGE is not a number")?);
            }
            let limits = ServeLimits {
                origins: std::env::var("ZYN_WITNESS_ORIGINS").unwrap_or_default().split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
                ..ServeLimits::default()
            };
            let listen = std::env::var("ZYN_WITNESS_LISTEN").unwrap_or_else(|_| "127.0.0.1:8740".into());
            let listener = std::net::TcpListener::bind(&listen).map_err(|e| format!("{listen}: {e}"))?;
            eprintln!(
                "witness {} key {} of {} (threshold {}) on chain {chain}, {signed} nullifiers recorded, listening on {listen}",
                hex(&w.id()),
                w.index,
                w.set.keys.len(),
                w.set.threshold
            );
            zynzapd::witness::serve(listener, std::sync::Arc::new(w), limits);
            Ok(())
        }
        Some("cosign") => {
            let (chain, set) = set()?;
            let path = args.get(1).ok_or("cosign <request file>")?;
            let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
            let req = CosignRequest::decode(&bytes).ok_or("that file is not a witness request")?;
            if req.chain_id != chain || req.body.witness != set.id() {
                return Err("that request is for another chain or witness".into());
            }
            let peers: Vec<String> = env("ZYN_WITNESS_PEERS")?.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            let cert = collect(&set, &req, &peers)?;
            for c in cert {
                println!("{} {}", c.index, hex(&c.signature));
            }
            Ok(())
        }
        _ => Err("zyn-witness keygen <file> | id <k> <keys> | serve | cosign <request file>".into()),
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("zyn-witness: {e}");
        std::process::exit(1);
    }
}
