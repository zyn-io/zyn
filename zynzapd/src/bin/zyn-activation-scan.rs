//! `zyn-activation-scan` — read a chain's own journal and propose when its
//! gated rules (DECISIONS §194.4) may turn on. Read-only: it opens journal
//! files and writes only the proposal file it is told to.
//!
//! ```text
//!   zyn-activation-scan consts
//!       the activation constants this build carries, KEY=value
//!   zyn-activation-scan scan --data <node data dir> --chain <id> --tip-epoch <n>
//!       [--max-io 16] [--epoch-secs <ZYN_EPOCH_SECS>] [--lead-hours 72]
//!       [--round 1000] [--zcash-tip <h>] [--bridge-cursor <h>] [--block-secs 25]
//!       [--expect-root <epoch>:<64 hex>] [--probe-from <epoch>] [--out <file>]
//! ```
//!
//! `--expect-root` is a root the chain published (its latest anchor): the
//! replay must reach it at that epoch, or the scan stops and proposes
//! nothing. Run it on the sequencer's host (`ops/infra-activation-scan.sh`).
//!
//! The verdict is `clean`, `review` or `partial`. `--probe-from` above 0, or a
//! journal open in an epoch other than `--tip-epoch`, gives `partial`: the
//! scan did not see the whole chain and concludes nothing.

use std::path::PathBuf;

use zynzapd::activation_scan::{compiled_consts, proposal_file, propose, report, scan_journal, ProposalInput};

fn usage() -> ! {
    eprintln!("usage: zyn-activation-scan consts | scan --data <dir> --chain <id> --tip-epoch <n> [options]");
    std::process::exit(2);
}

fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("consts") => {
            for (k, v) in compiled_consts() {
                println!("{k}={v}");
            }
        }
        Some("scan") => {
            if let Err(e) = scan(&args[1..]) {
                eprintln!("zyn-activation-scan: {e}");
                std::process::exit(1);
            }
        }
        _ => usage(),
    }
}

fn scan(args: &[String]) -> Result<(), String> {
    let mut opt = std::collections::BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        let k = args[i].strip_prefix("--").ok_or_else(|| format!("unexpected argument {}", args[i]))?;
        let v = args.get(i + 1).ok_or_else(|| format!("--{k} needs a value"))?;
        if opt.insert(k.to_string(), v.clone()).is_some() {
            return Err(format!("--{k} given twice"));
        }
        i += 2;
    }
    let known = [
        "data", "chain", "tip-epoch", "max-io", "epoch-secs", "lead-hours", "round", "zcash-tip", "bridge-cursor", "block-secs",
        "expect-root", "probe-from", "out",
    ];
    if let Some(k) = opt.keys().find(|k| !known.contains(&k.as_str())) {
        return Err(format!("unknown option --{k}"));
    }
    let num = |k: &str| -> Result<Option<u64>, String> {
        opt.get(k).map(|v| v.parse::<u64>().map_err(|_| format!("--{k} must be a whole number, not {v}"))).transpose()
    };
    let data = PathBuf::from(opt.get("data").ok_or("--data is required")?);
    let chain: u32 = num("chain")?.ok_or("--chain is required")?.try_into().map_err(|_| "--chain is too large")?;
    let tip_epoch = num("tip-epoch")?.ok_or("--tip-epoch is required (the node's current epoch)")?;
    let max_io: u32 = num("max-io")?.unwrap_or(16).try_into().map_err(|_| "--max-io is too large")?;
    let lead_hours = num("lead-hours")?.unwrap_or(72);
    if lead_hours < 6 {
        return Err("--lead-hours under 6 leaves no time to install every follower first".into());
    }
    let expect = match opt.get("expect-root") {
        None => None,
        Some(v) => {
            let (e, r) = v.split_once(':').ok_or("--expect-root is <epoch>:<64 hex>")?;
            Some((e.parse::<u64>().map_err(|_| "--expect-root epoch")?, parse_hex32(r).ok_or("--expect-root root is 64 hex")?))
        }
    };
    let probe_from = num("probe-from")?.unwrap_or(0);

    let s = scan_journal(&data, chain, max_io, probe_from, &mut |e, n| eprintln!("  ... epoch {e}, {n} records"))?;
    if s.records == 0 {
        return Err(format!("no journal for chain {chain} under {}", data.display()));
    }
    if let Some((e, root)) = expect {
        match s.recent_roots.get(&e) {
            Some(r) if *r == root => eprintln!("the replay reaches the published root at epoch {e}"),
            Some(_) => return Err(format!("the replay's root at epoch {e} is not the published one: this journal is not the chain's; nothing proposed")),
            None => return Err(format!("epoch {e} is not among the replay's recent sealed epochs; nothing proposed")),
        }
    }
    if let Some(top) = s.sealed_through {
        if tip_epoch < top {
            return Err(format!("--tip-epoch {tip_epoch} is below the journal's last sealed epoch {top}"));
        }
    }
    let input = ProposalInput {
        tip_epoch,
        epoch_secs: num("epoch-secs")?,
        seal_times: s.seal_times.clone(),
        lead_hours,
        round_epochs: num("round")?.unwrap_or(1000),
        zcash_tip: num("zcash-tip")?,
        bridge_cursor: num("bridge-cursor")?,
        block_secs: num("block-secs")?.unwrap_or(25),
    };
    let p = propose(&input);
    print!("{}", report(&s, &input, &p));
    if let Some(why) = s.partial(tip_epoch) {
        eprintln!("zyn-activation-scan: the verdict is partial: {why}");
    }
    if let Some(out) = opt.get("out") {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let tmp = format!("{out}.tmp");
        std::fs::write(&tmp, proposal_file(&s, &input, &p, now)).map_err(|e| format!("{tmp}: {e}"))?;
        std::fs::rename(&tmp, out).map_err(|e| format!("{out}: {e}"))?;
        println!("\nproposal written to {out}");
    }
    Ok(())
}
