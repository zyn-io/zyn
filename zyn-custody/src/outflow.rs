//! The outflow ledger: what this custodian has signed away, for its caps
//! (CU-1).
//!
//! `<share-dir>/outflow.jsonl`, append-only, owner-only, one line per round
//! two that released shares:
//!
//! ```json
//! {"t":1761900000,"kind":"exit","nullifiers":["…"],"outflow":123456,"fee":10000,"digest":"…","expiry":3550000,"approved":false}
//! ```
//!
//! A line marked `"lapsed":true` never moved money (its expiry passed with
//! none of its notes spent) and stops counting.
//!
//! # Fail closed
//!
//! - A file that exists and cannot be read or parsed, line by line and field by
//!   field, is refused: no spend op is served until an operator looks.
//! - A missing file is an empty ledger only on first start
//!   (`ZYN_CUSTODY_LEDGER_INIT=yes`), and only if this directory never had one
//!   (`outflow.created` beside it). Deleting the file is not a way to reset
//!   the cap.
//! - A clock behind the newest line, or one that is not plausibly set, refuses
//!   every spend: the 24-hour window is only as good as the clock.
//!
//! # Counting
//!
//! Rolling sums over the last 24 hours of `outflow` and of `fee`. Two lines
//! that spend a common note can never both confirm, so lines are grouped by a
//! note they share and each group counts once, as its largest. The grouping
//! is a **clique cover**: each line joins the group of the smallest nullifier
//! it spends, so every line in a group spends that one note and at most one of
//! them can land. Grouping by "shares any nullifier" transitively would not
//! be: `{N1}`, `{N1,N2}`, `{N2,N3}` are one chain, but the first and the last
//! can both confirm. A retry of the same payout spends the same notes and has
//! the same smallest nullifier, so retries and crash-retries count once.
//!
//! Lines a human approved (`"approved":true`) do not count against the caps:
//! the approval was for that spend, above them. A later request with the same
//! approval digest spends the same notes to the same places and is covered by
//! it.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The rolling window the caps are over.
pub const WINDOW_SECS: u64 = 86_400;
/// Lines older than this are dropped at start, except a line that pays exits
/// and has not lapsed: that one is kept for good, because it is what stops
/// the exit being paid again however long the coordinator withholds its
/// settlement.
pub const KEEP_SECS: u64 = 90 * 86_400;
/// No clock that reads earlier than this (1 Jan 2026) is set: refuse rather
/// than count a window from 1970.
pub const MIN_SANE_TIME: u64 = 1_767_225_600;
/// The longest line read back. A line is a few hundred bytes plus 65 per
/// nullifier.
const MAX_LINE: usize = 256 << 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub t: u64,
    pub kind: String,
    /// The vault notes it spends (nullifiers of spends with value), sorted.
    pub nullifiers: Vec<[u8; 32]>,
    /// Everything that leaves the vault: outputs that are not change, plus
    /// the fee.
    pub outflow: u64,
    pub fee: u64,
    pub digest: [u8; 32],
    pub expiry: u32,
    pub approved: bool,
    pub lapsed: bool,
    /// The ledger exits this spend pays (by index).
    pub exits: Vec<u32>,
    /// The transaction these signatures complete (internal byte order).
    pub txid: Option<[u8; 32]>,
}

