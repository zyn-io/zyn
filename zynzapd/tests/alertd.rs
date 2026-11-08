//! The relay as a process, against a fake Telegram on a local port: auth,
//! malformed and oversized posts, a flood, loopback default, no secret in
//! any response or in the message sent.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "123456789:AAEfaketokenfaketokenfaketoken0123";
const SECRET: &str = "shared-secret-for-tests-0123456789";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A Telegram that records every request line and body, and answers ok.
fn fake_telegram() -> (u16, Arc<Mutex<Vec<(String, String)>>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = Arc::clone(&got);
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let g = Arc::clone(&g);
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                    let head = String::from_utf8_lossy(&buf[..p]).to_string();
                    let len: usize = head
                        .to_lowercase()
                        .split("content-length:")
                        .nth(1)
                        .and_then(|r| r.trim().split(|c: char| !c.is_ascii_digit()).next().and_then(|d| d.parse().ok()))
                        .unwrap_or(0);
                    if buf.len() >= p + 4 + len {
                        let body = String::from_utf8_lossy(&buf[p + 4..p + 4 + len]).to_string();
                        g.lock().unwrap().push((head.lines().next().unwrap_or("").to_string(), body));
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}");
                        return;
                    }
                }
            });
        }
    });
    (port, got)
}

struct Relay {
    child: Child,
    port: u16,
}
impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(tg_port: u16, extra: &[(&str, &str)]) -> Relay {
    let port = free_port();
    let mut c = Command::new(env!("CARGO_BIN_EXE_zyn-alertd"));
    c.env_clear()
        .env("ZYN_ALERTD_TOKEN", TOKEN)
        .env("ZYN_ALERTD_CHAT", "424242")
        .env("ZYN_ALERTD_SECRET", SECRET)
        .env("ZYN_ALERTD_LISTEN", format!("127.0.0.1:{port}"))
        .env("ZYN_ALERTD_API", format!("http://127.0.0.1:{tg_port}"))
        .stderr(Stdio::piped());
    for (k, v) in extra {
        c.env(k, v);
    }
    let child = c.spawn().unwrap();
    let t = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(t.elapsed() < Duration::from_secs(10), "relay did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    Relay { child, port }
}

fn raw(port: u16, bytes: &[u8]) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _ = s.write_all(bytes);
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out).to_string()
}

fn post(port: u16, key: Option<&str>, body: &[u8]) -> String {
    let mut req = format!("POST /alert HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n", body.len());
    if let Some(k) = key {
        req.push_str(&format!("X-Zyn-Alert-Key: {k}\r\n"));
    }
    req.push_str("\r\n");
    let mut b = req.into_bytes();
    b.extend_from_slice(body);
    raw(port, &b)
}

