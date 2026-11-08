//! The alert relay: webhook posts in, Telegram messages out.
//!
//! Every Zyn process posts `{"text": …, "component": …, "state": …, …}` to
//! `ZYN_ALERT_URL` (see `alert.rs`). This module is what answers that URL and
//! turns the post into one message to one owner chat. It is a separate
//! program from `zyn-tgbot` on purpose: the bot long-polls Telegram, answers
//! questions and holds the polling slot (only one process may poll a bot);
//! the relay listens for posts, speaks to Telegram only to send, and is the
//! one thing every host's env points at. A flaw in either does not take the
//! other down.
//!
//! What it guarantees:
//! * **Authenticated.** A post without the shared secret in `X-Zyn-Alert-Key`
//!   is answered 401 and costs nothing.
//! * **Bounded.** Bodies over [`MAX_BODY`] get 413, malformed JSON 400, slow
//!   clients time out, and only [`MAX_CONNECTIONS`] are served at once.
//! * **Quiet under repetition.** The same alert inside the de-duplication
//!   window is counted, not sent; when the window ends the count goes out as
//!   one message ("repeated N times"). 10,000 identical posts are one message
//!   and one count.
//! * **Rate-limited.** However many *different* alerts arrive, at most a
//!   burst and then a steady few a minute reach the chat; the rest are
//!   counted and summarised.
//! * **Secret-safe.** The bot token, the shared secret and anything shaped
//!   like a bot token are removed from every message and every log line,
//!   and no response body ever contains a byte of the request.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MAX_BODY: usize = 8 * 1024;
pub const MAX_HEAD: usize = 8 * 1024;
pub const MAX_CONNECTIONS: usize = 64;
/// Connections one address may hold before it has authenticated.
pub const MAX_PENDING_PER_IP: usize = 8;
/// A whole request, accept to last byte, or the connection is cut: the
/// deadline is absolute, so a client dripping a byte at a time gets no more
/// than this however it paces itself.
pub const CONN_DEADLINE: Duration = Duration::from_secs(5);
/// Telegram refuses messages over 4096 characters; the relay stays well
/// under so a long detail is cut, not refused.
pub const MAX_MESSAGE_CHARS: usize = 1500;
const MAX_FIELD_CHARS: usize = 600;
const MAX_TRACKED: usize = 1024;

/// An alert as the relay understands it, already cleaned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    pub text: String,
    pub key: String,
}

fn clean(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control() || *c == '\n').take(max).collect()
}

/// Remove every secret from `s`: the configured ones exactly, and any
/// `<digits>:<token>` run of bot-token shape wherever it appears.
pub fn scrub(s: &str, secrets: &[String]) -> String {
    let mut out = s.to_string();
    for sec in secrets {
        if sec.len() >= 4 {
            out = out.replace(sec.as_str(), "<secret>");
        }
    }
    // A bot token: 6+ digits, ':', 20+ of [A-Za-z0-9_-].
    let b: Vec<char> = out.chars().collect();
    let mut res = String::with_capacity(out.len());
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() && (i == 0 || !b[i - 1].is_ascii_digit()) {
            let mut j = i;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j - i >= 6 && j < b.len() && b[j] == ':' {
                let mut k = j + 1;
                while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == '_' || b[k] == '-') {
                    k += 1;
                }
                if k - (j + 1) >= 20 {
                    res.push_str("<token>");
                    i = k;
                    continue;
                }
            }
        }
        res.push(b[i]);
        i += 1;
    }
    res
}

