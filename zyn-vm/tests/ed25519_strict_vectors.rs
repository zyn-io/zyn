//! Ed25519 as the chain checks it, for wallets to match exactly.
//!
//! The chain verifies every holder signature, every witness countersignature
//! and every witness request with ed25519-dalek's `verify_strict`
//! (`zyn_vm::verify::verify_ed25519`, `objectvm::witness::quorum`). A wallet
//! that checks a payment offline must accept exactly what that accepts: a
//! looser check (ZIP-215, cofactored) shows a payment as received that the
//! chain will refuse (WAL-1).
//!
//! These cases are built here, and the verdict on each is the chain's own.
//! Nap holds its check to them (`apps/nap-web/tests/ed25519-strict-vectors.json`
//! is a byte-identical copy). `ZYN_WRITE_VECTORS=<path>` writes the file.
//!
//! The cases are the ones where Ed25519 checks disagree: torsion in R or in
//! the key, small-order R or key, non-canonical encodings of R and the key,
//! and an unreduced s.

use curve25519_dalek::constants::ED25519_BASEPOINT_POINT as B;
use curve25519_dalek::edwards::{CompressedEdwardsY, EdwardsPoint};
use curve25519_dalek::scalar::Scalar;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha512};

/// `zyn_vm::verify::verify_ed25519`, line for line.
fn chain_accepts(key: &[u8; 32], sig: &[u8; 64], msg: &[u8]) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(key) else {
        return false;
    };
    vk.verify_strict(msg, &Signature::from_bytes(sig)).is_ok()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex32(s: &str) -> [u8; 32] {
    let v: Vec<u8> = (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect();
    v.try_into().unwrap()
}

fn point(s: &str) -> EdwardsPoint {
    CompressedEdwardsY(unhex32(s)).decompress().unwrap()
}

fn challenge(r: &[u8; 32], a: &[u8; 32], msg: &[u8]) -> Scalar {
    let h: [u8; 64] = Sha512::new().chain_update(r).chain_update(a).chain_update(msg).finalize().into();
    Scalar::from_bytes_mod_order_wide(&h)
}

fn sig(r: &[u8; 32], s: &Scalar) -> [u8; 64] {
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(r);
    out[32..].copy_from_slice(s.as_bytes());
    out
}

/// The low bits of a reduced scalar, as an integer.
fn low(k: &Scalar) -> u8 {
    k.as_bytes()[0]
}

/// Torsion points (order 2, 4 and 8), as their canonical encodings.
const T2: &str = "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f";
const T8: &str = "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a";
const IDENTITY: &str = "0100000000000000000000000000000000000000000000000000000000000000";
/// The identity with y = p + 1: a non-canonical encoding.
const IDENTITY_Y_PLUS_P: &str = "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f";
/// The identity with the sign bit set on x = 0: a non-canonical encoding.
const IDENTITY_NEG_ZERO: &str = "0100000000000000000000000000000000000000000000000000000000000080";
/// The group order L, little-endian.
const L: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0x10,
];

struct Case {
    name: String,
    key: [u8; 32],
    msg: Vec<u8>,
    sig: [u8; 64],
}

