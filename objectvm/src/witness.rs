//! Witnessed notes: payments between people with no connection.
//!
//! A note locked to a **witness** can be spent offline. The witness is a key,
//! or `k` of `n` keys (three phones at a shop, say), that refuses to
//! countersign one nullifier twice. A recipient accepts only a spend the
//! witness quorum has countersigned, so two recipients who never meet cannot
//! both be paid with one note. The queued intents settle when anyone gets a
//! connection, and the sequencer applies them like any other.
//!
//! The rules, in `docs/superpowers/specs/2026-11-08-witnessed-notes-design.md`:
//!
//! - `WitnessBond`: an operator bonds a witness set in one asset.
//! - `Lock`: the owner encumbers notes to the witness until an epoch. Each
//!   note declares the one nullifier it can be spent under. Nothing moves.
//! - `Unlock`: after that epoch, the owner alone.
//! - `WitnessedSpend`: spends locked notes under a quorum certificate.
//!   Every output stays locked to the same witness.
//! - `ClaimEquivocation`: two certificates over one nullifier and two
//!   different spends prove a witness key signed twice. A claim made in the
//!   bond's term is recorded and posts a deposit; the bond is then forfeit.
//!   After the term each claimant settles its own claim with the same op,
//!   pro rata against totals kept as claims arrived (one claim per op, S5).
//! - `CloseBond`: anyone, once the collection window after the term has
//!   passed, burns what is left of a forfeit bond. The last claim settled
//!   closes it too.
//! - `ReleaseBond`: after the bond's term, the operator takes it back, unless
//!   a claim was recorded against it: then it is forfeit.
//!
//! # What a witness learns
//!
//! Nullifiers and a digest. A countersignature covers
//! `H(domain ‖ chain ‖ witness ‖ nullifiers ‖ body digest)`, never the
//! intent, so the witness sees no amount, owner or recipient: every note
//! commitment in the body carries a nonce, which makes the digest hiding.
//! That is also why the certificate travels inside the intent and is checked
//! here, rather than being an S14 credential: an S14 credential signs the
//! whole intent, which the witness would have to see.

use std::collections::BTreeMap;

use zyn_vm::commit::{merkle_proof, merkle_root, verify_proof, Encoder, Hash, ProofStep};
use zyn_vm::derive::Address;
use zyn_vm::object::{commitment, Note, ObjectError};
use zyn_vm::program::ProgramId;
use zyn_vm::read::Decoder;
use zyn_vm::spec::AccountId;
use zyn_vm::Fixed;

use crate::{wire, ObjectVm, Op, Output, Receipt};

/// The most keys a witness set may have. Bounds the signature checks one
/// intent can cost.
pub const MAX_WITNESS_KEYS: usize = 7;

/// Epochs a bond outlives every lock under it, during which a recipient can
/// still claim. About a day at 10-second epochs.
pub const CLAIM_WINDOW: u64 = 8_640;

/// The seals whose lock set the VM keeps for proofs: every epoch divisible by
/// this. About an hour at 10-second epochs.
pub const SNAPSHOT_EVERY: u64 = 360;

/// How many snapshot roots the VM keeps, newest last. About a week.
pub const RECENT_SNAPSHOTS: usize = 168;

/// The longest a lock may run, from the epoch it is made. About 28 days.
pub const MAX_LOCK_EPOCHS: u64 = 241_920;

/// A claim's deposit, in basis points of what it asks: posted when the claim
/// is recorded, paid back with the award only if the claim is paid in full,
/// burned otherwise. What makes a claim the witness operator files against
/// its own bond to dilute a victim cost it money (see [`claim_share`]). A user
/// decision; 10% by default.
pub const CLAIM_DEPOSIT_BPS: u32 = 1_000;

/// The deposit a claim asking `want` posts: [`CLAIM_DEPOSIT_BPS`] of it,
/// rounded up, so any claim posts something.
pub fn claim_deposit(want: Fixed) -> Option<Fixed> {
    zyn_vm::fixed::mul_div_ceil(want.0, CLAIM_DEPOSIT_BPS as i128, 10_000).map(Fixed)
}

/// The most nullifiers one claim names: a body's inputs are at most `max_io`,
/// which no chain sets above this.
pub const MAX_CLAIM_NULLIFIERS: usize = 1024;

/// The index of the witness section in `sections()`, when there is one. The
/// market leaf sits at 7 whenever this does, empty or not.
pub const SECTION_WITNESS: usize = 8;

fn named(name: &[u8]) -> ProgramId {
    let mut e = Encoder::new();
    e.bytes(b"zyn.program.named.v1").u32(name.len() as u32).bytes(name);
    ProgramId(e.leaf())
}

/// Bond a witness set, and release a bond.
pub fn bond_program() -> ProgramId {
    named(b"witness-bond")
}

/// Lock notes to a witness, and unlock them after expiry.
pub fn lock_program() -> ProgramId {
    named(b"witness-lock")
}

/// Spend locked notes under a witness certificate.
pub fn spend_program() -> ProgramId {
    named(b"witness-spend")
}

/// Claim against a witness bond with proof of a double countersignature.
pub fn claim_program() -> ProgramId {
    named(b"witness-claim")
}

/// A witness: `threshold` of `keys` must countersign.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WitnessSet {
    /// Ed25519 public keys, strictly ascending.
    pub keys: Vec<[u8; 32]>,
    pub threshold: u8,
}

impl WitnessSet {
    /// `H("objectvm.witness.set.v1" ‖ k ‖ n ‖ keys)`.
    pub fn id(&self) -> Hash {
        set_id(&self.keys, self.threshold)
    }

    /// Whether this set can be bonded: 1 to [`MAX_WITNESS_KEYS`] valid keys,
    /// sorted and distinct, and a threshold above half, so any two quorums
    /// share a key and one key's refusal is enough to stop a double spend.
    pub fn check(&self) -> Result<(), &'static str> {
        let n = self.keys.len();
        if n == 0 || n > MAX_WITNESS_KEYS {
            return Err("a witness has one to seven keys");
        }
        if self.keys.windows(2).any(|w| w[0] >= w[1]) {
            return Err("a witness's keys are sorted and distinct");
        }
        let k = self.threshold as usize;
        if k == 0 || k > n || 2 * k <= n {
            return Err("a witness's threshold is more than half its keys");
        }
        for key in &self.keys {
            match ed25519_dalek::VerifyingKey::from_bytes(key) {
                Ok(vk) if !vk.is_weak() => {}
                _ => return Err("a witness key is not a usable ed25519 key"),
            }
        }
        Ok(())
    }
}

pub fn set_id(keys: &[[u8; 32]], threshold: u8) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.set.v1").u8(threshold).u32(keys.len() as u32);
    for k in keys {
        e.bytes(k);
    }
    e.leaf()
}

/// What an operator has put up for a witness.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Bond {
    pub operator: AccountId,
    pub set: WitnessSet,
    /// Every lock under this witness is in this asset, so a claim is paid in
    /// what was lost and needs no price.
    pub asset: Address,
    pub remaining: Fixed,
    /// Last epoch a claim is accepted; release is after it.
    pub until_epoch: u64,
}

/// A note's encumbrance. The note stays in `live` and stays its owner's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Lock {
    pub owner: AccountId,
    pub witness: Hash,
    /// Last epoch the owner cannot unlock.
    pub expires_at_epoch: u64,
    /// The only nullifier this note may be spent under while locked.
    pub nullifier: Hash,
}

/// What a witnessed spend retired: under which witness, by which body, which
/// note, whose, and how much it held. A second certificate over the nullifier
/// is checked against this, and a claim on it is paid at most `amount`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Retired {
    pub witness: Hash,
    pub digest: Hash,
    pub amount: Fixed,
    pub commitment: Hash,
    pub owner: AccountId,
}

/// A claim recorded during a bond's term, under `claim_key(digest,
/// claimant)`. Nothing is paid until the term ends ([`ObjectVm`] settles
/// every claim on the bond at once), so the order claims arrive in decides
/// nothing.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Claim {
    pub witness: Hash,
    pub claimant: AccountId,
    /// What the claimed body paid the claimant, at most what its conflicting
    /// nullifiers held.
    pub want: Fixed,
    /// The body's nullifiers that another body retired under this witness.
    pub nullifiers: Vec<Hash>,
    /// What the claimant posted ([`claim_deposit`] of `want`).
    pub deposit: Fixed,
}

/// A forfeit bond's running totals (C-1, S5), kept as claims are recorded so
/// that each claim settles by its own op in O(1), never all at once.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Forfeit {
    /// What the bond held when its first claim was recorded. Nothing changes
    /// it after: top-ups and release are refused, and spends do not touch it.
    pub pot: Fixed,
    /// The sum of every recorded claim's `want`.
    pub demand: Fixed,
    /// Claims recorded and not yet settled, and the deposits they posted.
    pub open: u64,
    pub deposits_open: Fixed,
}

/// What a claim asking `want` is paid from a forfeit bond: all of it when the
/// claims together ask no more than the bond held, else `want × pot /
/// demand`, one multiplication and one division last, rounded down. So the
/// claims together are paid at most `pot`, in any order.
pub fn claim_share(f: &Forfeit, want: Fixed) -> Fixed {
    let (w, pot, demand) = (want.0.max(0), f.pot.0.max(0), f.demand.0.max(0));
    if demand <= pot {
        Fixed(w)
    } else {
        Fixed(zyn_vm::fixed::mul_div(w, pot, demand).unwrap_or(0))
    }
}

