//! Reads hex transactions, one per line, and prints what txread makes of
//! each: `ok <len> <orchard nf:cmx,...> <ironwood nf:cmx,...> <other types>`
//! or `err <reason>`. For checking the v7 reader against Zebra's own JSON.
use std::io::BufRead;
use zyn_custody::txread::read_v7;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn main() {
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let raw: Vec<u8> = (0..line.trim().len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&line[i..i + 2], 16).unwrap())
            .collect();
        match read_v7(&raw) {
            Ok(t) => {
                let list = |a: &[orchard::Action<()>]| {
                    a.iter()
                        .map(|x| format!("{}:{}", hex(&x.nullifier().to_bytes()), hex(&x.cmx().to_bytes())))
                        .collect::<Vec<_>>()
                        .join(",")
                };
                println!(
                    "ok {} {} {} {} {}",
                    t.len == raw.len(),
                    t.expiry,
                    list(&t.orchard),
                    list(&t.ironwood),
                    t.other_bundles.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(",")
                );
            }
            Err(e) => println!("err {}", e),
        }
    }
}
