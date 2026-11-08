//! The offline-payment witness (`zynzapd::witness`, `zyn-witness`).

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ed25519_dalek::{Signer, SigningKey};
use objectvm::witness::{self, Body, CosignRequest, LockProof, LockedOutput, WitnessSet};
use objectvm::{ingress, Limits, ObjectVm, Op, Output, Receipt};
use zyn_vm::commit::Hash;
use zyn_vm::note_enc::{seal, viewing_public, StaticSecret};
use zyn_vm::object::{commitment, nullifier, Note};
use zyn_vm::spec::MicrochainVm;
use zyn_vm::{program, Fixed};
use zynzapd::witness::{assemble, collect, hex, unhex, Response, Roots, ServeLimits, Store, Witness};

const CHAIN: u32 = 7;
const ZEC: [u8; 32] = [0x0e; 32];
const NK: [u8; 32] = [0xAA; 32];

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("zyn-witness-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn wkeys() -> Vec<SigningKey> {
    let mut v: Vec<SigningKey> = [0x71u8, 0x72, 0x73].iter().map(|t| SigningKey::from_bytes(&[*t; 32])).collect();
    v.sort_by_key(|k| k.verifying_key().to_bytes());
    v
}

fn set() -> WitnessSet {
    WitnessSet { keys: wkeys().iter().map(|k| k.verifying_key().to_bytes()).collect(), threshold: 2 }
}

fn account(k: &SigningKey) -> [u8; 32] {
    zyn_vm::auth::account_of(zyn_vm::auth::Scheme::Ed25519, k.verifying_key().as_bytes())
}

/// A chain with a bonded 2-of-3 witness and two of Alice's notes locked to
/// it, sealed at a snapshot.
struct Scene {
    vm: ObjectVm,
    seq: u64,
    alice: SigningKey,
    notes: Vec<(Hash, Note, LockProof)>,
    root: (u64, Hash),
}

impl Scene {
    fn new() -> Scene {
        let mut vm = ObjectVm::genesis(CHAIN, Limits { max_io: 16 });
        let mut seq = 0;
        let mut apply = |vm: &mut ObjectVm, op: Op| {
            seq += 1;
            let r = vm.apply(seq, &op).remove(0);
            assert!(!ObjectVm::rejected(&r), "{r:?}");
        };
        let alice = SigningKey::from_bytes(&[0xA1; 32]);
        let (op_acct, a) = ([0x0F; 32], account(&alice));
        for who in [op_acct, a] {
            apply(&mut vm, Op::Register { account: who, program: program::register_viewing_key(), viewing: viewing_public(&StaticSecret::from([who[0]; 32])) });
        }
        let credit = |vm: &ObjectVm, who, whole, t: u8| {
            let op = ingress::credit(vm, ZEC, Fixed::whole(whole), who, [t; 32], [t + 1; 32], StaticSecret::from([0x33; 32])).unwrap();
            (op, Note { asset: ZEC, amount: Fixed::whole(whole), owner: who, nonce: [t + 1; 32] })
        };
        let (op, bond) = credit(&vm, op_acct, 20, 1);
        apply(&mut vm, op);
        let bc = commitment(&bond).unwrap();
        apply(&mut vm, Op::WitnessBond {
            operator: op_acct, program: witness::bond_program(), keys: set().keys, threshold: 2, asset: ZEC,
            amount: Fixed::whole(20), until_epoch: 20_000, inputs: vec![(bc, [0xB1; 32])], change: vec![],
        });
        let mut locked = Vec::new();
        for (whole, t) in [(10, 5u8), (4, 7)] {
            let (op, note) = credit(&vm, a, whole, t);
            apply(&mut vm, op);
            locked.push((commitment(&note).unwrap(), note));
        }
        apply(&mut vm, Op::Lock { owner: a, program: witness::lock_program(), witness: set().id(), expires_at_epoch: 10_000, notes: locked.iter().map(|(c, _)| (*c, nullifier(&NK, c))).collect() });
        apply(&mut vm, Op::Seal);
        let notes = locked.into_iter().map(|(c, n)| (c, n, witness::prove_lock(&vm, &c).unwrap())).collect();
        let root = vm.witness.roots[0];
        Scene { vm, seq, alice, notes, root }
    }

