//! What an applied intent adds to the node's published log: the outputs a
//! wallet trial-decrypts and the nullifiers that retire them.
//!
//! Lives here rather than in `zyn-object-node` so the log can be rebuilt from
//! a journal by something other than the node that wrote it — a standby being
//! promoted has the intents and none of the sequencer's files (§32.8).

use objectvm::Op;

/// `(commitment, epk, ciphertext)` hex triples and nullifier hex strings, in
/// the order the node has always appended them.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Entries {
    pub outputs: Vec<(String, String, String)>,
    pub nullifiers: Vec<String>,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

/// The entries one accepted intent publishes.
pub fn entries(op: &Op) -> Entries {
    let mut out = Entries::default();
    let add = |c: &[u8; 32], enc: &zyn_vm::note_enc::EncryptedNote, out: &mut Entries| {
        out.outputs.push((hex(c), hex(&enc.epk), hex(&enc.ciphertext)));
    };
    match op {
        Op::Deposit { asset, amount, owner, nonce, enc, .. }
        | Op::DepositWithFee { asset, amount, owner, nonce, enc, .. } => {
            let note = zyn_vm::object::Note { asset: *asset, amount: *amount, owner: *owner, nonce: *nonce };
            if let Ok(c) = zyn_vm::object::commitment(&note) {
                add(&c, enc, &mut out);
            }
        }
        Op::MintItem { collection, serial, owner, nonce, enc, .. } => {
            let note = zyn_vm::object::Note {
                asset: objectvm::market::item_asset(collection, *serial),
                amount: objectvm::market::ITEM_UNIT,
                owner: *owner,
                nonce: *nonce,
            };
            if let Ok(c) = zyn_vm::object::commitment(&note) {
                add(&c, enc, &mut out);
            }
        }
        other => {
            for n in other.retired() {
                out.nullifiers.push(hex(&n));
            }
            for o in other.created() {
                if let Ok(c) = zyn_vm::object::commitment(&o.note) {
                    add(&c, &o.enc, &mut out);
                }
            }
        }
    }
    out
}

/// The log file's text: `o commitment epk ciphertext` lines, then `n
/// nullifier` lines — the format `zyn-object-node` reads at start.
pub fn encode(outputs: &[(String, String, String)], nullifiers: &[String]) -> String {
    let mut s = String::new();
    for (c, e, x) in outputs {
        s.push_str(&format!("o {} {} {}\n", c, e, x));
    }
    for n in nullifiers {
        s.push_str(&format!("n {}\n", n));
    }
    s
}
