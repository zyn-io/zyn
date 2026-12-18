//! `zyn-lightd` — compact blocks for wallets, from a Zebra node.
//!
//! One per network. Reads whole blocks from Zebra, keeps their compact form
//! on disk, and serves ranges of it to any wallet that asks. Understands v6
//! transactions and both shielded pools, which is why it exists (see
//! `zyn_custody::compact`). No keys, no addresses, no accounts: a wallet
//! scans on its own device.
//!
//! ```sh
//! ZYN_LIGHTD_NETWORK=testnet ZYN_LIGHTD_ZEBRA=127.0.0.1:18232 \
//! ZYN_LIGHTD_LISTEN=0.0.0.0:8098 ZYN_LIGHTD_DATA=/var/zyn/lightd zyn-lightd
//! ```
//!
//! `ZYN_LIGHTD_HTTP=127.0.0.1:8097` adds a second door for browsers, which
//! cannot open a TCP socket: POST the same request frame as the body and the
//! reply frame comes back as the response body. Same requests, same answers;
//! only the envelope differs. It is meant to sit behind a TLS proxy that adds
//! CORS and rate limits, so it speaks just enough HTTP/1.1 for one request
//! per connection.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use zcash_primitives::block::Block;
use zcash_protocol::consensus::{Network, NetworkUpgrade, Parameters};
use zyn_custody::compact::CompactBlock;
use zyn_custody::lightd::*;
use zyn_custody::zebra::{Network as ZebraNet, Zebra};
use zynzapd::conn::{Deadline, Gate, Progress};

struct Server {
    zebra: Zebra,
    network: Network,
    data: PathBuf,
    /// BLOCKS requests being answered now (see `MAX_BLOCKS_IN_FLIGHT`).
    blocks_busy: AtomicUsize,
    /// One fetch per height at a time, striped: a second request for a block
    /// being fetched waits for it and then reads the cache.
    fetching: Vec<Mutex<()>>,
    /// How long a request may take to arrive (more only as its bytes do),
    /// and its reply to leave on top of its size (`REQUEST_DEADLINE`).
    deadline: Duration,
    /// How long a TCP connection may wait between requests (`IDLE_DEADLINE`).
    idle: Duration,
}

/// Connections served at once, per door. Above it a client is told the
/// server is busy and the connection is closed, so nobody can hold every
/// file descriptor (and then spin `accept` on EMFILE) by opening sockets and
/// saying nothing (audit AUX-1).
const MAX_CONNECTIONS: usize = 256;
/// Of those, the most one peer may hold. Loopback is not counted: the HTTP
/// door's every client arrives from nginx or a tunnel.
const MAX_PER_PEER: usize = 16;
/// BLOCKS requests answered at once. Every one of them may call Zebra up to
/// `MAX_UNCACHED` times, and on Contabo that Zebra is the mainnet sequencer's.
const MAX_BLOCKS_IN_FLIGHT: usize = 8;
/// Blocks a single request may have fetched from Zebra; the rest of its range
/// comes back short, and the wallet asks again from where it stopped. Cached
/// blocks do not count: a warm range still comes back a thousand at a time.
const MAX_UNCACHED: usize = 100;
/// Stripes in `Server::fetching`.
const FETCH_STRIPES: usize = 64;
/// From the start of a request (accept, or the end of the last reply) to its
/// last byte, and again for its reply, plus their sizes at
/// `conn::MIN_BYTES_PER_SEC`. A deadline, not a per-read timeout: a client
/// trickling a byte at a time is cut off all the same.
const REQUEST_DEADLINE: Duration = Duration::from_secs(30);

/// A place among `MAX_*` counted by `busy`, given back however the work ends.
struct Slot<'a>(&'a AtomicUsize);

