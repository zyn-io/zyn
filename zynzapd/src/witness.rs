//! The witness for offline payments (`objectvm::witness`).
//!
//! A witness is one ed25519 key in a `k`-of-`n` set. Its whole job is to
//! countersign each nullifier at most once, so two people offline cannot
//! both be paid with one note. Its whole state is the set of nullifiers it
//! has countersigned, each with the body digest it countersigned it for.
//!
//! # Crash safety
//!
//! The state is an append-only file of fixed 68-byte records,
//! `nullifier ‖ digest ‖ check`. A request's records are written and
//! `fsync`ed **before** the signature leaves the process, so a witness that
//! dies at any point has either recorded a nullifier or never signed for it.
//! On start, a torn record at the tail (a crash mid-write, never answered)
//! is cut off; a bad record anywhere else stops the witness, because a
//! witness that has forgotten what it signed would sign it again.
//!
//! # The request format
//!
//! Bytes, so the same request travels over HTTP, Bluetooth or a QR code:
//!
//! ```text
//!   request   "ZYNWIT1" 01 ‖ chain u32 ‖ witness 32 ‖ count u32 ‖ nullifiers ‖ digest 32
//!   response  "ZYNWIT1" 01 ‖ 00 ‖ index u8 ‖ signature 64        signed
//!             "ZYNWIT1" 01 ‖ 01 ‖ nullifier 32                    already signed for another body
//!             "ZYNWIT1" 01 ‖ 02 ‖ len u32 ‖ utf-8 reason          refused
//! ```
//!
//! The witness learns the nullifiers and a digest. It never sees an amount,
//! an owner or a recipient.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ed25519_dalek::{Signer, SigningKey};
use objectvm::witness::{cosign_message, quorum, set_id, Cosig, LockProof, WitnessSet};
use sha2::{Digest, Sha256};
use zyn_vm::commit::Hash;

const MAGIC: &[u8; 8] = b"ZYNWIT1\x01";
const RECORD: usize = 68;
/// Most nullifiers in one request: a spend's inputs are at most `max_io`.
pub const MAX_NULLIFIERS: usize = 256;

/// One request for a countersignature.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Request {
    pub chain_id: u32,
    pub witness: Hash,
    pub nullifiers: Vec<Hash>,
    pub digest: Hash,
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = MAGIC.to_vec();
        v.extend_from_slice(&self.chain_id.to_be_bytes());
        v.extend_from_slice(&self.witness);
        v.extend_from_slice(&(self.nullifiers.len() as u32).to_be_bytes());
        for n in &self.nullifiers {
            v.extend_from_slice(n);
        }
        v.extend_from_slice(&self.digest);
        v
    }

    pub fn decode(b: &[u8]) -> Option<Request> {
        let b = b.strip_prefix(MAGIC.as_slice())?;
        if b.len() < 4 + 32 + 4 {
            return None;
        }
        let chain_id = u32::from_be_bytes(b[0..4].try_into().ok()?);
        let witness: Hash = b[4..36].try_into().ok()?;
        let count = u32::from_be_bytes(b[36..40].try_into().ok()?) as usize;
        if count == 0 || count > MAX_NULLIFIERS || b.len() != 40 + 32 * count + 32 {
            return None;
        }
        let nullifiers = (0..count).map(|i| b[40 + 32 * i..72 + 32 * i].try_into().unwrap()).collect();
        let digest: Hash = b[40 + 32 * count..].try_into().ok()?;
        Some(Request { chain_id, witness, nullifiers, digest })
    }

    /// What every key in the set signs for this request.
    pub fn message(&self) -> Hash {
        cosign_message(self.chain_id, &self.witness, &self.nullifiers, &self.digest)
    }
}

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

    /// Record every new nullifier of `req` and make it durable. `Err` with
    /// the first nullifier already held for another body, and nothing written.
    fn record(&mut self, req: &Request) -> Result<Result<(), Hash>, String> {
        for n in &req.nullifiers {
            if let Some(d) = self.seen.get(n) {
                if d != &req.digest {
                    return Ok(Err(*n));
                }
            }
        }
        let fresh: Vec<&Hash> = req.nullifiers.iter().filter(|n| !self.seen.contains_key(*n)).collect();
        if !fresh.is_empty() {
            let mut buf = Vec::with_capacity(fresh.len() * RECORD);
            for n in &fresh {
                buf.extend_from_slice(*n);
                buf.extend_from_slice(&req.digest);
                buf.extend_from_slice(&check(n, &req.digest));
            }
            self.file.write_all(&buf).map_err(|e| format!("witness state write: {e}"))?;
            // Durable before anyone sees a signature.
            self.file.sync_data().map_err(|e| format!("witness state fsync: {e}"))?;
            for n in fresh {
                self.seen.insert(*n, req.digest);
            }
        }
        Ok(Ok(()))
    }
}

/// One witness key, its set, and its state.
pub struct Witness {
    pub chain_id: u32,
    pub set: WitnessSet,
    pub index: u8,
    key: SigningKey,
    store: Mutex<Store>,
}