/// Parse a webhook body. `Err` is the reason, safe to log (it names no byte
/// of the body).
pub fn parse_alert(body: &[u8], secrets: &[String]) -> Result<Alert, &'static str> {
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| "not JSON")?;
    let obj = v.as_object().ok_or("not a JSON object")?;
    let get = |k: &str| obj.get(k).and_then(|x| x.as_str()).map(|s| clean(s, MAX_FIELD_CHARS)).filter(|s| !s.is_empty());
    let text = get("text").or_else(|| get("content"));
    let (component, state, detail) = (get("component"), get("state"), get("detail"));
    if text.is_none() && component.is_none() {
        return Err("no text and no component");
    }
    let chain = match obj.get("chain") {
        Some(serde_json::Value::String(s)) => clean(s, 12),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let source = get("source").map(|s| clean(&s, 80));
    let mut text = text.unwrap_or_else(|| {
        format!(
            "{} {}: {}",
            component.clone().unwrap_or_default(),
            state.clone().unwrap_or_default(),
            detail.clone().unwrap_or_default()
        )
    });
    if let Some(src) = &source {
        text = format!("[{src}] {text}");
    }
    let text = scrub(&text, secrets);
    // What makes two posts "the same alert": where it came from, which
    // component, what state, and the text. Different held deposits differ in
    // text, so a second one is never swallowed as a repeat of the first.
    let key = format!(
        "{}|{}|{}|{}|{}",
        source.unwrap_or_default(),
        chain,
        component.unwrap_or_default(),
        state.unwrap_or_default(),
        text
    );
    Ok(Alert { text, key })
}

/// What the relay decided to send, and when.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Out(pub String);

struct Entry {
    last_sent: u64,
    suppressed: u64,
    text: String,
}

/// De-duplication and rate limiting, with no clock and no network of its
/// own: callers pass `now` and send what comes back.
pub struct Core {
    pub dedupe_secs: u64,
    entries: BTreeMap<String, Entry>,
    /// Token bucket, in thousandths of a message.
    tokens: u64,
    burst: u64,
    refill_per_sec: u64,
    last_refill: u64,
    /// Alerts the rate limit held back since the last summary.
    limited: u64,
    last_limit_note: u64,
    pub accepted: u64,
    pub sent: u64,
}

impl Core {
    pub fn new(dedupe_secs: u64, burst: u64, per_minute: u64) -> Core {
        Core {
            dedupe_secs,
            entries: BTreeMap::new(),
            tokens: burst.max(1) * 1000,
            burst: burst.max(1),
            refill_per_sec: per_minute * 1000 / 60,
            last_refill: 0,
            limited: 0,
            last_limit_note: 0,
            accepted: 0,
            sent: 0,
        }
    }

    fn refill(&mut self, now: u64) {
        if self.last_refill == 0 {
            self.last_refill = now;
        }
        let dt = now.saturating_sub(self.last_refill);
        self.tokens = (self.tokens + dt * self.refill_per_sec).min(self.burst * 1000);
        self.last_refill = now;
    }

    fn take_token(&mut self, now: u64) -> bool {
        self.refill(now);
        if self.tokens >= 1000 {
            self.tokens -= 1000;
            true
        } else {
            false
        }
    }

    /// One alert arrived. Returns the messages to send now (zero or one,
    /// plus a rate-limit note when one is due).
    pub fn accept(&mut self, a: &Alert, now: u64) -> Vec<Out> {
        self.accepted += 1;
        let mut out = Vec::new();
        if let Some(e) = self.entries.get_mut(&a.key) {
            if now < e.last_sent.saturating_add(self.dedupe_secs) {
                e.suppressed += 1;
                return out;
            }
        }
        // New, or its window has ended: it goes out, carrying the count of
        // what it swallowed meanwhile.
        let swallowed = self.entries.get(&a.key).map(|e| e.suppressed).unwrap_or(0);
        if self.take_token(now) {
            let text = if swallowed > 0 {
                format!("{}\n(repeated {} more time(s) since the last message)", a.text, swallowed)
            } else {
                a.text.clone()
            };
            out.push(Out(trim(&text)));
            self.sent += 1;
            if self.entries.len() >= MAX_TRACKED && !self.entries.contains_key(&a.key) {
                // Forget the longest-quiet entry: a flood of distinct alerts
                // must not grow this without bound.
                if let Some(old) = self.entries.iter().min_by_key(|(_, e)| e.last_sent).map(|(k, _)| k.clone()) {
                    self.entries.remove(&old);
                }
            }
            self.entries.insert(a.key.clone(), Entry { last_sent: now, suppressed: 0, text: a.text.clone() });
        } else {
            self.limited += 1;
        }
        out.extend(self.limit_note(now));
        out
    }

