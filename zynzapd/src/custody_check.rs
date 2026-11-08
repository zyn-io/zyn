//! A Zcash custody check that spends nothing: round one only.
//!
//! Each custodian is asked, one at a time and as the coordinator, to commit a
//! nonce for a random message under a random randomizer. A custodian that
//! answers has shown everything a real round needs up to the signature: the
//! address reaches it, it is the custodian the address is pinned to, it
//! accepts this coordinator's key, chain and vault, and it holds its share.
//! Round two is never sent, so no signature share exists and nothing can be
//! spent; the nonce it committed is dropped when it expires.
//!
//! A custodian under `ZYN_CUSTODY_POLICY=enforce` refuses blind round ones
//! ("signs only spend requests it can read"). That answer still came after
//! the signed hello, so it proves the coordinator key and the pin; the
//! rollout script counts it as reachable, not as able to sign blind.

use std::collections::BTreeMap;

use zyn_custody::signing::orchard::{PallasBlake2b512, Randomizer};
use zyn_custody::signing::Quorum;

/// What one custodian answered.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Answer {
    pub entry: String,
    /// It committed exactly one nonce for the one action asked.
    pub committed: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Report {
    pub answers: Vec<Answer>,
    pub threshold: u16,
}

impl Report {
    pub fn committed(&self) -> usize {
        self.answers.iter().filter(|a| a.committed).count()
    }
    pub fn quorum(&self) -> bool {
        self.committed() >= usize::from(self.threshold)
    }
}

/// A random randomizer: 31 random bytes under a zero top byte is always a
/// canonical Pallas scalar.
pub fn random_alpha() -> Randomizer<PallasBlake2b512> {
    let mut b: [u8; 32] = rand::random();
    b[31] = 0;
    Randomizer::deserialize(&b).expect("a scalar below 2^248 is canonical")
}

/// Ask each entry for round one alone. `quorum_for` builds a quorum of just
/// that entry; nothing else is ever called on it.
pub fn check(
    entries: &[String],
    threshold: u16,
    now: u64,
    quorum_for: &mut dyn FnMut(&str) -> Box<dyn Quorum>,
) -> Report {
    let mut answers = Vec::new();
    for e in entries {
        let mut q = quorum_for(e);
        let alpha = random_alpha();
        let got: BTreeMap<_, _> = q.round1(rand::random(), rand::random(), &[alpha], now);
        let committed = got.len() == 1 && got.values().all(|c| c.len() == 1);
        answers.push(Answer { entry: e.clone(), committed });
    }
    Report { answers, threshold }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zyn_custody::ceremony::Ceremony;
    use zyn_custody::frost_core;
    use zyn_custody::signing::LocalQuorum;
    use zyn_custody::VaultKeys;

    type Id = frost_core::Identifier<zyn_custody::ceremony::Zcash>;

    /// One in-process custodian that counts round twos.
    struct Counting {
        inner: Option<LocalQuorum>,
        round2s: std::rc::Rc<std::cell::Cell<u32>>,
    }
    impl Quorum for Counting {
        fn round1(
            &mut self,
            request_id: u64,
            sighash: [u8; 32],
            alphas: &[Randomizer<PallasBlake2b512>],
            now: u64,
        ) -> BTreeMap<Id, Vec<frost_core::round1::SigningCommitments<zyn_custody::ceremony::Zcash>>> {
            match &mut self.inner {
                Some(q) => q.round1(request_id, sighash, alphas, now),
                None => BTreeMap::new(),
            }
        }
        fn round2(
            &mut self,
            _: u64,
            _: &[Id],
            _: &[frost_core::SigningPackage<zyn_custody::ceremony::Zcash>],
        ) -> BTreeMap<Id, Vec<frost_core::round2::SignatureShare<zyn_custody::ceremony::Zcash>>> {
            self.round2s.set(self.round2s.get() + 1);
            BTreeMap::new()
        }
    }

    fn vault() -> Vec<VaultKeys> {
        Ceremony::new(2, 3).unwrap().run(&mut rand::rngs::OsRng).unwrap().into_iter().map(|(_, k)| k).collect()
    }

    #[test]
    fn every_custodian_commits_and_nothing_is_signed() {
        let keys = vault();
        let round2s = std::rc::Rc::new(std::cell::Cell::new(0));
        let entries: Vec<String> = (0..3).map(|i| format!("127.0.0.1:{}@{}", 8211 + i, i + 1)).collect();
        let mut n = 0;
        let r = check(&entries, 2, 0, &mut |_| {
            let k = keys[n].clone();
            n += 1;
            Box::new(Counting { inner: Some(LocalQuorum::new(vec![k])), round2s: round2s.clone() })
        });
        assert_eq!(r.committed(), 3);
        assert!(r.quorum());
        assert_eq!(round2s.get(), 0, "round two is never asked");
    }

    #[test]
    fn a_custodian_that_does_not_answer_is_counted_out() {
        let keys = vault();
        let round2s = std::rc::Rc::new(std::cell::Cell::new(0));
        let entries: Vec<String> = vec!["a@1".into(), "b@2".into(), "c@3".into()];
        let mut n = 0;
        let r = check(&entries, 2, 0, &mut |_| {
            let inner = if n == 0 { Some(LocalQuorum::new(vec![keys[0].clone()])) } else { None };
            n += 1;
            Box::new(Counting { inner, round2s: round2s.clone() })
        });
        assert_eq!(r.committed(), 1);
        assert!(!r.quorum(), "one of three is not a quorum of two");
        assert_eq!(r.answers[1], Answer { entry: "b@2".into(), committed: false });
    }

    #[test]
    fn random_alphas_are_canonical() {
        for _ in 0..256 {
            let _ = random_alpha();
        }
    }
}
