//! Programs on the ledger, end to end, with real compiled programs
//! (`programs/examples`, built by `programs/build.sh` into `tests/programs`).
//!
//! After every intent: supply is conserved (notes, the market, bonds and
//! programs together equal what was issued), the state survives its own
//! encoding, and the intent survives its wire format.

use ed25519_dalek::{Signer, SigningKey};
use objectvm::market;
use objectvm::programs::{self, abi, call_program, code_hash, pay_id, program_address, program_asset};
use objectvm::{Limits, ObjectVm, Op, Output, Receipt};
use zyn_vm::commit::Hash;
use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
use zyn_vm::object::{nullifier, Note};
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::{program, Fixed};

const DEVNET: u32 = 7;
const ZEC: [u8; 32] = [0x10; 32];
const ALICE: AccountId = [0xA1; 32];
const BOB: AccountId = [0xB0; 32];
const CAROL: AccountId = [0xC0; 32];
const WAD: i128 = 1_000_000_000_000_000_000;
const CYCLES: u64 = 5_000_000;

fn elf(name: &str) -> Vec<u8> {
    let p = format!("{}/tests/programs/{name}.elf", env!("CARGO_MANIFEST_DIR"));
    std::fs::read(&p).unwrap_or_else(|_| panic!("{p}: run `bash programs/build.sh`"))
}

fn enc() -> zyn_vm::note_enc::EncryptedNote {
    seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap()
}

struct Chain {
    vm: ObjectVm,
    seq: u64,
    salt: u64,
}

impl Chain {
    fn new(chain: u32) -> Chain {
        Chain { vm: ObjectVm::genesis(chain, Limits { max_io: 16 }), seq: 0, salt: 0 }
    }

    /// A devnet with programs open, free storage, and ZEC for three people.
    fn open() -> Chain {
        let mut c = Chain::new(DEVNET);
        c.terms(0);
        for who in [ALICE, BOB, CAROL] {
            c.mint(who, ZEC, 100);
        }
        c
    }

    fn terms(&mut self, byte_price: i128) {
        self.ok(Op::SetProgramTerms { program: programs::terms_program(), fee_asset: ZEC, byte_price: Fixed(byte_price), cycle_price: Fixed::ZERO, max_cycles: 20_000_000 });
    }

    fn apply(&mut self, op: Op) -> Vec<Receipt> {
        self.seq += 1;
        let r = self.vm.apply(self.seq, &op);
        assert_eq!(self.vm.conserved(), Ok(()), "after {op:?}");
        let back = ObjectVm::decode(&self.vm.encode()).expect("state decodes");
        assert_eq!(back, self.vm, "state round trip");
        let wire = ObjectVm::encode_intent(&op);
        let mut d = zyn_vm::read::Decoder::new(&wire);
        assert_eq!(ObjectVm::decode_intent(&mut d).as_ref(), Some(&op), "intent round trip");
        r
    }

    fn ok(&mut self, op: Op) -> Vec<Receipt> {
        let r = self.apply(op);
        assert!(!r.iter().any(ObjectVm::rejected), "{r:?}");
        r
    }

    fn refused(&mut self, op: Op) -> (&'static str, Option<Receipt>) {
        let r = self.apply(op);
        match r.first() {
            Some(Receipt::Refused(why)) => (why, r.get(1).cloned()),
            _ => panic!("expected a refusal, got {r:?}"),
        }
    }

    /// The program's own failure: (status, message).
    fn failed(&mut self, op: Op) -> (u32, String) {
        match self.refused(op) {
            ("the program failed", Some(Receipt::ProgramFailed { code, message, .. })) => (code, String::from_utf8_lossy(&message).into_owned()),
            other => panic!("expected a program failure, got {other:?}"),
        }
    }

    fn seal(&mut self) {
        let r = self.apply(Op::Seal);
        assert!(matches!(r[0], Receipt::Sealed(_)));
    }

    fn fresh(&mut self) -> Hash {
        self.salt += 1;
        let mut h = [0x5a; 32];
        h[..8].copy_from_slice(&self.salt.to_be_bytes());
        h
    }

    fn mint(&mut self, owner: AccountId, asset: [u8; 32], whole: i64) {
        let nonce = self.fresh();
        self.ok(Op::Mint { asset, amount: Fixed::whole(whole), owner, nonce });
    }

    fn note(&mut self, owner: AccountId, asset: [u8; 32], amount: Fixed) -> Output {
        Output { note: Note { asset, amount, owner, nonce: self.fresh() }, enc: enc() }
    }

    fn balance(&self, owner: AccountId, asset: [u8; 32]) -> i128 {
        self.vm.live.values().filter(|n| n.owner == owner && n.asset == asset).map(|n| n.amount.0).sum()
    }

    fn fund(&mut self, owner: AccountId, asset: [u8; 32], amount: i128) -> (Vec<(Hash, Hash)>, Vec<Output>) {
        let mut picked = Vec::new();
        let mut sum = 0i128;
        let notes: Vec<(Hash, Note)> = self.vm.live.iter().map(|(c, n)| (*c, *n)).collect();
        for (c, n) in notes {
            if sum >= amount {
                break;
            }
            if n.owner == owner && n.asset == asset {
                picked.push((c, nullifier(&[owner[0]; 32], &c)));
                sum += n.amount.0;
            }
        }
        assert!(sum >= amount, "too little");
        let change = if sum > amount { vec![self.note(owner, asset, Fixed(sum - amount))] } else { Vec::new() };
        (picked, change)
    }

    fn deploy_op(&mut self, who: AccountId, code: &[u8], init: Vec<u8>, allowance: u64) -> (Op, [u8; 32]) {
        let salt = self.fresh();
        let nonce = self.fresh();
        // Code already on the chain is named by its id alone.
        let uploaded = self.vm.programs.codes.contains_key(&code_hash(code));
        let op = Op::Deploy {
            deployer: who,
            program: programs::deploy_program(),
            code_hash: code_hash(code),
            code: if uploaded { Vec::new() } else { code.to_vec() },
            salt,
            admin: Some(who),
            allowance,
            init,
            nonce,
            max_cycles: CYCLES,
            inputs: Vec::new(),
            change: Vec::new(),
        };
        (op, program_address(&who, &salt))
    }

    fn deploy(&mut self, who: AccountId, name: &str, init: Vec<u8>) -> [u8; 32] {
        let (op, addr) = self.deploy_op(who, &elf(name), init, 64 * 1024);
        let r = self.ok(op);
        assert_eq!(r[0], Receipt::Deployed { program: addr, code: code_hash(&elf(name)) });
        addr
    }

    fn call_op(&mut self, who: AccountId, target: [u8; 32], input: Vec<u8>, attach: Vec<([u8; 32], i128)>) -> (Op, Hash) {
        let code = self.vm.programs.programs[&target].code;
        let mut inputs = Vec::new();
        let mut change = Vec::new();
        for (asset, amount) in &attach {
            let (i, c) = self.fund(who, *asset, *amount);
            inputs.extend(i);
            change.extend(c);
        }
        let nonce = self.fresh();
        let op = Op::Call {
            caller: who,
            program: call_program(&code),
            target,
            input,
            attach: attach.into_iter().map(|(a, v)| (a, Fixed(v))).collect(),
            nonce,
            max_cycles: CYCLES,
            inputs,
            change,
        };
        (op, nonce)
    }