/// The last epoch a claim on a forfeit bond can be collected: a claim window
/// after the bond's term. After it, `CloseBond` burns the rest.
pub fn collect_until(b: &Bond) -> u64 {
    b.until_epoch.saturating_add(CLAIM_WINDOW)
}

/// The witness section at one snapshot seal, kept so the node can serve lock
/// proofs against a root its holders already have.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Snapshot {
    pub epoch: u64,
    pub root: Hash,
    pub sections: Vec<Hash>,
    pub locks: Vec<(Hash, Lock)>,
    pub bonds: Vec<(Hash, Bond)>,
    pub retired_root: Hash,
    pub claimed_root: Hash,
}

/// A created note that stays locked, with the nullifier its owner declared.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LockedOutput {
    pub output: Output,
    pub nullifier: Hash,
}

/// Everything a witnessed spend says except its certificate. Its digest is
/// what the witness countersigns.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Body {
    pub spender: AccountId,
    pub witness: Hash,
    pub inputs: Vec<(Hash, Hash)>,
    pub outputs: Vec<LockedOutput>,
}

/// One key's countersignature: its index in the set, and the signature.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cosig {
    pub index: u8,
    pub signature: [u8; 64],
}

impl Body {
    pub fn encode(&self, e: &mut Encoder) {
        e.bytes(&self.spender).bytes(&self.witness);
        wire::inputs(e, &self.inputs);
        e.u32(self.outputs.len() as u32);
        for o in &self.outputs {
            wire::output(e, &o.output);
            e.bytes(&o.nullifier);
        }
    }

    pub fn decode(d: &mut Decoder) -> Option<Body> {
        let spender = d.account().ok()?;
        let witness = d.hash().ok()?;
        let inputs = wire::read_inputs(d)?;
        let n = d.u32().ok()? as usize;
        let mut outputs = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            let output = wire::read_output(d)?;
            outputs.push(LockedOutput { output, nullifier: d.hash().ok()? });
        }
        Some(Body { spender, witness, inputs, outputs })
    }

    /// `H("objectvm.witness.body.v1" ‖ chain ‖ body)`.
    pub fn digest(&self, chain_id: u32) -> Hash {
        let mut e = Encoder::new();
        e.bytes(b"objectvm.witness.body.v1").u32(chain_id);
        self.encode(&mut e);
        e.leaf()
    }

    pub fn nullifiers(&self) -> Vec<Hash> {
        self.inputs.iter().map(|(_, n)| *n).collect()
    }
}

/// The 32 bytes every witness key signs.
pub fn cosign_message(chain_id: u32, witness: &Hash, nullifiers: &[Hash], digest: &Hash) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.cosign.v1")
        .u32(chain_id)
        .bytes(witness)
        .u32(nullifiers.len() as u32);
    for n in nullifiers {
        e.bytes(n);
    }
    e.bytes(digest);
    e.leaf()
}

pub fn encode_cert(e: &mut Encoder, cert: &[Cosig]) {
    e.u32(cert.len() as u32);
    for c in cert {
        e.u8(c.index).bytes(&c.signature);
    }
}

pub fn decode_cert(d: &mut Decoder) -> Option<Vec<Cosig>> {
    let n = d.u32().ok()? as usize;
    if n > MAX_WITNESS_KEYS {
        return None;
    }
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        v.push(Cosig { index: d.u8().ok()?, signature: d.array::<64>().ok()? });
    }
    Some(v)
}

/// Whether `cert` carries `threshold` distinct valid signatures from `set`
/// over `message`.
pub fn quorum(set: &WitnessSet, cert: &[Cosig], message: &Hash) -> Result<(), &'static str> {
    if cert.len() > set.keys.len() {
        return Err("more countersignatures than witness keys");
    }
    let mut seen = [false; MAX_WITNESS_KEYS];
    let mut good = 0usize;
    for c in cert {
        let i = c.index as usize;
        if i >= set.keys.len() {
            return Err("a countersignature names no witness key");
        }
        if seen[i] {
            return Err("one witness key countersigned twice in one certificate");
        }
        seen[i] = true;
        let Ok(vk) = ed25519_dalek::VerifyingKey::from_bytes(&set.keys[i]) else {
            return Err("a witness key is not a usable ed25519 key");
        };
        let sig = ed25519_dalek::Signature::from_bytes(&c.signature);
        if vk.verify_strict(message, &sig).is_err() {
            return Err("a countersignature does not verify");
        }
        good += 1;
    }
    if good < set.threshold as usize {
        return Err("too few witness countersignatures");
    }
    Ok(())
}

/// The witness state of the ledger.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Witnessed {
    pub bonds: BTreeMap<Hash, Bond>,
    pub locks: BTreeMap<Hash, Lock>,
    /// Nullifier → what retired it. Pruned when its witness's bond is released.
    pub retired: BTreeMap<Hash, Retired>,
    /// `H(digest ‖ claimant)` → a claim recorded in its bond's term, until
    /// the bond settles.
    pub claims: BTreeMap<Hash, Claim>,
    /// Witness → a forfeit bond's running totals, from its first claim until
    /// it closes.
    pub forfeits: BTreeMap<Hash, Forfeit>,
    pub snapshot: Option<Snapshot>,
    /// `(epoch, root)` of recent snapshot seals, oldest first.
    pub roots: Vec<(u64, Hash)>,
    /// Declared nullifier → its locked note. Derived from `locks`.
    declared: BTreeMap<Hash, Hash>,
}

pub fn lock_leaf(c: &Hash, l: &Lock) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.lock.v1")
        .bytes(c)
        .bytes(&l.owner)
        .bytes(&l.witness)
        .u64(l.expires_at_epoch)
        .bytes(&l.nullifier);
    e.leaf()
}

pub fn bond_leaf(id: &Hash, b: &Bond) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.bond.v1").bytes(id).bytes(&b.operator).u8(b.set.threshold).u32(b.set.keys.len() as u32);
    for k in &b.set.keys {
        e.bytes(k);
    }
    e.bytes(&b.asset).fixed(b.remaining).u64(b.until_epoch);
    e.leaf()
}

fn retired_leaf(n: &Hash, r: &Retired) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.retired.v2")
        .bytes(n)
        .bytes(&r.witness)
        .bytes(&r.digest)
        .fixed(r.amount)
        .bytes(&r.commitment)
        .bytes(&r.owner);
    e.leaf()
}

fn claim_leaf(k: &Hash, c: &Claim) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.claim-record.v1").bytes(k).bytes(&c.witness).bytes(&c.claimant).fixed(c.want).fixed(c.deposit).u32(c.nullifiers.len() as u32);
    for n in &c.nullifiers {
        e.bytes(n);
    }
    e.leaf()
}

fn forfeit_leaf(w: &Hash, f: &Forfeit) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.forfeit.v1").bytes(w).fixed(f.pot).fixed(f.demand).u64(f.open).fixed(f.deposits_open);
    e.leaf()
}

pub fn claim_key(digest: &Hash, claimant: &AccountId) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.claim.v1").bytes(digest).bytes(claimant);
    e.leaf()
}

/// The witness section's leaf, from its parts.
pub fn section_leaf(locks_root: &Hash, bonds_root: &Hash, retired_root: &Hash, claimed_root: &Hash) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.v1")
        .bytes(locks_root)
        .bytes(bonds_root)
        .bytes(retired_root)
        .bytes(claimed_root);
    e.leaf()
}

impl Witnessed {
    pub fn is_empty(&self) -> bool {
        self.bonds.is_empty()
            && self.locks.is_empty()
            && self.retired.is_empty()
            && self.claims.is_empty()
            && self.forfeits.is_empty()
            && self.snapshot.is_none()
            && self.roots.is_empty()
    }

    /// Whether there is anything the state root commits: bonds, locks, or
    /// their records. The proof cache (`snapshot`, `roots`) is not
    /// committed: it is a copy of sealed state and affects no transition,
    /// and committing it would move the root of a seal it was taken at (S7).
    pub fn has_state(&self) -> bool {
        !self.idle()
    }

    fn idle(&self) -> bool {
        self.bonds.is_empty() && self.locks.is_empty() && self.retired.is_empty() && self.claims.is_empty() && self.forfeits.is_empty()
    }

    /// The locked note that declared `n`, if any.
    pub fn declarer(&self, n: &Hash) -> Option<&Hash> {
        self.declared.get(n)
    }

    fn insert_lock(&mut self, c: Hash, l: Lock) {
        self.declared.insert(l.nullifier, c);
        self.locks.insert(c, l);
    }

    fn remove_lock(&mut self, c: &Hash) -> Option<Lock> {
        let l = self.locks.remove(c)?;
        self.declared.remove(&l.nullifier);
        Some(l)
    }

    fn lock_leaves(&self) -> Vec<Hash> {
        self.locks.iter().map(|(c, l)| lock_leaf(c, l)).collect()
    }

    fn bond_leaves(&self) -> Vec<Hash> {
        self.bonds.iter().map(|(i, b)| bond_leaf(i, b)).collect()
    }

    fn retired_root(&self) -> Hash {
        merkle_root(&self.retired.iter().map(|(n, r)| retired_leaf(n, r)).collect::<Vec<_>>())
    }

