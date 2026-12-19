//! A 2-of-3 post-quantum coin on testnet, end to end: print the threshold's
//! address, then shield a coin paid to it, signed by keys 1 and 3.
//!
//! ```text
//! cargo run --release -p zyn-custody --example pq-threshold -- address <seed-hex>
//! cargo run --release -p zyn-custody --example pq-threshold -- shield <seed-hex> <funding-tx-hex-file> <tip-height>
//! ```
//!
//! The seed is a **testnet** test seed (32+ bytes, hex). It derives the three
//! Bonsai keys (ZIP 333 account 0, indices 0–2) and an Ironwood key the coin
//! is shielded to. `shield` reads the funding transaction (raw hex, as
//! Zebra's `getrawtransaction` gives it), finds the PQ output paying the
//! threshold, and prints the shield's raw hex for `sendrawtransaction`.

use orchard::keys::{FullViewingKey, Scope, SpendAuthorizingKey, SpendingKey};
use zcash_protocol::consensus::{Network, NetworkType};
use zyn_custody::payout::{proving_key, Envelope, NU8_BRANCH_ID};
use zyn_custody::pq::{self, BonsaiKey, Coin, Threshold};
use zyn_custody::v7::Tx;

fn hex(s: &str) -> Vec<u8> {
    let s = s.trim();
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex")).collect()
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let seed = hex(args.get(2).expect("seed hex"));
    let keys: Vec<BonsaiKey> = (0..3)
        .map(|i| BonsaiKey::from_secret(&pq::derive_secret(&seed, NetworkType::Test, 0, i).unwrap()))
        .collect();
    let t = Threshold::new(2, keys.iter().map(BonsaiKey::public_key).collect()).unwrap();
    let sk_bytes: [u8; 32] = blake2b_simd::Params::new()
        .hash_length(32)
        .personal(b"pq-threshold-sk.")
        .hash(&seed)
        .as_bytes()
        .try_into()
        .unwrap();
    let sk = SpendingKey::from_bytes(sk_bytes).unwrap();
    let fvk = FullViewingKey::from(&sk);
    let to = fvk.address_at(0u32, Scope::External);

    match args.get(1).map(String::as_str) {
        Some("address") => {
            println!("threshold {}", t.address(NetworkType::Test));
            println!("commitment {}", to_hex(&t.commitment()));
            println!("body_bytes {}", t.body().len());
        }
        Some("shield") => {
            let raw = hex(&std::fs::read_to_string(args.get(3).expect("funding tx file")).unwrap());
            let tip: u64 = args.get(4).expect("tip").parse().unwrap();
            let (funding, _) = Tx::read(&raw).expect("a v7 transaction");
            let txid = funding.txid_digest().unwrap();
            let tr = funding.transparent.as_ref().expect("a transparent bundle");
            // Outpoints: legacy outputs first, then PQ outputs (ZIP 248).
            let (pos, out) = tr
                .pq_out
                .iter()
                .enumerate()
                .find(|(_, o)| o.commitment == t.commitment())
                .expect("no PQ output pays the threshold");
            let index = (tr.vout.len() + pos) as u32;
            let coin = Coin { txid, index, value: out.value as u64, height: tip };
            eprintln!("coin {}:{} {} zat", to_hex(&txid.iter().rev().copied().collect::<Vec<_>>()), index, coin.value);
            let env = Envelope::next(Network::TestNetwork, tip, NU8_BRANCH_ID).unwrap();
            let version = env.bundle_version_for(orchard::ValuePool::Ironwood).unwrap();
            let pk = proving_key(version);
            // Keys 1 and 3 sign; key 2 is the empty slot.
            let held = [&keys[0], &keys[2]];
            let signer = t.with_keys(&held);
            let sealed = pq::shield_with(
                &signer,
                &[coin],
                to,
                &fvk,
                &SpendAuthorizingKey::from(&sk),
                Some(fvk.to_ovk(Scope::External)),
                version,
                &pk,
                &env,
                rand::rngs::OsRng,
            )
            .unwrap();
            eprintln!("txid {}", to_hex(&sealed.txid.iter().rev().copied().collect::<Vec<_>>()));
            eprintln!("fee {} zat, {} bytes", pq::plan_shield_with(&[coin], t.input_script_len()).fee, sealed.bytes.len());
            println!("{}", to_hex(&sealed.bytes));
        }
        _ => {
            eprintln!("usage: pq-threshold address <seed-hex> | shield <seed-hex> <funding-tx-hex-file> <tip>");
            std::process::exit(2);
        }
    }
}
