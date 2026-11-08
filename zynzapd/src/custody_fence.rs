//! The custodian's side of the fence (CU-1 round 2, standby §5h-bis): a
//! custodian co-signs an anchor only if it is the anchor its memo names, it
//! extends the newest anchor this custodian already trusts, and the sequencer
//! term in force at its epoch signed it.
//!
//! The newest trusted anchor is the latest of: the last one this custodian
//! co-signed and has since seen used (`<share-dir>/fence/anchors.seen`), the
//! newest one its trusted replicas attest (`zyn_custody::exit_evidence`), and
//! any co-signed one the request's lineage passes through. An anchor this
//! custodian co-signed and has not yet seen used is *pending*
//! (`anchors.pending`): it may still land, so no other anchor at its epoch is
//! signed, and a later one that does not extend it must spend a note in
//! common with it (so at most one lands) until it has certainly expired. The request carries the
//! lineage from there: every `anchor.bin` (and `sequencer.bin`) since, each
//! linking to the previous by `previous_root`. A lineage that does not
//! contain that anchor is a second history, or a rewind, and is refused. So is
//! an anchor at or before the trusted epoch that is not the trusted one.
//!
//! Terms: with fence keys (`ZYN_FENCE_KEYS`), handoffs from the request, from
//! `<share-dir>/fence/terms/` (kept from before) and from
//! `ZYN_CUSTODY_TERMS_DIR` (the host's replica) are accepted under those keys;
//! an anchor past a handoff must carry that term's sequencer signature. A
//! handoff seen once is kept, so a coordinator cannot hide it later.

use std::path::{Path, PathBuf};

use zyn::anchor::Anchor;
use zyn_custody::exit_evidence::AnchorEvidence;
use zyn_custody::spend_policy::{AnchorFence, AnchorTx};

use crate::standby::{Handoff, TermSig, Terms};

pub const ENV_TERMS_DIR: &str = "ZYN_CUSTODY_TERMS_DIR";

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// `(epoch, state_root, id)` of a trusted anchor.
type Point = (u64, [u8; 32], [u8; 32]);

pub struct Fence {
    chain: u32,
    terms: Option<Terms>,
    dir: PathBuf,
    /// The newest anchor this custodian co-signed and has since seen used:
    /// in a later request's lineage, or attested by its replicas
    /// (`anchors.seen`).
    confirmed: Option<Point>,
    /// Anchors co-signed and not yet seen used (`anchors.pending`). One that
    /// was never sent must not strand this custodian (review M2), and one
    /// that may still land must not be contradicted (M1).
    pending: Vec<Pending>,
}

/// How long a co-signed anchor is kept as "may still land" at most. Its
/// transaction expires 40 blocks after it was built (`payout::EXPIRY_DELTA`);
/// a day is far more than 40 Zcash blocks ever take.
pub const PENDING_LAPSE_SECS: u64 = 86_400;

/// A co-signed anchor and the transaction it rides in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub point: Point,
    pub txid: [u8; 32],
    pub expiry: u32,
    pub nullifiers: Vec<[u8; 32]>,
    pub signed_at: u64,
}

fn seen_path(dir: &Path) -> PathBuf {
    dir.join("anchors.seen")
}

fn pending_path(dir: &Path) -> PathBuf {
    dir.join("anchors.pending")
}

fn encode_point(p: &Point) -> Vec<u8> {
    let mut b = Vec::with_capacity(72);
    b.extend_from_slice(&p.0.to_be_bytes());
    b.extend_from_slice(&p.1);
    b.extend_from_slice(&p.2);
    b
}

fn decode_point(b: &[u8]) -> Option<Point> {
    if b.len() != 72 {
        return None;
    }
    Some((u64::from_be_bytes(b[..8].try_into().ok()?), b[8..40].try_into().ok()?, b[40..72].try_into().ok()?))
}

/// The most nullifiers one anchor transaction is kept with.
const MAX_NULLIFIERS: usize = 1024;
/// The most co-signed anchors kept pending.
const MAX_PENDING: usize = 4096;

impl Pending {
    fn encode_into(&self, b: &mut Vec<u8>) {
        b.extend_from_slice(&encode_point(&self.point));
        b.extend_from_slice(&self.txid);
        b.extend_from_slice(&self.expiry.to_be_bytes());
        b.extend_from_slice(&self.signed_at.to_be_bytes());
        b.extend_from_slice(&(self.nullifiers.len() as u16).to_be_bytes());
        for n in &self.nullifiers {
            b.extend_from_slice(n);
        }
    }

