//! `zyn-mirror` — a data-availability mirror: serves bundles over HTTP `GET`,
//! accepts them over `PUT` with a bearer token. Point a sequencer's
//! `ZYN_DA_MIRRORS` at it and a replica's `ZYN_DA_MIRRORS` at it too.
//!
//! ```text
//!   ZYN_MIRROR_DIR      where bundles live          (./zyn-mirror)
//!   ZYN_MIRROR_LISTEN   host:port                   (127.0.0.1:8181)
//!   ZYN_MIRROR_TOKEN    bearer token for PUT; unset = read-only
//!   ZYN_MIRROR_ATTEST_TOKEN  a second token that may write replica
//!                       attestations (`chain-<id>/attest/…`) and nothing else
//!   ZYN_FENCE_KEYS      fence keys a sequencer handoff (`terms/`) must be
//!                       signed by; unset = handoffs are refused
//!   ZYN_MIRROR_PLAINTEXT  `yes` serves and accepts unsealed journals and
//!                         snapshots — a devnet without a ZYN_DA_KEY only
//! ```
//!
//! By default a file that carries ownership goes out and comes in only
//! sealed (see `publish::http`): a mirror is public, whoever thinks it is not.

fn main() {
    let dir = std::env::var("ZYN_MIRROR_DIR").unwrap_or_else(|_| "./zyn-mirror".into());
    let listen = std::env::var("ZYN_MIRROR_LISTEN").unwrap_or_else(|_| "127.0.0.1:8181".into());
    let token = std::env::var("ZYN_MIRROR_TOKEN")
        .ok()
        .filter(|t| !t.is_empty());
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("zyn-mirror: cannot create {}: {}", dir, e);
        std::process::exit(1);
    }
    let listener = match std::net::TcpListener::bind(&listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("zyn-mirror: cannot bind {}: {}", listen, e);
            std::process::exit(1);
        }
    };
    let allow_plaintext = std::env::var("ZYN_MIRROR_PLAINTEXT").as_deref() == Ok("yes");
    let attest_token = std::env::var("ZYN_MIRROR_ATTEST_TOKEN").ok().filter(|t| !t.is_empty());
    if attest_token.is_some() && attest_token == token {
        eprintln!("zyn-mirror: ZYN_MIRROR_ATTEST_TOKEN must differ from ZYN_MIRROR_TOKEN: replicas must not hold the sequencer's write token");
        std::process::exit(1);
    }
    let fence_keys = match zynzapd::standby::parse_keys(&std::env::var("ZYN_FENCE_KEYS").unwrap_or_default()) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("zyn-mirror: ZYN_FENCE_KEYS: {e}");
            std::process::exit(1);
        }
    };
    eprintln!(
        "zyn-mirror: handoffs {}; attestation token {}",
        if fence_keys.is_empty() { "refused (no ZYN_FENCE_KEYS)".to_string() } else { format!("accepted when signed by one of {} fence key(s)", fence_keys.len()) },
        if attest_token.is_some() { "set" } else { "unset" }
    );
    eprintln!(
        "zyn-mirror: serving {} on {} ({}; {})",
        dir,
        listen,
        if token.is_some() {
            "PUT enabled with token"
        } else {
            "read-only"
        },
        if allow_plaintext {
            "UNSEALED journals allowed — devnet only"
        } else {
            "journals and snapshots only sealed"
        }
    );
    zynzapd::publish::http::serve_with(
        dir.into(),
        listener,
        zynzapd::publish::http::Options { put_token: token, allow_plaintext, fence_keys, attest_token, ..Default::default() },
    );
}
