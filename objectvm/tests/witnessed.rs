//! Witnessed notes (`objectvm::witness`): each rule, and each attack on it.
//!
//! Chain 7 stands for every chain that has witnessed notes from genesis;
//! 212 and 26460 have them at `u64::MAX`, which is never.

use ed25519_dalek::{Signer, SigningKey};
use objectvm::witness::{self, Body, Cosig, Expected, Hop, LockedOutput, Package, Refusal};
use objectvm::{ingress, Limits, ObjectVm, Op, Output, Receipt};
use zyn_vm::auth::{account_of, signing_payload, Authorization, Scheme};
use zyn_vm::commit::Hash;
use zyn_vm::note_enc::{seal, viewing_public, EncryptedNote, StaticSecret};
use zyn_vm::object::{commitment, nullifier, Note};
use zyn_vm::read::Decoder;
use zyn_vm::spec::{AccountId, MicrochainVm};
use zyn_vm::verify::Credential;
use zyn_vm::{program, Fixed};

const ZEC: [u8; 32] = [0x0e; 32];
const USD: [u8; 32] = [0x05; 32];
const CHAIN: u32 = 7;
const OPERATOR: AccountId = [0x0F; 32];
const MALLORY: AccountId = [0x3A; 32];

fn key(tag: u8) -> SigningKey {
    SigningKey::from_bytes(&[tag; 32])
}

fn account(k: &SigningKey) -> AccountId {
    account_of(Scheme::Ed25519, k.verifying_key().as_bytes())
}

/// Each person's nullifier key: the one they declare nullifiers with.
fn nk(who: &AccountId) -> [u8; 32] {
    let mut k = *who;
    k[0] ^= 0x55;
    k
}

fn enc() -> EncryptedNote {
    seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap()
}

fn z(whole: i64) -> Fixed {
    Fixed::whole(whole)
}

/// The three witness keys, sorted by public key as a set must be.
fn witness_keys() -> Vec<SigningKey> {
    let mut v = vec![key(0x71), key(0x72), key(0x73)];
    v.sort_by_key(|k| k.verifying_key().to_bytes());
    v
}

fn publics(keys: &[SigningKey]) -> Vec<[u8; 32]> {
    keys.iter().map(|k| k.verifying_key().to_bytes()).collect()
}

struct Chain {
    vm: ObjectVm,
    seq: u64,
    n: u64,
    alice: SigningKey,
    bob: SigningKey,
    carol: SigningKey,
    wkeys: Vec<SigningKey>,
}

impl Chain {
    fn new(chain_id: u32) -> Chain {
        let mut c = Chain {
            vm: ObjectVm::genesis(chain_id, Limits { max_io: 16 }),
            seq: 0,
            n: 0,
            alice: key(0xA1),
            bob: key(0xB0),
            carol: key(0xC0),
            wkeys: witness_keys(),
        };
        for who in [c.a(), c.b(), c.c(), OPERATOR, MALLORY] {
            c.ok(Op::Register { account: who, program: program::register_viewing_key(), viewing: viewing_public(&StaticSecret::from([who[0]; 32])) });
        }
        c
    }

    fn a(&self) -> AccountId {
        account(&self.alice)
    }
    fn b(&self) -> AccountId {
        account(&self.bob)
    }
    fn c(&self) -> AccountId {
        account(&self.carol)
    }

    fn apply(&mut self, op: Op) -> Receipt {
        self.seq += 1;
        let r = self.vm.apply(self.seq, &op);
        assert_eq!(self.vm.conserved(), Ok(()), "after {op:?}");
        assert_eq!(self.vm.reconciled(), Ok(()));
        assert_eq!(ObjectVm::decode(&self.vm.encode()).as_ref(), Some(&self.vm), "state round-trips");
        let bytes = ObjectVm::encode_intent(&op);
        assert_eq!(ObjectVm::decode_intent(&mut Decoder::new(&bytes)).as_ref(), Some(&op), "intent round-trips");
        r.into_iter().next().unwrap()
    }

    fn ok(&mut self, op: Op) -> Receipt {
        let r = self.apply(op);
        assert!(!ObjectVm::rejected(&r), "{r:?}");
        r
    }

    #[track_caller]
    fn refused(&mut self, op: Op, why: &str) {
        let before = self.vm.clone();
        match self.apply(op) {
            Receipt::Refused(m) => assert!(m.contains(why), "refused for {m:?}, expected {why:?}"),
            other => panic!("expected a refusal ({why}), got {other:?}"),
        }
        // A refusal moves the sequence and nothing else (S3).
        let mut after = self.vm.clone();
        after.seq = before.seq;
        after.intent_acc = before.intent_acc;
        after.epoch_intents = before.epoch_intents;
        assert_eq!(after, before, "a refusal changed state");
    }

    fn seal(&mut self) {
        self.ok(Op::Seal);
    }

    /// Seal up to and including the next snapshot epoch.
    fn seal_to_snapshot(&mut self) {
        loop {
            let e = self.vm.epoch;
            self.seq += 1;
            let r = self.vm.apply(self.seq, &Op::Seal);
            assert!(!ObjectVm::rejected(&r[0]));
            if e % witness::SNAPSHOT_EVERY == 0 {
                return;
            }
        }
    }

    /// Seal until the chain's epoch is `epoch`.
    fn seal_until(&mut self, epoch: u64) {
        while self.vm.epoch < epoch {
            self.seq += 1;
            self.vm.apply(self.seq, &Op::Seal);
        }
    }

    fn nonce(&mut self) -> Hash {
        self.n += 1;
        let mut h = [0x5a; 32];
        h[..8].copy_from_slice(&self.n.to_be_bytes());
        h
    }

    fn deposit(&mut self, who: AccountId, asset: [u8; 32], whole: i64) -> (Hash, Note) {
        let txid = self.nonce();
        let nonce = self.nonce();
        let op = ingress::credit(&self.vm, asset, z(whole), who, txid, nonce, StaticSecret::from([0x33; 32])).unwrap();
        self.ok(op);
        let note = Note { asset, amount: z(whole), owner: who, nonce };
        (commitment(&note).unwrap(), note)
    }

    fn out(&mut self, owner: AccountId, asset: [u8; 32], amount: Fixed) -> Output {
        Output { note: Note { asset, amount, owner, nonce: self.nonce() }, enc: enc() }
    }

    fn set(&self) -> (Vec<[u8; 32]>, u8) {
        (publics(&self.wkeys), 2)
    }

    fn witness(&self) -> Hash {
        let (keys, k) = self.set();
        witness::set_id(&keys, k)
    }

    /// The operator bonds the 2-of-3 witness with `whole` ZEC until `until`.
    fn bond(&mut self, whole: i64, until: u64) -> Hash {
        let (c, note) = self.deposit(OPERATOR, ZEC, whole + 1);
        let change = self.out(OPERATOR, ZEC, z(1));
        let (keys, threshold) = self.set();
        let _ = note;
        match self.ok(Op::WitnessBond {
            operator: OPERATOR,
            program: witness::bond_program(),
            keys,
            threshold,
            asset: ZEC,
            amount: z(whole),
            until_epoch: until,
            inputs: vec![(c, nullifier(&nk(&OPERATOR), &c))],
            change: vec![change],
        }) {
            Receipt::WitnessBonded { witness, .. } => witness,
            other => panic!("{other:?}"),
        }
    }

