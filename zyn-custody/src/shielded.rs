//! Seeing a shielded deposit.
//!
//! This is the layer the transparent scaffold in [`crate::zebra`] stands in
//! for, and the one ZynZap actually intends: a depositor sends **shielded** ZEC
//! to the vault with a memo naming their Zyn account, and nothing about the
//! transaction is public.
//!
//! A shielded output says nothing to an observer. Finding ours means trial
//! decryption: for every Orchard action in every transaction, attempt
//! decryption with the vault's incoming viewing key, and keep the ones that
//! succeed. Failure is the overwhelmingly common case and is not an error.
//!
//! # Which key does what
//!
//! An Orchard full viewing key is `(ak, nk, rivk)`. Only `ak` — the spend
//! *authorization* key — is what FROST threshold-signs, because RedPallas is
//! the scheme Orchard uses for spend authorisation and nothing else.
//!
//! That has a consequence worth stating plainly, because it is easy to assume
//! the DKG produces everything: **`nk` and `rivk` are not produced by the
//! ceremony and must come from somewhere else.** They grant *viewing*, never
//! spending, so they can be held by every signer and by the watcher without
//! weakening custody — but they have to be generated once, deliberately, and
//! distributed alongside the shares. A signer set that ran a DKG and stopped
//! has a key that can authorise a spend and no way to find what to spend.
//!
//! # What this does not do
//!
//! It finds deposits. It cannot spend them — that needs note commitment tree
//! witnesses, a proof, and a bundle, none of which live here. Detection and
//! payout are separate problems and only the first is solved.

use alloc_std::collections::BTreeMap;
use alloc_std::string::String;
use alloc_std::vec::Vec;

use orchard::keys::{FullViewingKey, OutgoingViewingKey, PreparedIncomingViewingKey, Scope, SpendingKey};
use orchard::note_encryption::{IronwoodDomain, OrchardDomain};
use orchard::ValuePool;
use zcash_note_encryption::{try_note_decryption, try_output_recovery_with_ovk};
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::BranchId;
use zcash_protocol::consensus::NetworkType;
use zyn_vm::fixed::Fixed;

use crate::memo;
use crate::notes::NoteStore;
use crate::watcher::ObservedDeposit;
use orchard::note::ExtractedNoteCommitment;
use orchard::Note;
use std::sync::{Arc, Mutex};
use zyn_vm::AccountId;

mod alloc_std {
    pub use std::{collections, string, vec};
}

/// One zatoshi in `Fixed`'s 1e18 scale.
const ZAT: i128 = 10_000_000_000;

#[derive(Debug, PartialEq, Eq)]
pub enum ScanError {
    /// The bytes were not a transaction this consensus branch can read.
    Undecodable,
    /// A note decrypted, but its memo was not a Zyn deposit memo.
    ///
    /// Reported rather than skipped: someone sent the vault shielded funds
    /// without saying who they are for, which is a real deposit that cannot be
    /// credited and needs a human.
    UnaddressedDeposit(Fixed),
    /// An overwintered transaction this build cannot read for certain: a
    /// version newer than v7, or a v7 transaction that does not parse as
    /// [`crate::txread`] expects. Never skipped by a walk — its commitments
    /// would be missing from the trees (see [`ScanRangeError::Unreadable`]).
    Unreadable { version: u32, why: &'static str },
}

/// What one transaction's scan carries into each pool's actions.
struct Walk<'a> {
    txid: [u8; 32],
    height: u64,
    attributions: &'a BTreeMap<[u8; 32], AccountId>,
    lenient: bool,
    quarantine: bool,
}

/// What the watcher needs in order to see, and nothing it needs in order to
/// spend.
#[derive(Clone)]
pub struct VaultKeys {
    fvk: FullViewingKey,
    ivk: PreparedIncomingViewingKey,
    /// The same key unprepared, which is the only form that can recover a
    /// diversifier index from an address.
    plain_ivk: orchard::keys::IncomingViewingKey,
    /// The key the vault's own transactions encrypt their outputs to, so an
    /// output it recovers is one the vault built.
    ovk: OutgoingViewingKey,
}

impl VaultKeys {
    /// Derive from a whole spending key.
    ///
    /// For testnet and for tests. In production the spending authority is
    /// split by FROST and never exists in one place — see the module docs for
    /// what that leaves the viewing key needing.
    pub fn from_spending_key(bytes: [u8; 32]) -> Option<VaultKeys> {
        let sk: Option<SpendingKey> = SpendingKey::from_bytes(bytes).into();
        let fvk = FullViewingKey::from(&sk?);
        Some(VaultKeys::from_full_viewing_key(fvk))
    }

    pub fn fvk(&self) -> &FullViewingKey {
        &self.fvk
    }

    pub fn from_full_viewing_key(fvk: FullViewingKey) -> VaultKeys {
        let plain = fvk.to_ivk(Scope::External);
        let ivk = PreparedIncomingViewingKey::new(&plain);
        let ovk = fvk.to_ovk(Scope::External);
        VaultKeys {
            fvk,
            ivk,
            plain_ivk: plain,
            ovk,
        }
    }

    /// The address an account's deposits arrive at.
    ///
    /// One address per account, so a depositor needs no memo and no wallet
    /// feature — the address *is* the attribution. It is also what makes a
    /// credit checkable by someone other than the operator: the diversifier
    /// index is recoverable from the note, and [`deposit_index`] recomputes it
    /// from the account the credit names.
    pub fn deposit_address(&self, account: &AccountId, network: NetworkType) -> String {
        self.encode_address(
            self.fvk.address_at(deposit_index(account), Scope::External),
            network,
        )
    }

    /// The diversifier index a note arrived at, if this key can tell.
    ///
    /// `Some(ZERO)` is the vault's own address: change, anchors, top-ups.
    /// Anything else is a deposit address handed to one account.
    pub fn index_of(&self, note: &Note) -> Option<[u8; 11]> {
        self.plain_ivk
            .diversifier_index(&note.recipient())
            .map(|i| *i.as_bytes())
    }

    /// The diversifier index of one of this key's own addresses, if it is one.
    pub fn index_of_address(&self, address: &orchard::Address) -> Option<[u8; 11]> {
        self.plain_ivk.diversifier_index(address).map(|i| *i.as_bytes())
    }

    /// A unified address to hand a depositor.
    ///
    /// Orchard-only on purpose. A unified address containing a Sapling
    /// receiver invites a sender to use it, and a Sapling note is one this
    /// scanner will not see — the failure would be silence, which is the worst
    /// shape a deposit failure can take.
    pub fn address(&self, index: u32, network: NetworkType) -> String {
        self.encode_address(self.fvk.address_at(index, Scope::External), network)
    }

    /// The network is a required argument, deliberately.
    ///
    /// A default here would be the wrong kind of convenience: the encoding is
    /// the only thing that distinguishes an address people can pay from one
    /// nobody can, and a forgotten argument would be invisible until a
    /// depositor's wallet refused the address. Make the compiler ask.
    fn encode_address(&self, addr: orchard::Address, network: NetworkType) -> String {
        use zcash_address::unified::{Address, Encoding, Receiver};
        let ua = Address::try_from_items(vec![Receiver::Orchard(addr.to_raw_address_bytes())])
            .expect("an orchard receiver is a valid unified address");
        ua.encode(&network)
    }

    /// Every deposit to this vault inside one transaction.
    ///
    /// `Ok(vec![])` is the normal answer: almost no transaction on the chain
    /// is ours, and that is not a failure.
    pub fn scan_transaction(
        &self,
        raw: &[u8],
        txid: [u8; 32],
        height: u64,
    ) -> Result<Vec<ObservedDeposit>, ScanError> {
        self.scan_actions(raw, txid, height).map(|s| s.deposits)
    }

    /// Every Orchard action in one transaction — ours decrypted, the rest as
    /// bare commitments — plus the deposits among ours.
    ///
    /// The tree a spend is proved against contains **every** commitment on
    /// the chain, not only the vault's, so a scan that only kept its own
    /// notes would hold notes it could never witness.
    pub fn scan_actions(
        &self,
        raw: &[u8],
        txid: [u8; 32],
        height: u64,
    ) -> Result<Scanned, ScanError> {
        self.scan_actions_with(raw, txid, height, &BTreeMap::new())
    }

    /// What a transaction pays out of the vault, as far as the vault's own
    /// keys can see: how many shielded outputs its outgoing viewing key
    /// recovers that are not the vault's own, how many transparent outputs it
    /// has, and its expiry height. A transaction the vault built with its OVK
    /// shows every payment it made (the promotion scan, standby S-1).
    pub fn outflows_seen(&self, raw: &[u8]) -> Result<(usize, usize, u32), ScanError> {
        let tx = Transaction::read(raw, BranchId::Nu6_3).map_err(|_| ScanError::Undecodable)?;
        let mut shielded = 0usize;
        if let Some(bundle) = tx.orchard_bundle() {
            for action in bundle.actions() {
                let domain = OrchardDomain::for_action(action);
                if try_note_decryption(&domain, &self.ivk, action).is_none()
                    && try_output_recovery_with_ovk(&domain, &self.ovk, action, action.cv_net(), &action.encrypted_note().out_ciphertext)
                        .is_some_and(|(n, _, _)| n.value().inner() > 0)
                {
                    shielded += 1;
                }
            }
        }
        if let Some(bundle) = tx.ironwood_bundle() {
            for action in bundle.actions() {
                let domain = IronwoodDomain::for_action(action);
                if try_note_decryption(&domain, &self.ivk, action).is_none()
                    && try_output_recovery_with_ovk(&domain, &self.ovk, action, action.cv_net(), &action.encrypted_note().out_ciphertext)
                        .is_some_and(|(n, _, _)| n.value().inner() > 0)
                {
                    shielded += 1;
                }
            }
        }
        let transparent = tx.transparent_bundle().map(|b| b.vout.len()).unwrap_or(0);
        Ok((shielded, transparent, u32::from(tx.expiry_height())))
    }

    /// As [`scan_actions`](Self::scan_actions), but a note without a memo is
    /// simply ours — a wallet, not a vault, has no account to attribute it to.
    pub fn scan_actions_lenient(
        &self,
        raw: &[u8],
        txid: [u8; 32],
        height: u64,
    ) -> Result<Scanned, ScanError> {
        self.scan_inner(raw, txid, height, &BTreeMap::new(), true, false)
    }

    /// Every action in one transaction with its memos left unread: the notes
    /// that are ours are kept, marked [`ScannedAction::quarantined`], and
    /// classified as held. For a transaction whose ordinary scan panicked —
    /// its commitments still belong in the tree, and its money is still the
    /// vault's, but nothing it says about whose it is can be believed.
    pub fn scan_actions_quarantined(
        &self,
        raw: &[u8],
        txid: [u8; 32],
        height: u64,
    ) -> Result<Scanned, ScanError> {
        self.scan_inner(raw, txid, height, &BTreeMap::new(), true, true)
    }

    /// As [`scan_actions`](Self::scan_actions), with an operator's attributions
    /// for deposits that carry no memo (see [`Scanner::with_attributions`]).
    pub fn scan_actions_with(
        &self,
        raw: &[u8],
        txid: [u8; 32],
        height: u64,
        attributions: &BTreeMap<[u8; 32], AccountId>,
    ) -> Result<Scanned, ScanError> {
        self.scan_inner(raw, txid, height, attributions, false, false)
    }

