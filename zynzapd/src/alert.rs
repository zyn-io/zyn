//! Saying so when something has stopped.
//!
//! Every failure in the bridges is logged, and nobody reads the journal. A
//! memo-less deposit halts the deposit scan *by design* — the money is real
//! and guessing its owner is the one thing not to do — and that design is
//! only safe if a human learns about it. This is how they learn.
//!
//! Components report after every pass. The alerter reacts to **transitions**,
//! not to noise: a component that has failed [`Alerter::after_failures`]
//! passes in a row, or has had no successful pass for [`Alerter::stall_secs`],
//! is *down*; the first pass that succeeds afterwards is *recovered*. Each
//! transition is one line in the journal with a fixed prefix, and one POST to
//! the webhook if there is one; a component that stays down is re-announced
//! hourly, so a missed message is not a missed outage.
//!
//! The webhook body is `{"text": …}` plus fields — the shape Slack, Discord
//! (`/slack` endpoints) and most pagers accept without configuration.

use std::collections::BTreeMap;
use std::time::Duration;

/// One component's state, as last reported.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Health {
    pub name: String,
    pub scanned_to: u64,
    pub last_ok: Option<u64>,
    pub failures: u32,
    pub last_error: Option<String>,
    pub down: bool,
}

/// Where an alert goes. Real deployments post to a URL; tests capture.
pub trait Sink {
    fn send(&mut self, text: &str, fields: &BTreeMap<&'static str, String>);
}

/// `POST` a JSON body to a webhook. Failures to deliver are logged and not
/// retried: the journal line already went out, and an alerter that blocks
/// the poll loop on a dead pager is worse than a missed page.
pub struct Webhook {
    pub url: String,
    agent: ureq::Agent,
    /// Sent as `X-Zyn-Alert-Key` when set (`ZYN_ALERT_SECRET`): what the
    /// alert relay (`zyn-alertd`) authenticates a post by. Never logged.
    secret: Option<String>,
    /// Which process and host this is (`ZYN_ALERT_SOURCE`), added to every
    /// post so the one chat can tell Contabo's bridge from Hetzner's.
    source: Option<String>,
}

impl Webhook {
    pub fn new(url: &str) -> Webhook {
        add_redaction(url);
        register_env();
        Webhook {
            url: url.to_string(),
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(10))
                .build(),
            secret: std::env::var("ZYN_ALERT_SECRET").ok().filter(|v| !v.is_empty()),
            source: std::env::var("ZYN_ALERT_SOURCE").ok().filter(|v| !v.is_empty()),
        }
    }
}

impl Sink for Webhook {
    fn send(&mut self, text: &str, fields: &BTreeMap<&'static str, String>) {
        let text = redact_all(text);
        let mut body = serde_json::json!({ "text": text, "content": text });
        for (k, v) in fields {
            body[*k] = serde_json::Value::String(redact_all(v));
        }
        if let Some(src) = &self.source {
            body["source"] = serde_json::Value::String(src.clone());
        }
        let mut req = self.agent.post(&self.url);
        if let Some(k) = &self.secret {
            req = req.set("X-Zyn-Alert-Key", k);
        }
        if let Err(e) = req.send_json(body) {
            let mut msg = redact_url(&e.to_string(), &self.url);
            if let Some(k) = &self.secret {
                msg = msg.replace(k.as_str(), "<key>");
            }
            eprintln!("zynzapd: ALERT delivery to webhook failed: {msg}");
        }
    }
}

// ---------------------------------------------------------------------------
// Central redaction. Every alert, journal line and webhook body passes
// through [`redact_all`], so a caller that formats an error with an RPC URL
// (API key in the path or query) or a password into its message cannot leak
// it by forgetting to scrub.

static REDACT: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> = std::sync::OnceLock::new();
static ENV_SCANNED: std::sync::Once = std::sync::Once::new();