impl<'a> Slot<'a> {
    fn take(busy: &'a AtomicUsize, max: usize) -> Option<Slot<'a>> {
        if busy.fetch_add(1, Ordering::SeqCst) >= max {
            busy.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Slot(busy))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Accept on `listener` forever, at most `MAX_CONNECTIONS` at once and
/// `MAX_PER_PEER` from one peer; above that, `busy` answers the client
/// before its connection closes. A place is a `conn::Ticket`, given back on
/// drop, so a handler that panics cannot leak one.
fn accept_loop(
    listener: TcpListener,
    s: Arc<Server>,
    serve: fn(&Server, TcpStream) -> std::io::Result<()>,
    busy: fn(&mut TcpStream),
) {
    let gate = Gate::new(MAX_CONNECTIONS, MAX_PER_PEER);
    for stream in listener.incoming() {
        let mut stream = match stream {
            Ok(st) => st,
            // A failed accept (out of descriptors) leaves the connection
            // queued; retrying at once would spin a core.
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let Ok(peer) = stream.peer_addr() else { continue };
        let ticket = match gate.admit(peer.ip()) {
            Ok(t) => t,
            Err(_) => {
                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                busy(&mut stream);
                continue;
            }
        };
        let s = Arc::clone(&s);
        std::thread::spawn(move || {
            let _ticket = ticket;
            let _ = serve(&s, stream);
        });
    }
}

const BUSY: &str = "the block server is busy; try again in a moment";

fn env(k: &str, d: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| d.to_string())
}

fn main() {
    let network = match env("ZYN_LIGHTD_NETWORK", "testnet").as_str() {
        "mainnet" => Network::MainNetwork,
        "testnet" => Network::TestNetwork,
        other => {
            eprintln!(
                "zyn-lightd: ZYN_LIGHTD_NETWORK={} is not mainnet or testnet",
                other
            );
            std::process::exit(2)
        }
    };
    let zebra_addr = env("ZYN_LIGHTD_ZEBRA", "127.0.0.1:18232");
    let (host, port) = zebra_addr
        .rsplit_once(':')
        .unwrap_or((&zebra_addr, "18232"));
    let znet = if network == Network::MainNetwork {
        ZebraNet::Mainnet
    } else {
        ZebraNet::Testnet
    };
    let zebra = Zebra::connect_reader(host, port.parse().unwrap_or(18232), None, znet)
        .expect("zebra client");
    let tip = zebra.block_count().unwrap_or_else(|e| {
        eprintln!("zyn-lightd: Zebra at {} not answering: {}", zebra_addr, e);
        std::process::exit(1)
    });
    let data = PathBuf::from(env("ZYN_LIGHTD_DATA", "./lightd-data"));
    std::fs::create_dir_all(&data).expect("data dir");
    let listen = env("ZYN_LIGHTD_LISTEN", "127.0.0.1:8098");
    let listener = TcpListener::bind(&listen).expect("bind");
    eprintln!(
        "zyn-lightd: {:?} via {} at height {}, serving on {}",
        network, zebra_addr, tip, listen
    );
    let server = Arc::new(Server::new(zebra, network, data));
    // Say so when Zebra stops answering or stops advancing: wallets are
    // served from it and would otherwise just see a stale chain. Health is
    // also on `ZYN_HEALTH_LISTEN` for the dead-man watchdog.
    zynzapd::alert::init(0);
    if let Ok(l) = std::env::var("ZYN_HEALTH_LISTEN") {
        zynzapd::alert::serve_health(&l);
    }
    {
        let s = Arc::clone(&server);
        std::thread::spawn(move || {
            let mut moving = zynzapd::alert::Stall::new(env("ZYN_LIGHTD_STALL_SECS", "1800").parse().unwrap_or(1800));
            let mut last = 0u64;
            loop {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                match s.zebra.block_count() {
                    Ok(h) => {
                        zynzapd::alert::report("lightd zebra", Ok(h));
                        // Blocks come every ~75s on Zcash; a tip that has not
                        // moved for half an hour is a stuck node, not a quiet chain.
                        zynzapd::alert::report("lightd tip", moving.observe(h, true, now));
                        last = h;
                    }
                    Err(e) => zynzapd::alert::report("lightd zebra", Err(format!("{e:?} (last tip {last})"))),
                }
                std::thread::sleep(Duration::from_secs(30));
            }
        });
    }
    if let Ok(http) = std::env::var("ZYN_LIGHTD_HTTP") {
        let web = TcpListener::bind(&http).expect("bind http");
        eprintln!("zyn-lightd: HTTP door on {}", http);
        let s = Arc::clone(&server);
        std::thread::spawn(move || {
            accept_loop(web, s, handle_http, |st| {
                let _ = respond(st, "503 Service Unavailable", BUSY.as_bytes());
            })
        });
    }
    accept_loop(listener, server, handle, |st| {
        let _ = write_frame(st, &reply::err(BUSY));
    });
}

impl Server {
    fn new(zebra: Zebra, network: Network, data: PathBuf) -> Server {
        Server {
            zebra,
            network,
            data,
            blocks_busy: AtomicUsize::new(0),
            fetching: (0..FETCH_STRIPES).map(|_| Mutex::new(())).collect(),
            deadline: REQUEST_DEADLINE,
            idle: IDLE_DEADLINE,
        }
    }
}

/// The largest request frame the TCP door reads: the largest valid request
/// is a SEND, and it gets the HTTP door's limit.
const TCP_MAX_FRAME: usize = HTTP_MAX_BODY;
/// Between requests on one TCP connection.
const IDLE_DEADLINE: Duration = Duration::from_secs(10);
/// One TCP connection serves at most this many requests, for at most this
/// long; then it is closed and the wallet opens another. Without it a
/// client could hold a place for ever by asking for INFO now and then.
const MAX_REQUESTS_PER_CONNECTION: usize = 1000;
const MAX_CONNECTION_LIFETIME: Duration = Duration::from_secs(600);

fn handle(s: &Server, mut stream: TcpStream) -> std::io::Result<()> {
    let opened = std::time::Instant::now();
    for _ in 0..MAX_REQUESTS_PER_CONNECTION {
        if opened.elapsed() >= MAX_CONNECTION_LIFETIME {
            break;
        }
        // The next request's length within the idle deadline; its body by
        // a deadline that grows only with the bytes that arrive.
        let mut len = [0u8; 4];
        if Deadline::after(s.idle).read_exact(&mut stream, &mut len).is_err() {
            return Ok(());
        }
        let n = u32::from_be_bytes(len) as usize;
        if n > TCP_MAX_FRAME {
            return Ok(());
        }
        let mut req = Vec::new();
        if Progress::new(s.deadline).read_into(&mut stream, &mut req, n).is_err() {
            return Ok(());
        }
        // A request that does not decode is answered once and the
        // connection closed: a client sending rubbish gets nothing more.
        let (reply, close) = match Request::decode(&req) {
            Ok(r) => (dispatch_request(s, r), false),
            Err(e) => (reply::err(e), true),
        };
        let by = Deadline::for_bytes(s.deadline, reply.len() as u64);
        by.write_all(&mut stream, &(reply.len() as u32).to_be_bytes())?;
        by.write_all(&mut stream, &reply)?;
        if close {
            return Ok(());
        }
    }
    Ok(())
}

/// The largest request body the HTTP door reads. A SEND carries a whole
/// transaction; a shielded one with proofs is tens of kilobytes, so this is
/// generous without letting a client park megabytes in memory.
const HTTP_MAX_BODY: usize = 1 << 20;
const HTTP_MAX_HEAD: usize = 16 << 10;

/// What the head of an HTTP request says, as far as this door cares.
#[derive(Debug, PartialEq, Eq)]
struct Head {
    method: String,
    length: usize,
}

/// The request line and `Content-Length`, from everything before the blank
/// line. `None` for anything that is not HTTP/1.x.
fn parse_head(head: &[u8]) -> Option<Head> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let _path = first.next()?;
    if !first.next()?.starts_with("HTTP/1.") {
        return None;
    }
    let mut length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                length = v.trim().parse().ok()?;
            }
        }
    }
    Some(Head { method, length })
}

