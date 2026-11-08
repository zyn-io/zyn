//! One share-holder's part in a distributed signature.
//!
//! A [`Participant`] holds exactly one FROST share and answers the two rounds
//! a coordinator drives — round one commits to nonces, round two releases a
//! share. It is the same work [`crate::signing::Session`] does, wrapped so it
//! can live behind a socket ([`crate::bin`] `zyn-custodian`) or be driven in
//! process ([`crate::signing::LocalQuorum`]). Either way the share never
//! leaves the machine: commitments and signature shares cross the boundary,
//! and neither reveals a key.
//!
//! # The one discipline
//!
//! A nonce is committed once and signed once. A request that is already live
//! cannot be re-opened (round one refuses it), and a session is consumed by
//! signing (round two drops the request). Requests live only in memory, so a
//! restart forgets them — which is the safe direction: a lost signing attempt
//! is nothing, a reused nonce is the share. Each request also carries a
//! deadline, so an abandoned coordinator cannot pin a share's nonces forever.

use std::collections::BTreeMap;

use frost_rerandomized::Randomizer;
use reddsa::frost::redpallas::PallasBlake2b512;

use crate::ceremony::{Identifier, VaultKeys};
use crate::signing::orchard::sign_share;
use crate::spend_policy::{Admitted, Blind, SpendPolicy, BLIND_REFUSED};
use crate::signing::{SigningError, SigningSession};

/// How long an opened request may wait for round two before its nonces are
/// released. Signing is seconds; this is generous and still bounded.
pub const REQUEST_TTL_SECS: u64 = 300;

/// How many requests one share may hold open at once. A coordinator has one
/// or two in flight; the bound is what stops a flood of round ones from
/// holding nonces until the custodian runs out of memory.
pub const MAX_OPEN_REQUESTS: usize = 64;

struct Live {
    sighash: [u8; 32],
    alphas: Vec<Randomizer<PallasBlake2b512>>,
    /// One session per action, taken as each is signed.
    sessions: Vec<Option<SigningSession>>,
    opened_at: u64,
    /// What the spend policy admitted, for a request opened by
    /// [`Participant::spend_round1`]; `None` for a blind one. Each finishes
    /// only through its own round two, so a spend is never released without
    /// being recorded.
    spend: Option<Admitted>,
}

/// A single share, and the requests it has open.
pub struct Participant {
    keys: VaultKeys,
    live: BTreeMap<u64, Live>,
    /// CU-1: how spend requests are judged. `None`: spend ops are refused.
    policy: Option<SpendPolicy>,
    /// Whether the blind ops (a bare sighash) are served.
    blind: Blind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CustodyError {
    /// A request id already has nonces committed. Re-opening it would risk
    /// signing twice under one nonce.
    AlreadyOpen,
    /// No such request — expired, never opened, or already signed. The
    /// coordinator retries the whole payout with fresh nonces.
    NoSuchRequest,
    /// Round two was given a different number of packages than round one had
    /// actions.
    ShapeMismatch,
    /// Round two asked for a signature over something other than what round
    /// one committed to. A coordinator that swapped the message under a
    /// committed nonce is either broken or attacking; either way, refuse.
    WrongMessage,
    /// [`MAX_OPEN_REQUESTS`] are already waiting for round two.
    TooManyOpen,
    Crypto,
    /// The spend policy (or the blind switch) refused, and says why.
    Refused(String),
    /// A round two for a request opened by the other kind of round one: a
    /// spend request is finished only by `OP_SPEND_ROUND2`, which records it.
    WrongRound,
}

impl std::fmt::Display for CustodyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CustodyError::Refused(why) => f.write_str(why),
            CustodyError::WrongRound => f.write_str(
                "this request was opened by the other kind of round one; a spend request is finished only by a spend round two",
            ),
            other => write!(f, "{:?}", other),
        }
    }
}

impl From<SigningError> for CustodyError {
    fn from(_: SigningError) -> Self {
        CustodyError::Crypto
    }
}

/// Log a spend-round refusal the policy has not already logged (its own
/// refusals are logged where they are decided, with the outflows).
fn logged(round: &str, e: CustodyError) -> CustodyError {
    if !matches!(e, CustodyError::Refused(_)) {
        eprintln!("zyn-custodian: refused spend round {}: {}", round, e);
    }
    e
}

