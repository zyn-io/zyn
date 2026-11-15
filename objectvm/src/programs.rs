//! Programs: code anyone deploys, run on the ledger (DECISIONS §2.5 stages 1
//! and 2, §197).
//!
//! A program is an rv32im ELF (`zyn-rv`, ZVM.md). Anyone may deploy one on a
//! chain whose rules have it (`programs_from`) once the operator has set its
//! terms (`SetProgramTerms`). A program has an address, its code, an optional
//! admin who may change the code, a key-value store and balances of any
//! asset. It is called by an intent a holder signs (`Call`), or by another
//! program (the `CALL` syscall).
//!
//! # What a caller can lose
//!
//! A call spends nothing but the notes it names, and those notes' value, less
//! the change, is exactly what it **attaches**, asset by asset. The program
//! cannot reach any other note: notes are private and the VM never shows them
//! to a program. So a call risks at most its attachment, whatever the code
//! does, and a wallet can say so beside an input it cannot read.
//!
//! # What a caller signs
//!
//! The intent's `program` field is `program::of_code(code)` of the code the
//! target runs (the field §131.4 put in every intent for this). An admin who
//! changes the code invalidates every call signed for the old code: a holder
//! never runs code they did not sign for.
//!
//! # How value leaves a program
//!
//! A program pays with the `TRANSFER` syscall. To another program, it moves a
//! balance. To an account, it creates a **claim** (`market.claims`), which the
//! owner redeems into notes with the ordinary `Claim` intent: a program never
//! makes a note itself, because a note needs a nonce and a sealed copy only
//! the owner's wallet should make. A payment to the account that signed the
//! call is claimable under `claim_id(call_source(caller, nonce), k)`, from the
//! call's nonce, which only the caller holds; a payment to anyone else is
//! claimable under `pay_id(program, account, ref)`, from a reference the
//! program chooses and the recipient is told.
//!
//! A program can also issue assets of its own (`MINT`): `program_asset(program,
//! tag)`, a distinct asset per tag, which it alone can mint and burn. They are
//! ordinary assets everywhere else: notes, pools, listings.
//!
//! # All or nothing
//!
//! Everything an intent's programs do — storage writes, balances, claims,
//! issuance, programs created, events — is held in a [`Session`] and applied
//! only if every program in it halted with status 0. Any failure anywhere (a
//! non-zero status, a fault, running out of cycles, a refused syscall) refuses
//! the whole intent, and the ledger is as it was: S3. A program cannot catch a
//! callee's failure.
//!
//! # No re-entry
//!
//! A program may call another (depth at most [`MAX_DEPTH`]) but never one that
//! is already running in the same intent, itself included. The bug class that
//! costs EVM contracts most cannot be written (VM-COMPARISON §4.1 kept).
//!
//! # Bounded
//!
//! Every intent names its cycle budget (at most the terms' `max_cycles`, at
//! most [`MAX_CYCLES`]); nested calls share it. Memory is [`MEM_SIZE`] per
//! running program. Storage is bought: each program has an allowance in bytes,
//! paid for once at the terms' `byte_price` (deploy and `FundProgram`), and a
//! write past it fails. Fees go to the protocol pot (`market.pol`).
//!
//! # Privacy
//!
//! A program's storage and balances are tier 2, like a pool's reserves: the
//! operator and replicas read them, the published sections commit to them,
//! and a view (`ObjectVm::view`) answers whatever the program's code answers.
//! Notes stay private; what a holder attaches to a call becomes the
//! program's.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};
use zyn_rv::{reg, Control, Cpu, Fault, Host};
use zyn_vm::commit::{merkle_root, Encoder, Hash};
use zyn_vm::derive::Address;
use zyn_vm::program::{self, ProgramId};
use zyn_vm::read::Decoder;
use zyn_vm::spec::AccountId;
use zyn_vm::Fixed;

use crate::market::{claim_id, id, Claim};
use crate::{ObjectVm, Output, Receipt};

/// Memory per running program.
pub const MEM_SIZE: u32 = 1 << 20;
/// The largest code one intent carries: a frame is hex inside a 256 KiB
/// request.
pub const MAX_CODE: usize = 96 * 1024;
/// Input to one call, and what one call returns.
pub const MAX_INPUT: usize = 16 * 1024;
pub const MAX_RETURN: usize = 16 * 1024;
/// A storage key, and a value.
pub const MAX_KEY: usize = 64;
pub const MAX_VALUE: usize = 8 * 1024;
/// Programs running at once in one intent: the one called and three below it.
pub const MAX_DEPTH: usize = 4;
/// Assets attached to one call.
pub const MAX_ATTACH: usize = 8;
/// Events per intent, and bytes per event.
pub const MAX_EVENTS: usize = 64;
pub const MAX_EVENT_DATA: usize = 1024;
/// Payments to the signing account per intent (a claim index is a byte).
pub const MAX_CALLER_PAYOUTS: usize = 32;
/// Payments of any kind per intent.
pub const MAX_PAYOUTS: usize = 64;
/// Programs created per intent.
pub const MAX_CREATES: usize = 8;
/// The most cycles any intent may name, whatever the terms say.
pub const MAX_CYCLES: u64 = 50_000_000;
/// The most storage one program may be sold.
pub const MAX_ALLOWANCE: u64 = 64 << 20;
/// Bytes a stored entry costs beyond its key and value.
pub const ENTRY_OVERHEAD: u64 = 32;
/// Bytes a program's own record costs, paid at deploy.
pub const PROGRAM_OVERHEAD: u64 = 256;
/// The longest abort message kept in a receipt.
pub const MAX_ABORT: usize = 96;

/// The host interface: syscall numbers (`a7`) and their constants. A program
/// built against `programs/zyn-program` uses these through its wrappers; the
/// numbers are a wire format and never change meaning.
pub mod abi {
    pub const HALT: u32 = 0;
    pub const INPUT_LEN: u32 = 1;
    pub const INPUT_READ: u32 = 2;
    pub const RETURN: u32 = 3;
    pub const ABORT: u32 = 4;
    pub const EMIT: u32 = 5;
    pub const STORAGE_GET: u32 = 10;
    pub const STORAGE_SET: u32 = 11;
    pub const STORAGE_DEL: u32 = 12;
    pub const CONTEXT: u32 = 20;
    pub const INFO: u32 = 21;
    pub const ATTACHED: u32 = 22;
    pub const BALANCE: u32 = 30;
    pub const TRANSFER: u32 = 31;
    pub const MINT: u32 = 32;
    pub const BURN: u32 = 33;
    pub const ASSET_OF: u32 = 34;
    pub const CALL: u32 = 40;
    pub const RETURN_READ: u32 = 41;
    pub const CREATE: u32 = 42;
    pub const PROGRAM_CODE: u32 = 43;
    pub const SHA256: u32 = 50;
    pub const KECCAK256: u32 = 51;
    pub const ED25519_VERIFY: u32 = 52;
    pub const SECP256K1_RECOVER: u32 = 53;
    pub const PRICE: u32 = 60;

    /// `CONTEXT` writes one of these 32-byte values.
    pub const CTX_SELF: u32 = 0;
    pub const CTX_CALLER: u32 = 1;
    pub const CTX_ORIGIN: u32 = 2;
    pub const CTX_CODE: u32 = 3;

    /// `INFO` returns one of these as a u64 in `a0` (low) and `a1` (high).
    pub const INFO_EPOCH: u32 = 0;
    pub const INFO_SEQ: u32 = 1;
    pub const INFO_CHAIN: u32 = 2;
    pub const INFO_CALLER_KIND: u32 = 3;
    pub const INFO_DEPTH: u32 = 4;
    pub const INFO_CYCLES_LEFT: u32 = 5;
    pub const INFO_ZCASH_HEIGHT: u32 = 6;
    pub const INFO_ATTACHED: u32 = 7;
    pub const INFO_ENTRY: u32 = 8;

    /// Why the program is running (`INFO_ENTRY`).
    pub const ENTRY_CALL: u32 = 0;
    pub const ENTRY_INIT: u32 = 1;
    pub const ENTRY_VIEW: u32 = 2;

    /// Who called (`INFO_CALLER_KIND`).
    pub const CALLER_ACCOUNT: u32 = 0;
    pub const CALLER_PROGRAM: u32 = 1;

    /// `TRANSFER` recipients.
    pub const TO_CALLER: u32 = 0;
    pub const TO_ACCOUNT: u32 = 1;
    pub const TO_PROGRAM: u32 = 2;

    /// Results in `a0` from the syscalls that can decline.
    pub const OK: u32 = 0;
    pub const INSUFFICIENT: u32 = 1;
    pub const BAD_RECIPIENT: u32 = 2;
    pub const BAD_AMOUNT: u32 = 3;
    pub const OVERFLOW: u32 = 4;
    pub const NOT_ISSUER: u32 = 5;
    /// `STORAGE_GET` of a key that holds nothing.
    pub const ABSENT: u32 = u32::MAX;
}

/// What each syscall costs in cycles, beyond the instruction itself. A first
/// schedule; a change is a rule change behind an activation.
pub mod cost {
    pub const SYSCALL: u64 = 20;
    /// Per 4 bytes copied across the boundary, either way.
    pub const PER_WORD: u64 = 1;
    pub const STORAGE_READ: u64 = 300;
    pub const STORAGE_WRITE: u64 = 1_500;
    /// Per byte written to storage, beyond the copy.
    pub const STORAGE_BYTE: u64 = 2;
    pub const EMIT: u64 = 300;
    pub const VALUE: u64 = 800;
    pub const CALL: u64 = 5_000;
    /// Per 8 bytes of a program's code, each time it is started.
    pub const LOAD_PER_8: u64 = 1;
    pub const CREATE: u64 = 20_000;
    pub const HASH: u64 = 200;
    /// Per 2 bytes hashed.
    pub const HASH_PER_2: u64 = 1;
    pub const ED25519: u64 = 40_000;
    pub const SECP256K1: u64 = 60_000;
    pub const PRICE: u64 = 300;
}