fn respond(stream: &mut TcpStream, status: &str, body: &[u8]) -> std::io::Result<()> {
    respond_by(stream, Deadline::for_bytes(REQUEST_DEADLINE, body.len() as u64), status, body)
}

fn respond_by(stream: &mut TcpStream, by: Deadline, status: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        status,
        body.len()
    );
    by.write_all(stream, head.as_bytes())?;
    by.write_all(stream, body)
}

fn handle_http(s: &Server, mut stream: TcpStream) -> std::io::Result<()> {
    let by = Deadline::after(s.deadline);
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let split = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        if buf.len() > HTTP_MAX_HEAD {
            return respond(&mut stream, "431 Request Header Fields Too Large", b"");
        }
        let n = by.read(&mut stream, &mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let Some(head) = parse_head(&buf[..split]) else {
        return respond(&mut stream, "400 Bad Request", b"");
    };
    match head.method.as_str() {
        "OPTIONS" => return respond(&mut stream, "204 No Content", b""),
        "POST" => {}
        _ => return respond(&mut stream, "405 Method Not Allowed", b""),
    }
    if head.length > HTTP_MAX_BODY {
        return respond(&mut stream, "413 Payload Too Large", b"");
    }
    let mut body = buf[split + 4..].to_vec();
    body.truncate(head.length);
    let left = head.length - body.len();
    if Progress::new(s.deadline).read_into(&mut stream, &mut body, left).is_err() {
        return Ok(());
    }
    let reply = dispatch(s, &body);
    respond_by(&mut stream, Deadline::for_bytes(s.deadline, reply.len() as u64), "200 OK", &reply)
}

fn dispatch(s: &Server, req: &[u8]) -> Vec<u8> {
    match Request::decode(req) {
        Ok(r) => dispatch_request(s, r),
        Err(e) => reply::err(e),
    }
}

fn dispatch_request(s: &Server, request: Request) -> Vec<u8> {
    match request {
        Request::Info => {
            let ci = match s.zebra.chain_info() {
                Ok(c) => c,
                Err(e) => return reply::err(&e.to_string()),
            };
            // The branch the node will validate the next block under, as the
            // node says — not this build's schedule, which is exactly what a
            // wallet checks it against before signing. 0 when the node did
            // not say; a wallet refuses that.
            let branch = ci.next_branch.unwrap_or(0);
            reply::info(Info {
                network: if s.network == Network::MainNetwork {
                    NET_MAINNET
                } else {
                    NET_TESTNET
                },
                tip: ci.blocks,
                branch,
                estimated: ci.estimated,
            })
        }
        Request::Blocks { from, count, pq } => {
            let Some(_slot) = Slot::take(&s.blocks_busy, MAX_BLOCKS_IN_FLIGHT) else {
                return reply::err(BUSY);
            };
            let tip = match s.zebra.block_count() {
                Ok(t) => t,
                Err(e) => return reply::err(&e.to_string()),
            };
            let pq_from = s.network.activation_height(NetworkUpgrade::Nu8).map(u64::from).unwrap_or(u64::MAX);
            match blocks_in(&s.data, &s.fetching, from, count, tip, pq_from, &|h| fetch_compact(s, h)) {
                Ok(blocks) => match pq_whole(&blocks, from, pq, pq_from) {
                    Ok(()) => reply::blocks(&blocks.iter().map(|b| as_asked(b, pq)).collect::<Vec<_>>()),
                    Err(e) => reply::err(&e),
                },
                Err(e) => reply::err(&e),
            }
        }
        Request::Utxos(address) => match s.zebra.address_utxos(&address) {
            Ok(list) => reply::utxos(&list),
            Err(e) => reply::err(&e.to_string()),
        },
        Request::Transaction(txid) => {
            let mut disp = txid;
            disp.reverse();
            let hex: String = disp.iter().map(|b| format!("{:02x}", b)).collect();
            match s.zebra.raw_transaction_bytes(&hex) {
                Ok(raw) => reply::transaction(&raw),
                Err(e) => reply::err(&e.to_string()),
            }
        }
        Request::Send(raw) => {
            let hex: String = raw.iter().map(|b| format!("{:02x}", b)).collect();
            match s.zebra.send_raw_transaction(&hex) {
                Ok(txid) => reply::sent(&txid),
                Err(e) => reply::err(&e.to_string()),
            }
        }
        Request::TreeState { height, pool } => {
            // Below the pool's activation there is no tree to seed from;
            // say so rather than relaying whatever the node answers.
            let upgrade = match pool {
                orchard::ValuePool::Orchard => NetworkUpgrade::Nu5,
                orchard::ValuePool::Ironwood => NetworkUpgrade::Nu6_3,
            };
            let active = s
                .network
                .activation_height(upgrade)
                .map(u32::from)
                .unwrap_or(u32::MAX) as u64;
            if height < active {
                return reply::no_tree();
            }
            match s.zebra.tree_state_of(height, pool) {
                Ok(ts) => reply::tree_state(ts.final_root, &ts.final_state),
                Err(e) => reply::err(&e.to_string()),
            }
        }
    }
}

/// A `BLOCKS_PQ` reply must not pass off a block whose PQ side could not
/// be read (cached as `ZYNCB1` past NU8) as one with no PQ outputs: a
/// wallet would miss its coins without knowing. Refused instead, as the
/// walks stop at what they cannot read.
fn pq_whole(blocks: &[Vec<u8>], from: u64, pq: bool, pq_from: u64) -> Result<(), String> {
    if !pq {
        return Ok(());
    }
    for (i, b) in blocks.iter().enumerate() {
        let h = from + i as u64;
        if h >= pq_from && !CompactBlock::carries_pq(b) {
            return Err(format!("block {h}: this server cannot read its post-quantum outputs"));
        }
    }
    Ok(())
}

/// A cached block in the encoding the request asked for: `ZYNCB2` with the
/// PQ side for `BLOCKS_PQ`, the original `ZYNCB1` for `BLOCKS`.
fn as_asked(cached: &[u8], pq: bool) -> Vec<u8> {
    if CompactBlock::carries_pq(cached) == pq {
        return cached.to_vec();
    }
    match CompactBlock::decode(cached) {
        Some(b) if pq => b.encode_pq(),
        Some(b) => b.encode(),
        None => cached.to_vec(),
    }
}

/// The heights `from` to `from + count - 1` that exist, as compact blocks:
/// from the cache where they are there, else fetched — at most
/// `MAX_UNCACHED` fetches a request. A short reply is fine; a wrong one is
/// not. The client asks again from where it stopped.
fn blocks_in(
    data: &Path,
    stripes: &[Mutex<()>],
    from: u64,
    count: u32,
    tip: u64,
    pq_from: u64,
    fetch: &dyn Fn(u64) -> Result<Vec<u8>, String>,
) -> Result<Vec<Vec<u8>>, String> {
    let mut blocks = Vec::new();
    if count == 0 || from > tip {
        return Ok(blocks);
    }
    // `count` is at most MAX_BLOCKS, so this cannot overflow unless `from`
    // is near u64::MAX, which `from > tip` has already answered.
    let to = from.saturating_add(count as u64 - 1).min(tip);
    let mut fetched = 0usize;
    for h in from..=to {
        if let Some(b) = cached(data, h, pq_from) {
            blocks.push(b);
            continue;
        }
        if fetched == MAX_UNCACHED {
            break;
        }
        // One fetch per height at a time: whoever waited here finds it cached.
        let _turn = stripes[(h % stripes.len() as u64) as usize]
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(b) = cached(data, h, pq_from) {
            blocks.push(b);
            continue;
        }
        fetched += 1;
        match fetch(h) {
            Ok(b) => {
                store(data, h, &b);
                blocks.push(b);
            }
            Err(e) if blocks.is_empty() => return Err(e),
            Err(_) => break,
        }
    }
    Ok(blocks)
}

/// Files are grouped a thousand to a directory so the data dir stays listable.
///
/// A block cached before the PQ side existed (`ZYNCB1`) at or past NU8
/// (`pq_from`) may be missing PQ outputs, so it counts as not cached and is
/// fetched again, once; below NU8 there are none to miss.
fn cache_path(data: &Path, height: u64) -> PathBuf {
    data.join(format!("{}", height / 1000)).join(format!("{}.cb", height))
}

fn cached(data: &Path, height: u64, pq_from: u64) -> Option<Vec<u8>> {
    let bytes = std::fs::read(cache_path(data, height)).ok()?;
    if height >= pq_from && !CompactBlock::carries_pq(&bytes) {
        return None;
    }
    CompactBlock::decode(&bytes).is_some().then_some(bytes)
}

fn store(data: &Path, height: u64, bytes: &[u8]) {
    let path = cache_path(data, height);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, bytes)
        .and_then(|_| std::fs::rename(&tmp, &path))
        .is_err()
    {
        eprintln!("zyn-lightd: could not cache block {}", height);
    }
}