    fn lock_op(&self, owner: AccountId, notes: &[Hash], expiry: u64) -> Op {
        Op::Lock {
            owner,
            program: witness::lock_program(),
            witness: self.witness(),
            expires_at_epoch: expiry,
            notes: notes.iter().map(|c| (*c, nullifier(&nk(&owner), c))).collect(),
        }
    }

    /// A body spending `inputs` (owned by `spender`) into `(owner, amount)`
    /// outputs, each with the nullifier its owner declares.
    fn body(&mut self, spender: AccountId, inputs: &[Hash], outs: &[(AccountId, i64)]) -> Body {
        let mut outputs = Vec::new();
        for (owner, whole) in outs {
            let output = self.out(*owner, ZEC, z(*whole));
            let c = commitment(&output.note).unwrap();
            outputs.push(LockedOutput { output, nullifier: nullifier(&nk(owner), &c) });
        }
        Body { spender, witness: self.witness(), inputs: inputs.iter().map(|c| (*c, nullifier(&nk(&spender), c))).collect(), outputs }
    }

    fn cert(&self, body: &Body, signers: &[usize]) -> Vec<Cosig> {
        let msg = witness::cosign_message(self.vm.chain_id, &body.witness, &body.nullifiers(), &body.digest(self.vm.chain_id));
        signers.iter().map(|i| Cosig { index: *i as u8, signature: self.wkeys[*i].sign(&msg).to_bytes() }).collect()
    }

    fn spend(&self, body: &Body, signers: &[usize]) -> Op {
        Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert: self.cert(body, signers) }
    }

    fn hop(&self, payer: &SigningKey, body: &Body, signers: &[usize], valid_until: u64) -> Hop {
        let cert = self.cert(body, signers);
        let intent = Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert: cert.clone() };
        let auth = Authorization { chain_id: self.vm.chain_id, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: valid_until };
        let sig = payer.sign(&signing_payload::<ObjectVm>(&auth, &intent));
        Hop { body: body.clone(), cert, valid_until_epoch: valid_until, credential: Credential::Ed25519 { key: payer.verifying_key().to_bytes(), signature: sig.to_bytes() } }
    }

    fn claim(&mut self, claimant: AccountId, body: &Body, signers: &[usize], amount: Fixed) -> Op {
        let payout = self.out(claimant, ZEC, amount);
        Op::ClaimEquivocation { claimant, program: witness::claim_program(), body: body.clone(), cert: self.cert(body, signers), payout }
    }

    /// Alice with a 10 ZEC note locked to the witness until `expiry`, under a
    /// 50 ZEC bond until `until`, and a snapshot that has it.
    fn alice_locked(expiry: u64, until: u64) -> (Chain, Hash, Note) {
        let mut c = Chain::new(CHAIN);
        c.bond(50, until);
        let a = c.a();
        let (note_c, note) = c.deposit(a, ZEC, 10);
        let op = c.lock_op(a, &[note_c], expiry);
        assert_eq!(c.ok(op), Receipt::Locked { witness: c.witness(), notes: 1 });
        c.seal_to_snapshot();
        (c, note_c, note)
    }
}

// --- The rule working ------------------------------------------------------

#[test]
fn a_locked_note_is_paid_offline_checked_offline_and_settles() {
    let (mut c, note_c, note) = Chain::alice_locked(10_000, 20_000);
    let (a, b, carol) = (c.a(), c.b(), c.c());

    // The payer proves the lock against the snapshot the recipient holds.
    let proof = witness::prove_lock(&c.vm, &note_c).expect("locked at the snapshot");
    assert_eq!(proof.verify(), Ok(()));
    let roots: Vec<Hash> = c.vm.witness.roots.iter().map(|(_, r)| *r).collect();
    assert!(roots.contains(&proof.root));

    // Alice pays Bob 3, keeps 7. Keys 0 and 2 countersign.
    let body = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let hop = c.hop(&c.alice, &body, &[0, 2], 10_000);
    let to_bob = Expected { note: body.outputs[0].output.note, nullifier: body.outputs[0].nullifier };
    let pkg = Package { proofs: vec![(proof.clone(), note)], hops: vec![hop.clone()] };
    assert_eq!(witness::verify_package(CHAIN, &pkg, &roots, &to_bob, c.vm.epoch, 100, 16), Ok(()));

    // Bob pays Carol 1 onward from the note he has not synced yet.
    let bob_note = commitment(&body.outputs[0].output.note).unwrap();
    let onward = c.body(b, &[bob_note], &[(carol, 1), (b, 2)]);
    let hop2 = c.hop(&c.bob, &onward, &[1, 2], 10_000);
    let to_carol = Expected { note: onward.outputs[0].output.note, nullifier: onward.outputs[0].nullifier };
    let chained = Package { proofs: vec![(proof, note)], hops: vec![hop, hop2] };
    assert_eq!(witness::verify_package(CHAIN, &chained, &roots, &to_carol, c.vm.epoch, 100, 16), Ok(()));

    // Sync: anyone submits both, in order.
    match c.ok(c.spend(&body, &[0, 2])) {
        Receipt::WitnessSpent { spent, created } => {
            assert_eq!(spent, vec![nullifier(&nk(&a), &note_c)]);
            assert_eq!(created.len(), 2);
        }
        other => panic!("{other:?}"),
    }
    // What Bob received stays locked to the same witness, under his nullifier.
    let lock = c.vm.witness.locks.get(&bob_note).expect("still locked");
    assert_eq!((lock.owner, lock.witness, lock.expires_at_epoch), (b, c.witness(), 10_000));
    assert!(!c.vm.witness.locks.contains_key(&note_c));
    c.ok(c.spend(&onward, &[1, 2]));
    let carol_note = commitment(&onward.outputs[0].output.note).unwrap();
    assert_eq!(c.vm.live.get(&carol_note).map(|n| n.amount), Some(z(1)));
}

#[test]
fn a_witness_learns_only_nullifiers_and_a_digest() {
    let (mut c, note_c, _) = Chain::alice_locked(10_000, 20_000);
    let (a, b) = (c.a(), c.b());
    let body = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let digest = body.digest(CHAIN);
    // The message is a function of the witness, nullifiers and digest alone:
    // a different recipient changes the digest, and nothing else is in it.
    let mut other = body.clone();
    other.outputs[0].output.note.owner = c.c();
    assert_ne!(other.digest(CHAIN), digest);
    assert_eq!(
        witness::cosign_message(CHAIN, &body.witness, &body.nullifiers(), &digest),
        witness::cosign_message(CHAIN, &other.witness, &other.nullifiers(), &digest),
    );
    // And a signature does not travel to another chain.
    assert_ne!(body.digest(CHAIN), body.digest(CHAIN + 1));
}

// --- Attacks -----------------------------------------------------------------

