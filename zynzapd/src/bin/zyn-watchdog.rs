//! `zyn-watchdog` — the dead-man watch. Runs on a different host from what it
//! watches (Hetzner watches Contabo, Contabo watches Hetzner).
//!
//! ```text
//!   ZYN_WATCH_NAME        this watcher's name, shown in messages   (hostname)
//!   ZYN_WATCH_TARGETS     kind|label|url[|arg];…  kinds: node scan health http relay peer
//!   ZYN_WATCH_INTERVAL    seconds between rounds                    (30)
//!   ZYN_WATCH_AFTER       consecutive bad rounds before DOWN        (2)
//!   ZYN_WATCH_SEAL_SECS   intents waiting, epoch not moving         (300)
//!   ZYN_WATCH_ANCHOR_SECS sealed epochs waiting, no anchor landing  (7200)
//!   ZYN_WATCH_RELAY       the relay's /alert URL                    (http://127.0.0.1:8498/alert)
//!   ZYN_WATCH_RELAY_KEY   its shared secret (ZYN_ALERTD_SECRET)
//!   ZYN_WATCH_TG_TOKEN    fallback: send to Telegram directly when the
//!   ZYN_WATCH_TG_CHAT     relay cannot be reached (env file only)
//!   ZYN_WATCH_LISTEN      heartbeat door for the peer watcher       (127.0.0.1:8496)
//!   ZYN_WATCH_KEY         shared secret for the heartbeat (X-Zyn-Watch-Key)
//!   ZYN_WATCH_PING_URL    optional dead-man ping (a third, external watcher)
//!   ZYN_WATCH_TG_API      Telegram API base (tests)
//! ```

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zynzapd::alert::{Alerter, Sink, Stall};
use zynzapd::watchdog::*;

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}
fn num(k: &str, d: u64) -> u64 {
    env(k).and_then(|v| v.parse().ok()).unwrap_or(d)
}
fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Relay first; when the relay cannot be reached or refuses, Telegram
/// directly. Both failing is a journal line, which is all that is left.
struct Delivery {
    agent: ureq::Agent,
    relay: String,
    relay_key: Option<String>,
    tg: Option<(String, String, String)>,
    name: String,
}

impl Delivery {
    fn scrub(&self, s: &str) -> String {
        let mut s = s.to_string();
        for sec in [self.relay_key.clone(), self.tg.as_ref().map(|t| t.1.clone())].into_iter().flatten() {
            if sec.len() >= 4 {
                s = s.replace(&sec, "<secret>");
            }
        }
        zynzapd::relay::scrub(&s, &[])
    }
}

impl Sink for Delivery {
    fn send(&mut self, text: &str, fields: &BTreeMap<&'static str, String>) {
        let mut body = serde_json::json!({ "text": text, "component": "watchdog", "source": self.name });
        for (k, v) in fields {
            body[*k] = serde_json::Value::String(v.clone());
        }
        let mut req = self.agent.post(&self.relay);
        if let Some(k) = &self.relay_key {
            req = req.set("X-Zyn-Alert-Key", k);
        }
        let via_relay = req.send_json(body);
        let Err(e) = via_relay else { return };
        eprintln!("zyn-watchdog: the relay did not take it ({}); trying Telegram directly", self.scrub(&describe(&e)));
        match &self.tg {
            Some((api, token, chat)) => {
                let url = format!("{}/bot{}/sendMessage", api.trim_end_matches('/'), token);
                let msg = format!("[{}] {}", self.name, text);
                if let Err(e) = self.agent.post(&url).send_json(serde_json::json!({ "chat_id": chat, "text": msg })) {
                    eprintln!("zyn-watchdog: ALERT could not be delivered at all: {}", self.scrub(&e.to_string()));
                }
            }
            None => eprintln!("zyn-watchdog: ALERT no fallback is configured (ZYN_WATCH_TG_TOKEN); not delivered"),
        }
    }
}

struct Progress {
    seal: Stall,
    anchor: Stall,
    base: Option<(u64, u64)>,
}

fn serve_heartbeat(listen: String, key: Option<String>, last_round: Arc<Mutex<u64>>) {
    let Ok(l) = std::net::TcpListener::bind(&listen) else {
        eprintln!("zyn-watchdog: cannot bind the heartbeat door on {listen}");
        return;
    };
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 1024];
            let n = s.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let authed = key.as_ref().is_none_or(|k| {
                head.lines().any(|l| l.to_ascii_lowercase().starts_with("x-zyn-watch-key:") && l.split_once(':').map(|(_, v)| v.trim()) == Some(k.as_str()))
            });
            let (code, body) = if !head.starts_with("GET /heartbeat") {
                ("404 Not Found", "{}".to_string())
            } else if !authed {
                ("401 Unauthorized", "{}".to_string())
            } else {
                let last = last_round.lock().map(|g| *g).unwrap_or(0);
                // "time" is the last finished round, not the wall clock: a
                // watcher whose loop has hung must look stale.
                ("200 OK", serde_json::json!({ "ok": last > 0, "time": last }).to_string())
            };
            let _ = write!(s, "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        }
    });
}