    fn scan_inner(
        &self,
        raw: &[u8],
        txid: [u8; 32],
        height: u64,
        attributions: &BTreeMap<[u8; 32], AccountId>,
        lenient: bool,
        quarantine: bool,
    ) -> Result<Scanned, ScanError> {
        let mut out = Scanned::default();
        let walk = Walk { txid, height, attributions, lenient, quarantine };

        // Two pools since NU6.3, one viewing key. Ironwood is where wallets
        // now send; Orchard is where older ones and older deposits are. Each
        // has its own note-encryption domain and its own commitment tree.
        // Output indices run across both, Orchard first.
        let mut output_index = 0u32;
        match crate::txread::overwintered_version(raw) {
            // NU8's v7 (ZIP 248), which zcash_primitives 0.30 cannot parse.
            Some(7) => {
                let v7 = crate::txread::read_v7(raw).map_err(|e| ScanError::Unreadable { version: 7, why: e.0 })?;
                self.scan_pool(&mut out, ValuePool::Orchard, v7.orchard.iter(), &mut output_index, &walk)?;
                self.scan_pool(&mut out, ValuePool::Ironwood, v7.ironwood.iter(), &mut output_index, &walk)?;
            }
            Some(v) if v > 7 => {
                return Err(ScanError::Unreadable {
                    version: v,
                    why: "a transaction version newer than this build reads",
                })
            }
            version => {
                // The branch only matters for pre-v5 parsing; v5 and v6 carry
                // their own — and one this build does not know (a network
                // upgrade it predates, as NU8 was) makes the read fail. A v5
                // or v6 that will not parse is therefore unreadable, not
                // "not ours": every transaction a walk sees came out of a
                // block the node validated.
                let tx = Transaction::read(raw, BranchId::Nu6_3).map_err(|_| match version {
                    Some(v @ (5 | 6)) => ScanError::Unreadable {
                        version: v,
                        why: "it does not parse, most likely under a consensus branch this build does not know",
                    },
                    _ => ScanError::Undecodable,
                })?;
                if let Some(bundle) = tx.orchard_bundle() {
                    self.scan_pool(&mut out, ValuePool::Orchard, bundle.actions().iter(), &mut output_index, &walk)?;
                }
                if let Some(bundle) = tx.ironwood_bundle() {
                    self.scan_pool(&mut out, ValuePool::Ironwood, bundle.actions().iter(), &mut output_index, &walk)?;
                }
            }
        }
        Ok(out)
    }

    /// One pool's actions, in order, whatever transaction format carried them.
    fn scan_pool<'a, T: 'a>(
        &self,
        out: &mut Scanned,
        pool: ValuePool,
        actions: impl Iterator<Item = &'a orchard::Action<T>>,
        output_index: &mut u32,
        w: &Walk<'_>,
    ) -> Result<(), ScanError> {
        for action in actions {
            let out_ct = &action.encrypted_note().out_ciphertext;
            let (decrypted, by_vault) = match pool {
                ValuePool::Orchard => {
                    let domain = OrchardDomain::for_action(action);
                    let d = try_note_decryption(&domain, &self.ivk, action);
                    let ours = d.is_some()
                        && try_output_recovery_with_ovk(&domain, &self.ovk, action, action.cv_net(), out_ct).is_some();
                    (d, ours)
                }
                ValuePool::Ironwood => {
                    let domain = IronwoodDomain::for_action(action);
                    let d = try_note_decryption(&domain, &self.ivk, action);
                    let ours = d.is_some()
                        && try_output_recovery_with_ovk(&domain, &self.ovk, action, action.cv_net(), out_ct).is_some();
                    (d, ours)
                }
            };
            if w.quarantine {
                Self::take_quarantined(out, pool, *action.cmx(), *action.nullifier(), decrypted, by_vault);
            } else {
                self.take(
                    out,
                    pool,
                    *action.cmx(),
                    *action.nullifier(),
                    decrypted,
                    by_vault,
                    w.txid,
                    w.height,
                    *output_index,
                    w.attributions,
                    w.lenient,
                )?;
            }
            *output_index = output_index.checked_add(1).ok_or(ScanError::Undecodable)?;
        }
        Ok(())
    }

    /// One action of a quarantined transaction: kept, never read.
    fn take_quarantined(
        out: &mut Scanned,
        pool: ValuePool,
        cmx: ExtractedNoteCommitment,
        nullifier: orchard::note::Nullifier,
        decrypted: Option<(Note, orchard::Address, [u8; 512])>,
        by_vault: bool,
    ) {
        let ours = decrypted.as_ref().map(|(n, _, _)| *n);
        out.actions.push(ScannedAction {
            pool,
            cmx,
            nullifier,
            quarantined: ours.is_some(),
            ours,
            account: None,
            memo: decrypted.map(|(_, _, m)| m.to_vec()),
            to_index: None,
            anchor: false,
            by_vault,
            forced: None,
            cave_payment: None,
            cave_reserved: false,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn take(
        &self,
        out: &mut Scanned,
        pool: ValuePool,
        cmx: ExtractedNoteCommitment,
        nullifier: orchard::note::Nullifier,
        decrypted: Option<(Note, orchard::Address, [u8; 512])>,
        by_vault: bool,
        txid: [u8; 32],
        height: u64,
        output_index: u32,
        attributions: &BTreeMap<[u8; 32], AccountId>,
        lenient: bool,
    ) -> Result<(), ScanError> {
        let Some((note, _addr, memo_bytes)) = decrypted else {
            out.actions.push(ScannedAction {
                pool,
                cmx,
                nullifier,
                ours: None,
                account: None,
                memo: None,
                to_index: None,
                anchor: false,
                by_vault,
                forced: None,
                cave_payment: None,
                cave_reserved: false,
                quarantined: false,
            });
            return Ok(()); // not ours, which is almost always the case
        };
        if memo::is_anchor(&memo_bytes) || memo::is_publication(&memo_bytes) {
            // The vault's own commitment — to a Zyn root, or to a digest it is
            // publishing so the thing can be shown to predate a block. Money
            // only in the sense that a stamp is: recorded, never credited.
            out.actions.push(ScannedAction {
                pool,
                cmx,
                nullifier,
                to_index: self.index_of(&note),
                ours: Some(note),
                account: None,
                memo: Some(memo_bytes.to_vec()),
                anchor: true,
                by_vault,
                forced: None,
                cave_payment: None,
                cave_reserved: false,
                quarantined: false,
            });
            return Ok(());
        }
        let amount = Fixed(note.value().inner() as i128 * ZAT);
        if let Ok(payment) = memo::decode_cave_payment(&memo_bytes) {
            out.cave_payments.push(CavePaymentOutput {
                txid,
                height,
                output_index,
                amount,
                payment,
            });
            out.actions.push(ScannedAction {
                pool,
                cmx,
                nullifier,
                to_index: self.index_of(&note),
                ours: Some(note),
                account: None,
                memo: Some(memo_bytes.to_vec()),
                anchor: false,
                by_vault,
                forced: None,
                cave_payment: Some(payment),
                cave_reserved: true,
                quarantined: false,
            });
            return Ok(());
        }
        if memo::has_cave_payment_tag(&memo_bytes) {
            if !lenient {
                return Err(ScanError::UnaddressedDeposit(amount));
            }
            out.actions.push(ScannedAction {
                pool,
                cmx,
                nullifier,
                to_index: self.index_of(&note),
                ours: Some(note),
                account: None,
                memo: Some(memo_bytes.to_vec()),
                anchor: false,
                by_vault,
                forced: None,
                cave_payment: None,
                cave_reserved: true,
                quarantined: false,
            });
            return Ok(());
        }
        if let Some(frame) = memo::forced_frame(&memo_bytes) {
            // A submission the sequencer's door refused. The note pays the
            // signer; the frame is the thing that must be applied. A scheme
            // the memo route cannot carry falls through as a memo-less note,
            // for a human to decide.
            if let Some(account) = memo::forced_account(frame) {
                out.deposits.push(ObservedDeposit {
                    txid,
                    account,
                    amount,
                    height,
                    asset: None,
                });
                out.forced.push(ForcedSighting {
                    txid,
                    height,
                    amount,
                    frame: frame.to_vec(),
                });
                out.actions.push(ScannedAction {
                    pool,
                    cmx,
                    nullifier,
                    to_index: self.index_of(&note),
                    ours: Some(note),
                    account: Some(account),
                    memo: Some(memo_bytes.to_vec()),
                    anchor: false,
                    by_vault,
                    forced: Some(frame.to_vec()),
                    cave_payment: None,
                    cave_reserved: false,
                    quarantined: false,
                });
                return Ok(());
            }
        }
        let account = match memo::decode(&memo_bytes) {
            Ok(account) => Some(account),
            // No usable memo. A human may already have said whose this is —
            // by txid, in writing — and otherwise it stops the scan: the
            // money is real and guessing its owner is the one thing not to do.
            Err(_) => match attributions.get(&txid) {
                Some(a) => Some(*a),
                None if lenient => None,
                None => return Err(ScanError::UnaddressedDeposit(amount)),
            },
        };
        if let Some(account) = account {
            out.deposits.push(ObservedDeposit {
                txid,
                account,
                amount,
                height,
                asset: None,
            });
        }
        out.actions.push(ScannedAction {
            pool,
            cmx,
            nullifier,
            to_index: self.index_of(&note),
            ours: Some(note),
            account,
            memo: Some(memo_bytes.to_vec()),
            anchor: false,
            by_vault,
            forced: None,
            cave_payment: None,
            cave_reserved: false,
            quarantined: false,
        });
        Ok(())
    }
}

/// Decide what a transaction's notes to us are.
///
/// - a memo naming an account is a deposit to it;
/// - no memo, in a transaction that **spends our own note**, is change from a
///   payout — held, never credited;
/// - no memo otherwise is a deposit only if a human attributed the txid, and
///   is refused (the amount, for the log) if not.
/// The diversifier index an account's deposits arrive at.
///
/// Domain-separated and deterministic, so anyone holding the viewing key can
/// recompute it from the account a credit names and check the note really
/// arrived there. That is what turns "the operator says this deposit is
/// Alice's" into something a verifier settles for itself.
///
/// Never index zero: that is the vault's own address, where change, anchors
/// and operator top-ups land. Keeping deposits off it is what lets a verifier
/// tell a stranger's money from the vault paying itself, with no note store
/// and no memo.
pub fn deposit_index(account: &AccountId) -> orchard::keys::DiversifierIndex {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"zyn.deposit.index.v1");
    h.update(account);
    let d = h.finalize();
    let mut idx = [0u8; 11];
    idx.copy_from_slice(&d[..11]);
    if idx == [0u8; 11] {
        // Cannot happen twice in the life of the universe, and costs one byte
        // to rule out rather than reason about.
        idx[0] = 1;
    }
    orchard::keys::DiversifierIndex::from(idx)
}

/// The vault's own index: change, anchors, top-ups. Never a deposit.
pub const VAULT_INDEX: [u8; 11] = [0u8; 11];

pub fn classify(
    scanned: &Scanned,
    spends_ours: bool,
    attributed: Option<AccountId>,
    txid: [u8; 32],
    height: u64,
) -> Result<Vec<ObservedDeposit>, Fixed> {
    classify_addressed(
        scanned,
        spends_ours,
        attributed,
        txid,
        height,
        &BTreeMap::new(),
    )
}

/// [`classify`], knowing which deposit addresses have been handed out.
///
/// The address a note arrived at is the strongest signal there is: it was
/// derived for one account, it needs no cooperation from the sender, and a
/// verifier can recompute it. It is therefore tried first. A note at the
/// vault's own index falls through to the old order — memo, then change, then
/// the operator's attribution — so deposits made before per-account addresses
/// keep working.
pub fn classify_addressed(
    scanned: &Scanned,
    spends_ours: bool,
    attributed: Option<AccountId>,
    txid: [u8; 32],
    height: u64,
    handed_out: &BTreeMap<[u8; 11], AccountId>,
) -> Result<Vec<ObservedDeposit>, Fixed> {
    let (mut deposits, held) = classify_held(scanned, spends_ours, attributed, txid, height, handed_out);
    // Callers of this form (the account chain, whose verifiers fetch the
    // transaction by its credit's reference) keep the txid on every credit.
    for d in &mut deposits {
        d.txid = txid;
    }
    match held.first() {
        Some(h) => Err(h.amount),
        None => Ok(deposits),
    }
}

/// The one output of a transaction that is credited under the bare txid.
///
/// It must be a fact of the transaction, never of the pass that reads it: a
/// reference that depended on what else was credited alongside — an output
/// held this pass and attributed the next, a register that has issued more
/// addresses, a replica that has issued none — would credit one output under
/// two references. So a *candidate* is decided from the chain alone: a note
/// of ours that is not an anchor or publication, not a valid Cave payment,
/// and, at the vault's own address, neither a top-up memo nor memo-less
/// change. Whether it is then credited, held, or attributed later does not
/// move it.
///
/// Before BR-8 every output carried the txid, and the ledger kept the first
/// one applied — the lowest-index *deposit* of the transaction. Candidates
/// and deposits can differ (an operator top-up below a deposit in one
/// transaction), so this rule starts at a height per chain and every
/// transaction below it keeps the old one (see [`classify_held_at`]).
pub fn first_candidate(scanned: &Scanned, spends_ours: bool) -> Option<u32> {
    scanned.actions.iter().position(|a| {
        if a.ours.is_none() || a.anchor || a.cave_payment.is_some() {
            return false;
        }
        if a.quarantined || a.cave_reserved {
            return true;
        }
        match a.to_index {
            Some(i) if i != VAULT_INDEX => true,
            _ => match a.account {
                Some(acct) => acct != [0u8; 32],
                None => !spends_ours,
            },
        }
    }).map(|i| i as u32)
}

/// The reference of an output that is not its transaction's first candidate
/// (see [`first_candidate`]). The ledger credits a reference once; with the
/// txid as every output's reference a second output of one transaction — an
/// exchange paying two holders at once — was refused and its ZEC was owed to
/// nobody (BR-8).
pub fn output_ref(txid: &[u8; 32], action: u32) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"zyn.deposit.ref.v2");
    h.update(txid);
    h.update(action.to_be_bytes());
    h.finalize().into()
}

