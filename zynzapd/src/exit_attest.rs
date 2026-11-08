//! Exit attestations, the ledger side (CU-1 round 2): what a replica signs
//! about the exits its verified state owes, where it publishes that, and how a
//! coordinator gathers attestations and names the exits it pays.
//!
//! The format and the custodian's checks are `zyn_custody::exit_evidence`.
//! This module turns the object ledger's `PendingExit`s into leaves, keeps the
//! file paths in one place, and filters what the exit settler may pay to what
//! the replicas attest, so a payment never reaches a custodian that would
//! refuse it.

use std::path::Path;

use objectvm::PendingExit;
use zyn_custody::exit_evidence::{commitment, leaf, Attested, Claim, Leaves, Trust};
use zyn_custody::spend_policy::To;

use crate::object_exit::{Payable, Reveal};
use crate::settle::ZcashDestination;

/// Zatoshi in the object ledger's fixed-point amounts.
pub const ZAT: i128 = objectvm::curve::ZAT;

/// One leaf per unpaid, payable exit of `asset`, by index.
pub fn leaves(chain: u32, exits: &[PendingExit], asset: &[u8; 32]) -> Vec<[u8; 32]> {
    exits
        .iter()
        .enumerate()
        .filter(|(_, e)| e.paid_by.is_none() && e.asset == *asset && e.amount.0 > 0 && e.amount.0 % ZAT == 0)
        .filter_map(|(i, e)| {
            let zat = u64::try_from(e.amount.0 / ZAT).ok()?;
            Some(leaf(chain, u32::try_from(i).ok()?, zat, &e.destination))
        })
        .collect()
}

/// Where a replica publishes its attestation: public, one file per key.
pub fn attest_rel(chain: u32, key: &[u8; 32]) -> String {
    format!("chain-{chain}/attest/{}.bin", crate::standby::hex(key))
}

/// Where a replica publishes the leaves its attestation's root commits to.
pub fn leaves_rel(chain: u32, key: &[u8; 32]) -> String {
    format!("chain-{chain}/attest/{}.leaves", crate::standby::hex(key))
}

/// The local file a replica writes beside its verified copy.
pub fn local_path(dir: &Path, chain: u32) -> std::path::PathBuf {
    dir.join(format!("chain-{chain}.exits.att"))
}

/// The local leaves file beside it (what a custodian reads with
/// `ZYN_CUSTODY_ATTESTATIONS`, as `<file>.leaves`).
pub fn local_leaves_path(dir: &Path, chain: u32) -> std::path::PathBuf {
    local_path(dir, chain).with_extension("leaves")
}

pub fn to_of(d: &ZcashDestination) -> To {
    match d {
        ZcashDestination::Transparent(a) => To::Transparent(zyn_custody::spend_request::script_bytes(a)),
        ZcashDestination::Shielded(a) => To::Shielded(a.to_raw_address_bytes()),
    }
}

/// Fetch every trusted replica's attestation and leaves from the mirrors
/// (each key's files from each mirror; the custodian keeps every fresh one),
/// plus the local files named. Bounded: an attestation is fixed-size, a
/// leaves file at most `MAX_LEAVES` leaves.
pub fn gather(agent: &ureq::Agent, mirrors: &[String], chain: u32, trust: &Trust) -> (Vec<Vec<u8>>, Vec<Leaves>) {
    let get = |url: &str, max: usize| -> Option<Vec<u8>> {
        let r = agent.get(url).call().ok()?;
        let mut b = Vec::new();
        std::io::Read::read_to_end(&mut r.into_reader().take(max as u64 + 1), &mut b).ok()?;
        (b.len() <= max).then_some(b)
    };
    let mut atts = Vec::new();
    let mut leaves = Vec::new();
    for key in &trust.keys {
        for m in mirrors {
            let base = m.trim_end_matches('/');
            if let Some(b) = get(&format!("{base}/{}", attest_rel(chain, key)), zyn_custody::exit_evidence::ATTEST_LEN) {
                atts.push(b);
            }
            if let Some(l) = get(&format!("{base}/{}", leaves_rel(chain, key)), zyn_custody::exit_evidence::MAX_LEAVES * 32).and_then(|b| Leaves::decode(&b).ok()) {
                leaves.push(l);
            }
        }
    }
    for p in &trust.local {
        if let Ok(b) = std::fs::read(p) {
            atts.push(b);
        }
        if let Some(l) = std::fs::read(p.with_extension("leaves")).ok().and_then(|b| Leaves::decode(&b).ok()) {
            leaves.push(l);
        }
    }
    (atts, leaves)
}