    fn limit_note(&mut self, now: u64) -> Option<Out> {
        if self.limited == 0 || now < self.last_limit_note + 60 {
            return None;
        }
        self.refill(now);
        if self.tokens < 1000 {
            return None;
        }
        self.tokens -= 1000;
        let n = std::mem::take(&mut self.limited);
        self.last_limit_note = now;
        self.sent += 1;
        Some(Out(format!("{n} more alert(s) were held back by the relay's rate limit; check the journals")))
    }

    /// Called on a timer: closes windows that ended with repeats counted,
    /// and sends the held-back note when the limit has eased.
    pub fn tick(&mut self, now: u64) -> Vec<Out> {
        let mut out = Vec::new();
        let due: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| e.suppressed > 0 && now >= e.last_sent.saturating_add(self.dedupe_secs))
            .map(|(k, _)| k.clone())
            .collect();
        for k in due {
            if !self.take_token(now) {
                break;
            }
            if let Some(e) = self.entries.get_mut(&k) {
                let n = std::mem::take(&mut e.suppressed);
                e.last_sent = now;
                out.push(Out(trim(&format!("{}\n(repeated {} more time(s) in the last {}s)", e.text, n, self.dedupe_secs))));
                self.sent += 1;
            }
        }
        out.extend(self.limit_note(now));
        out
    }
}

fn trim(s: &str) -> String {
    s.chars().take(MAX_MESSAGE_CHARS).collect()
}

/// Where messages end up.
pub trait Deliver: Send + Sync {
    fn deliver(&self, text: &str) -> Result<(), String>;
}

/// Telegram's `sendMessage`, to one chat. `api` is `https://api.telegram.org`
/// (tests point it at a local fake).
pub struct Telegram {
    pub api: String,
    pub token: String,
    pub chat: String,
    agent: ureq::Agent,
}

impl Telegram {
    pub fn new(api: &str, token: &str, chat: &str) -> Telegram {
        Telegram {
            api: api.trim_end_matches('/').to_string(),
            token: token.to_string(),
            chat: chat.to_string(),
            agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(15)).build(),
        }
    }
}

impl Deliver for Telegram {
    fn deliver(&self, text: &str) -> Result<(), String> {
        let url = format!("{}/bot{}/sendMessage", self.api, self.token);
        // Plain text, no parse mode: nothing in an alert can be markup, so
        // nothing in one can make Telegram refuse the message.
        let body = serde_json::json!({ "chat_id": self.chat, "text": text, "disable_web_page_preview": true });
        match self.agent.post(&url).send_json(body) {
            Ok(_) => Ok(()),
            Err(e) => Err(scrub(&e.to_string(), &[self.token.clone()])),
        }
    }
}

pub struct Config {
    pub secret: String,
    pub dedupe_secs: u64,
    pub burst: u64,
    pub per_minute: u64,
}

pub struct Relay {
    cfg: Config,
    secrets: Vec<String>,
    core: Mutex<Core>,
    queue: Mutex<VecDeque<String>>,
    deliver: Arc<dyn Deliver>,
    slots: Arc<Slots>,
    pub rejected_auth: AtomicUsize,
    pub delivered: AtomicUsize,
    pub failed: AtomicUsize,
    last_delivery: Mutex<Option<u64>>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Constant-time equality, so response time does not leak how much of a
/// guessed secret matched.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut d = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        d |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    d == 0
}

/// Connection slots: a global cap, claimed atomically, and a cap per address
/// on connections that have not yet shown the secret. Over its share, an
/// address's *oldest* unauthenticated connection is closed to make room for
/// the newest, so a crowd of slow clients from one address can neither hold
/// slots forever nor keep that address's own authenticated post out.
/// Released on every path by the guard's `Drop`.
pub struct Slots {
    total: AtomicUsize,
    max: usize,
    per_ip: usize,
    next_id: AtomicUsize,
    #[allow(clippy::type_complexity)]
    pending: Mutex<std::collections::HashMap<std::net::IpAddr, Vec<(usize, Option<TcpStream>)>>>,
}