/// A note the vault holds and cannot credit to anyone.
///
/// The money is real and stays in the vault (the note store keeps it, so it
/// counts toward the balance); only its owner is unknown. It is listed for a
/// human to refund or attribute, never guessed at — and never a reason to
/// stop reading the chain, which is what it used to be: one such note from a
/// stranger halted every deposit, anchor and exit behind it (BR-2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Unattributed {
    pub txid: [u8; 32],
    pub height: u64,
    /// The action's position in the transaction (Orchard first, then Ironwood).
    pub action: u32,
    pub amount: Fixed,
    pub why: &'static str,
}

/// [`classify_addressed`], holding what it cannot attribute instead of
/// failing the transaction: the deposits it can credit, and the notes it
/// holds for a human.
pub fn classify_held(
    scanned: &Scanned,
    spends_ours: bool,
    attributed: Option<AccountId>,
    txid: [u8; 32],
    height: u64,
    handed_out: &BTreeMap<[u8; 11], AccountId>,
) -> (Vec<ObservedDeposit>, Vec<Unattributed>) {
    classify_held_at(scanned, spends_ours, attributed, txid, height, handed_out, 0)
}

/// [`classify_held`], choosing the reference rule by height: from
/// `stable_refs_from` on, the bare txid goes to the transaction's
/// [first candidate](first_candidate); below it, to its first credited
/// output, exactly as every credit made before BR-8 was referenced. The
/// node sets the height per chain (`object_ingress::output_refs_from`); a
/// [`Scanner`] that is not told uses the old rule everywhere.
pub fn classify_held_at(
    scanned: &Scanned,
    spends_ours: bool,
    attributed: Option<AccountId>,
    txid: [u8; 32],
    height: u64,
    handed_out: &BTreeMap<[u8; 11], AccountId>,
    stable_refs_from: u64,
) -> (Vec<ObservedDeposit>, Vec<Unattributed>) {
    let mut out: Vec<ObservedDeposit> = Vec::new();
    let mut held = Vec::new();
    // Each deposit with the action it came from; references are given once
    // every output has been classified.
    let mut credited: Vec<u32> = Vec::new();
    let mut push = |out: &mut Vec<ObservedDeposit>, action: u32, d: ObservedDeposit| {
        credited.push(action);
        out.push(d);
    };
    for (i, a) in scanned.actions.iter().enumerate() {
        let Some(note) = &a.ours else { continue };
        if a.anchor || a.cave_payment.is_some() {
            continue;
        }
        let amount = Fixed(note.value().inner() as i128 * ZAT);
        let hold = |why: &'static str| Unattributed { txid, height, action: i as u32, amount, why };
        if a.quarantined {
            held.push(hold("reading its memo failed"));
            continue;
        }
        // Checked before the address on purpose: a malformed Cave instruction
        // must never fall through and become an ordinary credit by address.
        if a.cave_reserved {
            held.push(hold("a malformed Cave payment memo"));
            continue;
        }
        // Arrived at an account's own deposit address: that settles it.
        if let Some(index) = a.to_index.filter(|i| *i != VAULT_INDEX) {
            if let Some(account) = handed_out.get(&index) {
                if *account != [0u8; 32] {
                    push(&mut out, i as u32, ObservedDeposit {
                        txid,
                        account: *account,
                        amount,
                        height,
                        asset: None,
                    });
                }
                continue;
            }
        }
        match (a.account, spends_ours, attributed) {
            // The all-zero account is nobody: a top-up of the vault by the
            // operator (to cover fees), held, never credited.
            (Some(account), _, _) if account == [0u8; 32] => {}
            (None, false, Some(account)) if account == [0u8; 32] => {}
            (Some(account), _, _) => push(&mut out, i as u32, ObservedDeposit {
                txid,
                account,
                amount,
                height,
                asset: None,
            }),
            (None, true, _) => {} // change
            (None, false, Some(account)) => push(&mut out, i as u32, ObservedDeposit {
                txid,
                account,
                amount,
                height,
                asset: None,
            }),
            (None, false, None) => held.push(hold("no Zyn memo and no issued address")),
        }
    }
    let first = if height >= stable_refs_from {
        first_candidate(scanned, spends_ours)
    } else {
        credited.first().copied()
    };
    for (d, action) in out.iter_mut().zip(&credited) {
        if first != Some(*action) {
            d.txid = output_ref(&txid, *action);
        }
    }
    (out, held)
}

/// One shielded action as the vault sees it, in whichever pool it sits.
pub struct ScannedAction {
    pub pool: ValuePool,
    pub cmx: ExtractedNoteCommitment,
    /// The nullifier this action reveals — a note somewhere was spent.
    pub nullifier: orchard::note::Nullifier,
    /// Decrypted, if it is ours.
    pub ours: Option<Note>,
    /// The account its memo names, if it names one.
    pub account: Option<AccountId>,
    /// The memo as decrypted, all 512 bytes, when the note is ours. A wallet
    /// shows it; the vault only reads the account out of it.
    pub memo: Option<Vec<u8>>,
    /// The diversifier index the note arrived at, when the key can recover
    /// it. Zero is the vault's own address; anything else is one account's
    /// deposit address, and says whose the money is without a memo.
    pub to_index: Option<[u8; 11]>,
    /// The note carries a Zyn anchor or publication memo
    /// (`memo::is_anchor`). Never a deposit, never change. Evidence only when
    /// [`Self::by_vault`] too: anyone can pay the vault that memo.
    pub anchor: bool,
    /// The vault's outgoing viewing key recovers this output: the vault, or
    /// someone holding its full viewing key, built the transaction. Stops a
    /// stranger planting an anchor; it is not spend authority, which only the
    /// custodians' anchor certificate shows. Always false for an output that
    /// is not ours.
    pub by_vault: bool,
    /// A signed submission the memo carried (`memo::forced_frame`). The note's
    /// value is a deposit to the signer; the frame is for the sequencer to
    /// apply and for a replica to hold it to.
    pub forced: Option<Vec<u8>>,
    /// A purpose-bound Cave payment. It is surfaced to Cave and is never an
    /// ordinary account credit, even if it arrived at an issued address.
    pub cave_payment: Option<memo::CavePaymentMemo>,
    /// The memo claimed the Cave namespace. If `cave_payment` is absent it was
    /// malformed, and the note is held rather than credited by address.
    pub cave_reserved: bool,
    /// Reading this transaction's memos panicked, so nothing was read from
    /// them: the note is the vault's and is kept, and it is held for a human
    /// rather than credited to anyone (see [`Scanner::scan_guarded`]).
    pub quarantined: bool,
}

/// One purpose-bound Cave payment as seen in canonical transaction order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CavePaymentOutput {
    pub txid: [u8; 32],
    pub height: u64,
    /// Orchard actions first, followed by Ironwood actions, each in serialized
    /// bundle order. This makes a stable output coordinate within the txid.
    pub output_index: u32,
    pub amount: Fixed,
    pub payment: memo::CavePaymentMemo,
}

/// A Cave payment with its complete canonical position in a Zcash block.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CavePaymentSighting {
    pub txid: [u8; 32],
    pub height: u64,
    pub tx_index: u32,
    pub output_index: u32,
    pub amount: Fixed,
    pub payment: memo::CavePaymentMemo,
}

/// One forced intent as seen on the chain.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ForcedSighting {
    pub txid: [u8; 32],
    pub height: u64,
    pub amount: Fixed,
    pub frame: Vec<u8>,
}

/// One anchor self-send as the vault sees it on the chain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AnchorSighting {
    pub height: u64,
    pub txid: [u8; 32],
    /// The anchor memo, exactly `memo::ANCHOR_LEN` bytes.
    pub memo: [u8; memo::ANCHOR_LEN],
}

/// The anchors one scanned transaction carries: only outputs the vault itself
/// sent. Anyone can pay the vault a note with an anchor memo, and one counted
/// here made honest replicas report a disagreement, or paired with a forged
/// journal (LF-4).
pub fn anchor_sightings(scanned: &Scanned, height: u64, txid: [u8; 32]) -> Vec<AnchorSighting> {
    let mut found = Vec::new();
    for a in scanned.actions.iter().filter(|a| a.anchor && a.by_vault) {
        let Some(m) = &a.memo else { continue };
        let mut memo = [0u8; memo::ANCHOR_LEN];
        memo.copy_from_slice(&m[..memo::ANCHOR_LEN]);
        found.push(AnchorSighting { height, txid, memo });
    }
    found
}

/// One transaction's actions and deposits.
#[derive(Default)]
pub struct Scanned {
    pub deposits: Vec<ObservedDeposit>,
    pub actions: Vec<ScannedAction>,
    /// Forced intents this transaction carried.
    pub forced: Vec<ForcedSighting>,
    /// Valid Cave payments, excluded from `deposits` by construction.
    pub cave_payments: Vec<CavePaymentOutput>,
}