    /// Call and return (output, claims made, nonce).
    fn call(&mut self, who: AccountId, target: [u8; 32], input: Vec<u8>, attach: Vec<([u8; 32], i128)>) -> (Vec<u8>, Vec<Hash>, Hash) {
        let (op, nonce) = self.call_op(who, target, input, attach);
        let r = self.ok(op);
        match &r[0] {
            Receipt::Called { output, claims, .. } => (output.clone(), claims.clone(), nonce),
            other => panic!("{other:?}"),
        }
    }

    fn redeem(&mut self, owner: AccountId, ids: &[Hash]) {
        let mut outputs = Vec::new();
        for id in ids {
            let c = self.vm.market.claims[id];
            assert_eq!(c.owner, owner);
            outputs.push(self.note(owner, c.asset, c.amount));
        }
        self.ok(Op::Claim { owner, program: program::claim(), claims: ids.to_vec(), outputs });
    }

    fn storage(&self, p: &[u8; 32], key: &[u8]) -> Option<Vec<u8>> {
        self.vm.programs.programs[p].storage.get(key).cloned()
    }
}

fn u64_of(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().unwrap())
}

#[test]
fn programs_are_closed_on_mainnet_and_testnet_and_until_terms_are_set() {
    for chain in [26460, 212] {
        let mut c = Chain::new(chain);
        assert_eq!(
            c.refused(Op::SetProgramTerms { program: programs::terms_program(), fee_asset: ZEC, byte_price: Fixed::ZERO, cycle_price: Fixed::ZERO, max_cycles: 1_000_000 }).0,
            "programs are not active on this chain"
        );
        let (op, _) = c.deploy_op(ALICE, &elf("counter"), Vec::new(), 0);
        assert_eq!(c.refused(op).0, "programs are not active on this chain");
        assert!(c.vm.programs.is_empty(), "a refused op leaves nothing");
    }
    let mut c = Chain::new(DEVNET);
    let (op, _) = c.deploy_op(ALICE, &elf("counter"), Vec::new(), 0);
    assert_eq!(c.refused(op).0, "programs are not open on this chain yet");
    c.terms(0);
    let (op, _) = c.deploy_op(ALICE, &elf("counter"), Vec::new(), 4096);
    c.ok(op);
}

#[test]
fn a_counter_counts_and_a_view_reads_without_writing() {
    let mut c = Chain::open();
    let p = c.deploy(ALICE, "counter", Vec::new());
    for n in 1..=3u64 {
        let (op, _) = c.call_op(BOB, p, Vec::new(), Vec::new());
        let r = c.ok(op);
        let Receipt::Called { output, cycles, .. } = &r[0] else { panic!("{r:?}") };
        assert_eq!(u64_of(output), n);
        assert!(*cycles > 0 && *cycles < 100_000, "{cycles}");
        assert!(matches!(&r[1], Receipt::ProgramEvent { program, data, .. } if *program == p && u64_of(data) == n));
    }
    let before = c.vm.clone();
    let (out, cycles) = c.vm.view(&p, &[], 1_000_000).unwrap();
    assert_eq!(u64_of(&out), 3);
    assert!(cycles > 0);
    assert_eq!(c.vm, before, "a view changes nothing");
    assert_eq!(c.storage(&p, b"n").map(|v| u64_of(&v)), Some(3));
    c.seal();
}

#[test]
fn a_call_is_signed_for_the_code_it_runs() {
    let mut c = Chain::open();
    let p = c.deploy(ALICE, "counter", Vec::new());
    let (op, _) = c.call_op(BOB, p, Vec::new(), Vec::new());
    let Op::Call { caller, target, input, attach, nonce, max_cycles, inputs, change, .. } = op.clone() else { unreachable!() };
    let wrong = Op::Call { caller, program: call_program(&code_hash(&elf("testkit"))), target, input, attach, nonce, max_cycles, inputs, change };
    assert_eq!(c.refused(wrong).0, "the program's code is not the code this call was signed for");

    // The admin swaps the code: a call signed for the old code no longer runs.
    let kit = elf("testkit");
    let up = Op::Upgrade { admin: ALICE, program: programs::admin_program(), target: p, code_hash: code_hash(&kit), code: kit.clone(), new_admin: Some(ALICE), inputs: vec![], change: vec![] };
    let bob_up = match &up {
        Op::Upgrade { program, target, code_hash, code, new_admin, inputs, change, .. } => Op::Upgrade { admin: BOB, program: *program, target: *target, code_hash: *code_hash, code: code.clone(), new_admin: *new_admin, inputs: inputs.clone(), change: change.clone() },
        _ => unreachable!(),
    };
    assert_eq!(c.refused(bob_up).0, "only the program's admin may change it");
    c.ok(up);
    assert_eq!(c.refused(op).0, "the program's code is not the code this call was signed for");
    let (out, _, _) = c.call(BOB, p, vec![255], vec![]);
    assert_eq!(out, vec![abi::ENTRY_CALL as u8]);

    // Giving up the admin makes it immutable.
    c.ok(Op::Upgrade { admin: ALICE, program: programs::admin_program(), target: p, code_hash: code_hash(&kit), code: vec![], new_admin: None, inputs: vec![], change: vec![] });
    let back = Op::Upgrade { admin: ALICE, program: programs::admin_program(), target: p, code_hash: code_hash(&elf("counter")), code: vec![], new_admin: None, inputs: vec![], change: vec![] };
    assert_eq!(c.refused(back).0, "only the program's admin may change it");
}

#[test]
fn code_that_is_not_a_program_is_refused_at_deploy() {
    let mut c = Chain::open();
    let (op, _) = c.deploy_op(ALICE, b"not an elf at all", Vec::new(), 0);
    assert_eq!(c.refused(op).0, "the code is not an rv32im program this VM loads");
    let mut bad = elf("counter");
    bad[18] = 0x3e; // e_machine: x86-64
    let (op, _) = c.deploy_op(ALICE, &bad, Vec::new(), 0);
    assert_eq!(c.refused(op).0, "the code is not an rv32im program this VM loads");
    // A hash that is not the code's.
    let (op, _) = c.deploy_op(ALICE, &elf("counter"), Vec::new(), 0);
    let Op::Deploy { deployer, program, code, salt, admin, allowance, init, nonce, max_cycles, inputs, change, .. } = op else { unreachable!() };
    let lie = Op::Deploy { deployer, program, code_hash: [9; 32], code, salt, admin, allowance, init, nonce, max_cycles, inputs, change };
    assert_eq!(c.refused(lie).0, "the code does not hash to its id");
    // The same salt twice.
    let (op, addr) = c.deploy_op(ALICE, &elf("counter"), Vec::new(), 1024);
    c.ok(op.clone());
    assert!(c.vm.programs.programs.contains_key(&addr));
    assert_eq!(c.refused(op).0, "that program exists");
    // Code already uploaded is named, not carried again.
    let (mut again, _) = c.deploy_op(BOB, &elf("counter"), Vec::new(), 1024);
    if let Op::Deploy { code, .. } = &mut again {
        assert!(code.is_empty(), "the helper names uploaded code by its id");
        *code = elf("counter");
    }
    assert_eq!(c.refused(again).0, "that code is already uploaded");
}

