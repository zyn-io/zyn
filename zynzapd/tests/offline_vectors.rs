//! The offline-payment fixture Nap is held to (`apps/nap-web/tests/offline-vectors.json`).
//!
//! Built here from the VM and the witness, so a drift on either side fails
//! one of the two test suites. `ZYN_WRITE_VECTORS=<path>` writes it.
//! The keys are test keys, made from repeated bytes.

use curve25519_dalek::constants::ED25519_BASEPOINT_POINT as B;
use curve25519_dalek::edwards::CompressedEdwardsY;
use curve25519_dalek::scalar::Scalar;
use ed25519_dalek::{Signer, SigningKey};
use sha2::{Digest, Sha512};
use objectvm::witness::{self, Body, Cosig, Expected, Hop, LockedOutput, Package};
use objectvm::{ingress, Limits, ObjectVm, Op, Output};
use serde_json::json;
use zyn_vm::auth::{account_of, signing_payload, Authorization, Scheme};
use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
use zyn_vm::object::{commitment, nullifier, Note};
use zyn_vm::spec::MicrochainVm;
use zyn_vm::verify::{authorize_intent, encode_authorized, Credential};
use zyn_vm::{program, Fixed};
use zynzapd::witness::{hex, lock_proof_json};

const CHAIN: u32 = 7;
const ZEC: [u8; 32] = [0x0e; 32];

fn account(k: &SigningKey) -> [u8; 32] {
    account_of(Scheme::Ed25519, k.verifying_key().as_bytes())
}

fn note_json(n: &Note) -> serde_json::Value {
    json!({ "asset": hex(&n.asset), "amount": n.amount.0.to_string(), "owner": hex(&n.owner), "nonce": hex(&n.nonce) })
}

/// A signature by `key` over `msg` that a cofactored (ZIP-215) check accepts
/// and the chain's `verify_strict` refuses: R carries the order-2 point, or
/// R is a non-canonical encoding of the identity with s = k·a (WAL-1).
fn lenient_only(key: &SigningKey, msg: &[u8], torsion: bool) -> [u8; 64] {
    let a = key.to_scalar();
    let pk = key.verifying_key().to_bytes();
    let r = Scalar::from_bytes_mod_order([0x5d; 32]);
    let rb: [u8; 32] = if torsion {
        let t2 = CompressedEdwardsY([0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]).decompress().unwrap();
        (r * B + t2).compress().to_bytes()
    } else {
        // The identity with y = p + 1.
        let mut b = [0xff; 32];
        b[0] = 0xee;
        b[31] = 0x7f;
        b
    };
    let h: [u8; 64] = Sha512::new().chain_update(rb).chain_update(pk).chain_update(msg).finalize().into();
    let k = Scalar::from_bytes_mod_order_wide(&h);
    let s = if torsion { r + k * a } else { k * a };
    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&rb);
    sig[32..].copy_from_slice(s.as_bytes());
    sig
}

/// `frame` with its one Ed25519 signature replaced.
fn with_signature(frame: &[u8], sig: &[u8; 64]) -> Vec<u8> {
    let mut f = frame.to_vec();
    f[87..151].copy_from_slice(sig);
    f
}