    /// Alice spends note `i` whole to `to`.
    fn body(&self, i: usize, to: [u8; 32], nonce: u8) -> Body {
        let (c, note, _) = &self.notes[i];
        let enc = seal(&viewing_public(&StaticSecret::from([0x11; 32])), StaticSecret::from([nonce; 32]), b"n").unwrap();
        let out = Output { note: Note { asset: ZEC, amount: note.amount, owner: to, nonce: [nonce; 32] }, enc };
        let cm = commitment(&out.note).unwrap();
        Body { spender: note.owner, witness: set().id(), inputs: vec![(*c, nullifier(&NK, c))], outputs: vec![LockedOutput { output: out, nullifier: nullifier(&[nonce; 32], &cm) }] }
    }

    fn request_by(&self, signer: &SigningKey, i: usize, body: &Body) -> CosignRequest {
        let msg = witness::request_message(CHAIN, &body.witness, &body.digest(CHAIN));
        CosignRequest {
            chain_id: CHAIN,
            proofs: vec![(self.notes[i].2.clone(), self.notes[i].1)],
            hops: vec![],
            body: body.clone(),
            key: signer.verifying_key().to_bytes(),
            signature: signer.sign(&msg).to_bytes(),
        }
    }

    fn request(&self, i: usize, body: &Body) -> CosignRequest {
        self.request_by(&self.alice, i, body)
    }

    fn roots_file(&self, dir: &std::path::Path) -> std::path::PathBuf {
        self.roots_file_at(dir, self.vm.epoch, 0)
    }

    /// The roots file as ops/witness-roots.sh writes it: the chain at
    /// `epoch`, fetched `ago` seconds before now.
    fn roots_file_at(&self, dir: &std::path::Path, epoch: u64, ago: u64) -> std::path::PathBuf {
        let p = dir.join("roots");
        let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - ago;
        std::fs::write(&p, format!("now {epoch} {at}\n{} {}\n", self.root.0, hex(&self.root.1))).unwrap();
        p
    }

    fn witness(&self, dir: &std::path::Path, i: usize) -> Witness {
        let store = Store::open(&dir.join(format!("w{i}.log"))).unwrap();
        Witness::new(CHAIN, set(), wkeys()[i].clone(), store, Roots { file: Some(self.roots_file(dir)), fixed: vec![] }).unwrap()
    }
}

#[test]
fn a_witness_countersigns_a_nullifier_once_and_remembers_across_restarts() {
    let s = Scene::new();
    let dir = tmp("once");
    let w = s.witness(&dir, 0);
    let to_bob = s.body(0, [0xB0; 32], 0x61);
    let to_carol = s.body(0, [0xC0; 32], 0x62);
    let n = to_bob.inputs[0].1;
    let Response::Signed(first) = w.countersign(&s.request(0, &to_bob)) else { panic!() };
    // The same body again: the same signature, nothing new recorded.
    assert_eq!(w.countersign(&s.request(0, &to_bob)), Response::Signed(first));
    // Another body for that nullifier: refused, naming it.
    assert_eq!(w.countersign(&s.request(0, &to_carol)), Response::Conflict(n));
    drop(w);
    let w = s.witness(&dir, 0);
    assert_eq!(w.countersign(&s.request(0, &to_carol)), Response::Conflict(n));
    assert!(matches!(w.countersign(&s.request(1, &s.body(1, [0xB0; 32], 0x63))), Response::Signed(_)));
    assert_eq!(std::fs::metadata(dir.join("w0.log")).unwrap().len(), 2 * 68);
}