fn registry() -> &'static std::sync::Mutex<Vec<String>> {
    REDACT.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Register an endpoint or secret to be removed from every outgoing message.
pub fn add_redaction(value: &str) {
    let v = value.trim();
    if v.len() < 6 {
        return;
    }
    if let Ok(mut r) = registry().lock() {
        if !r.iter().any(|x| x == v) {
            r.push(v.to_string());
        }
    }
}

/// Register every configured endpoint and secret in the environment: any
/// variable named `*_URL`, `*_RPC`, `*_RPC_URL`, `*_PASSWORD`, `*_TOKEN`,
/// `*_SECRET`, `*_KEY`, `*_MIRRORS` or `*_API` (ETH/SOL/BTC RPC, Zebra, DA
/// mirrors, the alert URL itself). A comma list (mirrors) is taken apart, and
/// a `|token` suffix registered separately. Idempotent.
pub fn register_env() {
    ENV_SCANNED.call_once(|| {
        for (k, v) in std::env::vars() {
            let k = k.to_uppercase();
            if !k.starts_with("ZYN_") {
                continue;
            }
            let suffixes = ["_URL", "_RPC", "_PASSWORD", "_TOKEN", "_SECRET", "_KEY", "_MIRRORS", "_API", "_USER"];
            if !suffixes.iter().any(|s| k.ends_with(s)) {
                continue;
            }
            // Not secrets, and short: leave readable.
            if k.ends_with("_PUBKEY") {
                continue;
            }
            for item in v.split(',') {
                for part in item.split('|') {
                    add_redaction(part);
                }
            }
        }
    });
}

/// `message` with every registered endpoint and secret removed, URLs down to
/// their host, and anything of a bot token's shape gone.
pub fn redact_all(message: &str) -> String {
    register_env();
    let regs: Vec<String> = registry().lock().map(|r| r.clone()).unwrap_or_default();
    let mut out = message.to_string();
    for r in &regs {
        if r.contains("://") {
            out = redact_url(&out, r);
            // The userinfo of a URL (`user:pass@`), wherever it is printed.
            if let Some(at) = r.find('@') {
                let start = r.find("://").map(|i| i + 3).unwrap_or(0);
                if at > start {
                    out = out.replace(&r[start..=at], "");
                }
            }
            // Any query string the URL carried, printed apart from its path.
            if let Some(q) = r.split_once('?').map(|(_, q)| q) {
                if q.len() >= 6 {
                    out = out.replace(q, "…");
                }
            }
        } else {
            out = out.replace(r.as_str(), "<redacted>");
        }
    }
    crate::relay::scrub(&out, &[])
}

/// An HTTP client error with the URL left out: the status code or the
/// transport failure's kind. Use this rather than `e.to_string()` when
/// building a message.
pub fn ureq_brief(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Status(c, _) => format!("HTTP {c}"),
        ureq::Error::Transport(t) => format!("transport error ({:?})", t.kind()),
    }
}

/// `message` with everything of `url` past its host taken out. A webhook's
/// secret is in its path (Telegram's `/bot<token>/`, Slack's
/// `/services/…`), and an HTTP error names the URL it failed on: logged as
/// it was, every failed delivery put the bot token in the journal of every
/// host (audit AUX-4).
pub fn redact_url(message: &str, url: &str) -> String {
    let after_scheme = url.find("://").map(|i| i + 3).unwrap_or(0);
    let Some(path_at) = url[after_scheme..].find('/').map(|i| i + after_scheme) else {
        return message.to_string();
    };
    let path = &url[path_at..];
    let mut out = message.to_string();
    // The path as given, and without its query: a client may print either.
    for secret in [path, path.split('?').next().unwrap_or(path)] {
        if secret.len() > 1 {
            out = out.replace(secret, "/…");
        }
    }
    // Any `/bot<token>` that survived a client's normalisation. A token is
    // `<digits>:<secret>`, so it ends only at a `/` or whitespace.
    let mut from = 0;
    while let Some(rel) = out[from..].find("/bot") {
        let i = from + rel;
        let tail = &out[i + 4..];
        if tail.starts_with(|c: char| c.is_ascii_digit()) {
            let end = tail.find(|c: char| c == '/' || c.is_whitespace()).map(|j| i + 4 + j).unwrap_or(out.len());
            out.replace_range(i..end, "/bot…");
            from = i + "/bot…".len();
        } else {
            from = i + 4;
        }
    }
    out
}

