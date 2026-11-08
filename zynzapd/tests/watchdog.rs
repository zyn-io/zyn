//! The dead-man watch as processes: a dead target alerts through the relay;
//! with the relay down it falls back to Telegram directly; and two watchers
//! notice each other dying.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Log = Arc<Mutex<Vec<(String, String)>>>;

/// These tests start real processes on ports picked by `free_port`, which
/// releases the port before the process binds it. Run in parallel, two tests
/// can be handed the same port, and a target meant to be dead answers. One at
/// a time, they cannot.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Records request line + body of everything it is sent; answers 200. Binds
/// its own port and returns it: picking a port first and binding it later
/// fails now and then with AddrInUse (macOS keeps a just-closed port busy).
fn fake() -> (u16, Log) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let got: Log = Arc::new(Mutex::new(Vec::new()));
    let g = Arc::clone(&got);
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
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
                    break;
                }
            }
        }
    });
    (port, got)
}

struct Proc(Child);
impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn watchdog(name: &str, env: &[(&str, String)]) -> Proc {
    let mut c = Command::new(env!("CARGO_BIN_EXE_zyn-watchdog"));
    c.env_clear()
        .env("ZYN_WATCH_NAME", name)
        .env("ZYN_WATCH_INTERVAL", "1")
        .env("ZYN_WATCH_AFTER", "2")
        .stderr(Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    Proc(c.spawn().unwrap())
}

fn wait_for(log: &Log, pred: impl Fn(&(String, String)) -> bool, what: &str) -> (String, String) {
    let t = Instant::now();
    loop {
        if let Some(m) = log.lock().unwrap().iter().find(|m| pred(m)) {
            return m.clone();
        }
        assert!(t.elapsed() < Duration::from_secs(20), "never saw: {what}; have {:?}", log.lock().unwrap());
        std::thread::sleep(Duration::from_millis(100));
    }
}

const KEY: &str = "relay-key-for-tests-0123456789";
const TOKEN: &str = "555555555:AAEfaketokenfaketokenfaketoken0123";

#[test]
fn a_dead_target_alerts_through_the_relay_with_the_key() {
    let _serial = serial();
    let (rp, relay) = fake();
    let (tp, tg) = fake();
    let dead = free_port();
    let _w = watchdog("hetzner", &[
        ("ZYN_WATCH_TARGETS", format!("node|contabo node|http://127.0.0.1:{dead}/")),
        ("ZYN_WATCH_RELAY", format!("http://127.0.0.1:{rp}/alert")),
        ("ZYN_WATCH_RELAY_KEY", KEY.into()),
        ("ZYN_WATCH_TG_TOKEN", TOKEN.into()),
        ("ZYN_WATCH_TG_CHAT", "7".into()),
        ("ZYN_WATCH_TG_API", format!("http://127.0.0.1:{tp}")),
        ("ZYN_WATCH_LISTEN", format!("127.0.0.1:{}", free_port())),
    ]);
    let (_, body) = wait_for(&relay, |m| m.1.contains("DOWN"), "a DOWN post at the relay");
    assert!(body.contains("contabo node") && body.contains("hetzner"), "{body}");
    assert!(!body.contains(KEY) && !body.contains(TOKEN));
    assert!(tg.lock().unwrap().is_empty(), "the relay took it; no direct message");
}

#[test]
fn with_the_relay_down_it_falls_back_to_telegram() {
    let _serial = serial();
    let (tp, tg) = fake();
    let _w = watchdog("contabo", &[
        ("ZYN_WATCH_TARGETS", format!("relay|hetzner relay|http://127.0.0.1:{}/health", free_port())),
        ("ZYN_WATCH_RELAY", format!("http://127.0.0.1:{}/alert", free_port())), // nothing there
        ("ZYN_WATCH_TG_TOKEN", TOKEN.into()),
        ("ZYN_WATCH_TG_CHAT", "7".into()),
        ("ZYN_WATCH_TG_API", format!("http://127.0.0.1:{tp}")),
        ("ZYN_WATCH_LISTEN", format!("127.0.0.1:{}", free_port())),
    ]);
    let (line, body) = wait_for(&tg, |m| m.1.contains("DOWN"), "a direct Telegram message");
    assert_eq!(line, format!("POST /bot{TOKEN}/sendMessage HTTP/1.1"));
    assert!(body.contains("hetzner relay") && body.contains("\"chat_id\":\"7\""), "{body}");
}

#[test]
fn two_watchers_notice_each_other_dying() {
    let _serial = serial();
    let (tp, tg) = fake();
    let (la, lb) = (free_port(), free_port());
    let common = |name: &str, mine: u16, theirs: u16| {
        watchdog(name, &[
            ("ZYN_WATCH_TARGETS", format!("peer|the other watcher|http://127.0.0.1:{theirs}/heartbeat")),
            ("ZYN_WATCH_RELAY", format!("http://127.0.0.1:{}/alert", free_port())),
            ("ZYN_WATCH_TG_TOKEN", TOKEN.into()),
            ("ZYN_WATCH_TG_CHAT", "7".into()),
            ("ZYN_WATCH_TG_API", format!("http://127.0.0.1:{tp}")),
            ("ZYN_WATCH_LISTEN", format!("127.0.0.1:{mine}")),
            ("ZYN_WATCH_KEY", "peer-key-for-tests-0123456789".into()),
        ])
    };
    let a = common("hetzner", la, lb);
    let b = common("contabo", lb, la);
    // Both healthy: nothing alerts for a few rounds.
    std::thread::sleep(Duration::from_secs(5));
    assert!(tg.lock().unwrap().is_empty(), "{:?}", tg.lock().unwrap());
    drop(b);
    let (_, body) = wait_for(&tg, |m| m.1.contains("DOWN") && m.1.contains("hetzner"), "hetzner reporting contabo's watcher down");
    assert!(body.contains("the other watcher"), "{body}");
    drop(a);
}

#[test]
fn a_bad_target_list_refuses_to_start() {
    let out = Command::new(env!("CARGO_BIN_EXE_zyn-watchdog"))
        .env_clear()
        .env("ZYN_WATCH_TARGETS", "node|x|ftp://nope")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let _ = TcpStream::connect("127.0.0.1:1");
}