#[test]
fn a_failure_anywhere_undoes_everything_and_spends_nothing() {
    let mut c = Chain::open();
    let kit = c.deploy(ALICE, "testkit", Vec::new());
    let zec_before = c.balance(BOB, ZEC);
    let root_before = c.vm.sections();

    // Writes and emits, then aborts, with ZEC attached.
    let (op, _) = c.call_op(BOB, kit, vec![5], vec![(ZEC, 10 * WAD)]);
    let (code, msg) = c.failed(op);
    assert_eq!((code, msg.as_str()), (1, "after writing"));
    assert_eq!(c.storage(&kit, b"ghost"), None);
    assert_eq!(c.balance(BOB, ZEC), zec_before, "the attached notes are not spent");
    assert_eq!(c.vm.programs.programs[&kit].balances.get(&ZEC), None);
    // Everything but the header (which counts the refused intent, S3).
    assert_eq!(c.vm.sections()[1..], root_before[1..], "the state is as it was");

    // Every way to stop.
    let (op, _) = c.call_op(BOB, kit, vec![0], vec![]);
    assert_eq!(c.failed(op), (0, "out of cycles".into()));
    let (op, _) = c.call_op(BOB, kit, vec![1], vec![]);
    assert_eq!(c.failed(op), (0, "memory fault".into()));
    let (op, _) = c.call_op(BOB, kit, vec![2], vec![]);
    assert_eq!(c.failed(op), (7, "testkit said no".into()));
    let (op, _) = c.call_op(BOB, kit, vec![11], vec![]);
    assert_eq!(c.failed(op), (1, "panicked".into()));
    // Asking for more storage than the program bought.
    let mut big = vec![4];
    big.extend_from_slice(&8000u32.to_le_bytes());
    big.extend_from_slice(b"k");
    c.call(BOB, kit, big.clone(), vec![]);
    let small = c.deploy_op(ALICE, &elf("testkit"), vec![], 100);
    let (op, small_addr) = small;
    c.ok(op);
    let (op, _) = c.call_op(BOB, small_addr, big.clone(), vec![]);
    assert_eq!(c.failed(op), (0, "the program's storage is full: fund it for more".into()));
    c.ok(Op::FundProgram { funder: CAROL, program: programs::fund_program(), target: small_addr, bytes: 10_000, inputs: vec![], change: vec![] });
    let (op, _) = c.call_op(BOB, small_addr, big, vec![]);
    c.ok(op);
}

#[test]
fn a_program_cannot_be_re_entered() {
    let mut c = Chain::open();
    let kit = c.deploy(ALICE, "testkit", Vec::new());
    let counter = c.deploy(ALICE, "counter", Vec::new());
    // Forwarding to another program works and reports depth 1 there.
    let mut fwd = vec![3];
    fwd.extend_from_slice(&counter);
    let (out, _, _) = c.call(BOB, kit, fwd, vec![]);
    assert_eq!(u64_of(&out), 1);
    // Forwarding to itself does not.
    let mut me = vec![3];
    me.extend_from_slice(&kit);
    me.push(255);
    let (op, _) = c.call_op(BOB, kit, me, vec![]);
    assert_eq!(c.failed(op), (0, "a program cannot be re-entered".into()));
    // Nor through another.
    let kit2 = c.deploy(BOB, "testkit", Vec::new());
    let mut via = vec![3];
    via.extend_from_slice(&kit2);
    via.push(3);
    via.extend_from_slice(&kit);
    via.push(255);
    let (op, _) = c.call_op(BOB, kit, via, vec![]);
    assert_eq!(c.failed(op), (0, "a program cannot be re-entered".into()));
}

#[test]
fn the_context_is_who_and_where() {
    let mut c = Chain::open();
    let kit = c.deploy(ALICE, "testkit", Vec::new());
    let kit2 = c.deploy(ALICE, "testkit", Vec::new());
    c.seal();
    c.seal();
    let (out, _, _) = c.call(BOB, kit, vec![7], vec![]);
    assert_eq!(&out[0..32], &kit);
    assert_eq!(&out[32..64], &BOB, "an account called");
    assert_eq!(&out[64..96], &BOB);
    assert_eq!(&out[96..128], &code_hash(&elf("testkit")));
    assert_eq!(u64_of(&out[128..136]), 2, "epoch");
    assert_eq!(u32::from_le_bytes(out[136..140].try_into().unwrap()), DEVNET);
    assert_eq!(&out[140..], &[0, 0, 0, 0, 0, abi::ENTRY_CALL as u8], "depth 0, an account, a call");

    // One level down, the caller is a program and the origin is still Bob.
    let mut fwd = vec![3];
    fwd.extend_from_slice(&kit2);
    fwd.push(7);
    let (out, _, _) = c.call(BOB, kit, fwd, vec![]);
    assert_eq!(&out[0..32], &kit2);
    assert_eq!(&out[32..64], &kit);
    assert_eq!(&out[64..96], &BOB);
    assert_eq!(&out[140..], &[1, 0, 0, 0, 1, abi::ENTRY_CALL as u8]);

    // A view has no signer: caller and origin are the zero account, whoever asks.
    let (out, _) = c.vm.view(&kit, &[7], 1_000_000).unwrap();
    assert_eq!(&out[32..64], &[0u8; 32]);
    assert_eq!(&out[64..96], &[0u8; 32]);
    assert_eq!(*out.last().unwrap(), abi::ENTRY_VIEW as u8);
    // A view cannot write.
    let err = c.vm.view(&kit, &[5], 1_000_000).unwrap_err();
    assert_eq!(err.message, b"a view cannot write");
}

#[test]
fn hashes_and_signatures_match_their_references() {
    use sha2::{Digest, Sha256};
    use sha3::Keccak256;
    let mut c = Chain::open();
    let kit = c.deploy(ALICE, "testkit", Vec::new());
    let key = SigningKey::from_bytes(&[3; 32]);
    let msg = b"pay 5 to carol";
    let sig = key.sign(msg).to_bytes();
    let run = |c: &mut Chain, data: &[u8], sig: [u8; 64]| {
        let mut i = vec![8];
        i.extend_from_slice(&(data.len() as u32).to_le_bytes());
        i.extend_from_slice(data);
        i.extend_from_slice(key.verifying_key().as_bytes());
        i.extend_from_slice(&(msg.len() as u32).to_le_bytes());
        i.extend_from_slice(msg);
        i.extend_from_slice(&sig);
        c.vm.view(&kit, &i, 1_000_000).unwrap().0
    };
    let out = run(&mut c, b"abc", sig);
    assert_eq!(&out[..32], Sha256::digest(b"abc").as_slice());
    assert_eq!(&out[32..64], Keccak256::digest(b"abc").as_slice());
    assert_eq!(out[64], 1);
    let mut bad = sig;
    bad[0] ^= 1;
    assert_eq!(run(&mut c, b"", bad)[64], 0);
}