/// The claim for one payable exit: its gross amount and the salt of the
/// reveal that opens its destination.
pub fn claim(p: &Payable, exits: &[PendingExit], reveals: &[Reveal]) -> Option<Claim> {
    let e = exits.get(p.index as usize)?;
    let r = reveals
        .iter()
        .find(|r| r.address == p.to && crate::settle::zcash_commitment(&r.address, &r.salt) == e.destination)?;
    Some(Claim { index: p.index, amount: p.zatoshi, salt: r.salt, to: to_of(&r.address) })
}

/// The payable exits the trusted replicas attest, in order. One they do not
/// (not anchored yet, a replica behind) waits: a custodian would refuse it.
pub fn attested_only(chain: u32, ready: Vec<Payable>, exits: &[PendingExit], reveals: &[Reveal], attested: &Attested) -> Vec<Payable> {
    ready
        .into_iter()
        .filter(|p| {
            claim(p, exits, reveals)
                .and_then(|c| commitment(&c.to, &c.salt).map(|d| leaf(chain, c.index, c.amount, &d)))
                .is_some_and(|l| attested.attests(&l))
        })
        .collect()
}

use std::io::Read as _;

#[cfg(test)]
mod tests {
    use super::*;
    use zcash_transparent::address::TransparentAddress;

    #[test]
    fn the_custody_commitment_is_the_ledgers() {
        for d in [
            ZcashDestination::Transparent(TransparentAddress::PublicKeyHash([4; 20])),
            ZcashDestination::Transparent(TransparentAddress::ScriptHash([5; 20])),
        ] {
            let salt = [9u8; 32];
            assert_eq!(commitment(&to_of(&d), &salt), Some(crate::settle::zcash_commitment(&d, &salt)));
        }
        let fvk = orchard::keys::FullViewingKey::from(&orchard::keys::SpendingKey::from_bytes([3; 32]).unwrap());
        let d = ZcashDestination::Shielded(fvk.address_at(0u32, orchard::keys::Scope::External));
        assert_eq!(commitment(&to_of(&d), &[1; 32]), Some(crate::settle::zcash_commitment(&d, &[1; 32])));
    }

    #[test]
    fn only_unpaid_whole_zatoshi_exits_of_the_asset_are_leaves() {
        let asset = [7u8; 32];
        let e = |amount: i128, paid: bool, a: [u8; 32]| PendingExit {
            asset: a,
            amount: zyn_vm::fixed::Fixed(amount),
            destination: [1; 32],
            since_epoch: 1,
            paid_by: paid.then_some([2; 32]),
        };
        let exits = vec![e(5 * ZAT, false, asset), e(5 * ZAT, true, asset), e(5 * ZAT + 1, false, asset), e(5 * ZAT, false, [8; 32]), e(0, false, asset)];
        assert_eq!(leaves(212, &exits, &asset), vec![leaf(212, 0, 5, &[1; 32])]);
    }
}

/// Where a coordinator gets attestations: the trusted keys (the same
/// `ZYN_CUSTODY_REPLICA_KEYS` the custodians hold) and the mirrors the
/// replicas publish to.
pub struct Source {
    pub chain: u32,
    pub trust: Trust,
    pub mirrors: Vec<String>,
    agent: ureq::Agent,
}

impl Source {
    pub fn new(chain: u32, trust: Trust, mirrors: Vec<String>) -> Source {
        let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(15)).build();
        Source { chain, trust, mirrors, agent }
    }

    /// From the environment: `ZYN_CUSTODY_REPLICA_KEYS` (and the quorum and
    /// age settings) and `ZYN_DA_MIRRORS`. `None` when no key is set.
    pub fn from_env(chain: u32) -> Result<Option<Source>, String> {
        let trust = Trust::from_lookup(&|k| std::env::var(k).ok(), chain == zyn_custody::spend_policy::MAINNET_CHAIN)?;
        if trust.keys.is_empty() && trust.local.is_empty() {
            return Ok(None);
        }
        let mirrors = crate::publish::parse_mirrors(&std::env::var("ZYN_DA_MIRRORS").unwrap_or_default()).into_iter().map(|m| m.url).collect();
        Ok(Some(Source::new(chain, trust, mirrors)))
    }

    /// Every attestation found, and what they attest now (with the leaves
    /// that match their roots, for proofs).
    pub fn now(&self, now: u64) -> (Vec<Vec<u8>>, Attested) {
        let (raw, leaves) = gather(&self.agent, &self.mirrors, self.chain, &self.trust);
        // Local files are read by the custodians themselves; carry only what
        // came off the mirrors, deduplicated.
        let mut carried: Vec<Vec<u8>> = Vec::new();
        for r in raw {
            if !carried.contains(&r) {
                carried.push(r);
            }
        }
        let mut attested = self.trust.admit(self.chain, &carried, now);
        for l in leaves {
            attested = attested.knowing(l);
        }
        (carried, attested)
    }
}