fn wait_for(got: &Arc<Mutex<Vec<(String, String)>>>, n: usize) {
    let t = Instant::now();
    while got.lock().unwrap().len() < n {
        assert!(t.elapsed() < Duration::from_secs(10), "expected {n} message(s), have {}", got.lock().unwrap().len());
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn an_authenticated_alert_becomes_one_telegram_message_to_the_owner_chat() {
    let (tg, got) = fake_telegram();
    let r = start(tg, &[]);
    let body = br#"{"text":"zyn chain 26460 - vault scan HELD","component":"vault scan","state":"HELD","chain":"26460","source":"contabo"}"#;
    let resp = post(r.port, Some(SECRET), body);
    assert!(resp.starts_with("HTTP/1.1 202"), "{resp}");
    wait_for(&got, 1);
    let (line, sent) = got.lock().unwrap()[0].clone();
    assert_eq!(line, format!("POST /bot{TOKEN}/sendMessage HTTP/1.1"));
    let v: serde_json::Value = serde_json::from_str(&sent).unwrap();
    assert_eq!(v["chat_id"], "424242");
    assert!(v["text"].as_str().unwrap().contains("[contabo] zyn chain 26460 - vault scan HELD"), "{sent}");
}

#[test]
fn a_post_without_the_secret_or_with_the_wrong_one_sends_nothing() {
    let (tg, got) = fake_telegram();
    let r = start(tg, &[]);
    for key in [None, Some("wrong"), Some(""), Some(&SECRET[..SECRET.len() - 1])] {
        let resp = post(r.port, key, br#"{"text":"nope"}"#);
        assert!(resp.starts_with("HTTP/1.1 401"), "{resp}");
        assert!(!resp.contains(SECRET) && !resp.contains("nope"));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(got.lock().unwrap().is_empty());
}

#[test]
fn malformed_and_oversized_posts_are_refused_and_the_relay_lives() {
    let (tg, got) = fake_telegram();
    let r = start(tg, &[]);
    for body in [&b"{"[..], b"[]", b"\xff\xfe", b"{}", b"{\"text\":7}", b""] {
        let resp = post(r.port, Some(SECRET), body);
        assert!(resp.starts_with("HTTP/1.1 400"), "{:?}: {resp}", String::from_utf8_lossy(body));
        assert!(!resp.contains(SECRET));
    }
    // Declared over the limit: 413 before the body is read.
    let big = raw(r.port, format!("POST /alert HTTP/1.1\r\nContent-Length: 100000\r\nX-Zyn-Alert-Key: {SECRET}\r\n\r\n").as_bytes());
    assert!(big.starts_with("HTTP/1.1 413"), "{big}");
    let huge = raw(r.port, format!("POST /alert HTTP/1.1\r\nContent-Length: 99999999999999\r\nX-Zyn-Alert-Key: {SECRET}\r\n\r\n").as_bytes());
    assert!(huge.starts_with("HTTP/1.1 413"), "{huge}");
    // No length at all, endless headers, a request line of garbage.
    assert!(raw(r.port, format!("POST /alert HTTP/1.1\r\nX-Zyn-Alert-Key: {SECRET}\r\n\r\n").as_bytes()).starts_with("HTTP/1.1 411"));
    let mut endless = b"GET / HTTP/1.1\r\n".to_vec();
    endless.extend(std::iter::repeat(b'x').take(20_000));
    // The refusal is not drained for, so a client still writing may see a
    // reset instead of the 431; either way the connection is closed.
    let e = raw(r.port, &endless);
    assert!(!e.contains(" 200") && !e.contains(" 202") && (e.is_empty() || "HTTP/1.1 431".starts_with(&e[..e.len().min(12)]) || e.starts_with("HTTP/1.1 431")), "{e}");
    let _ = raw(r.port, b"\x00\x01\x02 not http\r\n\r\n");
    assert!(raw(r.port, b"GET /nothing HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"));
    // A control-laden, over-long text is sent cut and clean.
    let long = format!("{{\"text\":\"a\\u0007b{}\"}}", "z".repeat(6000));
    assert!(post(r.port, Some(SECRET), long.as_bytes()).starts_with("HTTP/1.1 202"));
    wait_for(&got, 1);
    let sent = got.lock().unwrap()[0].1.clone();
    let v: serde_json::Value = serde_json::from_str(&sent).unwrap();
    let text = v["text"].as_str().unwrap();
    assert!(text.chars().count() < 1500 && !text.contains('\u{7}'), "{}", text.len());
    // Still alive and healthy.
    let h = raw(r.port, b"GET /health HTTP/1.1\r\n\r\n");
    assert!(h.starts_with("HTTP/1.1 200") && !h.contains(SECRET) && !h.contains(TOKEN), "{h}");
}

#[test]
fn a_flood_of_identical_alerts_is_one_message_and_a_count() {
    let (tg, got) = fake_telegram();
    let r = start(tg, &[("ZYN_ALERTD_DEDUPE_SECS", "3")]);
    let body = br#"{"text":"sequencer HALTED: journal and state disagree","component":"sequencer","state":"HALT"}"#;
    let t = Instant::now();
    let mut ok = 0;
    for _ in 0..2000 {
        if post(r.port, Some(SECRET), body).starts_with("HTTP/1.1 202") {
            ok += 1;
        }
    }
    assert_eq!(ok, 2000);
    wait_for(&got, 1);
    assert!(t.elapsed() < Duration::from_secs(3), "the flood took too long for a 3s window: {:?}", t.elapsed());
    assert_eq!(got.lock().unwrap().len(), 1, "one message for the whole flood");
    // The window closes; the count follows as one message.
    wait_for(&got, 2);
    let second = got.lock().unwrap()[1].1.clone();
    assert!(second.contains("repeated 1999 more"), "{second}");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(got.lock().unwrap().len(), 2);
}

#[test]
fn a_flood_of_different_alerts_hits_the_rate_limit() {
    let (tg, got) = fake_telegram();
    let r = start(tg, &[("ZYN_ALERTD_BURST", "5"), ("ZYN_ALERTD_PER_MIN", "1")]);
    for i in 0..300 {
        let body = format!("{{\"text\":\"distinct alert {i}\",\"component\":\"c{i}\"}}");
        assert!(post(r.port, Some(SECRET), body.as_bytes()).starts_with("HTTP/1.1 202"));
    }
    wait_for(&got, 5);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(got.lock().unwrap().len(), 5, "burst of five, nothing more");
}

#[test]
fn the_bot_token_never_reaches_a_message_or_a_response() {
    let (tg, got) = fake_telegram();
    let r = start(tg, &[]);
    let body = serde_json::json!({
        "text": format!("delivery failed at https://api.telegram.org/bot{TOKEN}/sendMessage using {SECRET}"),
        "component": "x"
    });
    let resp = post(r.port, Some(SECRET), body.to_string().as_bytes());
    assert!(!resp.contains(TOKEN) && !resp.contains(SECRET), "{resp}");
    wait_for(&got, 1);
    let sent = got.lock().unwrap()[0].1.clone();
    assert!(!sent.contains("AAEfake") && !sent.contains("123456789") && !sent.contains(SECRET), "{sent}");
}

#[test]
fn it_binds_loopback_by_default_and_refuses_to_start_unconfigured() {
    let out = Command::new(env!("CARGO_BIN_EXE_zyn-alertd")).env_clear().output().unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("AAE"));
    let weak = Command::new(env!("CARGO_BIN_EXE_zyn-alertd"))
        .env_clear()
        .env("ZYN_ALERTD_TOKEN", TOKEN)
        .env("ZYN_ALERTD_CHAT", "1")
        .env("ZYN_ALERTD_SECRET", "short")
        .output()
        .unwrap();
    assert!(!weak.status.success(), "a short shared secret is refused");
    // The default listen address, without opening it: the source says loopback.
    let src = include_str!("../src/bin/zyn-alertd.rs");
    assert!(src.contains("\"127.0.0.1:8498\""));
}

#[test]
fn a_dead_telegram_does_not_stop_the_relay_answering() {
    let r = start(free_port(), &[]); // nothing listens there
    let resp = post(r.port, Some(SECRET), br#"{"text":"x","component":"y"}"#);
    assert!(resp.starts_with("HTTP/1.1 202"), "{resp}");
    let h = raw(r.port, b"GET /health HTTP/1.1\r\n\r\n");
    assert!(h.starts_with("HTTP/1.1 200"), "{h}");
}

#[test]
fn a_slow_drip_client_is_cut_off_by_the_deadline() {
    let (tg, _got) = fake_telegram();
    let r = start(tg, &[]);
    let mut s = TcpStream::connect(("127.0.0.1", r.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let t = Instant::now();
    // One byte a second: each read is "in time", the request never ends.
    for b in b"POST /alert HTTP/1.1\r\nX-A: ".iter().cycle() {
        if s.write_all(&[*b]).is_err() || t.elapsed() > Duration::from_secs(9) {
            break;
        }
        std::thread::sleep(Duration::from_millis(700));
    }
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    assert!(t.elapsed() < Duration::from_secs(8), "cut off by the 5s deadline, not left to drip: {:?}", t.elapsed());
    assert!(String::from_utf8_lossy(&out).starts_with("HTTP/1.1 408") || out.is_empty());
}

#[test]
fn slow_clients_cannot_block_an_authenticated_post() {
    let (tg, got) = fake_telegram();
    let r = start(tg, &[]);
    // Far more half-open connections than one address may hold.
    let slow: Vec<TcpStream> = (0..40)
        .filter_map(|_| {
            let mut s = TcpStream::connect(("127.0.0.1", r.port)).ok()?;
            let _ = s.write_all(b"POST /alert HTTP/1.1\r\nX-");
            Some(s)
        })
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    let resp = post(r.port, Some(SECRET), br#"{"text":"through the crowd","component":"x"}"#);
    assert!(resp.starts_with("HTTP/1.1 202"), "{resp}");
    wait_for(&got, 1);
    drop(slow);
}

#[test]
fn a_wrong_key_is_refused_before_the_body_is_read() {
    let (tg, _got) = fake_telegram();
    let r = start(tg, &[]);
    // Declares a body and never sends it: the 401 comes at once anyway.
    let t = Instant::now();
    let resp = raw(r.port, b"POST /alert HTTP/1.1\r\nContent-Length: 5000\r\nX-Zyn-Alert-Key: nope\r\n\r\n");
    assert!(resp.starts_with("HTTP/1.1 401"), "{resp}");
    assert!(t.elapsed() < Duration::from_secs(2));
}