fn vectors() -> serde_json::Value {
    let mut vm = ObjectVm::genesis(CHAIN, Limits { max_io: 16 });
    let mut seq = 0;
    let mut apply = |vm: &mut ObjectVm, op: &Op| {
        seq += 1;
        let r = vm.apply(seq, op);
        assert!(!r.iter().any(ObjectVm::rejected), "{r:?}");
    };
    let payer = SigningKey::from_bytes(&[0xA1; 32]);
    let operator = SigningKey::from_bytes(&[0x0F; 32]);
    let (alice, bob, op_acct) = (account(&payer), [0xB0; 32], account(&operator));
    let nk_alice = [0xAA; 32];
    let nk_bob = [0xBB; 32];
    let view_bob = StaticSecret::from([0xB1; 32]);
    let mut wkeys: Vec<SigningKey> = [0x71u8, 0x72, 0x73].iter().map(|t| SigningKey::from_bytes(&[*t; 32])).collect();
    wkeys.sort_by_key(|k| k.verifying_key().to_bytes());
    let keys: Vec<[u8; 32]> = wkeys.iter().map(|k| k.verifying_key().to_bytes()).collect();
    let w = witness::set_id(&keys, 2);

    for (who, v) in [(op_acct, 0x01u8), (alice, 0x02), (bob, 0xB1)] {
        apply(&mut vm, &Op::Register { account: who, program: program::register_viewing_key(), viewing: viewing_public(&StaticSecret::from([v; 32])) });
    }
    let credit = |vm: &ObjectVm, who, whole, t: u8| {
        let op = ingress::credit(vm, ZEC, Fixed::whole(whole), who, [t; 32], [t + 1; 32], StaticSecret::from([0x33; 32])).unwrap();
        (op, Note { asset: ZEC, amount: Fixed::whole(whole), owner: who, nonce: [t + 1; 32] })
    };
    let (op, bond_note) = credit(&vm, op_acct, 20, 1);
    apply(&mut vm, &op);
    let bc = commitment(&bond_note).unwrap();
    apply(&mut vm, &Op::WitnessBond {
        operator: op_acct, program: witness::bond_program(), keys: keys.clone(), threshold: 2, asset: ZEC,
        amount: Fixed::whole(20), until_epoch: 20_000, inputs: vec![(bc, [0x0B; 32])], change: vec![],
    });
    let (op, note) = credit(&vm, alice, 10, 5);
    apply(&mut vm, &op);
    let c = commitment(&note).unwrap();
    let n = nullifier(&nk_alice, &c);
    // A second locked note, so the lock proof has a path to follow.
    let (op, other) = credit(&vm, alice, 2, 9);
    apply(&mut vm, &op);
    let oc = commitment(&other).unwrap();
    let lock = Op::Lock { owner: alice, program: witness::lock_program(), witness: w, expires_at_epoch: 10_000, notes: vec![(c, n), (oc, nullifier(&nk_alice, &oc))] };
    apply(&mut vm, &lock);
    apply(&mut vm, &Op::Seal);
    let proof = witness::prove_lock(&vm, &c).unwrap();

    // Bob asks for 3; Alice keeps 7.
    let mk = |owner, whole, nonce: u8, to: &StaticSecret, nk: &[u8; 32]| {
        let note = Note { asset: ZEC, amount: Fixed::whole(whole), owner, nonce: [nonce; 32] };
        let enc = seal(&viewing_public(to), StaticSecret::from([nonce ^ 0x5A; 32]), &{
            let mut b = Vec::new();
            b.extend_from_slice(&note.asset);
            b.extend_from_slice(&note.amount.0.to_be_bytes());
            b.extend_from_slice(&note.nonce);
            b
        })
        .unwrap();
        let cm = commitment(&note).unwrap();
        LockedOutput { output: Output { note, enc }, nullifier: nullifier(nk, &cm) }
    };
    let to_bob = mk(bob, 3, 0x61, &view_bob, &nk_bob);
    let back = mk(alice, 7, 0x62, &StaticSecret::from([0x02; 32]), &nk_alice);
    let body = Body { spender: alice, witness: w, inputs: vec![(c, n)], outputs: vec![to_bob.clone(), back] };
    let digest = body.digest(CHAIN);
    let msg = witness::cosign_message(CHAIN, &w, &body.nullifiers(), &digest);
    let cert: Vec<Cosig> = [0usize, 2].iter().map(|i| Cosig { index: *i as u8, signature: wkeys[*i].sign(&msg).to_bytes() }).collect();
    let intent = Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert: cert.clone() };
    let valid_until = 10_000;
    let auth = Authorization { chain_id: CHAIN, vm_id: zyn_vm::zvm::vm_id::<ObjectVm>(), valid_until_epoch: valid_until };
    let sig = payer.sign(&signing_payload::<ObjectVm>(&auth, &intent));
    let cred = Credential::Ed25519 { key: payer.verifying_key().to_bytes(), signature: sig.to_bytes() };
    let frame = encode_authorized::<ObjectVm>(&authorize_intent::<ObjectVm>(&[cred.clone()], &auth, intent.clone(), &vm).unwrap());
    let roots: Vec<[u8; 32]> = vm.witness.roots.iter().map(|(_, r)| *r).collect();
    let expected = Expected { note: to_bob.output.note, nullifier: to_bob.nullifier };
    let pkg = Package { proofs: vec![(proof.clone(), note)], hops: vec![Hop { body: body.clone(), cert: cert.clone(), valid_until_epoch: valid_until, credential: cred }] };
    assert_eq!(witness::verify_package(CHAIN, &pkg, &roots, &expected, vm.epoch, 100, 16), Ok(()));

    let mut body_bytes = zyn_vm::commit::Encoder::new();
    body.encode(&mut body_bytes);
    // What Alice sends the witness: the proof, the body, and her signature
    // over the request message.
    let req_msg = witness::request_message(CHAIN, &w, &digest);
    let req = witness::CosignRequest {
        chain_id: CHAIN,
        proofs: vec![(proof.clone(), note)],
        hops: vec![],
        body: body.clone(),
        key: payer.verifying_key().to_bytes(),
        signature: payer.sign(&req_msg).to_bytes(),
    };
    assert_eq!(witness::verify_request(&req, &witness::WitnessSet { keys: keys.clone(), threshold: 2 }, &roots, vm.epoch, 100, 16).map(|(_, d)| d), Ok(digest));
    let unlock = Op::Unlock { owner: alice, program: witness::lock_program(), notes: vec![c] };

    // Frames a lenient check would take and the chain refuses (WAL-1): the
    // payer's signature with a torsioned R, and with a non-canonical R.
    let payload = signing_payload::<ObjectVm>(&auth, &intent);
    let refused: Vec<(&str, Vec<u8>)> = [("torsioned R", true), ("non-canonical R", false)]
        .iter()
        .map(|(name, torsion)| {
            let bad = lenient_only(&payer, &payload, *torsion);
            assert!(payer.verifying_key().verify_strict(&payload, &ed25519_dalek::Signature::from_bytes(&bad)).is_err());
            let f = with_signature(&frame, &bad);
            assert!(
                matches!(zyn_vm::verify::decode_authorized::<ObjectVm>(&f, &vm), Err(_)),
                "the chain takes the {name} frame"
            );
            let hop = Hop { body: body.clone(), cert: cert.clone(), valid_until_epoch: valid_until, credential: Credential::Ed25519 { key: payer.verifying_key().to_bytes(), signature: bad } };
            let pkg = Package { proofs: vec![(proof.clone(), note)], hops: vec![hop] };
            assert!(witness::verify_package(CHAIN, &pkg, &roots, &expected, vm.epoch, 100, 16).is_err(), "the {name} package passes");
            (*name, f)
        })
        .collect();
    assert!(zyn_vm::verify::decode_authorized::<ObjectVm>(&frame, &vm).is_ok());
    json!({
        "about": "Offline payments (witnessed notes). Built by zynzapd/tests/offline_vectors.rs; test keys only.",
        "chain": CHAIN,
        "vm_id": hex(&zyn_vm::zvm::vm_id::<ObjectVm>()),
        "epoch": vm.epoch,
        "programs": {
            "bond": hex(&witness::bond_program().0),
            "lock": hex(&witness::lock_program().0),
            "spend": hex(&witness::spend_program().0),
            "claim": hex(&witness::claim_program().0),
        },
        "witness": { "keys": keys.iter().map(|k| hex(k)).collect::<Vec<_>>(), "threshold": 2, "id": hex(&w), "seeds": [hex(&[0x71; 32]), hex(&[0x72; 32]), hex(&[0x73; 32])] },
        "payer": { "seed": hex(&[0xA1; 32]), "account": hex(&alice), "nullifier_key": hex(&nk_alice) },
        "recipient": { "account": hex(&bob), "nullifier_key": hex(&nk_bob), "viewing_secret": hex(&[0xB1; 32]) },
        "note": note_json(&note),
        "commitment": hex(&c),
        "nullifier": hex(&n),
        "lock_intent": hex(&ObjectVm::encode_intent(&lock)),
        "unlock_intent": hex(&ObjectVm::encode_intent(&unlock)),
        "proof": lock_proof_json(&proof),
        "roots": roots.iter().map(|r| hex(r)).collect::<Vec<_>>(),
        "body": {
            "spender": hex(&alice),
            "witness": hex(&w),
            "inputs": [[hex(&c), hex(&n)]],
            "outputs": body.outputs.iter().map(|o| json!({
                "note": note_json(&o.output.note),
                "epk": hex(&o.output.enc.epk),
                "ciphertext": hex(&o.output.enc.ciphertext),
                "nullifier": hex(&o.nullifier),
            })).collect::<Vec<_>>(),
        },
        "body_bytes": hex(body_bytes.finish()),
        "digest": hex(&digest),
        "cosign_message": hex(&msg),
        "cert": cert.iter().map(|c| json!({ "index": c.index, "signature": hex(&c.signature) })).collect::<Vec<_>>(),
        "intent": hex(&ObjectVm::encode_intent(&intent)),
        "valid_until": valid_until,
        "frame": hex(&frame),
        "refused_frames": refused.iter().map(|(name, f)| json!({ "name": name, "frame": hex(f) })).collect::<Vec<_>>(),
        "expected": { "note": note_json(&expected.note), "nullifier": hex(&expected.nullifier) },
        "request_message": hex(&req_msg),
        "request": hex(&req.encode().unwrap()),
        "margin": 100,
        "max_io": 16,
        "min_epoch_ms": { "7": zynzapd::epoch_floor::min_epoch_ms(CHAIN), "212": zynzapd::epoch_floor::min_epoch_ms(212), "26460": zynzapd::epoch_floor::min_epoch_ms(26460) },
    })
}

#[test]
fn the_offline_vectors_nap_is_held_to_are_what_the_vm_builds() {
    let v = serde_json::to_string_pretty(&vectors()).unwrap() + "\n";
    if let Ok(path) = std::env::var("ZYN_WRITE_VECTORS") {
        std::fs::write(&path, &v).unwrap();
    }
    let pinned = include_str!("data/offline-vectors.json");
    assert_eq!(v, pinned, "the VM no longer builds the pinned offline vectors; regenerate with ZYN_WRITE_VECTORS and copy to Nap");
}
