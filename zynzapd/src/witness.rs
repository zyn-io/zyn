//! The witness for offline payments (`objectvm::witness`).
//!
//! A witness is one ed25519 key in a `k`-of-`n` set. Its job is to
//! countersign each nullifier at most once, so two people offline cannot
//! both be paid with one note. Its state is the set of nullifiers it has
//! countersigned, each with the body digest it countersigned it for.
//!
//! # What it checks before it records anything
//!
//! A nullifier, once recorded, is spoken for: the witness will never sign it
//! for another body. So it records one only for a real spend
//! (`objectvm::witness::verify_request`): the note's lock proof against a
//! snapshot root this witness holds, the hops that made any note received
//! offline, the owner's signature over the request, and the body held to the
//! chain's own `check_shape`. A stranger who knows a published nullifier
//! cannot ask for it, so cannot freeze someone's note until expiry.
//!
//! The cost is that the witness sees the request: the body (amounts and
//! recipients' account ids) and the lock (owner, commitment, expiry). It
//! keeps none of it, only the nullifier and the digest.
//!
//! # Crash safety
//!
//! The state is an append-only file of fixed 68-byte records,
//! `nullifier ‖ digest ‖ check`. A request's records are written and
//! `fsync`ed **before** the signature leaves the process, so a witness that
//! dies at any point has either recorded a nullifier or never signed for it.
//! On start, a torn tail (a crash mid-write, never answered) is cut off; a
//! bad record before a good one stops the witness, because a witness that has
//! forgotten what it signed would sign it again.
//!
//! # The format
//!
//! Bytes, so the same request travels over HTTP, Bluetooth or a QR code:
//!
//! ```text
//!   request   objectvm::witness::CosignRequest  ("ZYNWIT1" 02 …)
//!   response  "ZYNWIT1" 01 ‖ 00 ‖ index u8 ‖ signature 64        signed
//!             "ZYNWIT1" 01 ‖ 01 ‖ nullifier 32                    already signed for another body
//!             "ZYNWIT1" 01 ‖ 02 ‖ len u32 ‖ utf-8 reason          refused
//! ```

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ed25519_dalek::{Signer, SigningKey};
use objectvm::witness::{cosign_message, quorum, set_id, verify_request, Cosig, CosignRequest, LockProof, WitnessSet};
use sha2::{Digest, Sha256};
use zyn_vm::commit::Hash;

const MAGIC: &[u8; 8] = b"ZYNWIT1\x01";
const RECORD: usize = 68;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Response {
    Signed(Cosig),
    /// This nullifier was already countersigned for a different body.
    Conflict(Hash),
    Refused(String),
}

impl Response {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = MAGIC.to_vec();
        match self {
            Response::Signed(c) => {
                v.push(0);
                v.push(c.index);
                v.extend_from_slice(&c.signature);
            }
            Response::Conflict(n) => {
                v.push(1);
                v.extend_from_slice(n);
            }
            Response::Refused(why) => {
                v.push(2);
                v.extend_from_slice(&(why.len() as u32).to_be_bytes());
                v.extend_from_slice(why.as_bytes());
            }
        }
        v
    }

    pub fn decode(b: &[u8]) -> Option<Response> {
        let b = b.strip_prefix(MAGIC.as_slice())?;
        match b.first()? {
            0 if b.len() == 66 => Some(Response::Signed(Cosig { index: b[1], signature: b[2..66].try_into().ok()? })),
            1 if b.len() == 33 => Some(Response::Conflict(b[1..33].try_into().ok()?)),
            2 if b.len() >= 5 => {
                let n = u32::from_be_bytes(b[1..5].try_into().ok()?) as usize;
                (b.len() == 5 + n).then(|| String::from_utf8_lossy(&b[5..]).into_owned()).map(Response::Refused)
            }
            _ => None,
        }
    }
}