#[test]
fn a_witness_quorum_that_countersigns_twice_pays_the_second_recipient_from_its_bond() {
    let (mut c, note_c, _) = Chain::alice_locked(10_000, 20_000);
    let (a, b, carol) = (c.a(), c.b(), c.c());
    let to_bob = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let to_carol = c.body(a, &[note_c], &[(carol, 4), (a, 6)]);
    assert_eq!(to_bob.nullifiers(), to_carol.nullifiers());

    c.ok(c.spend(&to_bob, &[0, 1]));
    // The second spend of the nullifier is a rejection receipt.
    c.refused(c.spend(&to_carol, &[1, 2]), "not locked");

    // Carol's rejected intent carries a valid certificate over a nullifier a
    // different body already retired: proof of equivocation.
    let wrong = c.claim(carol, &to_carol, &[1, 2], z(5));
    c.refused(wrong, "not what is owed");
    let claim = c.claim(carol, &to_carol, &[1, 2], z(4));
    assert_eq!(c.ok(claim), Receipt::EquivocationPaid { witness: c.witness(), paid: z(4) });
    assert_eq!(c.vm.witness.bonds[&c.witness()].remaining, z(46));

    // Once per body and claimant; never to the spender; never on the body
    // that applied.
    let again = c.claim(carol, &to_carol, &[0, 2], z(4));
    c.refused(again, "already paid");
    let alice_claims = c.claim(a, &to_carol, &[1, 2], z(6));
    c.refused(alice_claims, "spender cannot claim");
    let bob_claims = c.claim(b, &to_bob, &[0, 1], z(3));
    c.refused(bob_claims, "retired by a different one");
}

#[test]
fn an_honest_witness_quorum_never_certifies_two_bodies_so_nothing_is_claimable() {
    let (mut c, note_c, _) = Chain::alice_locked(10_000, 20_000);
    let (a, b, carol) = (c.a(), c.b(), c.c());
    let to_bob = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let to_carol = c.body(a, &[note_c], &[(carol, 4), (a, 6)]);
    c.ok(c.spend(&to_bob, &[0, 1]));
    // Only key 2 signs Carol's: one key is not a quorum, here or in a claim.
    c.refused(c.spend(&to_carol, &[2]), "not locked");
    let claim = c.claim(carol, &to_carol, &[2], z(4));
    c.refused(claim, "too few witness countersignatures");
}

#[test]
fn a_bond_pays_no_more_than_it_holds_nor_more_than_the_note_held() {
    let mut c = Chain::new(CHAIN);
    c.bond(2, 20_000);
    let a = c.a();
    let (note_c, _) = c.deposit(a, ZEC, 10);
    c.ok(c.lock_op(a, &[note_c], 10_000));
    let (b, carol) = (c.b(), c.c());
    let to_bob = c.body(a, &[note_c], &[(b, 10)]);
    let to_carol = c.body(a, &[note_c], &[(carol, 10)]);
    c.ok(c.spend(&to_bob, &[0, 1]));
    let claim = c.claim(carol, &to_carol, &[1, 2], z(2));
    assert_eq!(c.ok(claim), Receipt::EquivocationPaid { witness: c.witness(), paid: z(2) });
    assert_eq!(c.vm.witness.bonds[&c.witness()].remaining, z(0));
    let dave = MALLORY;
    let to_dave = c.body(a, &[note_c], &[(dave, 10)]);
    let claim = c.claim(dave, &to_dave, &[0, 2], z(0));
    c.refused(claim, "bond is spent");
}

#[test]
fn a_locked_note_cannot_be_spent_without_its_witness() {
    let (mut c, note_c, note) = Chain::alice_locked(10_000, 20_000);
    let a = c.a();
    let n = nullifier(&nk(&a), &note_c);
    let back = c.out(a, ZEC, note.amount);
    c.refused(Op::Spend { spender: a, program: program::private_transfer(), inputs: vec![(note_c, n)], outputs: vec![back.clone()] }, "locked to a witness");
    // Under any nullifier at all.
    c.refused(Op::Spend { spender: a, program: program::private_transfer(), inputs: vec![(note_c, [0x99; 32])], outputs: vec![back] }, "locked to a witness");
    let change = c.out(a, ZEC, z(8));
    c.refused(
        Op::Withdraw { holder: a, program: program::withdraw(), inputs: vec![(note_c, n)], asset: ZEC, amount: z(2), destination: [0xDE; 32], outputs: vec![change] },
        "locked to a witness",
    );
    c.refused(
        Op::PlaceOffer { seller: a, program: program::place_offer(), item: note_c, price_asset: USD, price_amount: z(1), expires_at_epoch: 99 },
        "locked to a witness",
    );
    let (cu, _) = c.deposit(a, USD, 100);
    let ch = c.out(a, ZEC, z(5));
    let nonce = c.nonce();
    c.refused(
        Op::CreatePool {
            provider: a,
            program: program::add_liquidity(),
            asset_a: USD,
            asset_b: ZEC,
            amount_a: z(100),
            amount_b: z(5),
            fee_bps: 30,
            inputs: vec![(cu, nullifier(&nk(&a), &cu)), (note_c, n)],
            change: vec![ch],
            nonce,
        },
        "locked to a witness",
    );
    let (keys, threshold) = c.set();
    let ch = c.out(a, ZEC, z(5));
    c.refused(
        Op::WitnessBond { operator: a, program: witness::bond_program(), keys, threshold, asset: ZEC, amount: z(5), until_epoch: 30_000, inputs: vec![(note_c, n)], change: vec![ch] },
        "locked to a witness",
    );
}

#[test]
fn a_declared_nullifier_retires_only_its_note() {
    let (mut c, note_c, _) = Chain::alice_locked(10_000, 20_000);
    let a = c.a();
    let declared = nullifier(&nk(&a), &note_c);
    // Mallory spends her own note under Alice's declared nullifier, to make
    // Alice's note unspendable.
    let (mc, mnote) = c.deposit(MALLORY, ZEC, 4);
    let back = c.out(MALLORY, ZEC, mnote.amount);
    c.refused(Op::Spend { spender: MALLORY, program: program::private_transfer(), inputs: vec![(mc, declared)], outputs: vec![back] }, "declared by a locked note");
    // Nor can she declare it in a lock of her own.
    let mut lock = c.lock_op(MALLORY, &[mc], 10_000);
    if let Op::Lock { notes, .. } = &mut lock {
        notes[0].1 = declared;
    }
    c.refused(lock, "spent or declared");
    // And Alice spends hers only under the nullifier she declared.
    let b = c.b();
    let mut body = c.body(a, &[note_c], &[(b, 10)]);
    body.inputs[0].1 = [0x98; 32];
    c.refused(c.spend(&body, &[0, 1]), "under the nullifier it declared");
}

