//! Each first input byte makes the program do one thing the VM must handle:
//! the test suite drives it to every edge of the host interface.
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

fn main() {
    let input = input();
    if input.is_empty() {
        return ret(&[context::entry() as u8]);
    }
    let mut r = Reader::new(&input);
    match r.u8() {
        // Spin until the cycles run out.
        0 => loop {
            core::hint::black_box(0u32);
        },
        // Read through a null pointer.
        1 => {
            let v = unsafe { core::ptr::read_volatile(core::ptr::null::<u32>()) };
            ret(&v.to_le_bytes());
        }
        // Abort with a message.
        2 => abort_with(7, "testkit said no"),
        // Forward: call target with the rest, return what it returned.
        3 => {
            let target = r.hash();
            let rest = r.take(r.remaining());
            ret(&programs::call(&target, rest, &[]));
        }
        // Write n bytes under key k.
        4 => {
            let n = r.u32() as usize;
            let k = r.take(r.remaining());
            storage::set(k, &vec![7u8; n]);
        }
        // Write a key, then abort: nothing may survive.
        5 => {
            storage::set(b"ghost", b"boo");
            emit(&topic("ghost"), b"");
            abort("after writing");
        }
        // Pay every attachment back to the caller.
        6 => {
            for (a, v) in value::attached() {
                value::pay_caller(&a, v).unwrap_or_else(|_| abort("pay"));
            }
        }
        // Report the context.
        7 => {
            let mut w = Writer::new();
            w.hash(&context::this()).hash(&context::caller()).hash(&context::origin()).hash(&context::code());
            w.u64(context::epoch()).u32(context::chain()).u32(context::depth()).u8(context::caller_is_program() as u8);
            w.u8(match context::entry() {
                Entry::Call => 0,
                Entry::Init => 1,
                Entry::View => 2,
            });
            ret(&w.finish());
        }
        // Hashes and signature checks: sha256(data), keccak(data),
        // ed25519(pk, msg, sig) → 32 + 32 + 1 bytes.
        8 => {
            let data = r.bytes();
            let pk: [u8; 32] = r.hash();
            let msg = r.bytes();
            let sig: [u8; 64] = r.array();
            let mut w = Writer::new();
            w.hash(&crypto::sha256(data)).hash(&crypto::keccak256(data)).u8(crypto::ed25519_verify(&pk, msg, &sig) as u8);
            ret(&w.finish());
        }
        // Pay `amount` of `asset` to `account` under `reference`.
        9 => {
            let asset = r.hash();
            let amount = r.i128();
            let account = r.hash();
            let reference = r.hash();
            let code = match value::pay_account(&asset, amount, &account, &reference) {
                Ok(()) => 0u8,
                Err(_) => 1,
            };
            ret(&[code]);
        }
        // Allocate and touch n KiB of heap.
        10 => {
            let n = r.u32() as usize * 1024;
            let mut v: Vec<u8> = Vec::with_capacity(n);
            v.resize(n, 1);
            ret(&(v.iter().map(|x| *x as u32).sum::<u32>()).to_le_bytes());
        }
        // Panic.
        11 => {
            let v: Option<u8> = None;
            v.unwrap();
        }
        // Init/view no-op: return the entry kind.
        _ => ret(&[context::entry() as u8]),
    }
}