fn check(n: &Hash, d: &Hash) -> [u8; 4] {
    let mut h = Sha256::new();
    h.update(b"zyn.witness.record.v1");
    h.update(n);
    h.update(d);
    let out = h.finalize();
    [out[0], out[1], out[2], out[3]]
}

/// The nullifiers this key has countersigned, on disk.
pub struct Store {
    path: PathBuf,
    file: File,
    seen: BTreeMap<Hash, Hash>,
}

impl Store {
    /// Open or create the state file, replaying every record.
    pub fn open(path: &Path) -> Result<Store, String> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)
            .map_err(|e| format!("witness state {}: {e}", path.display()))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|e| format!("witness state: {e}"))?;
        let whole = bytes.len() / RECORD;
        let mut seen = BTreeMap::new();
        let mut good = 0usize;
        let ok = |i: usize| {
            let r = &bytes[i * RECORD..(i + 1) * RECORD];
            r[64..68] == check(&r[..32].try_into().unwrap(), &r[32..64].try_into().unwrap())
        };
        for i in 0..whole {
            let r = &bytes[i * RECORD..(i + 1) * RECORD];
            let n: Hash = r[..32].try_into().unwrap();
            let d: Hash = r[32..64].try_into().unwrap();
            if !ok(i) {
                // A torn tail is a write that was never answered: every
                // record from here on is bad. A bad record before a good one
                // is damage, and a witness that has lost what it signed
                // would sign it again.
                if (i..whole).all(|j| !ok(j)) {
                    break;
                }
                return Err(format!("witness state {} is damaged at record {i}; refusing to start", path.display()));
            }
            if let Some(prev) = seen.insert(n, d) {
                if prev != d {
                    return Err(format!("witness state {} records one nullifier for two bodies", path.display()));
                }
            }
            good = i + 1;
        }
        if good * RECORD != bytes.len() {
            file.set_len((good * RECORD) as u64).map_err(|e| format!("witness state: {e}"))?;
            file.sync_all().map_err(|e| format!("witness state: {e}"))?;
            file.seek(SeekFrom::End(0)).map_err(|e| format!("witness state: {e}"))?;
        }
        Ok(Store { path: path.to_path_buf(), file, seen })
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The body a nullifier was countersigned for, if it was.
    pub fn signed_for(&self, n: &Hash) -> Option<&Hash> {
        self.seen.get(n)
    }

    /// Record every new nullifier and make it durable. `Err` with the first
    /// nullifier already held for another body, and nothing written.
    fn record(&mut self, nullifiers: &[Hash], digest: &Hash) -> Result<Result<(), Hash>, String> {
        for n in nullifiers {
            if let Some(d) = self.seen.get(n) {
                if d != digest {
                    return Ok(Err(*n));
                }
            }
        }
        let fresh: Vec<&Hash> = nullifiers.iter().filter(|n| !self.seen.contains_key(*n)).collect();
        if !fresh.is_empty() {
            let mut buf = Vec::with_capacity(fresh.len() * RECORD);
            for n in &fresh {
                buf.extend_from_slice(*n);
                buf.extend_from_slice(digest);
                buf.extend_from_slice(&check(n, digest));
            }
            self.file.write_all(&buf).map_err(|e| format!("witness state write: {e}"))?;
            // Durable before anyone sees a signature.
            self.file.sync_data().map_err(|e| format!("witness state fsync: {e}"))?;
            for n in fresh {
                self.seen.insert(*n, *digest);
            }
        }
        Ok(Ok(()))
    }
}

/// The snapshot roots a witness accepts proofs against, and the chain's
/// epoch when they were fetched. Read from a file of `epoch root` lines and
/// one `now <epoch> <unix secs>` line that the
/// operator refreshes whenever the witness is online (from the node's
/// `zyn_witnessRoots`), so a witness that has been offline keeps working
/// from the roots it last saw.
#[derive(Clone, Debug, Default)]
pub struct Roots {
    pub file: Option<PathBuf>,
    pub fixed: Vec<(u64, Hash)>,
}