    fn decode_from(b: &[u8], p: &mut usize) -> Option<Pending> {
        let take = |p: &mut usize, n: usize| -> Option<&[u8]> {
            let s = b.get(*p..p.checked_add(n)?)?;
            *p += n;
            Some(s)
        };
        let point = decode_point(take(p, 72)?)?;
        let txid = take(p, 32)?.try_into().ok()?;
        let expiry = u32::from_be_bytes(take(p, 4)?.try_into().ok()?);
        let signed_at = u64::from_be_bytes(take(p, 8)?.try_into().ok()?);
        let n = u16::from_be_bytes(take(p, 2)?.try_into().ok()?) as usize;
        if n > MAX_NULLIFIERS {
            return None;
        }
        let mut nullifiers = Vec::with_capacity(n);
        for _ in 0..n {
            nullifiers.push(take(p, 32)?.try_into().ok()?);
        }
        Some(Pending { point, txid, expiry, nullifiers, signed_at })
    }

    fn conflicts(&self, nullifiers: &[[u8; 32]]) -> bool {
        self.nullifiers.iter().any(|n| nullifiers.contains(n))
    }
}

fn encode_pending(v: &[Pending]) -> Vec<u8> {
    let mut b = (v.len() as u32).to_be_bytes().to_vec();
    for x in v {
        x.encode_into(&mut b);
    }
    b
}

fn decode_pending(b: &[u8]) -> Option<Vec<Pending>> {
    let n = u32::from_be_bytes(b.get(..4)?.try_into().ok()?) as usize;
    if n > MAX_PENDING {
        return None;
    }
    let mut p = 4;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(Pending::decode_from(b, &mut p)?);
    }
    (p == b.len()).then_some(out)
}

/// What round one decided, carried to round two (`commit`): the anchor and
/// its transaction, the fence state it was decided against, the co-signed
/// anchors it showed used, and the handoffs held.
struct Token {
    new: Pending,
    state: [u8; 32],
    proven: Vec<Point>,
    handoffs: Vec<Handoff>,
}

impl Token {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::new();
        self.new.encode_into(&mut b);
        b.extend_from_slice(&self.state);
        b.extend_from_slice(&(self.proven.len() as u16).to_be_bytes());
        for p in &self.proven {
            b.extend_from_slice(&encode_point(p));
        }
        for h in &self.handoffs {
            let e = h.encode();
            b.extend_from_slice(&(e.len() as u32).to_be_bytes());
            b.extend_from_slice(&e);
        }
        b
    }

    fn decode(b: &[u8]) -> Option<Token> {
        let mut p = 0;
        let new = Pending::decode_from(b, &mut p)?;
        let state = b.get(p..p + 32)?.try_into().ok()?;
        p += 32;
        let n = u16::from_be_bytes(b.get(p..p + 2)?.try_into().ok()?) as usize;
        p += 2;
        let mut proven = Vec::with_capacity(n.min(MAX_PENDING));
        for _ in 0..n {
            proven.push(decode_point(b.get(p..p + 72)?)?);
            p += 72;
        }
        let mut handoffs = Vec::new();
        while p < b.len() {
            let n = u32::from_be_bytes(b.get(p..p + 4)?.try_into().ok()?) as usize;
            handoffs.push(Handoff::decode(b.get(p + 4..p.checked_add(4)?.checked_add(n)?)?)?);
            p += 4 + n;
        }
        Some(Token { new, state, proven, handoffs })
    }
}