impl Participant {
    /// A share with no spend policy, serving the blind ops: the behaviour
    /// before CU-1, and what the in-process quorum and tests use.
    pub fn new(keys: VaultKeys) -> Participant {
        Participant::with_policy(keys, None, Blind::Allow)
    }

    /// A share judged by `policy`, with the blind ops served or not.
    pub fn with_policy(keys: VaultKeys, policy: Option<SpendPolicy>, blind: Blind) -> Participant {
        Participant {
            keys,
            live: BTreeMap::new(),
            policy,
            blind,
        }
    }

    pub fn policy(&self) -> Option<&SpendPolicy> {
        self.policy.as_ref()
    }

    pub fn blind(&self) -> Blind {
        self.blind
    }

    /// The vault's group key, which the policy's viewing key must match.
    pub fn group_key(&self) -> reddsa::frost::redpallas::VerifyingKey {
        *self.keys.public_package.verifying_key()
    }

    fn open(
        &mut self,
        request_id: u64,
        sighash: [u8; 32],
        alphas: Vec<Randomizer<PallasBlake2b512>>,
        spend: Option<Admitted>,
        now: u64,
        rng: &mut (impl rand_core::RngCore + rand_core::CryptoRng),
    ) -> Vec<frost_core::round1::SigningCommitments<crate::ceremony::Zcash>> {
        let id = self.id();
        let mut sessions = Vec::with_capacity(alphas.len());
        let mut commitments = Vec::with_capacity(alphas.len());
        for _ in &alphas {
            let s = SigningSession::begin(id, &self.keys, rng);
            commitments.push(s.commitments());
            sessions.push(Some(s));
        }
        self.live.insert(
            request_id,
            Live {
                sighash,
                alphas,
                sessions,
                opened_at: now,
                spend,
            },
        );
        commitments
    }

    fn can_open(&mut self, request_id: u64, now: u64) -> Result<(), CustodyError> {
        self.drop_expired(now);
        if self.live.contains_key(&request_id) {
            return Err(CustodyError::AlreadyOpen);
        }
        if self.live.len() >= MAX_OPEN_REQUESTS {
            return Err(CustodyError::TooManyOpen);
        }
        Ok(())
    }

    /// Round one of a **spend request** (CU-1): the custodian decodes the
    /// whole unsigned transaction, computes its sighash, checks every output
    /// and the caps, and commits one nonce per vault spend it found. Nothing
    /// is recorded until round two.
    pub fn spend_round1<R: rand_core::RngCore + rand_core::CryptoRng>(
        &mut self,
        request_id: u64,
        request: &[u8],
        now: u64,
        rng: &mut R,
    ) -> Result<Vec<frost_core::round1::SigningCommitments<crate::ceremony::Zcash>>, CustodyError> {
        self.spend_round1_inner(request_id, request, now, rng).map_err(|e| logged("one", e))
    }

    fn spend_round1_inner<R: rand_core::RngCore + rand_core::CryptoRng>(
        &mut self,
        request_id: u64,
        request: &[u8],
        now: u64,
        rng: &mut R,
    ) -> Result<Vec<frost_core::round1::SigningCommitments<crate::ceremony::Zcash>>, CustodyError> {
        self.can_open(request_id, now)?;
        let vault = self.vault_id();
        let policy = self.policy.as_mut().ok_or_else(|| {
            CustodyError::Refused(format!(
                "this custodian has no spend policy configured ({}); it cannot read spend requests",
                crate::spend_policy::ENV_POLICY
            ))
        })?;
        let admitted = policy.round1(request, vault, now).map_err(|r| CustodyError::Refused(r.0))?;
        let (sighash, alphas) = (admitted.sighash, admitted.alphas.clone());
        Ok(self.open(request_id, sighash, alphas, Some(admitted), now, rng))
    }