pub struct Guard {
    slots: Arc<Slots>,
    ip: std::net::IpAddr,
    id: usize,
}

impl Slots {
    pub fn new(max: usize, per_ip: usize) -> Arc<Slots> {
        Arc::new(Slots {
            total: AtomicUsize::new(0),
            max,
            per_ip,
            next_id: AtomicUsize::new(0),
            pending: Mutex::new(Default::default()),
        })
    }

    /// `None` when the box is full. `stream` is a handle to the connection,
    /// used only to close it if it is evicted.
    pub fn claim(self: &Arc<Self>, ip: std::net::IpAddr, stream: Option<TcpStream>) -> Option<Guard> {
        if self.total.fetch_add(1, Ordering::SeqCst) >= self.max {
            self.total.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut m) = self.pending.lock() {
            let list = m.entry(ip).or_default();
            while list.len() >= self.per_ip.max(1) {
                let (_, old) = list.remove(0);
                if let Some(o) = old {
                    let _ = o.shutdown(std::net::Shutdown::Both);
                }
            }
            list.push((id, stream));
        }
        Some(Guard { slots: Arc::clone(self), ip, id })
    }

    pub fn in_use(&self) -> usize {
        self.total.load(Ordering::SeqCst)
    }

    pub fn pending_for(&self, ip: std::net::IpAddr) -> usize {
        self.pending.lock().map(|m| m.get(&ip).map_or(0, |l| l.len())).unwrap_or(0)
    }

    fn release_pending(&self, ip: std::net::IpAddr, id: usize) {
        if let Ok(mut m) = self.pending.lock() {
            if let Some(l) = m.get_mut(&ip) {
                l.retain(|(i, _)| *i != id);
                if l.is_empty() {
                    m.remove(&ip);
                }
            }
        }
    }
}

impl Guard {
    /// The client showed the secret: it no longer counts against its
    /// address's unauthenticated share and cannot be evicted by it (it still
    /// holds a global slot, and the deadline still applies).
    pub fn authenticated(&mut self) {
        self.slots.release_pending(self.ip, self.id);
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.slots.release_pending(self.ip, self.id);
        self.slots.total.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Req {
    method: String,
    path: String,
    body: Vec<u8>,
}

fn respond(s: &mut TcpStream, code: &str, body: &str) {
    let _ = write!(
        s,
        "HTTP/1.1 {code}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
}

/// One read, within what is left of the connection's deadline.
fn read_by(s: &mut TcpStream, deadline: Instant, buf: &mut [u8]) -> Result<usize, &'static str> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("408 Request Timeout");
    }
    s.set_read_timeout(Some(left)).map_err(|_| "408 Request Timeout")?;
    s.read(buf).map_err(|_| "408 Request Timeout")
}

/// Read one request, bounded in size and in time. `on_head` sees the method,
/// path and key as soon as the headers are in and before any body is read; an
/// `Err` from it is the status to answer with.
fn read_req(
    s: &mut TcpStream,
    deadline: Instant,
    on_head: &mut dyn FnMut(&str, &str, Option<&str>) -> Result<(), &'static str>,
) -> Result<Req, &'static str> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > MAX_HEAD {
            return Err("431 Request Header Fields Too Large");
        }
        let n = read_by(s, deadline, &mut chunk)?;
        if n == 0 {
            return Err("400 Bad Request");
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let mut len: Option<usize> = None;
    let mut key = None;
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "content-length" => len = v.parse().ok().or(Some(usize::MAX)),
            "x-zyn-alert-key" => key = Some(v.to_string()),
            _ => {}
        }
    }
    on_head(&method, &path, key.as_deref())?;
    if method != "POST" {
        return Ok(Req { method, path, body: Vec::new() });
    }
    let want = len.ok_or("411 Length Required")?;
    if want > MAX_BODY {
        return Err("413 Payload Too Large");
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < want {
        let n = read_by(s, deadline, &mut chunk)?;
        if n == 0 {
            return Err("400 Bad Request");
        }
        body.extend_from_slice(&chunk[..n]);
        if body.len() > MAX_BODY {
            return Err("413 Payload Too Large");
        }
    }
    body.truncate(want);
    Ok(Req { method, path, body })
}