fn cases() -> Vec<Case> {
    let mut out = Vec::new();
    let mut push = |name: &str, key: [u8; 32], msg: &[u8], sig: [u8; 64]| out.push(Case { name: name.to_string(), key, msg: msg.to_vec(), sig });

    // Honest signatures.
    let sk = SigningKey::from_bytes(&[0x42; 32]);
    let pk = sk.verifying_key().to_bytes();
    let msg = b"zyn.ed25519.strict.v1";
    push("honest", pk, msg, sk.sign(msg).to_bytes());
    push("honest, empty message", pk, b"", sk.sign(b"").to_bytes());
    let other = SigningKey::from_bytes(&[0x07; 32]);
    push("honest, another key", other.verifying_key().to_bytes(), msg, other.sign(msg).to_bytes());
    push("honest signature, another message", pk, b"zyn.ed25519.strict.v2", sk.sign(msg).to_bytes());

    // The signer's scalar, to build signatures the honest signer never makes.
    let a = sk.to_scalar();
    let r = Scalar::from_bytes_mod_order([0x5d; 32]);

    // R with a torsion component: the cofactored check accepts, the chain
    // does not (the reviewer's PoC, WAL-1).
    for (name, t) in [("R plus the order-2 point", T2), ("R plus an order-8 point", T8)] {
        let rb = (r * B + point(t)).compress().to_bytes();
        let s = r + challenge(&rb, &pk, msg) * a;
        push(name, pk, msg, sig(&rb, &s));
    }

    // R of small order, s = k·a: the cofactored equation holds.
    for (name, rb) in [
        ("R the identity", IDENTITY),
        ("R a non-canonical identity (y = p + 1)", IDENTITY_Y_PLUS_P),
        ("R a non-canonical identity (x = -0)", IDENTITY_NEG_ZERO),
        ("R the order-2 point", T2),
    ] {
        let rb = unhex32(rb);
        let s = challenge(&rb, &pk, msg) * a;
        push(name, pk, msg, sig(&rb, &s));
    }

    // A key of small order: R = rB and s = r satisfy the cofactored check.
    for (name, kb) in [
        ("key the identity", IDENTITY),
        ("key a non-canonical identity (y = p + 1)", IDENTITY_Y_PLUS_P),
        ("key a non-canonical identity (x = -0)", IDENTITY_NEG_ZERO),
        ("key the order-2 point", T2),
        ("key an order-8 point", T8),
    ] {
        let rb = (r * B).compress().to_bytes();
        push(name, unhex32(kb), msg, sig(&rb, &r));
    }

    // A key with a torsion component. The chain's cofactorless check holds
    // exactly when k·T is the identity, so it accepts some of these: a
    // wallet that refuses every torsioned key refuses what the chain takes.
    let ta = Scalar::from_bytes_mod_order([0x33; 32]);
    for (name, t, order) in [("key with order-2 torsion", T2, 2u8), ("key with order-8 torsion", T8, 8u8)] {
        let kb = (ta * B + point(t)).compress().to_bytes();
        let rb = (r * B).compress().to_bytes();
        let mut found = [false; 2];
        for i in 0u32..512 {
            let m = format!("torsioned key {i}");
            let k = challenge(&rb, &kb, m.as_bytes());
            let kills = low(&k) % order == 0;
            let slot = usize::from(kills);
            if found[slot] {
                continue;
            }
            found[slot] = true;
            let s = r + k * ta;
            let what = if kills { "k·T is the identity" } else { "k·T is not the identity" };
            push(&format!("{name}, {what}"), kb, m.as_bytes(), sig(&rb, &s));
            if found == [true, true] {
                break;
            }
        }
        assert_eq!(found, [true, true], "no message gave both kinds for {name}");
    }

    // s not reduced: an honest signature with s + L.
    let honest = sk.sign(msg).to_bytes();
    let mut s_plus_l = [0u8; 32];
    let mut carry = 0u16;
    for i in 0..32 {
        let v = honest[32 + i] as u16 + L[i] as u16 + carry;
        s_plus_l[i] = v as u8;
        carry = v >> 8;
    }
    assert_eq!(carry, 0);
    let mut unreduced = honest;
    unreduced[32..].copy_from_slice(&s_plus_l);
    push("s plus L", pk, msg, unreduced);
    let mut high = honest;
    high[63] |= 0x80;
    push("s with the high bit set", pk, msg, high);

    // A key encoded with y >= p, for every such y that decodes: the same
    // point the canonical bytes name, under different bytes.
    let p_minus_19: [u8; 32] = unhex32(IDENTITY_Y_PLUS_P); // y = p + 1
    for extra in 0u8..19 {
        let mut kb = p_minus_19;
        // y = p + extra: the low byte of p is 0xed.
        kb[0] = 0xed + extra;
        for sign in [0u8, 0x80] {
            let mut kb = kb;
            kb[31] = 0x7f | sign;
            if CompressedEdwardsY(kb).decompress().is_none() {
                continue;
            }
            let rb = (r * B).compress().to_bytes();
            push(&format!("key with y = p + {extra}{}", if sign == 0 { "" } else { ", x odd" }), kb, msg, sig(&rb, &r));
        }
    }

    // Bytes that are not points.
    let mut not_point = (r * B).compress().to_bytes();
    loop {
        not_point[0] = not_point[0].wrapping_add(1);
        if CompressedEdwardsY(not_point).decompress().is_none() {
            break;
        }
    }
    let s = r + challenge(&not_point, &pk, msg) * a;
    push("R not on the curve", pk, msg, sig(&not_point, &s));
    push("key not on the curve", not_point, msg, honest);
    out
}

fn vectors() -> String {
    let mut s = String::from("{\n  \"about\": \"Ed25519 as the chain verifies it (ed25519-dalek verify_strict, zyn_vm::verify::verify_ed25519). Built by zyn-vm/tests/ed25519_strict_vectors.rs; test keys only.\",\n  \"cases\": [\n");
    let all = cases();
    for (i, c) in all.iter().enumerate() {
        s.push_str(&format!(
            "    {{ \"name\": \"{}\", \"key\": \"{}\", \"msg\": \"{}\", \"sig\": \"{}\", \"chain_accepts\": {} }}{}\n",
            c.name,
            hex(&c.key),
            hex(&c.msg),
            hex(&c.sig),
            chain_accepts(&c.key, &c.sig, &c.msg),
            if i + 1 < all.len() { "," } else { "" }
        ));
    }
    s.push_str("  ]\n}\n");
    s
}

#[test]
fn the_strict_vectors_wallets_are_held_to_are_the_chains_verdicts() {
    let v = vectors();
    if let Ok(path) = std::env::var("ZYN_WRITE_VECTORS") {
        std::fs::write(&path, &v).unwrap();
    }
    let pinned = include_str!("data/ed25519-strict-vectors.json");
    assert_eq!(v, pinned, "the chain's Ed25519 verdicts changed; regenerate with ZYN_WRITE_VECTORS and copy to Nap");
}

#[test]
fn the_cases_disagree_where_they_should() {
    let verdict = |name: &str| {
        let c = cases().into_iter().find(|c| c.name == name).unwrap();
        chain_accepts(&c.key, &c.sig, &c.msg)
    };
    assert!(verdict("honest"));
    assert!(!verdict("R plus the order-2 point"));
    assert!(!verdict("R the identity"));
    assert!(!verdict("key the identity"));
    assert!(!verdict("s plus L"));
    // The chain's check is cofactorless: a torsioned key passes when k·T vanishes.
    assert!(verdict("key with order-2 torsion, k·T is the identity"));
    assert!(!verdict("key with order-2 torsion, k·T is not the identity"));
}