    /// Round two of a spend request: each package must be over the sighash
    /// this custodian computed; then the caps are checked again, the outflow
    /// is recorded (fsync), and only then are the shares released.
    pub fn spend_round2(
        &mut self,
        request_id: u64,
        packages: &[frost_core::SigningPackage<crate::ceremony::Zcash>],
        now: u64,
    ) -> Result<Vec<frost_core::round2::SignatureShare<crate::ceremony::Zcash>>, CustodyError> {
        self.spend_round2_inner(request_id, packages, now).map_err(|e| logged("two", e))
    }

    fn spend_round2_inner(
        &mut self,
        request_id: u64,
        packages: &[frost_core::SigningPackage<crate::ceremony::Zcash>],
        now: u64,
    ) -> Result<Vec<frost_core::round2::SignatureShare<crate::ceremony::Zcash>>, CustodyError> {
        let mut req = self
            .live
            .remove(&request_id)
            .ok_or(CustodyError::NoSuchRequest)?;
        let Some(admitted) = req.spend.take() else {
            return Err(CustodyError::WrongRound);
        };
        if packages.len() != req.sessions.len() {
            return Err(CustodyError::ShapeMismatch);
        }
        if packages
            .iter()
            .any(|p| p.message().as_slice() != req.sighash.as_slice())
        {
            return Err(CustodyError::WrongMessage);
        }
        // Who signs: the same set in every package, this share among them.
        // A share that is not chosen records nothing and uses up no
        // approval (review L5); an exit is signed by every share (H2).
        let signers: std::collections::BTreeSet<Identifier> =
            packages.first().map(|p| p.signing_commitments().keys().copied().collect()).unwrap_or_default();
        if packages.iter().any(|p| p.signing_commitments().keys().copied().collect::<std::collections::BTreeSet<_>>() != signers) {
            return Err(CustodyError::ShapeMismatch);
        }
        if !signers.contains(&self.id()) {
            return Err(CustodyError::Refused(
                "zyn-custodian: refused spend round two: this share is not among the signers it names; nothing is recorded".into(),
            ));
        }
        let all: std::collections::BTreeSet<Identifier> = self.keys.public_package.verifying_shares().keys().copied().collect();
        let all_sign = signers == all;
        let policy = self
            .policy
            .as_mut()
            .ok_or_else(|| CustodyError::Refused("no spend policy".into()))?;
        policy.round2_signed(&admitted, now, all_sign).map_err(|r| CustodyError::Refused(r.0))?;
        let mut shares = Vec::with_capacity(packages.len());
        for (i, package) in packages.iter().enumerate() {
            let session = req.sessions[i].take().ok_or(CustodyError::NoSuchRequest)?;
            shares.push(sign_share(session, &self.keys, package, req.alphas[i])?);
        }
        Ok(shares)
    }

    pub fn id(&self) -> Identifier {
        // The identifier is fixed at the ceremony and stored with the share.
        *self.keys.key_package.identifier()
    }

    /// Which vault this share is of (`custody_auth::vault_id`).
    pub fn vault_id(&self) -> [u8; 32] {
        crate::custody_auth::vault_id(&self.keys.public_package)
    }

    /// Round one: commit to one nonce per action. Refuses a live request id.
    pub fn round1<R: rand_core::RngCore + rand_core::CryptoRng>(
        &mut self,
        request_id: u64,
        sighash: [u8; 32],
        alphas: Vec<Randomizer<PallasBlake2b512>>,
        now: u64,
        rng: &mut R,
    ) -> Result<Vec<frost_core::round1::SigningCommitments<crate::ceremony::Zcash>>, CustodyError>
    {
        if self.blind == Blind::Refuse {
            eprintln!("zyn-custodian: refused a blind request: {}", BLIND_REFUSED);
            return Err(CustodyError::Refused(BLIND_REFUSED.into()));
        }
        self.can_open(request_id, now)?;
        if self.policy.is_some() {
            eprintln!(
                "zyn-custodian: signing a blind request (a bare sighash this custodian cannot read) — \
                 set {}=refuse once the coordinator sends spend requests",
                crate::spend_policy::ENV_BLIND
            );
        }
        Ok(self.open(request_id, sighash, alphas, None, now, rng))
    }