/// The griefing the check exists for: someone who has seen a published
/// nullifier asks the witness for it. Nothing is recorded, and the owner's
/// real request still succeeds.
#[test]
fn an_unsigned_foreign_or_unproven_request_records_nothing() {
    let s = Scene::new();
    let dir = tmp("refuse");
    let w = s.witness(&dir, 1);
    let body = s.body(0, [0xB0; 32], 0x61);
    let mallory = SigningKey::from_bytes(&[0x3A; 32]);
    let mut unsigned = s.request(0, &body);
    unsigned.signature = [0; 64];
    let mut elsewhere = s.request(0, &body);
    elsewhere.chain_id = 212;
    let mut bare = s.request(0, &body);
    bare.proofs.clear();
    let mut stale = s.request(0, &body);
    stale.proofs[0].0.root = [9; 32];
    let mut bad_shape = body.clone();
    bad_shape.outputs[0].nullifier = [0; 32];
    for (name, r) in [
        ("unsigned", unsigned),
        ("signed by a stranger", s.request_by(&mallory, 0, &body)),
        ("another chain", elsewhere),
        ("no lock proof", bare),
        ("a root the witness does not hold", stale),
        ("a body the chain refuses", s.request(0, &bad_shape)),
    ] {
        assert!(matches!(w.countersign(&r), Response::Refused(_)), "{name}");
        assert_eq!(w.recorded(), 0, "{name} recorded a nullifier");
    }
    // A witness holding no roots at all countersigns nothing.
    let lost = Witness::new(CHAIN, set(), wkeys()[2].clone(), Store::open(&dir.join("lost.log")).unwrap(), Roots::default()).unwrap();
    assert!(matches!(lost.countersign(&s.request(0, &body)), Response::Refused(_)));
    // Malformed bytes: refused, never a panic.
    let bytes = s.request(0, &body).encode().unwrap();
    for cut in 0..bytes.len() {
        assert!(matches!(Response::decode(&w.handle(&bytes[..cut])), Some(Response::Refused(_))));
    }
    assert_eq!(w.recorded(), 0);
    assert!(matches!(w.countersign(&s.request(0, &body)), Response::Signed(_)), "the owner is not locked out");
    for r in [Response::Signed(witness::Cosig { index: 2, signature: [5; 64] }), Response::Conflict([4; 32]), Response::Refused("no".into())] {
        let b = r.encode();
        assert_eq!(Response::decode(&b), Some(r));
        for cut in 0..b.len() {
            assert!(Response::decode(&b[..cut]).is_none());
        }
    }
    assert!(Witness::new(CHAIN, set(), SigningKey::from_bytes(&[0x99; 32]), Store::open(&dir.join("x.log")).unwrap(), Roots::default()).is_err());
}

#[test]
fn a_torn_tail_is_cut_and_damage_before_good_records_stops_the_witness() {
    let s = Scene::new();
    let dir = tmp("torn");
    {
        let w = s.witness(&dir, 0);
        assert!(matches!(w.countersign(&s.request(0, &s.body(0, [0xB0; 32], 0x61))), Response::Signed(_)));
        assert!(matches!(w.countersign(&s.request(1, &s.body(1, [0xB0; 32], 0x62))), Response::Signed(_)));
    }
    let path = dir.join("w0.log");
    // A crash mid-write: zero-filled records, then half a record.
    let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(&[0u8; 68 * 2 + 30]).unwrap();
    drop(f);
    let w = s.witness(&dir, 0);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 2 * 68, "the torn tail is cut");
    let other = s.body(0, [0xC0; 32], 0x64);
    assert_eq!(w.countersign(&s.request(0, &other)), Response::Conflict(other.inputs[0].1));
    drop(w);
    // A flipped byte in the first record, with a good one after it.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[5] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    assert!(Store::open(&path).is_err());
}

/// Three phones, two of which must agree: a certificate from any two
/// applies on the chain; a phone that already signed another body stops a
/// second one even when the third has never seen it.
#[test]
fn two_of_three_witness_daemons_certify_a_spend_the_vm_applies() {
    let mut s = Scene::new();
    let dir = tmp("quorum");
    let ws: Vec<Witness> = (0..3).map(|i| s.witness(&dir, i)).collect();
    let body = s.body(0, [0xB0; 32], 0x61);
    let req = s.request(0, &body);
    // Phone 1 is away; 0 and 2 answer.
    let answers: Vec<Response> = [0, 2].iter().map(|i| ws[*i].countersign(&req)).collect();
    let cert = assemble(&set(), &req, &answers).unwrap();
    assert_eq!(cert.len(), 2);
    s.seq += 1;
    let r = s.vm.apply(s.seq, &Op::WitnessedSpend { program: witness::spend_program(), body: body.clone(), cert });
    assert!(matches!(r[0], Receipt::WitnessSpent { .. }), "{r:?}");

    let other = s.body(0, [0xC0; 32], 0x62);
    let req2 = s.request(0, &other);
    let answers: Vec<Response> = [1, 2].iter().map(|i| ws[*i].countersign(&req2)).collect();
    assert!(assemble(&set(), &req2, &answers).is_err(), "phone 2 refuses, so 1 alone is no quorum");
    // A bad signature among the answers is skipped, not trusted.
    let forged = Response::Signed(witness::Cosig { index: 1, signature: [9; 64] });
    assert!(assemble(&set(), &req, &[forged, ws[0].countersign(&req)]).is_err());
}