#[test]
fn a_spend_under_the_wrong_witness_or_a_bad_certificate_is_refused() {
    let (mut c, note_c, _) = Chain::alice_locked(10_000, 20_000);
    let (a, b) = (c.a(), c.b());
    let body = c.body(a, &[note_c], &[(b, 3), (a, 7)]);

    c.refused(c.spend(&body, &[1]), "too few witness countersignatures");
    c.refused(c.spend(&body, &[]), "too few witness countersignatures");
    let mut twice = c.cert(&body, &[1]);
    twice.push(twice[0]);
    c.refused(Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert: twice }, "countersigned twice");
    let mut out_of_set = c.cert(&body, &[0, 1]);
    out_of_set[1].index = 5;
    c.refused(Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert: out_of_set }, "names no witness key");
    // A signature over another body does not certify this one.
    let other = c.body(a, &[note_c], &[(b, 4), (a, 6)]);
    let cert = c.cert(&other, &[0, 1]);
    c.refused(Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert }, "does not verify");
    // Keys that are not this witness's.
    let strangers = [key(0x81), key(0x82)];
    let msg = witness::cosign_message(CHAIN, &body.witness, &body.nullifiers(), &body.digest(CHAIN));
    let cert: Vec<Cosig> = strangers.iter().enumerate().map(|(i, k)| Cosig { index: i as u8, signature: k.sign(&msg).to_bytes() }).collect();
    c.refused(Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert }, "does not verify");

    // A second witness, bonded and valid, cannot spend a note locked to the first.
    let mut second = vec![key(0x91)];
    second.sort_by_key(|k| k.verifying_key().to_bytes());
    let (oc, _) = c.deposit(OPERATOR, ZEC, 6);
    let ch = c.out(OPERATOR, ZEC, z(1));
    let w2 = match c.ok(Op::WitnessBond {
        operator: OPERATOR,
        program: witness::bond_program(),
        keys: publics(&second),
        threshold: 1,
        asset: ZEC,
        amount: z(5),
        until_epoch: 20_000,
        inputs: vec![(oc, nullifier(&nk(&OPERATOR), &oc))],
        change: vec![ch],
    }) {
        Receipt::WitnessBonded { witness, .. } => witness,
        other => panic!("{other:?}"),
    };
    let mut under_w2 = body.clone();
    under_w2.witness = w2;
    let msg = witness::cosign_message(CHAIN, &w2, &under_w2.nullifiers(), &under_w2.digest(CHAIN));
    let cert = vec![Cosig { index: 0, signature: second[0].sign(&msg).to_bytes() }];
    c.refused(Op::WitnessedSpend { program: witness::spend_program(), body: under_w2, cert }, "locked to another witness");

    // Value is conserved, in the witness's asset, and only the owner spends.
    let rich = c.body(a, &[note_c], &[(b, 11)]);
    c.refused(c.spend(&rich, &[0, 1]), "value not conserved");
    let mut usd = c.body(a, &[note_c], &[(b, 10)]);
    usd.outputs[0].output.note.asset = USD;
    c.refused(c.spend(&usd, &[0, 1]), "one asset");
    let mut theirs = c.body(a, &[note_c], &[(b, 10)]);
    theirs.spender = b;
    c.refused(c.spend(&theirs, &[0, 1]), "not the spender's note");
    // An output's nullifier must be fresh.
    let mut reuse = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    reuse.outputs[1].nullifier = reuse.outputs[0].nullifier;
    c.refused(c.spend(&reuse, &[0, 1]), "spent or declared");
    c.refused(Op::WitnessedSpend { program: program::private_transfer(), body, cert: vec![] }, "wrong program");
}

#[test]
fn a_lock_is_lifted_only_by_its_owner_and_only_after_expiry() {
    let (mut c, note_c, note) = Chain::alice_locked(400, 20_000);
    let a = c.a();
    let unlock = |who| Op::Unlock { owner: who, program: witness::lock_program(), notes: vec![note_c] };
    c.refused(unlock(a), "only after it expires");
    c.seal_until(400);
    c.refused(unlock(a), "only after it expires");
    c.seal_until(401);
    c.refused(unlock(MALLORY), "not the owner's lock");
    c.refused(Op::Unlock { owner: a, program: witness::lock_program(), notes: vec![note_c, note_c] }, "twice");
    assert_eq!(c.ok(unlock(a)), Receipt::Unlocked { notes: 1 });
    // An ordinary note again.
    let back = c.out(a, ZEC, note.amount);
    c.ok(Op::Spend { spender: a, program: program::private_transfer(), inputs: vec![(note_c, nullifier(&nk(&a), &note_c))], outputs: vec![back] });
}

#[test]
fn an_expired_lock_still_settles_until_its_owner_unlocks_and_then_it_is_not_equivocation() {
    let (mut c, note_c, _) = Chain::alice_locked(400, 20_000);
    let (a, b, carol) = (c.a(), c.b(), c.c());
    let to_bob = c.body(a, &[note_c], &[(b, 10)]);
    // Past expiry but still locked: Bob's queued spend applies.
    c.seal_until(500);
    c.ok(c.spend(&to_bob, &[0, 1]));

    // The race: Alice unlocks first, then Carol's queued spend arrives.
    let (mut r, note_r, note) = Chain::alice_locked(400, 20_000);
    let to_carol = r.body(a, &[note_r], &[(carol, 10)]);
    r.seal_until(401);
    r.ok(Op::Unlock { owner: a, program: witness::lock_program(), notes: vec![note_r] });
    let back = r.out(a, ZEC, note.amount);
    r.ok(Op::Spend { spender: a, program: program::private_transfer(), inputs: vec![(note_r, nullifier(&nk(&a), &note_r))], outputs: vec![back] });
    r.refused(r.spend(&to_carol, &[0, 1]), "not locked");
    // The witness did nothing wrong, so the bond owes Carol nothing.
    let claim = r.claim(carol, &to_carol, &[0, 1], z(10));
    r.refused(claim, "retired by a different one");
}

#[test]
fn a_lock_obeys_its_witness_bond_and_its_note() {
    let mut c = Chain::new(CHAIN);
    let a = c.a();
    let (note_c, _) = c.deposit(a, ZEC, 10);
    c.refused(c.lock_op(a, &[note_c], 100), "no such witness bond");
    c.bond(50, 20_000);
    c.seal_until(10);
    c.refused(c.lock_op(a, &[note_c], 9), "expires from now");
    c.refused(c.lock_op(a, &[note_c], 10 + witness::MAX_LOCK_EPOCHS + 1), "expires from now");
    c.refused(c.lock_op(a, &[note_c], 20_000 - witness::CLAIM_WINDOW + 1), "claim window before");
    c.refused(c.lock_op(MALLORY, &[note_c], 100), "not the owner's note");
    c.refused(c.lock_op(a, &[note_c, note_c], 100), "twice");
    let (cu, _) = c.deposit(a, USD, 10);
    c.refused(c.lock_op(a, &[cu], 100), "bond's asset");
    let (listed, _) = c.deposit(a, ZEC, 3);
    c.ok(Op::PlaceOffer { seller: a, program: program::place_offer(), item: listed, price_asset: USD, price_amount: z(1), expires_at_epoch: 99 });
    c.refused(c.lock_op(a, &[listed], 100), "listed");
    let mut zero = c.lock_op(a, &[note_c], 100);
    if let Op::Lock { notes, .. } = &mut zero {
        notes[0].1 = [0; 32];
    }
    c.refused(zero, "spent or declared");
    c.ok(c.lock_op(a, &[note_c], 100));
    c.refused(c.lock_op(a, &[note_c], 100), "already locked");
    let mut wrong = c.lock_op(a, &[note_c], 100);
    if let Op::Lock { program, .. } = &mut wrong {
        *program = witness::spend_program();
    }
    c.refused(wrong, "wrong program");
}

