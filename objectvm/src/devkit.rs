//! Test a program against the real ledger, in-process: `DevChain`.
//!
//! For program authors: build your ELF, then in a `#[test]`:
//!
//! ```ignore
//! use objectvm::devkit::DevChain;
//! let mut c = DevChain::new();                       // devnet chain 7, programs open, free storage
//! let alice = c.account(1);
//! c.mint(alice, DevChain::ZEC, 100);
//! let p = c.deploy(alice, &std::fs::read("my.elf")?, &[]).unwrap();
//! let out = c.call(alice, p, &[0], &[(DevChain::ZEC, 5 * DevChain::WAD)]).unwrap();
//! c.redeem(alice, &out.claims);
//! ```
//!
//! Every step goes through `apply`, exactly as a node runs it, and after each
//! one the kit checks what a node would halt on: supply is conserved, and the
//! state survives its own encoding. A failing program comes back as `Err` with
//! its status and message. Signatures are not checked here (the node's door
//! does that): any account may act.

use std::collections::BTreeMap;

use zyn_vm::commit::Hash;
use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
use zyn_vm::object::{nullifier, Note};
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::{program, Fixed};

use crate::programs::{self, code_hash, program_address};
use crate::{Limits, ObjectVm, Op, Output, Receipt};

/// What a call returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Called {
    pub output: Vec<u8>,
    pub cycles: u64,
    /// Claims its payments to accounts made.
    pub claims: Vec<Hash>,
    /// What the call kept in fees, and the claims returning the rest of its
    /// cycle budget (empty where cycles are free).
    pub fee: Fixed,
    pub refunds: Vec<Hash>,
    /// (program, topic, data) of each event.
    pub events: Vec<([u8; 32], Hash, Vec<u8>)>,
    /// The call's nonce: its payments to the caller derive from it.
    pub nonce: Hash,
}

/// Why something did not apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DevError {
    /// The VM refused the intent before any program ran.
    Refused(&'static str),
    /// A program failed: its status and message. Where cycles cost
    /// something, the intent still applied: `fee` was kept and `refunds`
    /// return the rest (attachments, the unused budget, a deploy's bytes).
    Failed { program: [u8; 32], code: u32, message: String, fee: Fixed, refunds: Vec<Hash> },
}

pub struct DevChain {
    pub vm: ObjectVm,
    seq: u64,
    salt: u64,
    /// The cycle budget every deploy and call names.
    pub cycles: u64,
}

impl Default for DevChain {
    fn default() -> Self {
        DevChain::new()
    }
}

impl DevChain {
    /// A stand-in asset for tests.
    pub const ZEC: [u8; 32] = [0x10; 32];
    pub const WAD: i128 = 1_000_000_000_000_000_000;

    /// Chain 7 with programs open: storage and cycles free, 20M a call.
    pub fn new() -> DevChain {
        DevChain::with_terms(Fixed::ZERO, Fixed::ZERO, 20_000_000)
    }

    /// Terms of your own, paid in [`DevChain::ZEC`]; calls name `max_cycles`.
    pub fn with_terms(byte_price: Fixed, cycle_price: Fixed, max_cycles: u64) -> DevChain {
        let mut c = DevChain { vm: ObjectVm::genesis(7, Limits { max_io: 16 }), seq: 0, salt: 0, cycles: max_cycles };
        c.must(Op::SetProgramTerms { program: programs::terms_program(), fee_asset: Self::ZEC, byte_price, cycle_price, max_cycles });
        c
    }

    /// The cycle budget's fee at the terms' price.
    fn budget_fee(&self) -> i128 {
        self.vm.programs.terms.map_or(0, |t| t.cycle_price.0 * self.cycles as i128)
    }

    /// A test account: `[n; 32]`.
    pub fn account(&self, n: u8) -> AccountId {
        [n; 32]
    }