fn start(s: &Scene, dir: &std::path::Path, i: usize, limits: ServeLimits) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let w = Arc::new(s.witness(dir, i));
    std::thread::spawn(move || zynzapd::witness::serve(l, w, limits));
    url
}

#[test]
fn witness_daemons_answer_over_local_http_and_a_quorum_survives_one_down() {
    let s = Scene::new();
    let dir = tmp("http");
    let limits = ServeLimits { origins: vec!["https://nap.example".into()], ..ServeLimits::default() };
    let peers: Vec<String> = (0..2).map(|i| start(&s, &dir, i, limits.clone())).collect();
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://{}", dead.local_addr().unwrap());
    drop(dead);
    let all = vec![dead_url, peers[0].clone(), peers[1].clone()];
    let body = s.body(0, [0xB0; 32], 0x61);
    let cert = collect(&set(), &s.request(0, &body), &all).unwrap();
    let msg = witness::cosign_message(CHAIN, &set().id(), &body.nullifiers(), &body.digest(CHAIN));
    assert_eq!(witness::quorum(&set(), &cert, &msg), Ok(()));
    assert!(collect(&set(), &s.request(0, &s.body(0, [0xC0; 32], 0x62)), &all).unwrap_err().contains("already countersigned"));

    let info: serde_json::Value = ureq::get(&format!("{}/witness", peers[0])).call().unwrap().into_json().unwrap();
    assert_eq!(info["witness"], hex(&set().id()));
    // A simple (preflight-free) content type is refused.
    let plain = ureq::post(&format!("{}/cosign", peers[0])).set("content-type", "text/plain").send_bytes(b"x");
    assert!(matches!(plain, Err(ureq::Error::Status(415, _))));
    // A page on an origin nobody allowed is refused, and nothing says `*`.
    let foreign = ureq::post(&format!("{}/cosign", peers[0])).set("origin", "https://evil.example").set("content-type", "application/octet-stream").send_bytes(b"x");
    assert!(matches!(foreign, Err(ureq::Error::Status(403, _))));
    let pre = ureq::request("OPTIONS", &format!("{}/cosign", peers[0])).set("origin", "https://nap.example").call().unwrap();
    assert_eq!(pre.header("access-control-allow-origin"), Some("https://nap.example"));
    let none = ureq::get(&format!("{}/witness", peers[0])).call().unwrap();
    assert_eq!(none.header("access-control-allow-origin"), None);
}