impl Relay {
    pub fn new(cfg: Config, secrets: Vec<String>, deliver: Arc<dyn Deliver>) -> Arc<Relay> {
        let core = Core::new(cfg.dedupe_secs, cfg.burst, cfg.per_minute);
        let mut all = secrets;
        all.push(cfg.secret.clone());
        Arc::new(Relay {
            cfg,
            secrets: all,
            core: Mutex::new(core),
            queue: Mutex::new(VecDeque::new()),
            deliver,
            slots: Slots::new(MAX_CONNECTIONS, MAX_PENDING_PER_IP),
            rejected_auth: AtomicUsize::new(0),
            delivered: AtomicUsize::new(0),
            failed: AtomicUsize::new(0),
            last_delivery: Mutex::new(None),
        })
    }

    fn enqueue(&self, outs: Vec<Out>) {
        if let Ok(mut q) = self.queue.lock() {
            for Out(t) in outs {
                if q.len() >= 256 {
                    q.pop_front();
                }
                q.push_back(t);
            }
        }
    }

    /// Handle one alert body as if it had arrived at `now`: the whole
    /// decision, without a socket. Returns the HTTP status.
    pub fn post(&self, body: &[u8], now: u64) -> u16 {
        match parse_alert(body, &self.secrets) {
            Err(why) => {
                eprintln!("zyn-alertd: refused a post: {why}");
                400
            }
            Ok(a) => {
                let outs = self.core.lock().map(|mut c| c.accept(&a, now)).unwrap_or_default();
                self.enqueue(outs);
                202
            }
        }
    }