    /// The claims still to settle, then the forfeit bonds' totals.
    fn claimed_root(&self) -> Hash {
        let mut leaves: Vec<Hash> = self.claims.iter().map(|(k, c)| claim_leaf(k, c)).collect();
        leaves.extend(self.forfeits.iter().map(|(w, f)| forfeit_leaf(w, f)));
        merkle_root(&leaves)
    }

    pub fn leaf(&self) -> Hash {
        section_leaf(
            &merkle_root(&self.lock_leaves()),
            &merkle_root(&self.bond_leaves()),
            &self.retired_root(),
            &self.claimed_root(),
        )
    }

    /// What the bonds hold, per asset, for the conservation check: what is
    /// left in each bond and the deposits its open claims posted.
    pub fn bonded(&self, asset: &Address) -> Option<i128> {
        let mut t: i128 = 0;
        for (a, v) in self.held() {
            if &a == asset {
                t = t.checked_add(v)?;
            }
        }
        Some(t)
    }

    /// Every amount the witness state holds, with its asset: each bond's
    /// remainder and each forfeit bond's open deposits.
    pub fn held(&self) -> impl Iterator<Item = (Address, i128)> + '_ {
        let deposits = |(w, f): (&Hash, &Forfeit)| self.bonds.get(w).map(|b| (b.asset, f.deposits_open.0));
        self.bonds.values().map(|b| (b.asset, b.remaining.0)).chain(self.forfeits.iter().filter_map(deposits))
    }

    /// Whether a claim was recorded against `witness`: then its bond is
    /// forfeit.
    pub fn is_forfeit(&self, witness: &Hash) -> bool {
        self.forfeits.contains_key(witness)
    }

    /// At a seal whose root is `root`: keep the lock set if this is a
    /// snapshot epoch, and drop the cache once nothing else is left.
    pub(crate) fn at_seal(&mut self, epoch: u64, root: Hash, sections: &[Hash]) {
        if self.idle() {
            self.snapshot = None;
            self.roots.clear();
            return;
        }
        if epoch % SNAPSHOT_EVERY != 0 {
            return;
        }
        self.snapshot = Some(Snapshot {
            epoch,
            root,
            sections: sections.to_vec(),
            locks: self.locks.iter().map(|(c, l)| (*c, *l)).collect(),
            bonds: self.bonds.iter().map(|(i, b)| (*i, b.clone())).collect(),
            retired_root: self.retired_root(),
            claimed_root: self.claimed_root(),
        });
        self.roots.push((epoch, root));
        if self.roots.len() > RECENT_SNAPSHOTS {
            let drop = self.roots.len() - RECENT_SNAPSHOTS;
            self.roots.drain(..drop);
        }
    }

    pub fn encode(&self, e: &mut Encoder) {
        e.bytes(b"WITNESS2").u32(self.bonds.len() as u32);
        for (id, b) in &self.bonds {
            encode_bond(e, id, b);
        }
        e.u32(self.locks.len() as u32);
        for (c, l) in &self.locks {
            encode_lock(e, c, l);
        }
        e.u32(self.retired.len() as u32);
        for (n, r) in &self.retired {
            e.bytes(n).bytes(&r.witness).bytes(&r.digest).fixed(r.amount).bytes(&r.commitment).bytes(&r.owner);
        }
        e.u32(self.claims.len() as u32);
        for (k, c) in &self.claims {
            e.bytes(k).bytes(&c.witness).bytes(&c.claimant).fixed(c.want).fixed(c.deposit).u32(c.nullifiers.len() as u32);
            for n in &c.nullifiers {
                e.bytes(n);
            }
        }
        e.u32(self.forfeits.len() as u32);
        for (w, f) in &self.forfeits {
            e.bytes(w).fixed(f.pot).fixed(f.demand).u64(f.open).fixed(f.deposits_open);
        }
        match &self.snapshot {
            None => {
                e.u8(0);
            }
            Some(s) => {
                e.u8(1).u64(s.epoch).bytes(&s.root).u32(s.sections.len() as u32);
                for h in &s.sections {
                    e.bytes(h);
                }
                e.u32(s.locks.len() as u32);
                for (c, l) in &s.locks {
                    encode_lock(e, c, l);
                }
                e.u32(s.bonds.len() as u32);
                for (id, b) in &s.bonds {
                    encode_bond(e, id, b);
                }
                e.bytes(&s.retired_root).bytes(&s.claimed_root);
            }
        }
        e.u32(self.roots.len() as u32);
        for (ep, r) in &self.roots {
            e.u64(*ep).bytes(r);
        }
    }

    pub fn decode(d: &mut Decoder) -> Option<Witnessed> {
        if d.take_bytes(8).ok()? != b"WITNESS2" {
            return None;
        }
        let mut w = Witnessed::default();
        for _ in 0..d.u32().ok()? {
            let (id, b) = decode_bond(d)?;
            w.bonds.insert(id, b);
        }
        for _ in 0..d.u32().ok()? {
            let (c, l) = decode_lock(d)?;
            if w.declared.contains_key(&l.nullifier) {
                return None;
            }
            w.insert_lock(c, l);
        }
        for _ in 0..d.u32().ok()? {
            let n = d.hash().ok()?;
            let r = Retired { witness: d.hash().ok()?, digest: d.hash().ok()?, amount: d.fixed().ok()?, commitment: d.hash().ok()?, owner: d.account().ok()? };
            w.retired.insert(n, r);
        }
        for _ in 0..d.u32().ok()? {
            let k = d.hash().ok()?;
            let (witness, claimant, want, deposit) = (d.hash().ok()?, d.account().ok()?, d.fixed().ok()?, d.fixed().ok()?);
            let n = d.u32().ok()? as usize;
            if n > MAX_CLAIM_NULLIFIERS {
                return None;
            }
            let mut nullifiers = Vec::with_capacity(n);
            for _ in 0..n {
                nullifiers.push(d.hash().ok()?);
            }
            w.claims.insert(k, Claim { witness, claimant, want, nullifiers, deposit });
        }
        for _ in 0..d.u32().ok()? {
            let k = d.hash().ok()?;
            let f = Forfeit { pot: d.fixed().ok()?, demand: d.fixed().ok()?, open: d.u64().ok()?, deposits_open: d.fixed().ok()? };
            w.forfeits.insert(k, f);
        }
        w.snapshot = match d.u8().ok()? {
            0 => None,
            1 => {
                let epoch = d.u64().ok()?;
                let root = d.hash().ok()?;
                let mut sections = Vec::new();
                for _ in 0..d.u32().ok()? {
                    sections.push(d.hash().ok()?);
                    if sections.len() > 64 {
                        return None;
                    }
                }
                let mut locks = Vec::new();
                for _ in 0..d.u32().ok()? {
                    locks.push(decode_lock(d)?);
                }
                let mut bonds = Vec::new();
                for _ in 0..d.u32().ok()? {
                    bonds.push(decode_bond(d)?);
                }
                Some(Snapshot {
                    epoch,
                    root,
                    sections,
                    locks,
                    bonds,
                    retired_root: d.hash().ok()?,
                    claimed_root: d.hash().ok()?,
                })
            }
            _ => return None,
        };
        for _ in 0..d.u32().ok()? {
            w.roots.push((d.u64().ok()?, d.hash().ok()?));
        }
        Some(w)
    }
}

fn encode_lock(e: &mut Encoder, c: &Hash, l: &Lock) {
    e.bytes(c).bytes(&l.owner).bytes(&l.witness).u64(l.expires_at_epoch).bytes(&l.nullifier);
}

fn decode_lock(d: &mut Decoder) -> Option<(Hash, Lock)> {
    Some((
        d.hash().ok()?,
        Lock { owner: d.account().ok()?, witness: d.hash().ok()?, expires_at_epoch: d.u64().ok()?, nullifier: d.hash().ok()? },
    ))
}

fn encode_bond(e: &mut Encoder, id: &Hash, b: &Bond) {
    e.bytes(id).bytes(&b.operator).u8(b.set.threshold).u32(b.set.keys.len() as u32);
    for k in &b.set.keys {
        e.bytes(k);
    }
    e.bytes(&b.asset).fixed(b.remaining).u64(b.until_epoch);
}

fn decode_bond(d: &mut Decoder) -> Option<(Hash, Bond)> {
    let id = d.hash().ok()?;
    let operator = d.account().ok()?;
    let threshold = d.u8().ok()?;
    let n = d.u32().ok()? as usize;
    if n > MAX_WITNESS_KEYS {
        return None;
    }
    let mut keys = Vec::with_capacity(n);
    for _ in 0..n {
        keys.push(d.hash().ok()?);
    }
    Some((
        id,
        Bond { operator, set: WitnessSet { keys, threshold }, asset: d.hash().ok()?, remaining: d.fixed().ok()?, until_epoch: d.u64().ok()? },
    ))
}

/// The epoch from which a chain takes witnessed notes. `u64::MAX` is "not
/// yet": the live chains take them at an epoch the operator picks at
/// rollout. The devnet chains of [`crate::NEW_RULES_FROM_GENESIS`] have them
/// from genesis; every other chain id never, until a constant names it
/// (C-8). Before it, every witness op is refused (and the node's door does
/// not journal one, `ObjectVm::not_yet_active`), and nothing else changes,
/// so a replayed journal reaches the roots it always did.
pub const MAINNET_WITNESS_FROM: u64 = u64::MAX;
pub const TESTNET_WITNESS_FROM: u64 = u64::MAX;

