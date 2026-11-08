//! The offline-payment witness (`zynzapd::witness`, `zyn-witness`).

use std::io::Write;

use ed25519_dalek::SigningKey;
use objectvm::witness::{self, Body, LockedOutput, WitnessSet};
use objectvm::{ingress, Limits, ObjectVm, Op, Output, Receipt};
use zynzapd::witness::{assemble, collect, hex, unhex, Request, Response, Store, Witness};
use zyn_vm::commit::Hash;
use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
use zyn_vm::object::{commitment, nullifier, Note};
use zyn_vm::spec::MicrochainVm;
use zyn_vm::{program, Fixed};

const CHAIN: u32 = 7;

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("zyn-witness-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn keys() -> Vec<SigningKey> {
    let mut v: Vec<SigningKey> = [0x71u8, 0x72, 0x73].iter().map(|t| SigningKey::from_bytes(&[*t; 32])).collect();
    v.sort_by_key(|k| k.verifying_key().to_bytes());
    v
}

fn set() -> WitnessSet {
    WitnessSet { keys: keys().iter().map(|k| k.verifying_key().to_bytes()).collect(), threshold: 2 }
}

fn witness(dir: &std::path::Path, i: usize) -> Witness {
    let store = Store::open(&dir.join(format!("w{i}.log"))).unwrap();
    Witness::new(CHAIN, set(), keys()[i].clone(), store).unwrap()
}

fn req(nullifiers: &[u8], digest: u8) -> Request {
    Request { chain_id: CHAIN, witness: set().id(), nullifiers: nullifiers.iter().map(|n| [*n; 32]).collect(), digest: [digest; 32] }
}

#[test]
fn a_witness_countersigns_a_nullifier_once_and_remembers_across_restarts() {
    let dir = tmp("once");
    let w = witness(&dir, 0);
    let Response::Signed(first) = w.countersign(&req(&[1], 9)) else { panic!() };
    // The same body again: the same signature, nothing new recorded.
    assert_eq!(w.countersign(&req(&[1], 9)), Response::Signed(first));
    // Another body for that nullifier: refused, naming it.
    assert_eq!(w.countersign(&req(&[1], 8)), Response::Conflict([1; 32]));
    // A request that mixes a fresh nullifier with a taken one records nothing.
    assert_eq!(w.countersign(&req(&[2, 1], 8)), Response::Conflict([1; 32]));
    drop(w);
    let w = witness(&dir, 0);
    assert_eq!(w.countersign(&req(&[1], 8)), Response::Conflict([1; 32]));
    assert!(matches!(w.countersign(&req(&[2], 8)), Response::Signed(_)), "2 was not recorded by the refused request");
    assert_eq!(std::fs::metadata(dir.join("w0.log")).unwrap().len(), 2 * 68);
}

#[test]
fn a_witness_refuses_another_chain_another_set_and_a_malformed_request() {
    let dir = tmp("refuse");
    let w = witness(&dir, 1);
    let mut r = req(&[1], 9);
    r.chain_id = 212;
    assert!(matches!(w.countersign(&r), Response::Refused(_)));
    let mut r = req(&[1], 9);
    r.witness = [3; 32];
    assert!(matches!(w.countersign(&r), Response::Refused(_)));
    assert!(matches!(w.countersign(&req(&[1, 1], 9)), Response::Refused(_)));
    let bytes = req(&[1, 2], 9).encode();
    for cut in 0..bytes.len() {
        assert!(Request::decode(&bytes[..cut]).is_none());
        assert!(Response::decode(&w.handle(&bytes[..cut])).is_some_and(|r| matches!(r, Response::Refused(_))));
    }
    let mut long = bytes.clone();
    long.push(0);
    assert!(Request::decode(&long).is_none());
    let mut huge = bytes[..8 + 36].to_vec();
    huge.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(Request::decode(&huge).is_none());
    for r in [Response::Signed(witness::Cosig { index: 2, signature: [5; 64] }), Response::Conflict([4; 32]), Response::Refused("no".into())] {
        let b = r.encode();
        assert_eq!(Response::decode(&b), Some(r));
        for cut in 0..b.len() {
            assert!(Response::decode(&b[..cut]).is_none());
        }
    }
    assert!(Witness::new(CHAIN, set(), SigningKey::from_bytes(&[0x99; 32]), Store::open(&dir.join("x.log")).unwrap()).is_err());
}

