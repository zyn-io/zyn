//! `zyn-seal` — seal a file to a public key, and open it with the secret half.
//!
//! What the off-box backups are encrypted with (`ops/backup/`): the secret
//! half of the backup key lives offline (a USB stick in a drawer, a paper
//! copy), the servers hold only its public half, so a stolen backup bucket or
//! a stolen server reads nothing. Format and construction: `sealbox.rs`.
//!
//! ```text
//!   zyn-seal keygen <identity file>        a new key (0600); prints its public half
//!   zyn-seal pubkey <identity file>        the public half of a key
//!   zyn-seal seal --to <zynseal1:…> [<in> [<out>]]     stdin/stdout by default
//!   zyn-seal open --identity <file> [<in> [<out>]]     writes <out> only if it all opens
//!   zyn-seal recipient <sealed file>       which public key a file is sealed to
//!   zyn-seal signer-keygen <key file>      a backup signing key (0600); prints its public half
//!   zyn-seal signer-pubkey <key file>      the public half of a signing key
//!   zyn-seal sign --key <key file> <file>  writes <file>.sig
//!   zyn-seal verify --signer <hex>[,<hex>] <file> [<sig file>]   exit 0 only if a pinned signer signed it
//! ```
//!
//! Anyone holding the public half can seal, so a sealed backup says nothing
//! about who made it. The box that makes backups signs each one with its own
//! key; a restore pins that key and verifies before it opens anything
//! (review S-3).

use std::io::{Read, Write};
use std::path::Path;

use zynzapd::sealbox::{self, Identity};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("zyn-seal: {e}");
        std::process::exit(1);
    }
}

fn input(p: Option<&String>) -> Result<Box<dyn Read>, String> {
    match p.map(String::as_str) {
        None | Some("-") => Ok(Box::new(std::io::stdin().lock())),
        Some(f) => Ok(Box::new(std::io::BufReader::new(std::fs::File::open(f).map_err(|e| format!("{f}: {e}"))?))),
    }
}