/// Scanning a range of blocks for deposits to this vault.
///
/// # Why this is bounded, and why it starts somewhere
///
/// Trial decryption costs one attempt per action in every transaction in every
/// block. Over a chain hundreds of thousands of blocks long that is not a slow
/// scan, it is one that never finishes — so a scan has a **floor** (the height
/// the vault was created at; nothing before it can be ours) and a **ceiling**
/// (how many blocks one pass will read).
///
/// Both are operational settings rather than a policy: the watcher makes no
/// progress on failure and the next pass repeats the same range, so a scan cut
/// short is resumed rather than lost.
pub struct Scanner {
    keys: VaultKeys,
    /// Never look below here. A vault cannot have been paid before it existed.
    from_height: u64,
    /// The most blocks one pass will read.
    max_blocks: u64,
    /// Blocks behind the tip the trees stop at. See [`Self::with_tree_lag`].
    tree_lag: u64,
    /// The note trees, one per pool, fed with every commitment the scan
    /// passes over. Shared with the settler, which witnesses spends against
    /// them. `None` for a deposit-only vault.
    notes: Option<PoolStores>,
    /// `txid -> account` for deposits that carry no memo, written by a human.
    attributions: BTreeMap<[u8; 32], AccountId>,
    /// `diversifier index -> account`: the deposit addresses handed out.
    /// Shared, because addresses are issued by the RPC while the scan runs.
    /// Nothing here is trusted — it says which account to credit, and a
    /// verifier rederives the index from that account and checks the note.
    addresses: Arc<Mutex<BTreeMap<[u8; 11], AccountId>>>,
    /// From this height, a transaction's bare-txid output is its first
    /// candidate; below it, its first credited output (see
    /// [`classify_held_at`]). `u64::MAX` until told: the old rule.
    stable_refs_from: u64,
}

/// Run `scan`; if it panics, say so and run `quarantined` instead. See
/// [`Scanner::scan_guarded`].
fn contained<T>(
    scan: impl FnOnce() -> Result<T, ScanError>,
    quarantined: impl FnOnce() -> Result<T, ScanError>,
    txid: [u8; 32],
    height: u64,
) -> Result<Option<T>, ScanRangeError> {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    match catch_unwind(AssertUnwindSafe(scan)) {
        Ok(Ok(s)) => Ok(Some(s)),
        Ok(Err(ScanError::Unreadable { version, why })) => Err(ScanRangeError::Unreadable { txid, height, version, why }),
        Ok(Err(_)) => Ok(None),
        Err(_) => {
            let hex: String = txid.iter().rev().map(|b| format!("{b:02x}")).collect();
            eprintln!("zyn-custody: scanning {hex} at {height} panicked; its notes are kept and held, its memos unread");
            match catch_unwind(AssertUnwindSafe(quarantined)) {
                Ok(Ok(s)) => Ok(Some(s)),
                Ok(Err(_)) => Ok(None),
                // Its commitments cannot be read either, and a tree that
                // skipped them would be a different tree: stop here.
                Err(_) => Err(ScanRangeError::Rpc(crate::zebra::RpcError::Malformed(
                    "a transaction that cannot be scanned at all",
                ))),
            }
        }
    }
}

/// The vault's two commitment trees.
#[derive(Clone)]
pub struct PoolStores {
    pub orchard: Arc<Mutex<NoteStore>>,
    pub ironwood: Arc<Mutex<NoteStore>>,
}

impl PoolStores {
    pub fn of(&self, pool: ValuePool) -> &Arc<Mutex<NoteStore>> {
        match pool {
            ValuePool::Orchard => &self.orchard,
            ValuePool::Ironwood => &self.ironwood,
        }
    }
    /// The lowest height both trees are complete to.
    pub fn synced_to(&self) -> Option<u64> {
        let a = self.orchard.lock().ok()?.synced_to()?;
        let b = self.ironwood.lock().ok()?.synced_to()?;
        Some(a.min(b))
    }
}

#[derive(Debug)]
pub enum ScanRangeError {
    Rpc(crate::zebra::RpcError),
    /// A transaction the walk cannot read for certain (see
    /// [`ScanError::Unreadable`]). The walk stops before its block: a tree
    /// that skipped its commitments would name roots the chain never had,
    /// and deposits in it would go unseen. A build that reads it resumes.
    Unreadable { txid: [u8; 32], height: u64, version: u32, why: &'static str },
    // There is no "unattributable" error any more: such a note is held and
    // returned beside the result ([`Observed`](crate::zebra::Observed)'s
    // pass in [`Scanner::observe`], [`Synced::held`]), so a caller cannot
    // finish a pass without being handed it (BR-2).
}

/// How far [`Scanner::sync_notes`] walked, and what it held on the way.
#[must_use = "held notes are money nobody has been credited for: record them"]
#[derive(Debug, Default)]
pub struct Synced {
    pub to: u64,
    pub held: Vec<Unattributed>,
}

/// What [`Scanner::observe`] saw: the snapshot the watcher reads, and the
/// notes it held because nobody can be credited for them.
#[must_use = "held notes are money nobody has been credited for: record them"]
pub struct Seen {
    pub observed: crate::zebra::Observed,
    pub held: Vec<Unattributed>,
}

impl core::fmt::Display for ScanRangeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ScanRangeError::Rpc(e) => write!(f, "{e}"),
            ScanRangeError::Unreadable { txid, height, version, why } => {
                let hex: String = txid.iter().rev().map(|b| format!("{b:02x}")).collect();
                write!(
                    f,
                    "transaction {hex} at height {height} (v{version}) cannot be read: {why}; the note walk waits before that block for a build that reads it (ZEC deposits and anchors wait with it)"
                )
            }
        }
    }
}

impl From<crate::zebra::RpcError> for ScanRangeError {
    fn from(e: crate::zebra::RpcError) -> Self {
        ScanRangeError::Rpc(e)
    }
}

impl Scanner {
    /// Share a note tree with this scanner. Every commitment it passes over
    /// is appended, ours are held, and a block is appended once however many
    /// times it is re-read.
    pub fn with_notes(mut self, notes: PoolStores) -> Scanner {
        self.notes = Some(notes);
        self
    }

    /// Deposits without a memo that a human has assigned, by txid. The file
    /// is the audit trail; the scanner only reads it.
    pub fn with_attributions(mut self, attributions: BTreeMap<[u8; 32], AccountId>) -> Scanner {
        self.attributions = attributions;
        self
    }

    /// Share the register of deposit addresses that have been handed out.
    pub fn with_addresses(
        mut self,
        addresses: Arc<Mutex<BTreeMap<[u8; 11], AccountId>>>,
    ) -> Scanner {
        self.addresses = addresses;
        self
    }

    pub fn notes(&self) -> Option<&PoolStores> {
        self.notes.as_ref()
    }

    pub fn from_height(&self) -> u64 {
        self.from_height
    }

    pub fn new(keys: VaultKeys, from_height: u64, max_blocks: u64) -> Scanner {
        Scanner {
            keys,
            from_height,
            max_blocks: max_blocks.max(1),
            notes: None,
            attributions: BTreeMap::new(),
            addresses: Arc::new(Mutex::new(BTreeMap::new())),
            tree_lag: 0,
            stable_refs_from: u64::MAX,
        }
    }

    /// The height the stable reference rule starts at (see
    /// [`classify_held_at`]).
    pub fn with_stable_refs_from(mut self, height: u64) -> Scanner {
        self.stable_refs_from = height;
        self
    }

    /// Scan one transaction, surviving a panic in the scan itself.
    ///
    /// A panic while reading a stranger's memo used to kill the sync thread,
    /// poison the note stores and recur on every restart (BR-1). Contained
    /// here, the transaction is scanned again without reading any memo: its
    /// commitments still go into the tree, its notes stay the vault's, and
    /// they are held for a human. `None` means the bytes are not a
    /// transaction this branch reads — not ours, as before.
    pub fn scan_guarded(&self, raw: &[u8], txid: [u8; 32], height: u64) -> Result<Option<Scanned>, ScanRangeError> {
        contained(
            || self.keys.scan_actions_lenient(raw, txid, height),
            || self.keys.scan_actions_quarantined(raw, txid, height),
            txid,
            height,
        )
    }

    /// A lenient scan for the walks that only look (forced intents, Cave
    /// payments, anchors): a transaction that is not one is passed over, one
    /// that cannot be read for certain stops the walk.
    fn lenient_or_stop(&self, raw: &[u8], txid: [u8; 32], height: u64) -> Result<Option<Scanned>, ScanRangeError> {
        match self.keys.scan_actions_lenient(raw, txid, height) {
            Ok(s) => Ok(Some(s)),
            Err(ScanError::Unreadable { version, why }) => Err(ScanRangeError::Unreadable { txid, height, version, why }),
            Err(_) => Ok(None),
        }
    }

    /// Feed the note trees only with blocks at least this deep. A block at
    /// the tip can be reorganised away, and a tree that appended it names
    /// roots the chain never had — every witness built on it is refused. The
    /// deposit watcher applies the same depth before crediting; the tree
    /// must apply it before *believing*.
    pub fn with_tree_lag(mut self, blocks: u64) -> Scanner {
        self.tree_lag = blocks;
        self
    }

    pub fn address(&self, index: u32, network: NetworkType) -> String {
        self.keys.address(index, network)
    }

    /// Read the chain once and answer from the result.
    ///
    /// The returned snapshot reports a tip of the **last height actually
    /// scanned**, not the chain's real tip. That is deliberate: the watcher
    /// derives its safe height from the tip it is given, and telling it about
    /// blocks this pass never opened would let it mark them scanned.
    pub fn observe(
        &self,
        zebra: &crate::zebra::Zebra,
        from: u64,
    ) -> Result<Seen, ScanRangeError> {
        let chain_tip = zebra.block_count()?;
        let start = from.max(self.from_height);
        let end = chain_tip.min(start.saturating_add(self.max_blocks).saturating_sub(1));
        if end < start {
            return Ok(Seen { observed: crate::zebra::Observed::new(chain_tip.min(end), Vec::new()), held: Vec::new() });
        }

        let mut found = Vec::new();
        let mut held = Vec::new();
        let mut forced = Vec::new();
        // The trees first, and **contiguously**: from where they stopped to
        // the ceiling the lag allows, whatever range the deposit scan wants.
        // A tree is only a tree if every commitment is in it, in order; a
        // block appended after a gap is a different tree with a root the
        // chain never had. The deposit range below may overlap or not — the
        // watcher deduplicates by txid, so a deposit seen twice is credited
        // once.
        let mut fed: Option<(u64, u64)> = None;
        if let Some(store) = &self.notes {
            let tree_ceiling = chain_tip.saturating_sub(self.tree_lag);
            let tree_from = store
                .synced_to()
                .map(|h| h + 1)
                .unwrap_or(self.from_height)
                .max(self.from_height);
            let tree_to =
                tree_ceiling.min(tree_from.saturating_add(self.max_blocks).saturating_sub(1));
            if tree_from <= tree_to {
                for height in tree_from..=tree_to {
                    let (d, f, h) = self.feed_block(zebra, store, height)?;
                    found.extend(d);
                    held.extend(h);
                    forced.extend(f);
                }
                fed = Some((tree_from, tree_to));
            }
        }
        for height in start..=end {
            if fed
                .map(|(a, b)| height >= a && height <= b)
                .unwrap_or(false)
            {
                continue; // read once already, above
            }
            // One request for the whole block. Fetching each transaction
            // separately cost a round-trip and a JSON parse apiece, which
            // is what made a rescan take hours (A115).
            for (txid, raw) in zebra.block_transactions(height)? {
                // A transaction we cannot parse is not our problem: the
                // chain contains every version there has ever been.
                let Some(scanned) = self.scan_guarded(&raw, txid, height)? else {
                    continue;
                };
                // The tree has this block already (the settler fed it to
                // build an anchor), so its spends are applied — but the store
                // remembers which nullifiers were ours, and that is what
                // tells our own change from a stranger's memo-less deposit.
                let spends_ours = match &self.notes {
                    Some(stores) => scanned.actions.iter().any(|a| {
                        stores
                            .of(a.pool)
                            .lock()
                            .map(|s| s.holds_nullifier(&a.nullifier, self.keys.fvk()))
                            .unwrap_or(false)
                    }),
                    None => false,
                };
                // Read in place, not cloned: the map holds every address ever
                // handed out, and a copy per transaction made each block's
                // scan as slow as the map was long (BR-10).
                let addresses = self.addresses.lock();
                let none = BTreeMap::new();
                let handed_out = addresses.as_deref().unwrap_or(&none);
                let (deposits, h) = classify_held_at(
                    &scanned,
                    spends_ours,
                    self.attributions.get(&txid).copied(),
                    txid,
                    height,
                    handed_out,
                    self.stable_refs_from,
                );
                found.extend(deposits);
                held.extend(h);
                forced.extend(scanned.forced);
            }
        }
        let mut observed = crate::zebra::Observed::new(end, found);
        observed.set_forced(forced);
        Ok(Seen { observed, held })
    }