#[test]
fn a_torn_tail_is_cut_and_damage_before_good_records_stops_the_witness() {
    let dir = tmp("torn");
    {
        let w = witness(&dir, 0);
        assert!(matches!(w.countersign(&req(&[1], 9)), Response::Signed(_)));
        assert!(matches!(w.countersign(&req(&[2], 9)), Response::Signed(_)));
    }
    let path = dir.join("w0.log");
    // A crash mid-write: half a record, then zero-filled records.
    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(&[0u8; 68 * 2 + 30]).unwrap();
    drop(f);
    let w = witness(&dir, 0);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 2 * 68, "the torn tail is cut");
    assert_eq!(w.countersign(&req(&[1], 8)), Response::Conflict([1; 32]));
    assert!(matches!(w.countersign(&req(&[3], 9)), Response::Signed(_)));
    drop(w);
    // A flipped byte in the first record, with good ones after it.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[5] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    assert!(Store::open(&path).is_err());
}

/// Three phones, two of which must agree: a certificate from any two
/// applies on the chain; a phone that already signed another body stops a
/// second one even when the other two have never seen it.
#[test]
fn two_of_three_witness_daemons_certify_a_spend_the_vm_applies() {
    let dir = tmp("quorum");
    let ws: Vec<Witness> = (0..3).map(|i| witness(&dir, i)).collect();

    let mut vm = ObjectVm::genesis(CHAIN, Limits { max_io: 16 });
    let mut seq = 0;
    let mut apply = |vm: &mut ObjectVm, op: Op| {
        seq += 1;
        let r = vm.apply(seq, &op).remove(0);
        assert!(!ObjectVm::rejected(&r), "{r:?}");
        r
    };
    let enc = || seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([0x42; 32]), b"n").unwrap();
    let (op_acct, alice, bob) = ([0x0F; 32], [0xA1; 32], [0xB0; 32]);
    let credit = |vm: &ObjectVm, who, whole, t: u8| {
        let op = ingress::credit(vm, ZEC, Fixed::whole(whole), who, [t; 32], [t + 1; 32], StaticSecret::from([0x33; 32])).unwrap();
        (op, Note { asset: ZEC, amount: Fixed::whole(whole), owner: who, nonce: [t + 1; 32] })
    };
    const ZEC: [u8; 32] = [0x0e; 32];
    for who in [op_acct, alice] {
        apply(&mut vm, Op::Register { account: who, program: program::register_viewing_key(), viewing: viewing_public(&StaticSecret::from([who[0]; 32])) });
    }
    let (op, bond_note) = credit(&vm, op_acct, 20, 1);
    apply(&mut vm, op);
    let bc = commitment(&bond_note).unwrap();
    apply(&mut vm, Op::WitnessBond {
        operator: op_acct,
        program: witness::bond_program(),
        keys: set().keys,
        threshold: 2,
        asset: ZEC,
        amount: Fixed::whole(20),
        until_epoch: 20_000,
        inputs: vec![(bc, [0xB1; 32])],
        change: vec![],
    });
    let (op, note) = credit(&vm, alice, 10, 5);
    apply(&mut vm, op);
    let c = commitment(&note).unwrap();
    let n = nullifier(&[0xAA; 32], &c);
    apply(&mut vm, Op::Lock { owner: alice, program: witness::lock_program(), witness: set().id(), expires_at_epoch: 1_000, notes: vec![(c, n)] });

    let out = |owner, nonce: u8| {
        let o = Output { note: Note { asset: ZEC, amount: Fixed::whole(10), owner, nonce: [nonce; 32] }, enc: enc() };
        let cm = commitment(&o.note).unwrap();
        LockedOutput { output: o, nullifier: nullifier(&[nonce; 32], &cm) }
    };
    let body = Body { spender: alice, witness: set().id(), inputs: vec![(c, n)], outputs: vec![out(bob, 0x61)] };
    let r = Request { chain_id: CHAIN, witness: set().id(), nullifiers: body.nullifiers(), digest: body.digest(CHAIN) };

    // Phone 1 is away; 0 and 2 answer.
    let answers: Vec<Response> = [0, 2].iter().map(|i| ws[*i].countersign(&r)).collect();
    let cert = assemble(&set(), &r, &answers).unwrap();
    assert_eq!(cert.len(), 2);
    assert!(matches!(apply(&mut vm, Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert }), Receipt::WitnessSpent { .. }));

    // A second body for the same note: phone 2 refuses, so phones 1 and 2
    // cannot make a quorum, and 0 refuses too.
    let other = Body { outputs: vec![out([0xC0; 32], 0x62)], ..body.clone() };
    let r2 = Request { digest: other.digest(CHAIN), ..r.clone() };
    assert_eq!(ws[2].countersign(&r2), Response::Conflict(n));
    let answers: Vec<Response> = [1, 2].iter().map(|i| ws[*i].countersign(&r2)).collect();
    assert!(assemble(&set(), &r2, &answers).is_err());
    // One bad signature in the answers is skipped, not trusted.
    let forged = Response::Signed(witness::Cosig { index: 1, signature: [9; 64] });
    assert!(assemble(&set(), &r, &[forged, ws[0].countersign(&r)]).is_err());
}

