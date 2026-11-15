//! A factory: init with a code id; `make(salt)` creates a program from that
//! code (with 4 KiB of the factory's storage) and calls it once; `poke(child)`
//! calls it again. Composition, creation, and the call stack.
//!
//! init(code)
//! 0 make(salt) → child address ‖ what its first call returned
//! 1 poke(child) → what it returned
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

fn main() {
    let input = input();
    let mut r = Reader::new(&input);
    if context::entry() == Entry::Init {
        storage::set(b"code", &r.hash());
        return;
    }
    let code = storage::get_hash(b"code").unwrap_or_else(|| abort("no code"));
    match r.u8() {
        0 => {
            let salt = r.hash();
            let (child, _) = programs::create(&code, &salt, &[], 4096);
            let out = programs::call(&child, &[], &[]);
            emit(&topic("made"), &child);
            ret(&Writer::new().hash(&child).raw(&out).finish());
        }
        1 => {
            let child = r.hash();
            require!(programs::code_of(&child) == Some(code), "not one of mine");
            ret(&programs::call(&child, &[], &[]));
        }
        _ => abort("unknown action"),
    }
}