/// Who started a program running.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Caller {
    Account(AccountId),
    Program(Address),
}

impl Caller {
    fn id(&self) -> Hash {
        match self {
            Caller::Account(a) | Caller::Program(a) => *a,
        }
    }
}

/// What the operator sets before anyone may deploy.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Terms {
    /// The asset storage and cycles are paid in.
    pub fee_asset: Address,
    /// The price of one byte of storage, or of code, in `fee_asset`.
    pub byte_price: Fixed,
    /// The price of one cycle, in `fee_asset`. A call pays for the budget it
    /// names up front, keeps paying only for the cycles it used, and pays for
    /// those even when it fails. Zero gives compute away (a devnet).
    pub cycle_price: Fixed,
    /// The most cycles one intent may name.
    pub max_cycles: u64,
}

/// Uploaded code, content-addressed.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Code {
    pub bytes: Vec<u8>,
    /// Who paid for it.
    pub uploader: Hash,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Program {
    pub code: Hash,
    /// May change the code and pass the role on; `None` is immutable.
    pub admin: Option<AccountId>,
    /// The account or program that deployed it.
    pub creator: Hash,
    /// Storage bytes bought, and in use.
    pub allowance: u64,
    pub used: u64,
    pub storage: BTreeMap<Vec<u8>, Vec<u8>>,
    pub balances: BTreeMap<Address, Fixed>,
}

/// Everything programs hold.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Programs {
    pub terms: Option<Terms>,
    pub codes: BTreeMap<Hash, Code>,
    pub programs: BTreeMap<Address, Program>,
    /// Assets programs issued: asset → (issuer, tag).
    pub assets: BTreeMap<Address, (Address, Hash)>,
}

/// The id of some code: what `program::of_code` takes.
pub fn code_hash(code: &[u8]) -> Hash {
    id(b"objectvm.program.code.v1", &[code])
}

/// The intent `program` field for a call into code `code`.
pub fn call_program(code: &Hash) -> ProgramId {
    program::of_code(code)
}

/// A program's address: from who deployed it and a salt they chose, so it
/// is known before the deploy lands and the same code deploys many times.
pub fn program_address(creator: &Hash, salt: &Hash) -> Address {
    id(b"objectvm.program.v1", &[creator, salt])
}

/// An asset a program issues.
pub fn program_asset(program: &Address, tag: &Hash) -> Address {
    id(b"objectvm.program.asset.v1", &[program, tag])
}

/// Where a call's payments to its signer are claimable: from a nonce only
/// the signer holds.
pub fn call_source(caller: &AccountId, nonce: &Hash) -> Hash {
    id(b"objectvm.program.call.v1", &[caller, nonce])
}

/// Where what a call paid and did not use comes back to its signer: the
/// unused part of its cycle budget, and when it failed, everything but the
/// cycles it burned (attachments, a deploy's byte fee). Claim `k` is the
/// `k`-th such asset in byte order.
pub fn refund_source(caller: &AccountId, nonce: &Hash) -> Hash {
    id(b"objectvm.program.refund.v1", &[caller, nonce])
}

/// The most refund claims one intent can leave: every attached asset and the
/// fee asset.
pub const MAX_REFUNDS: u8 = MAX_ATTACH as u8 + 1;

/// Where a program's payment to someone other than its caller is claimable.
pub fn pay_id(program: &Address, account: &AccountId, reference: &Hash) -> Hash {
    id(b"objectvm.program.pay.v1", &[program, account, reference])
}

pub fn deploy_program() -> ProgramId {
    named(b"program-deploy")
}
pub fn fund_program() -> ProgramId {
    named(b"program-fund")
}
pub fn admin_program() -> ProgramId {
    named(b"program-admin")
}
pub fn terms_program() -> ProgramId {
    named(b"program-terms")
}

fn named(name: &[u8]) -> ProgramId {
    // The same domain `zyn_vm::program`'s named rules use, so these never
    // equal a code hash (`of_code` hashes under another).
    let mut e = Encoder::new();
    e.bytes(b"zyn.program.named.v1").u32(name.len() as u32).bytes(name);
    ProgramId(e.leaf())
}

/// The first epoch `chain_id` runs programs. Devnet chains of
/// [`crate::NEW_RULES_FROM_GENESIS`] from genesis; mainnet and testnet once
/// a constant names an epoch; every other chain never (C-8).
pub const MAINNET_PROGRAMS_FROM: u64 = u64::MAX;
pub const TESTNET_PROGRAMS_FROM: u64 = u64::MAX;

pub fn programs_from(chain_id: u32) -> u64 {
    match chain_id {
        26460 => MAINNET_PROGRAMS_FROM,
        212 => TESTNET_PROGRAMS_FROM,
        c if crate::new_rules_from_genesis(c) => 0,
        _ => u64::MAX,
    }
}

impl Programs {
    pub fn is_empty(&self) -> bool {
        self.terms.is_none() && self.codes.is_empty() && self.programs.is_empty() && self.assets.is_empty()
    }

    /// What programs hold, per asset, for the conservation check.
    pub fn held(&self) -> crate::market::Sums {
        let mut s = crate::market::Sums::new();
        for p in self.programs.values() {
            for (a, v) in &p.balances {
                crate::market::add(&mut s, a, v.0);
            }
        }
        s
    }

    pub fn held_of(&self, asset: &Address) -> Option<i128> {
        let mut t: i128 = 0;
        for p in self.programs.values() {
            if let Some(v) = p.balances.get(asset) {
                t = t.checked_add(v.0)?;
            }
        }
        Some(t)
    }

    /// The section leaf: terms, every code's hash, every program's record
    /// with its storage and balance roots, and the issued-asset table.
    pub fn leaf(&self) -> Hash {
        let mut e = Encoder::new();
        e.bytes(b"objectvm.programs.v2");
        match &self.terms {
            None => {
                e.u8(0);
            }
            Some(t) => {
                e.u8(1).bytes(&t.fee_asset).fixed(t.byte_price).fixed(t.cycle_price).u64(t.max_cycles);
            }
        }
        let codes: Vec<Hash> = self.codes.iter().map(|(h, c)| leaf_of(&[h, &c.uploader, &(c.bytes.len() as u64).to_be_bytes()])).collect();
        let programs: Vec<Hash> = self.programs.iter().map(|(a, p)| program_leaf(a, p)).collect();
        let assets: Vec<Hash> = self.assets.iter().map(|(a, (p, t))| leaf_of(&[a, p, t])).collect();
        e.bytes(&merkle_root(&codes)).bytes(&merkle_root(&programs)).bytes(&merkle_root(&assets));
        e.leaf()
    }

    pub fn encode(&self, e: &mut Encoder) {
        e.bytes(b"PROGRAM2");
        match &self.terms {
            None => {
                e.u8(0);
            }
            Some(t) => {
                e.u8(1).bytes(&t.fee_asset).fixed(t.byte_price).fixed(t.cycle_price).u64(t.max_cycles);
            }
        }
        e.u32(self.codes.len() as u32);
        for (h, c) in &self.codes {
            e.bytes(h).bytes(&c.uploader).u32(c.bytes.len() as u32).bytes(&c.bytes);
        }
        e.u32(self.programs.len() as u32);
        for (a, p) in &self.programs {
            e.bytes(a).bytes(&p.code).opt_hash(p.admin).bytes(&p.creator).u64(p.allowance).u64(p.used);
            e.u32(p.storage.len() as u32);
            for (k, v) in &p.storage {
                e.u32(k.len() as u32).bytes(k).u32(v.len() as u32).bytes(v);
            }
            e.u32(p.balances.len() as u32);
            for (asset, v) in &p.balances {
                e.bytes(asset).fixed(*v);
            }
        }
        e.u32(self.assets.len() as u32);
        for (a, (p, t)) in &self.assets {
            e.bytes(a).bytes(p).bytes(t);
        }
    }

    pub fn decode(d: &mut Decoder) -> Option<Programs> {
        if d.take_bytes(8).ok()? != b"PROGRAM2" {
            return None;
        }
        let mut out = Programs::default();
        out.terms = match d.u8().ok()? {
            0 => None,
            1 => Some(Terms { fee_asset: d.hash().ok()?, byte_price: d.fixed().ok()?, cycle_price: d.fixed().ok()?, max_cycles: d.u64().ok()? }),
            _ => return None,
        };
        for _ in 0..d.u32().ok()? {
            let h = d.hash().ok()?;
            let uploader = d.hash().ok()?;
            let n = d.u32().ok()? as usize;
            if n > MAX_CODE {
                return None;
            }
            let bytes = d.take_bytes(n).ok()?.to_vec();
            // The section commits a code by its id: bytes that do not hash to
            // it would be a second state under the same root (S5).
            if code_hash(&bytes) != h {
                return None;
            }
            out.codes.insert(h, Code { bytes, uploader });
        }
        for _ in 0..d.u32().ok()? {
            let a = d.hash().ok()?;
            let code = d.hash().ok()?;
            let admin = d.opt_hash().ok()?;
            let creator = d.hash().ok()?;
            let allowance = d.u64().ok()?;
            let used = d.u64().ok()?;
            let mut storage = BTreeMap::new();
            for _ in 0..d.u32().ok()? {
                let kl = d.u32().ok()? as usize;
                if kl > MAX_KEY {
                    return None;
                }
                let k = d.take_bytes(kl).ok()?.to_vec();
                let vl = d.u32().ok()? as usize;
                if vl > MAX_VALUE {
                    return None;
                }
                storage.insert(k, d.take_bytes(vl).ok()?.to_vec());
            }
            let mut balances = BTreeMap::new();
            for _ in 0..d.u32().ok()? {
                balances.insert(d.hash().ok()?, d.fixed().ok()?);
            }
            out.programs.insert(a, Program { code, admin, creator, allowance, used, storage, balances });
        }
        for _ in 0..d.u32().ok()? {
            out.assets.insert(d.hash().ok()?, (d.hash().ok()?, d.hash().ok()?));
        }
        Some(out)
    }
}