pub fn witness_from(chain_id: u32) -> u64 {
    match chain_id {
        26460 => MAINNET_WITNESS_FROM,
        212 => TESTNET_WITNESS_FROM,
        c if crate::new_rules_from_genesis(c) => 0,
        _ => u64::MAX,
    }
}

impl ObjectVm {
    pub fn witness_active(&self) -> bool {
        self.epoch >= witness_from(self.chain_id) || crate::probe::forced(crate::probe::Gate::Witness)
    }

    /// The refusal for an intent that would consume a locked note other than
    /// by a witnessed spend, use a nullifier a locked note declared, or list
    /// a locked note. Checked once in `apply`, over the same inputs
    /// `Op::retired` publishes, so every op that consumes notes is covered.
    pub(crate) fn witness_guard(&self, intent: &Op) -> Option<&'static str> {
        if self.witness.locks.is_empty() {
            return None;
        }
        match intent {
            Op::WitnessedSpend { .. } => return None,
            Op::PlaceOffer { item, .. } | Op::List { item, .. } if self.witness.locks.contains_key(item) => {
                return Some("that note is locked to a witness");
            }
            _ => {}
        }
        for (c, n) in intent.consumed() {
            if self.witness.locks.contains_key(&c) {
                return Some("that note is locked to a witness");
            }
            if self.witness.declarer(&n).is_some_and(|x| x != &c) {
                return Some("that nullifier is declared by a locked note");
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_witness_bond(
        &mut self,
        operator: &AccountId,
        keys: &[[u8; 32]],
        threshold: u8,
        asset: &Address,
        amount: Fixed,
        until_epoch: u64,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Result<Receipt, &'static str> {
        let set = WitnessSet { keys: keys.to_vec(), threshold };
        set.check()?;
        if amount.0 <= 0 {
            return Err("a bond must be worth something");
        }
        if until_epoch <= self.epoch || until_epoch > self.epoch.saturating_add(MAX_LOCK_EPOCHS + CLAIM_WINDOW) {
            return Err("a bond runs from now to at most 28 days and a claim window ahead");
        }
        let id = set.id();
        if let Some(b) = self.witness.bonds.get(&id) {
            if &b.operator != operator {
                return Err("that witness is bonded by another operator");
            }
            // A top-up that moved the term would move the settlement with it,
            // and keep recorded claims from ever settling.
            if self.witness.is_forfeit(&id) {
                return Err("that witness has claims recorded against it; it can be topped up once they settle");
            }
            if &b.asset != asset {
                return Err("a bond is topped up in its own asset");
            }
            if until_epoch < b.until_epoch {
                return Err("a bond's term only grows");
            }
        }
        let plan = self.plan_funding(operator, inputs, change, &[(*asset, amount)])?;
        let remaining = match self.witness.bonds.get(&id) {
            Some(b) => Fixed(b.remaining.0.checked_add(amount.0).ok_or("bond overflow")?),
            None => amount,
        };
        self.apply_funding(operator, inputs, plan);
        self.witness.bonds.insert(id, Bond { operator: *operator, set, asset: *asset, remaining, until_epoch });
        Ok(Receipt::WitnessBonded { witness: id, bond: remaining })
    }

    /// After the term, a bond nobody proved an equivocation against goes back
    /// to its operator. One with a claim recorded against it is forfeit: its
    /// claims settle after the term and the rest is burned (`settle`), so it
    /// is never released.
    pub(crate) fn apply_release_bond(&mut self, operator: &AccountId, witness: &Hash, payout: &Output) -> Result<Receipt, &'static str> {
        let b = self.witness.bonds.get(witness).ok_or("no such witness bond")?;
        if &b.operator != operator {
            return Err("not this operator's bond");
        }
        if self.epoch <= b.until_epoch {
            return Err("a bond is released only after its term");
        }
        if self.witness.is_forfeit(witness) {
            return Err("that bond is forfeit: an equivocation was proven against it, so its claims are paid from it and the rest is burned");
        }
        let out = self.check_payout(payout, operator, &b.asset, b.remaining)?;
        self.witness.bonds.remove(witness);
        self.witness.retired.retain(|_, r| &r.witness != witness);
        self.create_note(out, payout.note);
        Ok(Receipt::BondReleased { witness: *witness })
    }

    /// Close a forfeit bond: what is left of it and the deposits of claims
    /// never settled are burned, and the bond and its records go. Run once
    /// per bond, by the last claim settled or by `CloseBond`.
    fn close_forfeit(&mut self, witness: &Hash) -> Result<Fixed, &'static str> {
        let b = self.witness.bonds.get(witness).ok_or("no such witness bond")?;
        let f = self.witness.forfeits.get(witness).ok_or("that bond is not forfeit")?;
        let (asset, burned) = (b.asset, b.remaining.0.checked_add(f.deposits_open.0).ok_or("overflow")?);
        if burned > 0 {
            self.burn(asset, Fixed(burned))?;
        }
        self.witness.bonds.remove(witness);
        self.witness.forfeits.remove(witness);
        self.witness.retired.retain(|_, r| &r.witness != witness);
        Ok(Fixed(burned))
    }

