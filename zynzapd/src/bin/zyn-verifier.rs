//! `zyn-verifier` — what an outside verifier runs beside its replica (A77).
//!
//! ```text
//! The verifier:
//!   zyn-verifier keygen <key file> <name>   a new verifier key (0600); prints its card
//!   zyn-verifier card <key file> <name>     print the card again
//!   zyn-verifier open-keys --key <key file> --from <team pub>[,…] --in <handover> --out-dir <dir>
//!                                           open a key handover: writes da.key and
//!                                           vault.fvk (0600); prints fingerprints only
//!   zyn-verifier attest --key <key file> --replica-dir <dir> --chain <id> --out-dir <dir>
//!                                           sign "I reproduced root R at epoch E" for the
//!                                           replica's latest verified anchor
//!
//! The team:
//!   zyn-verifier sender-keygen <file>       the team key handovers are signed with
//!   zyn-verifier check-card <card file>     check a card; print its fingerprint
//!   zyn-verifier seal-keys --card <card file> --sender <team key file> --chain <id>
//!                          --out <file> (--env-file <node env> | --da-key-file <f> [--fvk-file <f>])
//!
//! Anyone:
//!   zyn-verifier check <attestation.json> [--index <file or mirror URL>] [--verifier <hex>]
//! ```
//!
//! Secrets are read from files and written to files, never printed and never
//! taken on the command line: what is compared by voice is a fingerprint.

use std::path::{Path, PathBuf};

use zynzapd::publish::IndexEntry;
use zynzapd::verifier::{self, hex, Attestation, Card, VerifierKey};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("zyn-verifier: {e}");
        std::process::exit(1);
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `--name value` flags after the subcommand.
fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str)
}

fn need<'a>(args: &'a [String], name: &str) -> Result<&'a str, String> {
    flag(args, name).ok_or_else(|| format!("{name} is required"))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).map_err(|e| format!("cannot create {} (it must not exist yet): {e}", path.display()))?;
    std::io::Write::write_all(&mut f, bytes).map_err(|e| e.to_string())
}

/// `NAME=value` from an env file (`export ` and quotes allowed). The value is
/// returned, never shown.
fn env_file_value(path: &Path, name: &str) -> Result<Option<String>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    for line in text.lines() {
        let l = line.trim();
        let l = l.strip_prefix("export ").unwrap_or(l);
        if let Some(v) = l.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            return Ok(Some(v.trim().trim_matches('"').trim_matches('\'').to_string()));
        }
    }
    Ok(None)
}

fn secret_bytes(text: &str, what: &str) -> Result<Vec<u8>, String> {
    verifier::unhex(text.trim()).ok_or_else(|| format!("{what} is not hex"))
}

fn run(args: &[String]) -> Result<(), String> {
    let rest = &args[1.min(args.len())..];
    match args.first().map(String::as_str) {
        Some("keygen") => {
            let (file, name) = (rest.first().ok_or("keygen <key file> <name>")?, rest.get(1).ok_or("keygen <key file> <name>")?);
            let card = VerifierKey::write_new(Path::new(file))?.card(name)?;
            eprintln!("zyn-verifier: key written to {file} (mode 600). Send the card below to the team, and read them this fingerprint on a call: {}", card.fingerprint());
            println!("{}", card.render());
            Ok(())
        }
        Some("card") => {
            let (file, name) = (rest.first().ok_or("card <key file> <name>")?, rest.get(1).ok_or("card <key file> <name>")?);
            let card = VerifierKey::load(Path::new(file))?.card(name)?;
            eprintln!("zyn-verifier: fingerprint {}", card.fingerprint());
            println!("{}", card.render());
            Ok(())
        }
        Some("sender-keygen") => {
            let file = rest.first().ok_or("sender-keygen <file>")?;
            let pk = zynzapd::standby::write_key_file(Path::new(file))?;
            eprintln!("zyn-verifier: team handover key written to {file} (mode 600). Verifiers pin its public half (--from):");
            println!("{}", hex(&pk));
            Ok(())
        }
        Some("check-card") => {
            let file = rest.first().ok_or("check-card <card file>")?;
            let card = read_card(Path::new(file))?;
            println!("card for {}: fingerprint {} (sign {}, box {})", card.name, card.fingerprint(), hex(&card.sign), hex(&card.sealto));
            Ok(())
        }
        Some("seal-keys") => seal_keys(rest),
        Some("open-keys") => open_keys(rest),
        Some("attest") => attest(rest),
        Some("check") => check(rest),
        _ => Err("usage: zyn-verifier keygen | card | open-keys | attest | sender-keygen | check-card | seal-keys | check (see the header of zyn-verifier.rs or docs/VERIFIER.md)".into()),
    }
}