fn leaf_of(parts: &[&[u8]]) -> Hash {
    id(b"objectvm.programs.leaf.v1", parts)
}

/// One stored entry's leaf: the key and the value each with its length, so
/// no split of the same bytes between key and value hashes alike (S5).
fn entry_leaf(k: &[u8], v: &[u8]) -> Hash {
    id(b"objectvm.programs.entry.v1", &[&(k.len() as u32).to_be_bytes(), k, &(v.len() as u32).to_be_bytes(), v])
}

fn program_leaf(a: &Address, p: &Program) -> Hash {
    let storage: Vec<Hash> = p.storage.iter().map(|(k, v)| entry_leaf(k, v)).collect();
    let balances: Vec<Hash> = p.balances.iter().map(|(asset, v)| leaf_of(&[asset, &v.0.to_be_bytes()])).collect();
    let admin = p.admin.unwrap_or([0u8; 32]);
    leaf_of(&[
        a,
        &p.code,
        &[p.admin.is_some() as u8],
        &admin,
        &p.creator,
        &p.allowance.to_be_bytes(),
        &p.used.to_be_bytes(),
        &merkle_root(&storage),
        &merkle_root(&balances),
    ])
}

fn entry_size(key: &[u8], value: &[u8]) -> u64 {
    key.len() as u64 + value.len() as u64 + ENTRY_OVERHEAD
}

/// One event a program emitted.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Event {
    pub program: Address,
    pub topic: Hash,
    pub data: Vec<u8>,
}

/// Why an intent's programs did not complete.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Failure {
    /// The program that failed (the innermost one running).
    pub program: Address,
    /// The program's own status, or 0 when the machine or the host stopped it.
    pub code: u32,
    /// What the program said (`ABORT`), or what stopped it.
    pub message: Vec<u8>,
}

impl Failure {
    fn host(program: Address, why: &str) -> Failure {
        Failure { program, code: 0, message: why.as_bytes().to_vec() }
    }
}

/// Everything an intent's programs change, held until all of them succeed.
pub struct Session<'a> {
    base: &'a ObjectVm,
    writable: bool,
    origin: AccountId,
    /// Where payments to the origin are claimable.
    source: Option<Hash>,
    caller_payouts: u8,
    payouts: usize,
    storage: BTreeMap<(Address, Vec<u8>), Option<Vec<u8>>>,
    used: BTreeMap<Address, u64>,
    allowance: BTreeMap<Address, u64>,
    balances: BTreeMap<(Address, Address), i128>,
    issued: BTreeMap<Address, i128>,
    new_assets: BTreeMap<Address, (Address, Hash)>,
    new_codes: BTreeMap<Hash, Code>,
    new_programs: BTreeMap<Address, Program>,
    claims: BTreeMap<Hash, Claim>,
    /// Claim ids this intent made, in order, for the receipt.
    claim_ids: Vec<Hash>,
    events: Vec<Event>,
    stack: Vec<Address>,
    budget: u64,
    spent: u64,
}

impl<'a> Session<'a> {
    pub fn new(base: &'a ObjectVm, origin: AccountId, source: Option<Hash>, budget: u64, writable: bool) -> Session<'a> {
        Session {
            base,
            writable,
            origin,
            source,
            caller_payouts: 0,
            payouts: 0,
            storage: BTreeMap::new(),
            used: BTreeMap::new(),
            allowance: BTreeMap::new(),
            balances: BTreeMap::new(),
            issued: BTreeMap::new(),
            new_assets: BTreeMap::new(),
            new_codes: BTreeMap::new(),
            new_programs: BTreeMap::new(),
            claims: BTreeMap::new(),
            claim_ids: Vec::new(),
            events: Vec::new(),
            stack: Vec::new(),
            budget,
            spent: 0,
        }
    }

    fn program(&self, a: &Address) -> Option<&Program> {
        self.new_programs.get(a).or_else(|| self.base.programs.programs.get(a))
    }

    fn code(&self, h: &Hash) -> Option<&Code> {
        self.new_codes.get(h).or_else(|| self.base.programs.codes.get(h))
    }

    fn get(&self, p: &Address, key: &[u8]) -> Option<&[u8]> {
        match self.storage.get(&(*p, key.to_vec())) {
            Some(v) => v.as_deref(),
            None => self.program(p)?.storage.get(key).map(|v| v.as_slice()),
        }
    }

    fn used_of(&self, p: &Address) -> u64 {
        self.used.get(p).copied().unwrap_or_else(|| self.program(p).map_or(0, |x| x.used))
    }

    fn allowance_of(&self, p: &Address) -> u64 {
        self.allowance.get(p).copied().unwrap_or_else(|| self.program(p).map_or(0, |x| x.allowance))
    }

    fn set(&mut self, p: &Address, key: &[u8], value: Option<Vec<u8>>) -> Result<bool, &'static str> {
        let old = self.get(p, key).map(|v| entry_size(key, v));
        let new = value.as_ref().map(|v| entry_size(key, v));
        let used = self.used_of(p).saturating_sub(old.unwrap_or(0)).saturating_add(new.unwrap_or(0));
        if used > self.allowance_of(p) && new > old {
            return Err("the program's storage is full: fund it for more");
        }
        self.used.insert(*p, used);
        self.storage.insert((*p, key.to_vec()), value);
        Ok(old.is_some())
    }

    pub fn balance(&self, p: &Address, asset: &Address) -> i128 {
        match self.balances.get(&(*p, *asset)) {
            Some(v) => *v,
            None => self.program(p).and_then(|x| x.balances.get(asset)).map_or(0, |v| v.0),
        }
    }

    fn credit(&mut self, p: &Address, asset: &Address, amount: i128) -> Result<(), u32> {
        let b = self.balance(p, asset).checked_add(amount).ok_or(abi::OVERFLOW)?;
        self.balances.insert((*p, *asset), b);
        Ok(())
    }

    fn debit(&mut self, p: &Address, asset: &Address, amount: i128) -> Result<(), u32> {
        let b = self.balance(p, asset);
        if b < amount {
            return Err(abi::INSUFFICIENT);
        }
        self.balances.insert((*p, *asset), b - amount);
        Ok(())
    }

    fn claim(&self, id: &Hash) -> Option<&Claim> {
        self.claims.get(id).or_else(|| self.base.market.claims.get(id))
    }

    /// A claim for `owner`: a new one, or more of one already there for the
    /// same owner and asset.
    fn owe(&mut self, id: Hash, owner: AccountId, asset: Address, amount: i128) -> Result<(), u32> {
        let total = match self.claim(&id) {
            None => amount,
            Some(c) if c.owner == owner && c.asset == asset => c.amount.0.checked_add(amount).ok_or(abi::OVERFLOW)?,
            Some(_) => return Err(abi::BAD_RECIPIENT),
        };
        self.claims.insert(id, Claim { owner, asset, amount: Fixed(total) });
        if !self.claim_ids.contains(&id) {
            self.claim_ids.push(id);
        }
        Ok(())
    }

    fn issuer(&self, asset: &Address) -> Option<Address> {
        self.new_assets.get(asset).or_else(|| self.base.programs.assets.get(asset)).map(|(p, _)| *p)
    }

    fn issue(&mut self, asset: &Address, amount: i128) -> Result<(), u32> {
        let base = self.base.issued.get(asset).map_or(0, |v| v.0);
        let delta = self.issued.get(asset).copied().unwrap_or(0).checked_add(amount).ok_or(abi::OVERFLOW)?;
        if base.checked_add(delta).is_none_or(|t| t < 0) {
            return Err(abi::OVERFLOW);
        }
        self.issued.insert(*asset, delta);
        Ok(())
    }

    /// Run `target` as `caller` would: its code over `input`, with `attached`
    /// already credited to it. Returns what it returned.
    pub fn run(&mut self, target: &Address, caller: Caller, input: &[u8], attached: Vec<(Address, Fixed)>, entry: u32) -> Result<Vec<u8>, Failure> {
        if self.stack.len() >= MAX_DEPTH {
            return Err(Failure::host(*target, "calls nest too deep"));
        }
        if self.stack.contains(target) {
            return Err(Failure::host(*target, "a program cannot be re-entered"));
        }
        if input.len() > MAX_INPUT {
            return Err(Failure::host(*target, "the input is too long"));
        }
        let p = self.program(target).ok_or_else(|| Failure::host(*target, "no such program"))?;
        let code_id = p.code;
        let code = self.code(&code_id).ok_or_else(|| Failure::host(*target, "the program's code is missing"))?;
        let image = zyn_rv::elf::parse(&code.bytes, MEM_SIZE).map_err(|_| Failure::host(*target, "the program's code does not load"))?;
        let load = (code.bytes.len() as u64 / 8) * cost::LOAD_PER_8;
        let left = self.budget.saturating_sub(self.spent);
        let mut cpu = zyn_rv::boot(&image, MEM_SIZE, left).ok_or_else(|| Failure::host(*target, "the program's code does not load"))?;
        self.stack.push(*target);
        let mut frame = Frame { s: self, me: *target, code: code_id, caller, input, attached, ret: Vec::new(), last: Vec::new(), entry, failure: None };
        let result = cpu.charge(load).and_then(|_| cpu.run(&mut frame));
        let Frame { ret, failure, .. } = frame;
        self.stack.pop();
        self.spent = self.spent.saturating_add(cpu.cycles_used);
        match result {
            Ok(0) => Ok(ret),
            Ok(status) => Err(failure.unwrap_or(Failure { program: *target, code: status, message: Vec::new() })),
            Err(Fault::OutOfCycles) => Err(Failure::host(*target, "out of cycles")),
            Err(Fault::Host(_)) => Err(failure.unwrap_or_else(|| Failure::host(*target, "a syscall was refused"))),
            Err(Fault::Memory { .. }) => Err(Failure::host(*target, "memory fault")),
            Err(Fault::Illegal { .. }) => Err(Failure::host(*target, "illegal instruction")),
            Err(Fault::Fetch { .. }) => Err(Failure::host(*target, "jumped outside its code")),
            Err(Fault::Breakpoint { .. }) => Err(Failure::host(*target, "breakpoint")),
        }
    }