#[test]
fn a_vault_wraps_and_unwraps_and_every_share_is_backed() {
    let mut c = Chain::open();
    let vault = c.deploy(ALICE, "vault", Vec::new());
    let share = program_asset(&vault, &ZEC);

    let (out, claims, _) = c.call(BOB, vault, vec![0], vec![(ZEC, 30 * WAD)]);
    assert_eq!(out, share);
    assert_eq!(claims.len(), 1);
    let claim = c.vm.market.claims[&claims[0]];
    assert_eq!((claim.owner, claim.asset, claim.amount), (BOB, share, Fixed(30 * WAD)));
    assert_eq!(c.vm.issued[&share], Fixed(30 * WAD));
    assert_eq!(c.vm.programs.assets[&share], (vault, ZEC));
    c.redeem(BOB, &claims);
    assert_eq!(c.balance(BOB, share), 30 * WAD, "shares are notes now");
    assert_eq!(c.balance(BOB, ZEC), 70 * WAD);

    // Shares move like any asset: Bob pays Carol 10.
    let (inputs, mut outputs) = c.fund(BOB, share, 10 * WAD);
    let to_carol = c.note(CAROL, share, Fixed(10 * WAD));
    outputs.push(to_carol);
    c.ok(Op::Spend { spender: BOB, program: program::private_transfer(), inputs, outputs });

    // Carol unwraps hers.
    let (_, claims, _) = c.call(CAROL, vault, [vec![1], ZEC.to_vec()].concat(), vec![(share, 10 * WAD)]);
    c.redeem(CAROL, &claims);
    assert_eq!(c.balance(CAROL, ZEC), 110 * WAD);
    assert_eq!(c.vm.issued[&share], Fixed(20 * WAD), "burned on the way out");
    let (v, _) = c.vm.view(&vault, &[vec![2], ZEC.to_vec()].concat(), 1_000_000).unwrap();
    assert_eq!(i128::from_le_bytes(v[..16].try_into().unwrap()), 20 * WAD, "held");
    assert_eq!(i128::from_le_bytes(v[16..].try_into().unwrap()), 20 * WAD, "issued");

    // Only the vault issues its asset: unwrapping without shares fails.
    let (op, _) = c.call_op(CAROL, vault, [vec![1], ZEC.to_vec()].concat(), vec![(ZEC, WAD)]);
    assert_eq!(c.failed(op).1, "attach this vault's shares to unwrap");
    c.seal();
}

#[test]
fn an_escrow_pays_by_withdrawal_and_names_nobody() {
    use sha2::{Digest, Sha256};
    let commit = |a: &[u8; 32], id: &[u8; 32]| -> [u8; 32] { Sha256::digest([&a[..], &id[..]].concat()).into() };
    let mut c = Chain::open();
    let escrow = c.deploy(ALICE, "escrow", Vec::new());
    let id = [0xE5; 32];
    let open = |seller: [u8; 32], deadline: u64| [vec![0], id.to_vec(), commit(&seller, &id).to_vec(), deadline.to_le_bytes().to_vec()].concat();
    let act = |a: u8, id: &[u8; 32]| [vec![a], id.to_vec()].concat();
    c.call(BOB, escrow, open(CAROL, 5), vec![(ZEC, 25 * WAD)]);
    let (op, _) = c.call_op(BOB, escrow, open(CAROL, 5), vec![(ZEC, WAD)]);
    assert_eq!(c.failed(op).1, "that escrow id is taken");
    // Only the buyer releases, and nobody withdraws before then.
    let (op, _) = c.call_op(CAROL, escrow, act(1, &id), vec![]);
    assert_eq!(c.failed(op).1, "only the buyer releases");
    let (op, _) = c.call_op(CAROL, escrow, act(3, &id), vec![]);
    assert_eq!(c.failed(op).1, "nothing here is yours to withdraw");
    c.call(BOB, escrow, act(1, &id), vec![]);
    let (op, _) = c.call_op(BOB, escrow, act(3, &id), vec![]);
    assert_eq!(c.failed(op).1, "nothing here is yours to withdraw", "the buyer released it");
    let (_, claims, _) = c.call(CAROL, escrow, act(3, &id), vec![]);
    c.redeem(CAROL, &claims);
    assert_eq!(c.balance(CAROL, ZEC), 125 * WAD);
    let (op, _) = c.call_op(CAROL, escrow, act(3, &id), vec![]);
    assert_eq!(c.failed(op).1, "nothing here is yours to withdraw", "paid once");

    // A second deal the buyer takes back after its deadline.
    let id2 = [0xE6; 32];
    let open2 = [vec![0], id2.to_vec(), commit(&CAROL, &id2).to_vec(), 1u64.to_le_bytes().to_vec()].concat();
    c.call(BOB, escrow, open2, vec![(ZEC, 5 * WAD)]);
    let (op, _) = c.call_op(BOB, escrow, act(3, &id2), vec![]);
    assert_eq!(c.failed(op).1, "nothing here is yours to withdraw", "not before the deadline");
    c.seal();
    c.seal();
    let (_, claims, _) = c.call(BOB, escrow, act(3, &id2), vec![]);
    c.redeem(BOB, &claims);
    assert_eq!(c.balance(BOB, ZEC), 75 * WAD, "25 went to Carol, 5 came back");

    // Nothing it serves names an account: not its view, not its storage.
    let (v, _) = c.vm.view(&escrow, &act(4, &id), 1_000_000).unwrap();
    let stored: Vec<u8> = c.vm.programs.programs[&escrow].storage.values().flatten().copied().collect();
    for who in [BOB, CAROL] {
        assert!(!v.windows(32).any(|w| w == who), "the view names an account");
        assert!(!stored.windows(32).any(|w| w == who), "the storage holds an account");
    }
}

#[test]
fn a_multisig_pays_only_with_enough_signatures_and_each_nonce_once() {
    let mut c = Chain::open();
    let keys: Vec<SigningKey> = (1..=3u8).map(|i| SigningKey::from_bytes(&[i; 32])).collect();
    let mut init = vec![2, 3];
    for k in &keys {
        init.extend_from_slice(k.verifying_key().as_bytes());
    }
    let ms = c.deploy(ALICE, "multisig", init);
    c.call(BOB, ms, vec![0], vec![(ZEC, 40 * WAD)]);

    let pay = |nonce: Hash, amount: i128, signers: &[usize]| {
        let reference = [0x77; 32];
        let mut m = b"zyn.multisig.v1".to_vec();
        for part in [&ms[..], &nonce, &ZEC, &amount.to_le_bytes(), &CAROL, &reference] {
            m.extend_from_slice(part);
        }
        use sha2::{Digest, Sha256};
        let digest: [u8; 32] = Sha256::digest(&m).into();
        let mut i = vec![1];
        for part in [&nonce[..], &ZEC, &amount.to_le_bytes(), &CAROL, &reference] {
            i.extend_from_slice(part);
        }
        i.push(signers.len() as u8);
        for s in signers {
            i.push(*s as u8);
            i.extend_from_slice(&keys[*s].sign(&digest).to_bytes());
        }
        i
    };
    let (op, _) = c.call_op(BOB, ms, pay([1; 32], 15 * WAD, &[0]), vec![]);
    assert_eq!(c.failed(op).1, "not enough signatures");
    let (op, _) = c.call_op(BOB, ms, pay([1; 32], 15 * WAD, &[0, 0]), vec![]);
    assert_eq!(c.failed(op).1, "each key signs once");
    let mut forged = pay([1; 32], 15 * WAD, &[0, 2]);
    let n = forged.len();
    forged[n - 1] ^= 1;
    let (op, _) = c.call_op(BOB, ms, forged, vec![]);
    assert_eq!(c.failed(op).1, "a signature does not verify");
    let (_, claims, _) = c.call(BOB, ms, pay([1; 32], 15 * WAD, &[0, 2]), vec![]);
    c.redeem(CAROL, &claims);
    assert_eq!(c.balance(CAROL, ZEC), 115 * WAD);
    let (op, _) = c.call_op(BOB, ms, pay([1; 32], 15 * WAD, &[1, 2]), vec![]);
    assert_eq!(c.failed(op).1, "that nonce already paid");
    let (op, _) = c.call_op(BOB, ms, pay([2; 32], 26 * WAD, &[1, 2]), vec![]);
    assert_eq!(c.failed(op).1, "the vault cannot pay that");
}

