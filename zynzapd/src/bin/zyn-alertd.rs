//! `zyn-alertd` — the alert relay. Webhook posts in, one Telegram chat out.
//!
//! ```text
//!   ZYN_ALERTD_TOKEN       the bot token                          (required; env file only)
//!   ZYN_ALERTD_CHAT        the owner's chat id                    (required)
//!   ZYN_ALERTD_SECRET      shared secret posters send as
//!                          X-Zyn-Alert-Key (= their ZYN_ALERT_SECRET)  (required)
//!   ZYN_ALERTD_LISTEN      host:port                              (127.0.0.1:8498)
//!   ZYN_ALERTD_DEDUPE_SECS the same alert inside this is counted  (600)
//!   ZYN_ALERTD_BURST       messages allowed at once               (10)
//!   ZYN_ALERTD_PER_MIN     messages per minute after the burst    (10)
//!   ZYN_ALERTD_API         Telegram API base (tests)              (https://api.telegram.org)
//! ```
//!
//! It binds loopback unless told otherwise; a remote host reaches it through
//! a tunnel or a private address. See `zynzapd/src/relay.rs` for what it
//! guarantees and `ops/alerts-setup.sh` for the install.

use std::sync::Arc;
use zynzapd::relay::{Config, Relay, Telegram};

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn num(k: &str, d: u64) -> u64 {
    env(k).and_then(|v| v.parse().ok()).unwrap_or(d)
}

fn main() {
    let (Some(token), Some(chat), Some(secret)) = (env("ZYN_ALERTD_TOKEN"), env("ZYN_ALERTD_CHAT"), env("ZYN_ALERTD_SECRET")) else {
        eprintln!("zyn-alertd: ZYN_ALERTD_TOKEN, ZYN_ALERTD_CHAT and ZYN_ALERTD_SECRET are required");
        std::process::exit(1);
    };
    if secret.len() < 16 {
        eprintln!("zyn-alertd: ZYN_ALERTD_SECRET must be at least 16 characters");
        std::process::exit(1);
    }
    let listen = env("ZYN_ALERTD_LISTEN").unwrap_or_else(|| "127.0.0.1:8498".into());
    let api = env("ZYN_ALERTD_API").unwrap_or_else(|| "https://api.telegram.org".into());
    let l = match std::net::TcpListener::bind(&listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("zyn-alertd: cannot bind {listen}: {e}");
            std::process::exit(1);
        }
    };
    let relay = Relay::new(
        Config {
            secret,
            dedupe_secs: num("ZYN_ALERTD_DEDUPE_SECS", 600),
            burst: num("ZYN_ALERTD_BURST", 10),
            per_minute: num("ZYN_ALERTD_PER_MIN", 10),
        },
        vec![token.clone()],
        Arc::new(Telegram::new(&api, &token, &chat)),
    );
    eprintln!("zyn-alertd: listening on {listen}");
    relay.serve(l);
}