/// The kinds of line a ledger holds: vault spends, and treasury actions.
pub const KINDS: [&str; 5] = ["exit", "anchor", "item", "register", "approved"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sums {
    pub outflow: u64,
    pub fee: u64,
}

pub struct Ledger {
    path: PathBuf,
    entries: Vec<Entry>,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn unhex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, x) in out.iter_mut().enumerate() {
        *x = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

impl Entry {
    pub fn to_line(&self) -> String {
        let mut v = serde_json::json!({
            "t": self.t,
            "kind": self.kind,
            "nullifiers": self.nullifiers.iter().map(|n| hex(n)).collect::<Vec<_>>(),
            "outflow": self.outflow,
            "fee": self.fee,
            "digest": hex(&self.digest),
            "expiry": self.expiry,
            "approved": self.approved,
        });
        if self.lapsed {
            v["lapsed"] = serde_json::Value::Bool(true);
        }
        if !self.exits.is_empty() {
            v["exits"] = serde_json::json!(self.exits);
        }
        if let Some(t) = &self.txid {
            v["txid"] = serde_json::Value::String(hex(t));
        }
        v.to_string()
    }

    /// One line, strictly: every field present with its type, nothing else.
    pub fn from_line(line: &str) -> Result<Entry, String> {
        let v: serde_json::Value = serde_json::from_str(line).map_err(|e| format!("not JSON: {}", e))?;
        let o = v.as_object().ok_or("not an object")?;
        const FIELDS: [&str; 11] = ["t", "kind", "nullifiers", "outflow", "fee", "digest", "expiry", "approved", "lapsed", "exits", "txid"];
        if let Some(k) = o.keys().find(|k| !FIELDS.contains(&k.as_str())) {
            return Err(format!("unknown field {:?}", k));
        }
        let u = |k: &str| o.get(k).and_then(|x| x.as_u64()).ok_or_else(|| format!("{} is missing or not a whole number", k));
        let b = |k: &str| o.get(k).and_then(|x| x.as_bool()).ok_or_else(|| format!("{} is missing or not true/false", k));
        let kind = o.get("kind").and_then(|x| x.as_str()).ok_or("kind is missing")?.to_string();
        if !KINDS.contains(&kind.as_str()) {
            return Err(format!("kind {:?} is not one of {:?}", kind, KINDS));
        }
        let nullifiers = o
            .get("nullifiers")
            .and_then(|x| x.as_array())
            .ok_or("nullifiers is missing or not a list")?
            .iter()
            .map(|n| n.as_str().and_then(unhex32).ok_or_else(|| "a nullifier is not 64 hex characters".to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let digest = o.get("digest").and_then(|x| x.as_str()).and_then(unhex32).ok_or("digest is missing or not 64 hex characters")?;
        let expiry = u32::try_from(u("expiry")?).map_err(|_| "expiry is out of range".to_string())?;
        let lapsed = match o.get("lapsed") {
            None => false,
            Some(x) => x.as_bool().ok_or("lapsed is not true/false")?,
        };
        let exits = match o.get("exits") {
            None => Vec::new(),
            Some(x) => x
                .as_array()
                .ok_or("exits is not a list")?
                .iter()
                .map(|n| n.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| "an exit index is not a whole number".to_string()))
                .collect::<Result<Vec<_>, _>>()?,
        };
        let txid = match o.get("txid") {
            None => None,
            Some(x) => Some(x.as_str().and_then(unhex32).ok_or("txid is not 64 hex characters")?),
        };
        Ok(Entry {
            t: u("t")?,
            kind,
            nullifiers,
            outflow: u("outflow")?,
            fee: u("fee")?,
            digest,
            expiry,
            approved: b("approved")?,
            lapsed,
            exits,
            txid,
        })
    }

    /// The group this line counts in: the smallest note it spends (see the
    /// module docs), or its digest if it spends none.
    fn group(&self) -> [u8; 33] {
        let mut g = [0u8; 33];
        match self.nullifiers.iter().min() {
            Some(n) => {
                g[0] = 0;
                g[1..].copy_from_slice(n);
            }
            None => {
                g[0] = 1;
                g[1..].copy_from_slice(&self.digest);
            }
        }
        g
    }
}

/// The sentinel beside a ledger that says one was created here.
fn created_marker(path: &Path) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("outflow");
    path.with_file_name(format!("{stem}.created"))
}

impl Ledger {
    /// Open the ledger at `path` (normally `<share-dir>/outflow.jsonl`).
    /// `init` allows a missing file to start empty, once.
    pub fn open(path: &Path, init: bool, now: u64) -> Result<Ledger, String> {
        let show = path.display();
        let raw = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let marker = created_marker(path);
                if marker.exists() {
                    return Err(format!(
                        "the outflow ledger {} is missing, and {} says one was created here — it was deleted or moved; \
                         restore it from backup (deleting it is not a way to reset the caps)",
                        show,
                        marker.display()
                    ));
                }
                if !init {
                    return Err(format!(
                        "no outflow ledger at {} — on a custodian's first start with the spend policy set ZYN_CUSTODY_LEDGER_INIT=yes once; \
                         otherwise restore the file from backup",
                        show
                    ));
                }
                crate::shares::write_private(path, b"").map_err(|e| format!("cannot create {}: {}", show, e))?;
                crate::shares::write_private(&marker, now.to_string().as_bytes())
                    .map_err(|e| format!("cannot write {}: {}", marker.display(), e))?;
                sync_dir(path)?;
                eprintln!("zyn-custodian: created an empty outflow ledger at {} — unset ZYN_CUSTODY_LEDGER_INIT now", show);
                return Ok(Ledger { path: path.to_path_buf(), entries: Vec::new() });
            }
            Err(e) => return Err(format!("cannot read the outflow ledger {}: {}", show, e)),
        };
        crate::shares::check_private(path).map_err(|e| e.to_string())?;
        let text = std::str::from_utf8(&raw).map_err(|_| format!("the outflow ledger {} is not text", show))?;
        let mut entries = Vec::new();
        for (i, line) in text.split_inclusive('\n').enumerate() {
            // Every line is written whole with its newline; one without is a
            // write that did not finish, and what it said is unknown.
            let Some(body) = line.strip_suffix('\n') else {
                return Err(format!("{} line {} is not terminated — a write did not finish; check it by hand", show, i + 1));
            };
            if body.len() > MAX_LINE {
                return Err(format!("{} line {} is too long", show, i + 1));
            }
            entries.push(Entry::from_line(body).map_err(|e| format!("{} line {}: {}", show, i + 1, e))?);
        }
        if !created_marker(path).exists() {
            // A ledger from before the marker existed: mark it now.
            crate::shares::write_private(&created_marker(path), now.to_string().as_bytes())
                .map_err(|e| format!("cannot write {}: {}", created_marker(path).display(), e))?;
        }
        let mut ledger = Ledger { path: path.to_path_buf(), entries };
        ledger.check_clock(now)?;
        let before = ledger.entries.len();
        // A line that pays exits and can still have landed is kept however
        // old it is: it is what stops the exit being paid again (review M6).
        ledger.entries.retain(|e| e.t > now.saturating_sub(KEEP_SECS) || (!e.exits.is_empty() && !e.lapsed));
        if ledger.entries.len() != before {
            ledger.rewrite()?;
        }
        Ok(ledger)
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Refuse a clock that is not set, or that reads earlier than a line
    /// already written: the window would forget what it should count.
    pub fn check_clock(&self, now: u64) -> Result<(), String> {
        if now < MIN_SANE_TIME {
            return Err(format!("the clock reads {}, which is not a set clock; no spend is signed until it is", now));
        }
        if let Some(last) = self.entries.iter().map(|e| e.t).max() {
            if now < last {
                return Err(format!(
                    "the clock reads {} but the outflow ledger has a line from {} — the clock went back; no spend is signed until it passes that",
                    now, last
                ));
            }
        }
        Ok(())
    }

    /// The rolling 24-hour sums, with `extra` counted as if recorded.
    pub fn sums(&self, now: u64, extra: Option<&Entry>) -> Sums {
        self.sums_of(now, extra, |_| true)
    }

    /// [`Self::sums`] over the lines `which` selects (anchors have their own
    /// allowance).
    pub fn sums_of(&self, now: u64, extra: Option<&Entry>, which: impl Fn(&Entry) -> bool) -> Sums {
        let from = now.saturating_sub(WINDOW_SECS);
        let mut groups: BTreeMap<[u8; 33], Sums> = BTreeMap::new();
        for e in self.entries.iter().chain(extra) {
            if e.t <= from || e.lapsed || e.approved || !which(e) {
                continue;
            }
            let g = groups.entry(e.group()).or_default();
            g.outflow = g.outflow.max(e.outflow);
            g.fee = g.fee.max(e.fee);
        }
        groups.values().fold(Sums::default(), |a, g| Sums {
            outflow: a.outflow.saturating_add(g.outflow),
            fee: a.fee.saturating_add(g.fee),
        })
    }

    /// Whether a human-approved line with this digest is inside the window:
    /// a request with the same digest spends the same notes to the same
    /// places, and is that spend again.
    pub fn approved_in_window(&self, digest: &[u8; 32], now: u64) -> bool {
        let from = now.saturating_sub(WINDOW_SECS);
        self.entries.iter().any(|e| e.approved && !e.lapsed && e.t > from && &e.digest == digest)
    }

    /// Append one line and fsync it. Nothing is released unless this
    /// returned `Ok`.
    pub fn record(&mut self, e: Entry) -> Result<(), String> {
        self.check_clock(e.t)?;
        let mut line = e.to_line();
        line.push('\n');
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.path)
            .map_err(|err| format!("cannot open the outflow ledger {}: {}", self.path.display(), err))?;
        f.write_all(line.as_bytes())
            .and_then(|_| f.sync_all())
            .map_err(|err| format!("cannot write the outflow ledger {}: {}", self.path.display(), err))?;
        self.entries.push(e);
        Ok(())
    }

    /// Reconcile against a Zcash view: a line whose transaction is not
    /// mined (nor waiting to be), with the chain `depth` blocks past its
    /// expiry height, never moved money, and is marked lapsed. Only lines
    /// that name their txid can lapse. Returns how many were marked.
    ///
    /// `where_is(txid)` is the view's answer: `None` not known, `Some(None)`
    /// in the mempool, `Some(Some(h))` mined. A view that cannot answer
    /// (`Err`) marks nothing.
    pub fn lapse(
        &mut self,
        tip: u32,
        depth: u32,
        where_is: impl Fn(&[u8; 32]) -> Result<Option<Option<u64>>, String>,
    ) -> Result<usize, String> {
        let mut marks = Vec::new();
        for (i, e) in self.entries.iter().enumerate() {
            let Some(txid) = &e.txid else { continue };
            if e.lapsed || e.expiry == 0 || u64::from(e.expiry) + u64::from(depth) >= u64::from(tip) {
                continue;
            }
            if where_is(txid)?.is_none() {
                marks.push(i);
            }
        }
        for i in &marks {
            self.entries[*i].lapsed = true;
        }
        if !marks.is_empty() {
            self.rewrite()?;
        }
        Ok(marks.len())
    }

    /// The non-lapsed lines that pay exit `index`.
    pub fn paying(&self, index: u32) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(move |e| !e.lapsed && e.exits.contains(&index))
    }

    /// Replace the file with the entries in memory: write beside it, fsync,
    /// rename over it.
    fn rewrite(&self) -> Result<(), String> {
        let tmp = self.path.with_extension("jsonl.tmp");
        let mut body = String::new();
        for e in &self.entries {
            body.push_str(&e.to_line());
            body.push('\n');
        }
        crate::shares::write_private(&tmp, body.as_bytes()).map_err(|e| format!("cannot write {}: {}", tmp.display(), e))?;
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("cannot replace {}: {}", self.path.display(), e))?;
        sync_dir(&self.path)
    }
}