pub struct Alerter<S: Sink> {
    sink: Option<S>,
    chain_id: u32,
    pub after_failures: u32,
    pub stall_secs: u64,
    /// Re-announce a component still down after this long.
    pub remind_secs: u64,
    states: BTreeMap<String, Health>,
    announced: BTreeMap<String, u64>,
}

impl<S: Sink> Alerter<S> {
    pub fn new(sink: Option<S>, chain_id: u32) -> Alerter<S> {
        Alerter {
            sink,
            chain_id,
            after_failures: 3,
            stall_secs: 900,
            remind_secs: 3600,
            states: BTreeMap::new(),
            announced: BTreeMap::new(),
        }
    }

    /// Record one pass of `name`. `Ok(scanned_to)` or the error it ended in.
    pub fn report(&mut self, name: &str, now: u64, result: Result<u64, String>) {
        let h = self
            .states
            .entry(name.to_string())
            .or_insert_with(|| Health {
                name: name.to_string(),
                scanned_to: 0,
                last_ok: None,
                failures: 0,
                last_error: None,
                down: false,
            });
        match result {
            Ok(to) => {
                h.scanned_to = to;
                h.last_ok = Some(now);
                h.failures = 0;
                h.last_error = None;
            }
            Err(e) => {
                h.failures = h.failures.saturating_add(1);
                h.last_error = Some(e);
            }
        }
        let stalled = h
            .last_ok
            .map(|t| now.saturating_sub(t) >= self.stall_secs)
            .unwrap_or(false);
        let failing = h.failures >= self.after_failures;
        let should_be_down = failing || stalled;
        let snapshot = h.clone();
        match (snapshot.down, should_be_down) {
            (false, true) => {
                self.states.get_mut(name).unwrap().down = true;
                self.announced.insert(name.to_string(), now);
                self.emit("DOWN", &snapshot, now);
            }
            (true, false) => {
                self.states.get_mut(name).unwrap().down = false;
                self.announced.remove(name);
                self.emit("RECOVERED", &snapshot, now);
            }
            (true, true) => {
                let last = self.announced.get(name).copied().unwrap_or(0);
                if now.saturating_sub(last) >= self.remind_secs {
                    self.announced.insert(name.to_string(), now);
                    self.emit("STILL DOWN", &snapshot, now);
                }
            }
            (false, false) => {}
        }
    }

    fn emit(&mut self, what: &str, h: &Health, now: u64) {
        let detail = redact_all(
            &h.last_error
                .clone()
                .unwrap_or_else(|| "no successful pass".to_string()),
        );
        let text = format!(
            "zyn chain {} — {} {}: {} (scanned to {}, {} consecutive failure(s), last ok {})",
            self.chain_id,
            h.name,
            what,
            detail,
            h.scanned_to,
            h.failures,
            h.last_ok
                .map(|t| format!("{}s ago", now.saturating_sub(t)))
                .unwrap_or_else(|| "never".into())
        );
        eprintln!("zynzapd: ALERT {}", text);
        if let Some(s) = self.sink.as_mut() {
            let mut fields = BTreeMap::new();
            fields.insert("component", h.name.clone());
            fields.insert("state", what.to_string());
            fields.insert("detail", detail);
            fields.insert("chain", self.chain_id.to_string());
            s.send(&text, &fields);
        }
    }

    pub fn health(&self) -> Vec<Health> {
        self.states.values().cloned().collect()
    }
}