#[test]
fn a_bond_has_a_majority_threshold_one_operator_and_a_term() {
    let mut c = Chain::new(CHAIN);
    let bond_with = |c: &mut Chain, op: AccountId, keys: Vec<[u8; 32]>, k: u8, until: u64| {
        let (oc, _) = c.deposit(op, ZEC, 6);
        let ch = c.out(op, ZEC, z(1));
        Op::WitnessBond { operator: op, program: witness::bond_program(), keys, threshold: k, asset: ZEC, amount: z(5), until_epoch: until, inputs: vec![(oc, nullifier(&nk(&op), &oc))], change: vec![ch] }
    };
    let (keys, _) = c.set();
    let four = {
        let mut v = vec![key(0x71), key(0x72), key(0x73), key(0x74)];
        v.sort_by_key(|k| k.verifying_key().to_bytes());
        publics(&v)
    };
    let op = bond_with(&mut c, OPERATOR, four, 2, 20_000);
    c.refused(op, "more than half");
    let op = bond_with(&mut c, OPERATOR, keys.clone(), 1, 20_000);
    c.refused(op, "more than half");
    let op = bond_with(&mut c, OPERATOR, keys.clone(), 4, 20_000);
    c.refused(op, "more than half");
    let mut rev = keys.clone();
    rev.reverse();
    let op = bond_with(&mut c, OPERATOR, rev, 2, 20_000);
    c.refused(op, "sorted and distinct");
    let op = bond_with(&mut c, OPERATOR, vec![keys[0], keys[0]], 2, 20_000);
    c.refused(op, "sorted and distinct");
    let op = bond_with(&mut c, OPERATOR, vec![], 1, 20_000);
    c.refused(op, "one to seven");
    let eight: Vec<[u8; 32]> = {
        let mut v: Vec<SigningKey> = (0..8).map(|i| key(0x60 + i)).collect();
        v.sort_by_key(|k| k.verifying_key().to_bytes());
        publics(&v)
    };
    // Eight keys cannot even arrive: the decoder refuses them. Applied
    // directly, the rule refuses them too.
    let op = bond_with(&mut c, OPERATOR, eight, 5, 20_000);
    assert!(ObjectVm::decode_intent(&mut Decoder::new(&ObjectVm::encode_intent(&op))).is_none());
    c.seq += 1;
    assert!(matches!(&c.vm.apply(c.seq, &op)[0], Receipt::Refused(m) if m.contains("one to seven")));
    // The identity point is a small-order key: refused.
    let mut identity = [0u8; 32];
    identity[0] = 1;
    let op = bond_with(&mut c, OPERATOR, vec![identity], 1, 20_000);
    c.refused(op, "usable ed25519 key");
    let op = bond_with(&mut c, OPERATOR, keys.clone(), 2, 0);
    c.refused(op, "a bond runs from now");

    let w = c.bond(50, 20_000);
    // A top-up: same operator, same asset, a term that only grows.
    let op = bond_with(&mut c, MALLORY, keys.clone(), 2, 20_000);
    c.refused(op, "another operator");
    let op = bond_with(&mut c, OPERATOR, keys.clone(), 2, 19_999);
    c.refused(op, "only grows");
    let op = bond_with(&mut c, OPERATOR, keys.clone(), 2, 20_001);
    assert_eq!(c.ok(op), Receipt::WitnessBonded { witness: w, bond: z(55) });

    // Release: the operator, after the term, takes back exactly what is left.
    let payout = c.out(OPERATOR, ZEC, z(55));
    let release = Op::ReleaseBond { operator: OPERATOR, program: witness::bond_program(), witness: w, payout: payout.clone() };
    c.refused(release.clone(), "only after its term");
    c.seal_until(20_002);
    let theirs = Op::ReleaseBond { operator: MALLORY, program: witness::bond_program(), witness: w, payout: c.out(MALLORY, ZEC, z(55)) };
    c.refused(theirs, "not this operator's bond");
    let short = Op::ReleaseBond { operator: OPERATOR, program: witness::bond_program(), witness: w, payout: c.out(OPERATOR, ZEC, z(54)) };
    c.refused(short, "not what is owed");
    assert_eq!(c.ok(release), Receipt::BondReleased { witness: w });
    assert!(c.vm.witness.bonds.is_empty());
    assert_eq!(c.vm.live.get(&commitment(&payout.note).unwrap()).map(|n| n.amount), Some(z(55)));
    // With nothing left, the next seal drops the cache and the section.
    c.seal();
    assert!(c.vm.witness.is_empty());
    assert_eq!(c.vm.sections().len(), 7);
}

#[test]
fn a_witnessed_spend_in_the_bonds_claim_window_is_refused_and_a_claim_after_it_too() {
    let until = witness::CLAIM_WINDOW + 500;
    let (mut c, note_c, _) = Chain::alice_locked(500, until);
    let (a, b, carol) = (c.a(), c.b(), c.c());
    let to_bob = c.body(a, &[note_c], &[(b, 10)]);
    let to_carol = c.body(a, &[note_c], &[(carol, 10)]);
    c.ok(c.spend(&to_bob, &[0, 1]));
    c.seal_until(501);
    // Bob's received note is locked till 500; past it, in the claim window,
    // it cannot move under the witness any more; he unlocks it instead.
    let bob_note = commitment(&to_bob.outputs[0].output.note).unwrap();
    let onward = c.body(b, &[bob_note], &[(carol, 10)]);
    c.refused(c.spend(&onward, &[0, 1]), "claim window");
    c.ok(Op::Unlock { owner: b, program: witness::lock_program(), notes: vec![bob_note] });
    c.seal_until(until + 1);
    let claim = c.claim(carol, &to_carol, &[0, 1], z(10));
    c.refused(claim, "claim window has closed");
}

#[test]
fn witnessed_notes_are_off_on_the_live_chains() {
    assert_eq!(witness::witness_from(26460), u64::MAX);
    assert_eq!(witness::witness_from(212), u64::MAX);
    assert_eq!(witness::witness_from(7), 0);
    for chain in [212u32, 26460] {
        let mut c = Chain::new(chain);
        let a = c.a();
        let (note_c, _) = c.deposit(a, ZEC, 10);
        let (keys, threshold) = c.set();
        let ch = c.out(a, ZEC, z(5));
        let self_pay = c.body(a, &[note_c], &[(a, 10)]);
        let to_mallory = c.body(a, &[note_c], &[(MALLORY, 10)]);
        let claim = c.claim(MALLORY, &to_mallory, &[0, 1], z(10));
        let ops = vec![
            Op::WitnessBond { operator: a, program: witness::bond_program(), keys, threshold, asset: ZEC, amount: z(5), until_epoch: 20_000, inputs: vec![(note_c, [1; 32])], change: vec![ch.clone()] },
            Op::ReleaseBond { operator: a, program: witness::bond_program(), witness: c.witness(), payout: ch.clone() },
            c.lock_op(a, &[note_c], 100),
            Op::Unlock { owner: a, program: witness::lock_program(), notes: vec![note_c] },
            c.spend(&self_pay, &[0, 1]),
            claim,
        ];
        let sections = c.vm.sections().len();
        for op in ops {
            c.refused(op, "not active on this chain");
        }
        assert!(c.vm.witness.is_empty());
        c.seal();
        assert_eq!(c.vm.sections().len(), sections, "no witness section appears");
    }
}