/// fsync the directory holding `path`, so a create or rename survives a
/// crash.
pub fn sync_dir(path: &Path) -> Result<(), String> {
    let Some(dir) = path.parent() else { return Ok(()) };
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    match std::fs::File::open(dir) {
        Ok(d) => {
            let _ = d.sync_all();
            Ok(())
        }
        Err(e) => Err(format!("cannot open {}: {}", dir.display(), e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zyn-outflow-{}-{}-{}", name, std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&d).unwrap();
        d.join("outflow.jsonl")
    }

    const T0: u64 = 1_790_000_000;

    fn entry(t: u64, nfs: &[u8], outflow: u64, digest: u8) -> Entry {
        Entry {
            t,
            kind: "exit".into(),
            nullifiers: nfs.iter().map(|n| [*n; 32]).collect(),
            outflow,
            fee: 10_000,
            digest: [digest; 32],
            expiry: 3_600_000,
            approved: false,
            lapsed: false,
            exits: Vec::new(),
            txid: Some([digest; 32]),
        }
    }

    #[test]
    fn a_line_round_trips_and_a_strange_one_is_refused() {
        let mut e = entry(T0, &[1, 2], 500, 7);
        e.lapsed = true;
        assert_eq!(Entry::from_line(&e.to_line()).unwrap(), e);
        assert!(Entry::from_line("{}").is_err());
        assert!(Entry::from_line("not json").is_err());
        let extra = e.to_line().replace("\"t\":", "\"fvk\":1,\"t\":");
        assert!(Entry::from_line(&extra).unwrap_err().contains("unknown field"));
        let neg = e.to_line().replace("\"outflow\":500", "\"outflow\":-500");
        assert!(Entry::from_line(&neg).is_err());
    }

    #[test]
    fn a_retry_of_the_same_notes_counts_once() {
        let p = tmp("retry");
        let mut l = Ledger::open(&p, true, T0).unwrap();
        // The same note, a different build (different digest: say one rider
        // fewer): at most one can confirm.
        l.record(entry(T0, &[1], 500, 1)).unwrap();
        l.record(entry(T0 + 1, &[1], 400, 2)).unwrap();
        assert_eq!(l.sums(T0 + 2, None).outflow, 500);
        // A different note is a different spend.
        l.record(entry(T0 + 2, &[3], 100, 3)).unwrap();
        assert_eq!(l.sums(T0 + 3, None).outflow, 600);
    }

    #[test]
    fn a_crash_retry_with_the_same_digest_counts_once() {
        let p = tmp("crash");
        let mut l = Ledger::open(&p, true, T0).unwrap();
        l.record(entry(T0, &[1, 2], 500, 9)).unwrap();
        // The process died after the record; it restarts and the coordinator
        // retries the same payout.
        drop(l);
        let l = Ledger::open(&p, false, T0 + 60).unwrap();
        let again = entry(T0 + 60, &[2, 1], 500, 9);
        assert_eq!(l.sums(T0 + 60, Some(&again)).outflow, 500);
    }

    #[test]
    fn a_chain_of_overlapping_spends_cannot_hide_outflow() {
        // {N1}, {N1,N2}, {N2,N3}: the first and the last can both confirm,
        // so grouping "shares any nullifier" transitively would count 500
        // while 1000 leaves.
        let p = tmp("chain");
        let mut l = Ledger::open(&p, true, T0).unwrap();
        l.record(entry(T0, &[1], 500, 1)).unwrap();
        l.record(entry(T0, &[1, 2], 500, 2)).unwrap();
        l.record(entry(T0, &[2, 3], 500, 3)).unwrap();
        assert!(l.sums(T0, None).outflow >= 1000);
    }

    #[test]
    fn a_deleted_ledger_is_refused() {
        let p = tmp("deleted");
        // Never initialised: refused without the init switch.
        let e = Ledger::open(&p, false, T0).err().unwrap();
        assert!(e.contains("ZYN_CUSTODY_LEDGER_INIT"), "{}", e);
        let mut l = Ledger::open(&p, true, T0).unwrap();
        l.record(entry(T0, &[1], 500, 1)).unwrap();
        std::fs::remove_file(&p).unwrap();
        // Deleted: refused even with the init switch left on.
        let e = Ledger::open(&p, true, T0 + 1).err().unwrap();
        assert!(e.contains("deleted or moved"), "{}", e);
    }

    #[test]
    fn a_corrupt_ledger_is_refused() {
        let p = tmp("corrupt");
        let mut l = Ledger::open(&p, true, T0).unwrap();
        l.record(entry(T0, &[1], 500, 1)).unwrap();
        drop(l);
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"t\":17").unwrap();
        assert!(Ledger::open(&p, false, T0).err().unwrap().contains("not terminated"));
        crate::shares::write_private(&p, b"garbage\n").unwrap();
        assert!(Ledger::open(&p, false, T0).is_err());
        crate::shares::write_private(&p, &[0xff, 0xfe, b'\n']).unwrap();
        assert!(Ledger::open(&p, false, T0).is_err());
    }

    #[test]
    fn a_ledger_readable_by_others_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp("mode");
        Ledger::open(&p, true, T0).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Ledger::open(&p, false, T0).is_err());
    }

    #[test]
    fn the_rolling_window_forgets_after_24h() {
        let p = tmp("window");
        let mut l = Ledger::open(&p, true, T0).unwrap();
        l.record(entry(T0, &[1], 500, 1)).unwrap();
        assert_eq!(l.sums(T0 + WINDOW_SECS - 1, None).outflow, 500);
        assert_eq!(l.sums(T0 + WINDOW_SECS, None).outflow, 0);
        // Pruned from the file after a week, by rewrite.
        drop(l);
        let l = Ledger::open(&p, false, T0 + KEEP_SECS + 1).unwrap();
        assert!(l.entries().is_empty());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "");
    }

    #[test]
    fn a_clock_behind_the_ledger_is_refused() {
        let p = tmp("clock");
        let mut l = Ledger::open(&p, true, T0).unwrap();
        l.record(entry(T0, &[1], 500, 1)).unwrap();
        assert!(l.check_clock(T0 - 1).is_err());
        assert!(l.record(entry(T0 - 5, &[2], 1, 2)).is_err());
        assert!(l.check_clock(0).is_err(), "an unset clock");
        drop(l);
        assert!(Ledger::open(&p, false, T0 - 100).is_err());
    }

    #[test]
    fn a_lapsed_spend_stops_counting() {
        let p = tmp("lapsed");
        let mut l = Ledger::open(&p, true, T0).unwrap();
        l.record(entry(T0, &[1], 500, 1)).unwrap();
        l.record(entry(T0, &[2], 300, 2)).unwrap();
        // Within the depth past expiry nothing lapses.
        assert_eq!(l.lapse(3_600_010, 10, |_| Ok(None)).unwrap(), 0);
        // Past it: tx 2 was mined (that one moved money); tx 1 is unknown.
        assert_eq!(l.lapse(3_600_011, 10, |t| Ok((t == &[2u8; 32]).then_some(Some(3_599_990)))).unwrap(), 1);
        assert_eq!(l.sums(T0 + 1, None).outflow, 300);
        // Kept on disk.
        drop(l);
        let mut l = Ledger::open(&p, false, T0 + 2).unwrap();
        assert_eq!(l.sums(T0 + 2, None).outflow, 300);
        // Still in a mempool past its expiry is not mined either… but a
        // line that is waiting there is not marked while it could land.
        assert_eq!(l.lapse(3_600_011, 10, |_| Ok(Some(None))).unwrap(), 0);
        // A view that cannot answer marks nothing.
        let p2 = tmp("lapsed-err");
        let mut l2 = Ledger::open(&p2, true, T0).unwrap();
        l2.record(entry(T0, &[1], 500, 1)).unwrap();
        assert!(l2.lapse(3_600_100, 10, |_| Err("no view".into())).is_err());
        assert_eq!(l2.sums(T0, None).outflow, 500);
        // A line that names no txid never lapses.
        let p3 = tmp("lapsed-notxid");
        let mut l3 = Ledger::open(&p3, true, T0).unwrap();
        let mut e = entry(T0, &[3], 200, 3);
        e.txid = None;
        l3.record(e).unwrap();
        assert_eq!(l3.lapse(3_600_100, 10, |_| Ok(None)).unwrap(), 0);
        assert_eq!(l3.sums(T0, None).outflow, 200);
    }

    #[test]
    fn exits_and_txids_are_kept_in_the_line() {
        let mut e = entry(T0, &[1], 500, 1);
        e.exits = vec![3, 9];
        let back = Entry::from_line(&e.to_line()).unwrap();
        assert_eq!(back, e);
        let p = tmp("exits");
        let mut l = Ledger::open(&p, true, T0).unwrap();
        l.record(e).unwrap();
        assert_eq!(l.paying(9).count(), 1);
        assert_eq!(l.paying(4).count(), 0);
    }

    #[test]
    fn an_approved_line_does_not_count_and_covers_its_retry() {
        let p = tmp("approved");
        let mut l = Ledger::open(&p, true, T0).unwrap();
        let mut e = entry(T0, &[1], 50_000, 4);
        e.approved = true;
        l.record(e).unwrap();
        assert_eq!(l.sums(T0, None).outflow, 0);
        assert!(l.approved_in_window(&[4; 32], T0 + 10));
        assert!(!l.approved_in_window(&[5; 32], T0 + 10));
        assert!(!l.approved_in_window(&[4; 32], T0 + WINDOW_SECS));
        // A different spend of the same note is not covered and counts.
        assert_eq!(l.sums(T0, Some(&entry(T0, &[1], 700, 6))).outflow, 700);
    }
}