#[test]
fn a_factory_creates_and_calls_programs_from_uploaded_code() {
    let mut c = Chain::open();
    let counter = elf("counter");
    let ch = code_hash(&counter);
    c.ok(Op::UploadCode { uploader: ALICE, program: programs::deploy_program(), code: counter.clone(), inputs: vec![], change: vec![] });
    assert_eq!(
        c.refused(Op::UploadCode { uploader: ALICE, program: programs::deploy_program(), code: counter, inputs: vec![], change: vec![] }).0,
        "that code is already uploaded"
    );
    let factory = c.deploy(ALICE, "factory", ch.to_vec());
    let salt = [0x51; 32];
    let (out, _, _) = c.call(BOB, factory, [vec![0], salt.to_vec()].concat(), vec![]);
    let child: [u8; 32] = out[..32].try_into().unwrap();
    assert_eq!(child, program_address(&factory, &salt));
    assert_eq!(u64_of(&out[32..]), 1, "made and called once");
    assert_eq!(c.vm.programs.programs[&child].creator, factory);
    assert_eq!(c.vm.programs.programs[&child].admin, None);
    let (out, _, _) = c.call(CAROL, factory, [vec![1], child.to_vec()].concat(), vec![]);
    assert_eq!(u64_of(&out), 2);
    let (op, _) = c.call_op(BOB, factory, [vec![0], salt.to_vec()].concat(), vec![]);
    assert_eq!(c.failed(op).1, "that program exists");
}

#[test]
fn storage_and_code_are_paid_for_at_the_byte_price() {
    let mut c = Chain::new(DEVNET);
    c.mint(ALICE, ZEC, 100);
    let price = WAD / 100_000; // 0.00001 ZEC a byte
    c.terms(price);
    let code = elf("counter");
    let (op, addr) = c.deploy_op(ALICE, &code, vec![], 1000);
    assert_eq!(c.refused(op).0, "nothing funds it");
    let fee = (code.len() as i128 + 1000 + programs::PROGRAM_OVERHEAD as i128) * price;
    let (inputs, change) = c.fund(ALICE, ZEC, fee);
    let (op, _) = c.deploy_op(ALICE, &code, vec![], 1000);
    let Op::Deploy { deployer, program, code_hash, code, admin, allowance, init, nonce, max_cycles, .. } = op else { unreachable!() };
    let salt = c.vm.programs.programs.keys().count() as u8;
    let _ = salt;
    let op = Op::Deploy { deployer, program, code_hash, code, salt: [0xAB; 32], admin, allowance, init, nonce, max_cycles, inputs, change };
    let _ = addr;
    c.ok(op);
    assert_eq!(c.vm.market.pol[&ZEC], Fixed(fee), "the fee went to the protocol pot");
    assert_eq!(c.balance(ALICE, ZEC), 100 * WAD - fee);
}

#[test]
fn the_same_journal_reaches_the_same_roots() {
    // Run a busy history twice from genesis: every program's state, claims
    // and supply must come out byte-identical.
    fn history() -> (ObjectVm, Vec<Op>) {
        let mut c = Chain::open();
        let vault = c.deploy(ALICE, "vault", Vec::new());
        let counter = c.deploy(BOB, "counter", Vec::new());
        let (_, claims, _) = c.call(BOB, vault, vec![0], vec![(ZEC, 7 * WAD)]);
        c.redeem(BOB, &claims);
        c.call(CAROL, counter, vec![], vec![]);
        c.seal();
        (c.vm, Vec::new())
    }
    let (a, _) = history();
    let (b, _) = history();
    assert_eq!(a.sections(), b.sections());
    assert_eq!(a.encode(), b.encode());
    assert!(a.sections().len() >= 10, "the programs section is committed");
}

#[test]
fn attachments_must_be_exactly_what_the_notes_bring() {
    let mut c = Chain::open();
    let kit = c.deploy(ALICE, "testkit", Vec::new());
    let (op, _) = c.call_op(BOB, kit, vec![6], vec![(ZEC, 10 * WAD)]);
    let Op::Call { caller, program, target, input, nonce, max_cycles, inputs, change, .. } = op else { unreachable!() };
    // Claiming to attach more than the notes bring.
    let more = Op::Call { caller, program, target, input: input.clone(), attach: vec![(ZEC, Fixed(11 * WAD))], nonce, max_cycles, inputs: inputs.clone(), change: change.clone() };
    assert_eq!(c.refused(more).0, "value not conserved");
    // Spending notes while attaching nothing.
    let none = Op::Call { caller, program, target, input: input.clone(), attach: vec![], nonce, max_cycles, inputs: inputs.clone(), change: change.clone() };
    assert_eq!(c.refused(none).0, "nothing is owed, so nothing may be spent");
    // Someone else's notes.
    let theirs = Op::Call { caller: CAROL, program, target, input: input.clone(), attach: vec![(ZEC, Fixed(10 * WAD))], nonce, max_cycles, inputs: inputs.clone(), change: change.clone() };
    assert_eq!(c.refused(theirs).0, "not the signer's object");
    // A budget over the chain's limit.
    let greedy = Op::Call { caller, program, target, input: input.clone(), attach: vec![(ZEC, Fixed(10 * WAD))], nonce, max_cycles: 30_000_000, inputs: inputs.clone(), change: change.clone() };
    assert_eq!(c.refused(greedy).0, "the cycle budget is outside the chain's limit");
    // The real one: everything comes straight back as a claim.
    let ok = Op::Call { caller, program, target, input, attach: vec![(ZEC, Fixed(10 * WAD))], nonce, max_cycles, inputs, change };
    let r = c.ok(ok);
    let Receipt::Called { claims, .. } = &r[0] else { panic!() };
    assert_eq!(claims, &vec![market::claim_id(&programs::call_source(&BOB, &nonce), 0)]);
    let claims = claims.clone();
    c.redeem(BOB, &claims);
    assert_eq!(c.balance(BOB, ZEC), 100 * WAD);
}