    /// Forced intents between `from` and `to` inclusive, in chain order. What
    /// a replica runs: it holds the sequencer to every one of them.
    pub fn forced(
        &self,
        zebra: &crate::zebra::Zebra,
        from: u64,
        to: u64,
    ) -> Result<(u64, Vec<ForcedSighting>), ScanRangeError> {
        let start = from.max(self.from_height);
        let end = to.min(start.saturating_add(self.max_blocks).saturating_sub(1));
        let mut found = Vec::new();
        if end < start {
            return Ok((to.min(end), found));
        }
        for height in start..=end {
            // One request for the whole block. Fetching each transaction
            // separately cost a round-trip and a JSON parse apiece, which
            // is what made a rescan take hours (A115).
            for (txid, raw) in zebra.block_transactions(height)? {
                let Some(scanned) = self.lenient_or_stop(&raw, txid, height)? else {
                    continue;
                };
                found.extend(scanned.forced);
            }
        }
        Ok((end, found))
    }

    /// Purpose-bound Cave payments between `from` and `to`, in canonical
    /// block/transaction/output order. The ordinary bridge excludes these
    /// notes from account credits; Cave consumes this independent view.
    pub fn cave_payments(
        &self,
        zebra: &crate::zebra::Zebra,
        from: u64,
        to: u64,
    ) -> Result<(u64, Vec<CavePaymentSighting>), ScanRangeError> {
        let start = from.max(self.from_height);
        let end = to.min(start.saturating_add(self.max_blocks).saturating_sub(1));
        let mut found = Vec::new();
        if end < start {
            return Ok((to.min(end), found));
        }
        for height in start..=end {
            for (tx_index, txid_hex) in zebra.block_txids(height)?.into_iter().enumerate() {
                let raw = zebra.raw_transaction_bytes(&txid_hex)?;
                let Some(txid) = txid_bytes(&txid_hex) else {
                    continue;
                };
                let Some(scanned) = self.lenient_or_stop(&raw, txid, height)? else {
                    continue;
                };
                let tx_index = u32::try_from(tx_index).map_err(|_| {
                    ScanRangeError::Rpc(crate::zebra::RpcError::Malformed(
                        "too many transactions in one block",
                    ))
                })?;
                found.extend(
                    scanned
                        .cave_payments
                        .into_iter()
                        .map(|output| CavePaymentSighting {
                            txid: output.txid,
                            height: output.height,
                            tx_index,
                            output_index: output.output_index,
                            amount: output.amount,
                            payment: output.payment,
                        }),
                );
            }
        }
        Ok((end, found))
    }

    /// The vault's anchor self-sends between `from` and `to` inclusive, in
    /// chain order. Bounded by `max_blocks` like [`Self::observe`]; the
    /// caller advances from the last height returned.
    ///
    /// What a replica runs: it needs the viewing key and a node, and nothing
    /// from the sequencer.
    pub fn anchors(
        &self,
        zebra: &crate::zebra::Zebra,
        from: u64,
        to: u64,
    ) -> Result<(u64, Vec<AnchorSighting>), ScanRangeError> {
        let start = from.max(self.from_height);
        let end = to.min(start.saturating_add(self.max_blocks).saturating_sub(1));
        let mut found = Vec::new();
        if end < start {
            return Ok((to.min(end), found));
        }
        for height in start..=end {
            // One request for the whole block. Fetching each transaction
            // separately cost a round-trip and a JSON parse apiece, which
            // is what made a rescan take hours (A115).
            for (txid, raw) in zebra.block_transactions(height)? {
                let Some(scanned) = self.lenient_or_stop(&raw, txid, height)? else {
                    continue;
                };
                found.extend(anchor_sightings(&scanned, height, txid));
            }
        }
        Ok((end, found))
    }

    /// Replace a diverged tree with one seeded from the node's frontier at the
    /// vault's birth, then walk every block again. Returns what the old tree
    /// had appended and what the node has at the same height — the number
    /// that says whether a block was fed twice, skipped, or reorganised.
    pub fn reseed(
        &self,
        zebra: &crate::zebra::Zebra,
        pool: ValuePool,
        to: u64,
    ) -> Result<(u64, u64, u64, Vec<Unattributed>), ScanRangeError> {
        let Some(stores) = &self.notes else {
            return Ok((0, 0, 0, Vec::new()));
        };
        let seed_height = self.from_height.saturating_sub(1);
        let store = stores.of(pool);
        let (old_appended, old_at) = {
            let s = store.lock().map_err(|_| {
                ScanRangeError::Rpc(crate::zebra::RpcError::Malformed("note store poisoned"))
            })?;
            (s.appended(), s.synced_to().unwrap_or(seed_height))
        };
        // What the node has at the height the old tree claimed.
        let at_node = zebra.tree_state_of(old_at, pool)?;
        let node_count = NoteStore::from_frontier(&at_node.final_state, old_at)
            .map(|s| s.appended())
            .unwrap_or(0);
        let ts = zebra.tree_state_of(seed_height, pool)?;
        let fresh = NoteStore::from_frontier(&ts.final_state, seed_height).map_err(|_| {
            ScanRangeError::Rpc(crate::zebra::RpcError::Malformed(
                "cannot seed from the node's frontier",
            ))
        })?;
        {
            let mut s = store.lock().map_err(|_| {
                ScanRangeError::Rpc(crate::zebra::RpcError::Malformed("note store poisoned"))
            })?;
            *s = fresh;
        }
        // Both trees walk together in `feed_block`; bring the other pool to the
        // same start so a block is never half-fed.
        let other = match pool {
            ValuePool::Orchard => ValuePool::Ironwood,
            ValuePool::Ironwood => ValuePool::Orchard,
        };
        let ts2 = zebra.tree_state_of(seed_height, other)?;
        if let Ok(fresh2) = NoteStore::from_frontier(&ts2.final_state, seed_height) {
            if let Ok(mut s) = stores.of(other).lock() {
                *s = fresh2;
            }
        }
        let mut synced = seed_height;
        let mut held = Vec::new();
        while synced < to {
            let step = self.sync_notes(zebra, to)?;
            synced = step.to;
            held.extend(step.held);
        }
        Ok((old_appended, node_count, old_at, held))
    }

    /// Feed the tree, and only the tree, from where it is up to `to`.
    ///
    /// For a restart: the deposit watcher resumes above its own progress, but
    /// the tree needs every commitment from the vault's frontier onward, so
    /// this walks the gap without crediting anything. Bounded like `observe`;
    /// call until it reports `to`.
    pub fn sync_notes(&self, zebra: &crate::zebra::Zebra, to: u64) -> Result<Synced, ScanRangeError> {
        let Some(store) = &self.notes else {
            return Ok(Synced { to, held: Vec::new() });
        };
        let start = store
            .synced_to()
            .map(|h| h + 1)
            .unwrap_or(self.from_height)
            .max(self.from_height);
        let end = to.min(start.saturating_add(self.max_blocks).saturating_sub(1));
        if end < start {
            return Ok(Synced { to: to.min(start.saturating_sub(1)), held: Vec::new() });
        }
        let mut held = Vec::new();
        for height in start..=end {
            held.extend(self.feed_block(zebra, store, height)?.2);
        }
        Ok(Synced { to: end, held })
    }

    /// Append every commitment in one block, all or nothing.
    fn feed_block(
        &self,
        zebra: &crate::zebra::Zebra,
        stores: &PoolStores,
        height: u64,
    ) -> Result<(Vec<ObservedDeposit>, Vec<ForcedSighting>, Vec<Unattributed>), ScanRangeError> {
        let poisoned =
            || ScanRangeError::Rpc(crate::zebra::RpcError::Malformed("note store poisoned"));
        let done = |o: &NoteStore, i: &NoteStore| match (o.synced_to(), i.synced_to()) {
            (Some(a), Some(b)) => height <= a.min(b),
            _ => false,
        };
        {
            let o = stores.orchard.lock().map_err(|_| poisoned())?;
            let i = stores.ironwood.lock().map_err(|_| poisoned())?;
            if done(&o, &i) {
                return Ok((Vec::new(), Vec::new(), Vec::new())); // already in
            }
        }
        // Read and decrypt the whole block — every memo decoded — before
        // taking the note stores. A panic in a stranger's memo used to happen
        // under both locks and poison them (BR-1); the network round-trip
        // and the trial decryption no longer hold up anyone waiting on the
        // stores either (A162).
        //
        // Lenient here, and strict below, once we know what the transaction
        // is: one that spends our own note is one we sent, and a note it
        // returns to us is **change** — held, never credited, never a reason
        // to stop.
        let mut block = Vec::new();
        // One request for the whole block. Fetching each transaction
        // separately cost a round-trip and a JSON parse apiece, which is what
        // made a rescan take hours (A115).
        for (txid, raw) in zebra.block_transactions(height)? {
            if let Some(scanned) = self.scan_guarded(&raw, txid, height)? {
                block.push((txid, scanned));
            }
        }
        // The same rule as the deposit pass: a payment to an address this
        // vault handed out belongs to its account, memo or not. Using the
        // memo-only rule here stopped the tree walk on the very deposits
        // per-account addresses exist to accept — a faucet or exchange paying
        // without a memo (23 Sep, testnet).
        let handed_out = self.addresses.lock().map(|m| m.clone()).unwrap_or_default();

        let mut o = stores.orchard.lock().map_err(|_| poisoned())?;
        let mut i = stores.ironwood.lock().map_err(|_| poisoned())?;
        if done(&o, &i) {
            return Ok((Vec::new(), Vec::new(), Vec::new())); // fed while we were reading
        }
        o.begin_block(height);
        i.begin_block(height);
        // Everything below either completes the block or rewinds it. A block
        // half-appended would shift every later position by the missing tail
        // and every witness with it.
        let mut held = Vec::new();
        let result = (|| {
            let mut deposits = Vec::new();
            let mut forced = Vec::new();
            for (txid, scanned) in block {
                let spends_ours = scanned.actions.iter().any(|a| match a.pool {
                    ValuePool::Orchard => o.holds_nullifier(&a.nullifier, self.keys.fvk()),
                    ValuePool::Ironwood => i.holds_nullifier(&a.nullifier, self.keys.fvk()),
                });
                // A note whose nullifier is on the chain is gone, whoever
                // spent it (only we can). Forgetting it here, from the chain,
                // is what keeps a rebuilt tree from offering a spent note to
                // the next payout.
                for a in &scanned.actions {
                    let s = match a.pool {
                        ValuePool::Orchard => &mut o,
                        ValuePool::Ironwood => &mut i,
                    };
                    s.spend_nullifier(&a.nullifier, self.keys.fvk());
                }
                // What cannot be attributed is held — the note still goes in
                // the store below — and the walk carries on (BR-2).
                let (d, h) = classify_held_at(
                    &scanned,
                    spends_ours,
                    self.attributions.get(&txid).copied(),
                    txid,
                    height,
                    &handed_out,
                    self.stable_refs_from,
                );
                deposits.extend(d);
                held.extend(h);
                forced.extend(scanned.forced.iter().cloned());
                for a in scanned.actions {
                    let s = match a.pool {
                        ValuePool::Orchard => &mut o,
                        ValuePool::Ironwood => &mut i,
                    };
                    let pos = s.append(&a.cmx, a.ours.is_some());
                    if let (Some(note), Some(pos)) = (a.ours, pos) {
                        s.hold(note, pos, height, txid);
                    }
                }
            }
            Ok((deposits, forced))
        })();
        match result {
            Ok(d) => {
                o.finish_block(height);
                i.finish_block(height);
                Ok((d.0, d.1, held))
            }
            Err(e) => {
                o.rewind();
                i.rewind();
                Err(e)
            }
        }
    }
}