fn main() {
    let name = env("ZYN_WATCH_NAME").unwrap_or_else(|| "watchdog".into());
    let targets = match parse_targets(&env("ZYN_WATCH_TARGETS").unwrap_or_default()) {
        Ok(t) if !t.is_empty() => t,
        Ok(_) => {
            eprintln!("zyn-watchdog: ZYN_WATCH_TARGETS is empty");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("zyn-watchdog: {e}");
            std::process::exit(1);
        }
    };
    let interval = num("ZYN_WATCH_INTERVAL", 30);
    let tg = match (env("ZYN_WATCH_TG_TOKEN"), env("ZYN_WATCH_TG_CHAT")) {
        (Some(t), Some(c)) => Some((env("ZYN_WATCH_TG_API").unwrap_or_else(|| "https://api.telegram.org".into()), t, c)),
        _ => None,
    };
    let delivery = Delivery {
        agent: agent(),
        relay: env("ZYN_WATCH_RELAY").unwrap_or_else(|| "http://127.0.0.1:8498/alert".into()),
        relay_key: env("ZYN_WATCH_RELAY_KEY"),
        tg,
        name: name.clone(),
    };
    let mut alerter = Alerter::new(Some(delivery), 0);
    alerter.after_failures = num("ZYN_WATCH_AFTER", 2) as u32;
    alerter.stall_secs = u64::MAX / 4; // judged by consecutive bad rounds only
    alerter.remind_secs = num("ZYN_WATCH_REMIND", 3600);

    let key = env("ZYN_WATCH_KEY");
    let last_round = Arc::new(Mutex::new(0u64));
    serve_heartbeat(env("ZYN_WATCH_LISTEN").unwrap_or_else(|| "127.0.0.1:8496".into()), key.clone(), Arc::clone(&last_round));

    let a = agent();
    let mut prog: BTreeMap<String, Progress> = BTreeMap::new();
    eprintln!("zyn-watchdog {name}: watching {} target(s) every {interval}s", targets.len());
    loop {
        let t = now();
        for tg in &targets {
            let result = check(&a, tg, t, interval, key.as_deref(), &mut prog);
            let label = format!("{} ({})", tg.label, kind_name(&tg.kind));
            if let Err(e) = &result {
                eprintln!("zyn-watchdog: {label}: {e}");
            }
            alerter.report(&label, t, result.map(|_| t));
        }
        if let Ok(mut l) = last_round.lock() {
            *l = now();
        }
        if let Some(url) = env("ZYN_WATCH_PING_URL") {
            let _ = a.get(&url).call();
        }
        std::thread::sleep(Duration::from_secs(interval));
    }
}

fn kind_name(k: &Kind) -> &'static str {
    match k {
        Kind::Node => "node",
        Kind::Scan => "zynscan",
        Kind::Health(_) => "health",
        Kind::Http => "http",
        Kind::Relay => "relay",
        Kind::Peer => "peer watcher",
    }
}

fn check(a: &ureq::Agent, t: &Target, now: u64, interval: u64, key: Option<&str>, prog: &mut BTreeMap<String, Progress>) -> Result<(), String> {
    match &t.kind {
        Kind::Node => {
            let status = a
                .post(&t.url)
                .send_json(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"zyn_status","params":[]}))
                .map_err(|e| describe(&e))?
                .into_json::<serde_json::Value>()
                .map_err(|_| "answered with something that is not JSON".to_string())?;
            judge_node(&status)?;
            if let Some((epoch, seq, anchored)) = node_progress(&status) {
                let p = prog.entry(t.label.clone()).or_insert_with(|| Progress {
                    seal: Stall::new(num("ZYN_WATCH_SEAL_SECS", 300)),
                    anchor: Stall::new(num("ZYN_WATCH_ANCHOR_SECS", 7200)),
                    base: None,
                });
                // Intents waiting for a seal: the seq has moved past what it
                // was when the epoch was last seen to change (the seal itself
                // takes one).
                let base = match p.base {
                    Some((e, b)) if e == epoch => b,
                    _ => {
                        p.base = Some((epoch, seq));
                        seq
                    }
                };
                p.seal.observe(epoch, seq > base + 1, now).map_err(|e| format!("seal stalled: {e}"))?;
                p.anchor.observe(anchored, epoch > anchored, now).map_err(|e| format!("anchors stalled: {e}"))?;
            }
            Ok(())
        }
        Kind::Scan => {
            let base = t.url.trim_end_matches('/');
            get_json(a, &format!("{base}/health"), None).and_then(|h| {
                if h.get("ok").and_then(|v| v.as_bool()) == Some(true) { Ok(()) } else { Err("its /health is not ok".to_string()) }
            })?;
            judge_scan(&get_json(a, &format!("{base}/api/summary"), None)?, now, 300)
        }
        Kind::Health(max) => judge_health(&get_json(a, &t.url, None)?, *max),
        Kind::Http => a.get(&t.url).call().map(|_| ()).map_err(|e| describe(&e)),
        Kind::Relay => get_json(a, &t.url, None).map(|_| ()),
        Kind::Peer => judge_peer(&get_json(a, &t.url, key)?, now, interval * 4 + 30),
    }
}