#[test]
fn a_program_pays_an_account_it_names() {
    let mut c = Chain::open();
    let kit = c.deploy(ALICE, "testkit", Vec::new());
    c.call(BOB, kit, vec![12], vec![(ZEC, 9 * WAD)]); // held by the kit
    let reference = [0x99; 32];
    let pay = |amount: i128| [vec![9], ZEC.to_vec(), amount.to_le_bytes().to_vec(), CAROL.to_vec(), reference.to_vec()].concat();
    let (out, claims, _) = c.call(BOB, kit, pay(4 * WAD), vec![]);
    assert_eq!(out, vec![0]);
    assert_eq!(claims, vec![pay_id(&kit, &CAROL, &reference)]);
    // Paying twice under one reference adds to the same claim.
    c.call(BOB, kit, pay(WAD), vec![]);
    assert_eq!(c.vm.market.claims[&claims[0]].amount, Fixed(5 * WAD));
    // More than it holds: declined, not a failure, and nothing moved.
    let (out, _, _) = c.call(BOB, kit, pay(5 * WAD), vec![]);
    assert_eq!(out, vec![1]);
    assert_eq!(c.vm.programs.programs[&kit].balances[&ZEC], Fixed(4 * WAD));
    c.redeem(CAROL, &claims);
    assert_eq!(c.balance(CAROL, ZEC), 105 * WAD);
}

#[test]
fn a_program_can_use_the_heap() {
    let mut c = Chain::open();
    let kit = c.deploy(ALICE, "testkit", Vec::new());
    let (out, _) = c.vm.view(&kit, &[vec![10], 64u32.to_le_bytes().to_vec()].concat(), 5_000_000).unwrap();
    assert_eq!(u32::from_le_bytes(out.try_into().unwrap()), 64 * 1024);
    // More than the heap holds: the allocator fails and the program aborts.
    let err = c.vm.view(&kit, &[vec![10], 1024u32.to_le_bytes().to_vec()].concat(), 5_000_000).unwrap_err();
    assert_eq!(err.message, b"panicked");
}

#[test]
fn an_amm_program_pools_swaps_and_returns_liquidity() {
    const TOK: [u8; 32] = [0x70; 32];
    let mut c = Chain::open();
    c.mint(ALICE, TOK, 1000);
    c.mint(BOB, TOK, 10);
    let init = [ZEC.to_vec(), TOK.to_vec(), 30u32.to_le_bytes().to_vec()].concat();
    let amm = c.deploy(ALICE, "amm", init);
    let lp = program_asset(&amm, b"lp\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0");

    let (_, claims, _) = c.call(ALICE, amm, vec![0], vec![(ZEC, 50 * WAD), (TOK, 100 * WAD)]);
    c.redeem(ALICE, &claims);
    let minted = c.balance(ALICE, lp);
    // sqrt(50e18 × 100e18) less the locked minimum.
    assert_eq!(minted, 70_710_678_118_654_752_440 - 1000);

    // Bob sells 1 ZEC: out = 0.997 × 100 / (50 + 0.997).
    let swap = |floor: i128| [vec![2], floor.to_le_bytes().to_vec()].concat();
    let (op, _) = c.call_op(BOB, amm, swap(2 * WAD), vec![(ZEC, WAD)]);
    assert_eq!(c.failed(op).1, "less out than the floor");
    let (out, claims, _) = c.call(BOB, amm, swap(WAD), vec![(ZEC, WAD)]);
    let got = i128::from_le_bytes(out.try_into().unwrap());
    let expect = (WAD * 9970 / 10_000) * (100 * WAD) / (50 * WAD + WAD * 9970 / 10_000);
    assert!((got - expect).abs() <= 1, "{got} vs {expect}");
    c.redeem(BOB, &claims);
    assert_eq!(c.balance(BOB, TOK), 10 * WAD + got);

    // The product never falls.
    let (v, _) = c.vm.view(&amm, &[3], 1_000_000).unwrap();
    let (ra, rb) = (i128::from_le_bytes(v[..16].try_into().unwrap()), i128::from_le_bytes(v[16..32].try_into().unwrap()));
    assert_eq!((ra, rb), (51 * WAD, 100 * WAD - got));
    let g = 1_000_000_000i128;
    assert!((ra / g) * (rb / g) >= (50 * WAD / g) * (100 * WAD / g));

    // Alice takes all her liquidity out; the locked minimum stays.
    let (_, claims, _) = c.call(ALICE, amm, vec![1], vec![(lp, minted)]);
    c.redeem(ALICE, &claims);
    assert!(c.balance(ALICE, ZEC) > 100 * WAD, "she earned the swap and its fee");
    assert_eq!(c.vm.issued[&lp], Fixed(1000));
    c.seal();
}

#[test]
fn an_auction_pays_by_withdrawal_and_names_nobody() {
    const ITEM: [u8; 32] = [0x17; 32];
    let mut c = Chain::open();
    c.mint(ALICE, ITEM, 1);
    let init = [ZEC.to_vec(), (5 * WAD).to_le_bytes().to_vec(), 2u64.to_le_bytes().to_vec()].concat();
    let auction = c.deploy(ALICE, "auction", init);
    let (op, _) = c.call_op(BOB, auction, vec![0], vec![(ZEC, 5 * WAD)]);
    assert_eq!(c.failed(op).1, "the seller has not sent the item yet");
    c.call(ALICE, auction, vec![3], vec![(ITEM, WAD)]);

    c.call(BOB, auction, vec![0], vec![(ZEC, 5 * WAD)]);
    let (op, _) = c.call_op(CAROL, auction, vec![0], vec![(ZEC, 5 * WAD + WAD / 10)]);
    assert_eq!(c.failed(op).1, "a bid must beat the last by 5%");
    c.call(CAROL, auction, vec![0], vec![(ZEC, 6 * WAD)]);
    // Bob was outbid: his bid waits for him to withdraw it.
    let (op, _) = c.call_op(CAROL, auction, vec![4], vec![]);
    assert_eq!(c.failed(op).1, "nothing waits for you");
    let (_, claims, _) = c.call(BOB, auction, vec![4], vec![]);
    c.redeem(BOB, &claims);
    assert_eq!(c.balance(BOB, ZEC), 100 * WAD, "Bob is whole again");

    let (op, _) = c.call_op(CAROL, auction, vec![5], vec![]);
    assert_eq!(c.failed(op).1, "not over yet");
    for _ in 0..3 {
        c.seal();
    }
    let (op, _) = c.call_op(BOB, auction, vec![0], vec![(ZEC, 7 * WAD)]);
    assert_eq!(c.failed(op).1, "the auction is over");
    let (op, _) = c.call_op(BOB, auction, vec![5], vec![]);
    assert_eq!(c.failed(op).1, "nothing here is yours to collect");
    let (_, claims, _) = c.call(CAROL, auction, vec![5], vec![]);
    c.redeem(CAROL, &claims);
    let (_, claims, _) = c.call(ALICE, auction, vec![5], vec![]);
    c.redeem(ALICE, &claims);
    assert_eq!(c.balance(CAROL, ITEM), WAD);
    assert_eq!(c.balance(ALICE, ZEC), 106 * WAD);
    let (op, _) = c.call_op(ALICE, auction, vec![5], vec![]);
    assert_eq!(c.failed(op).1, "nothing here is yours to collect", "each is paid once");

    let (v, _) = c.vm.view(&auction, &[2], 1_000_000).unwrap();
    let stored: Vec<u8> = c.vm.programs.programs[&auction].storage.values().flatten().copied().collect();
    for who in [ALICE, BOB, CAROL] {
        assert!(!v.windows(32).any(|w| w == who), "the view names an account");
        assert!(!stored.windows(32).any(|w| w == who), "the storage holds an account");
    }
}