/// A txid is displayed big-endian and stored little-endian, so the hex a node
/// prints is the reverse of the bytes a transaction commits to.
fn txid_bytes(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    out.reverse();
    Some(out)
}

/// Deposits found across a range of blocks, ready to hand the watcher.
pub fn collect(deposits: Vec<ObservedDeposit>) -> BTreeMap<u64, Vec<ObservedDeposit>> {
    let mut by_height: BTreeMap<u64, Vec<ObservedDeposit>> = BTreeMap::new();
    for d in deposits {
        by_height.entry(d.height).or_default().push(d);
    }
    by_height
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> VaultKeys {
        VaultKeys::from_spending_key([7u8; 32]).expect("a valid spending key")
    }

    #[test]
    fn a_vault_has_an_orchard_only_unified_address() {
        let a = keys().address(0, NetworkType::Test);
        // Testnet unified addresses are `utest1...`.
        assert!(
            a.starts_with("utest1"),
            "not a testnet unified address: {}",
            a
        );
        // Different diversifier indices give different addresses, which is
        // what per-account deposit addressing would use.
        assert_ne!(
            keys().address(0, NetworkType::Test),
            keys().address(1, NetworkType::Test)
        );
    }

    #[test]
    fn the_same_key_always_derives_the_same_address() {
        assert_eq!(
            keys().address(0, NetworkType::Test),
            keys().address(0, NetworkType::Test)
        );
        let other = VaultKeys::from_spending_key([8u8; 32]).unwrap();
        assert_ne!(
            keys().address(0, NetworkType::Test),
            other.address(0, NetworkType::Test)
        );
    }

    /// **S10**, at the widest input surface we have: every transaction on a
    /// public chain is fed to this, including whatever an attacker mines.
    #[test]
    fn junk_bytes_are_refused_rather_than_fatal() {
        let k = keys();
        assert_eq!(
            k.scan_transaction(&[], [0u8; 32], 1),
            Err(ScanError::Undecodable)
        );
        // 0xFFFFFFFF claims an overwintered version far past v7: never
        // skipped (a real one would be a network upgrade this build
        // predates), and never a panic.
        assert!(matches!(
            k.scan_transaction(&[0xFF; 9], [0u8; 32], 1),
            Err(ScanError::Unreadable { version: 0x7FFF_FFFF, .. })
        ));
        for n in 0..64 {
            let junk = vec![0xABu8; n];
            let _ = k.scan_transaction(&junk, [0u8; 32], 1);
        }
    }

    /// NU8: a v7 transaction's Ironwood actions reach the scan, every
    /// commitment in order, as zcash_primitives 0.30 could never give them.
    #[test]
    fn v7_actions_reach_the_trees() {
        let k = keys();
        for (height, raw) in crate::txread::tests::mainnet() {
            let s = k.scan_actions_lenient(&raw, [1u8; 32], height).unwrap();
            let want = crate::txread::read_v7(&raw).unwrap().ironwood;
            assert_eq!(s.actions.len(), want.len(), "block {height}");
            for (a, w) in s.actions.iter().zip(&want) {
                assert_eq!(a.pool, ValuePool::Ironwood);
                assert_eq!(a.cmx, *w.cmx());
                assert!(a.ours.is_none(), "a stranger's note");
            }
        }
    }

    /// NU8 also re-labels v5 and v6: same format, its own branch id in the
    /// header. A build without NU8 skipped every one of them.
    #[test]
    fn a_v6_under_nu8_is_read() {
        let line = include_str!("testdata/v6-nu8-mainnet.txt").lines().find(|l| !l.starts_with('#')).unwrap();
        let f: Vec<&str> = line.split(' ').collect();
        let unhex = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
        let raw = unhex(f[4]);
        assert_eq!(&raw[8..12], &0x42e1_3092u32.to_le_bytes());
        let s = keys().scan_actions_lenient(&raw, [1u8; 32], f[0].parse().unwrap()).unwrap();
        let want: Vec<Vec<u8>> = f[3].split(',').map(|p| unhex(p.split_once(':').unwrap().1)).collect();
        let got: Vec<Vec<u8>> = s.actions.iter().map(|a| a.cmx.to_bytes().to_vec()).collect();
        assert_eq!(got, want);
        assert!(s.actions.iter().all(|a| a.pool == ValuePool::Ironwood));
        // The same transaction under a branch nobody knows stops the walk.
        let mut alien = raw.clone();
        alien[8..12].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        assert!(matches!(keys().scan_actions_lenient(&alien, [1u8; 32], 1), Err(ScanError::Unreadable { version: 6, .. })));
    }

    #[test]
    fn an_unreadable_v7_or_a_v8_stops_a_walk_rather_than_being_skipped() {
        let k = keys();
        let (height, mut raw) = crate::txread::tests::mainnet().remove(1);
        raw.truncate(raw.len() - 1);
        assert!(matches!(
            k.scan_actions_lenient(&raw, [2u8; 32], height),
            Err(ScanError::Unreadable { version: 7, .. })
        ));
        let v8 = [0x08, 0, 0, 0x80, 0, 0, 0, 0];
        assert!(matches!(k.scan_actions_lenient(&v8, [2u8; 32], 9), Err(ScanError::Unreadable { version: 8, .. })));
        let stopped = contained::<u32>(|| Err(ScanError::Unreadable { version: 8, why: "x" }), || Ok(1), [3u8; 32], 9);
        assert!(matches!(stopped, Err(ScanRangeError::Unreadable { height: 9, version: 8, .. })));
        assert!(stopped.unwrap_err().to_string().contains("waits before that block"));
    }

    #[test]
    fn deposits_group_by_height() {
        let d = |h: u64, n: u8| ObservedDeposit {
            txid: [n; 32],
            account: [n; 32],
            amount: Fixed::whole(1),
            height: h,
            asset: None,
        };
        let m = collect(vec![d(5, 1), d(5, 2), d(7, 3)]);
        assert_eq!(m[&5].len(), 2);
        assert_eq!(m[&7].len(), 1);
    }
}

/// Proving that trial decryption actually works, without a proving key.
///
/// A real deposit arrives inside a proved Orchard bundle, which a test cannot
/// build cheaply. What it *can* build is the ciphertext and the domain that
/// decrypts it — which is the part this module is responsible for. The bundle
/// around it is Zcash's problem and Zcash tests it.
#[cfg(test)]
mod roundtrip {
    use super::*;
    use orchard::note::{ExtractedNoteCommitment, Nullifier, RandomSeed, Rho};
    use orchard::note_encryption::{CompactAction, OrchardDomain};
    use orchard::value::NoteValue;
    use zcash_note_encryption::{
        Domain, EphemeralKeyBytes, NoteEncryption, ShieldedOutput, COMPACT_NOTE_SIZE,
        ENC_CIPHERTEXT_SIZE,
    };
    use zyn_vm::spec::AccountId;

    /// The full-size output a real `Action` provides. A `CompactAction` carries
    /// only 52 bytes — enough for the note, never enough for the memo, and the
    /// memo is where the account lives.
    struct FullOutput {
        epk: EphemeralKeyBytes,
        cmx: [u8; 32],
        enc: [u8; ENC_CIPHERTEXT_SIZE],
    }

    impl ShieldedOutput<OrchardDomain, ENC_CIPHERTEXT_SIZE> for FullOutput {
        fn ephemeral_key(&self) -> EphemeralKeyBytes {
            self.epk.clone()
        }
        fn cmstar_bytes(&self) -> [u8; 32] {
            self.cmx
        }
        fn enc_ciphertext(&self) -> &[u8; ENC_CIPHERTEXT_SIZE] {
            &self.enc
        }
    }

    fn deposit_to(keys: &VaultKeys, account: AccountId, zat: u64) -> (FullOutput, OrchardDomain) {
        let mut memo = [0u8; 512];
        let encoded = memo::encode(&account);
        memo[..encoded.len()].copy_from_slice(&encoded);
        output_with_memo(keys, memo, zat)
    }

    fn output_with_memo(
        keys: &VaultKeys,
        memo: [u8; 512],
        zat: u64,
    ) -> (FullOutput, OrchardDomain) {
        let recipient = keys.fvk.address_at(0u32, Scope::External);
        let nf = Nullifier::from_bytes(&[9u8; 32]).unwrap();
        let rho = Rho::from_bytes(&nf.to_bytes()).unwrap();
        let rseed = RandomSeed::from_bytes([4u8; 32], &rho).unwrap();
        let note = orchard::Note::from_parts(
            recipient,
            NoteValue::from_raw(zat),
            rho,
            rseed,
            orchard::note::NoteVersion::V2,
        )
        .unwrap();

        let ne = NoteEncryption::<OrchardDomain>::new(None, note, memo);
        let enc = ne.encrypt_note_plaintext();
        let epk = <OrchardDomain as Domain>::epk_bytes(ne.epk());
        let cmx_note = ExtractedNoteCommitment::from(note.commitment());
        let cmx = cmx_note.to_bytes();

        let mut compact = [0u8; COMPACT_NOTE_SIZE];
        compact.copy_from_slice(&enc[..COMPACT_NOTE_SIZE]);
        let ca = CompactAction::from_parts(nf, cmx_note, epk.clone(), compact);
        (
            FullOutput { epk, cmx, enc },
            OrchardDomain::for_compact_action(&ca),
        )
    }

    /// The whole point: a shielded payment to the vault is found, its value
    /// read, and the account recovered from the memo.
    #[test]
    fn a_shielded_deposit_is_found_and_attributed() {
        let keys = VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let account: AccountId = [0x5A; 32];
        let (out, domain) = deposit_to(&keys, account, 100_000);

        let (note, _addr, memo) =
            zcash_note_encryption::try_note_decryption(&domain, &keys.ivk, &out)
                .expect("the vault must be able to decrypt its own deposit");

        assert_eq!(note.value().inner(), 100_000);
        assert_eq!(
            Fixed(note.value().inner() as i128 * ZAT),
            Fixed::raw(100_000 * ZAT)
        );
        assert_eq!(
            memo::decode(&memo),
            Ok(account),
            "the memo did not name the depositor"
        );
    }