fn read_card(path: &Path) -> Result<Card, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let line = text.lines().find(|l| l.trim_start().starts_with(verifier::CARD_PREFIX)).ok_or("no verifier card in that file")?;
    Card::parse(line.trim())
}

fn seal_keys(args: &[String]) -> Result<(), String> {
    let card = read_card(Path::new(need(args, "--card")?))?;
    let sender = zynzapd::standby::load_key_file(Path::new(need(args, "--sender")?))?;
    let chain: u32 = need(args, "--chain")?.parse().map_err(|_| "--chain is not a chain id")?;
    let out = PathBuf::from(need(args, "--out")?);
    let (da, fvk) = match flag(args, "--env-file") {
        Some(env) => {
            let p = Path::new(env);
            let da = env_file_value(p, "ZYN_DA_KEY")?.ok_or("the env file has no ZYN_DA_KEY")?;
            (secret_bytes(&da, "ZYN_DA_KEY")?, env_file_value(p, "ZYN_VAULT_FVK")?.map(|v| secret_bytes(&v, "ZYN_VAULT_FVK")).transpose()?)
        }
        None => {
            let read = |f: &str| std::fs::read_to_string(f).map_err(|e| format!("cannot read {f}: {e}"));
            let da = secret_bytes(&read(need(args, "--da-key-file")?)?, "the DA key file")?;
            let fvk = flag(args, "--fvk-file").map(|f| read(f).and_then(|t| secret_bytes(&t, "the viewing key file"))).transpose()?;
            (da, fvk)
        }
    };
    let mut items: Vec<(&str, &[u8])> = vec![(verifier::ITEM_DA_KEY, &da)];
    if let Some(f) = &fvk {
        items.push((verifier::ITEM_VAULT_FVK, f));
    }
    let bytes = verifier::seal_keys(&card, &sender, chain, now_secs(), &items)?;
    write_private(&out, &bytes)?;
    println!("sealed for {} (card fingerprint {}), chain {chain}, signed by {}", card.name, card.fingerprint(), hex(&sender.verifying_key().to_bytes()));
    for (label, b) in &items {
        println!("  {label}: fingerprint {}", verifier::key_fingerprint(label, b));
    }
    println!("wrote {} — send it any way you like; only that verifier opens it", out.display());
    Ok(())
}

fn open_keys(args: &[String]) -> Result<(), String> {
    let me = VerifierKey::load(Path::new(need(args, "--key")?))?;
    let senders = zynzapd::standby::parse_keys(need(args, "--from")?)?;
    if senders.is_empty() {
        return Err("--from names no team key".into());
    }
    let input = need(args, "--in")?;
    let bytes = std::fs::read(input).map_err(|e| format!("cannot read {input}: {e}"))?;
    let h = verifier::open_keys(&me, &senders, &bytes)?;
    let dir = PathBuf::from(need(args, "--out-dir")?);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    println!("handover for chain {} from {}, issued at unix time {}", h.chain, hex(&h.sender), h.issued_at);
    for (label, b) in &h.items {
        let name = match label.as_str() {
            verifier::ITEM_DA_KEY => "da.key",
            verifier::ITEM_VAULT_FVK => "vault.fvk",
            _ => unreachable!("open_keys checks the labels"),
        };
        write_private(&dir.join(name), format!("{}\n", hex(b)).as_bytes())?;
        println!("  {label}: fingerprint {} -> {}", verifier::key_fingerprint(label, b), dir.join(name).display());
    }
    println!("compare the fingerprints with the team; then point ZYN_DA_KEY_FILE / ZYN_VAULT_FVK_FILE at these files");
    Ok(())
}

/// The replica's last pass (`chain-<id>.status`, written by
/// `zyn-object-replica` with `ZYN_REPLICA_DIR`).
struct Status {
    through: u64,
    zcash: bool,
    term: Option<u64>,
    at: u64,
}