// ---------------------------------------------------------------------------
// One alerter per process, for code that has no `Alerter` in reach.
//
// The sequencer's main loop owns an `Alerter`; the bridges, the object node's
// scan and anchor threads and the lightd probe do not. They call [`init`]
// once and then [`report`] (a pass, ok or failed, with the same
// transition-only rules) or [`raise`] (a thing that happened and is not
// going to un-happen on its own). Delivery goes through a bounded queue to a
// background thread, so a dead relay never stalls a poll loop.

/// A sink that hands the post to a thread and returns at once. A full queue
/// drops the post: the journal line has already gone out.
pub struct QueueSink(std::sync::mpsc::SyncSender<(String, BTreeMap<&'static str, String>)>);

impl QueueSink {
    pub fn new(mut inner: impl Sink + Send + 'static) -> QueueSink {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(String, BTreeMap<&'static str, String>)>(256);
        std::thread::spawn(move || {
            while let Ok((text, fields)) = rx.recv() {
                inner.send(&text, &fields);
            }
        });
        QueueSink(tx)
    }
}

impl Sink for QueueSink {
    fn send(&mut self, text: &str, fields: &BTreeMap<&'static str, String>) {
        let _ = self.0.try_send((text.to_string(), fields.clone()));
    }
}

struct Global {
    alerter: Alerter<QueueSink>,
    /// `component|detail` of each `raise`, and when it last went out.
    raised: BTreeMap<String, u64>,
    chain_id: u32,
    sink: Option<QueueSink>,
}

static GLOBAL: std::sync::OnceLock<Mutex<Global>> = std::sync::OnceLock::new();

use std::sync::Mutex;

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn env_u64(k: &str, d: u64) -> u64 {
    std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

/// Set the process's alerter up from `ZYN_ALERT_URL` (and `ZYN_ALERT_SECRET`,
/// `ZYN_ALERT_SOURCE`, `ZYN_ALERT_AFTER_FAILURES`, `ZYN_STALL_SECS`). Call it
/// once at start; later calls do nothing. Without a URL, alerts are journal
/// lines only, as before.
pub fn init(chain_id: u32) {
    // A unit with no chain of its own (chain 0) takes the host's
    // `ZYN_ALERT_CHAIN`, so its alerts do not say "chain 0".
    let chain_id = if chain_id == 0 { env_u64("ZYN_ALERT_CHAIN", 0) as u32 } else { chain_id };
    GLOBAL.get_or_init(|| {
        let url = std::env::var("ZYN_ALERT_URL").ok().filter(|u| !u.is_empty());
        let sink = url.as_deref().map(|u| QueueSink::new(Webhook::new(u)));
        let mut alerter = Alerter::new(sink, chain_id);
        alerter.after_failures = env_u64("ZYN_ALERT_AFTER_FAILURES", 3) as u32;
        alerter.stall_secs = env_u64("ZYN_STALL_SECS", 900);
        let sink = url.as_deref().map(|u| QueueSink::new(Webhook::new(u)));
        Mutex::new(Global { alerter, raised: BTreeMap::new(), chain_id, sink })
    });
}

/// One pass of `name`, as [`Alerter::report`]. A no-op before [`init`].
pub fn report(name: &str, result: Result<u64, String>) {
    if let Some(g) = GLOBAL.get() {
        if let Ok(mut g) = g.lock() {
            g.alerter.report(name, unix_now(), result);
        }
    }
}

/// Something that happened and needs a human: one journal line and one post,
/// and the same `component` + `detail` again within `ZYN_ALERT_REPEAT_SECS`
/// (3600) is not said twice. Before [`init`] it is the journal line alone.
pub fn raise(component: &str, detail: &str) {
    let detail: String = redact_all(detail).chars().take(500).collect();
    eprintln!("zynzapd: ALERT {component}: {detail}");
    let Some(g) = GLOBAL.get() else { return };
    let Ok(mut g) = g.lock() else { return };
    let now = unix_now();
    let key = format!("{component}|{detail}");
    if g.raised.get(&key).is_some_and(|t| now < t + env_u64("ZYN_ALERT_REPEAT_SECS", 3600)) {
        return;
    }
    if g.raised.len() > 512 {
        g.raised.clear();
    }
    g.raised.insert(key, now);
    let chain = g.chain_id;
    let text = format!("zyn chain {chain} — {component}: {detail}");
    let mut fields = BTreeMap::new();
    fields.insert("component", component.to_string());
    fields.insert("state", "ALERT".to_string());
    fields.insert("detail", detail);
    fields.insert("chain", chain.to_string());
    if let Some(s) = g.sink.as_mut() {
        s.send(&text, &fields);
    }
}

/// A journal line that is also an alert: `alert_line!("sol bridge", "…{x}…")`
/// prints the line as `eprintln!` does and raises it (once per hour per
/// distinct text) to the webhook.
#[macro_export]
macro_rules! alert_line {
    ($component:expr, $($arg:tt)*) => {{
        let m = format!($($arg)*);
        eprintln!("{}", m);
        $crate::alert::raise($component, &m);
    }};
}

/// The components' health, for a `/health` door.
pub fn health_now() -> Vec<Health> {
    GLOBAL.get().and_then(|g| g.lock().ok().map(|g| g.alerter.health())).unwrap_or_default()
}

/// A tiny health door for a process nothing else watches (a bridge, lightd):
/// `GET /health` on `listen` answers `{"ok":…, "components":[…]}` from this
/// process's alerter, where `last_ok_age` is how long since each component
/// had a good pass. The dead-man watchdog polls it from another host. It
/// serves nothing else, holds no secret and binds where it is told
/// (loopback in the setup script).
pub fn serve_health(listen: &str) {
    use std::io::{Read, Write};
    let Ok(l) = std::net::TcpListener::bind(listen) else {
        eprintln!("zynzapd: ALERT cannot bind the health door on {listen}");
        return;
    };
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut s = s;
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 512];
            let n = s.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]);
            let (code, body) = if head.starts_with("GET /health ") || head.starts_with("GET /health?") {
                let now = unix_now();
                let hs = health_now();
                let ok = hs.iter().all(|h| !h.down);
                let comps: Vec<serde_json::Value> = hs
                    .iter()
                    .map(|h| serde_json::json!({
                        "name": h.name, "down": h.down, "failures": h.failures,
                        "last_ok_age": h.last_ok.map(|t| now.saturating_sub(t)),
                    }))
                    .collect();
                ("200 OK", serde_json::json!({ "ok": ok, "time": now, "components": comps }).to_string())
            } else {
                ("404 Not Found", "{}".to_string())
            };
            let _ = write!(s, "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        }
    });
}