    /// An anchor is the vault paying itself with a Zyn root in the memo. The
    /// scanner must see it as evidence, not as a deposit and not as a problem.
    /// One of our notes as `take` would leave it, with the flags a test sets.
    fn ours(zat: u64, to_index: Option<[u8; 11]>) -> ScannedAction {
        let keys = VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let (out, domain) = output_with_memo(&keys, [0u8; 512], zat);
        let (note, _addr, memo_back) =
            zcash_note_encryption::try_note_decryption(&domain, &keys.ivk, &out).expect("own note");
        ScannedAction {
            pool: ValuePool::Orchard,
            cmx: ExtractedNoteCommitment::from(note.commitment()),
            nullifier: Nullifier::from_bytes(&[9u8; 32]).unwrap(),
            ours: Some(note),
            account: None,
            memo: Some(memo_back.to_vec()),
            to_index,
            anchor: false,
            by_vault: false,
            forced: None,
            cave_payment: None,
            cave_reserved: false,
            quarantined: false,
        }
    }

    /// BR-2: a malformed `ZYC` memo — even at an issued deposit address — is
    /// held for a human, and the rest of the transaction is still credited.
    /// It used to fail the transaction, which stopped the tree walk for good.
    #[test]
    fn a_malformed_cave_memo_is_held_not_a_halt() {
        let alice = [0xA1; 32];
        let idx = *deposit_index(&alice).as_bytes();
        let handed_out = BTreeMap::from([(idx, alice)]);
        let mut scanned = Scanned::default();
        let mut bad = ours(1, Some(idx));
        bad.cave_reserved = true;
        scanned.actions.push(bad);
        scanned.actions.push(ours(50_000, Some(idx)));

        let (deposits, held) = classify_held(&scanned, false, None, [3u8; 32], 7, &handed_out);
        assert_eq!(deposits.len(), 1, "the good note is still Alice's");
        assert_eq!(deposits[0].amount, Fixed(50_000 * ZAT));
        assert_eq!(held.len(), 1);
        assert_eq!((held[0].action, held[0].amount, held[0].why), (0, Fixed(ZAT), "a malformed Cave payment memo"));
        // The old contract stands for callers that want it.
        assert!(classify_addressed(&scanned, false, None, [3u8; 32], 7, &handed_out).is_err());
    }

    /// BR-8: two outputs of one transaction are two deposits with two
    /// references. Both used to carry the txid, and the ledger — which
    /// credits a reference once — refused the second, so its ZEC sat in the
    /// vault owed to nobody. The first keeps the txid, so every deposit made
    /// so far keeps the reference it was credited under.
    #[test]
    fn two_outputs_in_one_transaction_are_two_references() {
        let (alice, bob) = ([0xA1; 32], [0xB0; 32]);
        let (ia, ib) = (*deposit_index(&alice).as_bytes(), *deposit_index(&bob).as_bytes());
        let handed_out = BTreeMap::from([(ia, alice), (ib, bob)]);
        let mut scanned = Scanned::default();
        scanned.actions.push(ours(10_000, Some(ia)));
        scanned.actions.push(ours(20_000, Some(ib)));
        let txid = [0x77; 32];
        let (deposits, held) = classify_held(&scanned, false, None, txid, 7, &handed_out);
        assert!(held.is_empty());
        assert_eq!(deposits.len(), 2);
        assert_eq!(deposits[0].txid, txid, "the first output keeps the txid");
        assert_eq!(deposits[1].txid, output_ref(&txid, 1));
        assert_ne!(deposits[0].txid, deposits[1].txid);
        // The account chain's path keeps the txid for every credit.
        let old = classify_addressed(&scanned, false, None, txid, 7, &handed_out).unwrap();
        assert!(old.iter().all(|d| d.txid == txid));
    }

    /// The reference of each output depends only on the transaction, never
    /// on what else was credited in the same pass. Here the first output is
    /// held in one pass and attributed in a later one: the second output's
    /// reference must not move, or it is credited twice.
    #[test]
    fn a_held_then_attributed_output_does_not_move_its_neighbours_reference() {
        let bob = [0xB0; 32];
        let ib = *deposit_index(&bob).as_bytes();
        let handed_out = BTreeMap::from([(ib, bob)]);
        let mut scanned = Scanned::default();
        scanned.actions.push(ours(10_000, Some(VAULT_INDEX))); // memo-less: held until attributed
        scanned.actions.push(ours(20_000, Some(ib)));
        let txid = [0x78; 32];

        let (first, held) = classify_held(&scanned, false, None, txid, 7, &handed_out);
        assert_eq!(held.len(), 1);
        assert_eq!(first.len(), 1);
        let (later, held) = classify_held(&scanned, false, Some([0xC0; 32]), txid, 7, &handed_out);
        assert!(held.is_empty());
        assert_eq!(later.len(), 2);
        let bob_ref = |ds: &[ObservedDeposit]| ds.iter().find(|d| d.account == bob).unwrap().txid;
        assert_eq!(bob_ref(&first), bob_ref(&later), "Bob's output keeps its reference");
        assert_eq!(bob_ref(&later), output_ref(&txid, 1));
        assert_eq!(later.iter().find(|d| d.account != bob).unwrap().txid, txid, "the lowest candidate holds the txid");
        // Attributed to nobody (a top-up) instead: still the same reference for Bob.
        let (topup, _) = classify_held(&scanned, false, Some([0u8; 32]), txid, 7, &handed_out);
        assert_eq!(bob_ref(&topup), output_ref(&txid, 1));
    }

    /// Two scans of one transaction under different registers — a rescan
    /// after more addresses were issued, a replica that has not issued any —
    /// give every output the same reference.
    #[test]
    fn independent_scans_give_every_output_the_same_reference() {
        let (alice, bob) = ([0xA1; 32], [0xB0; 32]);
        let (ia, ib) = (*deposit_index(&alice).as_bytes(), *deposit_index(&bob).as_bytes());
        let mut scanned = Scanned::default();
        let mut change = ours(5_000, Some(VAULT_INDEX)); // memo-less in a spend of ours: change
        change.account = None;
        scanned.actions.push(change);
        scanned.actions.push(ours(10_000, Some(ia)));
        scanned.actions.push(ours(20_000, Some(ib)));
        let txid = [0x79; 32];
        let refs = |handed: BTreeMap<[u8; 11], AccountId>| {
            let (ds, held) = classify_held(&scanned, true, None, txid, 7, &handed);
            let mut r: Vec<_> = ds.iter().map(|d| (d.amount, d.txid)).collect();
            r.extend(held.iter().map(|h| (h.amount, output_ref(&txid, h.action))));
            r.sort();
            r
        };
        let everyone = refs(BTreeMap::from([(ia, alice), (ib, bob)]));
        let only_bob = refs(BTreeMap::from([(ib, bob)]));
        assert_eq!(everyone[0], (Fixed(10_000 * ZAT), txid), "change is not a candidate; Alice's is the first");
        assert_eq!(everyone[1], (Fixed(20_000 * ZAT), output_ref(&txid, 2)));
        // Bob's reference is the same whether or not Alice's address was issued.
        assert_eq!(only_bob.iter().find(|r| r.0 == Fixed(20_000 * ZAT)), everyone.iter().find(|r| r.0 == Fixed(20_000 * ZAT)));
    }

    /// Below the stable rule's height a transaction keeps exactly the
    /// reference its credit was made under before BR-8: the bare txid on the
    /// first credited output. Here an operator top-up (memo-less, attributed
    /// to nobody) sits below Alice's deposit — the one shape where the two
    /// rules disagree.
    #[test]
    fn a_historical_transaction_keeps_the_references_it_was_credited_under() {
        let alice = [0xA1; 32];
        let ia = *deposit_index(&alice).as_bytes();
        let handed_out = BTreeMap::from([(ia, alice)]);
        let mut scanned = Scanned::default();
        scanned.actions.push(ours(1_000_000, Some(VAULT_INDEX))); // top-up
        scanned.actions.push(ours(20_000, Some(ia)));
        scanned.actions.push(ours(30_000, Some(ia)));
        let txid = [0x7A; 32];
        let topup = Some([0u8; 32]);
        // What the code before BR-8 credited: Alice's first output, under the txid.
        let before = classify_addressed(&scanned, false, topup, txid, 100, &handed_out).unwrap();
        assert_eq!(before[0].amount, Fixed(20_000 * ZAT));

        let (old_rule, _) = classify_held_at(&scanned, false, topup, txid, 100, &handed_out, 101);
        assert_eq!(old_rule[0].txid, txid, "the credit already on the ledger keeps its reference");
        assert_eq!(old_rule[1].txid, output_ref(&txid, 2), "the output the ledger refused gets its own");
        // From the height on, the first candidate (the top-up) holds the txid
        // and both of Alice's outputs get their own.
        let (new_rule, _) = classify_held_at(&scanned, false, topup, txid, 101, &handed_out, 101);
        assert_eq!(new_rule[0].txid, output_ref(&txid, 1));
        assert_eq!(new_rule[1].txid, output_ref(&txid, 2));
        // A scanner nobody told keeps the old rule.
        let s = Scanner::new(VaultKeys::from_spending_key([7u8; 32]).unwrap(), 1, 10);
        assert_eq!(s.stable_refs_from, u64::MAX);
    }

    /// A memo-less note from a stranger at the vault's own address is held,
    /// not a reason to stop reading the chain.
    #[test]
    fn a_memo_less_note_from_a_stranger_is_held() {
        let mut scanned = Scanned::default();
        scanned.actions.push(ours(10_000, Some(VAULT_INDEX)));
        let (deposits, held) = classify_held(&scanned, false, None, [4u8; 32], 7, &BTreeMap::new());
        assert!(deposits.is_empty());
        assert_eq!(held.len(), 1);
        // An attribution still decides it, as before.
        let (deposits, held) = classify_held(&scanned, false, Some([0xB0; 32]), [4u8; 32], 7, &BTreeMap::new());
        assert_eq!((deposits.len(), held.len()), (1, 0));
    }

    /// A note whose memos could not be read is held whatever its address
    /// says: nothing in that transaction can be believed.
    #[test]
    fn a_quarantined_note_is_held_even_at_an_issued_address() {
        let alice = [0xA1; 32];
        let idx = *deposit_index(&alice).as_bytes();
        let mut q = ours(20_000, Some(idx));
        q.quarantined = true;
        let mut scanned = Scanned::default();
        scanned.actions.push(q);
        let (deposits, held) = classify_held(&scanned, false, None, [5u8; 32], 7, &BTreeMap::from([(idx, alice)]));
        assert!(deposits.is_empty());
        assert_eq!(held[0].why, "reading its memo failed");
    }

    /// BR-1 defence in depth: a scan that panics is contained — the
    /// transaction is read again without its memos — and does not unwind
    /// into the caller (which held the note stores and died with them).
    #[test]
    fn a_panicking_scan_is_contained_and_falls_back_to_quarantine() {
        let got = contained::<u32>(|| panic!("a hostile memo"), || Ok(7), [6u8; 32], 9);
        assert_eq!(got.unwrap(), Some(7));
        let unreadable = contained::<u32>(|| panic!("a"), || panic!("b"), [6u8; 32], 9);
        assert!(unreadable.is_err(), "commitments that cannot be read stop the walk rather than skip");
        assert_eq!(contained::<u32>(|| Err(ScanError::Undecodable), || Ok(1), [6u8; 32], 9).unwrap(), None, "not a transaction: not ours");
    }

