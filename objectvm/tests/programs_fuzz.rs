//! Paid programs, at random: deploys and calls that succeed, abort, run out
//! of cycles, nest, and pay their caller; the fee asset also attached; nonces
//! reused within and across accounts; redemptions in between. After every
//! op: conservation (S11), the state's round trip, a rejection changing
//! nothing (S3), and per asset, what the signer lost equals what the pot and
//! the programs gained. Written by the cold re-review of the settlement
//! (DECISIONS §197.10), kept as a regression test.

use std::collections::BTreeMap;

use objectvm::programs::{self, call_program, code_hash, program_address, refund_source};
use objectvm::{market, Limits, ObjectVm, Op, Output, Receipt};
use zyn_vm::commit::Hash;
use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
use zyn_vm::object::{nullifier, Note};
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::{program, Fixed};

const DEVNET: u32 = 7;
const ZEC: [u8; 32] = [0x10; 32];
const TOK: [u8; 32] = [0x70; 32];
const WAD: i128 = 1_000_000_000_000_000_000;
const PEOPLE: [AccountId; 3] = [[0xA1; 32], [0xB0; 32], [0xC0; 32]];

fn elf(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/programs/{name}.elf", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn enc() -> zyn_vm::note_enc::EncryptedNote {
    seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

struct Chain {
    vm: ObjectVm,
    seq: u64,
    salt: u64,
}

impl Chain {
    fn apply(&mut self, op: Op) -> Vec<Receipt> {
        self.seq += 1;
        let before = self.vm.clone();
        let r = self.vm.apply(self.seq, &op);
        assert_eq!(self.vm.conserved(), Ok(()), "S11 after {op:?} -> {r:?}");
        let back = ObjectVm::decode(&self.vm.encode()).expect("decodes");
        assert_eq!(back, self.vm);
        if r.iter().any(ObjectVm::rejected) {
            assert_eq!(self.vm.sections()[1..], before.sections()[1..], "S3: a rejection changed state: {r:?}");
        }
        r
    }
    fn fresh(&mut self) -> Hash {
        self.salt += 1;
        let mut h = [0x5a; 32];
        h[..8].copy_from_slice(&self.salt.to_be_bytes());
        h
    }
    fn note(&mut self, owner: AccountId, asset: [u8; 32], amount: i128) -> Output {
        Output { note: Note { asset, amount: Fixed(amount), owner, nonce: self.fresh() }, enc: enc() }
    }
    /// Notes covering `owed` exactly, with change.
    fn fund(&mut self, who: AccountId, owed: &BTreeMap<[u8; 32], i128>) -> Option<(Vec<(Hash, Hash)>, Vec<Output>)> {
        let mut inputs = Vec::new();
        let mut change = Vec::new();
        for (asset, amount) in owed {
            let mut sum = 0i128;
            let notes: Vec<(Hash, Note)> = self.vm.live.iter().filter(|(_, n)| n.owner == who && &n.asset == asset).map(|(c, n)| (*c, *n)).collect();
            for (c, n) in notes {
                if sum >= *amount {
                    break;
                }
                inputs.push((c, nullifier(&[who[0]; 32], &c)));
                sum += n.amount.0;
            }
            if sum < *amount {
                return None;
            }
            if sum > *amount {
                change.push(self.note(who, *asset, sum - amount));
            }
        }
        Some((inputs, change))
    }
    /// Everything `who` owns: notes and claims, per asset.
    fn wealth(&self, who: AccountId) -> BTreeMap<[u8; 32], i128> {
        let mut w = BTreeMap::new();
        for n in self.vm.live.values().filter(|n| n.owner == who) {
            *w.entry(n.asset).or_insert(0) += n.amount.0;
        }
        for c in self.vm.market.claims.values().filter(|c| c.owner == who) {
            *w.entry(c.asset).or_insert(0) += c.amount.0;
        }
        w
    }
    fn redeem_all(&mut self, who: AccountId) {
        let ids: Vec<Hash> = self.vm.market.claims.iter().filter(|(_, c)| c.owner == who).map(|(i, _)| *i).take(8).collect();
        if ids.is_empty() {
            return;
        }
        let mut outputs = Vec::new();
        for id in &ids {
            let c = self.vm.market.claims[id];
            outputs.push(self.note(who, c.asset, c.amount.0));
        }
        let r = self.apply(Op::Claim { owner: who, program: program::claim(), claims: ids, outputs });
        assert!(!r.iter().any(ObjectVm::rejected), "{r:?}");
    }
}

fn run(seed: u64, fee_asset: [u8; 32], byte_price: i128, cycle_price: i128, steps: usize) {
    let mut rng = Rng(seed);
    let mut c = Chain { vm: ObjectVm::genesis(DEVNET, Limits { max_io: 16 }), seq: 0, salt: 0 };
    let r = c.apply(Op::SetProgramTerms { program: programs::terms_program(), fee_asset: ZEC, byte_price: Fixed(0), cycle_price: Fixed(0), max_cycles: 3_000_000 });
    assert!(!r.iter().any(ObjectVm::rejected), "{r:?}");
    for who in PEOPLE {
        for asset in [ZEC, TOK] {
            for _ in 0..6 {
                let nonce = c.fresh();
                c.apply(Op::Mint { asset, amount: Fixed::whole(50), owner: who, nonce });
            }
        }
    }
    // Free deploys of the kits, then the real terms.
    let mut kits = Vec::new();
    for i in 0..2 {
        let code = elf("testkit");
        let (salt, nonce) = (c.fresh(), c.fresh());
        // Uploaded once; named by its id after that.
        let code_hash = code_hash(&code);
        let code = if i == 0 { code } else { Vec::new() };
        let r = c.apply(Op::Deploy { deployer: PEOPLE[0], program: programs::deploy_program(), code_hash, code, salt, admin: None, allowance: 64 * 1024, init: vec![], nonce, max_cycles: 1_000_000, inputs: vec![], change: vec![] });
        assert!(!r.iter().any(ObjectVm::rejected), "{r:?}");
        kits.push(program_address(&PEOPLE[0], &salt));
    }
    let r = c.apply(Op::SetProgramTerms { program: programs::terms_program(), fee_asset, byte_price: Fixed(byte_price), cycle_price: Fixed(cycle_price), max_cycles: 3_000_000 });
    assert!(!r.iter().any(ObjectVm::rejected), "{r:?}");
    let nonces: Vec<Hash> = (0..4u8).map(|i| [0xD0 + i; 32]).collect();
    let mut stats: BTreeMap<&'static str, u32> = BTreeMap::new();

    for _ in 0..steps {
        let who = PEOPLE[rng.below(3) as usize];
        let nonce = nonces[rng.below(4) as usize];
        let budget = [50_000u64, 400_000, 3_000_000][rng.below(3) as usize];
        if rng.below(5) == 0 {
            c.redeem_all(who);
            continue;
        }
        let deploying = rng.below(6) == 0;
        let mut attach: Vec<([u8; 32], i128)> = Vec::new();
        if !deploying {
            for asset in [ZEC, TOK, fee_asset] {
                if rng.below(2) == 0 && !attach.iter().any(|(a, _)| *a == asset) {
                    attach.push((asset, (1 + rng.below(5) as i128) * WAD / 3));
                }
            }
        }
        let action: Vec<u8> = match rng.below(6) {
            0 => vec![0],      // spin: out of cycles
            1 => vec![2],      // abort 7
            2 => vec![5],      // write, emit, abort
            3 => vec![6],      // pay every attachment back to the caller (call_source claims)
            4 => [vec![3], kits[1].to_vec(), vec![6]].concat(), // nested, attachments stay in kit 0
            _ => vec![255],    // succeed, keep the attachments
        };
        let mut owed: BTreeMap<[u8; 32], i128> = BTreeMap::new();
        for (a, v) in &attach {
            *owed.entry(*a).or_insert(0) += v;
        }
        let code = elf("testkit");
        // The kit's code is already uploaded: a deploy buys only its storage and record.
        let byte_fee = if deploying { (1024 + programs::PROGRAM_OVERHEAD as i128) * byte_price } else { 0 };
        let fees = byte_fee + budget as i128 * cycle_price;
        if fees > 0 {
            *owed.entry(fee_asset).or_insert(0) += fees;
        }
        let Some((inputs, change)) = c.fund(who, &owed) else {
            *stats.entry("unfunded").or_insert(0) += 1;
            continue;
        };
        let before_w = c.wealth(who);
        let before_pol = c.vm.market.pol.clone();
        let before_kits: Vec<BTreeMap<[u8; 32], Fixed>> = kits.iter().map(|k| c.vm.programs.programs[k].balances.clone()).collect();
        let op = if deploying {
            let salt = c.fresh();
            Op::Deploy { deployer: who, program: programs::deploy_program(), code_hash: code_hash(&code), code: Vec::new(), salt, admin: None, allowance: 1024, init: action.clone(), nonce, max_cycles: budget, inputs, change }
        } else {
            let pc = c.vm.programs.programs[&kits[0]].code;
            Op::Call { caller: who, program: call_program(&pc), target: kits[0], input: action.clone(), attach: attach.iter().map(|(a, v)| (*a, Fixed(*v))).collect(), nonce, max_cycles: budget, inputs, change }
        };
        let r = c.apply(op);
        let kind = match r.first() {
            Some(Receipt::Refused(why)) => {
                *stats.entry(why).or_insert(0) += 1;
                continue;
            }
            Some(Receipt::CallFailed { .. }) => "failed-charged",
            _ => "ok",
        };
        *stats.entry(kind).or_insert(0) += 1;
        // Accounting: what the signer lost = what pol gained + what programs gained
        // (attachments kept), per asset; nobody else's wealth moves.
        let after_w = c.wealth(who);
        let mut delta: BTreeMap<[u8; 32], i128> = BTreeMap::new();
        for (a, v) in &before_w {
            *delta.entry(*a).or_insert(0) -= v;
        }
        for (a, v) in &after_w {
            *delta.entry(*a).or_insert(0) += v;
        }
        let mut sink: BTreeMap<[u8; 32], i128> = BTreeMap::new();
        for (a, v) in &c.vm.market.pol {
            *sink.entry(*a).or_insert(0) += v.0 - before_pol.get(a).map_or(0, |x| x.0);
        }
        for (i, k) in kits.iter().enumerate() {
            for (a, v) in &c.vm.programs.programs[k].balances {
                *sink.entry(*a).or_insert(0) += v.0 - before_kits[i].get(a).map_or(0, |x| x.0);
            }
            for (a, v) in &before_kits[i] {
                if !c.vm.programs.programs[k].balances.contains_key(a) {
                    *sink.entry(*a).or_insert(0) -= v.0;
                }
            }
        }
        for a in [ZEC, TOK, fee_asset] {
            assert_eq!(
                -delta.get(&a).copied().unwrap_or(0),
                sink.get(&a).copied().unwrap_or(0),
                "seed {seed}: value moved unaccounted in {a:?}: {r:?}"
            );
        }
        if kind == "failed-charged" {
            let Receipt::ProgramCharged { cycles, fee, refunds } = &r[1] else { panic!() };
            assert!(fee.0 <= budget as i128 * cycle_price && fee.0 == (*cycles as i128) * cycle_price);
            if let Some(first) = refunds.first() {
                assert_eq!(*first, market::claim_id(&refund_source(&who, &nonce), 0));
            }
        }
    }
    println!("seed {seed} fee {:02x} byte {byte_price} cycle {cycle_price}: {stats:?}", fee_asset[0]);
}

#[test]
fn settlement_fuzz() {
    for seed in 1..=6u64 {
        run(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), ZEC, WAD / 1_000_000, WAD / 1_000_000_000, 150);
    }
    // Byte price only (cycles free), and cycles only.
    run(77, ZEC, WAD / 1_000_000, 0, 120);
    run(78, ZEC, 0, WAD / 1_000_000_000, 120);
    // Fee asset that is also attached often.
    run(79, TOK, WAD / 1_000_000, WAD / 1_000_000_000, 150);
}
