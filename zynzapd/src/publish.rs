//! Data availability that outlives the sequencer.
//!
//! For every anchor the chain has, one immutable bundle: the anchor, its
//! certificate, the published leaves, and the intents of the epochs it
//! covers. Written locally, then pushed to any number of mirrors. Nothing in a
//! bundle is trusted for being served — every file is checkable against the
//! anchor id read off Zcash — so a mirror can only fail, never lie, and the
//! cheapest hosting that answers `GET` will do.
//!
//! A mirror outage never holds an anchor back. Finality comes from Zcash; the
//! bundle is what lets others *verify* it, and the publisher retries until
//! every mirror has every file.
//!
//! ```text
//!   chain-<id>/<epoch>/anchor.bin
//!   chain-<id>/<epoch>/certificate.bin
//!   chain-<id>/<epoch>/published.bin
//!   chain-<id>/<epoch>/intents/epoch-<M>.intents
//!   chain-<id>/index            epoch root anchor_id txid height
//! ```

use zyn_vm::spec::MicrochainVm;
use std::fs;
use std::path::Path;

use zyn::anchor::{Anchor, Certificate};
use zyn::da::Published;

/// Everything a verifier needs for one anchored epoch.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Bundle {
    pub anchor: Anchor,
    pub certificate: Certificate,
    pub published: Published,
    /// `(epoch, raw journal file)` for every epoch the anchor covers.
    pub intents: Vec<(u64, Vec<u8>)>,
    pub txid: String,
    pub height: u64,
}

pub fn rel_dir(chain_id: u32, epoch: u64) -> String {
    format!("chain-{}/{}", chain_id, epoch)
}

pub fn index_rel(chain_id: u32) -> String {
    format!("chain-{}/index", chain_id)
}

/// The files of a bundle, as `(relative path, bytes)`.
pub fn files(chain_id: u32, b: &Bundle) -> Vec<(String, Vec<u8>)> {
    files_sealed(chain_id, b, None)
}

/// The same, with the ownership-bearing files encrypted under `key`.
///
/// The public commitments — anchor, certificate, published leaves, index —
/// stay in the clear, because they carry nothing about who holds what and a
/// stranger must still be able to check the root chain. The journal is sealed,
/// and so is anything added here later that is not on that short public list
/// (`dacrypt::is_confidential` is an inverted allowlist for exactly that
/// reason). With no key this is byte-for-byte what it always published.
pub fn files_sealed(
    chain_id: u32,
    b: &Bundle,
    key: Option<&[u8; 32]>,
) -> Vec<(String, Vec<u8>)> {
    let mut out = files_plain(chain_id, b);
    if let Some(k) = key {
        for (rel, bytes) in out.iter_mut() {
            if crate::dacrypt::is_confidential(rel) {
                // A file that cannot be sealed must not be published in the
                // clear instead: that is the one failure mode this whole change
                // exists to prevent. Sealing only fails on an absurd input, so
                // an empty body here is a loud, unusable artifact rather than a
                // quiet leak.
                *bytes = crate::dacrypt::seal(k, chain_id, &crate::dacrypt::label_for(rel), bytes)
                    .unwrap_or_default();
            }
        }
    }
    out
}

fn files_plain(chain_id: u32, b: &Bundle) -> Vec<(String, Vec<u8>)> {
    let d = rel_dir(chain_id, b.anchor.checkpoint.epoch);
    let mut out = vec![
        (format!("{}/anchor.bin", d), b.anchor.encode()),
        (format!("{}/certificate.bin", d), b.certificate.encode()),
        (format!("{}/published.bin", d), b.published.encode()),
    ];
    for (epoch, bytes) in &b.intents {
        out.push((
            format!("{}/intents/epoch-{}.intents", d, epoch),
            bytes.clone(),
        ));
    }
    out
}

pub fn index_line(b: &Bundle) -> String {
    format!(
        "{} {} {} {} {}\n",
        b.anchor.checkpoint.epoch,
        hex(&b.anchor.checkpoint.state_root),
        hex(&b.anchor.id()),
        b.txid,
        b.height
    )
}

/// One parsed index line.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IndexEntry {
    pub epoch: u64,
    pub root: [u8; 32],
    pub anchor_id: [u8; 32],
    pub txid: String,
    pub height: u64,
}