    fn fresh(&mut self) -> Hash {
        self.salt += 1;
        let mut h = [0x5a; 32];
        h[..8].copy_from_slice(&self.salt.to_be_bytes());
        h
    }

    /// Apply one intent; check conservation and the state's round trip.
    pub fn apply(&mut self, op: Op) -> Vec<Receipt> {
        self.seq += 1;
        let r = self.vm.apply(self.seq, &op);
        assert_eq!(self.vm.conserved(), Ok(()), "supply is not conserved after {op:?}");
        assert_eq!(ObjectVm::decode(&self.vm.encode()).as_ref(), Some(&self.vm), "the state does not survive its encoding");
        r
    }

    fn must(&mut self, op: Op) -> Vec<Receipt> {
        let r = self.apply(op);
        assert!(!r.iter().any(ObjectVm::rejected), "{r:?}");
        r
    }

    fn outcome(r: Vec<Receipt>) -> Result<Vec<Receipt>, DevError> {
        let text = |m: &[u8]| String::from_utf8_lossy(m).into_owned();
        match (r.first(), r.get(1)) {
            (Some(Receipt::Refused(_)), Some(Receipt::ProgramFailed { program, code, message })) => {
                Err(DevError::Failed { program: *program, code: *code, message: text(message), fee: Fixed::ZERO, refunds: Vec::new() })
            }
            (Some(Receipt::CallFailed { program, code, message }), Some(Receipt::ProgramCharged { fee, refunds, .. })) => {
                Err(DevError::Failed { program: *program, code: *code, message: text(message), fee: *fee, refunds: refunds.clone() })
            }
            (Some(Receipt::Refused(why)), _) => Err(DevError::Refused(why)),
            _ => Ok(r),
        }
    }

    /// Close the epoch (programs see `epoch()` move).
    pub fn seal(&mut self) {
        self.must(Op::Seal);
    }

    /// Give `owner` a note of `whole` units of `asset`.
    pub fn mint(&mut self, owner: AccountId, asset: [u8; 32], whole: i64) {
        let nonce = self.fresh();
        self.must(Op::Mint { asset, amount: Fixed::whole(whole), owner, nonce });
    }

    /// What `owner` holds of `asset`, in notes.
    pub fn balance(&self, owner: AccountId, asset: [u8; 32]) -> i128 {
        self.vm.live.values().filter(|n| n.owner == owner && n.asset == asset).map(|n| n.amount.0).sum()
    }

    fn note(&mut self, owner: AccountId, asset: [u8; 32], amount: Fixed) -> Output {
        let enc = seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").expect("seal");
        Output { note: Note { asset, amount, owner, nonce: self.fresh() }, enc }
    }

    fn fund(&mut self, owner: AccountId, owed: &[([u8; 32], i128)]) -> (Vec<(Hash, Hash)>, Vec<Output>) {
        let mut inputs = Vec::new();
        let mut change = Vec::new();
        let mut used = std::collections::BTreeSet::new();
        for (asset, amount) in owed {
            let mut sum = 0i128;
            let notes: Vec<(Hash, Note)> = self.vm.live.iter().map(|(c, n)| (*c, *n)).collect();
            for (c, n) in notes {
                if sum >= *amount {
                    break;
                }
                if n.owner == owner && n.asset == *asset && used.insert(c) {
                    inputs.push((c, nullifier(&[owner[0]; 32], &c)));
                    sum += n.amount.0;
                }
            }
            assert!(sum >= *amount, "the account holds too little to attach that");
            if sum > *amount {
                change.push(self.note(owner, *asset, Fixed(sum - *amount)));
            }
        }
        (inputs, change)
    }

