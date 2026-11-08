//! S13 renderings, written by Rust for the SDK and Nap to be held to.
//!
//! `packages/zyn-sdk/test/fixtures/typed-vectors.json` carries, for one intent
//! of every op the SDK builds (`ts-ops.json`) and every witness op Nap signs:
//! the encoded intent, `ObjectVm::typed_intent` as JSON, its EIP-712
//! `encodeType` and struct hash, and the full EIP-712 digest a wallet signs on
//! a chain with the typed rendering (7) and on 212 before activation. The SDK
//! and Nap decode the bytes themselves and must reproduce every one. Nap keeps
//! a copy at `apps/nap-web/tests/typed-vectors.json`.
//!
//! `ZYN_SDK_REGEN=1 cargo test -p zynzapd --test typed_vectors` rewrites it;
//! otherwise a drift fails.

use objectvm::{witness, ObjectVm, Op, Output};
use serde_json::{json, Value};
use zyn_vm::auth::{eip712_digest_at, Authorization};
use zyn_vm::eip712::{TypedData, Value as Tv};
use zyn_vm::note_enc::EncryptedNote;
use zyn_vm::object::Note;
use zyn_vm::program;
use zyn_vm::read::Decoder;
use zyn_vm::spec::MicrochainVm;
use zyn_vm::Fixed;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap()).collect()
}

fn fixtures() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../packages/zyn-sdk/test/fixtures")
}

/// One value as JSON: scalars as strings (decimal for integers, lowercase hex
/// for bytes), a struct as its fields, an array as its items.
pub fn value(v: &Tv) -> Value {
    let word_u = |w: &[u8; 32]| {
        assert!(w[..16].iter().all(|b| *b == 0), "a uint256 over 128 bits");
        u128::from_be_bytes(w[16..].try_into().unwrap()).to_string()
    };
    let word_i = |w: &[u8; 32]| {
        let fill = if w[16] & 0x80 != 0 { 0xFF } else { 0 };
        assert!(w[..16].iter().all(|b| *b == fill), "an int256 over 128 bits");
        i128::from_be_bytes(w[16..].try_into().unwrap()).to_string()
    };
    let inner = match v {
        Tv::Uint256(w) => json!(word_u(w)),
        Tv::Int256(w) => json!(word_i(w)),
        Tv::Bytes32(w) => json!(hex(w)),
        Tv::Address(a) => json!(hex(a)),
        Tv::Bool(b) => json!(b),
        Tv::String(s) => json!(s),
        Tv::Bytes(b) => json!(hex(b)),
        Tv::Struct(t) => fields(t),
        Tv::Array { items, .. } => Value::Array(items.iter().map(value).collect()),
        Tv::StructArray { items, .. } => Value::Array(items.iter().map(|t| json!({ "type": t.name, "value": fields(t) })).collect()),
    };
    json!({ "type": v.sol_type(), "value": inner })
}

fn fields(t: &TypedData) -> Value {
    Value::Array(t.fields.iter().map(|(n, v)| {
        let mut o = value(v);
        o.as_object_mut().unwrap().insert("name".into(), json!(n));
        o
    }).collect())
}

fn out(n: u8) -> Output {
    Output {
        note: Note { asset: [n; 32], amount: Fixed(n as i128 * 1_000_000_000_000_000_001), owner: [n + 1; 32], nonce: [n + 2; 32] },
        enc: EncryptedNote { epk: [n + 3; 32], ciphertext: vec![n; 5] },
    }
}