pub fn parse_index(s: &str) -> Vec<IndexEntry> {
    s.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some(IndexEntry {
                epoch: f.next()?.parse().ok()?,
                root: unhex(f.next()?)?.try_into().ok()?,
                anchor_id: unhex(f.next()?)?.try_into().ok()?,
                txid: f.next()?.to_string(),
                height: f.next()?.parse().ok()?,
            })
        })
        .collect()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("no parent directory")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp = parent.join(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Write the bundle under `root`, append its index line (once), and return
/// the files so a publisher can push them.
pub fn write_local(
    root: &Path,
    chain_id: u32,
    b: &Bundle,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    write_local_sealed(root, chain_id, b, None)
}

/// The same, sealing the ownership-bearing files under `key`.
pub fn write_local_sealed(
    root: &Path,
    chain_id: u32,
    b: &Bundle,
    key: Option<&[u8; 32]>,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let fs_ = files_sealed(chain_id, b, key);
    for (rel, bytes) in &fs_ {
        write_atomic(&root.join(rel), bytes)?;
    }
    let index = root.join(index_rel(chain_id));
    let existing = fs::read_to_string(&index).unwrap_or_default();
    let mut out = fs_;
    let updated = index_with(&existing, b);
    if updated != existing {
        write_atomic(&index, updated.as_bytes())?;
    }
    out.push((
        index_rel(chain_id),
        fs::read(&index).map_err(|e| e.to_string())?,
    ));
    Ok(out)
}

/// The index after this bundle is folded into it.
///
/// An anchor is written twice: once at broadcast, where its height is not yet
/// known and goes in as 0, and again on settle carrying the height it
/// confirmed at. The second write has to **replace** the first. Appending only
/// when the epoch is absent — which is what this did — leaves every confirmed
/// anchor published as height 0 forever, so a reader checking the chain sees
/// settlement that looks never to have landed.
///
/// A height already recorded is never overwritten, and a settled entry is
/// never walked back to 0 by a late re-broadcast.
fn index_with(existing: &str, b: &Bundle) -> String {
    let epoch = b.anchor.checkpoint.epoch;
    let fresh = index_line(b);
    let fresh = fresh.trim_end();
    let mut lines: Vec<&str> = Vec::new();
    let mut seen = false;
    for l in existing.lines() {
        if l.split_whitespace()
            .next()
            .and_then(|f| f.parse::<u64>().ok())
            != Some(epoch)
        {
            lines.push(l);
            continue;
        }
        seen = true;
        let mut f = l.split_whitespace().skip(3);
        let known_txid = f.next().unwrap_or("");
        let known_height: u64 = f.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        // Replace when the new entry knows something the old one does not: a
        // height where it had none, or a *different transaction*. The second
        // case is the one that bit us — an anchor whose first transaction
        // expired keeps the dead txid here forever, and the index stops being
        // evidence that the transaction it names ever settled (§50.3).
        let learns_height = known_height == 0 && b.height > 0;
        let new_transaction = !b.txid.is_empty() && known_txid != b.txid;
        lines.push(if learns_height || new_transaction {
            fresh
        } else {
            l
        });
    }
    if !seen {
        lines.push(fresh);
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

/// Read a bundle back from disk, as a replica does from its own copy.
pub fn read_local(root: &Path, chain_id: u32, epoch: u64) -> Result<Bundle, String> {
    let d = root.join(rel_dir(chain_id, epoch));
    let rd = |name: &str| fs::read(d.join(name)).map_err(|e| format!("{}: {}", name, e));
    let anchor = Anchor::decode(&rd("anchor.bin")?).ok_or("anchor.bin does not decode")?;
    let certificate =
        Certificate::decode(&rd("certificate.bin")?).ok_or("certificate.bin does not decode")?;
    let published =
        Published::decode(&rd("published.bin")?).ok_or("published.bin does not decode")?;
    let mut intents = Vec::new();
    if let Ok(entries) = fs::read_dir(d.join("intents")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(num) = name
                .strip_prefix("epoch-")
                .and_then(|n| n.strip_suffix(".intents"))
            {
                if let Ok(m) = num.parse::<u64>() {
                    intents.push((m, fs::read(e.path()).map_err(|e| e.to_string())?));
                }
            }
        }
    }
    intents.sort_by_key(|(m, _)| *m);
    let index = fs::read_to_string(root.join(index_rel(chain_id))).unwrap_or_default();
    let entry = parse_index(&index)
        .into_iter()
        .find(|e| e.epoch == epoch)
        .ok_or("no index line for the epoch")?;
    Ok(Bundle {
        anchor,
        certificate,
        published,
        intents,
        txid: entry.txid,
        height: entry.height,
    })
}

/// The first epoch a bundle must carry: the one after the anchor this one
/// continues from. Not `anchor.epochs`: that counts the epochs the node still
/// held pending, and a restart between a seal and its anchor drops them from
/// memory — the journal on disk is what still has them, and a replica cannot
/// reach the root without every one. For a chain's first anchor it is the
/// earliest epoch the journal holds, which is genesis unless the chain began
/// from an attested base.
pub fn first_covered(
    ledger: &zyn::anchor::Ledger,
    anchor: &Anchor,
    journal_root: &Path,
    chain_id: u32,
) -> u64 {
    let last = anchor.checkpoint.epoch;
    let counted = last.saturating_add(1).saturating_sub(anchor.epochs);
    if anchor.previous_root != [0u8; 32] {
        return ledger
            .anchors()
            .iter()
            .rev()
            .find(|a| a.checkpoint.state_root == anchor.previous_root && a.checkpoint.epoch < last)
            .map(|a| a.checkpoint.epoch + 1)
            .unwrap_or(counted);
    }
    (0..counted)
        .find(|&e| zyn::journal::epoch_path(journal_root, chain_id, e).exists())
        .unwrap_or(counted)
}

/// Assemble the bundle for an anchor the chain just confirmed, from what the
/// node holds and the journal on disk.
pub fn bundle_for<V: MicrochainVm>(
    node: &zyn::node::Node<V>,
    journal_root: &Path,
    chain_id: u32,
    anchor: &Anchor,
    txid: &str,
    height: u64,
) -> Result<Bundle, String> {
    let published = node
        .publishable()
        .ok_or("the node has no published snapshot for the anchor it just confirmed")?
        .published()
        .map_err(|e| format!("snapshot is malformed: {:?}", e))?;
    if published.root != anchor.checkpoint.state_root {
        return Err("the published snapshot does not open the confirmed anchor's root".into());
    }
    let certificate = node
        .ledger()
        .certificates()
        .iter()
        .find(|c| c.anchor == anchor.id())
        .cloned()
        .unwrap_or_else(|| Certificate::new(anchor.id()));
    let first = first_covered(node.ledger(), anchor, journal_root, chain_id);
    let intents = zyn::journal::files_for(journal_root, chain_id, first..=anchor.checkpoint.epoch)
        .map_err(|e| format!("journal: {}", e))?;
    all_sealed::<V>(&intents)?;
    Ok(Bundle {
        anchor: *anchor,
        certificate,
        published,
        intents,
        txid: txid.to_string(),
        height,
    })
}

/// The bundle for an anchor the sequencer just broadcast, before it settles:
/// the anchor, the intents, and the leaves, so signers can verify and endorse
/// while the transaction confirms. Its certificate is whatever has been
/// gathered so far — empty at broadcast, filled by [`bundle_for`] on settle.
pub fn proposed_bundle<V: MicrochainVm>(
    node: &zyn::node::Node<V>,
    journal_root: &Path,
    chain_id: u32,
    anchor: &Anchor,
    snapshot: &zyn::da::Snapshot<V>,
    txid: &str,
) -> Result<Bundle, String> {
    let published = snapshot
        .published()
        .map_err(|e| format!("snapshot is malformed: {:?}", e))?;
    if published.root != anchor.checkpoint.state_root {
        return Err("the proposed snapshot does not open the anchor's root".into());
    }
    let certificate = node
        .certificate_for(anchor.id())
        .cloned()
        .unwrap_or_else(|| Certificate::new(anchor.id()));
    let first = first_covered(node.ledger(), anchor, journal_root, chain_id);
    let intents = zyn::journal::files_for(journal_root, chain_id, first..=anchor.checkpoint.epoch)
        .map_err(|e| format!("journal: {}", e))?;
    all_sealed::<V>(&intents)?;
    Ok(Bundle {
        anchor: *anchor,
        certificate,
        published,
        intents,
        txid: txid.to_string(),
        height: 0,
    })
}

/// Every epoch an anchor covers must end with its seal.
///
/// The journal is appended to as intents are applied and flushed separately,
/// so reading it can catch an epoch mid-write: the records are there but the
/// `Checkpoint` that closes them is not yet on disk. A bundle published in
/// that state is poison — a verifier replays it, cannot reach the anchored
/// root, and halts; the anchor then never gathers signatures, so the corrected
/// bundle is never written either. That deadlock cost the live chain twenty
/// minutes on 8 Sep 2026 (epoch 2215: 62 bytes published, 96 on disk).
///
/// Refusing here costs one pass, and the next one publishes a whole bundle.
/// Whether these journal files are each closed by a seal.
///
/// Public so a publisher can ask the question without building a bundle —
/// checking on disk, before anything is served, is the cheap place to find an
/// epoch that was never closed.
pub fn all_sealed_public<V: MicrochainVm>(files: &[(u64, Vec<u8>)]) -> Result<(), String> {
    all_sealed::<V>(files)
}

fn all_sealed<V: MicrochainVm>(files: &[(u64, Vec<u8>)]) -> Result<(), String> {
    use zyn_vm::spec::MicrochainVm;
    for (epoch, raw) in files {
        let f = zyn::journal::read_epoch(raw)
            .map_err(|e| format!("epoch {} is unreadable: {:?}", epoch, e))?;
        let sealed = f
            .records
            .last()
            .and_then(|(_, bytes)| {
                if f.version == 1 {
                    let mut d = zyn_vm::read::Decoder::new(bytes);
                    <V as MicrochainVm>::decode_intent(&mut d)
                } else {
                    zyn::verify::decode_committed_intent::<V>(bytes).ok()
                }
            })
            .map(|i| <V as MicrochainVm>::is_seal(&i))
            .unwrap_or(false);
        if !sealed {
            return Err(format!(
                "epoch {} is not sealed on disk yet ({} record(s)); publishing it would be a bundle no verifier can reproduce",
                f.epoch,
                f.records.len()
            ));
        }
    }
    Ok(())
}

/// Where bundles go. `url` is a base; files are `PUT` at `url/<rel>`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Mirror {
    pub url: String,
    pub token: Option<String>,
}

/// `url[|token],url[|token],…`
pub fn parse_mirrors(spec: &str) -> Vec<Mirror> {
    spec.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| match s.split_once('|') {
            Some((u, t)) => Mirror {
                url: u.trim_end_matches('/').to_string(),
                token: Some(t.to_string()),
            },
            None => Mirror {
                url: s.trim_end_matches('/').to_string(),
                token: None,
            },
        })
        .collect()
}