    fn handle(&self, mut s: TcpStream, mut guard: Guard, deadline: Instant) {
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        let secret = self.cfg.secret.clone();
        let rejected = &self.rejected_auth;
        let req = {
            let mut on_head = |method: &str, _path: &str, key: Option<&str>| -> Result<(), &'static str> {
                // The secret is checked before any body is read: a POST that
                // cannot show it never gets its bytes taken in.
                if method == "POST" {
                    if !key.is_some_and(|k| ct_eq(k.as_bytes(), secret.as_bytes())) {
                        rejected.fetch_add(1, Ordering::Relaxed);
                        return Err("401 Unauthorized");
                    }
                    guard.authenticated();
                }
                Ok(())
            };
            read_req(&mut s, deadline, &mut on_head)
        };
        let req = match req {
            Ok(r) => r,
            Err(code) => {
                // Answer and close. Nothing is drained: the refusal is the
                // whole reply, and an unread rest costs this connection only.
                respond(&mut s, code, "{}");
                return;
            }
        };
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/health") => {
                let age = self.last_delivery.lock().ok().and_then(|l| *l).map(|t| now_secs().saturating_sub(t));
                let body = serde_json::json!({
                    "ok": true,
                    "delivered": self.delivered.load(Ordering::Relaxed),
                    "failed": self.failed.load(Ordering::Relaxed),
                    "last_delivery_age": age,
                    "time": now_secs(),
                });
                respond(&mut s, "200 OK", &body.to_string());
            }
            ("POST", "/alert") | ("POST", "/") => match self.post(&req.body, now_secs()) {
                202 => respond(&mut s, "202 Accepted", "{\"ok\":true}"),
                _ => respond(&mut s, "400 Bad Request", "{\"ok\":false}"),
            },
            _ => respond(&mut s, "404 Not Found", "{}"),
        }
    }

    /// Serve until the process ends. One thread sends, one ticks, one per
    /// connection (at most [`MAX_CONNECTIONS`]).
    pub fn serve(self: Arc<Self>, l: TcpListener) {
        let me = Arc::clone(&self);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let outs = me.core.lock().map(|mut c| c.tick(now_secs())).unwrap_or_default();
            me.enqueue(outs);
        });
        let me = Arc::clone(&self);
        std::thread::spawn(move || loop {
            let next = me.queue.lock().ok().and_then(|mut q| q.pop_front());
            let Some(text) = next else {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            let mut done = false;
            for attempt in 0..3u64 {
                match me.deliver.deliver(&text) {
                    Ok(()) => {
                        done = true;
                        break;
                    }
                    Err(e) => {
                        eprintln!("zyn-alertd: delivery failed: {}", scrub(&e, &me.secrets));
                        std::thread::sleep(Duration::from_secs(2 << attempt));
                    }
                }
            }
            if done {
                me.delivered.fetch_add(1, Ordering::Relaxed);
                if let Ok(mut l) = me.last_delivery.lock() {
                    *l = Some(now_secs());
                }
            } else {
                me.failed.fetch_add(1, Ordering::Relaxed);
            }
        });
        for s in l.incoming().flatten() {
            let deadline = Instant::now() + CONN_DEADLINE;
            let ip = s.peer_addr().map(|a| a.ip()).unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));
            let Some(guard) = self.slots.claim(ip, s.try_clone().ok()) else {
                let mut s = s;
                respond(&mut s, "503 Service Unavailable", "{}");
                continue;
            };
            let me = Arc::clone(&self);
            std::thread::spawn(move || me.handle(s, guard, deadline));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(text: &str) -> Alert {
        parse_alert(serde_json::json!({ "text": text, "component": "c", "state": "DOWN" }).to_string().as_bytes(), &[]).unwrap()
    }

    #[test]
    fn ten_thousand_identical_alerts_are_one_message_and_a_count() {
        let mut c = Core::new(600, 10, 10);
        let a = alert("bridge down");
        let mut sent = Vec::new();
        for i in 0..10_000u64 {
            sent.extend(c.accept(&a, 1000 + i / 100)); // 100 seconds of flood
        }
        assert_eq!(sent.len(), 1, "{sent:?}");
        // The window ends: the count goes out once.
        let later = c.tick(1000 + 600 + 1);
        assert_eq!(later.len(), 1);
        assert!(later[0].0.contains("repeated 9999 more"), "{}", later[0].0);
        assert!(c.tick(2000).is_empty());
    }

    #[test]
    fn a_repeat_after_the_window_carries_what_it_swallowed() {
        let mut c = Core::new(60, 10, 10);
        let a = alert("x");
        assert_eq!(c.accept(&a, 100).len(), 1);
        assert!(c.accept(&a, 110).is_empty());
        assert!(c.accept(&a, 120).is_empty());
        let out = c.accept(&a, 161);
        assert_eq!(out.len(), 1);
        assert!(out[0].0.contains("repeated 2 more"), "{}", out[0].0);
    }

    #[test]
    fn different_alerts_are_not_swallowed_as_repeats() {
        let mut c = Core::new(600, 10, 10);
        assert_eq!(c.accept(&alert("held note aa"), 5).len(), 1);
        assert_eq!(c.accept(&alert("held note bb"), 5).len(), 1);
    }

    #[test]
    fn a_flood_of_distinct_alerts_is_rate_limited_and_summarised() {
        let mut c = Core::new(600, 10, 10);
        let mut sent = 0;
        for i in 0..5_000u64 {
            sent += c.accept(&alert(&format!("distinct {i}")), 1000).len();
        }
        assert_eq!(sent, 10, "the burst, and nothing more at one instant");
        assert!(c.entries.len() <= MAX_TRACKED);
        // A minute on: tokens are back, and the held-back ones are one note.
        let out = c.tick(1000 + 61);
        assert_eq!(out.len(), 1);
        assert!(out[0].0.contains("4990 more alert(s) were held back"), "{}", out[0].0);
    }

    #[test]
    fn secrets_are_scrubbed_from_what_is_sent() {
        let secrets = vec!["s3cr3t-shared-key".to_string(), "123456789:AAEabcdefghijklmnopqrstuvwxyz0123".to_string()];
        let body = serde_json::json!({
            "text": "failed at https://api.telegram.org/bot987654321:AAHzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz1/sendMessage with s3cr3t-shared-key and 123456789:AAEabcdefghijklmnopqrstuvwxyz0123",
            "component": "x"
        });
        let a = parse_alert(body.to_string().as_bytes(), &secrets).unwrap();
        for bad in ["s3cr3t", "987654321", "AAHzzz", "AAEabc", "123456789"] {
            assert!(!a.text.contains(bad), "{bad} survived: {}", a.text);
        }
        assert!(a.text.contains("<token>") || a.text.contains("<secret>"));
        // Not eaten: a txid and a plain number with a colon.
        let ok = parse_alert(br#"{"text":"height 3550000: tx ab12cd34ef56"}"#, &secrets).unwrap();
        assert!(ok.text.contains("3550000: tx ab12cd34ef56"), "{}", ok.text);
    }

    #[test]
    fn malformed_bodies_are_refused_without_panicking() {
        let cases: Vec<&[u8]> = vec![
            b"", b"{", b"[]", b"null", b"\"x\"", b"{}", b"{\"text\":5}", b"\xff\xfe\x00", b"{\"text\":\"\"}",
            b"{\"chain\":{\"a\":1}}",
        ];
        for c in cases {
            assert!(parse_alert(c, &[]).is_err(), "{:?}", String::from_utf8_lossy(c));
        }
        // Control characters and enormous fields are cut, not passed on.
        let long = "é".repeat(100_000);
        let a = parse_alert(serde_json::json!({ "text": format!("a\u{0007}b{long}") }).to_string().as_bytes(), &[]).unwrap();
        assert!(a.text.chars().count() <= MAX_FIELD_CHARS + 90 && !a.text.contains('\u{7}'));
        assert!(trim(&a.text).chars().count() <= MAX_MESSAGE_CHARS);
    }

    #[test]
    fn concurrent_claims_never_exceed_the_cap() {
        let slots = Slots::new(MAX_CONNECTIONS, 1000);
        let barrier = Arc::new(std::sync::Barrier::new(256));
        let held = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let hs: Vec<_> = (0..256u32)
            .map(|i| {
                let (slots, barrier, held, peak) = (Arc::clone(&slots), Arc::clone(&barrier), Arc::clone(&held), Arc::clone(&peak));
                std::thread::spawn(move || {
                    barrier.wait();
                    let g = slots.claim(std::net::IpAddr::from([10, 0, (i / 250) as u8, (i % 250) as u8]), None);
                    if g.is_some() {
                        let now = held.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(100));
                        held.fetch_sub(1, Ordering::SeqCst);
                    }
                    g.is_some()
                })
            })
            .collect();
        let got = hs.into_iter().map(|h| h.join().unwrap()).filter(|x| *x).count();
        assert!(peak.load(Ordering::SeqCst) <= MAX_CONNECTIONS, "peak {}", peak.load(Ordering::SeqCst));
        assert!(got >= MAX_CONNECTIONS && got <= 256);
        assert_eq!(slots.in_use(), 0, "every path released its slot");
    }

    #[test]
    fn an_address_over_its_share_loses_its_oldest_unauthenticated_connection() {
        let slots = Slots::new(64, 3);
        let ip = std::net::IpAddr::from([1, 2, 3, 4]);
        let mut gs: Vec<Guard> = (0..3).map(|_| slots.claim(ip, None).unwrap()).collect();
        assert_eq!(slots.pending_for(ip), 3);
        let fourth = slots.claim(ip, None).unwrap();
        assert_eq!(slots.pending_for(ip), 3, "room was made, not added");
        gs[1].authenticated();
        assert_eq!(slots.pending_for(ip), 2, "an authenticated connection stops counting");
        drop(fourth);
        drop(gs);
        assert_eq!(slots.in_use(), 0);
        assert_eq!(slots.pending_for(ip), 0);
    }
}
