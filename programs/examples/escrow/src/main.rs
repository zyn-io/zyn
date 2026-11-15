//! An escrow: a buyer attaches a payment for a seller under an id; the
//! buyer releases it to the seller, or the seller refunds it, or after its
//! deadline epoch the buyer takes it back. The seller is paid a claim under
//! reference = the escrow id, so the seller needs only the id.
//!
//! 0 open(id, seller, deadline) + attach one asset
//! 1 release(id)   buyer
//! 2 refund(id)    seller, or buyer after the deadline
//! 3 view(id) → (buyer, seller, asset, amount, deadline, state)
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

const OPEN: u8 = 1;
const RELEASED: u8 = 2;
const REFUNDED: u8 = 3;

struct Deal {
    buyer: Hash,
    seller: Hash,
    asset: Asset,
    amount: i128,
    deadline: u64,
    state: u8,
}

fn load(id: &Hash) -> Deal {
    let v = storage::get(&storage::key(b"deal:", id)).unwrap_or_else(|| abort("no such escrow"));
    let mut r = Reader::new(&v);
    Deal { buyer: r.hash(), seller: r.hash(), asset: r.hash(), amount: r.i128(), deadline: r.u64(), state: r.u8() }
}

fn save(id: &Hash, d: &Deal) {
    let v = Writer::new().hash(&d.buyer).hash(&d.seller).hash(&d.asset).i128(d.amount).u64(d.deadline).u8(d.state).finish();
    storage::set(&storage::key(b"deal:", id), &v);
}

fn main() {
    if context::entry() == Entry::Init {
        return;
    }
    let input = input();
    let mut r = Reader::new(&input);
    let action = r.u8();
    let id = r.hash();
    match action {
        0 => {
            let seller = r.hash();
            let deadline = r.u64();
            r.finish();
            require!(storage::get(&storage::key(b"deal:", &id)).is_none(), "that escrow id is taken");
            let att = value::attached();
            require!(att.len() == 1, "attach one asset");
            let (asset, amount) = att[0];
            save(&id, &Deal { buyer: context::caller(), seller, asset, amount, deadline, state: OPEN });
            emit(&topic("opened"), &id);
        }
        1 | 2 => {
            let mut d = load(&id);
            require!(d.state == OPEN, "the escrow is settled");
            let who = context::caller();
            if action == 1 {
                require!(who == d.buyer, "only the buyer releases");
                value::pay_account(&d.asset, d.amount, &d.seller, &id).unwrap_or_else(|_| abort("pay"));
                d.state = RELEASED;
            } else {
                let late = context::epoch() > d.deadline;
                require!(who == d.seller || (who == d.buyer && late), "only the seller refunds before the deadline");
                value::pay_account(&d.asset, d.amount, &d.buyer, &id).unwrap_or_else(|_| abort("pay"));
                d.state = REFUNDED;
            }
            save(&id, &d);
            emit(&topic(if action == 1 { "released" } else { "refunded" }), &id);
        }
        3 => {
            let d = load(&id);
            ret(&Writer::new().hash(&d.buyer).hash(&d.seller).hash(&d.asset).i128(d.amount).u64(d.deadline).u8(d.state).finish());
        }
        _ => abort("unknown action"),
    }
}
