//! The custodian's side of the fence (CU-1 round 2, standby §5h-bis): a
//! custodian co-signs an anchor only if it is the anchor its memo names, it
//! extends the newest anchor this custodian already trusts, and the sequencer
//! term in force at its epoch signed it.
//!
//! The newest trusted anchor is the later of the last one this custodian
//! co-signed (`<share-dir>/fence/anchors.seen`) and the newest one its trusted
//! replicas attest (`zyn_custody::exit_evidence`). The request carries the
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
use zyn_custody::spend_policy::AnchorFence;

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
    last: Option<Point>,
}

fn seen_path(dir: &Path) -> PathBuf {
    dir.join("anchors.seen")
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

impl Fence {
    /// Open the fence state under `dir` (normally `<share-dir>/fence`).
    /// `fence_keys` empty: terms are not checked (said at start). A damaged
    /// state file is refused, never read as "nothing co-signed yet".
    pub fn open(chain: u32, dir: &Path, fence_keys: Vec<[u8; 32]>, extra_terms: Option<&Path>) -> Result<Fence, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let last = match std::fs::read(seen_path(dir)) {
            Ok(b) => Some(decode_point(&b).ok_or_else(|| format!("{} is damaged; restore it from backup", seen_path(dir).display()))?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {e}", seen_path(dir).display())),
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
        Ok(Fence { chain, terms, dir: dir.to_path_buf(), last })
    }

    pub fn last(&self) -> Option<Point> {
        self.last
    }

    pub fn checks_terms(&self) -> bool {
        self.terms.is_some()
    }
}

impl AnchorFence for Fence {
    fn check(&mut self, memo: &[u8; 512], evidence: Option<&AnchorEvidence>, bases: &[Point], _now: u64) -> Result<Vec<u8>, String> {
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
        // The newest anchor this custodian trusts.
        let base = self
            .last
            .into_iter()
            .chain(bases.iter().copied())
            .max_by_key(|p| p.0)
            .ok_or("this custodian trusts no anchor yet: no co-signed anchor and no attested one")?;
        let at = lineage
            .iter()
            .position(|(a, _)| a.checkpoint.epoch == base.0 && a.checkpoint.state_root == base.1 && a.id() == base.2)
            .ok_or_else(|| {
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
        // Commit: the new trusted point, and the handoffs held now.
        let point = (last.checkpoint.epoch, last.checkpoint.state_root, last.id());
        let mut token = encode_point(&point);
        if let Some(t) = &terms {
            for h in t.handoffs() {
                let e = h.encode();
                token.extend_from_slice(&(e.len() as u32).to_be_bytes());
                token.extend_from_slice(&e);
            }
        }
        Ok(token)
    }

    fn commit(&mut self, token: &[u8]) -> Result<(), String> {
        let point = token.get(..72).and_then(decode_point).ok_or("a fence token that does not decode")?;
        if let Some(t) = self.terms.as_mut() {
            let mut p = 72;
            while p < token.len() {
                let n = token.get(p..p + 4).ok_or("token")?;
                let n = u32::from_be_bytes(n.try_into().map_err(|_| "token")?) as usize;
                let h = token.get(p + 4..p + 4 + n).and_then(Handoff::decode).ok_or("token handoff")?;
                t.accept(h)?;
                p += 4 + n;
            }
            t.save_dir(&self.dir.join("terms"))?;
        }
        // Never back: a retry of an older anchor does not lower the mark.
        if self.last.is_none_or(|l| point.0 >= l.0) {
            zyn_custody::shares::write_private(&seen_path(&self.dir), &encode_point(&point)).map_err(|e| e.to_string())?;
            zyn_custody::outflow::sync_dir(&seen_path(&self.dir))?;
            self.last = Some(point);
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

    #[test]
    fn an_anchor_extending_the_trusted_one_is_signed_and_becomes_the_base() {
        let d = tmp("ok");
        let c = chain_of(3);
        let mut f = Fence::open(CHAIN, &d, vec![], None).unwrap();
        let t = f.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[])), &[point(&c[0])], 0).unwrap();
        f.commit(&t).unwrap();
        assert_eq!(f.last(), Some(point(&c[2])));
        // Kept across a restart.
        let f2 = Fence::open(CHAIN, &d, vec![], None).unwrap();
        assert_eq!(f2.last(), Some(point(&c[2])));
    }

    #[test]
    fn a_memo_that_is_not_the_lineages_anchor_is_refused() {
        let c = chain_of(3);
        let mut f = Fence::open(CHAIN, &tmp("memo"), vec![], None).unwrap();
        let e = f.check(&memo_of(&c[1]), Some(&ev(&c, &[], &[])), &[point(&c[0])], 0).unwrap_err();
        assert!(e.contains("lineage ends"), "{e}");
        assert!(f.check(&[0u8; 512], Some(&ev(&c, &[], &[])), &[point(&c[0])], 0).is_err());
        assert!(f.check(&memo_of(&c[2]), None, &[point(&c[0])], 0).unwrap_err().contains("no anchor lineage"));
    }

    #[test]
    fn a_second_history_or_a_rewind_is_refused() {
        let d = tmp("fork");
        let c = chain_of(3);
        let mut f = Fence::open(CHAIN, &d, vec![], None).unwrap();
        let t = f.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[])), &[point(&c[0])], 0).unwrap();
        f.commit(&t).unwrap();
        // A fork from epoch 10: it does not contain the co-signed epoch 30.
        let fork = vec![c[0].clone(), anchor(40, 99, c[0].checkpoint.state_root)];
        let e = f.check(&memo_of(&fork[1]), Some(&ev(&fork, &[], &[])), &[point(&c[0])], 0).unwrap_err();
        assert!(e.contains("second history or a rewind"), "{e}");
        // A broken link inside the lineage.
        let mut bad = chain_of(4);
        bad[3].previous_root = [7; 32];
        let e = f.check(&memo_of(&bad[3]), Some(&ev(&bad, &[], &[])), &[], 0).unwrap_err();
        assert!(e.contains("does not link"), "{e}");
        // Nothing trusted at all.
        let mut fresh = Fence::open(CHAIN, &tmp("none"), vec![], None).unwrap();
        assert!(fresh.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[])), &[], 0).unwrap_err().contains("trusts no anchor"));
        // A retry of the co-signed anchor is the same anchor: signed.
        assert!(f.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[])), &[], 0).is_ok());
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
        let t = f.check(&memo_of(&c[2]), Some(&ev(&c, &[None, None, Some(good.clone())], &[h.clone()])), &[point(&c[0])], 0).unwrap();
        f.commit(&t).unwrap();
        // Next anchor by the retired sequencer, the handoff left out: refused,
        // because this custodian kept it.
        let mut next = chain_of(4);
        next.truncate(4);
        let by_old = TermSig::sign(CHAIN, 1, next[3].id(), &old);
        let e = f.check(&memo_of(&next[3]), Some(&ev(&next, &[None, None, Some(good.clone()), Some(by_old)], &[])), &[], 0).unwrap_err();
        assert!(e.contains("not signed by term 1"), "{e}");
        let e = f.check(&memo_of(&next[3]), Some(&ev(&next, &[None, None, Some(good.clone()), None], &[])), &[], 0).unwrap_err();
        assert!(e.contains("no signature"), "{e}");
        let by_new = TermSig::sign(CHAIN, 1, next[3].id(), &new);
        assert!(f.check(&memo_of(&next[3]), Some(&ev(&next, &[None, None, Some(good), Some(by_new)], &[])), &[], 0).is_ok());
        // A handoff not signed by a fence key is refused.
        let forged = Handoff { term: 2, ..h.clone() }.signed(&old);
        let mut f2 = Fence::open(CHAIN, &tmp("forged"), vec![fence.verifying_key().to_bytes()], None).unwrap();
        assert!(f2.check(&memo_of(&c[2]), Some(&ev(&c, &[], &[forged])), &[point(&c[0])], 0).is_err());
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
        assert!(f.check(&memo_of(&c[3]), Some(&ev), &[point(&c[1])], 0).is_ok());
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
        assert!(f.check(&memo_of(&c[1]), Some(&junk), &[point(&c[0])], 0).is_err());
        let empty = AnchorEvidence::default();
        assert!(f.check(&memo_of(&c[1]), Some(&empty), &[point(&c[0])], 0).is_err());
        assert!(f.commit(b"short").is_err());
    }
}