    pub fn cycles(&self) -> u64 {
        self.spent
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn claim_ids(&self) -> &[Hash] {
        &self.claim_ids
    }

    /// Install a program this intent deploys, before its init runs.
    fn add_program(&mut self, a: Address, p: Program) {
        self.new_programs.insert(a, p);
    }

    /// Everything the session changed, to apply to the ledger.
    pub fn finish(self) -> Changes {
        Changes {
            storage: self.storage,
            used: self.used,
            allowance: self.allowance,
            balances: self.balances,
            issued: self.issued,
            new_assets: self.new_assets,
            new_codes: self.new_codes,
            new_programs: self.new_programs,
            claims: self.claims,
        }
    }
}

/// A session's result, detached from the ledger it read.
pub struct Changes {
    storage: BTreeMap<(Address, Vec<u8>), Option<Vec<u8>>>,
    used: BTreeMap<Address, u64>,
    allowance: BTreeMap<Address, u64>,
    balances: BTreeMap<(Address, Address), i128>,
    issued: BTreeMap<Address, i128>,
    new_assets: BTreeMap<Address, (Address, Hash)>,
    new_codes: BTreeMap<Hash, Code>,
    new_programs: BTreeMap<Address, Program>,
    claims: BTreeMap<Hash, Claim>,
}

impl ObjectVm {
    fn commit_changes(&mut self, c: Changes) {
        let pr = &mut self.programs;
        pr.codes.extend(c.new_codes);
        pr.programs.extend(c.new_programs);
        pr.assets.extend(c.new_assets);
        for ((p, k), v) in c.storage {
            if let Some(x) = pr.programs.get_mut(&p) {
                match v {
                    Some(v) => {
                        x.storage.insert(k, v);
                    }
                    None => {
                        x.storage.remove(&k);
                    }
                }
            }
        }
        for (p, u) in c.used {
            if let Some(x) = pr.programs.get_mut(&p) {
                x.used = u;
            }
        }
        for (p, a) in c.allowance {
            if let Some(x) = pr.programs.get_mut(&p) {
                x.allowance = a;
            }
        }
        for ((p, asset), v) in c.balances {
            if let Some(x) = pr.programs.get_mut(&p) {
                if v == 0 {
                    x.balances.remove(&asset);
                } else {
                    x.balances.insert(asset, Fixed(v));
                }
            }
        }
        for (asset, d) in c.issued {
            let e = self.issued.entry(asset).or_insert(Fixed::ZERO);
            e.0 += d;
            if e.0 == 0 {
                self.issued.remove(&asset);
            }
        }
        self.market.claims.extend(c.claims);
    }
}

/// One running program's view of its session.
struct Frame<'s, 'a> {
    s: &'s mut Session<'a>,
    me: Address,
    code: Hash,
    caller: Caller,
    input: &'s [u8],
    attached: Vec<(Address, Fixed)>,
    ret: Vec<u8>,
    /// What the last program this one called returned.
    last: Vec<u8>,
    entry: u32,
    failure: Option<Failure>,
}

fn words(n: usize) -> u64 {
    (n as u64).div_ceil(4) * cost::PER_WORD
}

fn u64_parts(v: u64) -> (u32, u32) {
    (v as u32, (v >> 32) as u32)
}

impl Frame<'_, '_> {
    fn refuse(&mut self, why: &str) -> Fault {
        self.failure = Some(Failure::host(self.me, why));
        Fault::Host(0)
    }

    fn read_amount(&self, cpu: &Cpu, at: u32) -> Result<i128, Fault> {
        Ok(i128::from_le_bytes(cpu.mem.read_array::<16>(at)?))
    }