/// The witness ops, which the SDK does not build and Nap does.
fn witness_ops() -> Vec<(&'static str, Op)> {
    let body = witness::Body {
        spender: [0xA1; 32],
        witness: [0x57; 32],
        inputs: vec![([0xC1; 32], [0xD1; 32])],
        outputs: vec![witness::LockedOutput { output: out(0x40), nullifier: [0xD9; 32] }, witness::LockedOutput { output: out(0x50), nullifier: [0xDA; 32] }],
    };
    let cert = vec![witness::Cosig { index: 0, signature: [0x11; 64] }, witness::Cosig { index: 2, signature: [0x22; 64] }];
    let p = program::private_transfer();
    vec![
        ("WitnessBond", Op::WitnessBond { operator: [0xA1; 32], program: p, keys: vec![[3; 32], [4; 32], [5; 32]], threshold: 2, asset: [0x0e; 32], amount: Fixed::whole(50), until_epoch: 400_000, inputs: vec![([0xC1; 32], [0xD1; 32])], change: vec![out(0x60)] }),
        ("ReleaseBond", Op::ReleaseBond { operator: [0xA1; 32], program: p, witness: [0x57; 32], payout: out(0x60) }),
        ("Lock", Op::Lock { owner: [0xA1; 32], program: p, witness: [0x57; 32], expires_at_epoch: 9_000, notes: vec![([0xC1; 32], [0xD1; 32]), ([0xC2; 32], [0xD2; 32])] }),
        ("Unlock", Op::Unlock { owner: [0xA1; 32], program: p, notes: vec![[0xC1; 32]] }),
        ("WitnessedSpend", Op::WitnessedSpend { program: p, body: body.clone(), cert: cert.clone() }),
        ("CloseBond", Op::CloseBond { closer: [0xA3; 32], program: p, witness: [0x74; 32] }),
        ("ClaimEquivocation", Op::ClaimEquivocation { claimant: [0xA2; 32], program: p, body, cert, payout: out(0x70), deposit_inputs: vec![([0x71; 32], [0x72; 32])], deposit_change: vec![out(0x73)] }),
        // A proposal with no payment, and the route's other hop shapes are in ts-ops.
        ("Propose", Op::Propose { proposer: [0xA1; 32], program: program::dao(), collection: [0xC0; 32], item: [0xC3; 32], text: [0x7e; 32], pay: None }),
    ]
}

fn vectors() -> Value {
    let text = std::fs::read_to_string(fixtures().join("ts-ops.json")).expect("the SDK's tests write ts-ops.json");
    let cases: Vec<Value> = serde_json::from_str(&text).unwrap();
    let mut ops: Vec<(String, Op)> = cases
        .iter()
        .map(|c| {
            let bytes = unhex(c["hex"].as_str().unwrap());
            let op = ObjectVm::decode_intent(&mut Decoder::new(&bytes)).unwrap();
            (c["op"].as_str().unwrap().to_string(), op)
        })
        .collect();
    ops.extend(witness_ops().into_iter().map(|(n, o)| (n.to_string(), o)));
    let vm_id = zyn_vm::zvm::vm_id::<ObjectVm>();
    let out: Vec<Value> = ops
        .iter()
        .map(|(name, op)| {
            let td = ObjectVm::typed_intent(op);
            assert_eq!(&td.name, name);
            let on = |chain| {
                let auth = Authorization { chain_id: chain, vm_id, valid_until_epoch: 1000 };
                hex(&eip712_digest_at::<ObjectVm>(&auth, 5, op))
            };
            json!({
                "op": name,
                "hex": hex(&ObjectVm::encode_intent(op)),
                "typed": { "type": td.name, "fields": fields(&td) },
                "encodeType": td.encode_type(),
                "structHash": hex(&td.struct_hash()),
                "eip712": { "validUntilEpoch": 1000, "epoch": 5, "chain7": on(7), "chain212": on(212) },
            })
        })
        .collect();
    json!({
        "vmId": hex(&vm_id),
        "decimals": objectvm::typed::FIXED_DECIMALS,
        "vectors": out,
    })
}

#[test]
fn the_typed_vectors_are_what_the_sdk_and_nap_are_held_to() {
    let path = fixtures().join("typed-vectors.json");
    let now = serde_json::to_string_pretty(&vectors()).unwrap() + "\n";
    if std::env::var("ZYN_SDK_REGEN").as_deref() == Ok("1") || !path.exists() {
        std::fs::write(&path, &now).unwrap();
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), now, "typed-vectors.json drifted from Rust; if intended, ZYN_SDK_REGEN=1, then update the SDK and copy it to Nap");
}
