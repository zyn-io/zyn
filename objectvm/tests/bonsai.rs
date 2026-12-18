//! Bonsai (ZIP 274), the post-quantum account scheme. A Bonsai key owns a Zyn
//! account like any other key: on a chain that has turned it on, an intent it
//! signed is authorised for that account, survives the journal's encoding,
//! and is re-checked when replayed. On mainnet 26460 and testnet 212 it is
//! refused until their activation constant names an epoch.

use objectvm::{Limits, ObjectVm, Op, Output};
use zpq_blake2_160::{KeyMode, SigningKey};
use zyn_vm::auth::{account_of, signed_bytes_at, Authorization, Scheme, Signed, BONSAI_CONTEXT};
use zyn_vm::note_enc::EncryptedNote;
use zyn_vm::object::Note;
use zyn_vm::program;
use zyn_vm::spec::MicrochainVm;
use zyn_vm::verify::{authorize_intent, decode_authorized, encode_authorized, Credential, VerifyError};
use zyn_vm::Fixed;

const USD: [u8; 32] = [1; 32];
const DEVNET: u32 = 7;

fn key() -> (SigningKey, [u8; 40]) {
    let mut secret = [0x5a; 40];
    let k = SigningKey::from_seed(KeyMode::Regular, &mut secret, [0x33; 20]);
    let pk = k.public_key();
    (k, pk)
}

fn op(account: [u8; 32]) -> Op {
    Op::Spend {
        spender: account,
        program: program::private_transfer(),
        inputs: vec![([0x44; 32], [0x61; 32])],
        outputs: vec![Output {
            note: Note { asset: USD, amount: Fixed::whole(1), owner: [9; 32], nonce: [2; 32] },
            enc: EncryptedNote { epk: [1; 32], ciphertext: vec![1, 2, 3] },
        }],
    }
}

fn signed(k: &SigningKey, pk: [u8; 40], auth: &Authorization, epoch: u64, op: &Op) -> Credential {
    let Signed::Message(msg) = signed_bytes_at::<ObjectVm>(Scheme::Bonsai, auth, epoch, op) else {
        panic!("Bonsai signs the payload itself");
    };
    let signature = k.sign(&msg, BONSAI_CONTEXT).unwrap().to_vec();
    Credential::Bonsai { key: pk, signature }
}

#[test]
fn a_bonsai_key_signs_for_its_account_on_a_chain_that_accepts_it() {
    let (k, pk) = key();
    let account = account_of(Scheme::Bonsai, &pk);
    let vm = ObjectVm::genesis(DEVNET, Limits { max_io: 16 });
    let auth = Authorization::for_vm::<ObjectVm>(DEVNET, vm.epoch, 10);
    let op = op(account);
    let cred = signed(&k, pk, &auth, vm.epoch, &op);

    let a = authorize_intent::<ObjectVm>(&[cred], &auth, op.clone(), &vm).expect("authorised");
    // The journal's bytes carry the whole signature, and replaying them
    // checks it again.
    let bytes = encode_authorized::<ObjectVm>(&a);
    assert!(bytes.len() > zyn_vm::auth::BONSAI_SIGNATURE_BYTES);
    let back = decode_authorized::<ObjectVm>(&bytes, &vm).expect("replays");
    assert_eq!(encode_authorized::<ObjectVm>(&back), bytes);
}

#[test]
fn the_live_chains_refuse_it_until_activation() {
    assert_eq!(objectvm::bonsai_from(26460), u64::MAX);
    assert_eq!(objectvm::bonsai_from(212), 359_200, "testnet from epoch 359,200 (§200.9)");
    assert_eq!(objectvm::bonsai_from(DEVNET), 0);
    assert_eq!(objectvm::bonsai_from(11), u64::MAX, "an unnamed chain keeps it off");

    let (k, pk) = key();
    let account = account_of(Scheme::Bonsai, &pk);
    for chain in [26460, 212] {
        let vm = ObjectVm::genesis(chain, Limits { max_io: 16 });
        let auth = Authorization::for_vm::<ObjectVm>(chain, vm.epoch, 10);
        let op = op(account);
        let cred = signed(&k, pk, &auth, vm.epoch, &op);
        assert_eq!(
            authorize_intent::<ObjectVm>(&[cred], &auth, op, &vm).err(),
            Some(VerifyError::SchemeNotActive),
            "chain {chain}"
        );
        assert!(ObjectVm::accepts_scheme(chain, u64::MAX - 1, Scheme::Ed25519));
    }
    assert!(!ObjectVm::accepts_scheme(26460, u64::MAX - 1, Scheme::Bonsai));
    assert!(!ObjectVm::accepts_scheme(212, 359_199, Scheme::Bonsai));
    assert!(ObjectVm::accepts_scheme(212, 359_200, Scheme::Bonsai));
}