/// A devnet whose cycles cost something: 1e-9 ZEC.zy a cycle.
fn priced() -> (Chain, i128) {
    let mut c = Chain::new(DEVNET);
    let price = WAD / 1_000_000_000;
    c.ok(Op::SetProgramTerms { program: programs::terms_program(), fee_asset: ZEC, byte_price: Fixed::ZERO, cycle_price: Fixed(price), max_cycles: 20_000_000 });
    for who in [ALICE, BOB, CAROL] {
        c.mint(who, ZEC, 100);
    }
    (c, price)
}

/// A call with its cycle budget paid from the caller's notes.
fn paid_call(c: &mut Chain, who: AccountId, target: [u8; 32], input: Vec<u8>, attach: Vec<([u8; 32], i128)>, budget: u64, price: i128) -> (Op, Hash) {
    let mut owed: std::collections::BTreeMap<[u8; 32], i128> = attach.iter().copied().collect();
    *owed.entry(ZEC).or_insert(0) += budget as i128 * price;
    let (inputs, change) = {
        let mut ins = Vec::new();
        let mut ch = Vec::new();
        for (a, v) in &owed {
            let (i, x) = c.fund(who, *a, *v);
            ins.extend(i);
            ch.extend(x);
        }
        (ins, ch)
    };
    let code = c.vm.programs.programs[&target].code;
    let nonce = c.fresh();
    (Op::Call { caller: who, program: call_program(&code), target, input, attach: attach.into_iter().map(|(a, v)| (a, Fixed(v))).collect(), nonce, max_cycles: budget, inputs, change }, nonce)
}

#[test]
fn where_cycles_cost_something_a_call_pays_for_what_it_used_and_gets_the_rest_back() {
    let (mut c, price) = priced();
    // Deploy pays its init's budget too.
    let kit_code = elf("testkit");
    let (op, kit) = {
        let budget = 1_000_000u64;
        let (inputs, change) = c.fund(ALICE, ZEC, budget as i128 * price);
        let salt = c.fresh();
        let nonce = c.fresh();
        (Op::Deploy { deployer: ALICE, program: programs::deploy_program(), code_hash: code_hash(&kit_code), code: kit_code.clone(), salt, admin: None, allowance: 4096, init: vec![], nonce, max_cycles: budget, inputs, change }, program_address(&ALICE, &salt))
    };
    let r = c.ok(op);
    let Some(Receipt::ProgramCharged { cycles, fee, refunds }) = r.last().cloned() else { panic!("{r:?}") };
    assert_eq!(fee, Fixed(cycles as i128 * price));
    assert_eq!(refunds.len(), 1);
    c.redeem(ALICE, &refunds);
    assert_eq!(c.balance(ALICE, ZEC), 100 * WAD - fee.0, "alice paid exactly the cycles her init used");
    assert_eq!(c.vm.market.pol[&ZEC], fee);

    // A call that brings no notes cannot pay for its cycles: refused before it runs.
    let code = c.vm.programs.programs[&kit].code;
    let nonce = c.fresh();
    let free = Op::Call { caller: BOB, program: call_program(&code), target: kit, input: vec![0], attach: vec![], nonce, max_cycles: 20_000_000, inputs: vec![], change: vec![] };
    let before = c.vm.sections();
    assert_eq!(c.refused(free).0, "nothing funds it");
    assert_eq!(c.vm.sections()[1..], before[1..]);

    // A call that pays and succeeds: the unused budget comes back.
    let (op, _) = paid_call(&mut c, BOB, kit, vec![255], vec![], 2_000_000, price);
    let r = c.ok(op);
    let Some(Receipt::ProgramCharged { cycles, fee, refunds }) = r.last().cloned() else { panic!("{r:?}") };
    assert!(cycles < 2_000_000);
    c.redeem(BOB, &refunds);
    assert_eq!(c.balance(BOB, ZEC), 100 * WAD - fee.0);
}

#[test]
fn a_paid_call_that_fails_keeps_its_cycles_and_returns_everything_else() {
    let (mut c, price) = priced();
    // Free deploy of the kit: give alice's init a budget.
    let kit_code = elf("testkit");
    let budget = 1_000_000u64;
    let (inputs, change) = c.fund(ALICE, ZEC, budget as i128 * price);
    let salt = c.fresh();
    let nonce = c.fresh();
    c.ok(Op::Deploy { deployer: ALICE, program: programs::deploy_program(), code_hash: code_hash(&kit_code), code: kit_code, salt, admin: None, allowance: 4096, init: vec![], nonce, max_cycles: budget, inputs, change });
    let kit = program_address(&ALICE, &salt);

    // Writes, emits, attaches 10 ZEC.zy, then aborts.
    let (op, call_nonce) = paid_call(&mut c, BOB, kit, vec![5], vec![(ZEC, 10 * WAD)], 3_000_000, price);
    let r = c.ok(op.clone());
    let (Receipt::CallFailed { message, .. }, Receipt::ProgramCharged { cycles, fee, refunds }) = (&r[0], &r[1]) else { panic!("{r:?}") };
    assert_eq!(message, b"after writing");
    assert_eq!(*fee, Fixed(*cycles as i128 * price));
    assert_eq!(c.storage(&kit, b"ghost"), None, "nothing the program did was kept");
    assert_eq!(c.vm.programs.programs[&kit].balances.get(&ZEC), None);
    // The notes were spent: what came back is a claim for the attachment
    // and the unused budget, in one asset, under the refund source.
    assert_eq!(refunds, &vec![market::claim_id(&programs::refund_source(&BOB, &call_nonce), 0)]);
    assert_eq!(c.vm.market.claims[&refunds[0]].amount, Fixed(10 * WAD + 3_000_000 * price - fee.0));
    let refunds = refunds.clone();
    let fee = *fee;
    c.redeem(BOB, &refunds);
    assert_eq!(c.balance(BOB, ZEC), 100 * WAD - fee.0, "bob is out exactly the cycles he burned");

    // The same nonce again while refunds wait would collide: refused first.
    let (op2, _) = paid_call(&mut c, CAROL, kit, vec![5], vec![], 1_000_000, price);
    let Op::Call { caller, program, target, input, attach, max_cycles, inputs, change, .. } = op2 else { unreachable!() };
    c.ok(Op::Call { caller, program, target, input: input.clone(), attach: attach.clone(), nonce: call_nonce, max_cycles, inputs: inputs.clone(), change: change.clone() });
    let (op3, _) = paid_call(&mut c, CAROL, kit, vec![255], vec![], 1_000_000, price);
    let Op::Call { caller, program, target, input, attach, max_cycles, inputs, change, .. } = op3 else { unreachable!() };
    assert_eq!(
        c.refused(Op::Call { caller, program, target, input, attach, nonce: call_nonce, max_cycles, inputs, change }).0,
        "that nonce still has claims to redeem"
    );
}

