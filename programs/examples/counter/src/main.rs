//! The smallest program: a number that goes up by one per call. A view
//! returns it without changing it.
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

fn main() {
    if context::entry() == Entry::Init {
        return;
    }
    let n = storage::get_u64(b"n").unwrap_or(0);
    if context::entry() == Entry::View {
        return ret(&n.to_le_bytes());
    }
    let n = n + 1;
    storage::set_u64(b"n", n);
    emit(&topic("counted"), &n.to_le_bytes());
    ret(&n.to_le_bytes());
}
