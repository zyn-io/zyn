//! A k-of-n vault: anyone may deposit (attach); a payment out needs k of
//! the n Ed25519 keys to sign
//! `sha256("zyn.multisig.v1" ‖ this ‖ nonce ‖ asset ‖ amount ‖ to ‖ ref)`.
//! Each nonce pays once.
//!
//! init(k, n, keys[n])
//! 0 deposit + attach
//! 1 pay(nonce, asset, amount, to, ref, count, (index, sig)[count])
//! 2 view → (k, n, keys)
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

fn main() {
    let input = input();
    let mut r = Reader::new(&input);
    if context::entry() == Entry::Init {
        let k = r.u8();
        let n = r.u8();
        require!(k >= 1 && k <= n && n <= 16, "k of n, 1 <= k <= n <= 16");
        let keys = r.take(32 * n as usize);
        r.finish();
        storage::set(b"keys", &Writer::new().u8(k).u8(n).raw(keys).finish());
        return;
    }
    let cfg = storage::get(b"keys").unwrap_or_else(|| abort("not set up"));
    match r.u8() {
        0 => require!(!value::attached().is_empty(), "attach something to deposit"),
        1 => {
            let nonce = r.hash();
            let asset = r.hash();
            let amount = r.i128();
            let to = r.hash();
            let reference = r.hash();
            let count = r.u8();
            let (k, n) = (cfg[0], cfg[1]);
            let msg = Writer::new()
                .raw(b"zyn.multisig.v1")
                .hash(&context::this())
                .hash(&nonce)
                .hash(&asset)
                .i128(amount)
                .hash(&to)
                .hash(&reference)
                .finish();
            let digest = crypto::sha256(&msg);
            let mut seen: u32 = 0;
            for _ in 0..count {
                let i = r.u8();
                let sig: [u8; 64] = r.array();
                require!(i < n && seen & (1 << i) == 0, "each key signs once");
                let key: [u8; 32] = cfg[2 + 32 * i as usize..2 + 32 * (i as usize + 1)].try_into().unwrap();
                require!(crypto::ed25519_verify(&key, &digest, &sig), "a signature does not verify");
                seen |= 1 << i;
            }
            r.finish();
            require!(seen.count_ones() >= k as u32, "not enough signatures");
            let used = storage::key(b"nonce:", &nonce);
            require!(storage::get(&used).is_none(), "that nonce already paid");
            storage::set(&used, &[1]);
            value::pay_account(&asset, amount, &to, &reference).unwrap_or_else(|_| abort("the vault cannot pay that"));
            emit(&topic("paid"), &nonce);
        }
        2 => ret(&cfg),
        _ => abort("unknown action"),
    }
}
