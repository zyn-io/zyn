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
}

impl Webhook {
    pub fn new(url: &str) -> Webhook {
        Webhook {
            url: url.to_string(),
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(10))
                .build(),
        }
    }
}

impl Sink for Webhook {
    fn send(&mut self, text: &str, fields: &BTreeMap<&'static str, String>) {
        let mut body = serde_json::json!({ "text": text, "content": text });
        for (k, v) in fields {
            body[*k] = serde_json::Value::String(v.clone());
        }
        if let Err(e) = self.agent.post(&self.url).send_json(body) {
            eprintln!("zynzapd: ALERT delivery to webhook failed: {}", redact_url(&e.to_string(), &self.url));
        }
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
        let detail = h
            .last_error
            .clone()
            .unwrap_or_else(|| "no successful pass".to_string());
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