    /// Round two: sign each action's package with the nonce it committed to,
    /// under that action's randomizer. Consumes the request.
    pub fn round2(
        &mut self,
        request_id: u64,
        packages: &[frost_core::SigningPackage<crate::ceremony::Zcash>],
    ) -> Result<Vec<frost_core::round2::SignatureShare<crate::ceremony::Zcash>>, CustodyError> {
        let mut req = self
            .live
            .remove(&request_id)
            .ok_or(CustodyError::NoSuchRequest)?;
        if req.spend.is_some() {
            // Opened as a spend request: releasing it here would skip the
            // record, and the caps with it.
            return Err(logged("two (blind)", CustodyError::WrongRound));
        }
        if self.blind == Blind::Refuse {
            return Err(CustodyError::Refused(BLIND_REFUSED.into()));
        }
        if packages.len() != req.sessions.len() {
            return Err(CustodyError::ShapeMismatch);
        }
        if packages
            .iter()
            .any(|p| p.message().as_slice() != req.sighash.as_slice())
        {
            return Err(CustodyError::WrongMessage);
        }
        let mut shares = Vec::with_capacity(packages.len());
        for (i, package) in packages.iter().enumerate() {
            let session = req.sessions[i].take().ok_or(CustodyError::NoSuchRequest)?;
            shares.push(sign_share(session, &self.keys, package, req.alphas[i])?);
        }
        Ok(shares)
    }

    /// Forget requests whose round two never came. Their nonces are released
    /// unused; the coordinator retries with fresh ones.
    pub fn drop_expired(&mut self, now: u64) {
        self.live
            .retain(|_, r| now.saturating_sub(r.opened_at) < REQUEST_TTL_SECS);
    }

    pub fn open_requests(&self) -> usize {
        self.live.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ceremony::Ceremony;
    use crate::signing::orchard::params_for;
    use crate::signing::{LocalQuorum, Quorum};

    fn alpha(n: u8) -> Randomizer<PallasBlake2b512> {
        let mut b = [0u8; 32];
        b[0] = n;
        Randomizer::deserialize(&b).unwrap()
    }

    fn vault(t: u16, n: u16) -> Vec<VaultKeys> {
        Ceremony::new(t, n)
            .unwrap()
            .run(&mut rand::rngs::OsRng)
            .unwrap()
            .into_iter()
            .map(|(_, k)| k)
            .collect()
    }

    /// Driving the two rounds across (in-process) participants produces, for
    /// each action, a signature Orchard would accept under that action's
    /// randomized key — the same thing the in-process path produces, reached
    /// without any one participant seeing another's share.
    #[test]
    fn a_distributed_round_trip_signs_every_action() {
        let keys = vault(2, 3);
        let group = keys[0].public_package.verifying_key();
        let public = keys[0].public_package.clone();
        let mut q = LocalQuorum::new(keys.clone());
        let sighash = [0x42u8; 32];
        let alphas = [alpha(11), alpha(12)];

        let r1 = q.round1(1, sighash, &alphas, 0);
        assert!(r1.len() >= 2, "at least a threshold committed");
        let chosen: Vec<_> = r1.keys().take(2).copied().collect();
        let packages: Vec<_> = (0..alphas.len())
            .map(|i| {
                let commits = chosen.iter().map(|id| (*id, r1[id][i])).collect();
                frost_core::SigningPackage::new(commits, &sighash)
            })
            .collect();
        let r2 = q.round2(1, &chosen, &packages);
        assert_eq!(r2.len(), 2, "the chosen two each signed");

        for (i, a) in alphas.iter().enumerate() {
            let shares = chosen.iter().map(|id| (*id, r2[id][i].clone())).collect();
            let params = params_for(&group, *a);
            let sig = crate::signing::orchard::aggregate(&packages[i], &shares, &public, &params)
                .unwrap();
            assert!(
                params
                    .randomized_verifying_key()
                    .verify(&sighash, &sig)
                    .is_ok(),
                "action {} did not verify",
                i
            );
        }
    }

    #[test]
    fn a_nonce_is_committed_once_and_signed_once() {
        let mut p = Participant::new(vault(2, 2).remove(0));
        let sighash = [1u8; 32];
        let alphas = vec![alpha(5)];
        p.round1(7, sighash, alphas.clone(), 0, &mut rand::rngs::OsRng)
            .unwrap();
        // A second round one for the same request would re-commit the nonce.
        assert_eq!(
            p.round1(7, sighash, alphas, 0, &mut rand::rngs::OsRng)
                .unwrap_err(),
            CustodyError::AlreadyOpen
        );
        assert_eq!(p.open_requests(), 1);
        // Round two for a request that was never opened is refused.
        let pkg = {
            // any well-formed package for the shape check to pass first? shape
            // is checked after lookup, so an unknown id fails at lookup.
            Vec::new()
        };
        assert_eq!(
            p.round2(999, &pkg).unwrap_err(),
            CustodyError::NoSuchRequest
        );
    }

    #[test]
    fn an_abandoned_request_releases_its_nonces() {
        let mut p = Participant::new(vault(2, 2).remove(0));
        p.round1(1, [0u8; 32], vec![alpha(1)], 0, &mut rand::rngs::OsRng)
            .unwrap();
        assert_eq!(p.open_requests(), 1);
        // A round one far past the TTL clears the stale one first.
        p.round1(
            2,
            [0u8; 32],
            vec![alpha(2)],
            REQUEST_TTL_SECS + 1,
            &mut rand::rngs::OsRng,
        )
        .unwrap();
        assert_eq!(p.open_requests(), 1, "the abandoned request was dropped");
    }

    #[test]
    fn a_quorum_one_short_produces_no_usable_package() {
        // Only one of two required participants answers round one.
        let keys = vault(2, 3);
        let mut solo = LocalQuorum::new(vec![keys[0].clone()]);
        let r1 = solo.round1(1, [9u8; 32], &[alpha(1)], 0);
        assert_eq!(r1.len(), 1, "one commitment is below the threshold of two");
    }
}

/// The same discipline for Solana's ed25519 vault, which is simpler: one
/// message, one signature, and no re-randomization — so one nonce per request
/// rather than one per action.
pub mod solana {
    use std::collections::BTreeMap;