fn read_status(dir: &Path, chain: u32) -> Result<Status, String> {
    let p = dir.join(format!("chain-{chain}.status"));
    let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e} — run zyn-object-replica with ZYN_REPLICA_DIR={} first", p.display(), dir.display()))?;
    let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix(' '))).map(str::trim);
    Ok(Status {
        through: get("through").and_then(|v| v.parse().ok()).ok_or("the status has no through")?,
        zcash: get("zcash") == Some("yes"),
        term: match get("terms") {
            Some("off") | None => None,
            Some(v) => Some(v.parse().map_err(|_| "the status's terms is not a number")?),
        },
        at: get("at").and_then(|v| v.parse().ok()).ok_or("the status has no at")?,
    })
}

fn attest(args: &[String]) -> Result<(), String> {
    let key = VerifierKey::load(Path::new(need(args, "--key")?))?;
    let dir = PathBuf::from(need(args, "--replica-dir")?);
    let chain: u32 = need(args, "--chain")?.parse().map_err(|_| "--chain is not a chain id")?;
    let out = PathBuf::from(need(args, "--out-dir")?);
    let max_age: u64 = flag(args, "--max-age").unwrap_or("3600").parse().map_err(|_| "--max-age is not seconds")?;
    let status = read_status(&dir, chain)?;
    let age = now_secs().saturating_sub(status.at);
    if age > max_age {
        return Err(format!("the replica's last completed pass was {age} s ago (more than --max-age {max_age}): it is not following the chain; nothing signed"));
    }
    let seen = zynzapd::standby::Seen::load(&zynzapd::standby::Seen::path(&dir, chain))?;
    let index_path = dir.join("da").join(zynzapd::publish::index_rel(chain));
    let index = zynzapd::publish::parse_index(&std::fs::read_to_string(&index_path).map_err(|e| format!("{}: {e}", index_path.display()))?);
    let e: &IndexEntry = index.iter().find(|e| e.epoch == status.through).ok_or_else(|| format!("the replica's verified index has no anchor at epoch {}", status.through))?;
    if seen.get(e.epoch) != Some(&(e.root, e.anchor_id)) {
        return Err(format!("epoch {} in the replica's index is not what it remembers verifying; nothing signed", e.epoch));
    }
    let mut flags = 0;
    if status.zcash {
        flags |= verifier::ZCASH_CHECKED;
    }
    if status.term.is_some() {
        flags |= verifier::TERMS_FOLLOWED;
    }
    let a = Attestation::sign(chain, e, status.term.unwrap_or(0), flags, now_secs(), &key.sign)?;
    std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
    let json = a.to_json();
    for name in [format!("chain-{chain}-epoch-{}.json", a.epoch), format!("chain-{chain}-latest.json")] {
        let p = out.join(&name);
        let tmp = out.join(format!(".{name}.tmp"));
        std::fs::write(&tmp, format!("{json}\n")).and_then(|_| std::fs::rename(&tmp, &p)).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    println!("{}", a.describe());
    Ok(())
}

fn fetch_index(spec: &str, chain: u32) -> Result<Vec<IndexEntry>, String> {
    let text = if spec.starts_with("http://") || spec.starts_with("https://") {
        let url = format!("{}/{}", spec.trim_end_matches('/'), zynzapd::publish::index_rel(chain));
        let r = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(20)).build().get(&url).call().map_err(|e| format!("{url}: {e}"))?;
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::Read::take(r.into_reader(), 64 << 20), &mut buf).map_err(|e| e.to_string())?;
        buf
    } else {
        std::fs::read_to_string(spec).map_err(|e| format!("{spec}: {e}"))?
    };
    Ok(zynzapd::publish::parse_index(&text))
}

fn check(args: &[String]) -> Result<(), String> {
    let file = args.first().filter(|a| !a.starts_with("--")).ok_or("check <attestation.json> [--index <file or URL>] [--verifier <hex>]")?;
    let text = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
    let a = Attestation::from_json(&text)?;
    if let Some(v) = flag(args, "--verifier") {
        let want = zynzapd::standby::unhex32(v).ok_or("--verifier is not 64 hex characters")?;
        if want != a.verifier {
            return Err(format!("signed by {}, not by the verifier {v}", hex(&a.verifier)));
        }
    }
    println!("signature valid: {}", a.describe());
    if let Some(spec) = flag(args, "--index") {
        a.check_against(&fetch_index(spec, a.chain)?)?;
        println!("the index agrees: epoch {} root {} in Zcash transaction {}", a.epoch, hex(&a.root), a.zcash_txid);
    }
    Ok(())
}