#[test]
fn a_bad_bonsai_signature_is_refused() {
    let (k, pk) = key();
    let account = account_of(Scheme::Bonsai, &pk);
    let vm = ObjectVm::genesis(DEVNET, Limits { max_io: 16 });
    let auth = Authorization::for_vm::<ObjectVm>(DEVNET, vm.epoch, 10);
    let op = op(account);

    let Credential::Bonsai { key, mut signature } = signed(&k, pk, &auth, vm.epoch, &op) else { unreachable!() };
    signature[100] ^= 1;
    let flipped = Credential::Bonsai { key, signature: signature.clone() };
    assert_eq!(
        authorize_intent::<ObjectVm>(&[flipped], &auth, op.clone(), &vm).err(),
        Some(VerifyError::BadSignature)
    );
    signature.pop();
    let short = Credential::Bonsai { key, signature };
    assert_eq!(
        authorize_intent::<ObjectVm>(&[short], &auth, op.clone(), &vm).err(),
        Some(VerifyError::BadSignature)
    );

    // Another account's intent: a valid signature that entitles nothing.
    let other = self::op([7; 32]);
    let cred = signed(&k, pk, &auth, vm.epoch, &other);
    assert!(matches!(
        authorize_intent::<ObjectVm>(&[cred], &auth, other, &vm),
        Err(VerifyError::Authority(_))
    ));
}

/// The context keeps a Zyn intent signature and a Zcash spend signature by the
/// same key apart: one never verifies as the other.
#[test]
fn a_zcash_context_signature_does_not_authorise_an_intent() {
    let (k, pk) = key();
    let account = account_of(Scheme::Bonsai, &pk);
    let vm = ObjectVm::genesis(DEVNET, Limits { max_io: 16 });
    let auth = Authorization::for_vm::<ObjectVm>(DEVNET, vm.epoch, 10);
    let op = op(account);
    let Signed::Message(msg) = signed_bytes_at::<ObjectVm>(Scheme::Bonsai, &auth, vm.epoch, &op) else { unreachable!() };
    let signature = k.sign(&msg, b"ZcashT").unwrap().to_vec();
    assert_eq!(
        authorize_intent::<ObjectVm>(&[Credential::Bonsai { key: pk, signature }], &auth, op, &vm).err(),
        Some(VerifyError::BadSignature)
    );
}

/// The frame Nap sends for a Bonsai account, pinned in
/// `apps/nap-web/tests/bonsai-zyn-vectors.json`: `bonsai-zyn.test.mjs` must
/// build the same bytes from the same secret and intent, and they must
/// replay here. Rewrite the file with `ZYN_WRITE_VECTORS=1`.
#[test]
fn nap_frames_a_bonsai_intent_as_the_chain_reads_it() {
    use sha2::{Digest, Sha256};
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let mut secret = [0u8; 60];
    secret[..40].copy_from_slice(&[0x5a; 40]);
    secret[40..].copy_from_slice(&[0x33; 20]);
    let (k, pk) = key();
    let account = account_of(Scheme::Bonsai, &pk);
    let vm = ObjectVm::genesis(DEVNET, Limits { max_io: 16 });
    let auth = Authorization::for_vm::<ObjectVm>(DEVNET, vm.epoch, 1_000);
    let op = op(account);
    let cred = signed(&k, pk, &auth, vm.epoch, &op);
    let a = authorize_intent::<ObjectVm>(&[cred], &auth, op.clone(), &vm).unwrap();
    let frame = encode_authorized::<ObjectVm>(&a);
    decode_authorized::<ObjectVm>(&frame, &vm).expect("replays");

    let json = format!(
        "{{\n  \"secret\": \"{}\",\n  \"public_key\": \"{}\",\n  \"account\": \"{}\",\n  \"chain\": {},\n  \"valid_until\": {},\n  \"intent\": \"{}\",\n  \"frame_bytes\": {},\n  \"frame_sha256\": \"{}\"\n}}\n",
        hex(&secret),
        hex(&pk),
        hex(&account),
        DEVNET,
        auth.valid_until_epoch,
        hex(&ObjectVm::encode_intent(&op)),
        frame.len(),
        hex(&Sha256::digest(&frame)),
    );
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../apps/nap-web/tests/bonsai-zyn-vectors.json");
    if std::env::var_os("ZYN_WRITE_VECTORS").is_some() {
        std::fs::write(&path, &json).unwrap();
    }
    assert_eq!(std::fs::read_to_string(&path).expect("the vector file is committed"), json);
}