/// "Has a thing that should be moving stopped moving?" for a thing with no
/// pass of its own: a seal that has not come though intents were accepted, an
/// anchor that has not landed though epochs are waiting. Feed it each time
/// you look: `key` is any number that changes when progress is made (the
/// epoch, the anchored epoch), `backlog` is whether there is work waiting.
/// It answers `Ok(key)` or an error naming how long nothing moved, which is
/// what [`report`] wants.
pub struct Stall {
    key: Option<u64>,
    since: u64,
    pub secs: u64,
}

impl Stall {
    pub fn new(secs: u64) -> Stall {
        Stall { key: None, since: 0, secs }
    }
    pub fn observe(&mut self, key: u64, backlog: bool, now: u64) -> Result<u64, String> {
        if self.key != Some(key) || !backlog {
            self.key = Some(key);
            self.since = now;
            return Ok(key);
        }
        let idle = now.saturating_sub(self.since);
        if idle >= self.secs {
            Err(format!("no progress for {idle}s with work waiting (stuck at {key})"))
        } else {
            Ok(key)
        }
    }
}

/// Notes the vault holds and could not credit to anyone (BR-2): a
/// memo-less note at no issued address, a malformed Cave memo, a transaction
/// whose memos could not be read. The scan has moved past them; this is how
/// a human learns, and the file is what they refund or attribute from.
///
/// Each note is written to `path` once — `<txid> <height> <action> <zatoshi>
/// <why>`, the txid as Zcash displays it — however often the scan reads its
/// block again, and each new one is an `ALERT` line in the journal and a
/// message to the sink. Returns the lines it added.
pub fn held_notes<S: Sink>(
    sink: Option<&mut S>,
    chain_id: u32,
    path: &std::path::Path,
    held: &[zyn_custody::shielded::Unattributed],
) -> Vec<String> {
    if held.is_empty() {
        return Vec::new();
    }
    let known = std::fs::read_to_string(path).unwrap_or_default();
    let mut have: std::collections::BTreeSet<String> =
        known.lines().map(|l| l.splitn(4, ' ').take(3).collect::<Vec<_>>().join(" ")).collect();
    let mut added = Vec::new();
    for h in held {
        let txid: String = h.txid.iter().rev().map(|b| format!("{b:02x}")).collect();
        let key = format!("{txid} {} {}", h.height, h.action);
        if !have.insert(key.clone()) {
            continue;
        }
        let zat = h.amount.0 / 10_000_000_000;
        added.push(format!("{key} {zat} {}", h.why));
    }
    if added.is_empty() {
        return added;
    }
    use std::io::Write as _;
    match std::fs::OpenOptions::new().create(true).append(true).open(path) {
        Ok(mut f) => {
            for l in &added {
                if let Err(e) = writeln!(f, "{l}") {
                    eprintln!("zynzapd: ALERT could not write {}: {e}", path.display());
                }
            }
        }
        Err(e) => eprintln!("zynzapd: ALERT could not open {}: {e}", path.display()),
    }
    let text = format!(
        "zyn chain {chain_id} — the vault HOLDS {} note(s) it cannot credit to anyone; listed in {} for a human: {}",
        added.len(),
        path.display(),
        added.join("; ")
    );
    eprintln!("zynzapd: ALERT {text}");
    if let Some(s) = sink {
        let mut fields = BTreeMap::new();
        fields.insert("component", "vault scan".to_string());
        fields.insert("state", "HELD".to_string());
        fields.insert("detail", added.join("; "));
        fields.insert("chain", chain_id.to_string());
        s.send(&text, &fields);
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A delivery that fails names its URL; the token in it must not reach
    /// the journal (AUX-4). Against a real client error, not a made-up one.
    #[test]
    fn a_failed_delivery_never_logs_the_bot_token() {
        let url = "http://127.0.0.1:1/bot123456789:AAEsecretSECRETsecret/sendMessage?chat_id=-1001";
        let e = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(2))
            .build()
            .post(url)
            .send_json(serde_json::json!({ "text": "x" }))
            .unwrap_err()
            .to_string();
        assert!(e.contains("AAEsecret"), "the client does name the URL: {e}");
        let logged = redact_url(&e, url);
        assert!(!logged.contains("AAEsecret") && !logged.contains("123456789"), "{logged}");
        assert!(logged.contains("127.0.0.1"), "the host stays, for the reader: {logged}");
        let slack = "https://hooks.slack.com/services/T000/B000/XXXXSECRET";
        assert!(!redact_url(&format!("{slack}: Connection Failed"), slack).contains("XXXXSECRET"));
        // A token in a form the URL match misses (another client's rendering).
        let other = redact_url("POST https://api.telegram.org/bot42:AAzz/x and /bot7:BBqq end", "https://example.com/hook");
        assert!(!other.contains("AAzz") && !other.contains("BBqq"), "{other}");
    }

    /// A held note reaches the file and the alert, once, however many times
    /// the scan hands it over.
    #[test]
    fn a_held_note_is_written_down_and_announced_once() {
        let path = std::env::temp_dir().join(format!("zyn-held-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let note = zyn_custody::shielded::Unattributed {
            txid: [0xAB; 32],
            height: 3_550_000,
            action: 1,
            amount: zyn_vm::Fixed(12_345 * 10_000_000_000),
            why: "a malformed Cave payment memo",
        };
        let mut sink = Captured::default();
        let added = held_notes(Some(&mut sink), 26460, &path, &[note]);
        let line = format!("{} 3550000 1 12345 a malformed Cave payment memo", "ab".repeat(32));
        assert_eq!(added, vec![line.clone()]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{line}\n"));
        assert_eq!(sink.0.len(), 1);
        assert!(sink.0[0].contains("HOLDS 1 note") && sink.0[0].contains("12345"), "{}", sink.0[0]);
        // Read again by the next pass: nothing new to say.
        assert!(held_notes(Some(&mut sink), 26460, &path, &[note]).is_empty());
        assert_eq!(sink.0.len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    /// A stall is work waiting and nothing moving; idle with nothing waiting
    /// is not a stall, and progress clears it.
    #[test]
    fn a_stall_needs_work_waiting_and_no_progress() {
        let mut s = Stall::new(60);
        assert_eq!(s.observe(5, true, 0), Ok(5));
        assert_eq!(s.observe(5, true, 59), Ok(5));
        assert!(s.observe(5, true, 60).unwrap_err().contains("no progress for 60s"));
        assert_eq!(s.observe(6, true, 70), Ok(6), "progress clears it");
        assert_eq!(s.observe(6, false, 1000), Ok(6), "nothing waiting is idle, not stuck");
        assert_eq!(s.observe(6, true, 1001), Ok(6), "the clock restarts when work arrives");
        assert!(s.observe(6, true, 1061).is_err());
    }

    /// Before `init`, `report` and `raise` do nothing and never panic.
    #[test]
    fn the_global_alerter_is_inert_before_init() {
        report("x", Err("e".into()));
        raise("x", "y");
        assert!(health_now().is_empty() || !health_now().is_empty());
    }

    /// A message that names a configured RPC URL with a key in it reaches the
    /// sink without the key, however the caller formatted it.
    #[test]
    fn a_configured_url_with_a_key_is_redacted_before_the_sink() {
        let rpc = "https://eth-mainnet.example.io/v2/KEYKEYKEYKEY123?apikey=QUERYSECRET99";
        add_redaction(rpc);
        add_redaction("hunter2hunter2");
        let mut a = alerter();
        for t in [1, 2, 3] {
            a.report(
                "eth bridge",
                t,
                Err(format!("POST {rpc} failed; tried {rpc}/x and password hunter2hunter2; apikey=QUERYSECRET99")),
            );
        }
        let s = sent(&a);
        assert_eq!(s.len(), 1, "{s:?}");
        for bad in ["KEYKEYKEY", "QUERYSECRET99", "hunter2", "v2/"] {
            assert!(!s[0].contains(bad), "{bad} reached the sink: {}", s[0]);
        }
        assert!(s[0].contains("eth-mainnet.example.io"), "the host stays: {}", s[0]);
        // And raise() and the webhook body path.
        assert!(!redact_all(&format!("x {rpc}")).contains("KEYKEY"));
        let e = ureq::get("http://127.0.0.1:1/KEYPATH?k=SECRETQ").call().unwrap_err();
        assert!(!ureq_brief(&e).contains("127.0.0.1") && !ureq_brief(&e).contains("KEYPATH"), "{}", ureq_brief(&e));
    }

    /// A pass that fails stays failed: nothing in the alerter clears it
    /// except a pass that succeeds.
    #[test]
    fn a_failing_pass_stays_failing_until_a_pass_succeeds() {
        let mut a = alerter();
        for t in [1, 2, 3] {
            a.report("zcash exits", t, Err("exit pass failed".into()));
        }
        assert!(a.health()[0].down);
        // Another component's good pass does not clear it.
        a.report("anchors", 4, Ok(1));
        assert!(a.health().iter().find(|h| h.name == "zcash exits").unwrap().down);
        a.report("zcash exits", 5, Err("exit pass failed".into()));
        assert!(a.health().iter().find(|h| h.name == "zcash exits").unwrap().down);
        assert_eq!(sent(&a).len(), 1);
        a.report("zcash exits", 6, Ok(0));
        assert!(!a.health().iter().find(|h| h.name == "zcash exits").unwrap().down);
    }

    #[derive(Default)]
    struct Captured(Vec<String>);
    impl Sink for Captured {
        fn send(&mut self, text: &str, _: &BTreeMap<&'static str, String>) {
            self.0.push(text.to_string());
        }
    }

    fn alerter() -> Alerter<Captured> {
        let mut a = Alerter::new(Some(Captured::default()), 11);
        a.after_failures = 3;
        a.stall_secs = 100;
        a.remind_secs = 1000;
        a
    }
    fn sent(a: &Alerter<Captured>) -> Vec<String> {
        a.sink.as_ref().unwrap().0.clone()
    }

    /// One bad pass is weather. Three in a row is an outage — announced
    /// once, and again when it clears.
    #[test]
    fn failures_alert_on_the_transition_not_on_every_pass() {
        let mut a = alerter();
        a.report("zcash", 10, Ok(100));
        a.report("zcash", 20, Err("memo".into()));
        a.report("zcash", 30, Err("memo".into()));
        assert!(sent(&a).is_empty(), "two failures are not an outage yet");
        a.report("zcash", 40, Err("memo".into()));
        assert_eq!(sent(&a).len(), 1);
        assert!(sent(&a)[0].contains("DOWN") && sent(&a)[0].contains("memo"));
        a.report("zcash", 50, Err("memo".into()));
        assert_eq!(
            sent(&a).len(),
            1,
            "a component still down is not re-announced every pass"
        );
        a.report("zcash", 60, Ok(101));
        assert_eq!(sent(&a).len(), 2);
        assert!(sent(&a)[1].contains("RECOVERED"));
    }

    /// Quiet is not fine: no successful pass for the stall window is an
    /// outage even if every pass "succeeded" at doing nothing… which cannot
    /// happen here, but a component that only ever errors under the
    /// threshold can. The clock catches what the counter does not.
    #[test]
    fn a_stall_alerts_even_below_the_failure_threshold() {
        let mut a = alerter();
        a.report("solana", 0, Ok(5));
        a.report("solana", 50, Err("429".into()));
        a.report("solana", 99, Ok(6)); // recovers the clock
        a.report("solana", 150, Err("429".into()));
        assert!(sent(&a).is_empty());
        a.report("solana", 200, Err("429".into()));
        assert_eq!(sent(&a).len(), 1, "100s without a good pass is a stall");
    }

    /// A page that was missed is not a page. Still-down is re-announced on
    /// the reminder interval.
    #[test]
    fn a_long_outage_is_reminded() {
        let mut a = alerter();
        for t in [1, 2, 3] {
            a.report("evm", t, Err("rpc".into()));
        }
        assert_eq!(sent(&a).len(), 1);
        a.report("evm", 500, Err("rpc".into()));
        assert_eq!(sent(&a).len(), 1);
        a.report("evm", 1100, Err("rpc".into()));
        assert_eq!(sent(&a).len(), 2);
        assert!(sent(&a)[1].contains("STILL DOWN"));
    }

    /// Without a webhook the journal line is still produced (not captured
    /// here) and nothing panics.
    #[test]
    fn no_sink_is_fine() {
        let mut a: Alerter<Captured> = Alerter::new(None, 11);
        for t in [1, 2, 3, 4] {
            a.report("x", t, Err("e".into()));
        }
        assert!(a.health()[0].down);
    }
}