    /// `CloseBond`: anyone, after a forfeit bond's collection window, burns
    /// the rest. Claims not settled by then are not paid; their records
    /// stay and are refused.
    pub(crate) fn apply_close_bond(&mut self, witness: &Hash) -> Result<Receipt, &'static str> {
        let b = self.witness.bonds.get(witness).ok_or("no such witness bond")?;
        if !self.witness.is_forfeit(witness) {
            return Err("that bond is not forfeit; its operator releases it after its term");
        }
        if self.epoch <= collect_until(b) {
            return Err("a forfeit bond closes only after its claims' collection window");
        }
        let burned = self.close_forfeit(witness)?;
        Ok(Receipt::BondBurned { witness: *witness, burned })
    }

    pub(crate) fn apply_lock(&mut self, owner: &AccountId, witness: &Hash, expires_at_epoch: u64, notes: &[(Hash, Hash)]) -> Result<Receipt, &'static str> {
        let b = self.witness.bonds.get(witness).ok_or("no such witness bond")?;
        if notes.is_empty() || notes.len() as u32 > self.limits.max_io {
            return Err("lock between one and max_io notes");
        }
        if expires_at_epoch < self.epoch || expires_at_epoch > self.epoch.saturating_add(MAX_LOCK_EPOCHS) {
            return Err("a lock expires from now to at most 28 days ahead");
        }
        if expires_at_epoch.saturating_add(CLAIM_WINDOW) > b.until_epoch {
            return Err("a lock must expire a claim window before its witness's bond does");
        }
        let mut here: Vec<Hash> = Vec::new();
        for (c, n) in notes {
            let note = self.live.get(c).ok_or("no such live object")?;
            if &note.owner != owner {
                return Err("not the owner's note");
            }
            if note.asset != b.asset {
                return Err("a witness locks notes only in its bond's asset");
            }
            if self.witness.locks.contains_key(c) {
                return Err("that note is already locked");
            }
            if self.offers.contains_key(c) || self.market.listings.contains_key(c) {
                return Err("that object is listed");
            }
            if *n == [0u8; 32] || self.nullifiers.contains(n) || self.witness.declarer(n).is_some() || self.witness.retired.contains_key(n) {
                return Err("that nullifier is spent or declared");
            }
            if self.reserved_elsewhere(c, n) || self.market.listings.values().any(|l| &l.nullifier == n) {
                return Err("a listed item's nullifier retires only that item");
            }
            if here.contains(c) || here.contains(n) {
                return Err("the same note or nullifier twice in one lock");
            }
            here.push(*c);
            here.push(*n);
        }
        for (c, n) in notes {
            self.witness.insert_lock(*c, Lock { owner: *owner, witness: *witness, expires_at_epoch, nullifier: *n });
        }
        Ok(Receipt::Locked { witness: *witness, notes: notes.len() as u32 })
    }

    pub(crate) fn apply_unlock(&mut self, owner: &AccountId, notes: &[Hash]) -> Result<Receipt, &'static str> {
        if notes.is_empty() || notes.len() as u32 > self.limits.max_io {
            return Err("unlock between one and max_io notes");
        }
        for (i, c) in notes.iter().enumerate() {
            if notes[..i].contains(c) {
                return Err("the same note twice in one unlock");
            }
            let l = self.witness.locks.get(c).ok_or("that note is not locked")?;
            if &l.owner != owner {
                return Err("not the owner's lock");
            }
            if self.epoch <= l.expires_at_epoch {
                return Err("a lock is undone only after it expires");
            }
        }
        for c in notes {
            self.witness.remove_lock(c);
        }
        Ok(Receipt::Unlocked { notes: notes.len() as u32 })
    }

    /// The certificate, every rule [`check_shape`] holds a body to, and the
    /// rules that depend on the ledger: output commitments and nullifiers
    /// that are not already in use.
    fn check_body(&self, body: &Body, cert: &[Cosig], set: &WitnessSet, in_amount: i128, asset: &Address) -> Result<Vec<(Hash, Note)>, &'static str> {
        let created = check_shape(body, self.limits.max_io, in_amount, asset)?;
        let digest = body.digest(self.chain_id);
        quorum(set, cert, &cosign_message(self.chain_id, &body.witness, &body.nullifiers(), &digest))?;
        for ((c, _), o) in created.iter().zip(&body.outputs) {
            if self.live.contains_key(c) {
                return Err("output already exists");
            }
            let n = o.nullifier;
            if self.nullifiers.contains(&n) || self.witness.declarer(&n).is_some() || self.witness.retired.contains_key(&n) {
                return Err("an output's nullifier is spent or declared");
            }
        }
        Ok(created)
    }

    pub(crate) fn apply_witnessed_spend(&mut self, body: &Body, cert: &[Cosig]) -> Result<Receipt, &'static str> {
        let b = self.witness.bonds.get(&body.witness).ok_or("no such witness bond")?;
        if self.epoch > b.until_epoch.saturating_sub(CLAIM_WINDOW) {
            return Err("that witness's bond is in its claim window; unlock after expiry instead");
        }
        if body.inputs.is_empty() || body.inputs.len() as u32 > self.limits.max_io {
            return Err("a witnessed spend consumes between one and max_io notes");
        }
        let mut in_amount: i128 = 0;
        let mut expiry = u64::MAX;
        let mut amounts: Vec<Fixed> = Vec::with_capacity(body.inputs.len());
        for (i, (c, n)) in body.inputs.iter().enumerate() {
            if body.inputs[..i].iter().any(|(x, y)| x == c || y == n) {
                return Err("the same note or nullifier twice in one spend");
            }
            let l = self.witness.locks.get(c).ok_or("that note is not locked to a witness")?;
            if l.witness != body.witness {
                return Err("that note is locked to another witness");
            }
            if l.owner != body.spender {
                return Err("not the spender's note");
            }
            if &l.nullifier != n {
                return Err("a locked note is spent only under the nullifier it declared");
            }
            let note = self.live.get(c).ok_or("no such live object")?;
            if self.nullifiers.contains(n) {
                return Err("already spent");
            }
            in_amount = in_amount.checked_add(note.amount.0).ok_or("input overflow")?;
            amounts.push(note.amount);
            expiry = expiry.min(l.expires_at_epoch);
        }
        let asset = b.asset;
        let set = b.set.clone();
        let created = self.check_body(body, cert, &set, in_amount, &asset)?;
        let digest = body.digest(self.chain_id);

        for ((c, n), amount) in body.inputs.iter().zip(amounts) {
            self.witness.remove_lock(c);
            self.live.remove(c);
            self.nullifiers.insert(*n);
            self.witness.retired.insert(*n, Retired { witness: body.witness, digest, amount, commitment: *c, owner: body.spender });
        }
        let mut made = Vec::with_capacity(created.len());
        for ((c, note), o) in created.into_iter().zip(&body.outputs) {
            self.commitments.append(c);
            self.live.insert(c, note);
            self.witness.insert_lock(c, Lock { owner: note.owner, witness: body.witness, expires_at_epoch: expiry, nullifier: o.nullifier });
            made.push(c);
        }
        *self.accounts.entry(body.spender).or_insert(0) += 1;
        Ok(Receipt::WitnessSpent { spent: body.nullifiers(), created: made })
    }

    /// A claim against a bond (C-1). In the bond's term it is recorded, not
    /// paid: the body must be one the chain would have taken but for a
    /// nullifier another body retired (its certificate, [`check_shape`], and
    /// inputs that are this witness's notes), and `payout` must ask exactly
    /// what the body paid the claimant, capped at what the conflicting
    /// nullifiers held; the claim posts its deposit ([`claim_deposit`]) and the
    /// bond is forfeit. After the term every claim on the bond settles at once
    /// ([`claim_share`]), the rest of the bond is burned, and the same op, with
    /// no deposit, collects the claimant's award: then `payout` must be
    /// exactly the award, and it is paid.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_equivocation_claim(
        &mut self,
        claimant: &AccountId,
        body: &Body,
        cert: &[Cosig],
        payout: &Output,
        deposit_inputs: &[(Hash, Hash)],
        deposit_change: &[Output],
    ) -> Result<Receipt, &'static str> {
        let digest = body.digest(self.chain_id);
        let key = claim_key(&digest, claimant);
        let in_term = self.witness.bonds.get(&body.witness).is_some_and(|b| self.epoch <= b.until_epoch);
        if !in_term {
            if !deposit_inputs.is_empty() || !deposit_change.is_empty() {
                return Err("collecting an award posts no deposit");
            }
            return self.collect_award(claimant, &body.witness, &key, payout);
        }
        let b = self.witness.bonds.get(&body.witness).ok_or("no such witness bond")?;
        if claimant == &body.spender {
            return Err("the spender cannot claim on their own spend");
        }
        if body.inputs.is_empty() || body.inputs.len() as u32 > self.limits.max_io || body.outputs.len() as u32 > self.limits.max_io {
            return Err("a witnessed spend has between one and max_io notes each way");
        }
        quorum(&b.set, cert, &cosign_message(self.chain_id, &body.witness, &body.nullifiers(), &digest))?;
        // Every input is this witness's: a note still locked to it, or one a
        // witnessed spend retired. What each held is what the chain recorded,
        // never what the body says.
        let mut in_amount: i128 = 0;
        let mut lost: i128 = 0;
        let mut conflicting: Vec<Hash> = Vec::new();
        for (i, (c, n)) in body.inputs.iter().enumerate() {
            if body.inputs[..i].iter().any(|(x, y)| x == c || y == n) {
                return Err("the same note or nullifier twice in one spend");
            }
            let held = if let Some(r) = self.witness.retired.get(n).filter(|r| r.witness == body.witness) {
                if &r.commitment != c {
                    return Err("an input of that spend is not the note its nullifier retired");
                }
                if r.owner != body.spender {
                    return Err("not the spender's note");
                }
                if r.digest != digest {
                    lost = lost.checked_add(r.amount.0).ok_or("overflow")?;
                    conflicting.push(*n);
                }
                r.amount.0
            } else {
                let l = self.witness.locks.get(c).ok_or("an input of that spend is neither locked to this witness nor retired by it")?;
                if l.witness != body.witness || &l.nullifier != n {
                    return Err("an input of that spend is neither locked to this witness nor retired by it");
                }
                if l.owner != body.spender {
                    return Err("not the spender's note");
                }
                self.live.get(c).ok_or("no such live object")?.amount.0
            };
            in_amount = in_amount.checked_add(held).ok_or("input overflow")?;
        }
        if conflicting.is_empty() {
            return Err("no nullifier of that spend was retired by a different one");
        }
        // The body conserves value in the bond's asset, as the chain would
        // have held it to: no output can be inflated to claim more.
        let asset = b.asset;
        check_shape(body, self.limits.max_io, in_amount, &asset)?;
        let mut owed: i128 = 0;
        for o in &body.outputs {
            if &o.output.note.owner == claimant {
                owed = owed.checked_add(o.output.note.amount.0).ok_or("overflow")?;
            }
        }
        if owed == 0 {
            return Err("that spend paid the claimant nothing");
        }
        if self.witness.claims.contains_key(&key) {
            return Err("that claim is already recorded");
        }
        let want = owed.min(lost);
        // The claim names what it asks; the note is made only at collection.
        self.check_payout(payout, claimant, &asset, Fixed(want))?;
        let deposit = claim_deposit(Fixed(want)).ok_or("overflow")?;
        let mut f = self.witness.forfeits.get(&body.witness).copied().unwrap_or(Forfeit { pot: b.remaining, demand: Fixed::ZERO, open: 0, deposits_open: Fixed::ZERO });
        f.demand = Fixed(f.demand.0.checked_add(want).ok_or("overflow")?);
        f.deposits_open = Fixed(f.deposits_open.0.checked_add(deposit.0).ok_or("overflow")?);
        f.open = f.open.checked_add(1).ok_or("overflow")?;
        let plan = self.plan_funding(claimant, deposit_inputs, deposit_change, &[(asset, deposit)])?;
        self.apply_funding(claimant, deposit_inputs, plan);
        self.witness.forfeits.insert(body.witness, f);
        self.witness.claims.insert(key, Claim { witness: body.witness, claimant: *claimant, want: Fixed(want), nullifiers: conflicting, deposit });
        Ok(Receipt::EquivocationClaimed { witness: body.witness, claimed: Fixed(want) })
    }

    /// After the term, in the collection window: settle this one claim, in
    /// O(1) (S5). Its share against the bond's running totals
    /// ([`claim_share`]), with its deposit back if that is all it asked;
    /// otherwise the deposit is burned. The last claim settled closes the
    /// bond.
    fn collect_award(&mut self, claimant: &AccountId, witness: &Hash, key: &Hash, payout: &Output) -> Result<Receipt, &'static str> {
        const CLOSED: &str = "that witness's claim window has closed: after it only a claim recorded in the term is paid, until its collection window ends";
        let (Some(b), Some(f), Some(c)) = (self.witness.bonds.get(witness), self.witness.forfeits.get(witness), self.witness.claims.get(key)) else {
            return Err(CLOSED);
        };
        if self.epoch > collect_until(b) {
            return Err(CLOSED);
        }
        if &c.claimant != claimant || &c.witness != witness {
            return Err("not this claimant's claim");
        }
        let (asset, deposit) = (b.asset, c.deposit);
        let paid = claim_share(f, c.want);
        let full = paid == c.want;
        let amount = if full { paid.0.checked_add(deposit.0).ok_or("overflow")? } else { paid.0 };
        if amount <= 0 {
            return Err("that claim's share rounds to nothing; it is burned when the bond closes");
        }
        let out = self.check_payout(payout, claimant, &asset, Fixed(amount))?;
        if !full && deposit.0 > 0 {
            self.burn(asset, deposit)?;
        }
        let b = self.witness.bonds.get_mut(witness).ok_or("no such witness bond")?;
        b.remaining = Fixed(b.remaining.0 - paid.0);
        let f = self.witness.forfeits.get_mut(witness).ok_or("that bond is not forfeit")?;
        f.open -= 1;
        f.deposits_open = Fixed(f.deposits_open.0 - deposit.0);
        let last = f.open == 0;
        self.witness.claims.remove(key);
        self.create_note(out, payout.note);
        if last {
            self.close_forfeit(witness)?;
        }
        Ok(Receipt::EquivocationPaid { witness: *witness, paid: Fixed(amount) })
    }

    /// A payout the VM computed, as the claimant wrote it: it must be exactly
    /// that amount, to them, in that asset (S4).
    fn check_payout(&self, payout: &Output, owner: &AccountId, asset: &Address, amount: Fixed) -> Result<Hash, &'static str> {
        if &payout.note.owner != owner || &payout.note.asset != asset || payout.note.amount != amount {
            return Err("the payout is not what is owed");
        }
        if payout.enc.ciphertext.is_empty() {
            return Err("an output needs an encrypted note");
        }
        let c = commitment(&payout.note).map_err(|_| "the payout is not a note")?;
        if self.live.contains_key(&c) {
            return Err("output already exists");
        }
        Ok(c)
    }

    fn create_note(&mut self, c: Hash, note: Note) {
        self.commitments.append(c);
        self.live.insert(c, note);
    }
}