    fn sys(&mut self, cpu: &mut Cpu) -> Result<Control, Fault> {
        cpu.charge(cost::SYSCALL)?;
        let n = cpu.regs[reg::A7];
        let a = |i: usize| cpu.regs[reg::A0 + i];
        let (a0, a1, a2, a3, a4, a5) = (a(0), a(1), a(2), a(3), a(4), a(5));
        match n {
            abi::HALT => return Ok(Control::Halt(a0)),
            abi::INPUT_LEN => cpu.set(reg::A0, self.input.len() as u32),
            abi::INPUT_READ => {
                let off = (a1 as usize).min(self.input.len());
                let len = (a2 as usize).min(self.input.len() - off);
                cpu.charge(words(len))?;
                cpu.mem.write(a0, &self.input[off..off + len])?;
                cpu.set(reg::A0, len as u32);
            }
            abi::RETURN => {
                if a1 as usize > MAX_RETURN {
                    return Err(self.refuse("the return data is too long"));
                }
                cpu.charge(words(a1 as usize))?;
                self.ret = cpu.mem.read(a0, a1)?;
            }
            abi::ABORT => {
                let len = (a1 as usize).min(MAX_ABORT) as u32;
                let message = cpu.mem.read(a0, len)?;
                self.failure = Some(Failure { program: self.me, code: a2.max(1), message });
                return Ok(Control::Halt(a2.max(1)));
            }
            abi::EMIT => {
                if !self.s.writable {
                    return Err(self.refuse("a view cannot emit"));
                }
                if self.s.events.len() >= MAX_EVENTS || a2 as usize > MAX_EVENT_DATA {
                    return Err(self.refuse("too many events, or one too long"));
                }
                cpu.charge(cost::EMIT + words(a2 as usize))?;
                let topic = cpu.mem.read_array::<32>(a0)?;
                let data = cpu.mem.read(a1, a2)?;
                self.s.events.push(Event { program: self.me, topic, data });
            }
            abi::STORAGE_GET => {
                if a1 as usize > MAX_KEY {
                    return Err(self.refuse("a key is at most 64 bytes"));
                }
                let key = cpu.mem.read(a0, a1)?;
                cpu.charge(cost::STORAGE_READ + words(key.len()))?;
                match self.s.get(&self.me, &key).map(|v| v.to_vec()) {
                    None => cpu.set(reg::A0, abi::ABSENT),
                    Some(v) => {
                        let n = v.len().min(a3 as usize);
                        cpu.charge(words(n))?;
                        cpu.mem.write(a2, &v[..n])?;
                        cpu.set(reg::A0, v.len() as u32);
                    }
                }
            }
            abi::STORAGE_SET | abi::STORAGE_DEL => {
                if !self.s.writable {
                    return Err(self.refuse("a view cannot write"));
                }
                if a1 as usize > MAX_KEY {
                    return Err(self.refuse("a key is at most 64 bytes"));
                }
                let key = cpu.mem.read(a0, a1)?;
                let value = if n == abi::STORAGE_SET {
                    if a3 as usize > MAX_VALUE {
                        return Err(self.refuse("a value is at most 8 KiB"));
                    }
                    cpu.charge(cost::STORAGE_WRITE + words(key.len() + a3 as usize) + a3 as u64 * cost::STORAGE_BYTE)?;
                    Some(cpu.mem.read(a2, a3)?)
                } else {
                    cpu.charge(cost::STORAGE_WRITE + words(key.len()))?;
                    None
                };
                let me = self.me;
                match self.s.set(&me, &key, value) {
                    Ok(existed) => cpu.set(reg::A0, existed as u32),
                    Err(why) => return Err(self.refuse(why)),
                }
            }
            abi::CONTEXT => {
                let v: Hash = match a0 {
                    abi::CTX_SELF => self.me,
                    abi::CTX_CALLER => self.caller.id(),
                    abi::CTX_ORIGIN => self.s.origin,
                    abi::CTX_CODE => self.code,
                    _ => return Err(self.refuse("unknown context")),
                };
                cpu.charge(words(32))?;
                cpu.mem.write(a1, &v)?;
            }
            abi::INFO => {
                let vm = self.s.base;
                let v: u64 = match a0 {
                    abi::INFO_EPOCH => vm.epoch,
                    abi::INFO_SEQ => vm.seq,
                    abi::INFO_CHAIN => vm.chain_id as u64,
                    abi::INFO_CALLER_KIND => match self.caller {
                        Caller::Account(_) => abi::CALLER_ACCOUNT as u64,
                        Caller::Program(_) => abi::CALLER_PROGRAM as u64,
                    },
                    abi::INFO_DEPTH => self.s.stack.len() as u64 - 1,
                    abi::INFO_CYCLES_LEFT => cpu.cycles_left,
                    abi::INFO_ZCASH_HEIGHT => vm.market.dao_clock.map_or(0, |(h, _)| h as u64),
                    abi::INFO_ATTACHED => self.attached.len() as u64,
                    abi::INFO_ENTRY => self.entry as u64,
                    _ => return Err(self.refuse("unknown info")),
                };
                let (lo, hi) = u64_parts(v);
                cpu.set(reg::A0, lo);
                cpu.set(reg::A1, hi);
            }
            abi::ATTACHED => {
                let Some((asset, amount)) = self.attached.get(a0 as usize).copied() else {
                    return Err(self.refuse("no such attachment"));
                };
                cpu.charge(words(48))?;
                cpu.mem.write(a1, &asset)?;
                cpu.mem.write(a1.wrapping_add(32), &amount.0.to_le_bytes())?;
            }
            abi::BALANCE => {
                let asset = cpu.mem.read_array::<32>(a0)?;
                cpu.charge(cost::STORAGE_READ)?;
                let b = self.s.balance(&self.me, &asset);
                cpu.mem.write(a1, &b.to_le_bytes())?;
            }
            abi::TRANSFER => {
                if !self.s.writable {
                    return Err(self.refuse("a view cannot pay"));
                }
                cpu.charge(cost::VALUE)?;
                let asset = cpu.mem.read_array::<32>(a0)?;
                let amount = self.read_amount(cpu, a1)?;
                let r = self.transfer(cpu, asset, amount, a2, a3, a4)?;
                cpu.set(reg::A0, r);
            }
            abi::MINT => {
                if !self.s.writable {
                    return Err(self.refuse("a view cannot mint"));
                }
                cpu.charge(cost::VALUE)?;
                let tag = cpu.mem.read_array::<32>(a0)?;
                let amount = self.read_amount(cpu, a1)?;
                let asset = program_asset(&self.me, &tag);
                cpu.mem.write(a2, &asset)?;
                let me = self.me;
                let r = if amount <= 0 {
                    abi::BAD_AMOUNT
                } else {
                    match self.s.issue(&asset, amount).and_then(|_| self.s.credit(&me, &asset, amount)) {
                        Ok(()) => {
                            if self.s.issuer(&asset).is_none() {
                                self.s.new_assets.insert(asset, (me, tag));
                            }
                            abi::OK
                        }
                        Err(code) => code,
                    }
                };
                cpu.set(reg::A0, r);
            }
            abi::BURN => {
                if !self.s.writable {
                    return Err(self.refuse("a view cannot burn"));
                }
                cpu.charge(cost::VALUE)?;
                let asset = cpu.mem.read_array::<32>(a0)?;
                let amount = self.read_amount(cpu, a1)?;
                let me = self.me;
                let r = if amount <= 0 {
                    abi::BAD_AMOUNT
                } else if self.s.issuer(&asset) != Some(me) {
                    abi::NOT_ISSUER
                } else {
                    match self.s.debit(&me, &asset, amount) {
                        Ok(()) => {
                            self.s.issue(&asset, -amount).map_err(|_| self.refuse("burn below nothing"))?;
                            abi::OK
                        }
                        Err(c) => c,
                    }
                };
                cpu.set(reg::A0, r);
            }
            abi::ASSET_OF => {
                let p = cpu.mem.read_array::<32>(a0)?;
                let tag = cpu.mem.read_array::<32>(a1)?;
                cpu.charge(cost::HASH)?;
                cpu.mem.write(a2, &program_asset(&p, &tag))?;
            }
            abi::CALL => {
                cpu.charge(cost::CALL)?;
                let target = cpu.mem.read_array::<32>(a0)?;
                if a2 as usize > MAX_INPUT {
                    return Err(self.refuse("the input is too long"));
                }
                cpu.charge(words(a2 as usize))?;
                let input = cpu.mem.read(a1, a2)?;
                let attached = self.read_attachments(cpu, a3, a4)?;
                self.sub_run(cpu, &target, &input, attached, abi::ENTRY_CALL)?;
            }
            abi::RETURN_READ => {
                let off = (a1 as usize).min(self.last.len());
                let len = (a2 as usize).min(self.last.len() - off);
                cpu.charge(words(len))?;
                cpu.mem.write(a0, &self.last[off..off + len])?;
                cpu.set(reg::A0, len as u32);
            }
            abi::CREATE => {
                if !self.s.writable {
                    return Err(self.refuse("a view cannot create"));
                }
                cpu.charge(cost::CREATE)?;
                let code = cpu.mem.read_array::<32>(a0)?;
                let salt = cpu.mem.read_array::<32>(a1)?;
                if a3 as usize > MAX_INPUT {
                    return Err(self.refuse("the input is too long"));
                }
                let init = cpu.mem.read(a2, a3)?;
                let allowance = a4 as u64;
                let addr = program_address(&self.me, &salt);
                if self.s.program(&addr).is_some() {
                    return Err(self.refuse("that program exists"));
                }
                if self.s.code(&code).is_none() {
                    return Err(self.refuse("no such code"));
                }
                if self.s.new_programs.len() >= MAX_CREATES {
                    return Err(self.refuse("too many programs created in one intent"));
                }
                // The child's storage comes out of the parent's: a factory
                // pays for what it makes from what it was sold.
                let me = self.me;
                let need = allowance.saturating_add(PROGRAM_OVERHEAD);
                let mine = self.s.allowance_of(&me);
                if mine < self.s.used_of(&me).saturating_add(need) {
                    return Err(self.refuse("the program's storage is full: fund it for more"));
                }
                self.s.allowance.insert(me, mine - need);
                self.s.add_program(addr, Program { code, admin: None, creator: me, allowance, used: 0, storage: BTreeMap::new(), balances: BTreeMap::new() });
                cpu.mem.write(a5, &addr)?;
                self.sub_run(cpu, &addr, &init, Vec::new(), abi::ENTRY_INIT)?;
            }
            abi::PROGRAM_CODE => {
                let p = cpu.mem.read_array::<32>(a0)?;
                cpu.charge(cost::STORAGE_READ)?;
                match self.s.program(&p).map(|x| x.code) {
                    Some(c) => {
                        cpu.mem.write(a1, &c)?;
                        cpu.set(reg::A0, 1);
                    }
                    None => cpu.set(reg::A0, 0),
                }
            }
            abi::SHA256 | abi::KECCAK256 => {
                if a1 as usize > MAX_INPUT * 4 {
                    return Err(self.refuse("too much to hash at once"));
                }
                cpu.charge(cost::HASH + (a1 as u64).div_ceil(2) * cost::HASH_PER_2)?;
                let data = cpu.mem.slice(a0, a1)?;
                let out: [u8; 32] = if n == abi::SHA256 {
                    Sha256::digest(data).into()
                } else {
                    use sha3::Keccak256;
                    Keccak256::digest(data).into()
                };
                cpu.mem.write(a2, &out)?;
            }
            abi::ED25519_VERIFY => {
                if a2 as usize > MAX_INPUT {
                    return Err(self.refuse("the message is too long"));
                }
                cpu.charge(cost::ED25519 + words(a2 as usize))?;
                let pk = cpu.mem.read_array::<32>(a0)?;
                let msg = cpu.mem.read(a1, a2)?;
                let sig = cpu.mem.read_array::<64>(a3)?;
                let ok = ed25519_dalek::VerifyingKey::from_bytes(&pk)
                    .map(|k| k.verify_strict(&msg, &ed25519_dalek::Signature::from_bytes(&sig)).is_ok())
                    .unwrap_or(false);
                cpu.set(reg::A0, ok as u32);
            }
            abi::SECP256K1_RECOVER => {
                cpu.charge(cost::SECP256K1)?;
                let hash = cpu.mem.read_array::<32>(a0)?;
                let sig = cpu.mem.read_array::<64>(a1)?;
                match recover_eth(&hash, &sig, a2) {
                    Some(addr) => {
                        cpu.mem.write(a3, &addr)?;
                        cpu.set(reg::A0, 1);
                    }
                    None => cpu.set(reg::A0, 0),
                }
            }
            abi::PRICE => {
                cpu.charge(cost::PRICE)?;
                let asset = cpu.mem.read_array::<32>(a0)?;
                match self.s.base.market.lend.prices.get(&asset) {
                    Some(p) => {
                        cpu.mem.write(a1, &p.0.to_le_bytes())?;
                        cpu.set(reg::A0, 1);
                    }
                    None => cpu.set(reg::A0, 0),
                }
            }
            _ => return Err(self.refuse("unknown syscall")),
        }
        Ok(Control::Continue)
    }

    fn read_attachments(&mut self, cpu: &mut Cpu, at: u32, n: u32) -> Result<Vec<(Address, Fixed)>, Fault> {
        if n as usize > MAX_ATTACH {
            return Err(self.refuse("too many attachments"));
        }
        let mut out: Vec<(Address, Fixed)> = Vec::new();
        for i in 0..n {
            let base = at.wrapping_add(i.wrapping_mul(48));
            let asset = cpu.mem.read_array::<32>(base)?;
            let amount = self.read_amount(cpu, base.wrapping_add(32))?;
            if amount <= 0 || out.iter().any(|(a, _)| a == &asset) {
                return Err(self.refuse("an attachment is one asset, once, above nothing"));
            }
            out.push((asset, Fixed(amount)));
        }
        Ok(out)
    }

    /// Run a program below this one, moving `attached` to it first, and
    /// charge this one for every cycle it spent.
    fn sub_run(&mut self, cpu: &mut Cpu, target: &Address, input: &[u8], attached: Vec<(Address, Fixed)>, entry: u32) -> Result<(), Fault> {
        if self.s.program(target).is_none() {
            return Err(self.refuse("no such program"));
        }
        let me = self.me;
        for (asset, amount) in &attached {
            if !self.s.writable {
                return Err(self.refuse("a view cannot pay"));
            }
            if self.s.debit(&me, asset, amount.0).is_err() {
                return Err(self.refuse("the program cannot pay what it attached"));
            }
            if self.s.credit(target, asset, amount.0).is_err() {
                return Err(self.refuse("balance overflow"));
            }
        }
        // The callee's cycles come out of the same budget: synchronise this
        // machine's count into the session before it starts, and back after.
        let before = self.s.spent;
        self.s.spent = before.saturating_add(cpu.cycles_used);
        let start = self.s.spent;
        let r = self.s.run(target, Caller::Program(me), input, attached, entry);
        let used = self.s.spent - start;
        self.s.spent = before;
        cpu.charge(used)?;
        match r {
            Ok(ret) => {
                cpu.set(reg::A0, ret.len() as u32);
                self.last = ret;
                Ok(())
            }
            Err(f) => {
                self.failure = Some(f);
                Err(Fault::Host(0))
            }
        }
    }