#[test]
fn every_truncation_of_a_witness_intent_is_refused_not_a_panic() {
    let (mut c, note_c, _) = Chain::alice_locked(10_000, 20_000);
    let (a, b) = (c.a(), c.b());
    let body = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let (keys, threshold) = c.set();
    let ch = c.out(a, ZEC, z(1));
    let ops = vec![
        Op::WitnessBond { operator: a, program: witness::bond_program(), keys, threshold, asset: ZEC, amount: z(5), until_epoch: 9, inputs: vec![(note_c, [1; 32])], change: vec![ch.clone()] },
        Op::ReleaseBond { operator: a, program: witness::bond_program(), witness: c.witness(), payout: ch.clone() },
        c.lock_op(a, &[note_c], 100),
        Op::Unlock { owner: a, program: witness::lock_program(), notes: vec![note_c] },
        c.spend(&body, &[0, 1]),
        c.claim(b, &body, &[0, 1], z(3)),
    ];
    for op in ops {
        let bytes = ObjectVm::encode_intent(&op);
        assert_eq!(ObjectVm::decode_intent(&mut Decoder::new(&bytes)).as_ref(), Some(&op));
        for cut in 0..bytes.len() {
            let mut d = Decoder::new(&bytes[..cut]);
            assert!(ObjectVm::decode_intent(&mut d).is_none(), "a {cut}-byte prefix of {op:?} decoded");
        }
    }
    // Counts beyond the caps are refused before anything is allocated for them.
    let mut big = vec![84u8];
    big.extend_from_slice(&witness::spend_program().0);
    let mut e = zyn_vm::commit::Encoder::new();
    body.encode(&mut e);
    big.extend_from_slice(e.finish());
    big.extend_from_slice(&(witness::MAX_WITNESS_KEYS as u32 + 1).to_be_bytes());
    assert!(ObjectVm::decode_intent(&mut Decoder::new(&big)).is_none());
    let mut many = vec![80u8];
    many.extend_from_slice(&a);
    many.extend_from_slice(&witness::bond_program().0);
    many.push(2);
    many.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(ObjectVm::decode_intent(&mut Decoder::new(&many)).is_none());
    let mut unlock = vec![83u8];
    unlock.extend_from_slice(&a);
    unlock.extend_from_slice(&witness::lock_program().0);
    unlock.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(ObjectVm::decode_intent(&mut Decoder::new(&unlock)).is_none());

    // And the state with witness data: every truncation is refused.
    c.ok(c.spend(&body, &[0, 1]));
    let state = c.vm.encode();
    let tail = state.len() - 2_000.min(state.len());
    for cut in tail..state.len() {
        // A prefix that ends where the market does is a state with no
        // witness section, which is a different state; nothing panics.
        if let Some(s) = ObjectVm::decode(&state[..cut]) {
            assert_ne!(s, c.vm, "a {cut}-byte prefix decoded to the whole state");
            assert!(s.witness.is_empty());
        }
    }
}

#[test]
fn a_recipient_refuses_a_package_that_does_not_hold_up() {
    let (mut c, note_c, note) = Chain::alice_locked(10_000, 20_000);
    let (a, b) = (c.a(), c.b());
    let proof = witness::prove_lock(&c.vm, &note_c).unwrap();
    let roots: Vec<Hash> = c.vm.witness.roots.iter().map(|(_, r)| *r).collect();
    let body = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let hop = c.hop(&c.alice, &body, &[0, 1], 10_000);
    let expected = Expected { note: body.outputs[0].output.note, nullifier: body.outputs[0].nullifier };
    let pkg = Package { proofs: vec![(proof.clone(), note)], hops: vec![hop.clone()] };
    let check = |p: &Package, roots: &[Hash], e: &Expected, now: u64| witness::verify_package(CHAIN, p, roots, e, now, 100, 16);
    assert_eq!(check(&pkg, &roots, &expected, 0), Ok(()));

    // A root the recipient does not hold.
    assert_eq!(check(&pkg, &[[9; 32]], &expected, 0), Err(Refusal::UnknownRoot));
    // A tampered lock.
    let mut p = pkg.clone();
    p.proofs[0].0.lock.expires_at_epoch = 99_999;
    assert!(matches!(check(&p, &roots, &expected, 0), Err(Refusal::Proof(_))));
    // A note that is not the locked one (a bigger amount, say).
    let mut p = pkg.clone();
    p.proofs[0].1.amount = z(11);
    assert_eq!(check(&p, &roots, &expected, 0), Err(Refusal::NoteDoesNotOpen));
    // The recipient's own nullifier was swapped for another.
    let other = Expected { nullifier: [7; 32], ..expected };
    assert_eq!(check(&pkg, &roots, &other, 0), Err(Refusal::WrongNullifier));
    // Not paid what was asked.
    let more = Expected { note: Note { amount: z(4), ..expected.note }, ..expected };
    assert_eq!(check(&pkg, &roots, &more, 0), Err(Refusal::NotPaid));
    // Too close to expiry to sync in time.
    assert_eq!(check(&pkg, &roots, &expected, 9_950), Err(Refusal::ExpiresTooSoon));
    // One countersignature where two are needed.
    let mut p = pkg.clone();
    p.hops[0].cert.truncate(1);
    assert!(matches!(check(&p, &roots, &expected, 0), Err(Refusal::BadCertificate(_))));
    // Signed by someone other than the spender.
    let mut p = pkg.clone();
    p.hops[0] = c.hop(&c.bob, &body, &[0, 1], 10_000);
    assert_eq!(check(&p, &roots, &expected, 0), Err(Refusal::BadSignature));
    // A body that creates value.
    let rich = c.body(a, &[note_c], &[(b, 3), (a, 8)]);
    let mut p = pkg.clone();
    p.hops[0] = c.hop(&c.alice, &rich, &[0, 1], 10_000);
    let rich_e = Expected { note: rich.outputs[0].output.note, nullifier: rich.outputs[0].nullifier };
    assert_eq!(check(&p, &roots, &rich_e, 0), Err(Refusal::NotConserved));
    // A hop spending a note nobody proved.
    let ghost = c.body(a, &[[0x44; 32]], &[(b, 3)]);
    let mut p = pkg.clone();
    p.hops = vec![c.hop(&c.alice, &ghost, &[0, 1], 10_000)];
    assert_eq!(check(&p, &roots, &expected, 0), Err(Refusal::UnprovenInput));
    // A lock made after the latest snapshot has no proof yet.
    let (fresh, _) = c.deposit(a, ZEC, 2);
    c.ok(c.lock_op(a, &[fresh], 10_000));
    assert!(witness::prove_lock(&c.vm, &fresh).is_none());
}

