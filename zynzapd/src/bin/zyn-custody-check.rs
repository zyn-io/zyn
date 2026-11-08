//! `zyn-custody-check` — ask every Zcash custodian for round one only, as
//! this host's coordinator, and say who answered. Nothing is signed and
//! nothing can be spent: round two is never sent (`zynzapd::custody_check`).
//!
//! Run it with the coordinator's own environment (the node's env file):
//!
//! ```text
//!   ZYN_CUSTODIANS          host:port@<share index>,…   (required)
//!   ZYN_CUSTODY_THRESHOLD   the vault's threshold        (2)
//!   ZYN_VAULT_PUBLIC        the directory with public.bin (/var/lib/zyn/vault-public)
//!   ZYN_CUSTODY_CLIENT_KEY  the coordinator key file     (required)
//!   ZYN_CUSTODY_CHAIN       26460 or 212                 (required)
//!
//!   zyn-custody-check          exit 0 when at least the threshold committed
//!   zyn-custody-check --all    exit 0 only when every custodian committed
//! ```

use zyn_custody::custody_net::RemoteQuorum;
use zyn_custody::signing::Quorum;

fn main() {
    let all = match std::env::args().nth(1).as_deref() {
        None => false,
        Some("--all") => true,
        Some(_) => {
            eprintln!("usage: zyn-custody-check [--all]");
            std::process::exit(2);
        }
    };
    if let Err(e) = run(all) {
        eprintln!("zyn-custody-check: {e}");
        std::process::exit(1);
    }
}

fn run(all: bool) -> Result<(), String> {
    let entries: Vec<String> = std::env::var("ZYN_CUSTODIANS")
        .map_err(|_| "ZYN_CUSTODIANS is not set".to_string())?
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if entries.is_empty() {
        return Err("ZYN_CUSTODIANS is empty".into());
    }
    if let Some(e) = entries.iter().find(|e| !e.contains('@')) {
        return Err(format!("{e} has no @<share index> pin; a coordinator signs nothing for it"));
    }
    if std::env::var("ZYN_CUSTODY_CLIENT_KEY").map_or(true, |v| v.is_empty()) {
        return Err("ZYN_CUSTODY_CLIENT_KEY is not set: the check asks as the coordinator, never unsigned".into());
    }
    let threshold: u16 = std::env::var("ZYN_CUSTODY_THRESHOLD")
        .unwrap_or_else(|_| "2".into())
        .parse()
        .map_err(|_| "ZYN_CUSTODY_THRESHOLD is not a number")?;
    let dir = std::env::var("ZYN_VAULT_PUBLIC").unwrap_or_else(|_| "/var/lib/zyn/vault-public".into());
    let public = zyn_custody::shares::load_public::<zyn_custody::ceremony::Zcash>(std::path::Path::new(&dir))
        .map_err(|e| format!("{dir}/public.bin: {e}"))?;
    let vault = zyn_custody::custody_auth::vault_id(&public);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let report = zynzapd::custody_check::check(&entries, threshold, now, &mut |e| -> Box<dyn Quorum> {
        Box::new(RemoteQuorum::for_vault(vec![e.to_string()], vault))
    });
    for a in &report.answers {
        println!("{} {}", if a.committed { "committed" } else { "NO ANSWER" }, a.entry);
    }
    println!(
        "round one: {} of {} committed, threshold {}; round two was not sent, nothing was signed",
        report.committed(),
        report.answers.len(),
        threshold
    );
    if all && report.committed() < report.answers.len() {
        return Err("not every custodian committed".into());
    }
    if !report.quorum() {
        return Err("fewer custodians than the threshold committed".into());
    }
    Ok(())
}