    fn transfer(&mut self, cpu: &mut Cpu, asset: Address, amount: i128, kind: u32, to: u32, reference: u32) -> Result<u32, Fault> {
        if amount <= 0 {
            return Ok(abi::BAD_AMOUNT);
        }
        if self.s.payouts >= MAX_PAYOUTS {
            return Err(self.refuse("too many payments in one intent"));
        }
        let me = self.me;
        if self.s.balance(&me, &asset) < amount {
            return Ok(abi::INSUFFICIENT);
        }
        let recipient = match kind {
            abi::TO_CALLER => self.caller,
            abi::TO_ACCOUNT => Caller::Account(cpu.mem.read_array::<32>(to)?),
            abi::TO_PROGRAM => Caller::Program(cpu.mem.read_array::<32>(to)?),
            _ => return Ok(abi::BAD_RECIPIENT),
        };
        let claim = match (kind, recipient) {
            (_, Caller::Program(p)) => {
                if self.s.program(&p).is_none() || p == me {
                    return Ok(abi::BAD_RECIPIENT);
                }
                None
            }
            (abi::TO_CALLER, Caller::Account(a)) => {
                let Some(source) = self.s.source else { return Ok(abi::BAD_RECIPIENT) };
                if self.s.caller_payouts as usize >= MAX_CALLER_PAYOUTS {
                    return Err(self.refuse("too many payments to the caller"));
                }
                let id = claim_id(&source, self.s.caller_payouts);
                if self.s.claim(&id).is_some() {
                    return Err(self.refuse("that nonce still has claims to redeem"));
                }
                self.s.caller_payouts += 1;
                Some((id, a))
            }
            (_, Caller::Account(a)) => {
                let reference = cpu.mem.read_array::<32>(reference)?;
                Some((pay_id(&me, &a, &reference), a))
            }
        };
        self.s.debit(&me, &asset, amount).map_err(|_| self.refuse("balance"))?;
        match (claim, recipient) {
            (Some((id, owner)), _) => {
                if let Err(c) = self.s.owe(id, owner, asset, amount) {
                    // Undo the debit: declining must not move value.
                    self.s.credit(&me, &asset, amount).map_err(|_| self.refuse("balance"))?;
                    return Ok(c);
                }
            }
            (None, Caller::Program(p)) => {
                if let Err(c) = self.s.credit(&p, &asset, amount) {
                    self.s.credit(&me, &asset, amount).map_err(|_| self.refuse("balance"))?;
                    return Ok(c);
                }
            }
            (None, Caller::Account(_)) => unreachable!("an account is paid by a claim"),
        }
        self.s.payouts += 1;
        Ok(abi::OK)
    }
}

impl Host for Frame<'_, '_> {
    fn ecall(&mut self, cpu: &mut Cpu) -> Result<Control, Fault> {
        self.sys(cpu)
    }
}

/// The Ethereum address that signed `hash`, from a 64-byte `r ‖ s` and a
/// recovery id of 0 or 1 (27/28 accepted).
fn recover_eth(hash: &[u8; 32], sig: &[u8; 64], recid: u32) -> Option<[u8; 20]> {
    use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
    let id = match recid {
        0 | 27 => 0u8,
        1 | 28 => 1u8,
        _ => return None,
    };
    let sig = Signature::from_slice(sig).ok()?;
    // Ethereum refuses high-s signatures; so does this.
    if sig.normalize_s().is_some() {
        return None;
    }
    let key = VerifyingKey::recover_from_prehash(hash, &sig, RecoveryId::from_byte(id)?).ok()?;
    let point = key.to_encoded_point(false);
    use sha3::Keccak256;
    let h = Keccak256::digest(&point.as_bytes()[1..]);
    let mut out = [0u8; 20];
    out.copy_from_slice(&h[12..]);
    Some(out)
}

/// What an op that runs no program changes, before it changes it.
pub struct Outcome {
    pub receipts: Vec<Receipt>,
    changes: Changes,
    fee: Option<(Address, Fixed)>,
}

/// What a deploy or a call owes before it runs, all paid by its notes.
struct Bill {
    /// Per asset: attachments, the byte fee and the cycle budget together.
    owed: BTreeMap<Address, i128>,
    fee_asset: Address,
    /// Storage and code bought: kept on success, returned on failure.
    byte_fee: i128,
    /// The cycle budget at the cycle price, paid up front.
    budget_fee: i128,
    cycle_price: i128,
    /// Kept even when the run fails: the new code the intent carried, at the
    /// byte price. The journal keeps those bytes whatever the run does.
    kept_on_failure: i128,
}

impl Bill {
    fn new(t: &Terms, budget: u64, byte_fee: i128, attach: &[(Address, Fixed)]) -> Result<Bill, &'static str> {
        let budget_fee = (budget as i128).checked_mul(t.cycle_price.0).ok_or("fee overflow")?;
        let mut owed: BTreeMap<Address, i128> = BTreeMap::new();
        for (a, v) in attach {
            let e = owed.entry(*a).or_insert(0);
            *e = e.checked_add(v.0).ok_or("overflow")?;
        }
        let fees = byte_fee.checked_add(budget_fee).ok_or("fee overflow")?;
        if fees > 0 {
            let e = owed.entry(t.fee_asset).or_insert(0);
            *e = e.checked_add(fees).ok_or("overflow")?;
        }
        Ok(Bill { owed, fee_asset: t.fee_asset, byte_fee, budget_fee, cycle_price: t.cycle_price.0, kept_on_failure: 0 })
    }

    fn list(&self) -> Vec<(Address, Fixed)> {
        self.owed.iter().map(|(a, v)| (*a, Fixed(*v))).collect()
    }

    /// What `used` cycles cost, never above the budget paid.
    fn cycle_fee(&self, used: u64) -> i128 {
        (used as i128).saturating_mul(self.cycle_price).min(self.budget_fee)
    }

    /// Whether anything can come back, so the refund claims must be free.
    fn may_refund(&self) -> bool {
        self.budget_fee > 0 || self.byte_fee > 0
    }
}

/// Bounds on an attachment list from an intent.
fn check_attach(attach: &[(Address, Fixed)]) -> Result<(), &'static str> {
    if attach.len() > MAX_ATTACH {
        return Err("too many attachments");
    }
    let mut seen = BTreeSet::new();
    for (a, v) in attach {
        if v.0 <= 0 || !seen.insert(*a) {
            return Err("an attachment is one asset, once, above nothing");
        }
    }
    Ok(())
}

/// A failure that cost nothing: refused, and nothing was spent (S3).
fn failed(f: Failure) -> Vec<Receipt> {
    vec![Receipt::Refused("the program failed"), Receipt::ProgramFailed { program: f.program, code: f.code, message: f.message }]
}

impl ObjectVm {
    /// Whether `asset` was made on this ledger rather than deposited: pool
    /// shares, launched and curve tokens, items, lending receipts, and the
    /// assets programs issue. Nothing in the vault backs one, so none leaves
    /// for Zcash, quotes a launch or a curve, or is bridged.
    pub fn is_made_here(&self, asset: &Address) -> bool {
        self.market.is_derived(asset) || self.programs.assets.contains_key(asset)
    }

    pub fn programs_active(&self) -> bool {
        self.epoch >= programs_from(self.chain_id) || crate::probe::forced(crate::probe::Gate::Programs)
    }