/// Write through a temporary file beside `out`, renamed only on success.
fn write_out(out: Option<&String>, mode: u32, f: impl FnOnce(&mut dyn Write) -> Result<u64, String>) -> Result<u64, String> {
    match out.map(String::as_str) {
        None | Some("-") => {
            let mut s = std::io::stdout().lock();
            f(&mut s)
        }
        Some(path) => {
            let p = Path::new(path);
            if p.exists() {
                return Err(format!("{path} exists; not overwriting it"));
            }
            let tmp = p.with_extension("partial");
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(mode);
            }
            let file = opts.open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
            let mut w = std::io::BufWriter::new(file);
            match f(&mut w).and_then(|n| w.flush().map(|_| n).map_err(|e| e.to_string())) {
                Ok(n) => {
                    std::fs::rename(&tmp, p).map_err(|e| format!("{path}: {e}"))?;
                    Ok(n)
                }
                Err(e) => {
                    drop(w);
                    let _ = std::fs::remove_file(&tmp);
                    Err(e)
                }
            }
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("keygen") => {
            let f = args.get(1).ok_or("keygen <identity file>")?;
            let id = Identity::write_new(Path::new(f))?;
            eprintln!("zyn-seal: identity written to {f} (mode 600). Keep it OFF the servers; give them only the public half:");
            println!("{}", id.public_text());
            Ok(())
        }
        Some("pubkey") => {
            let f = args.get(1).ok_or("pubkey <identity file>")?;
            println!("{}", Identity::load(Path::new(f))?.public_text());
            Ok(())
        }
        Some("recipient") => {
            let f = args.get(1).ok_or("recipient <sealed file>")?;
            let mut h = vec![0u8; sealbox::HEADER_LEN];
            std::fs::File::open(f).and_then(|mut r| r.read_exact(&mut h)).map_err(|e| format!("{f}: {e}"))?;
            let r = sealbox::recipient_of(&h).ok_or("not a sealed file")?;
            println!("{}{}", sealbox::PUB_PREFIX, r.iter().map(|b| format!("{b:02x}")).collect::<String>());
            Ok(())
        }
        Some("seal") => {
            if args.get(1).map(String::as_str) != Some("--to") {
                return Err("seal --to <zynseal1:…> [<in> [<out>]]".into());
            }
            let to = sealbox::parse_public(args.get(2).ok_or("--to needs a public key")?)?;
            let mut r = input(args.get(3))?;
            let n = write_out(args.get(4), 0o600, |w| sealbox::seal_stream(&to, &mut r, w))?;
            eprintln!("zyn-seal: sealed {n} byte(s)");
            Ok(())
        }
        Some("open") => {
            if args.get(1).map(String::as_str) != Some("--identity") {
                return Err("open --identity <file> [<in> [<out>]]".into());
            }
            let id = Identity::load(Path::new(args.get(2).ok_or("--identity needs a file")?))?;
            let mut r = input(args.get(3))?;
            let n = write_out(args.get(4), 0o600, |w| sealbox::open_stream(&id, &mut r, w))?;
            eprintln!("zyn-seal: opened {n} byte(s)");
            Ok(())
        }
        Some("signer-keygen") => {
            let f = args.get(1).ok_or("signer-keygen <key file>")?;
            let pk = zynzapd::standby::write_key_file(Path::new(f))?;
            eprintln!("zyn-seal: signing key written to {f} (mode 600). Pin its public half where backups are restored:");
            println!("{}", zynzapd::standby::hex(&pk));
            Ok(())
        }
        Some("signer-pubkey") => {
            let f = args.get(1).ok_or("signer-pubkey <key file>")?;
            println!("{}", zynzapd::standby::hex(&zynzapd::standby::load_key_file(Path::new(f))?.verifying_key().to_bytes()));
            Ok(())
        }
        Some("sign") => {
            if args.get(1).map(String::as_str) != Some("--key") {
                return Err("sign --key <key file> <file>".into());
            }
            let key = zynzapd::standby::load_key_file(Path::new(args.get(2).ok_or("--key needs a file")?))?;
            let f = args.get(3).ok_or("sign --key <key file> <file>")?;
            let name = Path::new(f).file_name().and_then(|n| n.to_str()).ok_or("the file has no name")?.to_string();
            let d = sealbox::digest_stream(&mut std::fs::File::open(f).map_err(|e| format!("{f}: {e}"))?)?;
            let out = format!("{f}.sig");
            write_out(Some(&out), 0o644, |w| {
                let line = sealbox::sign_backup(&key, &name, &d);
                w.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
                Ok(line.len() as u64)
            })?;
            eprintln!("zyn-seal: signed {name} as {}", zynzapd::standby::hex(&key.verifying_key().to_bytes()));
            Ok(())
        }
        Some("verify") => {
            if args.get(1).map(String::as_str) != Some("--signer") {
                return Err("verify --signer <hex>[,<hex>] <file> [<sig file>]".into());
            }
            let pinned = zynzapd::standby::parse_keys(args.get(2).ok_or("--signer needs a key")?)?;
            if pinned.is_empty() {
                return Err("--signer names no key".into());
            }
            let f = args.get(3).ok_or("verify --signer <hex> <file> [<sig file>]")?;
            let sig = args.get(4).cloned().unwrap_or_else(|| format!("{f}.sig"));
            let line = std::fs::read_to_string(&sig).map_err(|e| format!("{sig}: {e} — an unsigned backup is not restored"))?;
            let name = Path::new(f).file_name().and_then(|n| n.to_str()).ok_or("the file has no name")?.to_string();
            let d = sealbox::digest_stream(&mut std::fs::File::open(f).map_err(|e| format!("{f}: {e}"))?)?;
            let who = sealbox::verify_backup(&line, &pinned, &name, &d)?;
            eprintln!("zyn-seal: {name} is signed by the pinned backup signer {}", zynzapd::standby::hex(&who));
            Ok(())
        }
        _ => Err("usage: zyn-seal keygen <file> | pubkey <file> | seal --to <pub> [in [out]] | open --identity <file> [in [out]] | recipient <file> | signer-keygen <file> | signer-pubkey <file> | sign --key <file> <file> | verify --signer <hex> <file> [<sig>]".into()),
    }
}