impl Roots {
    /// The chain's own epoch when the roots were fetched, and when (unix
    /// seconds, this machine's clock): the file's `now <epoch> <secs>` line,
    /// which `ops/witness-roots.sh` writes from `zyn_witnessRoots`. None for
    /// roots fixed in code, or a file without the line.
    pub fn clock(&self) -> Option<(u64, u64)> {
        let text = std::fs::read_to_string(self.file.as_ref()?).ok()?;
        text.lines().find_map(|line| {
            let mut it = line.split_whitespace();
            (it.next()? == "now").then_some(())?;
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
    }

    pub fn load(&self) -> Vec<(u64, Hash)> {
        let mut v = self.fixed.clone();
        if let Some(f) = &self.file {
            if let Ok(text) = std::fs::read_to_string(f) {
                for line in text.lines() {
                    let mut it = line.split_whitespace();
                    if let (Some(e), Some(r)) = (it.next().and_then(|e| e.parse::<u64>().ok()), it.next().and_then(unhex)) {
                        if let Ok(r) = <[u8; 32]>::try_from(r) {
                            v.push((e, r));
                        }
                    }
                }
            }
        }
        v
    }
}

/// One witness key, its set, and its state.
pub struct Witness {
    pub chain_id: u32,
    pub set: WitnessSet,
    pub index: u8,
    pub roots: Roots,
    /// Epochs of lock and frame a payment must have left, as a recipient asks.
    pub margin: u64,
    /// The chain's notes-per-intent limit.
    pub max_io: u32,
    /// The shortest an epoch can take, in milliseconds: the epochs since the
    /// roots were fetched are counted at this, the fastest rate. An epoch
    /// seals after 10 s or as soon as 64 intents fill it, so the nominal
    /// rate would undercount a busy chain. Default: the floor the node holds
    /// (`epoch_floor::min_epoch_ms`).
    pub min_epoch_ms: u64,
    /// Roots fetched longer ago than this are too old: the witness refuses
    /// until they are refreshed. None: `margin` epochs at the fastest rate,
    /// so the worst-case advance in that time stays inside the margin.
    pub max_roots_age_secs: Option<u64>,
    key: SigningKey,
    store: Mutex<Store>,
}

impl Witness {
    /// `key` must be one of `set`'s keys.
    pub fn new(chain_id: u32, set: WitnessSet, key: SigningKey, store: Store, roots: Roots) -> Result<Witness, String> {
        set.check().map_err(|e| e.to_string())?;
        let public = key.verifying_key().to_bytes();
        let index = set.keys.iter().position(|k| k == &public).ok_or("this key is not in the witness set")? as u8;
        Ok(Witness { chain_id, set, index, roots, margin: 100, max_io: 16, min_epoch_ms: crate::epoch_floor::min_epoch_ms(chain_id), max_roots_age_secs: None, key, store: Mutex::new(store) })
    }

    pub fn id(&self) -> Hash {
        self.set.id()
    }

    /// The epoch to judge expiries by (WAL-5), at the latest the chain can be:
    /// its epoch when the roots were fetched (not the newest root's, which
    /// lags a snapshot), plus the time since at the fastest an epoch can
    /// seal (`min_epoch_ms`). A roots file without that reading, one older
    /// than the roots age limit, or a clock behind the fetch, refuses: an
    /// old "now" would countersign for a lock that has already ended. Roots
    /// fixed in code carry no time and are taken as now.
    pub fn now(&self, known: &[(u64, Hash)]) -> Result<u64, String> {
        if self.roots.file.is_none() {
            return Ok(known.iter().map(|(e, _)| *e).max().unwrap_or(0));
        }
        let Some((epoch, at)) = self.roots.clock() else {
            return Err("the roots file does not say the chain's epoch when it was fetched; refresh it with ops/witness-roots.sh".into());
        };
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let Some(age) = secs.checked_sub(at) else {
            return Err("this machine's clock is behind the time its roots were fetched; check the clock, then refresh the roots".into());
        };
        let min_ms = self.min_epoch_ms.max(1);
        let limit = self.max_roots_age_secs.unwrap_or(self.margin.saturating_mul(min_ms) / 1000);
        if age > limit {
            return Err(format!("this witness's snapshot roots were fetched {age} s ago (the limit is {limit} s); refresh them from the node first"));
        }
        // Rounded up, and the second under way counted too.
        Ok(epoch.saturating_add((age.saturating_add(1).saturating_mul(1000)).div_ceil(min_ms)))
    }

    pub fn public(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn countersign(&self, req: &CosignRequest) -> Response {
        if req.chain_id != self.chain_id {
            return Response::Refused("this witness serves another chain".into());
        }
        let known = self.roots.load();
        let now = match self.now(&known) {
            Ok(n) => n,
            Err(why) => return Response::Refused(why),
        };
        let roots: Vec<Hash> = known.iter().map(|(_, r)| *r).collect();
        let (nullifiers, digest) = match verify_request(req, &self.set, &roots, now, self.margin, self.max_io) {
            Ok(v) => v,
            Err(e) => return Response::Refused(format!("not a spend this witness can countersign: {e:?}")),
        };
        let mut store = match self.store.lock() {
            Ok(s) => s,
            Err(_) => return Response::Refused("witness state unavailable".into()),
        };
        match store.record(&nullifiers, &digest) {
            Ok(Ok(())) => {}
            Ok(Err(n)) => return Response::Conflict(n),
            Err(e) => return Response::Refused(e),
        }
        drop(store);
        let msg = cosign_message(self.chain_id, &self.id(), &nullifiers, &digest);
        Response::Signed(Cosig { index: self.index, signature: self.key.sign(&msg).to_bytes() })
    }

    /// Bytes in, bytes out: the transport-agnostic entry point.
    pub fn handle(&self, bytes: &[u8]) -> Vec<u8> {
        match CosignRequest::decode(bytes) {
            Some(req) => self.countersign(&req),
            None => Response::Refused("not a witness request".into()),
        }
        .encode()
    }

    pub fn recorded(&self) -> usize {
        self.store.lock().map(|s| s.len()).unwrap_or(0)
    }

    pub fn info_json(&self) -> String {
        serde_json::json!({
            "chain": self.chain_id,
            "witness": hex(&self.id()),
            "index": self.index,
            "key": hex(&self.public()),
            "keys": self.set.keys.iter().map(|k| hex(k)).collect::<Vec<_>>(),
            "threshold": self.set.threshold,
            "signed": self.recorded(),
        })
        .to_string()
    }
}

/// A quorum certificate from responses gathered from `k` of the set's keys.
/// Every signature is checked, so one bad peer cannot spoil a certificate.
pub fn assemble(set: &WitnessSet, req: &CosignRequest, responses: &[Response]) -> Result<Vec<Cosig>, String> {
    let msg = cosign_message(req.chain_id, &set.id(), &req.body.nullifiers(), &req.body.digest(req.chain_id));
    let mut cert: Vec<Cosig> = Vec::new();
    for r in responses {
        match r {
            Response::Signed(c) => {
                if cert.iter().any(|x| x.index == c.index) {
                    continue;
                }
                if quorum(&WitnessSet { keys: set.keys.clone(), threshold: 0 }, &[*c], &msg).is_ok() {
                    cert.push(*c);
                }
            }
            Response::Conflict(n) => return Err(format!("the witness already countersigned {} for another payment", hex(n))),
            Response::Refused(_) => {}
        }
        if cert.len() >= set.threshold as usize {
            break;
        }
    }
    cert.sort_by_key(|c| c.index);
    quorum(set, &cert, &msg).map_err(|e| e.to_string())?;
    Ok(cert)
}

/// Ask each witness peer over local HTTP, until a quorum has answered.
pub fn collect(set: &WitnessSet, req: &CosignRequest, peers: &[String]) -> Result<Vec<Cosig>, String> {
    let body = req.encode().ok_or("a request carries Ed25519 frames only")?;
    let mut responses = Vec::new();
    for p in peers {
        let url = format!("{}/cosign", p.trim_end_matches('/'));
        let got = ureq::post(&url).timeout(Duration::from_secs(5)).set("content-type", "application/octet-stream").send_bytes(&body);
        let Ok(resp) = got else { continue };
        let mut bytes = Vec::new();
        if resp.into_reader().take(4096).read_to_end(&mut bytes).is_err() {
            continue;
        }
        if let Some(r) = Response::decode(&bytes) {
            let conflict = matches!(r, Response::Conflict(_));
            responses.push(r);
            if conflict {
                break;
            }
        }
        if responses.iter().filter(|r| matches!(r, Response::Signed(_))).count() >= set.threshold as usize {
            break;
        }
    }
    assemble(set, req, &responses)
}

/// How a witness serves HTTP.
#[derive(Clone, Debug)]
pub struct ServeLimits {
    /// Connections handled at once.
    pub workers: usize,
    /// Of those, from one address.
    pub per_address: usize,
    /// From accept to the last byte of the answer.
    pub deadline: Duration,
    /// Origins a browser may call from. Default none: only non-browser
    /// clients, and wallets the operator names.
    pub origins: Vec<String>,
}

impl Default for ServeLimits {
    fn default() -> Self {
        ServeLimits { workers: 16, per_address: 4, deadline: Duration::from_secs(5), origins: Vec::new() }
    }
}

/// Serve one witness over plain HTTP on `listener`.
///
/// `POST /cosign` takes a request as `application/octet-stream` and answers
/// a response the same way; the content type is not one a page can send
/// without a CORS preflight, and only an origin in `limits.origins` passes
/// one. `GET /witness` describes the witness.
///
/// Each connection is handled on one of `workers` threads and must finish
/// within `deadline` of being accepted, so a client that drips bytes holds
/// one worker for at most that long; one address holds at most
/// `per_address` workers. Connections beyond either are closed at once.
pub fn serve(listener: TcpListener, w: Arc<Witness>, limits: ServeLimits) {
    let busy: Arc<Mutex<(usize, BTreeMap<IpAddr, usize>)>> = Arc::new(Mutex::new((0, BTreeMap::new())));
    for stream in listener.incoming() {
        let Ok(s) = stream else { continue };
        let accepted = Instant::now();
        let ip = s.peer_addr().map(|a| a.ip()).unwrap_or(IpAddr::from([0, 0, 0, 0]));
        {
            let mut b = busy.lock().unwrap();
            let mine = b.1.get(&ip).copied().unwrap_or(0);
            if b.0 >= limits.workers || mine >= limits.per_address {
                drop(s);
                continue;
            }
            b.0 += 1;
            *b.1.entry(ip).or_insert(0) += 1;
        }
        let (w, busy, limits) = (w.clone(), busy.clone(), limits.clone());
        std::thread::spawn(move || {
            answer(s, &w, &limits, accepted);
            let mut b = busy.lock().unwrap();
            b.0 -= 1;
            if let Some(n) = b.1.get_mut(&ip) {
                *n -= 1;
                if *n == 0 {
                    b.1.remove(&ip);
                }
            }
        });
    }
}

fn answer(mut s: TcpStream, w: &Witness, limits: &ServeLimits, accepted: Instant) {
    let deadline = accepted + limits.deadline;
    let Some(req) = read_request(&mut s, deadline) else { return };
    let origin = req.header("origin");
    let allowed = origin.as_deref().filter(|o| limits.origins.iter().any(|x| x == o));
    if origin.is_some() && allowed.is_none() {
        respond(&mut s, deadline, "403 Forbidden", "text/plain", b"origin not allowed", None);
        return;
    }
    let (status, ctype, body): (&str, &str, Vec<u8>) = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/witness") => ("200 OK", "application/json", w.info_json().into_bytes()),
        ("OPTIONS", "/cosign") => ("204 No Content", "text/plain", Vec::new()),
        ("POST", "/cosign") if req.header("content-type").as_deref() != Some("application/octet-stream") => {
            ("415 Unsupported Media Type", "text/plain", b"send application/octet-stream".to_vec())
        }
        ("POST", "/cosign") => ("200 OK", "application/octet-stream", w.handle(&req.body)),
        _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
    };
    respond(&mut s, deadline, status, ctype, &body, allowed);
}

fn respond(s: &mut TcpStream, deadline: Instant, status: &str, ctype: &str, body: &[u8], origin: Option<&str>) {
    let Some(left) = deadline.checked_duration_since(Instant::now()) else { return };
    let _ = s.set_write_timeout(Some(left.max(Duration::from_millis(1))));
    let cors = origin
        .map(|o| format!("Access-Control-Allow-Origin: {o}\r\nAccess-Control-Allow-Methods: POST, GET\r\nAccess-Control-Allow-Headers: content-type\r\nVary: Origin\r\n"))
        .unwrap_or_default();
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\n{cors}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let _ = s.write_all(head.as_bytes()).and_then(|_| s.write_all(body));
}

struct HttpRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<String> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string())
    }
}