#[test]
fn witness_daemons_answer_over_local_http_and_a_quorum_survives_one_down() {
    let dir = tmp("http");
    let mut peers = Vec::new();
    for i in 0..2 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        peers.push(format!("http://{}", l.local_addr().unwrap()));
        let w = witness(&dir, i);
        std::thread::spawn(move || zynzapd::witness::serve(l, &w));
    }
    // The third phone is off: nothing listens there.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://{}", dead.local_addr().unwrap());
    drop(dead);
    let all = vec![dead_url, peers[0].clone(), peers[1].clone()];
    let r = req(&[7], 3);
    let cert = collect(&set(), &r, &all).unwrap();
    assert_eq!(witness::quorum(&set(), &cert, &r.message()), Ok(()));
    // A second body for nullifier 7 gets no certificate.
    assert!(collect(&set(), &req(&[7], 4), &all).unwrap_err().contains("already countersigned"));
    let info: serde_json::Value = ureq::get(&format!("{}/witness", peers[0])).call().unwrap().into_json().unwrap();
    assert_eq!(info["witness"], hex(&set().id()));
    assert_eq!(info["threshold"], 2);
    let bad = ureq::post(&format!("{}/cosign", peers[0])).send_string("zz");
    assert!(bad.is_err(), "a body that is not hex is a 400");
}

/// The binary: keygen writes a private key file and refuses to overwrite it;
/// `serve` keeps what it signed through a kill and a restart.
#[test]
fn the_zyn_witness_binary_keeps_its_nullifiers_through_a_kill() {
    let bin = env!("CARGO_BIN_EXE_zyn-witness");
    let dir = tmp("bin");
    let key_file = dir.join("key");
    let out = std::process::Command::new(bin).arg("keygen").arg(&key_file).output().unwrap();
    assert!(out.status.success());
    let public = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert_eq!(public.len(), 64);
    let secret = std::fs::read_to_string(&key_file).unwrap();
    assert!(!String::from_utf8_lossy(&out.stderr).contains(secret.trim()) && !public.contains(secret.trim()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    assert!(!std::process::Command::new(bin).arg("keygen").arg(&key_file).status().unwrap().success());

    // A 1-of-1 witness made of this key.
    let keys = public.clone();
    let id = std::process::Command::new(bin).args(["id", "1", &keys]).output().unwrap();
    let id = String::from_utf8(id.stdout).unwrap();
    let witness_hex = id.lines().next().unwrap().trim_start_matches("witness").trim().to_string();
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let start = || {
        std::process::Command::new(bin)
            .arg("serve")
            .env("ZYN_WITNESS_CHAIN", CHAIN.to_string())
            .env("ZYN_WITNESS_KEYS", &keys)
            .env("ZYN_WITNESS_THRESHOLD", "1")
            .env("ZYN_WITNESS_KEY_FILE", &key_file)
            .env("ZYN_WITNESS_STATE", dir.join("state.log"))
            .env("ZYN_WITNESS_LISTEN", format!("127.0.0.1:{port}"))
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let w: Hash = unhex(&witness_hex).unwrap().try_into().unwrap();
    let ask = |digest: u8| -> Option<Response> {
        let r = Request { chain_id: CHAIN, witness: w, nullifiers: vec![[5; 32]], digest: [digest; 32] };
        for _ in 0..100 {
            if let Ok(resp) = ureq::post(&format!("http://127.0.0.1:{port}/cosign")).send_string(&hex(&r.encode())) {
                return Response::decode(&unhex(resp.into_string().unwrap().trim()).unwrap());
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        None
    };
    let mut p = start();
    assert!(matches!(ask(1), Some(Response::Signed(_))));
    p.kill().unwrap();
    p.wait().unwrap();
    let mut p = start();
    assert_eq!(ask(2), Some(Response::Conflict([5; 32])));
    p.kill().unwrap();
    p.wait().unwrap();
}