    fn terms(&self) -> Result<Terms, &'static str> {
        self.programs.terms.ok_or("programs are not open on this chain yet")
    }

    fn cycles_for(&self, asked: u64) -> Result<u64, &'static str> {
        let t = self.terms()?;
        if asked == 0 || asked > t.max_cycles.min(MAX_CYCLES) {
            return Err("the cycle budget is outside the chain's limit");
        }
        Ok(asked)
    }

    fn fee_for(&self, bytes: u64) -> Result<Option<(Address, Fixed)>, &'static str> {
        let t = self.terms()?;
        let fee = (bytes as i128).checked_mul(t.byte_price.0).ok_or("fee overflow")?;
        Ok((fee > 0).then_some((t.fee_asset, Fixed(fee))))
    }

    /// Pay `owed` (the fee, then any attachment) from `inputs`, returning
    /// the plan, or nothing when nothing is owed and nothing is spent.
    fn plan_paying(&self, who: &AccountId, inputs: &[(Hash, Hash)], change: &[Output], owed: &[(Address, Fixed)]) -> Result<Option<crate::market::Funding>, &'static str> {
        // One asset owed twice (a fee in the asset also attached) is one sum.
        let mut sum: BTreeMap<Address, i128> = BTreeMap::new();
        for (a, v) in owed {
            let e = sum.entry(*a).or_insert(0);
            *e = e.checked_add(v.0).ok_or("overflow")?;
        }
        if sum.is_empty() {
            if !inputs.is_empty() || !change.is_empty() {
                return Err("nothing is owed, so nothing may be spent");
            }
            return Ok(None);
        }
        let owed: Vec<(Address, Fixed)> = sum.into_iter().map(|(a, v)| (a, Fixed(v))).collect();
        self.plan_funding(who, inputs, change, &owed).map(Some)
    }

    /// The refund claims a bill may leave must be free before anything runs:
    /// the same nonce used twice with claims still waiting would collide.
    fn refunds_free(&self, bill: &Bill, src: &Hash) -> Result<(), &'static str> {
        if bill.may_refund() && (0..MAX_REFUNDS).any(|k| self.market.claims.contains_key(&claim_id(src, k))) {
            return Err("that nonce still has claims to redeem");
        }
        Ok(())
    }

    /// Settle a deploy or a call that ran. Success keeps the byte fee and the
    /// cycles used and returns the rest of the budget; a failure keeps only
    /// the cycles it burned and returns everything else, as claims under
    /// `refund_source`; a failure that burned nothing paid is refused.
    #[allow(clippy::too_many_arguments)]
    fn settle_run(
        &mut self,
        who: &AccountId,
        inputs: &[(Hash, Hash)],
        plan: Option<crate::market::Funding>,
        bill: &Bill,
        src: &Hash,
        used: u64,
        ran: Result<(Vec<Receipt>, Changes), Failure>,
    ) -> Vec<Receipt> {
        let cycle_fee = bill.cycle_fee(used);
        // A failure keeps the cycles it burned and the code bytes it carried.
        let kept_on_failure = cycle_fee + bill.kept_on_failure;
        match ran {
            Err(f) if kept_on_failure == 0 => failed(f),
            Err(f) => {
                let mut back = bill.owed.clone();
                *back.entry(bill.fee_asset).or_insert(0) -= kept_on_failure;
                if let Some(p) = plan {
                    self.apply_funding(who, inputs, p);
                }
                self.keep(&bill.fee_asset, kept_on_failure);
                let refunds = self.refund(who, src, &back);
                vec![
                    Receipt::CallFailed { program: f.program, code: f.code, message: f.message },
                    Receipt::ProgramCharged { cycles: used, fee: Fixed(kept_on_failure), refunds },
                ]
            }
            Ok((mut receipts, changes)) => {
                if let Some(p) = plan {
                    self.apply_funding(who, inputs, p);
                }
                let kept = cycle_fee + bill.byte_fee;
                self.keep(&bill.fee_asset, kept);
                self.commit_changes(changes);
                if bill.may_refund() {
                    let back: BTreeMap<Address, i128> = [(bill.fee_asset, bill.budget_fee - cycle_fee)].into_iter().collect();
                    let refunds = self.refund(who, src, &back);
                    receipts.push(Receipt::ProgramCharged { cycles: used, fee: Fixed(kept), refunds });
                }
                receipts
            }
        }
    }

    fn keep(&mut self, asset: &Address, fee: i128) {
        if fee > 0 {
            let e = self.market.pol.entry(*asset).or_insert(Fixed::ZERO);
            e.0 += fee;
        }
    }

    /// Claims for `who` under `src`, one per asset above nothing, `k` in
    /// asset order. `refunds_free` checked the ids before anything ran.
    fn refund(&mut self, who: &AccountId, src: &Hash, back: &BTreeMap<Address, i128>) -> Vec<Hash> {
        let mut ids = Vec::new();
        for (asset, v) in back.iter().filter(|(_, v)| **v > 0) {
            let id = claim_id(src, ids.len() as u8);
            self.market.claims.insert(id, Claim { owner: *who, asset: *asset, amount: Fixed(*v) });
            ids.push(id);
        }
        ids
    }

    fn settle_outcome(&mut self, who: &AccountId, inputs: &[(Hash, Hash)], plan: Option<crate::market::Funding>, o: Outcome) -> Vec<Receipt> {
        if let Some(f) = plan {
            self.apply_funding(who, inputs, f);
        }
        if let Some((asset, fee)) = o.fee {
            let e = self.market.pol.entry(asset).or_insert(Fixed::ZERO);
            e.0 += fee.0;
        }
        self.commit_changes(o.changes);
        o.receipts
    }

    pub(crate) fn apply_set_program_terms(&mut self, fee_asset: &Address, byte_price: Fixed, cycle_price: Fixed, max_cycles: u64) -> Result<Receipt, &'static str> {
        if byte_price.0 < 0 || cycle_price.0 < 0 {
            return Err("a price cannot be below nothing");
        }
        if max_cycles == 0 || max_cycles > MAX_CYCLES {
            return Err("the cycle limit is outside what the VM allows");
        }
        // Free compute and storage are for devnets: anywhere else a failing
        // run or a write must cost its sender something.
        if !crate::new_rules_from_genesis(self.chain_id) && (byte_price.0 == 0 || cycle_price.0 == 0) {
            return Err("this chain must price both storage and cycles");
        }
        // Every fee a bill can add up must fit: the most code and storage at
        // the byte price, the most cycles at the cycle price.
        let most_bytes = (MAX_CODE as i128 + MAX_ALLOWANCE as i128 + PROGRAM_OVERHEAD as i128).checked_mul(byte_price.0);
        let most_cycles = (MAX_CYCLES as i128).checked_mul(cycle_price.0);
        if most_bytes.zip(most_cycles).and_then(|(a, b)| a.checked_add(b)).is_none_or(|t| t > crate::MAX_LISTING_PRICE) {
            return Err("a price that high could not be paid");
        }
        self.programs.terms = Some(Terms { fee_asset: *fee_asset, byte_price, cycle_price, max_cycles });
        Ok(Receipt::ProgramTermsSet { fee_asset: *fee_asset, byte_price, cycle_price, max_cycles })
    }

    /// Code given inline (checked against its hash) or already uploaded.
    fn resolve_code(&self, code_hash: &Hash, code: &[u8]) -> Result<Option<Code>, &'static str> {
        if code.is_empty() {
            return if self.programs.codes.contains_key(code_hash) { Ok(None) } else { Err("no such code: send its bytes") };
        }
        if code.len() > MAX_CODE {
            return Err("the code is too large");
        }
        if &code_hash_of(code) != code_hash {
            return Err("the code does not hash to its id");
        }
        // Bytes already uploaded are named by their id alone: carrying them
        // again would put them in the journal again for nothing.
        if self.programs.codes.contains_key(code_hash) {
            return Err("that code is already uploaded");
        }
        zyn_rv::elf::parse(code, MEM_SIZE).map_err(|_| "the code is not an rv32im program this VM loads")?;
        Ok(Some(Code { bytes: code.to_vec(), uploader: [0u8; 32] }))
    }

    /// A deploy's checks and what it owes, before anything runs: the VM's
    /// test, and the node door's (`program_refusal`).
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn plan_deploy(
        &self,
        deployer: &AccountId,
        code_hash: &Hash,
        code: &[u8],
        salt: &Hash,
        allowance: u64,
        init: &[u8],
        nonce: &Hash,
        max_cycles: u64,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Result<(u64, Address, Option<Code>, Bill, Hash, Option<crate::market::Funding>), &'static str> {
        let budget = self.cycles_for(max_cycles)?;
        if allowance > MAX_ALLOWANCE {
            return Err("more storage than one program may hold");
        }
        if init.len() > MAX_INPUT {
            return Err("the input is too long");
        }
        let addr = program_address(deployer, salt);
        if self.programs.programs.contains_key(&addr) {
            return Err("that program exists");
        }
        let new_code = self.resolve_code(code_hash, code)?;
        let code_bytes = new_code.as_ref().map_or(0, |c| c.bytes.len() as u64);
        let byte_fee = self.fee_for(code_bytes + allowance + PROGRAM_OVERHEAD)?.map_or(0, |(_, f)| f.0);
        let mut bill = Bill::new(&self.terms()?, budget, byte_fee, &[])?;
        bill.kept_on_failure = self.fee_for(code_bytes)?.map_or(0, |(_, f)| f.0);
        let src = refund_source(deployer, nonce);
        self.refunds_free(&bill, &src)?;
        let plan = self.plan_paying(deployer, inputs, change, &bill.list())?;
        Ok((budget, addr, new_code, bill, src, plan))
    }

    /// A call's checks and what it owes, before anything runs.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn plan_call(
        &self,
        caller: &AccountId,
        program: &ProgramId,
        target: &Address,
        input: &[u8],
        attach: &[(Address, Fixed)],
        nonce: &Hash,
        max_cycles: u64,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Result<(u64, Bill, Hash, Option<crate::market::Funding>), &'static str> {
        let budget = self.cycles_for(max_cycles)?;
        let p = self.programs.programs.get(target).ok_or("no such program")?;
        if *program != call_program(&p.code) {
            return Err("the program's code is not the code this call was signed for");
        }
        if input.len() > MAX_INPUT {
            return Err("the input is too long");
        }
        check_attach(attach)?;
        let bill = Bill::new(&self.terms()?, budget, 0, attach)?;
        let src = refund_source(caller, nonce);
        self.refunds_free(&bill, &src)?;
        let plan = self.plan_paying(caller, inputs, change, &bill.list())?;
        Ok((budget, bill, src, plan))
    }

    #[allow(clippy::type_complexity)]
    fn plan_fund(&self, funder: &AccountId, target: &Address, bytes: u64, inputs: &[(Hash, Hash)], change: &[Output]) -> Result<(u64, Option<(Address, Fixed)>, Option<crate::market::Funding>), &'static str> {
        let p = self.programs.programs.get(target).ok_or("no such program")?;
        let allowance = p.allowance.checked_add(bytes).filter(|a| *a <= MAX_ALLOWANCE).ok_or("more storage than one program may hold")?;
        if bytes == 0 {
            return Err("fund at least one byte");
        }
        let fee = self.fee_for(bytes)?;
        let plan = self.plan_paying(funder, inputs, change, fee.as_slice())?;
        Ok((allowance, fee, plan))
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn plan_upgrade(&self, admin: &AccountId, target: &Address, code_hash: &Hash, code: &[u8], inputs: &[(Hash, Hash)], change: &[Output]) -> Result<(Option<Code>, Option<(Address, Fixed)>, Option<crate::market::Funding>), &'static str> {
        self.terms()?;
        let p = self.programs.programs.get(target).ok_or("no such program")?;
        if p.admin != Some(*admin) {
            return Err("only the program's admin may change it");
        }
        let new_code = self.resolve_code(code_hash, code)?;
        let fee = self.fee_for(new_code.as_ref().map_or(0, |c| c.bytes.len() as u64))?;
        let plan = self.plan_paying(admin, inputs, change, fee.as_slice())?;
        Ok((new_code, fee, plan))
    }

    #[allow(clippy::type_complexity)]
    fn plan_upload(&self, uploader: &AccountId, code: &[u8], inputs: &[(Hash, Hash)], change: &[Output]) -> Result<(Code, Option<(Address, Fixed)>, Option<crate::market::Funding>), &'static str> {
        if code.is_empty() {
            return Err("no code to upload");
        }
        let new_code = self.resolve_code(&code_hash_of(code), code)?.ok_or("that code is already uploaded")?;
        let fee = self.fee_for(new_code.bytes.len() as u64)?;
        let plan = self.plan_paying(uploader, inputs, change, fee.as_slice())?;
        Ok((new_code, fee, plan))
    }

    /// Why the VM would refuse `op` before any program runs, if it would:
    /// the same checks the op's apply makes first, with nothing changed.
    /// The node's door asks this and refuses without journalling, so an op
    /// that could never apply (code that does not load, notes that do not
    /// pay, a call the terms do not fund) costs the journal nothing.
    /// Inclusion, not consensus: `apply` makes the same checks itself.
    pub fn program_refusal(&self, op: &crate::Op) -> Option<&'static str> {
        use crate::Op;
        let r = match op {
            Op::SetProgramTerms { program, .. } => (*program != terms_program()).then_some("wrong program for program terms").map_or(Ok(()), Err),
            Op::Deploy { deployer, program, code_hash, code, salt, allowance, init, nonce, max_cycles, inputs, change, .. } => {
                if *program != deploy_program() {
                    Err("wrong program for a deploy")
                } else {
                    self.plan_deploy(deployer, code_hash, code, salt, *allowance, init, nonce, *max_cycles, inputs, change).map(|_| ())
                }
            }
            Op::Call { caller, program, target, input, attach, nonce, max_cycles, inputs, change } => {
                self.plan_call(caller, program, target, input, attach, nonce, *max_cycles, inputs, change).map(|_| ())
            }
            Op::FundProgram { funder, program, target, bytes, inputs, change } => {
                if *program != fund_program() {
                    Err("wrong program for funding a program")
                } else {
                    self.plan_fund(funder, target, *bytes, inputs, change).map(|_| ())
                }
            }
            Op::Upgrade { admin, program, target, code_hash, code, inputs, change, .. } => {
                if *program != admin_program() {
                    Err("wrong program for a program's admin")
                } else {
                    self.plan_upgrade(admin, target, code_hash, code, inputs, change).map(|_| ())
                }
            }
            Op::UploadCode { uploader, program, code, inputs, change } => {
                if *program != deploy_program() {
                    Err("wrong program for uploading code")
                } else {
                    self.plan_upload(uploader, code, inputs, change).map(|_| ())
                }
            }
            _ => Ok(()),
        };
        r.err()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_deploy(
        &mut self,
        deployer: &AccountId,
        code_hash: &Hash,
        code: &[u8],
        salt: &Hash,
        admin: Option<AccountId>,
        allowance: u64,
        init: &[u8],
        nonce: &Hash,
        max_cycles: u64,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Vec<Receipt> {
        let (budget, addr, new_code, bill, src, plan) = match self.plan_deploy(deployer, code_hash, code, salt, allowance, init, nonce, max_cycles, inputs, change) {
            Ok(x) => x,
            Err(why) => return vec![Receipt::Refused(why)],
        };
        let (ran, used) = {
            let mut s = Session::new(self, *deployer, Some(call_source(deployer, nonce)), budget, true);
            if let Some(mut c) = new_code {
                c.uploader = *deployer;
                s.new_codes.insert(*code_hash, c);
            }
            s.add_program(addr, Program { code: *code_hash, admin, creator: *deployer, allowance, used: 0, storage: BTreeMap::new(), balances: BTreeMap::new() });
            let r = s.run(&addr, Caller::Account(*deployer), init, Vec::new(), abi::ENTRY_INIT);
            let used = s.cycles();
            let ran = r.map(|out| {
                let mut receipts = vec![Receipt::Deployed { program: addr, code: *code_hash }];
                receipts.push(Receipt::Called { program: addr, cycles: used, output: out, claims: s.claim_ids().to_vec() });
                receipts.extend(s.events().iter().map(|e| Receipt::ProgramEvent { program: e.program, topic: e.topic, data: e.data.clone() }));
                receipts
            });
            (ran.map(|r| (r, s.finish())), used)
        };
        self.settle_run(deployer, inputs, plan, &bill, &src, used, ran)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_call(
        &mut self,
        caller: &AccountId,
        program: &ProgramId,
        target: &Address,
        input: &[u8],
        attach: &[(Address, Fixed)],
        nonce: &Hash,
        max_cycles: u64,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Vec<Receipt> {
        let (budget, bill, src, plan) = match self.plan_call(caller, program, target, input, attach, nonce, max_cycles, inputs, change) {
            Ok(x) => x,
            Err(why) => return vec![Receipt::Refused(why)],
        };
        let (ran, used) = {
            let mut s = Session::new(self, *caller, Some(call_source(caller, nonce)), budget, true);
            for (asset, v) in attach {
                if s.credit(target, asset, v.0).is_err() {
                    return vec![Receipt::Refused("balance overflow")];
                }
            }
            let r = s.run(target, Caller::Account(*caller), input, attach.to_vec(), abi::ENTRY_CALL);
            let used = s.cycles();
            let ran = r.map(|out| {
                let mut receipts = vec![Receipt::Called { program: *target, cycles: used, output: out, claims: s.claim_ids().to_vec() }];
                receipts.extend(s.events().iter().map(|e| Receipt::ProgramEvent { program: e.program, topic: e.topic, data: e.data.clone() }));
                receipts
            });
            (ran.map(|r| (r, s.finish())), used)
        };
        self.settle_run(caller, inputs, plan, &bill, &src, used, ran)
    }

    pub(crate) fn apply_fund_program(&mut self, funder: &AccountId, target: &Address, bytes: u64, inputs: &[(Hash, Hash)], change: &[Output]) -> Vec<Receipt> {
        let (allowance, fee, plan) = match self.plan_fund(funder, target, bytes, inputs, change) {
            Ok(x) => x,
            Err(why) => return vec![Receipt::Refused(why)],
        };
        let mut c = Session::new(self, *funder, None, 0, true).finish();
        c.allowance.insert(*target, allowance);
        let o = Outcome { receipts: vec![Receipt::ProgramFunded { program: *target, allowance }], changes: c, fee };
        self.settle_outcome(funder, inputs, plan, o)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_upgrade(
        &mut self,
        admin: &AccountId,
        target: &Address,
        code_hash: &Hash,
        code: &[u8],
        new_admin: Option<AccountId>,
        inputs: &[(Hash, Hash)],
        change: &[Output],
    ) -> Vec<Receipt> {
        let (new_code, fee, plan) = match self.plan_upgrade(admin, target, code_hash, code, inputs, change) {
            Ok(x) => x,
            Err(why) => return vec![Receipt::Refused(why)],
        };
        let mut c = Session::new(self, *admin, None, 0, true).finish();
        if let Some(mut code) = new_code {
            code.uploader = *admin;
            c.new_codes.insert(*code_hash, code);
        }
        let o = Outcome { receipts: vec![Receipt::ProgramUpgraded { program: *target, code: *code_hash, admin: new_admin }], changes: c, fee };
        let r = self.settle_outcome(admin, inputs, plan, o);
        if let Some(p) = self.programs.programs.get_mut(target) {
            p.code = *code_hash;
            p.admin = new_admin;
        }
        r
    }

    pub(crate) fn apply_upload_code(&mut self, uploader: &AccountId, code: &[u8], inputs: &[(Hash, Hash)], change: &[Output]) -> Vec<Receipt> {
        let h = code_hash_of(code);
        let (mut new_code, fee, plan) = match self.plan_upload(uploader, code, inputs, change) {
            Ok(x) => x,
            Err(why) => return vec![Receipt::Refused(why)],
        };
        new_code.uploader = *uploader;
        let mut c = Session::new(self, *uploader, None, 0, true).finish();
        c.new_codes.insert(h, new_code);
        let o = Outcome { receipts: vec![Receipt::CodeUploaded { code: h }], changes: c, fee };
        self.settle_outcome(uploader, inputs, plan, o)
    }

    /// What a view reads, and nothing else: the chain's id and clock, the
    /// programs, the posted prices and the Zcash clock. Small enough to copy
    /// after every intent that changes programs, so views run on a copy and
    /// never hold the node.
    pub fn view_state(&self) -> ObjectVm {
        let mut v = <ObjectVm as zyn_vm::spec::MicrochainVm>::genesis(self.chain_id, self.limits);
        v.epoch = self.epoch;
        v.seq = self.seq;
        v.programs = self.programs.clone();
        v.market.lend.prices = self.market.lend.prices.clone();
        v.market.dao_clock = self.market.dao_clock;
        v
    }

    /// Run `target` read-only: what a front end asks a program without an
    /// intent. Nothing it does is kept; writes, payments and events refuse.
    ///
    /// Nobody signed a view, so it has no caller: `caller` and `origin` are
    /// the zero account, never one the asker names. A program that answers
    /// about an account takes it as input, and treats the answer as public.
    pub fn view(&self, target: &Address, input: &[u8], max_cycles: u64) -> Result<(Vec<u8>, u64), Failure> {
        let budget = max_cycles.min(MAX_CYCLES);
        let nobody = [0u8; 32];
        let mut s = Session::new(self, nobody, None, budget, false);
        let out = s.run(target, Caller::Account(nobody), input, Vec::new(), abi::ENTRY_VIEW)?;
        Ok((out, s.cycles()))
    }
}

/// [`code_hash`], under the name the ops use.
pub fn code_hash_of(code: &[u8]) -> Hash {
    code_hash(code)
}