impl Witness {
    /// `key` must be one of `set`'s keys.
    pub fn new(chain_id: u32, set: WitnessSet, key: SigningKey, store: Store) -> Result<Witness, String> {
        set.check().map_err(|e| e.to_string())?;
        let public = key.verifying_key().to_bytes();
        let index = set.keys.iter().position(|k| k == &public).ok_or("this key is not in the witness set")? as u8;
        Ok(Witness { chain_id, set, index, key, store: Mutex::new(store) })
    }

    pub fn id(&self) -> Hash {
        self.set.id()
    }

    pub fn public(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn countersign(&self, req: &Request) -> Response {
        if req.chain_id != self.chain_id {
            return Response::Refused("this witness serves another chain".into());
        }
        if req.witness != self.id() {
            return Response::Refused("this key is not that witness".into());
        }
        if req.nullifiers.is_empty() || req.nullifiers.len() > MAX_NULLIFIERS {
            return Response::Refused("one to 256 nullifiers".into());
        }
        for (i, n) in req.nullifiers.iter().enumerate() {
            if req.nullifiers[..i].contains(n) {
                return Response::Refused("the same nullifier twice".into());
            }
        }
        let mut store = match self.store.lock() {
            Ok(s) => s,
            Err(_) => return Response::Refused("witness state unavailable".into()),
        };
        match store.record(req) {
            Ok(Ok(())) => {}
            Ok(Err(n)) => return Response::Conflict(n),
            Err(e) => return Response::Refused(e),
        }
        drop(store);
        Response::Signed(Cosig { index: self.index, signature: self.key.sign(&req.message()).to_bytes() })
    }

    /// Bytes in, bytes out: the transport-agnostic entry point.
    pub fn handle(&self, bytes: &[u8]) -> Vec<u8> {
        match Request::decode(bytes) {
            Some(req) => self.countersign(&req),
            None => Response::Refused("not a witness request".into()),
        }
        .encode()
    }

    pub fn info_json(&self) -> String {
        serde_json::json!({
            "chain": self.chain_id,
            "witness": hex(&self.id()),
            "index": self.index,
            "key": hex(&self.public()),
            "keys": self.set.keys.iter().map(|k| hex(k)).collect::<Vec<_>>(),
            "threshold": self.set.threshold,
            "signed": self.store.lock().map(|s| s.len()).unwrap_or(0),
        })
        .to_string()
    }
}

/// A quorum certificate from responses gathered from `k` of the set's keys.
/// Every signature is checked, so one bad peer cannot spoil a certificate.
pub fn assemble(set: &WitnessSet, req: &Request, responses: &[Response]) -> Result<Vec<Cosig>, String> {
    let msg = req.message();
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
pub fn collect(set: &WitnessSet, req: &Request, peers: &[String]) -> Result<Vec<Cosig>, String> {
    let body = hex(&req.encode());
    let mut responses = Vec::new();
    for p in peers {
        let url = format!("{}/cosign", p.trim_end_matches('/'));
        let got = ureq::post(&url).timeout(std::time::Duration::from_secs(5)).send_string(&body);
        let Ok(resp) = got else { continue };
        let Ok(text) = resp.into_string() else { continue };
        if let Some(r) = unhex(text.trim()).and_then(|b| Response::decode(&b)) {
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

/// Serve one witness over plain HTTP on `listener`, one request at a time.
///
/// `POST /cosign` takes a hex request and answers a hex response.
/// `GET /witness` describes the witness. Text bodies and an open CORS header,
/// so a wallet page on the same network can call it without a preflight.
pub fn serve(listener: std::net::TcpListener, w: &Witness) {
    for stream in listener.incoming() {
        let Ok(mut s) = stream else { continue };
        let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        let (status, body) = match read_request(&mut s) {
            Some((method, path, body)) => route(w, &method, &path, &body),
            None => ("400 Bad Request", "bad request".to_string()),
        };
        let _ = write!(
            s,
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}

pub fn route(w: &Witness, method: &str, path: &str, body: &[u8]) -> (&'static str, String) {
    match (method, path) {
        ("GET", "/witness") => ("200 OK", w.info_json()),
        ("POST", "/cosign") => match std::str::from_utf8(body).ok().and_then(|t| unhex(t.trim())) {
            Some(bytes) => ("200 OK", hex(&w.handle(&bytes))),
            None => ("400 Bad Request", hex(&Response::Refused("the body is a hex request".into()).encode())),
        },
        ("OPTIONS", _) => ("204 No Content", String::new()),
        _ => ("404 Not Found", "not found".to_string()),
    }
}

/// The most a request body may be: a request with 256 nullifiers, in hex.
const MAX_BODY: usize = 2 * (8 + 40 + 32 * MAX_NULLIFIERS + 32) + 64;

fn read_request(s: &mut std::net::TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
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
    let len = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if len > MAX_BODY {
        return None;
    }
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(len);
    Some((method, path, body))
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