#[test]
fn a_paid_deploy_whose_init_fails_keeps_its_cycles_and_returns_its_bytes() {
    let mut c = Chain::new(DEVNET);
    let price = WAD / 1_000_000_000;
    let byte = WAD / 1_000_000;
    c.ok(Op::SetProgramTerms { program: programs::terms_program(), fee_asset: ZEC, byte_price: Fixed(byte), cycle_price: Fixed(price), max_cycles: 20_000_000 });
    c.mint(ALICE, ZEC, 100);
    let code = elf("multisig"); // its init aborts on an empty input
    let budget = 2_000_000u64;
    let bytes = code.len() as i128 + 4096 + programs::PROGRAM_OVERHEAD as i128;
    let (inputs, change) = c.fund(ALICE, ZEC, bytes * byte + budget as i128 * price);
    let (salt, nonce) = (c.fresh(), c.fresh());
    let r = c.ok(Op::Deploy { deployer: ALICE, program: programs::deploy_program(), code_hash: code_hash(&code), code: code.clone(), salt, admin: None, allowance: 4096, init: vec![], nonce, max_cycles: budget, inputs, change });
    let (Receipt::CallFailed { .. }, Receipt::ProgramCharged { cycles, fee, refunds }) = (&r[0], &r[1]) else { panic!("{r:?}") };
    assert!(!c.vm.programs.programs.contains_key(&program_address(&ALICE, &salt)), "no program was made");
    assert!(!c.vm.programs.codes.contains_key(&code_hash(&code)), "nor its code kept");
    // Kept: the cycles burned, and the code it carried (the journal keeps
    // those bytes). The allowance and the record came back.
    assert_eq!(*fee, Fixed(*cycles as i128 * price + code.len() as i128 * byte));
    let (fee, refunds) = (*fee, refunds.clone());
    c.redeem(ALICE, &refunds);
    assert_eq!(c.balance(ALICE, ZEC), 100 * WAD - fee.0);
}

#[test]
fn the_door_can_tell_what_the_vm_would_refuse_before_it_runs() {
    let (mut c, price) = priced();
    // Code that does not load, carried at no cost: refused before the journal.
    let junk = vec![0x7f; 90 * 1024];
    let (inputs, change) = c.fund(ALICE, ZEC, 1_000_000 * price);
    let (salt, nonce) = (c.fresh(), c.fresh());
    let deploy = Op::Deploy { deployer: ALICE, program: programs::deploy_program(), code_hash: code_hash(&junk), code: junk, salt, admin: None, allowance: 0, init: vec![], nonce, max_cycles: 1_000_000, inputs, change };
    assert_eq!(c.vm.program_refusal(&deploy), Some("the code is not an rv32im program this VM loads"));
    assert_eq!(c.refused(deploy).0, "the code is not an rv32im program this VM loads", "the VM agrees");
    // A call that brings nothing to pay its cycles.
    let kit_code = elf("testkit");
    let (inputs, change) = c.fund(ALICE, ZEC, 1_000_000 * price);
    let (salt, nonce) = (c.fresh(), c.fresh());
    let ok = Op::Deploy { deployer: ALICE, program: programs::deploy_program(), code_hash: code_hash(&kit_code), code: kit_code, salt, admin: None, allowance: 0, init: vec![], nonce, max_cycles: 1_000_000, inputs, change };
    assert_eq!(c.vm.program_refusal(&ok), None, "a deploy that pays and loads is let through");
    c.ok(ok);
    let kit = program_address(&ALICE, &salt);
    let code = c.vm.programs.programs[&kit].code;
    let nonce = c.fresh();
    let free = Op::Call { caller: BOB, program: call_program(&code), target: kit, input: vec![0], attach: vec![], nonce, max_cycles: 20_000_000, inputs: vec![], change: vec![] };
    assert_eq!(c.vm.program_refusal(&free), Some("nothing funds it"));
    let (paid, _) = paid_call(&mut c, BOB, kit, vec![0], vec![], 1_000_000, price);
    assert_eq!(c.vm.program_refusal(&paid), None, "a paid call is let through, whatever it then does");
    // Every other op is the VM's alone to judge.
    assert_eq!(c.vm.program_refusal(&Op::Seal), None);
}

#[test]
fn only_a_devnet_may_give_compute_and_storage_away() {
    let _on = objectvm::probe::force(&[objectvm::probe::Gate::Programs]);
    let mut c = Chain::new(212);
    let terms = |byte: i128, cycle: i128| Op::SetProgramTerms { program: programs::terms_program(), fee_asset: ZEC, byte_price: Fixed(byte), cycle_price: Fixed(cycle), max_cycles: 1_000_000 };
    assert_eq!(c.refused(terms(0, 1)).0, "this chain must price both storage and cycles");
    assert_eq!(c.refused(terms(1, 0)).0, "this chain must price both storage and cycles");
    c.ok(terms(1, 1));
}

#[test]
fn two_states_never_share_a_root() {
    // The review's forgery: the same bytes split differently between a key
    // and its value, and code whose bytes are not its id's.
    let mut c = Chain::open();
    let p = c.deploy(ALICE, "counter", Vec::new());
    for _ in 0..3 {
        c.call(BOB, p, vec![], vec![]);
    }
    let honest = c.vm.clone();
    let mut forged = honest.clone();
    let prog = forged.programs.programs.get_mut(&p).unwrap();
    let v = prog.storage.remove(b"n".as_slice()).unwrap();
    assert_eq!(v, 3u64.to_le_bytes());
    prog.storage.insert(vec![b'n', 3], vec![0; 7]);
    assert_ne!(honest.state_root(), forged.state_root());

    let mut forged2 = honest.clone();
    let ch = forged2.programs.programs[&p].code;
    forged2.programs.codes.get_mut(&ch).unwrap().bytes[18] ^= 1;
    assert!(ObjectVm::decode(&forged2.encode()).is_none(), "code that is not its id's does not decode");
}

#[test]
fn an_asset_a_program_issues_never_leaves_for_zcash() {
    let mut c = Chain::open();
    let vault = c.deploy(ALICE, "vault", Vec::new());
    let share = program_asset(&vault, &ZEC);
    let (_, claims, _) = c.call(BOB, vault, vec![0], vec![(ZEC, 3 * WAD)]);
    c.redeem(BOB, &claims);
    let (inputs, outputs) = c.fund(BOB, share, 3 * WAD);
    let r = c.refused(Op::Withdraw { holder: BOB, program: program::withdraw(), inputs, asset: share, amount: Fixed(3 * WAD), destination: [7; 32], outputs });
    assert_eq!(r.0, "only deposited assets leave for Zcash");
    assert!(c.vm.exits.is_empty());
}