/// The compact form of one block, read whole from Zebra.
fn fetch_compact(s: &Server, height: u64) -> Result<Vec<u8>, String> {
    let raw = s.zebra.raw_block(height).map_err(|e| e.to_string())?;
    match Block::read(&raw[..], &s.network) {
        Ok(block) => Ok(CompactBlock::from_block(height, &block).encode_pq()),
        // NU8's v7 transactions (ZIP 248), which Block::read cannot parse:
        // read them ourselves, with the node's txids.
        Err(first) => {
            let txids = s
                .zebra
                .block_txids(height)
                .map_err(|e| e.to_string())?
                .iter()
                .map(|h| {
                    let b: Vec<u8> = (0..h.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(h.get(i..i + 2).unwrap_or("zz"), 16))
                        .collect::<Result<_, _>>()
                        .map_err(|_| format!("block {height}: txid {h} is not hex"))?;
                    let mut id: [u8; 32] = b.try_into().map_err(|_| format!("block {height}: txid {h} is not 32 bytes"))?;
                    id.reverse();
                    Ok(id)
                })
                .collect::<Result<Vec<_>, String>>()?;
            CompactBlock::from_raw_checked(height, &raw, &s.network, &txids)
                .map(|(b, pq_error)| match pq_error {
                    // Shielded sync goes on; the PQ side is refused (`as_asked`).
                    Some(e) => {
                        eprintln!("zyn-lightd: post-quantum side unreadable, serving it without: {e}");
                        b.encode()
                    }
                    None => b.encode_pq(),
                })
                .map_err(|e| format!("block {height} does not parse ({first}); read as v7: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_post_head_gives_its_method_and_length() {
        let head = b"POST /zec HTTP/1.1\r\nHost: x\r\ncontent-length: 13\r\nContent-Type: application/octet-stream";
        assert_eq!(
            parse_head(head),
            Some(Head {
                method: "POST".into(),
                length: 13
            })
        );
    }

    #[test]
    fn a_head_without_a_length_has_an_empty_body() {
        assert_eq!(parse_head(b"OPTIONS / HTTP/1.1\r\nHost: x").unwrap().length, 0);
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zyn-lightd-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn stripes() -> Vec<Mutex<()>> {
        (0..FETCH_STRIPES).map(|_| Mutex::new(())).collect()
    }

    fn compact(h: u64) -> Vec<u8> {
        CompactBlock { height: h, hash: [h as u8; 32], txs: vec![], pq: vec![] }.encode()
    }

    /// One request for a thousand blocks nobody has asked for used to be a
    /// thousand whole-block reads from the mainnet sequencer's Zebra (AUX-1).
    /// Now it is at most `MAX_UNCACHED`, and the wallet asks again.
    #[test]
    fn blocks_fetch_at_most_max_uncached_from_zebra() {
        let data = tmp("uncached");
        let calls = AtomicUsize::new(0);
        let fetch = |h: u64| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(compact(h))
        };
        let got = blocks_in(&data, &stripes(), 5_000, MAX_BLOCKS, 1_000_000, u64::MAX, &fetch).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), MAX_UNCACHED);
        assert_eq!(got.len(), MAX_UNCACHED, "a short reply, from the start of the range");
        assert_eq!(CompactBlock::decode(&got[0]).unwrap().height, 5_000);
        // What was fetched is cached, so the same range now goes further.
        let again = blocks_in(&data, &stripes(), 5_000, MAX_BLOCKS, 1_000_000, u64::MAX, &fetch).unwrap();
        assert_eq!(again.len(), 2 * MAX_UNCACHED);
        assert_eq!(calls.load(Ordering::SeqCst), 2 * MAX_UNCACHED);
        // A warm range is not limited.
        let warm = blocks_in(&data, &stripes(), 5_000, 2 * MAX_UNCACHED as u32, 1_000_000, u64::MAX, &|_| Err("no".into())).unwrap();
        assert_eq!(warm.len(), 2 * MAX_UNCACHED);
    }

    /// Ten wallets asking for the same new block make Zebra read it once.
    #[test]
    fn concurrent_requests_for_one_height_fetch_it_once() {
        let data = tmp("once");
        let st = stripes();
        let calls = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..10 {
                scope.spawn(|| {
                    let fetch = |h: u64| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(50));
                        Ok(compact(h))
                    };
                    assert_eq!(blocks_in(&data, &st, 77, 1, 100, u64::MAX, &fetch).unwrap().len(), 1);
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// An empty or out-of-range request is an empty answer, not an overflow.
    #[test]
    fn an_empty_or_impossible_range_is_answered_empty() {
        let data = tmp("empty");
        let never = |_: u64| -> Result<Vec<u8>, String> { panic!("nothing to fetch") };
        assert!(blocks_in(&data, &stripes(), 0, 0, 100, u64::MAX, &never).unwrap().is_empty());
        assert!(blocks_in(&data, &stripes(), u64::MAX, MAX_BLOCKS, 100, u64::MAX, &never).unwrap().is_empty());
        assert!(blocks_in(&data, &stripes(), 101, 5, 100, u64::MAX, &never).unwrap().is_empty());
    }

    /// The BLOCKS budget gives back its place however a request ends.
    #[test]
    fn a_slot_is_refused_past_its_cap_and_returned_on_drop() {
        let busy = AtomicUsize::new(0);
        let held: Vec<_> = (0..MAX_BLOCKS_IN_FLIGHT).map(|_| Slot::take(&busy, MAX_BLOCKS_IN_FLIGHT).unwrap()).collect();
        assert!(Slot::take(&busy, MAX_BLOCKS_IN_FLIGHT).is_none());
        drop(held);
        assert_eq!(busy.load(Ordering::SeqCst), 0);
        assert!(Slot::take(&busy, MAX_BLOCKS_IN_FLIGHT).is_some());
    }

    /// Past `MAX_CONNECTIONS` silent sockets, the next client is told the
    /// server is busy instead of the process running out of descriptors.
    #[test]
    fn connections_beyond_the_cap_are_answered_busy() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        // A server whose Zebra is never reached: the idle clients say nothing.
        let zebra = Zebra::connect_reader("127.0.0.1", 1, None, ZebraNet::Testnet).unwrap();
        let s = Arc::new(Server::new(zebra, Network::TestNetwork, tmp("conns")));
        std::thread::spawn(move || accept_loop(l, s, handle, |st| {
            let _ = write_frame(st, &reply::err(BUSY));
        }));
        let idle: Vec<_> = (0..MAX_CONNECTIONS).map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap()).collect();
        let mut answer = None;
        for _ in 0..50 {
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            c.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            if let Ok(f) = read_frame(&mut c, 1 << 16) {
                answer = Some(f);
                break;
            }
        }
        let f = answer.expect("a busy answer");
        assert!(matches!(unwrap_reply(&f), Err(zyn_custody::lightd::LightError::Server(m)) if m == BUSY));
        drop(idle);
    }

    /// A client sending one byte every few hundred milliseconds holds a
    /// connection only until its request's deadline, on either door; a
    /// per-read timeout alone would have kept it forever.
    #[test]
    fn a_trickling_client_is_dropped_at_the_deadline() {
        use std::io::{Read, Write};
        for http in [false, true] {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            let zebra = Zebra::connect_reader("127.0.0.1", 1, None, ZebraNet::Testnet).unwrap();
            let mut server = Server::new(zebra, Network::TestNetwork, tmp("trickle"));
            server.deadline = Duration::from_millis(800);
            let s = Arc::new(server);
            std::thread::spawn(move || {
                if http {
                    accept_loop(l, s, handle_http, |_| {})
                } else {
                    accept_loop(l, s, handle, |_| {})
                }
            });
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let start = std::time::Instant::now();
            let trickle: &[u8] = if http { b"POST / HTTP/1.1\r\nHost: slow.example\r\nX-Pad: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" } else { &[0, 0, 0, 200] };
            let mut dropped = false;
            for b in trickle.iter().cycle().take(60) {
                if c.write_all(&[*b]).is_err() {
                    dropped = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
                c.set_nonblocking(true).unwrap();
                let mut one = [0u8; 1];
                // A closed socket reads 0 (or a reset); an open one would block.
                dropped = match c.read(&mut one) {
                    Ok(0) => true,
                    Ok(_) => false,
                    Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
                };
                c.set_nonblocking(false).unwrap();
                if dropped {
                    break;
                }
            }
            let took = start.elapsed();
            assert!(dropped, "http={http}: the trickle was never cut off");
            assert!(took >= Duration::from_millis(700) && took < Duration::from_secs(4), "http={http}: {took:?}");
        }
    }

    /// A server on a free port whose Zebra is never reached, with short
    /// deadlines for the tests.
    fn short_server(http: bool) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let zebra = Zebra::connect_reader("127.0.0.1", 1, None, ZebraNet::Testnet).unwrap();
        let mut server = Server::new(zebra, Network::TestNetwork, tmp(&format!("short-{port}")));
        server.deadline = Duration::from_millis(800);
        server.idle = Duration::from_millis(800);
        let s = Arc::new(server);
        std::thread::spawn(move || {
            if http {
                accept_loop(l, s, handle_http, |_| {})
            } else {
                accept_loop(l, s, handle, |_| {})
            }
        });
        port
    }

    /// Whether the server has closed `c`, without waiting.
    fn closed(c: &mut TcpStream) -> bool {
        use std::io::Read;
        c.set_nonblocking(true).unwrap();
        let mut one = [0u8; 1];
        let r = match c.read(&mut one) {
            Ok(0) => true,
            Ok(_) => false,
            Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
        };
        c.set_nonblocking(false).unwrap();
        r
    }

    /// Declaring the largest frame and sending a byte a second used to buy
    /// the time the declared size earned. The body's deadline now grows
    /// only with what arrives: dropped at the base deadline, on both doors.
    #[test]
    fn a_large_declared_frame_trickled_is_dropped_at_the_base_deadline() {
        use std::io::Write;
        for http in [false, true] {
            let port = short_server(http);
            let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
            if http {
                c.write_all(format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", HTTP_MAX_BODY).as_bytes()).unwrap();
            } else {
                c.write_all(&(TCP_MAX_FRAME as u32).to_be_bytes()).unwrap();
            }
            let start = std::time::Instant::now();
            let mut dropped = false;
            for _ in 0..40 {
                if c.write_all(&[OP_SEND]).is_err() || closed(&mut c) {
                    dropped = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let took = start.elapsed();
            assert!(dropped, "http={http}: never cut off");
            assert!(took < Duration::from_millis(2000), "http={http}: {took:?}");
        }
    }

    /// A request that does not decode is answered and the connection closed,
    /// so rubbish cannot keep resetting a connection's deadline.
    #[test]
    fn a_client_sending_bad_frames_is_disconnected() {
        use std::io::Write;
        let port = short_server(false);
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        c.write_all(&[0, 0, 0, 1, 0xEE]).unwrap();
        let f = read_frame(&mut c, 1 << 16).unwrap();
        assert!(matches!(unwrap_reply(&f), Err(zyn_custody::lightd::LightError::Server(m)) if m == "unknown op"));
        // The next bad frame finds the connection gone.
        let _ = c.write_all(&[0, 0, 0, 1, 0xEE]);
        assert!(read_frame(&mut c, 1 << 16).is_err(), "the connection was closed after the first");
    }

    /// Between requests a connection waits only the idle deadline.
    #[test]
    fn an_idle_connection_is_closed_at_the_idle_deadline() {
        let port = short_server(false);
        let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
        std::thread::sleep(Duration::from_millis(1300));
        assert!(closed(&mut c));
    }

    #[test]
    fn what_is_not_http_is_refused() {
        assert_eq!(parse_head(b"\x02\x00\x00"), None);
        assert_eq!(parse_head(b"POST / SMTP\r\n"), None);
        assert_eq!(parse_head(b"POST / HTTP/1.1\r\nContent-Length: lots"), None);
    }

    /// A block cached before the PQ side existed is fetched again past NU8,
    /// and each request gets the encoding it asked for.
    #[test]
    fn old_cache_past_nu8_is_refetched_and_both_encodings_are_served() {
        let data = tmp("pq");
        let old = |h: u64| CompactBlock { height: h, hash: [1; 32], txs: vec![], pq: vec![] };
        for h in [10, 20] {
            store(&data, h, &old(h).encode());
        }
        let calls = AtomicUsize::new(0);
        let fetch = |h: u64| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(old(h).encode_pq())
        };
        // NU8 at 15: 10 stays cached, 20 is fetched again.
        let got = blocks_in(&data, &stripes(), 10, 11, 30, 15, &fetch).unwrap();
        assert_eq!(got.len(), 11);
        assert_eq!(calls.load(Ordering::SeqCst), 10, "11..=20 fetched, 10 cached");
        assert!(CompactBlock::carries_pq(&cached(&data, 20, 15).unwrap()));
        for b in &got {
            assert!(CompactBlock::carries_pq(&as_asked(b, true)));
            assert!(!CompactBlock::carries_pq(&as_asked(b, false)));
            assert_eq!(CompactBlock::decode(&as_asked(b, false)), CompactBlock::decode(&as_asked(b, true)));
        }
    }

    #[test]
    fn a_block_without_its_pq_side_is_refused_to_a_pq_request_only() {
        let v1 = CompactBlock { height: 20, hash: [1; 32], txs: vec![], pq: vec![] }.encode();
        let v2 = CompactBlock { height: 21, hash: [1; 32], txs: vec![], pq: vec![] }.encode_pq();
        assert!(pq_whole(&[v1.clone(), v2.clone()], 20, false, 15).is_ok());
        assert!(pq_whole(&[v1.clone(), v2.clone()], 20, true, 15).is_err());
        // Before NU8 there is nothing to miss.
        assert!(pq_whole(&[v1, v2], 20, true, 25).is_ok());
    }
}