/// Pushes queued files until every mirror has them.
pub struct Publisher {
    mirrors: Vec<Mirror>,
    queue: Vec<(String, Vec<u8>)>,
    agent: ureq::Agent,
    pub pushed: u64,
    pub failures: u32,
}

impl Publisher {
    pub fn new(mirrors: Vec<Mirror>) -> Publisher {
        Publisher {
            mirrors,
            queue: Vec::new(),
            agent: ureq::AgentBuilder::new()
                .timeout(std::time::Duration::from_secs(20))
                .build(),
            pushed: 0,
            failures: 0,
        }
    }

    pub fn mirrors(&self) -> &[Mirror] {
        &self.mirrors
    }

    pub fn queue(&mut self, files: Vec<(String, Vec<u8>)>) {
        for f in files {
            self.queue.retain(|(rel, _)| *rel != f.0);
            self.queue.push(f);
        }
    }

    pub fn pending_len(&self) -> usize {
        self.queue.len()
    }

    fn put(&self, m: &Mirror, rel: &str, bytes: &[u8]) -> Result<(), String> {
        let mut req = self
            .agent
            .put(&format!("{}/{}", m.url, rel))
            .set("Content-Type", "application/octet-stream");
        if let Some(t) = &m.token {
            req = req.set("Authorization", &format!("Bearer {}", t));
        }
        match req.send_bytes(bytes) {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, _)) => {
                Err(format!("{} refused {}: HTTP {}", m.url, rel, code))
            }
            Err(e) => Err(format!("{} unreachable: {}", m.url, e)),
        }
    }

    /// Push everything queued. A file leaves the queue only when **every**
    /// mirror has accepted it. Returns how many files were fully pushed.
    pub fn poll_once(&mut self) -> Result<usize, String> {
        if self.mirrors.is_empty() {
            let n = self.queue.len();
            self.queue.clear();
            return Ok(n);
        }
        let mut done = 0;
        let mut first_err = None;
        let mut remaining = Vec::new();
        for (rel, bytes) in std::mem::take(&mut self.queue) {
            let mut all = true;
            for m in &self.mirrors {
                if let Err(e) = self.put(m, &rel, &bytes) {
                    all = false;
                    first_err.get_or_insert(e);
                }
            }
            if all {
                done += 1;
                self.pushed += 1;
            } else {
                remaining.push((rel, bytes));
            }
        }
        self.queue = remaining;
        match first_err {
            Some(e) if !self.queue.is_empty() => {
                self.failures += 1;
                Err(format!("{} file(s) still queued: {}", self.queue.len(), e))
            }
            _ => {
                self.failures = 0;
                Ok(done)
            }
        }
    }
}

/// A static file server small enough to read in one sitting: `GET` any file
/// under the root, `PUT` any file with the token. What a mirror is.
///
/// Two things it will not do, whoever asks. It will not serve or accept a
/// file that carries ownership (`dacrypt::is_confidential`) unless that file
/// is sealed: the mirror is the last place a plaintext journal can be stopped
/// before it is public, and on 31 Oct one host still held 2,469 of them from
/// before sealing began (audit AUX-2). And it will not let strangers hold it
/// open: at most `MAX_IN_FLIGHT` requests at once, every read and write timed
/// out, files streamed rather than read whole (AUX-6). Every request runs
/// against a deadline from its accept, not a per-read timeout a trickle can
/// beat, and one peer takes at most `MAX_PER_PEER` places (`crate::conn`).
pub mod http {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use crate::conn::{Deadline, Gate, Progress};

    const MAX_BODY: usize = 64 << 20;
    /// Requests answered at once; the next one is told to come back.
    pub const MAX_IN_FLIGHT: usize = 64;
    /// Of those, the most one peer may hold (loopback is not counted: the
    /// sequencer and replicas arrive through tunnels).
    pub const MAX_PER_PEER: usize = 8;

    /// How a mirror runs.
    #[derive(Clone, Debug)]
    pub struct Options {
        /// Bearer token for `PUT`; `None` is a read-only mirror.
        pub put_token: Option<String>,
        /// Serve and accept confidential files that are not sealed. Only for a
        /// devnet that publishes without a `ZYN_DA_KEY`; never for a chain
        /// with holders.
        pub allow_plaintext: bool,
        /// From accept to the end of the request head. A body or a file then
        /// gets this again plus its size at `conn::MIN_BYTES_PER_SEC`.
        pub head_deadline: Duration,
        /// The fence keys a handoff must be signed by to be written
        /// (`ZYN_FENCE_KEYS`). Empty: `terms/` is not written at all, so no
        /// token can squat the next term's write-once name (review S-4).
        pub fence_keys: Vec<[u8; 32]>,
        /// A second bearer token that may write only replica attestations
        /// (`chain-<id>/attest/<key>.bin|.leaves`), so a custodian host's
        /// replica never holds the sequencer's write token.
        pub attest_token: Option<String>,
    }

    impl Default for Options {
        fn default() -> Options {
            Options { put_token: None, allow_plaintext: false, head_deadline: Duration::from_secs(30), fence_keys: Vec::new(), attest_token: None }
        }
    }

    /// `chain-<id>/terms/term-<n>.bin`, as `(chain, term)`.
    fn term_path(rel: &str) -> Option<(u32, u64)> {
        let mut p = rel.split('/');
        let chain = p.next()?.strip_prefix("chain-")?.parse().ok()?;
        if p.next()? != "terms" {
            return None;
        }
        let term = p.next()?.strip_prefix("term-")?.strip_suffix(".bin")?.parse().ok()?;
        p.next().is_none().then_some((chain, term))
    }