    /// Deploy `code` with `init` as `deployer` (the admin), 64 KiB of storage.
    pub fn deploy(&mut self, deployer: AccountId, code: &[u8], init: &[u8]) -> Result<[u8; 32], DevError> {
        let salt = self.fresh();
        let nonce = self.fresh();
        let price = self.vm.programs.terms.map_or(0, |t| t.byte_price.0);
        let allowance = 64 * 1024;
        let fee = (code.len() as i128 + allowance as i128 + programs::PROGRAM_OVERHEAD as i128) * price + self.budget_fee();
        let (inputs, change) = if fee > 0 { self.fund(deployer, &[(Self::ZEC, fee)]) } else { (Vec::new(), Vec::new()) };
        let uploaded = self.vm.programs.codes.contains_key(&code_hash(code));
        Self::outcome(self.apply(Op::Deploy {
            deployer,
            program: programs::deploy_program(),
            code_hash: code_hash(code),
            // Code already on the chain is named by its id alone.
            code: if uploaded { Vec::new() } else { code.to_vec() },
            salt,
            admin: Some(deployer),
            allowance,
            init: init.to_vec(),
            nonce,
            max_cycles: self.cycles,
            inputs,
            change,
        }))?;
        Ok(program_address(&deployer, &salt))
    }

    /// Call `target` as `caller`, attaching notes the caller holds.
    pub fn call(&mut self, caller: AccountId, target: [u8; 32], input: &[u8], attach: &[([u8; 32], i128)]) -> Result<Called, DevError> {
        let code = self.vm.programs.programs.get(&target).map(|p| p.code).ok_or(DevError::Refused("no such program"))?;
        let mut owed: BTreeMap<[u8; 32], i128> = attach.iter().copied().collect();
        let fee = self.budget_fee();
        if fee > 0 {
            *owed.entry(Self::ZEC).or_insert(0) += fee;
        }
        let owed: Vec<([u8; 32], i128)> = owed.into_iter().collect();
        let (inputs, change) = self.fund(caller, &owed);
        let nonce = self.fresh();
        let r = Self::outcome(self.apply(Op::Call {
            caller,
            program: programs::call_program(&code),
            target,
            input: input.to_vec(),
            attach: attach.iter().map(|(a, v)| (*a, Fixed(*v))).collect(),
            nonce,
            max_cycles: self.cycles,
            inputs,
            change,
        }))?;
        let mut out = Called { output: Vec::new(), cycles: 0, claims: Vec::new(), fee: Fixed::ZERO, refunds: Vec::new(), events: Vec::new(), nonce };
        for x in r {
            match x {
                Receipt::Called { output, cycles, claims, .. } => {
                    out.output = output;
                    out.cycles = cycles;
                    out.claims = claims;
                }
                Receipt::ProgramEvent { program, topic, data } => out.events.push((program, topic, data)),
                Receipt::ProgramCharged { fee, refunds, .. } => {
                    out.fee = fee;
                    out.refunds = refunds;
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// Run a view.
    pub fn view(&self, target: [u8; 32], input: &[u8]) -> Result<Vec<u8>, DevError> {
        self.vm
            .view(&target, input, 10_000_000)
            .map(|(o, _)| o)
            .map_err(|f| DevError::Failed { program: f.program, code: f.code, message: String::from_utf8_lossy(&f.message).into_owned(), fee: Fixed::ZERO, refunds: Vec::new() })
    }

    /// Redeem claims into notes for `owner`.
    pub fn redeem(&mut self, owner: AccountId, claims: &[Hash]) {
        if claims.is_empty() {
            return;
        }
        let mut outputs = Vec::new();
        let owed: BTreeMap<Hash, ([u8; 32], Fixed)> = claims
            .iter()
            .map(|id| {
                let c = self.vm.market.claims.get(id).expect("no such claim");
                assert_eq!(c.owner, owner, "not this account's claim");
                (*id, (c.asset, c.amount))
            })
            .collect();
        for (asset, amount) in owed.values() {
            outputs.push(self.note(owner, *asset, *amount));
        }
        self.must(Op::Claim { owner, program: program::claim(), claims: owed.keys().copied().collect(), outputs });
    }
}