/// Every rule a witnessed spend's body is held to that needs no ledger: the
/// on-chain rule ([`ObjectVm::apply`]) and the offline check
/// ([`verify_package`]) both call this, so a recipient never accepts a body
/// the chain would refuse for its shape.
///
/// One to `max_io` inputs and outputs; no note or nullifier twice among the
/// inputs; every output a committable note in `asset` with a sealed note of
/// at most [`crate::MAX_NOTE_CIPHERTEXT`] bytes, distinct from the others,
/// with a non-zero declared nullifier that no other output or input uses;
/// and outputs summing to `in_amount`. Returns each output's commitment.
pub fn check_shape(body: &Body, max_io: u32, in_amount: i128, asset: &Address) -> Result<Vec<(Hash, Note)>, &'static str> {
    if body.inputs.is_empty() || body.inputs.len() as u32 > max_io {
        return Err("a witnessed spend consumes between one and max_io notes");
    }
    if body.outputs.is_empty() || body.outputs.len() as u32 > max_io {
        return Err("a witnessed spend creates between one and max_io notes");
    }
    for (i, (c, n)) in body.inputs.iter().enumerate() {
        if body.inputs[..i].iter().any(|(x, y)| x == c || y == n) {
            return Err("the same note or nullifier twice in one spend");
        }
    }
    let mut created: Vec<(Hash, Note)> = Vec::with_capacity(body.outputs.len());
    let mut declared: Vec<Hash> = Vec::with_capacity(body.outputs.len());
    let mut out_amount: i128 = 0;
    for o in &body.outputs {
        if o.output.enc.ciphertext.is_empty() {
            return Err("an output needs an encrypted note");
        }
        if o.output.enc.ciphertext.len() > crate::MAX_NOTE_CIPHERTEXT {
            return Err("a note's ciphertext is at most 144 bytes");
        }
        if &o.output.note.asset != asset {
            return Err("a witnessed spend moves one asset");
        }
        let c = match commitment(&o.output.note) {
            Ok(c) => c,
            Err(ObjectError::ZeroNonce) => return Err("an output needs a nonce"),
            Err(ObjectError::NotPositive) => return Err("an output must be worth something"),
        };
        if created.iter().any(|(x, _)| x == &c) {
            return Err("output already exists");
        }
        let n = o.nullifier;
        if n == [0u8; 32] || declared.contains(&n) || body.inputs.iter().any(|(_, x)| x == &n) {
            return Err("an output's nullifier is spent or declared");
        }
        declared.push(n);
        out_amount = out_amount.checked_add(o.output.note.amount.0).ok_or("output overflow")?;
        created.push((c, o.output.note));
    }
    if out_amount != in_amount {
        return Err("value not conserved");
    }
    Ok(created)
}

/// A note's lock, proven against a snapshot root.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LockProof {
    pub epoch: u64,
    pub root: Hash,
    pub sections: Vec<Hash>,
    pub commitment: Hash,
    pub lock: Lock,
    pub lock_path: Vec<ProofStep>,
    pub bond: Bond,
    pub bond_path: Vec<ProofStep>,
    pub locks_root: Hash,
    pub retired_root: Hash,
    pub claimed_root: Hash,
}

impl LockProof {
    /// Whether every step holds up to `self.root`.
    pub fn verify(&self) -> Result<(), &'static str> {
        if self.sections.len() <= SECTION_WITNESS {
            return Err("too few sections");
        }
        if self.bond.set.id() != self.lock.witness {
            return Err("the bond is not the lock's witness");
        }
        if !verify_proof(lock_leaf(&self.commitment, &self.lock), &self.lock_path, self.locks_root) {
            return Err("the lock is not in the snapshot");
        }
        let bonds_root = fold(bond_leaf(&self.lock.witness, &self.bond), &self.bond_path);
        let leaf = section_leaf(&self.locks_root, &bonds_root, &self.retired_root, &self.claimed_root);
        if leaf != self.sections[SECTION_WITNESS] {
            return Err("the witness section does not open");
        }
        if merkle_root(&self.sections) != self.root {
            return Err("the sections do not open the root");
        }
        Ok(())
    }
}

fn fold(leaf: Hash, path: &[ProofStep]) -> Hash {
    let mut node = leaf;
    for s in path {
        node = if s.node_is_right { zyn_vm::commit::hash_node(&s.sibling, &node) } else { zyn_vm::commit::hash_node(&node, &s.sibling) };
    }
    node
}

/// The lock on `c` as of the VM's latest snapshot, or `None` if it was not
/// locked then.
pub fn prove_lock(vm: &ObjectVm, c: &Hash) -> Option<LockProof> {
    let s = vm.witness.snapshot.as_ref()?;
    let i = s.locks.iter().position(|(x, _)| x == c)?;
    let lock = s.locks[i].1;
    let leaves: Vec<Hash> = s.locks.iter().map(|(c, l)| lock_leaf(c, l)).collect();
    let j = s.bonds.iter().position(|(id, _)| id == &lock.witness)?;
    let bonds: Vec<Hash> = s.bonds.iter().map(|(i, b)| bond_leaf(i, b)).collect();
    Some(LockProof {
        epoch: s.epoch,
        root: s.root,
        sections: s.sections.clone(),
        commitment: *c,
        lock,
        lock_path: merkle_proof(&leaves, i),
        bond: s.bonds[j].1.clone(),
        bond_path: merkle_proof(&bonds, j),
        locks_root: merkle_root(&leaves),
        retired_root: s.retired_root,
        claimed_root: s.claimed_root,
    })
}

/// A snapshot's lock and bond trees, built once, so a node answers lock
/// proofs in O(log n) hashes and outside its state lock (C-4). Built from a
/// copy of [`Snapshot`]; [`ProofCache::prove`] gives exactly what
/// [`prove_lock`] gives.
#[derive(Clone, Debug)]
pub struct ProofCache {
    pub epoch: u64,
    pub root: Hash,
    sections: Vec<Hash>,
    index: BTreeMap<Hash, usize>,
    locks: Vec<(Hash, Lock)>,
    lock_levels: Vec<Vec<Hash>>,
    bonds: BTreeMap<Hash, (usize, Bond)>,
    bond_levels: Vec<Vec<Hash>>,
    retired_root: Hash,
    claimed_root: Hash,
}

/// Every level of the tree `merkle_root` builds over `leaves`, leaves first:
/// pairs hashed, an odd last node promoted unchanged.
fn levels(leaves: Vec<Hash>) -> Vec<Vec<Hash>> {
    let mut out = vec![leaves];
    while out.last().is_some_and(|l| l.len() > 1) {
        let level = out.last().map(|l| l.as_slice()).unwrap_or(&[]);
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        let mut i = 0;
        while i + 1 < level.len() {
            next.push(zyn_vm::commit::hash_node(&level[i], &level[i + 1]));
            i += 2;
        }
        if i < level.len() {
            next.push(level[i]);
        }
        out.push(next);
    }
    out
}

/// The path `merkle_proof` gives for leaf `index`, read off `levels`.
fn level_path(levels: &[Vec<Hash>], index: usize) -> Vec<ProofStep> {
    let mut path = Vec::new();
    let mut idx = index;
    for level in levels.iter().take(levels.len().saturating_sub(1)) {
        if idx % 2 == 0 {
            if let Some(s) = level.get(idx + 1) {
                path.push(ProofStep { sibling: *s, node_is_right: false });
            }
        } else if let Some(s) = level.get(idx - 1) {
            path.push(ProofStep { sibling: *s, node_is_right: true });
        }
        idx /= 2;
    }
    path
}