    /// `chain-<id>/attest/<64 hex>.bin` or `.leaves`: whether it is one, and
    /// whether it is the leaves.
    fn attest_path(rel: &str) -> Option<bool> {
        let mut p = rel.split('/');
        p.next()?.strip_prefix("chain-")?.parse::<u32>().ok()?;
        if p.next()? != "attest" {
            return None;
        }
        let f = p.next()?;
        if p.next().is_some() {
            return None;
        }
        let (k, leaves) = match (f.strip_suffix(".bin"), f.strip_suffix(".leaves")) {
            (Some(k), _) => (k, false),
            (_, Some(k)) => (k, true),
            _ => return None,
        };
        (k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit())).then_some(leaves)
    }

    /// A strict mirror: confidential files only when sealed.
    pub fn serve(root: PathBuf, listener: TcpListener, put_token: Option<String>) {
        serve_with(root, listener, Options { put_token, ..Options::default() })
    }

    pub fn serve_with(root: PathBuf, listener: TcpListener, opts: Options) {
        let cfg = Arc::new((root, opts));
        let gate = Gate::new(MAX_IN_FLIGHT, MAX_PER_PEER);
        for stream in listener.incoming() {
            let mut stream = match stream {
                Ok(s) => s,
                // Out of file descriptors (or any accept failure) leaves the
                // connection in the queue, so retrying at once spins a core.
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            let Ok(peer) = stream.peer_addr() else { continue };
            let ticket = match gate.admit(peer.ip()) {
                Ok(t) => t,
                Err(_) => {
                    let _ = respond(&mut stream, Deadline::after(Duration::from_secs(2)), 503, "Service Unavailable", b"busy");
                    continue;
                }
            };
            let cfg = Arc::clone(&cfg);
            std::thread::spawn(move || {
                let _ticket = ticket;
                let _ = handle(&cfg.0, &cfg.1, stream);
            });
        }
    }

    fn head(s: &mut TcpStream, by: Deadline, code: u16, reason: &str, len: u64) -> std::io::Result<()> {
        let text = format!("HTTP/1.1 {} {}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", code, reason, len);
        by.write_all(s, text.as_bytes())
    }

    fn respond(s: &mut TcpStream, by: Deadline, code: u16, reason: &str, body: &[u8]) -> std::io::Result<()> {
        head(s, by, code, reason, body.len() as u64)?;
        by.write_all(s, body)
    }

    /// A relative path that stays under the root: no absolute, no `..`, no empty.
    fn safe(rel: &str) -> Option<PathBuf> {
        let rel = rel.trim_start_matches('/');
        if rel.is_empty()
            || rel
                .split('/')
                .any(|c| c.is_empty() || c == "." || c == ".." || c.starts_with('.'))
        {
            return None;
        }
        Some(PathBuf::from(rel))
    }

    /// Whether a file at `rel` beginning with `prefix` may leave or enter.
    fn allowed(rel: &str, prefix: &[u8], opts: &Options) -> bool {
        opts.allow_plaintext
            || !crate::dacrypt::is_confidential(rel)
            || crate::dacrypt::is_sealed(prefix)
    }

    /// Files a mirror keeps exactly as first written: the sequencer handoffs
    /// (`chain-<id>/terms/…`). Every other file is a cache of something
    /// verifiable elsewhere; these are what fence a retired sequencer, and a
    /// mirror that let one be replaced or emptied would let anyone holding
    /// a PUT token roll followers back to an earlier term.
    pub fn is_append_only(rel: &str) -> bool {
        let mut parts = rel.trim_start_matches('/').split('/');
        matches!((parts.next(), parts.next(), parts.next(), parts.next()),
            (Some(c), Some("terms"), Some(f), None) if c.starts_with("chain-") && !f.is_empty())
    }

    enum WriteOnce {
        Differs,
        Io,
    }

    /// Write `bytes` at `path` unless a file is there. `Ok(true)` written,
    /// `Ok(false)` already there with the same bytes. Atomic against a
    /// concurrent writer: the final name is claimed with a hard link, which
    /// never replaces.
    fn write_once(path: &Path, bytes: &[u8]) -> Result<bool, WriteOnce> {
        let same = |p: &Path| match std::fs::read(p) {
            Ok(b) if b == bytes => Ok(false),
            Ok(_) => Err(WriteOnce::Differs),
            Err(_) => Err(WriteOnce::Io),
        };
        if path.exists() {
            return same(path);
        }
        let parent = path.parent().ok_or(WriteOnce::Io)?;
        std::fs::create_dir_all(parent).map_err(|_| WriteOnce::Io)?;
        let tmp = parent.join(format!(".{}.{}.once", path.file_name().and_then(|n| n.to_str()).unwrap_or("file"), std::process::id()));
        std::fs::write(&tmp, bytes).map_err(|_| WriteOnce::Io)?;
        let linked = std::fs::hard_link(&tmp, path);
        let _ = std::fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => same(path),
            Err(_) => Err(WriteOnce::Io),
        }
    }

    /// Token comparison that takes the same time wherever the two differ:
    /// both sides are hashed first, so length leaks nothing either.
    fn token_ok(given: Option<&str>, token: &str) -> bool {
        use sha2::{Digest, Sha256};
        let want = Sha256::digest(format!("Bearer {}", token).as_bytes());
        let got = Sha256::digest(given.unwrap_or("").as_bytes());
        want.iter().zip(got.iter()).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
    }

    fn handle(root: &Path, opts: &Options, mut s: TcpStream) -> std::io::Result<()> {
        let by = Deadline::after(opts.head_deadline);
        // Read the head up to the blank line.
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            let n = by.read(&mut s, &mut chunk)?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            if buf.len() > 16 << 10 {
                return respond(&mut s, by, 431, "Header Too Large", b"");
            }
        };
        let text = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let mut lines = text.lines();
        let request = lines.next().unwrap_or("");
        let mut parts = request.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("");
        let mut content_length = 0usize;
        let mut auth = None;
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "content-length" => content_length = v.trim().parse().unwrap_or(0),
                    "authorization" => auth = Some(v.trim().to_string()),
                    _ => {}
                }
            }
        }
        let Some(rel) = safe(target.split('?').next().unwrap_or("")) else {
            return respond(&mut s, by, 400, "Bad Request", b"path");
        };
        let rel_text = rel.to_string_lossy().to_string();
        match method {
            "GET" | "HEAD" => {
                let Ok(mut f) = std::fs::File::open(root.join(&rel)) else {
                    return respond(&mut s, by, 404, "Not Found", b"");
                };
                let len = match f.metadata() {
                    Ok(m) if m.is_file() => m.len(),
                    _ => return respond(&mut s, by, 404, "Not Found", b""),
                };
                let mut prefix = vec![0u8; crate::dacrypt::SEALED_MAGIC.len().min(len as usize)];
                f.read_exact(&mut prefix)?;
                if !allowed(&rel_text, &prefix, opts) {
                    // Not 403: a plaintext journal is, as far as anyone
                    // outside is concerned, not here.
                    return respond(&mut s, by, 404, "Not Found", b"");
                }
                // The file gets the head's allowance again plus its size at
                // the slowest rate a reader may take it.
                let by = Deadline::for_bytes(opts.head_deadline, len);
                head(&mut s, by, 200, "OK", len)?;
                if method == "GET" {
                    by.write_all(&mut s, &prefix)?;
                    by.copy(&mut f, &mut s)?;
                }
                Ok(())
            }
            "PUT" => {
                if opts.put_token.is_none() && opts.attest_token.is_none() {
                    return respond(&mut s, by, 405, "Method Not Allowed", b"read-only mirror");
                }
                let full = opts.put_token.as_deref().is_some_and(|t| token_ok(auth.as_deref(), t));
                let attest_only = !full && opts.attest_token.as_deref().is_some_and(|t| token_ok(auth.as_deref(), t));
                if !full && !attest_only {
                    return respond(&mut s, by, 401, "Unauthorized", b"");
                }
                if attest_only && attest_path(&rel_text).is_none() {
                    return respond(&mut s, by, 403, "Forbidden", b"the attestation token writes attestations only");
                }
                if content_length > MAX_BODY {
                    return respond(&mut s, by, 413, "Payload Too Large", b"");
                }
                // The body's time grows with what arrives, not with what its
                // Content-Length promised; so does its buffer.
                let mut body = buf[head_end..].to_vec();
                body.truncate(content_length);
                let left = content_length - body.len();
                if Progress::new(opts.head_deadline).read_into(&mut s, &mut body, left).is_err() {
                    return respond(&mut s, Deadline::after(Duration::from_secs(2)), 400, "Bad Request", b"short body");
                }
                let by = Deadline::after(opts.head_deadline);
                if !allowed(&rel_text, &body, opts) {
                    return respond(&mut s, by, 422, "Unprocessable Entity", b"this file carries ownership and is not sealed");
                }
                if let Some(leaves) = attest_path(&rel_text) {
                    let ok = if leaves {
                        zyn_custody::exit_evidence::Leaves::decode(&body).is_ok()
                    } else {
                        zyn_custody::exit_evidence::Attestation::decode(&body).is_ok_and(|a| a.verify_signature())
                    };
                    if !ok {
                        return respond(&mut s, by, 422, "Unprocessable Entity", b"not a signed attestation or its leaves");
                    }
                }
                if is_append_only(&rel_text) {
                    // Only a handoff for exactly this chain and term, signed
                    // by a fence key this mirror holds: junk cannot squat
                    // the write-once name (review S-4).
                    if opts.fence_keys.is_empty() {
                        return respond(&mut s, by, 403, "Forbidden", b"this mirror holds no fence keys, so it writes no handoffs");
                    }
                    let valid = term_path(&rel_text).is_some_and(|(chain, term)| {
                        crate::standby::Handoff::decode(&body)
                            .is_some_and(|h| h.chain == chain && h.term == term && h.check_signature(&opts.fence_keys).is_ok())
                    });
                    if !valid {
                        return respond(&mut s, by, 422, "Unprocessable Entity", b"not this term's handoff signed by a fence key");
                    }
                    // A handoff, once here, stays as it is: the same bytes
                    // again are a retry; anything else is someone rolling
                    // the fence back with a token the old sequencer held.
                    return match write_once(&root.join(&rel), &body) {
                        Ok(true) | Ok(false) => respond(&mut s, by, 201, "Created", b""),
                        Err(WriteOnce::Differs) => respond(&mut s, by, 409, "Conflict", b"handoffs are written once"),
                        Err(WriteOnce::Io) => respond(&mut s, by, 500, "Internal Server Error", b""),
                    };
                }
                match super::write_atomic(&root.join(&rel), &body) {
                    Ok(()) => respond(&mut s, by, 201, "Created", b""),
                    Err(_) => respond(&mut s, by, 500, "Internal Server Error", b""),
                }
            }
            _ => respond(&mut s, by, 405, "Method Not Allowed", b""),
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use swapvm::state::SwapState;
    use swapvm::tx::Intent;
    use swapvm::types::XZEC;
    use swapvm::{Fixed, Params};
    use zyn::da::Snapshot;
    use zyn_vm::spec::MicrochainVm;

    fn anchor_at(epoch: u64, seq: u64, previous: [u8; 32], state: u8, epochs: u64) -> Anchor {
        Anchor {
            checkpoint: zyn_vm::Checkpoint {
                chain_id: 4,
                epoch,
                parent_root: [0; 32],
                state_root: [state; 32],
                intent_root: [0; 32],
                seq,
                intents: 1,
                gross_volume: Fixed::ZERO,
            },
            previous_root: previous,
            epochs,
            actions: 1,
        }
    }

    /// The node counted one epoch because a restart had emptied its pending
    /// list; the bundle still carries every epoch since the last anchor.
    #[test]
    fn a_bundle_covers_every_epoch_since_the_last_anchor_whatever_the_count() {
        let root = tmp("covered");
        let j = zyn::journal::dir_for(&root, 4);
        fs::create_dir_all(&j).unwrap();
        for e in 0..=1 {
            fs::write(zyn::journal::epoch_path(&root, 4, e), b"x").unwrap();
        }
        let mut ledger = zyn::anchor::Ledger::new(4);
        let first = anchor_at(1, 10, [0; 32], 1, 1);
        assert_eq!(first_covered(&ledger, &first, &root, 4), 0, "the first anchor starts at genesis");
        ledger.accept_trusted_operator(first).unwrap();

        let second = anchor_at(5, 20, [1; 32], 2, 1);
        assert_eq!(first_covered(&ledger, &second, &root, 4), 2, "epochs 2..=5, not just 5");
        // After it settles it is in the ledger too; the answer must not move.
        ledger.accept_trusted_operator(second).unwrap();
        assert_eq!(first_covered(&ledger, &second, &root, 4), 2);
    }

    /// A chain whose journal starts after genesis (it began from an attested
    /// base) starts its first bundle where the journal does.
    #[test]
    fn a_first_anchor_starts_where_the_journal_does() {
        let root = tmp("younger");
        fs::create_dir_all(zyn::journal::dir_for(&root, 4)).unwrap();
        for e in 3..=4 {
            fs::write(zyn::journal::epoch_path(&root, 4, e), b"x").unwrap();
        }
        let ledger = zyn::anchor::Ledger::new(4);
        assert_eq!(first_covered(&ledger, &anchor_at(4, 10, [0; 32], 1, 1), &root, 4), 3);
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("zyn-publish-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn bundle() -> Bundle {
        let mut s = SwapState::new(4, Params::v1());
        let observed = s.backing_of(XZEC).add(Fixed::whole(10)).unwrap();
        s.apply(
            1,
            &Intent::AttestVaultBalance {
                asset: XZEC,
                observed,
            },
        );
        let d = Intent::next_deposit(&s, [1u8; 32], XZEC, Fixed::whole(1), [0u8; 32]);
        s.apply(2, &d);
        let r = s.apply(3, &Intent::Checkpoint);
        let cp = SwapState::sealed(&r).unwrap();
        let snap = Snapshot::at_checkpoint(&s, &cp).unwrap();
        let anchor = Anchor {
            checkpoint: cp,
            previous_root: [0u8; 32],
            epochs: 1,
            actions: 3,
        };
        Bundle {
            certificate: Certificate::new(anchor.id()),
            anchor,
            published: snap.published().unwrap(),
            intents: vec![(0, b"ZYNJRNL1-fake".to_vec())],
            txid: "ab".repeat(32),
            height: 4_400_000,
        }
    }

    /// An anchor is published twice: at broadcast with no height yet, and on
    /// settle with the height it confirmed at. The second write has to reach
    /// the index, or every settled anchor stays published as height 0 and the
    /// chain looks like nothing ever landed on Zcash.
    #[test]
    fn settling_backfills_the_height_a_broadcast_left_at_zero() {
        let d = tmp("backfill");
        let mut b = bundle();
        let epoch = b.anchor.checkpoint.epoch;

        b.height = 0;
        write_local(&d, 7, &b).unwrap();
        let at_broadcast = parse_index(&fs::read_to_string(d.join(index_rel(7))).unwrap());
        assert_eq!(at_broadcast.len(), 1);
        assert_eq!(at_broadcast[0].height, 0, "a broadcast has no height yet");

        b.height = 4_400_123;
        write_local(&d, 7, &b).unwrap();
        let after = parse_index(&fs::read_to_string(d.join(index_rel(7))).unwrap());
        assert_eq!(
            after.len(),
            1,
            "settling replaces the entry, it does not add one"
        );
        assert_eq!(after[0].epoch, epoch);
        assert_eq!(
            after[0].height, 4_400_123,
            "the confirmed height must reach the index"
        );

        // A late re-broadcast must not walk a settled anchor back to 0.
        b.height = 0;
        b.txid = "ab".repeat(32);
        write_local(&d, 7, &b).unwrap();
        let last = parse_index(&fs::read_to_string(d.join(index_rel(7))).unwrap());
        assert_eq!(last.len(), 1);
        assert_eq!(
            last[0].height, 4_400_123,
            "a settled height is never unlearned"
        );
    }

    /// An anchor whose transaction expires is rebuilt under a new txid. The
    /// index has to follow it: left naming the abandoned transaction, it says
    /// an anchor never settled when it did — which is how epoch 4336 looked
    /// like a hole in the chain for days (§50.3).
    #[test]
    fn a_rebuilt_transaction_replaces_the_abandoned_one_in_the_index() {
        let d = tmp("rebuilt");
        let mut b = bundle();

        b.txid = "11".repeat(32);
        b.height = 0;
        write_local(&d, 9, &b).unwrap();
        let first = parse_index(&fs::read_to_string(d.join(index_rel(9))).unwrap());
        assert_eq!(first[0].txid, "11".repeat(32));

        // Expired, rebuilt, and this one confirmed.
        b.txid = "22".repeat(32);
        b.height = 4_400_500;
        write_local(&d, 9, &b).unwrap();
        let after = parse_index(&fs::read_to_string(d.join(index_rel(9))).unwrap());
        assert_eq!(after.len(), 1, "still one row for the epoch");
        assert_eq!(
            after[0].txid,
            "22".repeat(32),
            "the index names the transaction that settled"
        );
        assert_eq!(after[0].height, 4_400_500);
    }

    #[test]
    fn a_bundle_writes_reads_back_and_indexes_once() {
        let root = tmp("local");
        let b = bundle();
        let files = write_local(&root, 4, &b).unwrap();
        assert_eq!(
            files.len(),
            5,
            "anchor, certificate, published, one intents file, the index"
        );
        assert!(root.join("chain-4/0/anchor.bin").exists());
        assert!(root.join("chain-4/0/intents/epoch-0.intents").exists());
        let back = read_local(&root, 4, 0).unwrap();
        assert_eq!(back, b);
        write_local(&root, 4, &b).unwrap();
        let index = fs::read_to_string(root.join("chain-4/index")).unwrap();
        assert_eq!(parse_index(&index).len(), 1, "writing twice indexes once");
        assert_eq!(parse_index(&index)[0].anchor_id, b.anchor.id());
    }

    #[test]
    fn mirrors_parse_with_and_without_tokens() {
        let m = parse_mirrors("https://a.example/da/|s3cret, http://b:8181 ,,");
        assert_eq!(
            m,
            vec![
                Mirror {
                    url: "https://a.example/da".into(),
                    token: Some("s3cret".into())
                },
                Mirror {
                    url: "http://b:8181".into(),
                    token: None
                },
            ]
        );
    }

    #[test]
    fn a_publisher_pushes_to_a_mirror_the_mirror_serves_it_back_and_refuses_the_rest() {
        let mirror_dir = tmp("mirror");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let md = mirror_dir.clone();
        // This bundle is published without a key, as a devnet does, so its
        // mirror has to be told plaintext is fine; the strict default is
        // pinned in `mirror_never_serves_or_accepts_a_plaintext_confidential_file`.
        let opts = http::Options { put_token: Some("tok".into()), allow_plaintext: true, ..http::Options::default() };
        std::thread::spawn(move || http::serve_with(md, listener, opts));

        let root = tmp("seq");
        let b = bundle();
        let files = write_local(&root, 4, &b).unwrap();
        let mut p = Publisher::new(parse_mirrors(&format!("http://127.0.0.1:{}|tok", port)));
        p.queue(files.clone());
        assert_eq!(p.poll_once().unwrap(), 5);
        assert_eq!(p.pending_len(), 0);
        for (rel, bytes) in &files {
            let got = ureq::get(&format!("http://127.0.0.1:{}/{}", port, rel))
                .call()
                .unwrap();
            let mut body = Vec::new();
            got.into_reader().read_to_end(&mut body).unwrap();
            assert_eq!(&body, bytes, "{}", rel);
        }
        assert_eq!(
            read_local(&mirror_dir, 4, 0).unwrap(),
            b,
            "the mirror holds a complete bundle"
        );

        // Wrong token, no token, traversal, missing file. Under a loaded test
        // run a connection can be refused before the server answers; one
        // retry separates that from a wrong status.
        let put = |auth: Option<&str>| {
            for _ in 0..2 {
                let mut req = ureq::put(&format!("http://127.0.0.1:{}/chain-4/x", port));
                if let Some(a) = auth {
                    req = req.set("Authorization", a);
                }
                match req.send_bytes(b"x") {
                    Err(ureq::Error::Transport(_)) => {
                        std::thread::sleep(std::time::Duration::from_millis(50))
                    }
                    other => return other,
                }
            }
            ureq::put(&format!("http://127.0.0.1:{}/chain-4/x", port)).send_bytes(b"x")
        };
        assert!(matches!(
            put(Some("Bearer nope")),
            Err(ureq::Error::Status(401, _))
        ));
        assert!(matches!(put(None), Err(ureq::Error::Status(401, _))));
        // A client normalises `..` away, so send the raw request to be sure the
        // server itself refuses to leave its root.
        {
            use std::io::Write;
            let mut raw = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            raw.write_all(b"PUT /../escape HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer tok\r\nContent-Length: 1\r\n\r\nx").unwrap();
            let mut reply = String::new();
            raw.read_to_string(&mut reply).unwrap();
            assert!(reply.starts_with("HTTP/1.1 400"), "{}", reply);
            assert!(!mirror_dir.parent().unwrap().join("escape").exists());
        }
        let r = ureq::get(&format!("http://127.0.0.1:{}/chain-4/9/anchor.bin", port)).call();
        assert!(matches!(r, Err(ureq::Error::Status(404, _))));

        // A mirror that is down keeps the files queued and reports it.
        let mut down = Publisher::new(parse_mirrors("http://127.0.0.1:1|tok"));
        down.queue(files);
        assert!(down.poll_once().is_err());
        assert_eq!(down.pending_len(), 5);
        assert_eq!(down.failures, 1);
    }

    /// A raw request, so status lines come back exactly as the server wrote them.
    fn raw(port: u16, request: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        s.write_all(request).unwrap();
        let mut reply = Vec::new();
        let _ = s.read_to_end(&mut reply);
        reply
    }

    fn put_raw(port: u16, rel: &str, body: &[u8]) -> Vec<u8> {
        let mut req = format!("PUT /{rel} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer tok\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        req.extend_from_slice(body);
        raw(port, &req)
    }

    /// The mirror is the last place a plaintext journal can be stopped before
    /// it is public: Hetzner's held 2,469 from before sealing began (AUX-2).
    /// A file that carries ownership goes out, and comes in, only sealed;
    /// the public commitments go either way as they are.
    #[test]
    fn mirror_never_serves_or_accepts_a_plaintext_confidential_file() {
        let dir = tmp("strict");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let d = dir.clone();
        std::thread::spawn(move || http::serve(d, listener, Some("tok".into())));

        // Already on disk, from before: not served.
        let journal = "chain-26460-amm-retired-20260922/9/intents/epoch-9.intents";
        fs::create_dir_all(dir.join(journal).parent().unwrap()).unwrap();
        fs::write(dir.join(journal), b"ZYNJRNL1 alice holds 40 ZEC").unwrap();
        let got = raw(port, format!("GET /{journal} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes());
        assert!(got.starts_with(b"HTTP/1.1 404"), "{}", String::from_utf8_lossy(&got));
        assert!(!String::from_utf8_lossy(&got).contains("alice"));
        let got = raw(port, format!("HEAD /{journal} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes());
        assert!(got.starts_with(b"HTTP/1.1 404"), "HEAD says it is not here either");

        // Pushed now in plaintext: refused, and not written.
        let fresh = "chain-4/9/intents/epoch-9.intents";
        let got = put_raw(port, fresh, b"ZYNJRNL1 bob holds 3 ZEC");
        assert!(got.starts_with(b"HTTP/1.1 422"), "{}", String::from_utf8_lossy(&got));
        assert!(!dir.join(fresh).exists());

        // Sealed: taken and served back byte for byte.
        let sealed = crate::dacrypt::seal(&KEY, 4, fresh, b"ZYNJRNL1 bob holds 3 ZEC").unwrap();
        assert!(put_raw(port, fresh, &sealed).starts_with(b"HTTP/1.1 201"));
        let got = raw(port, format!("GET /{fresh} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes());
        assert!(got.starts_with(b"HTTP/1.1 200"));
        assert!(got.ends_with(&sealed), "the sealed file comes back whole");

        // A public commitment is public: plaintext is what it is.
        assert!(put_raw(port, "chain-4/9/anchor.bin", b"anchor").starts_with(b"HTTP/1.1 201"));
        let got = raw(port, b"GET /chain-4/9/anchor.bin HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(got.starts_with(b"HTTP/1.1 200") && got.ends_with(b"anchor"));
        // An empty confidential file (what a failed seal produces) is not sealed.
        fs::write(dir.join("chain-4/9/snapshot"), b"").unwrap();
        assert!(raw(port, b"GET /chain-4/9/snapshot HTTP/1.1\r\nHost: x\r\n\r\n").starts_with(b"HTTP/1.1 404"));
    }

    /// Handoffs are written once. A mirror token the retired sequencer still
    /// holds must not be able to replace one (or blank it), which would roll
    /// every follower that reads this mirror back to the earlier term.
    fn handoff(chain: u32, term: u64, fence: &ed25519_dalek::SigningKey, seq: u8) -> crate::standby::Handoff {
        crate::standby::Handoff {
            chain,
            term,
            from_epoch: 10,
            base_root: [1; 32],
            base_seq: 3,
            anchor_root: [2; 32],
            sequencer: ed25519_dalek::SigningKey::from_bytes(&[seq; 32]).verifying_key().to_bytes(),
            previous: [0; 32],
            issued_at: 0,
            signer: [0; 32],
            signature: [0; 64],
        }
        .signed(fence)
    }

    #[test]
    fn a_mirror_never_replaces_a_handoff() {
        let dir = tmp("terms-once");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let d = dir.clone();
        let fence = ed25519_dalek::SigningKey::from_bytes(&[1; 32]);
        let opts = http::Options { put_token: Some("tok".into()), fence_keys: vec![fence.verifying_key().to_bytes()], ..http::Options::default() };
        std::thread::spawn(move || http::serve_with(d, listener, opts));
        let rel = "chain-4/terms/term-1.bin";
        let one = handoff(4, 1, &fence, 5).encode();
        assert!(put_raw(port, rel, &one).starts_with(b"HTTP/1.1 201"));
        // The same bytes again: a publisher's retry, accepted.
        assert!(put_raw(port, rel, &one).starts_with(b"HTTP/1.1 201"));
        // Another valid handoff for the same term: refused, file unchanged.
        let got = put_raw(port, rel, &handoff(4, 1, &fence, 6).encode());
        assert!(got.starts_with(b"HTTP/1.1 409"), "{}", String::from_utf8_lossy(&got));
        assert_eq!(fs::read(dir.join(rel)).unwrap(), one);
        // There is no DELETE.
        let got = raw(port, format!("DELETE /{rel} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer tok\r\n\r\n").as_bytes());
        assert!(got.starts_with(b"HTTP/1.1 405"), "{}", String::from_utf8_lossy(&got));
        assert!(dir.join(rel).exists());
        // Other files are still a cache the sequencer rewrites.
        assert!(put_raw(port, "chain-4/index", b"a").starts_with(b"HTTP/1.1 201"));
        assert!(put_raw(port, "chain-4/index", b"b").starts_with(b"HTTP/1.1 201"));
        assert!(http::is_append_only("chain-26460/terms/term-7.bin"));
        assert!(!http::is_append_only("chain-26460/7/anchor.bin"));
        assert!(!http::is_append_only("chain-26460/terms"));
        assert!(!http::is_append_only("other/terms/term-1.bin"));
    }

    /// Review S-4 (the reviewer's PoC, now a regression test): one PUT of
    /// junk at the next term's name used to squat it for good, pausing the
    /// live sequencer and blocking the promotion. Only a handoff for exactly
    /// that chain and term, under the mirror's fence keys, is written; a
    /// mirror without fence keys writes none; and the attestation token
    /// writes attestations only.
    #[test]
    fn junk_cannot_squat_the_next_terms_handoff() {
        let dir = tmp("terms-squat");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let d = dir.clone();
        let fence = ed25519_dalek::SigningKey::from_bytes(&[1; 32]);
        let stranger = ed25519_dalek::SigningKey::from_bytes(&[2; 32]);
        let opts = http::Options {
            put_token: Some("tok".into()),
            attest_token: Some("att".into()),
            fence_keys: vec![fence.verifying_key().to_bytes()],
            ..http::Options::default()
        };
        std::thread::spawn(move || http::serve_with(d, listener, opts));
        let rel = "chain-26460/terms/term-1.bin";
        for body in [b"x".to_vec(), Vec::new(), handoff(26460, 1, &stranger, 5).encode(), handoff(26460, 2, &fence, 5).encode(), handoff(7, 1, &fence, 5).encode()] {
            let got = put_raw(port, rel, &body);
            assert!(got.starts_with(b"HTTP/1.1 422"), "{}", String::from_utf8_lossy(&got));
        }
        assert!(!dir.join(rel).exists(), "nothing squats the name");
        assert!(put_raw(port, rel, &handoff(26460, 1, &fence, 5).encode()).starts_with(b"HTTP/1.1 201"), "the real handoff still goes in");
        // The attestation token: attestations only, and only real ones.
        let put_as = |token: &str, rel: &str, body: &[u8]| {
            let mut req = format!("PUT /{rel} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
            req.extend_from_slice(body);
            raw(port, &req)
        };
        assert!(put_as("att", "chain-26460/index", b"rewritten").starts_with(b"HTTP/1.1 403"));
        assert!(put_as("att", "chain-26460/terms/term-2.bin", &handoff(26460, 2, &fence, 6).encode()).starts_with(b"HTTP/1.1 403"));
        let key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let att = zyn_custody::exit_evidence::Attestation::sign(26460, 1, [0; 32], [0; 32], true, 1, vec![[3; 32]], &key);
        let arel = format!("chain-26460/attest/{}.bin", hex(&key.verifying_key().to_bytes()));
        assert!(put_as("att", &arel, b"junk").starts_with(b"HTTP/1.1 422"));
        assert!(put_as("att", &arel, &att.encode()).starts_with(b"HTTP/1.1 201"));
        let lrel = format!("chain-26460/attest/{}.leaves", hex(&key.verifying_key().to_bytes()));
        assert!(put_as("att", &lrel, &[3u8; 32]).starts_with(b"HTTP/1.1 201"));
        // A mirror with no fence keys writes no handoffs at all.
        let dir2 = tmp("terms-nokeys");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener.local_addr().unwrap().port();
        std::thread::spawn(move || http::serve(dir2, listener, Some("tok".into())));
        assert!(put_raw(port2, rel, &handoff(26460, 1, &fence, 5).encode()).starts_with(b"HTTP/1.1 403"));
    }

    /// A client sending a byte every few hundred milliseconds beats any
    /// per-read timeout; it does not beat the request's deadline, and its
    /// place comes back when it is dropped.
    #[test]
    fn a_trickling_client_is_dropped_at_the_head_deadline() {
        use std::io::Write;
        let dir = tmp("trickle");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let opts = http::Options { head_deadline: std::time::Duration::from_millis(800), ..http::Options::default() };
        std::thread::spawn(move || http::serve_with(dir, listener, opts));
        let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let start = std::time::Instant::now();
        let mut dropped = false;
        for b in b"GET /chain-4/index HTTP/1.1\r\nHost: a-very-slow-client.example\r\n".iter().cycle().take(100) {
            if c.write_all(&[*b]).is_err() {
                dropped = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            // A closed socket shows up as a read of 0 bytes.
            c.set_nonblocking(true).unwrap();
            let mut one = [0u8; 1];
            dropped = match std::io::Read::read(&mut c, &mut one) {
                Ok(0) => true,
                Ok(_) => false,
                Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
            };
            c.set_nonblocking(false).unwrap();
            if dropped {
                break;
            }
        }
        assert!(dropped, "the trickle was never cut off");
        let took = start.elapsed();
        assert!(took >= std::time::Duration::from_millis(700) && took < std::time::Duration::from_secs(4), "{took:?}");
    }

    /// Strangers cannot hold a mirror open: past `MAX_IN_FLIGHT` requests at
    /// once the next is answered busy rather than given a thread (AUX-6).
    #[test]
    fn mirror_answers_busy_beyond_in_flight() {
        let dir = tmp("busy");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || http::serve(dir, listener, None));
        // Connections that say nothing hold their place until they time out.
        let idle: Vec<_> = (0..http::MAX_IN_FLIGHT)
            .map(|_| std::net::TcpStream::connect(("127.0.0.1", port)).unwrap())
            .collect();
        let mut got = Vec::new();
        for _ in 0..50 {
            got = raw(port, b"GET /chain-4/index HTTP/1.1\r\nHost: x\r\n\r\n");
            if got.starts_with(b"HTTP/1.1 503") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(got.starts_with(b"HTTP/1.1 503"), "{}", String::from_utf8_lossy(&got));
        drop(idle);
        // Places come back when their connections end.
        let mut back = false;
        for _ in 0..100 {
            if raw(port, b"GET /chain-4/index HTTP/1.1\r\nHost: x\r\n\r\n").starts_with(b"HTTP/1.1 404") {
                back = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(back, "the mirror serves again once the idle clients leave");
    }


    const KEY: [u8; 32] = [0x5a; 32];

    /// The point of the whole change: a mirror holds the bundle and cannot
    /// read who owns what, while the public commitments stay in the clear so a
    /// stranger can still check the root chain (§92).
    #[test]
    fn a_sealed_bundle_hides_the_journal_and_publishes_the_commitments() {
        let b = bundle();
        let plain = files(4, &b);
        let sealed = files_sealed(4, &b, Some(&KEY));
        assert_eq!(plain.len(), sealed.len(), "the same files, differently readable");

        for ((rel, p), (rel2, s)) in plain.iter().zip(sealed.iter()) {
            assert_eq!(rel, rel2);
            if crate::dacrypt::is_confidential(rel) {
                assert!(crate::dacrypt::is_sealed(s), "{rel} must be sealed");
                assert_ne!(p, s);
                // The marker a journal carries must not survive in the clear.
                assert!(
                    !s.windows(7).any(|w| w == b"ZYNJRNL"),
                    "{rel} leaks its plaintext"
                );
                let opened =
                    crate::dacrypt::open(&KEY, 4, &crate::dacrypt::label_for(rel), s).unwrap();
                assert_eq!(&opened, p, "{rel} must open to exactly what it was");
            } else {
                assert_eq!(p, s, "{rel} is a public commitment and stays readable");
                assert!(!crate::dacrypt::is_sealed(s));
            }
        }

        // And the fixture really does contain a journal — a test that passed
        // because nothing was confidential would prove nothing.
        assert!(sealed
            .iter()
            .any(|(rel, s)| rel.contains("/intents/") && crate::dacrypt::is_sealed(s)));
    }

    /// With no key this publishes exactly what it always published, so the
    /// change can be deployed before any verifier has a key.
    #[test]
    fn no_key_is_byte_for_byte_the_old_behaviour() {
        let b = bundle();
        assert_eq!(files(4, &b), files_sealed(4, &b, None));
    }

    /// A sealed bundle written to disk reads back through the opening fetch as
    /// the bundle it was, so verification downstream is unchanged.
    #[test]
    fn a_sealed_bundle_round_trips_through_the_opening_reader() {
        use crate::replica::Fetch;
        let dir = std::env::temp_dir().join(format!("zyn-sealed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let b = bundle();
        write_local_sealed(&dir, 4, &b, Some(&KEY)).unwrap();

        let rel = format!("{}/intents/epoch-0.intents", rel_dir(4, b.anchor.checkpoint.epoch));
        let on_disk = std::fs::read(dir.join(&rel)).unwrap();
        assert!(crate::dacrypt::is_sealed(&on_disk), "sealed at rest");

        let open = crate::dacrypt::Opening {
            inner: crate::replica::Local(dir.clone()),
            key: Some(KEY),
            chain: 4,
        };
        assert_eq!(open.get(&rel).unwrap(), b"ZYNJRNL1-fake");

        // A mirror without the key gets bytes it cannot read, and is told why
        // rather than handed something that fails to decode later.
        let blind = crate::dacrypt::Opening {
            inner: crate::replica::Local(dir.clone()),
            key: None,
            chain: 4,
        };
        assert!(blind.get(&rel).unwrap_err().contains("ZYN_DA_KEY"));

        // The anchor is readable by anyone, with or without a key.
        let anchor_rel = format!("{}/anchor.bin", rel_dir(4, b.anchor.checkpoint.epoch));
        assert_eq!(blind.get(&anchor_rel).unwrap(), b.anchor.encode());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