    /// The quarantine scan keeps the vault's notes and reads no memo.
    #[test]
    fn a_quarantine_scan_keeps_our_notes_and_reads_nothing() {
        let keys = VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let (out, domain) = deposit_to(&keys, [0xC0; 32], 30_000);
        let decrypted = zcash_note_encryption::try_note_decryption(&domain, &keys.ivk, &out);
        let mut scanned = Scanned::default();
        let nf = Nullifier::from_bytes(&[9u8; 32]).unwrap();
        let cmx = ExtractedNoteCommitment::from_bytes(&out.cmx).unwrap();
        VaultKeys::take_quarantined(&mut scanned, ValuePool::Orchard, cmx, nf, decrypted, false);
        let a = &scanned.actions[0];
        assert!(a.ours.is_some() && a.quarantined && a.account.is_none());
        assert!(scanned.deposits.is_empty());
    }

    #[test]
    fn an_anchor_self_send_is_recognised_and_never_credited() {
        let keys = VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let mut anchor_memo = [0u8; 512];
        anchor_memo[..3].copy_from_slice(memo::ANCHOR_TAG);
        anchor_memo[3] = memo::MEMO_VERSION;
        anchor_memo[4..memo::ANCHOR_LEN].copy_from_slice(&[0xA1; memo::ANCHOR_LEN - 4]);
        let (out, domain) = output_with_memo(&keys, anchor_memo, 10_000);
        let (note, _addr, memo_back) =
            zcash_note_encryption::try_note_decryption(&domain, &keys.ivk, &out).expect("own note");
        assert!(memo::is_anchor(&memo_back));
        // Drive the same decision `take` makes, then `classify` on top of it.
        let mut scanned = Scanned::default();
        let nf = Nullifier::from_bytes(&[9u8; 32]).unwrap();
        scanned.actions.push(ScannedAction {
            pool: ValuePool::Orchard,
            cmx: ExtractedNoteCommitment::from(note.commitment()),
            nullifier: nf,
            ours: Some(note),
            account: None,
            memo: Some(memo_back.to_vec()),
            to_index: None,
            anchor: memo::is_anchor(&memo_back),
            by_vault: true,
            forced: None,
            cave_payment: None,
            cave_reserved: false,
            quarantined: false,
        });
        // Even in a transaction that does not visibly spend our note and with
        // no attribution, an anchor is not an unaddressed deposit.
        assert_eq!(classify(&scanned, false, None, [1u8; 32], 5), Ok(vec![]));
    }

    #[test]
    fn a_cave_payment_is_surfaced_once_and_never_credited_to_the_buyer() {
        let keys = VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let payment = memo::CavePaymentMemo {
            purpose: memo::CavePaymentPurpose::Entry,
            reference: [0x44; 32],
            recipient: [0x55; 32],
        };
        let encoded = memo::encode_cave_payment(payment).unwrap();
        let (out, domain) = output_with_memo(&keys, encoded, 1_000_000);
        let decrypted = zcash_note_encryption::try_note_decryption(&domain, &keys.ivk, &out)
            .expect("own Cave payment");
        let note = decrypted.0;
        let index = keys.index_of(&note).unwrap();
        let nf = Nullifier::from_bytes(&[9u8; 32]).unwrap();
        let mut scanned = Scanned::default();
        keys.take(
            &mut scanned,
            ValuePool::Orchard,
            ExtractedNoteCommitment::from(note.commitment()),
            nf,
            Some(decrypted),
            false,
            [0x66; 32],
            90,
            3,
            &BTreeMap::new(),
            false,
        )
        .unwrap();

        assert!(scanned.deposits.is_empty());
        assert_eq!(scanned.cave_payments.len(), 1);
        assert_eq!(scanned.cave_payments[0].payment, payment);
        assert_eq!(scanned.cave_payments[0].output_index, 3);
        let mut handed_out = BTreeMap::new();
        handed_out.insert(index, payment.recipient);
        assert_eq!(
            classify_addressed(&scanned, false, None, [0x66; 32], 90, &handed_out),
            Ok(vec![]),
            "an issued address must not turn a Cave payment into buyer credit"
        );

        let mut malformed = encoded;
        malformed[3] = memo::CAVE_PAYMENT_VERSION + 1;
        let (bad_out, bad_domain) = output_with_memo(&keys, malformed, 1_000_000);
        let bad_decrypted =
            zcash_note_encryption::try_note_decryption(&bad_domain, &keys.ivk, &bad_out)
                .expect("own malformed Cave payment");
        let mut lenient = Scanned::default();
        keys.take(
            &mut lenient,
            ValuePool::Orchard,
            ExtractedNoteCommitment::from(bad_decrypted.0.commitment()),
            Nullifier::from_bytes(&[9u8; 32]).unwrap(),
            Some(bad_decrypted),
            false,
            [0x77; 32],
            91,
            0,
            &BTreeMap::new(),
            true,
        )
        .unwrap();
        assert!(lenient.cave_payments.is_empty());
        assert_eq!(
            classify_addressed(&lenient, false, None, [0x77; 32], 91, &handed_out),
            Err(Fixed::raw(1_000_000 * ZAT)),
            "a malformed ZYC memo must fail closed before address attribution"
        );
    }

    /// Someone else's vault key must not see it. This is the property that
    /// makes a shielded deposit private in the first place.
    #[test]
    fn another_vault_sees_nothing() {
        let ours = VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let theirs = VaultKeys::from_spending_key([8u8; 32]).unwrap();
        let (out, domain) = deposit_to(&ours, [1u8; 32], 5_000);

        assert!(
            zcash_note_encryption::try_note_decryption(&domain, &theirs.ivk, &out).is_none(),
            "a different viewing key decrypted our deposit"
        );
    }

    /// Shielded funds with no Zyn memo are visible and unattributable. That is
    /// a real event — someone sent the vault money without saying who for —
    /// and it must be reported rather than silently dropped.
    #[test]
    fn a_deposit_without_a_memo_is_reported_not_swallowed() {
        let keys = VaultKeys::from_spending_key([7u8; 32]).unwrap();
        let recipient = keys.fvk.address_at(0u32, Scope::External);
        let nf = Nullifier::from_bytes(&[9u8; 32]).unwrap();
        let rho = Rho::from_bytes(&nf.to_bytes()).unwrap();
        let rseed = RandomSeed::from_bytes([4u8; 32], &rho).unwrap();
        let note = orchard::Note::from_parts(
            recipient,
            NoteValue::from_raw(1),
            rho,
            rseed,
            orchard::note::NoteVersion::V2,
        )
        .unwrap();
        let ne = NoteEncryption::<OrchardDomain>::new(None, note, [0u8; 512]);
        let enc = ne.encrypt_note_plaintext();
        let epk = <OrchardDomain as Domain>::epk_bytes(ne.epk());
        let cmx_note = ExtractedNoteCommitment::from(note.commitment());
        let cmx = cmx_note.to_bytes();
        let mut compact = [0u8; COMPACT_NOTE_SIZE];
        compact.copy_from_slice(&enc[..COMPACT_NOTE_SIZE]);
        let ca = CompactAction::from_parts(nf, cmx_note, epk.clone(), compact);
        let domain = OrchardDomain::for_compact_action(&ca);
        let out = FullOutput { epk, cmx, enc };

        let (_n, _a, memo) =
            zcash_note_encryption::try_note_decryption(&domain, &keys.ivk, &out).unwrap();
        assert!(
            memo::decode(&memo).is_err(),
            "an empty memo must not decode to an account"
        );
    }
}

#[cfg(test)]
mod deposit_address_tests {
    use super::*;
    use orchard::keys::SpendingKey;

    fn keys() -> VaultKeys {
        VaultKeys::from_full_viewing_key(FullViewingKey::from(
            &SpendingKey::from_bytes([7u8; 32]).unwrap(),
        ))
    }

    /// The index is a function of the account and nothing else, so a verifier
    /// recomputes it from the credit alone.
    #[test]
    fn a_deposit_index_is_derived_from_the_account_and_is_never_the_vaults_own() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        assert_eq!(deposit_index(&a), deposit_index(&a), "deterministic");
        assert_ne!(
            deposit_index(&a),
            deposit_index(&b),
            "distinct accounts, distinct addresses"
        );
        for acct in [[0u8; 32], a, b, [0xffu8; 32]] {
            assert_ne!(
                *deposit_index(&acct).as_bytes(),
                VAULT_INDEX,
                "never the vault's own index"
            );
        }
    }

    /// The address an account shares resolves back to that account's index,
    /// and a stranger's address resolves to nothing.
    #[test]
    fn a_deposit_address_resolves_to_its_account_index() {
        let k = keys();
        let account = [7u8; 32];
        let addr = k.fvk.address_at(deposit_index(&account), Scope::External);
        assert_eq!(k.index_of_address(&addr), Some(*deposit_index(&account).as_bytes()));
        let other = VaultKeys::from_spending_key([0x42u8; 32]).expect("a valid spending key");
        let stranger = other.fvk.address_at(deposit_index(&account), Scope::External);
        assert_eq!(k.index_of_address(&stranger), None, "another vault's address is not ours");
    }

    /// The round trip that makes ownership checkable: derive an account's
    /// address, and recover the account's index from a note sent to it.
    #[test]
    fn a_note_sent_to_an_accounts_address_reports_that_accounts_index() {
        let k = keys();
        let account = [9u8; 32];
        let addr = k.fvk.address_at(deposit_index(&account), Scope::External);
        let recovered = k.plain_ivk.diversifier_index(&addr).expect("ours");
        assert_eq!(recovered, deposit_index(&account));

        // The vault's own address is index zero, and is not any account's.
        let own = k.fvk.address_at(0u32, Scope::External);
        let own_index = k.plain_ivk.diversifier_index(&own).expect("ours");
        assert_eq!(*own_index.as_bytes(), VAULT_INDEX);
        assert_ne!(own_index, deposit_index(&account));
    }

    /// The bug this exists to prevent.
    ///
    /// The encoding was hardcoded to testnet, so a mainnet vault would have
    /// handed out `utest1…` addresses. A mainnet wallet rejects those on the
    /// HRP, so nobody would have lost funds — the mint simply could not have
    /// happened, and we would have found out from the first buyer.
    #[test]
    fn an_address_is_encoded_for_the_network_it_is_meant_for() {
        let k = keys();
        let account = [5u8; 32];
        let test = k.deposit_address(&account, NetworkType::Test);
        let main = k.deposit_address(&account, NetworkType::Main);

        assert!(test.starts_with("utest1"), "{}", test);
        assert!(main.starts_with("u1"), "{}", main);
        assert_ne!(test, main, "the same key on two chains is two addresses");

        // The vault's own address follows the same rule.
        assert!(k.address(0, NetworkType::Test).starts_with("utest1"));
        assert!(k.address(0, NetworkType::Main).starts_with("u1"));
    }

    /// Different accounts get different addresses, and the encoding is a
    /// Zcash unified address a wallet will accept.
    #[test]
    fn each_account_gets_its_own_unified_address() {
        let k = keys();
        let a = k.deposit_address(&[1u8; 32], NetworkType::Test);
        let b = k.deposit_address(&[2u8; 32], NetworkType::Test);
        assert_ne!(a, b);
        assert!(a.starts_with('u'), "{}", a);
        assert_ne!(
            a,
            k.address(0, NetworkType::Test),
            "an account's address is not the vault's own"
        );
    }
}