/// Slow clients: one that drips bytes is cut off at the deadline, several
/// cannot keep an honest request from being answered, and one address
/// cannot take more than its share of the workers.
#[test]
fn a_slow_client_is_cut_off_and_slow_clients_do_not_block_a_cosign() {
    let s = Scene::new();
    let dir = tmp("slow");
    let limits = ServeLimits { workers: 8, per_address: 7, deadline: Duration::from_millis(600), origins: vec![] };
    let url = start(&s, &dir, 0, limits);
    let addr = url.trim_start_matches("http://").to_string();

    // Five slow clients, each dripping a byte every 100 ms.
    let drippers: Vec<_> = (0..5)
        .map(|_| {
            let addr = addr.clone();
            std::thread::spawn(move || {
                let mut c = std::net::TcpStream::connect(&addr).unwrap();
                let began = Instant::now();
                for b in b"POST /cosign HTTP/1.1\r\nContent-Length: 999\r\n".iter().cycle() {
                    if c.write_all(&[*b]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    if began.elapsed() > Duration::from_secs(5) {
                        break;
                    }
                }
                let mut rest = Vec::new();
                let _ = c.read_to_end(&mut rest);
                began.elapsed()
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(150));
    // The honest cosign is answered at once, beside them.
    let began = Instant::now();
    let resp = ureq::post(&format!("{url}/cosign"))
        .set("content-type", "application/octet-stream")
        .send_bytes(&s.request(0, &s.body(0, [0xB0; 32], 0x61)).encode().unwrap())
        .unwrap();
    let mut b = Vec::new();
    resp.into_reader().read_to_end(&mut b).unwrap();
    assert!(matches!(Response::decode(&b), Some(Response::Signed(_))));
    assert!(began.elapsed() < Duration::from_millis(500), "an honest request waited {:?}", began.elapsed());
    for d in drippers {
        let held = d.join().unwrap();
        assert!(held < Duration::from_secs(3), "a slow client held a worker for {held:?}");
    }

    // One address, two workers: the third connection is closed unanswered.
    let url = start(&s, &dir, 1, ServeLimits { workers: 8, per_address: 2, deadline: Duration::from_secs(2), origins: vec![] });
    let addr = url.trim_start_matches("http://").to_string();
    let _hold: Vec<std::net::TcpStream> = (0..2).map(|_| std::net::TcpStream::connect(&addr).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(100));
    let mut third = std::net::TcpStream::connect(&addr).unwrap();
    third.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let _ = third.write_all(b"GET /witness HTTP/1.1\r\n\r\n");
    let mut got = Vec::new();
    let _ = third.read_to_end(&mut got);
    assert!(got.is_empty(), "the third connection from one address was served");
}

/// The binary: keygen writes a private key file and refuses to overwrite it;
/// `serve` keeps what it signed through a kill and a restart.
#[test]
fn the_zyn_witness_binary_keeps_its_nullifiers_through_a_kill() {
    let s = Scene::new();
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
    let id = std::process::Command::new(bin).args(["id", "2", &set().keys.iter().map(|k| hex(k)).collect::<Vec<_>>().join(",")]).output().unwrap();
    assert!(String::from_utf8(id.stdout).unwrap().contains(&hex(&set().id())));

    // Serve the scene's first witness key.
    let seed_file = dir.join("w0.key");
    std::fs::write(&seed_file, hex(&wkeys()[0].to_bytes())).unwrap();
    let roots = s.roots_file(&dir);
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let keys = set().keys.iter().map(|k| hex(k)).collect::<Vec<_>>().join(",");
    let spawn = || {
        std::process::Command::new(bin)
            .arg("serve")
            .env("ZYN_WITNESS_CHAIN", CHAIN.to_string())
            .env("ZYN_WITNESS_KEYS", &keys)
            .env("ZYN_WITNESS_THRESHOLD", "2")
            .env("ZYN_WITNESS_KEY_FILE", &seed_file)
            .env("ZYN_WITNESS_STATE", dir.join("state.log"))
            .env("ZYN_WITNESS_ROOTS", &roots)
            .env("ZYN_WITNESS_LISTEN", format!("127.0.0.1:{port}"))
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let ask = |r: &CosignRequest| -> Option<Response> {
        for _ in 0..100 {
            if let Ok(resp) = ureq::post(&format!("http://127.0.0.1:{port}/cosign")).set("content-type", "application/octet-stream").send_bytes(&r.encode().unwrap()) {
                let mut b = Vec::new();
                resp.into_reader().read_to_end(&mut b).unwrap();
                return Response::decode(&b);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    };
    let first = s.request(0, &s.body(0, [0xB0; 32], 0x61));
    let second = s.request(0, &s.body(0, [0xC0; 32], 0x62));
    let mut p = spawn();
    assert!(matches!(ask(&first), Some(Response::Signed(_))));
    p.kill().unwrap();
    p.wait().unwrap();
    let mut p = spawn();
    assert_eq!(ask(&second), Some(Response::Conflict(first.body.inputs[0].1)));
    p.kill().unwrap();
    p.wait().unwrap();
    let _ = unhex;
}

/// WAL-5: a witness judges expiry by the chain's epoch when its roots were
/// fetched plus its own clock since, counted at the fastest an epoch can seal
/// (a full batch seals early), not by the newest root (which lags a snapshot),
/// and refuses roots older than the margin covers at that rate.
#[test]
fn a_witness_counts_from_the_chains_epoch_at_fetch_at_the_fastest_rate() {
    let s = Scene::new();
    let dir = tmp("clock");
    let mut w = s.witness(&dir, 0);
    let body = s.body(0, [0xB0; 32], 0x61);
    let req = s.request(0, &body);
    // The lock ends at 10,000 and the margin is 100. Fetched just now with
    // the chain at 9,880: 20 epochs to spare, so it signs.
    assert_eq!(w.margin, 100);
    s.roots_file_at(&dir, 9_880, 0);
    let now = w.now(&[s.root]).unwrap();
    assert!((9_880..=9_881).contains(&now), "{now}");
    assert!(matches!(w.countersign(&req), Response::Signed(_)));
    // Fetched 50 s ago: at the nominal 10 s that is 5 epochs (9,885, still
    // fine), but full batches can seal an epoch a second, so the chain may
    // be at 9,930 and the lock inside the margin. Refused.
    let to_carol = s.body(1, [0xC0; 32], 0x62);
    s.roots_file_at(&dir, 9_880, 50);
    assert!(w.now(&[s.root]).unwrap() >= 9_930);
    assert!(matches!(w.countersign(&s.request(1, &to_carol)), Response::Refused(_)), "the fast-sealing case");
    // The chain had moved on past the newest root when fetched, though no
    // new snapshot was out: counted from the chain's epoch, not the root's.
    s.roots_file_at(&dir, 9_950, 0);
    assert!(matches!(w.countersign(&s.request(1, &to_carol)), Response::Refused(_)), "a lagging root as now");
    // Older than the margin at the fastest rate (100 s): refused whatever
    // the lock, as are a fetch "in the future" and a file with no epoch.
    s.roots_file_at(&dir, s.root.0, 150);
    let Response::Refused(why) = w.countersign(&s.request(1, &to_carol)) else { panic!("old roots countersigned") };
    assert!(why.contains("refresh"), "{why}");
    let future = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 3_600;
    std::fs::write(dir.join("roots"), format!("now {} {future}\n{} {}\n", s.root.0, s.root.0, hex(&s.root.1))).unwrap();
    assert!(matches!(w.countersign(&s.request(1, &to_carol)), Response::Refused(_)), "a clock behind the fetch");
    std::fs::write(dir.join("roots"), format!("{} {}\n", s.root.0, hex(&s.root.1))).unwrap();
    assert!(matches!(w.countersign(&s.request(1, &to_carol)), Response::Refused(_)), "no chain epoch");
    // A slower worst case or a longer limit, set by the operator, is theirs.
    w.min_epoch_ms = 10_000;
    s.roots_file_at(&dir, 9_880, 50);
    assert!(matches!(w.countersign(&s.request(1, &to_carol)), Response::Signed(_)));
    assert_eq!(w.recorded(), 2);
}

/// WAL-5: the default rate is the node's own seal floor, and the margin is
/// held to the epoch: a lock ending exactly at now + margin signs, one epoch
/// less refuses.
#[test]
fn a_witness_refuses_at_the_boundary_of_the_floor() {
    let s = Scene::new();
    let dir = tmp("boundary");
    let w = s.witness(&dir, 0);
    assert_eq!(w.min_epoch_ms, zynzapd::epoch_floor::min_epoch_ms(CHAIN));
    assert_eq!(zynzapd::epoch_floor::min_epoch_ms(CHAIN), (zynzapd::epoch_floor::min_epoch_secs(CHAIN) - 1) * 1000);
    // Fetched now, the chain at E: "now" is E + 1 (the second under way).
    // The lock ends at 10,000 and the margin is 100.
    s.roots_file_at(&dir, 9_900, 0);
    assert!(matches!(w.countersign(&s.request(0, &s.body(0, [0xB0; 32], 0x61))), Response::Refused(_)), "one epoch inside the margin");
    let secs = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    for _ in 0..3 {
        let before = secs();
        s.roots_file_at(&dir, 9_899, 0);
        let r = w.countersign(&s.request(0, &s.body(0, [0xB0; 32], 0x61)));
        if secs() != before {
            continue; // a second ticked over: "now" moved on; try again
        }
        assert!(matches!(r, Response::Signed(_)), "exactly at the margin: {r:?}");
        return;
    }
    panic!("the clock ticked over on every try");
}