impl Fence {
    /// Open the fence state under `dir` (normally `<share-dir>/fence`).
    /// `fence_keys` empty: terms are not checked (said at start). A damaged
    /// state file is refused, never read as "nothing co-signed yet".
    pub fn open(chain: u32, dir: &Path, fence_keys: Vec<[u8; 32]>, extra_terms: Option<&Path>) -> Result<Fence, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let confirmed = match std::fs::read(seen_path(dir)) {
            Ok(b) => Some(decode_point(&b).ok_or_else(|| format!("{} is damaged; restore it from backup", seen_path(dir).display()))?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", seen_path(dir).display())),
        };
        let pending = match std::fs::read(pending_path(dir)) {
            Ok(b) => decode_pending(&b).ok_or_else(|| format!("{} is damaged; restore it from backup", pending_path(dir).display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", pending_path(dir).display())),
        };
        let terms = if fence_keys.is_empty() {
            None
        } else {
            let mut t = Terms::new(chain, fence_keys);
            t.load_dir(&dir.join("terms"))?;
            if let Some(x) = extra_terms {
                t.load_dir(x)?;
            }
            Some(t)
        };
        Ok(Fence { chain, terms, dir: dir.to_path_buf(), confirmed, pending })
    }

    /// The newest anchor this custodian co-signed, used or not.
    pub fn last(&self) -> Option<Point> {
        self.confirmed.into_iter().chain(self.pending.iter().map(|p| p.point)).max_by_key(|p| p.0)
    }

    /// The newest co-signed anchor seen used: the base of the next one.
    pub fn confirmed(&self) -> Option<Point> {
        self.confirmed
    }

    pub fn pending(&self) -> &[Pending] {
        &self.pending
    }

    pub fn checks_terms(&self) -> bool {
        self.terms.is_some()
    }

    fn state_digest(&self) -> [u8; 32] {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        h.update(b"zyn.fence.state.v1");
        h.update(self.confirmed.map(|p| encode_point(&p)).unwrap_or_default());
        h.update(encode_pending(&self.pending));
        h.finalize().into()
    }

    /// Write the state whole: tmp, fsync, rename (review L4).
    fn save(&self) -> Result<(), String> {
        if let Some(c) = &self.confirmed {
            zyn_custody::shares::write_private_atomic(&seen_path(&self.dir), &encode_point(c)).map_err(|e| format!("{}: {e}", seen_path(&self.dir).display()))?;
        }
        zyn_custody::shares::write_private_atomic(&pending_path(&self.dir), &encode_pending(&self.pending))
            .map_err(|e| format!("{}: {e}", pending_path(&self.dir).display()))
    }
}

impl AnchorFence for Fence {
    fn check(&mut self, memo: &[u8; 512], evidence: Option<&AnchorEvidence>, bases: &[Point], tx: &AnchorTx, now: u64) -> Result<Vec<u8>, String> {
        let (mchain, mepoch, mid) = Anchor::parse_memo(&memo[..zyn::anchor::MEMO_LEN]).ok_or("the anchor memo does not parse")?;
        if mchain != self.chain {
            return Err(format!("the anchor memo is for chain {mchain}, this custodian serves {}", self.chain));
        }
        let ev = evidence.ok_or("the request carries no anchor lineage")?;
        let mut lineage = Vec::with_capacity(ev.lineage.len());
        for (i, (a, s)) in ev.lineage.iter().enumerate() {
            let anchor = Anchor::decode(a).ok_or_else(|| format!("lineage entry {i} is not an anchor"))?;
            let sig = if s.is_empty() {
                None
            } else {
                Some(TermSig::decode(s).ok_or_else(|| format!("lineage entry {i}'s sequencer signature does not decode"))?)
            };
            if anchor.checkpoint.chain_id != self.chain {
                return Err(format!("lineage entry {i} is for chain {}", anchor.checkpoint.chain_id));
            }
            lineage.push((anchor, sig));
        }
        let (last, _) = lineage.last().ok_or("the anchor lineage is empty")?;
        if last.id() != mid || last.checkpoint.epoch != mepoch {
            return Err(format!(
                "the memo names anchor {}… at epoch {mepoch}, and the lineage ends at {}… at epoch {}",
                &hex(&mid)[..16],
                &hex(&last.id())[..16],
                last.checkpoint.epoch
            ));
        }
        let point = (last.checkpoint.epoch, last.checkpoint.state_root, last.id());
        let points: Vec<Point> = lineage.iter().map(|(a, _)| (a.checkpoint.epoch, a.checkpoint.state_root, a.id())).collect();
        // Co-signed anchors now seen used: earlier in this lineage, or
        // attested by the replicas. They count as trusted, like the rest.
        let proven: Vec<Point> = self
            .pending
            .iter()
            .map(|p| p.point)
            .filter(|p| *p != point && (points.contains(p) || bases.contains(p)))
            .collect();
        // The newest anchor this custodian trusts.
        let base = self
            .confirmed
            .into_iter()
            .chain(bases.iter().copied())
            .chain(proven.iter().copied())
            .chain(self.pending.iter().map(|p| p.point).filter(|p| *p == point))
            .max_by_key(|p| p.0)
            .ok_or("this custodian trusts no anchor yet: no co-signed anchor and no attested one")?;
        let at = points.iter().position(|p| *p == base).ok_or_else(|| {
            format!(
                "the anchor does not extend the newest anchor this custodian trusts (epoch {}, root {}…): a second history or a rewind",
                base.0,
                &hex(&base.1)[..16]
            )
        })?;
        for w in lineage[at..].windows(2) {
            let (prev, next) = (&w[0].0, &w[1].0);
            if next.previous_root != prev.checkpoint.state_root {
                return Err(format!("the anchor at epoch {} does not link to the one at epoch {}", next.checkpoint.epoch, prev.checkpoint.epoch));
            }
            if next.checkpoint.epoch <= prev.checkpoint.epoch {
                return Err(format!("the lineage goes back from epoch {} to {}", prev.checkpoint.epoch, next.checkpoint.epoch));
            }
        }
        // Co-signed anchors not on this lineage: each may still land. Two
        // anchors at one epoch are never both signed (M1). Any other may be
        // replaced only by a transaction that spends a note in common with
        // it, so at most one of the two can land (M2), or once it has
        // certainly expired.
        for p in &self.pending {
            if p.point == point || points.contains(&p.point) || bases.contains(&p.point) {
                continue;
            }
            let dead = proven.iter().any(|q| self.pending.iter().any(|x| x.point == *q && x.conflicts(&p.nullifiers)))
                || now.saturating_sub(p.signed_at) >= PENDING_LAPSE_SECS;
            if dead {
                continue;
            }
            if p.point.0 == point.0 {
                return Err(format!(
                    "this custodian co-signed another anchor at epoch {} ({}…), which may still land: two anchors at one epoch are a second history",
                    p.point.0,
                    &hex(&p.point.2)[..16]
                ));
            }
            if !p.conflicts(&tx.nullifiers) {
                return Err(format!(
                    "this custodian co-signed the anchor at epoch {} in transaction {}…, which may still land, and this one neither extends it nor spends a note in common with it — rebuild over the same notes, or wait for it to expire",
                    p.point.0,
                    &hex(&p.txid)[..16]
                ));
            }
        }
        // Terms: every handoff offered, under the fence keys, kept.
        let mut terms = self.terms.clone();
        if let Some(t) = terms.as_mut() {
            let mut offered: Vec<Handoff> = Vec::new();
            for (i, raw) in ev.handoffs.iter().enumerate() {
                offered.push(Handoff::decode(raw).ok_or_else(|| format!("handoff {i} does not decode"))?);
            }
            offered.sort_by_key(|h| h.term);
            for h in offered {
                t.accept(h)?;
            }
            for (a, sig) in &lineage[at..] {
                t.check_anchor(a.checkpoint.epoch, &a.id(), sig.as_ref())?;
            }
        }
        let token = Token {
            new: Pending { point, txid: tx.txid, expiry: tx.expiry, nullifiers: tx.nullifiers.iter().take(MAX_NULLIFIERS).copied().collect(), signed_at: now },
            state: self.state_digest(),
            proven,
            handoffs: terms.as_ref().map(|t| t.handoffs().to_vec()).unwrap_or_default(),
        };
        Ok(token.encode())
    }

    /// Round two. Refused if the fence moved since round one (another anchor
    /// was co-signed in between): round one decided against a state that is
    /// gone, so the coordinator asks again (review M1). A retry of an anchor
    /// already held is accepted.
    fn commit(&mut self, token: &[u8]) -> Result<(), String> {
        let t = Token::decode(token).ok_or("a fence token that does not decode")?;
        let held = self.confirmed == Some(t.new.point) || self.pending.iter().any(|p| p.point == t.new.point && p.txid == t.new.txid);
        if t.state != self.state_digest() && !held {
            return Err("the fence moved since round one (another anchor was co-signed in between); ask again".into());
        }
        if let Some(terms) = self.terms.as_mut() {
            for h in &t.handoffs {
                terms.accept(*h)?;
            }
            terms.save_dir(&self.dir.join("terms"))?;
        }
        if held {
            return Ok(());
        }
        // Seen used: the newest becomes the base; a pending anchor that
        // conflicts with one now used can never land and is dropped.
        let mut confirmed = self.confirmed;
        for q in &t.proven {
            if confirmed.is_none_or(|c| q.0 > c.0) {
                confirmed = Some(*q);
            }
        }
        let used: Vec<Pending> = self.pending.iter().filter(|p| t.proven.contains(&p.point)).cloned().collect();
        let mut pending: Vec<Pending> = self
            .pending
            .iter()
            .filter(|p| !t.proven.contains(&p.point))
            .filter(|p| !used.iter().any(|u| u.conflicts(&p.nullifiers)))
            .filter(|p| t.new.signed_at.saturating_sub(p.signed_at) < PENDING_LAPSE_SECS)
            .cloned()
            .collect();
        pending.push(t.new.clone());
        if pending.len() > MAX_PENDING {
            return Err("too many co-signed anchors are waiting to be seen used".into());
        }
        let before = (self.confirmed, std::mem::replace(&mut self.pending, pending));
        self.confirmed = confirmed;
        if let Err(e) = self.save() {
            (self.confirmed, self.pending) = before;
            return Err(e);
        }
        Ok(())
    }
}

/// The lineage a coordinator sends: the anchors in its local DA copy since
/// the oldest of the last `max` index lines, oldest first, each with its
/// sequencer signature when there is one, then `current` (with `sig`).
pub fn lineage_from_da(da: &Path, chain: u32, max: usize, current: &Anchor, sig: Option<Vec<u8>>) -> AnchorEvidence {
    let mut lineage = Vec::new();
    let index = std::fs::read_to_string(da.join(crate::publish::index_rel(chain))).unwrap_or_default();
    let epochs: Vec<u64> = index.lines().filter_map(|l| l.split_whitespace().next()?.parse().ok()).collect();
    for e in epochs.iter().rev().take(max).rev() {
        if *e >= current.checkpoint.epoch {
            continue;
        }
        let dir = da.join(format!("chain-{chain}/{e}"));
        let Ok(a) = std::fs::read(dir.join("anchor.bin")) else { continue };
        let s = std::fs::read(dir.join("sequencer.bin")).unwrap_or_default();
        lineage.push((a, s));
    }
    lineage.push((current.encode(), sig.unwrap_or_default()));
    let mut handoffs = Vec::new();
    let terms = da.join(format!("chain-{chain}/terms"));
    for n in 1.. {
        match std::fs::read(terms.join(format!("term-{n}.bin"))) {
            Ok(b) => handoffs.push(b),
            Err(_) => break,
        }
    }
    AnchorEvidence { lineage, handoffs }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use zyn_vm::Checkpoint;

    const CHAIN: u32 = 26460;

    fn tmp(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zyn-fence-{n}-{}-{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn anchor(epoch: u64, root: u8, prev: [u8; 32]) -> Anchor {
        Anchor {
            checkpoint: Checkpoint {
                chain_id: CHAIN,
                epoch,
                parent_root: [0; 32],
                state_root: [root; 32],
                intent_root: [0; 32],
                seq: epoch,
                intents: 0,
                ..Default::default()
            },
            previous_root: prev,
            epochs: 1,
            actions: 0,
        }
    }

    fn chain_of(n: u64) -> Vec<Anchor> {
        let mut out: Vec<Anchor> = Vec::new();
        for e in 1..=n {
            let prev = out.last().map(|a| a.checkpoint.state_root).unwrap_or([0; 32]);
            out.push(anchor(e * 10, e as u8, prev));
        }
        out
    }

    fn memo_of(a: &Anchor) -> [u8; 512] {
        let mut m = [0u8; 512];
        m[..zyn::anchor::MEMO_LEN].copy_from_slice(&a.memo());
        m
    }

    fn ev(anchors: &[Anchor], sigs: &[Option<TermSig>], handoffs: &[Handoff]) -> AnchorEvidence {
        AnchorEvidence {
            lineage: anchors
                .iter()
                .enumerate()
                .map(|(i, a)| (a.encode(), sigs.get(i).cloned().flatten().map(|s| s.encode()).unwrap_or_default()))
                .collect(),
            handoffs: handoffs.iter().map(|h| h.encode()).collect(),
        }
    }

    fn point(a: &Anchor) -> Point {
        (a.checkpoint.epoch, a.checkpoint.state_root, a.id())
    }

    /// An anchor transaction spending note `n`: two with the same `n`
    /// conflict on Zcash.
    fn tx(n: u8) -> AnchorTx {
        AnchorTx { txid: [n; 32], expiry: 100, nullifiers: vec![[n; 32]] }
    }

    #[test]
    fn an_anchor_extending_the_trusted_one_is_signed_and_becomes_the_base() {
        let d = tmp("ok");
        let c = chain_of(3);
        let mut f = Fence::open(CHAIN, &d, vec![], None).unwrap();
        let t = f.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[])), &[point(&c[0])], &tx(1), 0).unwrap();
        f.commit(&t).unwrap();
        assert_eq!(f.last(), Some(point(&c[2])));
        assert_eq!(f.confirmed(), None, "co-signed, not yet seen used");
        // Kept across a restart.
        let mut f2 = Fence::open(CHAIN, &d, vec![], None).unwrap();
        assert_eq!(f2.last(), Some(point(&c[2])));
        // The next anchor's lineage runs through it: now it is the base.
        let c4 = chain_of(4);
        let t = f2.check(&memo_of(&c4[3]), Some(&ev(&c4, &[], &[])), &[], &tx(2), 1).unwrap();
        f2.commit(&t).unwrap();
        assert_eq!(f2.confirmed(), Some(point(&c4[2])));
        assert_eq!(f2.pending().iter().map(|p| p.point).collect::<Vec<_>>(), vec![point(&c4[3])]);
        // Written whole.
        assert!(std::fs::read_dir(&d).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
    }

    #[test]
    fn a_memo_that_is_not_the_lineages_anchor_is_refused() {
        let c = chain_of(3);
        let mut f = Fence::open(CHAIN, &tmp("memo"), vec![], None).unwrap();
        let e = f.check(&memo_of(&c[1]), Some(&ev(&c, &[], &[])), &[point(&c[0])], &tx(1), 0).unwrap_err();
        assert!(e.contains("lineage ends"), "{e}");
        assert!(f.check(&[0u8; 512], Some(&ev(&c, &[], &[])), &[point(&c[0])], &tx(1), 0).is_err());
        assert!(f.check(&memo_of(&c[2]), None, &[point(&c[0])], &tx(1), 0).unwrap_err().contains("no anchor lineage"));
    }

    #[test]
    fn a_second_history_or_a_rewind_is_refused() {
        let d = tmp("fork");
        let c = chain_of(3);
        let mut f = Fence::open(CHAIN, &d, vec![], None).unwrap();
        let t = f.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[])), &[point(&c[0])], &tx(1), 0).unwrap();
        f.commit(&t).unwrap();
        // A fork from epoch 10, not spending the co-signed epoch 30's note:
        // both could land.
        let fork = vec![c[0].clone(), anchor(40, 99, c[0].checkpoint.state_root)];
        let e = f.check(&memo_of(&fork[1]), Some(&ev(&fork, &[], &[])), &[point(&c[0])], &tx(2), 0).unwrap_err();
        assert!(e.contains("may still land"), "{e}");
        // Once epoch 30 is attested (it landed), the fork is a rewind.
        let e = f.check(&memo_of(&fork[1]), Some(&ev(&fork, &[], &[])), &[point(&c[2])], &tx(1), 0).unwrap_err();
        assert!(e.contains("second history or a rewind"), "{e}");
        // A broken link inside the lineage.
        let mut bad = chain_of(4);
        bad[3].previous_root = [7; 32];
        let e = f.check(&memo_of(&bad[3]), Some(&ev(&bad, &[], &[])), &[], &tx(1), 0).unwrap_err();
        assert!(e.contains("does not link"), "{e}");
        // Nothing trusted at all.
        let mut fresh = Fence::open(CHAIN, &tmp("none"), vec![], None).unwrap();
        assert!(fresh.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[])), &[], &tx(1), 0).unwrap_err().contains("trusts no anchor"));
        // A retry of the co-signed anchor is the same anchor: signed.
        assert!(f.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[])), &[], &tx(1), 0).is_ok());
    }

    #[test]
    fn an_anchor_past_a_handoff_needs_the_new_terms_signature() {
        let fence = SigningKey::from_bytes(&[1; 32]);
        let old = SigningKey::from_bytes(&[2; 32]);
        let new = SigningKey::from_bytes(&[3; 32]);
        let c = chain_of(3);
        let h = Handoff {
            chain: CHAIN,
            term: 1,
            from_epoch: 25,
            base_root: [0; 32],
            base_seq: 0,
            anchor_root: [0; 32],
            sequencer: new.verifying_key().to_bytes(),
            previous: [0; 32],
            issued_at: 0,
            signer: [0; 32],
            signature: [0; 64],
        }
        .signed(&fence);
        let d = tmp("terms");
        let mut f = Fence::open(CHAIN, &d, vec![fence.verifying_key().to_bytes()], None).unwrap();
        // The retired sequencer, without the handoff: the anchor at 30 is past
        // no handoff it knows of… so the handoff must be kept once seen.
        let good = TermSig::sign(CHAIN, 1, c[2].id(), &new);
        let t = f.check(&memo_of(&c[2]), Some(&ev(&c, &[None, None, Some(good.clone())], &[h.clone()])), &[point(&c[0])], &tx(1), 0).unwrap();
        f.commit(&t).unwrap();
        // Next anchor by the retired sequencer, the handoff left out: refused,
        // because this custodian kept it.
        let mut next = chain_of(4);
        next.truncate(4);
        let by_old = TermSig::sign(CHAIN, 1, next[3].id(), &old);
        let e = f.check(&memo_of(&next[3]), Some(&ev(&next, &[None, None, Some(good.clone()), Some(by_old)], &[])), &[], &tx(1), 0).unwrap_err();
        assert!(e.contains("not signed by term 1"), "{e}");
        let e = f.check(&memo_of(&next[3]), Some(&ev(&next, &[None, None, Some(good.clone()), None], &[])), &[], &tx(1), 0).unwrap_err();
        assert!(e.contains("no signature"), "{e}");
        let by_new = TermSig::sign(CHAIN, 1, next[3].id(), &new);
        assert!(f.check(&memo_of(&next[3]), Some(&ev(&next, &[None, None, Some(good), Some(by_new)], &[])), &[], &tx(1), 0).is_ok());
        // A handoff not signed by a fence key is refused.
        let forged = Handoff { term: 2, ..h.clone() }.signed(&old);
        let mut f2 = Fence::open(CHAIN, &tmp("forged"), vec![fence.verifying_key().to_bytes()], None).unwrap();
        assert!(f2.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[forged])), &[point(&c[0])], &tx(1), 0).is_err());
    }

    #[test]
    fn the_coordinators_lineage_from_its_da_copy_is_what_the_fence_accepts() {
        let da = tmp("da");
        let c = chain_of(4);
        let mut index = String::new();
        for a in &c[..3] {
            let d = da.join(format!("chain-{CHAIN}/{}", a.checkpoint.epoch));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("anchor.bin"), a.encode()).unwrap();
            index.push_str(&format!("{} {} {} txid 1\n", a.checkpoint.epoch, hex(&a.checkpoint.state_root), hex(&a.id())));
        }
        let rel = crate::publish::index_rel(CHAIN);
        std::fs::create_dir_all(da.join(&rel).parent().unwrap()).unwrap();
        std::fs::write(da.join(&rel), index).unwrap();
        let ev = lineage_from_da(&da, CHAIN, 256, &c[3], None);
        assert_eq!(ev.lineage.len(), 4);
        assert_eq!(ev.lineage[3].0, c[3].encode());
        let mut f = Fence::open(CHAIN, &tmp("dafence"), vec![], None).unwrap();
        assert!(f.check(&memo_of(&c[3]), Some(&ev), &[point(&c[1])], &tx(1), 0).is_ok());
        // Capped to the newest lines.
        assert_eq!(lineage_from_da(&da, CHAIN, 1, &c[3], None).lineage.len(), 2);
    }

    #[test]
    fn damaged_fence_state_is_refused() {
        let d = tmp("damaged");
        std::fs::write(d.join("anchors.seen"), b"junk").unwrap();
        assert!(Fence::open(CHAIN, &d, vec![], None).is_err());
    }

    #[test]
    fn malformed_lineage_is_refused_without_panicking() {
        let c = chain_of(2);
        let mut f = Fence::open(CHAIN, &tmp("junk"), vec![[9; 32]], None).unwrap();
        let junk = AnchorEvidence { lineage: vec![(vec![1, 2, 3], vec![9; 7])], handoffs: vec![vec![0; 5]] };
        assert!(f.check(&memo_of(&c[1]), Some(&junk), &[point(&c[0])], &tx(1), 0).is_err());
        let empty = AnchorEvidence::default();
        assert!(f.check(&memo_of(&c[1]), Some(&empty), &[point(&c[0])], &tx(1), 0).is_err());
        assert!(f.commit(b"short").is_err());
    }

    /// PoC D (review M1), now a regression test: two forks extending the same
    /// base, checked concurrently (both round ones open before either round
    /// two). The second commit finds the fence moved and is refused; checked
    /// after the first, the fork is refused outright.
    #[test]
    fn poc_two_forks_checked_before_either_commit_are_both_signed() {
        let d = tmp("race");
        let c = chain_of(2);
        let fork = anchor(20, 99, c[0].checkpoint.state_root);
        let mut f = Fence::open(CHAIN, &d, vec![], None).unwrap();
        let t1 = f.check(&memo_of(&c[1]), Some(&ev(&c, &[], &[])), &[point(&c[0])], &tx(1), 0).unwrap();
        let t2 = f.check(&memo_of(&fork), Some(&ev(&[c[0].clone(), fork.clone()], &[], &[])), &[point(&c[0])], &tx(1), 0).unwrap();
        f.commit(&t1).unwrap();
        assert!(f.commit(&t2).unwrap_err().contains("fence moved"));
        assert_eq!(f.last(), Some(point(&c[1])), "only the first epoch-20 anchor was co-signed");
        // A retry of the first round two is still fine.
        f.commit(&t1).unwrap();
        // Sequentially, the fork is refused, whatever notes it spends.
        let e = f.check(&memo_of(&fork), Some(&ev(&[c[0].clone(), fork.clone()], &[], &[])), &[point(&c[0])], &tx(1), 0).unwrap_err();
        assert!(e.contains("two anchors at one epoch"), "{e}");
    }

    /// PoC F (review M2), now a regression test: a custodian released its
    /// share for anchor 20 but the payout was never sent; the node withdraws
    /// the unsent proposal and proposes epoch 30 over the same base. Built
    /// over the same note it is signed (at most one of the two can land);
    /// over other notes it waits for the first to expire, never for a hand.
    #[test]
    fn poc_a_cosigned_but_unsent_anchor_strands_the_custodian() {
        let c = chain_of(2);
        let mut f = Fence::open(CHAIN, &tmp("strand"), vec![], None).unwrap();
        let t = f.check(&memo_of(&c[1]), Some(&ev(&c, &[], &[])), &[point(&c[0])], &tx(1), 0).unwrap();
        f.commit(&t).unwrap();
        let next = anchor(30, 33, c[0].checkpoint.state_root);
        let lineage = ev(&[c[0].clone(), next.clone()], &[], &[]);
        let e = f.check(&memo_of(&next), Some(&lineage), &[point(&c[0])], &tx(2), 10).unwrap_err();
        assert!(e.contains("may still land"), "{e}");
        assert!(f.check(&memo_of(&next), Some(&lineage), &[point(&c[0])], &tx(2), PENDING_LAPSE_SECS).is_ok(), "expired by then");
        let t = f.check(&memo_of(&next), Some(&lineage), &[point(&c[0])], &tx(1), 10).unwrap();
        f.commit(&t).unwrap();
        // When epoch 30 is used (the next lineage runs through it), epoch 20,
        // which spent the same note, can never land and is forgotten.
        let after = anchor(40, 44, next.checkpoint.state_root);
        let t = f.check(&memo_of(&after), Some(&ev(&[c[0].clone(), next.clone(), after.clone()], &[], &[])), &[], &tx(3), 20).unwrap();
        f.commit(&t).unwrap();
        assert_eq!(f.confirmed(), Some(point(&next)));
        assert_eq!(f.pending().iter().map(|p| p.point).collect::<Vec<_>>(), vec![point(&after)]);
    }

    #[test]
    fn damaged_pending_state_is_refused() {
        let d = tmp("pending-damaged");
        std::fs::write(d.join("anchors.pending"), [0, 0, 0, 1, 9]).unwrap();
        assert!(Fence::open(CHAIN, &d, vec![], None).is_err());
        assert!(decode_pending(&[0xff; 4]).is_none());
        assert!(Token::decode(&[1; 40]).is_none());
        for n in 0..200 {
            let junk: Vec<u8> = (0..n).map(|i| (i * 37 % 251) as u8).collect();
            let _ = decode_pending(&junk);
            let _ = Token::decode(&junk);
        }
    }
}