    use crate::ceremony::{IdentifierFor, Solana, ThresholdKeys};
    use crate::signing::Session;

    use super::{CustodyError, MAX_OPEN_REQUESTS, REQUEST_TTL_SECS};
    use crate::spend_policy::{Blind, BLIND_REFUSED};

    /// What a policy decided a request may be signed as (CU-1, the treasury
    /// and other message signers): the exact message, computed by the
    /// policy, and whatever it needs to record it.
    #[derive(Debug)]
    pub struct Admission {
        pub message: Vec<u8>,
        pub note: Vec<u8>,
    }

    /// A policy over requests whose message the custodian computes itself.
    /// Implemented where the message's meaning is known (the treasury's in
    /// `zynzapd::treasury_policy`).
    pub trait MessagePolicy: Send {
        /// Decode the request, compute the message, decide. Records nothing.
        fn admit(&mut self, request: &[u8], now: u64) -> Result<Admission, String>;
        /// Before the share is released: check again and record. `Ok` releases.
        fn record(&mut self, admission: &Admission, now: u64) -> Result<(), String>;
    }

    pub type Id = IdentifierFor<Solana>;
    pub type Keys = ThresholdKeys<Solana>;

    struct Live {
        message: Vec<u8>,
        session: Option<Session<Solana>>,
        opened_at: u64,
        /// Set when a policy admitted the request; recorded before release.
        admission: Option<Admission>,
    }

    /// One Solana share, and the requests it has open.
    pub struct Participant {
        keys: Keys,
        live: BTreeMap<u64, Live>,
        policy: Option<Box<dyn MessagePolicy>>,
        blind: Blind,
    }

    impl Participant {
        pub fn new(keys: Keys) -> Participant {
            Participant::with_policy(keys, None, Blind::Allow)
        }

        /// A share judged by `policy`, with opaque messages served or not.
        pub fn with_policy(keys: Keys, policy: Option<Box<dyn MessagePolicy>>, blind: Blind) -> Participant {
            Participant {
                keys,
                live: BTreeMap::new(),
                policy,
                blind,
            }
        }