fn level_root(levels: &[Vec<Hash>]) -> Hash {
    levels.last().and_then(|l| l.first()).copied().unwrap_or([0u8; 32])
}

impl ProofCache {
    pub fn new(s: &Snapshot) -> ProofCache {
        let index = s.locks.iter().enumerate().map(|(i, (c, _))| (*c, i)).collect();
        let lock_levels = levels(s.locks.iter().map(|(c, l)| lock_leaf(c, l)).collect());
        let bonds = s.bonds.iter().enumerate().map(|(i, (id, b))| (*id, (i, b.clone()))).collect();
        let bond_levels = levels(s.bonds.iter().map(|(i, b)| bond_leaf(i, b)).collect());
        ProofCache {
            epoch: s.epoch,
            root: s.root,
            sections: s.sections.clone(),
            index,
            locks: s.locks.clone(),
            lock_levels,
            bonds,
            bond_levels,
            retired_root: s.retired_root,
            claimed_root: s.claimed_root,
        }
    }

    /// Whether this cache was built from `s`.
    pub fn is_for(&self, s: &Snapshot) -> bool {
        self.epoch == s.epoch && self.root == s.root
    }

    /// The lock on `c` at this snapshot, as [`prove_lock`] proves it.
    pub fn prove(&self, c: &Hash) -> Option<LockProof> {
        let i = *self.index.get(c)?;
        let lock = self.locks.get(i)?.1;
        let (j, bond) = self.bonds.get(&lock.witness)?;
        Some(LockProof {
            epoch: self.epoch,
            root: self.root,
            sections: self.sections.clone(),
            commitment: *c,
            lock,
            lock_path: level_path(&self.lock_levels, i),
            bond: bond.clone(),
            bond_path: level_path(&self.bond_levels, *j),
            locks_root: level_root(&self.lock_levels),
            retired_root: self.retired_root,
            claimed_root: self.claimed_root,
        })
    }
}

/// Why a recipient should not accept a payment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    /// The snapshot root is not one the recipient holds.
    UnknownRoot,
    Proof(&'static str),
    /// The opened note is not the commitment the lock names.
    NoteDoesNotOpen,
    /// A hop spends something that is neither proven nor made by an earlier hop.
    UnprovenInput,
    WrongWitness,
    NotTheOwner,
    WrongNullifier,
    NotConserved,
    BadCertificate(&'static str),
    BadSignature,
    /// No output pays the recipient what they asked, under their nullifier.
    NotPaid,
    /// The lock or a frame expires too soon to sync safely.
    ExpiresTooSoon,
    /// A frame closes well before the lock it spends expires.
    FrameTooShort,
    /// A frame is open longer than the node's door takes.
    FrameTooLong,
    /// A body the chain would refuse for its shape (`check_shape`).
    Shape(&'static str),
}

/// One offline payment step: the body, its certificate, and the payer's
/// frame (the S12 envelope and their credential over the full intent).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Hop {
    pub body: Body,
    pub cert: Vec<Cosig>,
    pub valid_until_epoch: u64,
    pub credential: zyn_vm::verify::Credential,
}

impl Hop {
    pub fn intent(&self) -> Op {
        Op::WitnessedSpend { program: spend_program(), body: self.body.clone(), cert: self.cert.clone() }
    }
}

/// What a payer hands over: proofs for the notes first spent, their
/// openings, and every hop in order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Package {
    pub proofs: Vec<(LockProof, Note)>,
    pub hops: Vec<Hop>,
}

/// What the recipient expects: their account, the note they asked for, and
/// the nullifier they will spend it under.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Expected {
    pub note: Note,
    pub nullifier: Hash,
}

/// How a step of a package is authorised: a settled hop carries the
/// witness certificate and the payer's frame; the step a witness is asked to
/// countersign carries only the payer's request signature.
enum StepAuth<'a> {
    Hop(&'a Hop),
    Request { key: &'a [u8; 32], signature: &'a [u8; 64] },
}

/// What the owner signs to ask a witness for a countersignature:
/// `H("objectvm.witness.request.v1" ‖ chain ‖ witness ‖ body digest)`.
/// Without it anyone could ask the witness to burn a nullifier and freeze a
/// stranger's note until it expires.
pub fn request_message(chain_id: u32, witness: &Hash, digest: &Hash) -> Hash {
    let mut e = Encoder::new();
    e.bytes(b"objectvm.witness.request.v1").u32(chain_id).bytes(witness).bytes(digest);
    e.leaf()
}

/// The outputs of the last step walked, with the lock each gets.
type Walked = Vec<(Note, Hash)>;

/// Walk a package: every proof against a held root, then each step in order,
/// each held to [`check_shape`] (as the chain is), to the notes the package
/// itself has created and retired, and to its authorisation.
#[allow(clippy::too_many_arguments)]
fn walk(chain_id: u32, proofs: &[(LockProof, Note)], steps: &[(&Body, StepAuth)], roots: &[Hash], now: u64, margin: u64, max_io: u32) -> Result<(WitnessSet, Walked), Refusal> {
    // Notes available to spend: commitment → (note, lock).
    let mut avail: BTreeMap<Hash, (Note, Lock)> = BTreeMap::new();
    // Every commitment and nullifier the package has named so far, which the
    // chain would hold as live, spent or declared by the time a hop applies.
    let mut commitments: Vec<Hash> = Vec::new();
    let mut nullifiers: Vec<Hash> = Vec::new();
    let mut set: Option<WitnessSet> = None;
    for (p, note) in proofs {
        if !roots.contains(&p.root) {
            return Err(Refusal::UnknownRoot);
        }
        p.verify().map_err(Refusal::Proof)?;
        if commitment(note).ok() != Some(p.commitment) {
            return Err(Refusal::NoteDoesNotOpen);
        }
        if note.owner != p.lock.owner || note.asset != p.bond.asset {
            return Err(Refusal::NotTheOwner);
        }
        match &set {
            None => set = Some(p.bond.set.clone()),
            Some(s) if s.id() != p.lock.witness => return Err(Refusal::WrongWitness),
            _ => {}
        }
        if commitments.contains(&p.commitment) || nullifiers.contains(&p.lock.nullifier) {
            return Err(Refusal::Shape("the same note twice"));
        }
        commitments.push(p.commitment);
        nullifiers.push(p.lock.nullifier);
        avail.insert(p.commitment, (*note, p.lock));
    }
    let set = set.ok_or(Refusal::UnprovenInput)?;
    let witness = set.id();
    let soon = now.saturating_add(margin);
    let mut last: Walked = Vec::new();
    if steps.is_empty() {
        return Err(Refusal::NotPaid);
    }
    for (body, auth) in steps {
        if body.witness != witness {
            return Err(Refusal::WrongWitness);
        }
        if body.inputs.is_empty() || body.inputs.len() as u32 > max_io {
            return Err(Refusal::Shape("a witnessed spend consumes between one and max_io notes"));
        }
        let mut amount: i128 = 0;
        let mut expiry = u64::MAX;
        let mut asset = None;
        for (i, (c, n)) in body.inputs.iter().enumerate() {
            if body.inputs[..i].iter().any(|(x, y)| x == c || y == n) {
                return Err(Refusal::Shape("the same note or nullifier twice in one spend"));
            }
            let (note, lock) = avail.get(c).copied().ok_or(Refusal::UnprovenInput)?;
            if lock.owner != body.spender {
                return Err(Refusal::NotTheOwner);
            }
            if &lock.nullifier != n {
                return Err(Refusal::WrongNullifier);
            }
            amount = amount.checked_add(note.amount.0).ok_or(Refusal::NotConserved)?;
            expiry = expiry.min(lock.expires_at_epoch);
            asset = Some(note.asset);
        }
        let asset = asset.ok_or(Refusal::UnprovenInput)?;
        let created = check_shape(body, max_io, amount, &asset).map_err(|e| match e {
            "value not conserved" | "a witnessed spend moves one asset" | "output overflow" => Refusal::NotConserved,
            other => Refusal::Shape(other),
        })?;
        for ((c, _), o) in created.iter().zip(&body.outputs) {
            if commitments.contains(c) {
                return Err(Refusal::Shape("output already exists"));
            }
            if nullifiers.contains(&o.nullifier) {
                return Err(Refusal::Shape("an output's nullifier is spent or declared"));
            }
        }
        if expiry < soon {
            return Err(Refusal::ExpiresTooSoon);
        }
        let digest = body.digest(chain_id);
        match auth {
            StepAuth::Hop(hop) => {
                // The frame has to survive until someone syncs, and to the
                // end of the lock it spends, and the node's door has to take it.
                if hop.valid_until_epoch < soon {
                    return Err(Refusal::ExpiresTooSoon);
                }
                if hop.valid_until_epoch < expiry.saturating_sub(margin) {
                    return Err(Refusal::FrameTooShort);
                }
                if hop.valid_until_epoch > now.saturating_add(MAX_LOCK_EPOCHS) {
                    return Err(Refusal::FrameTooLong);
                }
                quorum(&set, &hop.cert, &cosign_message(chain_id, &witness, &body.nullifiers(), &digest)).map_err(Refusal::BadCertificate)?;
                // The frame is judged as the chain will judge it: through the
                // chain's own signer resolution at the epoch it applies (C-5).
                // That epoch is unknown offline but lies between `now` and the
                // frame's last epoch, and a rendering changes at most once
                // (`typed::typed_from`), so a signature that verifies at both
                // ends verifies wherever in between it lands. An Ed25519 frame
                // signs the canonical encoding, the same at every epoch.
                let auth = zyn_vm::auth::Authorization { chain_id, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: hop.valid_until_epoch };
                let intent = hop.intent();
                for epoch in [now, hop.valid_until_epoch] {
                    match zyn_vm::verify::signer_at::<ObjectVm>(&hop.credential, &auth, epoch, &intent) {
                        Ok(a) if a == body.spender => {}
                        _ => return Err(Refusal::BadSignature),
                    }
                }
            }
            StepAuth::Request { key, signature } => {
                if zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, *key) != body.spender {
                    return Err(Refusal::BadSignature);
                }
                let ok = ed25519_dalek::VerifyingKey::from_bytes(key)
                    .map(|vk| vk.verify_strict(&request_message(chain_id, &witness, &digest), &ed25519_dalek::Signature::from_bytes(signature)).is_ok())
                    .unwrap_or(false);
                if !ok {
                    return Err(Refusal::BadSignature);
                }
            }
        }
        for (c, _) in &body.inputs {
            avail.remove(c);
        }
        last.clear();
        for ((c, note), o) in created.into_iter().zip(&body.outputs) {
            commitments.push(c);
            nullifiers.push(o.nullifier);
            avail.insert(c, (note, Lock { owner: note.owner, witness, expires_at_epoch: expiry, nullifier: o.nullifier }));
            last.push((note, o.nullifier));
        }
    }
    Ok((set, last))
}