/// S7: a seal's root is the root of the state just after it, whatever the
/// seal did to the proof cache. The node asks exactly this after every seal.
#[test]
fn the_proof_cache_is_outside_the_root_so_every_sealed_view_is_recoverable() {
    let (mut c, note_c, _) = Chain::alice_locked(500, witness::CLAIM_WINDOW + 600);
    let root = c.vm.state_root();
    let mut tampered = c.vm.clone();
    tampered.witness.roots[0].1 = [1; 32];
    assert_eq!(tampered.state_root(), root, "the cache is not in the root");
    let sealed = |c: &mut Chain| {
        c.seq += 1;
        let r = c.vm.apply(c.seq, &Op::Seal);
        let cp = ObjectVm::sealed(&r).expect("a checkpoint");
        assert!(c.vm.as_sealed(&cp).is_some(), "epoch {}: the sealed view is not recoverable", cp.epoch);
    };
    // Ordinary seals, a snapshot seal, and the seal that drops the cache.
    sealed(&mut c);
    c.seal_until(witness::SNAPSHOT_EVERY);
    sealed(&mut c);
    assert_eq!(c.vm.witness.roots.len(), 2);
    assert!(c.vm.witness.roots.windows(2).all(|w| w[1].0 == w[0].0 + witness::SNAPSHOT_EVERY));
    c.seal_until(501);
    let a = c.a();
    c.ok(Op::Unlock { owner: a, program: witness::lock_program(), notes: vec![note_c] });
    c.seal_until(witness::CLAIM_WINDOW + 601);
    let w = c.witness();
    let payout = c.out(OPERATOR, ZEC, z(50));
    c.ok(Op::ReleaseBond { operator: OPERATOR, program: witness::bond_program(), witness: w, payout });
    assert!(!c.vm.witness.has_state() && !c.vm.witness.is_empty(), "only the cache is left");
    sealed(&mut c);
    assert!(c.vm.witness.is_empty());
    assert!(witness::RECENT_SNAPSHOTS * witness::SNAPSHOT_EVERY as usize >= 7 * 8_640);
}

/// The specification's own suite, on a chain holding bonds, locks and a
/// proof cache, with a witnessed spend as the accepted intent.
#[test]
fn a_chain_with_witnessed_notes_conforms() {
    let (mut c, note_c, _) = Chain::alice_locked(10_000, 20_000);
    let (a, b) = (c.a(), c.b());
    let body = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let accepted = c.spend(&body, &[0, 1]);
    let rejected = c.spend(&body, &[0]);
    zyn_vm::conformance::assert_conforms(zyn_vm::conformance::Fixture { state: c.vm.clone(), accepted, rejected, sequence: vec![] });
}

#[test]
fn old_ops_keep_their_opaque_signing_rendering_on_the_live_chains_and_witness_ops_name_their_fields() {
    use sha2::{Digest, Sha256};
    let (mut c, note_c, _) = Chain::alice_locked(10_000, 20_000);
    let (a, b) = (c.a(), c.b());
    let back = c.out(a, ZEC, z(10));
    let spend = Op::Spend { spender: a, program: program::private_transfer(), inputs: vec![(note_c, [1; 32])], outputs: vec![back] };
    for op in [spend, Op::Seal] {
        let digest: [u8; 32] = Sha256::digest(ObjectVm::encode_intent(&op)).into();
        let want = zyn_vm::eip712::TypedData::new("OpaqueIntent").field("intent", zyn_vm::eip712::Value::Bytes32(digest));
        for chain in [26460, 212] {
            assert_eq!(ObjectVm::signed_typed_intent(chain, c.vm.epoch, &op).struct_hash(), want.struct_hash());
        }
    }
    let body = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let typed = ObjectVm::typed_intent(&c.spend(&body, &[0, 1]));
    assert!(typed.encode_type().starts_with("WitnessedSpend("), "{}", typed.encode_type());
    let mut moved = body.clone();
    moved.outputs[0].output.note.owner = c.c();
    assert_ne!(ObjectVm::typed_intent(&c.spend(&moved, &[0, 1])).struct_hash(), typed.struct_hash());
}

/// The offline check and the chain agree on every malformed body: what the
/// chain would refuse, a recipient refuses too (both call `check_shape`).
#[test]
fn the_offline_check_refuses_every_body_the_chain_refuses() {
    let (base_chain, note_c, note) = Chain::alice_locked(10_000, 20_000);
    let (a, b) = (base_chain.a(), base_chain.b());
    let mut cases: Vec<(&str, Box<dyn Fn(&mut Chain, &mut Body)>)> = vec![
        ("valid", Box::new(|_, _| {})),
        ("empty ciphertext", Box::new(|_, b| b.outputs[0].output.enc.ciphertext.clear())),
        ("long ciphertext", Box::new(|_, b| b.outputs[0].output.enc.ciphertext = vec![7; objectvm::MAX_NOTE_CIPHERTEXT + 1])),
        ("zero nonce", Box::new(|_, b| b.outputs[0].output.note.nonce = [0; 32])),
        ("zero amount", Box::new(|_, b| {
            b.outputs[1].output.note.amount = Fixed(b.outputs[1].output.note.amount.0 + b.outputs[0].output.note.amount.0);
            b.outputs[0].output.note.amount = Fixed(0);
        })),
        ("negative amount", Box::new(|_, b| {
            b.outputs[1].output.note.amount = Fixed(b.outputs[1].output.note.amount.0 + z(1).0 + b.outputs[0].output.note.amount.0);
            b.outputs[0].output.note.amount = Fixed(-z(1).0);
        })),
        ("duplicate output", Box::new(|_, b| {
            b.outputs[0].output.note.amount = z(5);
            b.outputs[1] = b.outputs[0].clone();
        })),
        ("zero output nullifier", Box::new(|_, b| b.outputs[1].nullifier = [0; 32])),
        ("repeated output nullifier", Box::new(|_, b| b.outputs[1].nullifier = b.outputs[0].nullifier)),
        ("output nullifier is an input's", Box::new(|_, b| b.outputs[1].nullifier = b.inputs[0].1)),
        ("two assets", Box::new(|_, b| b.outputs[1].output.note.asset = USD)),
        ("not conserved", Box::new(|_, b| b.outputs[1].output.note.amount = z(8))),
        ("repeated input", Box::new(|_, b| {
            let i = b.inputs[0];
            b.inputs.push(i);
        })),
        ("too many outputs", Box::new(|c, b| {
            let me = b.spender;
            b.outputs.truncate(1);
            b.outputs[0].output.note.amount = Fixed(z(10).0 - 16);
            for _ in 0..16 {
                let output = c.out(me, ZEC, Fixed(1));
                let cm = commitment(&output.note).unwrap();
                b.outputs.push(LockedOutput { output, nullifier: nullifier(&nk(&me), &cm) });
            }
        })),
    ];
    for (name, mutate) in cases.drain(..) {
        let (mut c, _, _) = Chain::alice_locked(10_000, 20_000);
        let mut body = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
        mutate(&mut c, &mut body);
        let proof = witness::prove_lock(&c.vm, &note_c).unwrap();
        let roots: Vec<Hash> = c.vm.witness.roots.iter().map(|(_, r)| *r).collect();
        let hop = c.hop(&c.alice, &body, &[0, 1], 10_000);
        let expected = Expected { note: body.outputs[0].output.note, nullifier: body.outputs[0].nullifier };
        let offline = witness::verify_package(CHAIN, &Package { proofs: vec![(proof, note)], hops: vec![hop] }, &roots, &expected, 0, 100, c.vm.limits.max_io);
        c.seq += 1;
        let on_chain = c.vm.apply(c.seq, &c.spend(&body, &[0, 1]));
        let chain_ok = !ObjectVm::rejected(&on_chain[0]);
        assert_eq!(offline.is_ok(), chain_ok, "{name}: offline {offline:?}, chain {on_chain:?}");
        assert_eq!(chain_ok, name == "valid", "{name}: {on_chain:?}");
    }
}

