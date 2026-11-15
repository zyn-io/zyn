//! A wrapping vault: attach any asset and receive the same amount of this
//! vault's own asset for it (tag = the underlying asset's id); attach the
//! vault's asset to get the underlying back. Every share is backed one to
//! one, and anyone can check: `view` returns what backs an asset and how
//! much of it is out.
//!
//! Input: 0 = wrap (attach the underlying), 1 = unwrap (attach shares, then
//! the underlying's id), 2 = view(underlying) → (held, issued).
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

fn issued_key(underlying: &Asset) -> Vec<u8> {
    storage::key(b"issued:", underlying)
}

fn main() {
    if context::entry() == Entry::Init {
        return;
    }
    let input = input();
    let mut r = Reader::new(&input);
    match r.u8() {
        0 => {
            let att = value::attached();
            require!(att.len() == 1, "attach one asset to wrap");
            let (underlying, amount) = att[0];
            let share = value::mint(&underlying, amount).unwrap_or_else(|_| abort("mint"));
            let k = issued_key(&underlying);
            storage::set_i128(&k, storage::get_i128(&k).unwrap_or(0) + amount);
            value::pay_caller(&share, amount).unwrap_or_else(|_| abort("pay"));
            emit(&topic("wrapped"), &Writer::new().hash(&underlying).i128(amount).finish());
            ret(&share);
        }
        1 => {
            let underlying = r.hash();
            r.finish();
            let share = value::asset_of(&context::this(), &underlying);
            let amount = value::attached_of(&share);
            require!(amount > 0, "attach this vault's shares to unwrap");
            value::burn(&share, amount).unwrap_or_else(|_| abort("burn"));
            let k = issued_key(&underlying);
            storage::set_i128(&k, storage::get_i128(&k).unwrap_or(0) - amount);
            value::pay_caller(&underlying, amount).unwrap_or_else(|_| abort("pay"));
            emit(&topic("unwrapped"), &Writer::new().hash(&underlying).i128(amount).finish());
        }
        2 => {
            let underlying = r.hash();
            let held = value::balance(&underlying);
            let issued = storage::get_i128(&issued_key(&underlying)).unwrap_or(0);
            ret(&Writer::new().i128(held).i128(issued).finish());
        }
        _ => abort("unknown action"),
    }
}
