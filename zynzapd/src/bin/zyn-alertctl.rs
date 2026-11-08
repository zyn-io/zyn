//! `zyn-alertctl` — the generic hook for anything that cannot call the
//! alerter itself.
//!
//! ```text
//!   zyn-alertctl send <component> <state> <detail…>
//!       one post to ZYN_ALERT_URL (exit 0 even when delivery fails: the line
//!       is in the journal either way). Used by the systemd OnFailure unit.
//!   <log stream> | zyn-alertctl tail <component>
//!       read lines on stdin and post those that match a pattern. Used on
//!       `journalctl -fu zyn-custodian`, so a custodian's refusals (a
//!       spend-policy refusal included, whatever text zyn-custody gives it)
//!       reach the owner without a change to zyn-custody.
//!   ZYN_ALERT_PATTERNS   extra comma-separated substrings (case-insensitive)
//! ```
//!
//! The same environment as every other poster: `ZYN_ALERT_URL`,
//! `ZYN_ALERT_SECRET`, `ZYN_ALERT_SOURCE`.

use std::io::BufRead;

/// What a line has to contain to be worth a message. Case-insensitive.
pub const DEFAULT_PATTERNS: &[&str] = &[
    // zyn-custodian's own wording for every refusal and every observe-mode
    // would-refuse (the CU-1 spend policy, treasury policy, anchor fence).
    "zyn-custodian: refused ",
    "zyn-custodian: observe mode",
    "spend-policy",
    "spend policy",
    "policy refus",
    "refused a request",
    "refused by",
    "settlement refused",
    "alert",
    "halted",
    "panicked",
];

fn matches(line: &str, patterns: &[String]) -> bool {
    let l = line.to_lowercase();
    patterns.iter().any(|p| !p.is_empty() && l.contains(p.as_str()))
}

fn patterns() -> Vec<String> {
    let mut p: Vec<String> = DEFAULT_PATTERNS.iter().map(|s| s.to_string()).collect();
    if let Ok(extra) = std::env::var("ZYN_ALERT_PATTERNS") {
        p.extend(extra.split(',').map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()));
    }
    p
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let chain = std::env::var("ZYN_CHAIN_ID").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    zynzapd::alert::init(chain);
    match args.first().map(String::as_str) {
        Some("send") if args.len() >= 4 => {
            use zynzapd::alert::Sink as _;
            let Some(url) = std::env::var("ZYN_ALERT_URL").ok().filter(|u| !u.is_empty()) else {
                eprintln!("zyn-alertctl: ZYN_ALERT_URL is not set; journal only");
                eprintln!("zynzapd: ALERT {}: {} {}", args[1], args[2], args[3..].join(" "));
                return;
            };
            let mut fields = std::collections::BTreeMap::new();
            fields.insert("component", args[1].clone());
            fields.insert("state", args[2].clone());
            fields.insert("detail", args[3..].join(" "));
            zynzapd::alert::Webhook::new(&url).send(&format!("{} {}: {}", args[1], args[2], args[3..].join(" ")), &fields);
        }
        Some("tail") if args.len() >= 2 => {
            let component = args[1].clone();
            let pats = patterns();
            // At most this many posts a minute from one tail, whatever is
            // matching: the relay de-duplicates, this keeps a log storm from
            // ever reaching it.
            let (mut window, mut sent) = (0u64, 0u32);
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if !matches(&line, &pats) {
                    continue;
                }
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                if now / 60 != window {
                    window = now / 60;
                    sent = 0;
                }
                sent += 1;
                if sent <= 20 {
                    zynzapd::alert::raise(&component, &line);
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
        _ => {
            eprintln!("usage: zyn-alertctl send <component> <state> <detail…> | zyn-alertctl tail <component>");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custodian_refusals_match_and_chatter_does_not() {
        let p = patterns();
        for hit in [
            "zyn-custodian: refused a request: unsigned request refused",
            "zyn-custodian: Spend-Policy refusal: over the daily limit",
            "zyn-sol-bridge: ALERT exit 3 cannot be paid",
            "thread 'main' panicked at src/x.rs:1",
            // The exact CU-1 wording (spend-policy report, "Alert wording").
            "zyn-custodian: refused spend round 7: output 1 matches no attested exit",
            "zyn-custodian: observe mode — would refuse spend round 8: over the daily outflow cap",
        ] {
            assert!(matches(hit, &p), "{hit}");
        }
        for miss in ["zyn-custodian: share 03 serving on 127.0.0.1:8110", "", "round one ok"] {
            assert!(!matches(miss, &p), "{miss}");
        }
    }
}