/// Check a payment offline. `roots` are snapshot roots the recipient holds;
/// `now` is the latest epoch they know of, `margin` how many epochs they need
/// to sync in time, and `max_io` the chain's limit on notes per intent.
///
/// Each body is held to [`check_shape`], the same function the chain applies,
/// and to what the chain would check against the notes this package itself
/// creates and retires. Every hop's frame must still be open at
/// `now + margin`, run to within `margin` of its lock's expiry, and fit the
/// node door's window. The last hop must pay `expected`.
pub fn verify_package(chain_id: u32, pkg: &Package, roots: &[Hash], expected: &Expected, now: u64, margin: u64, max_io: u32) -> Result<(), Refusal> {
    let steps: Vec<(&Body, StepAuth)> = pkg.hops.iter().map(|h| (&h.body, StepAuth::Hop(h))).collect();
    let (_, last) = walk(chain_id, &pkg.proofs, &steps, roots, now, margin, max_io)?;
    match last.iter().find(|(note, _)| note == &expected.note) {
        Some((_, n)) if n == &expected.nullifier => Ok(()),
        Some(_) => Err(Refusal::WrongNullifier),
        None => Err(Refusal::NotPaid),
    }
}

/// What a witness is asked to countersign: the notes' proofs, the settled
/// hops that made any note not under a snapshot, and the new body with its
/// owner's request signature.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CosignRequest {
    pub chain_id: u32,
    pub proofs: Vec<(LockProof, Note)>,
    pub hops: Vec<Hop>,
    pub body: Body,
    pub key: [u8; 32],
    pub signature: [u8; 64],
}

/// The witness's check before it records anything: the request is a real
/// spend, by its owner, of notes locked to `set` under a root the witness
/// holds, that the chain would accept for its shape. Returns the nullifiers
/// and digest to countersign.
pub fn verify_request(req: &CosignRequest, set: &WitnessSet, roots: &[Hash], now: u64, margin: u64, max_io: u32) -> Result<(Vec<Hash>, Hash), Refusal> {
    let mut steps: Vec<(&Body, StepAuth)> = req.hops.iter().map(|h| (&h.body, StepAuth::Hop(h))).collect();
    steps.push((&req.body, StepAuth::Request { key: &req.key, signature: &req.signature }));
    let (s, _) = walk(req.chain_id, &req.proofs, &steps, roots, now, margin, max_io)?;
    if s.id() != set.id() {
        return Err(Refusal::WrongWitness);
    }
    Ok((req.body.nullifiers(), req.body.digest(req.chain_id)))
}

// --- The wire form of proofs, hops and requests ---------------------------

const MAX_STEPS: usize = 64;

fn encode_path(e: &mut Encoder, p: &[ProofStep]) {
    e.u32(p.len() as u32);
    for s in p {
        e.bytes(&s.sibling).u8(s.node_is_right as u8);
    }
}

fn decode_path(d: &mut Decoder) -> Option<Vec<ProofStep>> {
    let n = d.u32().ok()? as usize;
    if n > 64 {
        return None;
    }
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let sibling = d.hash().ok()?;
        let node_is_right = match d.u8().ok()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        v.push(ProofStep { sibling, node_is_right });
    }
    Some(v)
}

impl LockProof {
    pub fn encode(&self, e: &mut Encoder) {
        e.u64(self.epoch).bytes(&self.root).u32(self.sections.len() as u32);
        for s in &self.sections {
            e.bytes(s);
        }
        encode_lock(e, &self.commitment, &self.lock);
        encode_path(e, &self.lock_path);
        encode_bond(e, &self.lock.witness, &self.bond);
        encode_path(e, &self.bond_path);
        e.bytes(&self.locks_root).bytes(&self.retired_root).bytes(&self.claimed_root);
    }

    pub fn decode(d: &mut Decoder) -> Option<LockProof> {
        let epoch = d.u64().ok()?;
        let root = d.hash().ok()?;
        let n = d.u32().ok()? as usize;
        if n > 64 {
            return None;
        }
        let mut sections = Vec::with_capacity(n);
        for _ in 0..n {
            sections.push(d.hash().ok()?);
        }
        let (commitment, lock) = decode_lock(d)?;
        let lock_path = decode_path(d)?;
        let (_, bond) = decode_bond(d)?;
        let bond_path = decode_path(d)?;
        Some(LockProof { epoch, root, sections, commitment, lock, lock_path, bond, bond_path, locks_root: d.hash().ok()?, retired_root: d.hash().ok()?, claimed_root: d.hash().ok()? })
    }
}

fn encode_note(e: &mut Encoder, n: &Note) {
    e.bytes(&n.asset).fixed(n.amount).bytes(&n.owner).bytes(&n.nonce);
}

fn decode_note(d: &mut Decoder) -> Option<Note> {
    Some(Note { asset: d.hash().ok()?, amount: d.fixed().ok()?, owner: d.account().ok()?, nonce: d.hash().ok()? })
}

impl Hop {
    /// Only Ed25519 frames: what Nap and the CLI sign with.
    pub fn encode(&self, e: &mut Encoder) -> Option<()> {
        let zyn_vm::verify::Credential::Ed25519 { key, signature } = &self.credential else {
            return None;
        };
        self.body.encode(e);
        encode_cert(e, &self.cert);
        e.u64(self.valid_until_epoch).bytes(key).bytes(signature);
        Some(())
    }

    pub fn decode(d: &mut Decoder) -> Option<Hop> {
        let body = Body::decode(d)?;
        let cert = decode_cert(d)?;
        let valid_until_epoch = d.u64().ok()?;
        let key = d.hash().ok()?;
        let signature = d.array::<64>().ok()?;
        Some(Hop { body, cert, valid_until_epoch, credential: zyn_vm::verify::Credential::Ed25519 { key, signature } })
    }
}

impl CosignRequest {
    /// `"ZYNWIT1" 02 ‖ chain ‖ proofs ‖ hops ‖ body ‖ key ‖ signature`.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut e = Encoder::new();
        e.bytes(b"ZYNWIT1\x02").u32(self.chain_id).u32(self.proofs.len() as u32);
        for (p, n) in &self.proofs {
            p.encode(&mut e);
            encode_note(&mut e, n);
        }
        e.u32(self.hops.len() as u32);
        for h in &self.hops {
            h.encode(&mut e)?;
        }
        self.body.encode(&mut e);
        e.bytes(&self.key).bytes(&self.signature);
        Some(e.finish().to_vec())
    }

    pub fn decode(b: &[u8]) -> Option<CosignRequest> {
        let mut d = Decoder::new(b);
        if d.take_bytes(8).ok()? != b"ZYNWIT1\x02" {
            return None;
        }
        let chain_id = d.u32().ok()?;
        let n = d.u32().ok()? as usize;
        if n > MAX_STEPS {
            return None;
        }
        let mut proofs = Vec::with_capacity(n);
        for _ in 0..n {
            proofs.push((LockProof::decode(&mut d)?, decode_note(&mut d)?));
        }
        let n = d.u32().ok()? as usize;
        if n > MAX_STEPS {
            return None;
        }
        let mut hops = Vec::with_capacity(n);
        for _ in 0..n {
            hops.push(Hop::decode(&mut d)?);
        }
        let body = Body::decode(&mut d)?;
        let key = d.hash().ok()?;
        let signature = d.array::<64>().ok()?;
        if d.remaining() != 0 {
            return None;
        }
        Some(CosignRequest { chain_id, proofs, hops, body, key, signature })
    }
}