/// Every hop's frame must outlive the margin and run to its lock's expiry,
/// not only the last one: a chain fails whole if a middle hop has expired.
#[test]
fn a_chained_package_with_a_short_middle_frame_is_refused() {
    let (mut c, note_c, note) = Chain::alice_locked(10_000, 20_000);
    let (a, b, carol) = (c.a(), c.b(), c.c());
    let proof = witness::prove_lock(&c.vm, &note_c).unwrap();
    let roots: Vec<Hash> = c.vm.witness.roots.iter().map(|(_, r)| *r).collect();
    let first = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let bob_note = commitment(&first.outputs[0].output.note).unwrap();
    let second = c.body(b, &[bob_note], &[(carol, 1), (b, 2)]);
    let to_carol = Expected { note: second.outputs[0].output.note, nullifier: second.outputs[0].nullifier };
    let pkg = |c: &Chain, first_until: u64| Package {
        proofs: vec![(proof.clone(), note)],
        hops: vec![c.hop(&c.alice, &first, &[0, 1], first_until), c.hop(&c.bob, &second, &[1, 2], 10_000)],
    };
    let check = |p: &Package| witness::verify_package(CHAIN, p, &roots, &to_carol, 0, 100, 16);
    assert_eq!(check(&pkg(&c, 10_000)), Ok(()));
    assert_eq!(check(&pkg(&c, 50)), Err(Refusal::ExpiresTooSoon));
    assert_eq!(check(&pkg(&c, 5_000)), Err(Refusal::FrameTooShort));
    assert_eq!(check(&pkg(&c, witness::MAX_LOCK_EPOCHS + 1)), Err(Refusal::FrameTooLong));
    // And it is the middle hop's own frame the chain would refuse.
    c.seal_until(51);
    let late = pkg(&c, 50);
    let auth = Authorization { chain_id: CHAIN, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: late.hops[0].valid_until_epoch };
    assert!(auth.is_live(&c.vm).is_err());
}

fn request(c: &Chain, payer: &SigningKey, proofs: Vec<(witness::LockProof, Note)>, hops: Vec<Hop>, body: &Body) -> witness::CosignRequest {
    let msg = witness::request_message(CHAIN, &body.witness, &body.digest(CHAIN));
    let _ = c;
    witness::CosignRequest { chain_id: CHAIN, proofs, hops, body: body.clone(), key: payer.verifying_key().to_bytes(), signature: payer.sign(&msg).to_bytes() }
}

/// A witness records a nullifier only for a real, owner-signed spend of a
/// note locked to it, so a stranger cannot burn someone's nullifiers and
/// freeze their notes until expiry.
#[test]
fn a_witness_request_must_be_the_owners_signed_spend_of_a_note_locked_to_it() {
    let (mut c, note_c, note) = Chain::alice_locked(10_000, 20_000);
    let (a, b, carol) = (c.a(), c.b(), c.c());
    let proof = witness::prove_lock(&c.vm, &note_c).unwrap();
    let roots: Vec<Hash> = c.vm.witness.roots.iter().map(|(_, r)| *r).collect();
    let (keys, k) = c.set();
    let set = witness::WitnessSet { keys, threshold: k };
    let body = c.body(a, &[note_c], &[(b, 3), (a, 7)]);
    let check = |r: &witness::CosignRequest| witness::verify_request(r, &set, &roots, 0, 100, 16);

    let good = request(&c, &c.alice, vec![(proof.clone(), note)], vec![], &body);
    assert_eq!(check(&good), Ok((body.nullifiers(), body.digest(CHAIN))));
    let bytes = good.encode().unwrap();
    assert_eq!(witness::CosignRequest::decode(&bytes).as_ref(), Some(&good));
    for cut in 0..bytes.len() {
        assert!(witness::CosignRequest::decode(&bytes[..cut]).is_none(), "a {cut}-byte prefix decoded");
    }

    // Unsigned, or signed by a stranger, or by the owner over another body.
    let mut unsigned = good.clone();
    unsigned.signature = [0; 64];
    assert_eq!(check(&unsigned), Err(Refusal::BadSignature));
    let stranger = request(&c, &c.bob, vec![(proof.clone(), note)], vec![], &body);
    assert_eq!(check(&stranger), Err(Refusal::BadSignature));
    let mut swapped = good.clone();
    swapped.body = c.body(a, &[note_c], &[(carol, 3), (a, 7)]);
    assert_eq!(check(&swapped), Err(Refusal::BadSignature));
    // Without the lock proof, or under a root the witness does not hold.
    let bare = request(&c, &c.alice, vec![], vec![], &body);
    assert_eq!(check(&bare), Err(Refusal::UnprovenInput));
    assert_eq!(witness::verify_request(&good, &set, &[[3; 32]], 0, 100, 16), Err(Refusal::UnknownRoot));
    // Another witness set is not asked to vouch for this one's notes.
    let other = witness::WitnessSet { keys: vec![key(0x91).verifying_key().to_bytes()], threshold: 1 };
    assert_eq!(witness::verify_request(&good, &other, &roots, 0, 100, 16), Err(Refusal::WrongWitness));
    // A body the chain would refuse is not countersigned either.
    let mut bad = body.clone();
    bad.outputs[0].output.enc.ciphertext.clear();
    let bad = request(&c, &c.alice, vec![(proof.clone(), note)], vec![], &bad);
    assert!(matches!(check(&bad), Err(Refusal::Shape(_))));

    // A note received offline: the request carries the hop that made it.
    let hop = c.hop(&c.alice, &body, &[0, 1], 10_000);
    let bob_note = commitment(&body.outputs[0].output.note).unwrap();
    let onward = c.body(b, &[bob_note], &[(carol, 3)]);
    let chained = request(&c, &c.bob, vec![(proof.clone(), note)], vec![hop.clone()], &onward);
    assert_eq!(check(&chained).map(|(n, _)| n), Ok(onward.nullifiers()));
    let mut uncertified = hop;
    uncertified.cert.truncate(1);
    let chained = request(&c, &c.bob, vec![(proof, note)], vec![uncertified], &onward);
    assert!(matches!(check(&chained), Err(Refusal::BadCertificate(_))));
}