        pub fn has_policy(&self) -> bool {
            self.policy.is_some()
        }

        /// Round one of a request the policy reads: it computes the message
        /// to sign, and nothing else is signed for this request.
        pub fn policy_round1<R: rand_core::RngCore + rand_core::CryptoRng>(
            &mut self,
            request_id: u64,
            request: &[u8],
            now: u64,
            rng: &mut R,
        ) -> Result<frost_core::round1::SigningCommitments<Solana>, CustodyError> {
            self.drop_expired(now);
            if self.live.contains_key(&request_id) {
                return Err(CustodyError::AlreadyOpen);
            }
            if self.live.len() >= MAX_OPEN_REQUESTS {
                return Err(CustodyError::TooManyOpen);
            }
            let policy = self
                .policy
                .as_mut()
                .ok_or_else(|| CustodyError::Refused("this custodian has no policy for this share; it cannot read requests".into()))?;
            let admission = policy.admit(request, now).map_err(CustodyError::Refused)?;
            let s = Session::begin(self.id(), &self.keys, rng);
            let commitments = s.commitments();
            self.live.insert(
                request_id,
                Live { message: admission.message.clone(), session: Some(s), opened_at: now, admission: Some(admission) },
            );
            Ok(commitments)
        }

        pub fn id(&self) -> Id {
            *self.keys.key_package.identifier()
        }

        pub fn vault_id(&self) -> [u8; 32] {
            crate::custody_auth::vault_id(&self.keys.public_package)
        }

        /// Round one: commit to a nonce for this message.
        pub fn round1<R: rand_core::RngCore + rand_core::CryptoRng>(
            &mut self,
            request_id: u64,
            message: Vec<u8>,
            now: u64,
            rng: &mut R,
        ) -> Result<frost_core::round1::SigningCommitments<Solana>, CustodyError> {
            if self.blind == Blind::Refuse {
                eprintln!("zyn-custodian: refused a blind request: {}", BLIND_REFUSED);
                return Err(CustodyError::Refused(BLIND_REFUSED.into()));
            }
            self.drop_expired(now);
            if self.live.contains_key(&request_id) {
                return Err(CustodyError::AlreadyOpen);
            }
            if self.live.len() >= MAX_OPEN_REQUESTS {
                return Err(CustodyError::TooManyOpen);
            }
            let s = Session::begin(self.id(), &self.keys, rng);
            let commitments = s.commitments();
            self.live.insert(
                request_id,
                Live {
                    message,
                    session: Some(s),
                    opened_at: now,
                    admission: None,
                },
            );
            Ok(commitments)
        }

        /// Round two: release the share and consume the nonce.
        pub fn round2(
            &mut self,
            request_id: u64,
            package: &frost_core::SigningPackage<Solana>,
        ) -> Result<frost_core::round2::SignatureShare<Solana>, CustodyError> {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            self.round2_at(request_id, package, now)
        }

        /// [`Self::round2`] at a given time (the policy's clock).
        pub fn round2_at(
            &mut self,
            request_id: u64,
            package: &frost_core::SigningPackage<Solana>,
            now: u64,
        ) -> Result<frost_core::round2::SignatureShare<Solana>, CustodyError> {
            let mut req = self
                .live
                .remove(&request_id)
                .ok_or(CustodyError::NoSuchRequest)?;
            if package.message().as_slice() != req.message.as_slice() {
                return Err(CustodyError::WrongMessage);
            }
            if let Some(a) = &req.admission {
                let p = self.policy.as_mut().ok_or_else(|| CustodyError::Refused("no policy".into()))?;
                p.record(a, now).map_err(CustodyError::Refused)?;
            } else if self.blind == Blind::Refuse {
                return Err(CustodyError::Refused(BLIND_REFUSED.into()));
            }
            let session = req.session.take().ok_or(CustodyError::NoSuchRequest)?;
            Ok(session.sign(&self.keys, package)?)
        }

        pub fn drop_expired(&mut self, now: u64) {
            self.live
                .retain(|_, r| now.saturating_sub(r.opened_at) < REQUEST_TTL_SECS);
        }

        pub fn open_requests(&self) -> usize {
            self.live.len()
        }
    }
}
