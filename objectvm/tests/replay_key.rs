//! The node's replay index keys an applied action by what was signed. A third
//! party who re-encodes the same authorisation — an Ethereum `v` given as 0/1
//! instead of 27/28, or a credential listed twice — gets the same key and is
//! refused as already applied. A new expiry is a new act and a new key.

use k256::ecdsa::SigningKey;
use objectvm::{Limits, ObjectVm, Op, Output};
use zyn_vm::auth::{account_of, eip712_digest_at, Authorization, Scheme};
use zyn_vm::eip712::keccak;
use zyn_vm::note_enc::EncryptedNote;
use zyn_vm::object::{commitment, Note};
use zyn_vm::program;
use zyn_vm::spec::MicrochainVm;
use zyn_vm::verify::{authorize_intent, encode_authorized, replay_key, Credential};
use zyn_vm::Fixed;

const USD: [u8; 32] = [1; 32];

struct Evm {
    key: SigningKey,
    account: [u8; 32],
}

fn evm() -> Evm {
    let key = SigningKey::from_slice(&[0x42; 32]).unwrap();
    let point = key.verifying_key().to_encoded_point(false);
    let hash = keccak(&[&point.as_bytes()[1..]]);
    let account = account_of(Scheme::Secp256k1Eip712, &hash[12..]);
    Evm { key, account }
}

fn sign(who: &Evm, auth: &Authorization, op: &Op, v_base: u8) -> Credential {
    // What the chain checks at the epoch it applies this: the genesis epoch
    // of the test's chain.
    let digest = eip712_digest_at::<ObjectVm>(auth, 0, op);
    let (sig, rid) = who.key.sign_prehash_recoverable(&digest).unwrap();
    let mut signature = [0u8; 65];
    signature[..64].copy_from_slice(&sig.to_bytes());
    signature[64] = v_base + rid.to_byte();
    Credential::Evm { signature }
}

fn setup() -> (ObjectVm, Evm, Op) {
    let who = evm();
    let mut vm = ObjectVm::genesis(212, Limits { max_io: 16 });
    vm.apply(1, &Op::Mint { asset: USD, amount: Fixed::whole(1), owner: who.account, nonce: [1; 32] });
    let c = commitment(&Note { asset: USD, amount: Fixed::whole(1), owner: who.account, nonce: [1; 32] }).unwrap();
    let op = Op::Spend {
        spender: who.account,
        program: program::private_transfer(),
        inputs: vec![(c, [0x61; 32])],
        outputs: vec![Output {
            note: Note { asset: USD, amount: Fixed::whole(1), owner: [9; 32], nonce: [2; 32] },
            enc: EncryptedNote { epk: [1; 32], ciphertext: vec![1, 2, 3] },
        }],
    };
    (vm, who, op)
}

#[test]
fn an_ethereum_v_given_either_way_is_one_act() {
    let (vm, who, op) = setup();
    let auth = Authorization::for_vm::<ObjectVm>(212, vm.epoch, 10);
    let a = authorize_intent::<ObjectVm>(&[sign(&who, &auth, &op, 27)], &auth, op.clone(), &vm).unwrap();
    let b = authorize_intent::<ObjectVm>(&[sign(&who, &auth, &op, 0)], &auth, op.clone(), &vm).unwrap();
    assert_ne!(encode_authorized::<ObjectVm>(&a), encode_authorized::<ObjectVm>(&b), "two frames");
    assert_eq!(replay_key::<ObjectVm>(&a), replay_key::<ObjectVm>(&b), "one act");
}

#[test]
fn a_credential_listed_twice_is_one_act() {
    let (vm, who, op) = setup();
    let auth = Authorization::for_vm::<ObjectVm>(212, vm.epoch, 10);
    let c = sign(&who, &auth, &op, 27);
    let once = authorize_intent::<ObjectVm>(&[c.clone()], &auth, op.clone(), &vm).unwrap();
    let twice = authorize_intent::<ObjectVm>(&[c.clone(), c], &auth, op.clone(), &vm).unwrap();
    assert_ne!(encode_authorized::<ObjectVm>(&once), encode_authorized::<ObjectVm>(&twice));
    assert_eq!(replay_key::<ObjectVm>(&once), replay_key::<ObjectVm>(&twice));
}

#[test]
fn a_new_expiry_is_a_new_act() {
    let (vm, who, op) = setup();
    let a1 = Authorization::for_vm::<ObjectVm>(212, vm.epoch, 10);
    let a2 = Authorization::for_vm::<ObjectVm>(212, vm.epoch, 11);
    let x = authorize_intent::<ObjectVm>(&[sign(&who, &a1, &op, 27)], &a1, op.clone(), &vm).unwrap();
    let y = authorize_intent::<ObjectVm>(&[sign(&who, &a2, &op, 27)], &a2, op.clone(), &vm).unwrap();
    assert_ne!(replay_key::<ObjectVm>(&x), replay_key::<ObjectVm>(&y));
}
