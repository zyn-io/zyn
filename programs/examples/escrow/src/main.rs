//! An escrow that names nobody. A buyer attaches a payment for a seller
//! under an id; the buyer releases it, or the seller refunds it, or after its
//! deadline epoch the buyer takes it back. It stores only commitments to the
//! two parties, `sha256(account ‖ id)`, never an account, and pays by
//! withdrawal: whoever is owed calls `withdraw` and is paid as the caller, a
//! claim from their own call's nonce. Its events and its view carry the id,
//! the asset, the amount and the state: nothing that says who.
//!
//! 0 open(id, seller_commitment, deadline) + attach one asset
//! 1 release(id)    the buyer
//! 2 refund(id)     the seller
//! 3 withdraw(id)   the seller once released; the buyer once refunded or past the deadline
//! 4 view(id) → (asset, amount, deadline, state)
//!
//! A seller hands the buyer `sha256(seller ‖ id)`, computed in their own
//! wallet: the account itself never reaches the program.
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

const OPEN: u8 = 1;
const RELEASED: u8 = 2;
const REFUNDED: u8 = 3;
const PAID: u8 = 4;

struct Deal {
    buyer: Hash,
    seller: Hash,
    asset: Asset,
    amount: i128,
    deadline: u64,
    state: u8,
}

fn commit(account: &Hash, id: &Hash) -> Hash {
    crypto::sha256(&Writer::new().hash(account).hash(id).finish())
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
    let me = commit(&context::caller(), &id);
    match action {
        0 => {
            let seller = r.hash();
            let deadline = r.u64();
            r.finish();
            require!(storage::get(&storage::key(b"deal:", &id)).is_none(), "that escrow id is taken");
            let att = value::attached();
            require!(att.len() == 1, "attach one asset");
            let (asset, amount) = att[0];
            save(&id, &Deal { buyer: me, seller, asset, amount, deadline, state: OPEN });
            emit(&topic("opened"), &id);
        }
        1 | 2 => {
            let mut d = load(&id);
            require!(d.state == OPEN, "the escrow is settled");
            if action == 1 {
                require!(me == d.buyer, "only the buyer releases");
                d.state = RELEASED;
            } else {
                require!(me == d.seller, "only the seller refunds");
                d.state = REFUNDED;
            }
            save(&id, &d);
            emit(&topic(if action == 1 { "released" } else { "refunded" }), &id);
        }
        3 => {
            let mut d = load(&id);
            let to_seller = d.state == RELEASED && me == d.seller;
            let to_buyer = me == d.buyer && (d.state == REFUNDED || (d.state == OPEN && context::epoch() > d.deadline));
            require!(to_seller || to_buyer, "nothing here is yours to withdraw");
            d.state = PAID;
            save(&id, &d);
            value::pay_caller(&d.asset, d.amount).unwrap_or_else(|_| abort("pay"));
            emit(&topic("withdrawn"), &id);
        }
        4 => {
            let d = load(&id);
            ret(&Writer::new().hash(&d.asset).i128(d.amount).u64(d.deadline).u8(d.state).finish());
        }
        _ => abort("unknown action"),
    }
}