/// The most a request body may be: generous for a few chained hops.
const MAX_BODY: usize = 64 * 1024;

/// Read one request, giving up at `deadline` however the bytes arrive.
fn read_request(s: &mut TcpStream, deadline: Instant) -> Option<HttpRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut read = |s: &mut TcpStream, buf: &mut Vec<u8>| -> Option<()> {
        let left = deadline.checked_duration_since(Instant::now())?;
        s.set_read_timeout(Some(left.max(Duration::from_millis(1)))).ok()?;
        let n = s.read(&mut chunk).ok()?;
        if n == 0 || Instant::now() > deadline {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        Some(())
    };
    let head_end = loop {
        read(s, &mut buf)?;
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > 8192 {
            return None;
        }
    };
    let head = std::str::from_utf8(&buf[..head_end]).ok()?;
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    let len = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
    if len > MAX_BODY {
        return None;
    }
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        read(s, &mut body)?;
    }
    body.truncate(len);
    Some(HttpRequest { method, path, headers, body })
}

/// The id of a witness set, from its keys and threshold.
pub fn witness_id(keys: &[[u8; 32]], threshold: u8) -> Hash {
    set_id(keys, threshold)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect()
}

fn path_json(p: &[zyn_vm::commit::ProofStep]) -> serde_json::Value {
    serde_json::Value::Array(p.iter().map(|s| serde_json::json!({ "sibling": hex(&s.sibling), "right": s.node_is_right })).collect())
}

/// A lock proof as the node serves it and Nap reads it (`src/offline.js`).
pub fn lock_proof_json(p: &LockProof) -> serde_json::Value {
    serde_json::json!({
        "epoch": p.epoch,
        "root": hex(&p.root),
        "sections": p.sections.iter().map(|s| hex(s)).collect::<Vec<_>>(),
        "commitment": hex(&p.commitment),
        "lock": {
            "owner": hex(&p.lock.owner),
            "witness": hex(&p.lock.witness),
            "expires_at_epoch": p.lock.expires_at_epoch,
            "nullifier": hex(&p.lock.nullifier),
        },
        "lock_path": path_json(&p.lock_path),
        "bond": {
            "operator": hex(&p.bond.operator),
            "keys": p.bond.set.keys.iter().map(|k| hex(k)).collect::<Vec<_>>(),
            "threshold": p.bond.set.threshold,
            "asset": hex(&p.bond.asset),
            "remaining": p.bond.remaining.0.to_string(),
            "until_epoch": p.bond.until_epoch,
        },
        "bond_path": path_json(&p.bond_path),
        "locks_root": hex(&p.locks_root),
        "retired_root": hex(&p.retired_root),
        "claimed_root": hex(&p.claimed_root),
    })
}
