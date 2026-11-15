//! An English auction that names nobody. The seller sends the item, bids are
//! in one asset and each must beat the last by 5%, and after the end epoch
//! the winner takes the item and the seller the price. It stores only
//! commitments to the seller and the best bidder, `sha256(account ‖ this)`,
//! and pays by withdrawal: an outbid bidder's bid waits under their
//! commitment until they call `withdraw`, and is paid to them as the caller.
//! Its view and events carry amounts and epochs, never an account.
//!
//! init(bid_asset, reserve, end_epoch)   the seller
//! 3 send the item   the seller, attach it, before bids
//! 0 bid             attach the bid asset
//! 4 withdraw        an outbid bidder takes their bids back
//! 5 collect         after the end: the winner the item, the seller the price
//! 2 view → (item, item_amount, bid_asset, best, end, item_taken, price_taken)
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

struct State {
    seller: Hash,
    item: Asset,
    item_amount: i128,
    bid_asset: Asset,
    best: i128,
    bidder: Hash,
    end: u64,
    item_taken: u8,
    price_taken: u8,
}

const NOBODY: Hash = [0; 32];

fn me() -> Hash {
    crypto::sha256(&Writer::new().hash(&context::caller()).hash(&context::this()).finish())
}

fn load() -> State {
    let v = storage::get(b"auction").unwrap_or_else(|| abort("not set up"));
    let mut r = Reader::new(&v);
    State {
        seller: r.hash(),
        item: r.hash(),
        item_amount: r.i128(),
        bid_asset: r.hash(),
        best: r.i128(),
        bidder: r.hash(),
        end: r.u64(),
        item_taken: r.u8(),
        price_taken: r.u8(),
    }
}

fn save(s: &State) {
    let v = Writer::new()
        .hash(&s.seller)
        .hash(&s.item)
        .i128(s.item_amount)
        .hash(&s.bid_asset)
        .i128(s.best)
        .hash(&s.bidder)
        .u64(s.end)
        .u8(s.item_taken)
        .u8(s.price_taken)
        .finish();
    storage::set(b"auction", &v);
}

fn owed_key(who: &Hash) -> Vec<u8> {
    storage::key(b"owed:", who)
}

fn main() {
    let input = input();
    let mut r = Reader::new(&input);
    if context::entry() == Entry::Init {
        let (bid_asset, reserve, end) = (r.hash(), r.i128(), r.u64());
        r.finish();
        require!(reserve > 0 && end > context::epoch(), "a reserve above nothing and an end in the future");
        let s = State { seller: me(), item: NOBODY, item_amount: 0, bid_asset, best: reserve, bidder: NOBODY, end, item_taken: 0, price_taken: 0 };
        return save(&s);
    }
    let mut s = load();
    let over = context::epoch() > s.end;
    match r.u8() {
        3 => {
            require!(me() == s.seller && s.item_amount == 0, "only the seller, once");
            let att = value::attached();
            require!(att.len() == 1 && att[0].0 != s.bid_asset, "attach the item, one asset, not the bid asset");
            s.item = att[0].0;
            s.item_amount = att[0].1;
            save(&s);
        }
        0 => {
            require!(s.item_amount > 0, "the seller has not sent the item yet");
            require!(!over, "the auction is over");
            let bid = value::attached_of(&s.bid_asset);
            require!(value::attached().len() == 1 && bid > 0, "attach the bid asset only");
            let floor = if s.bidder == NOBODY { s.best } else { s.best + s.best / 20 };
            require!(bid >= floor, "a bid must beat the last by 5%");
            if s.bidder != NOBODY {
                // The outbid bid waits for its bidder to withdraw it.
                let k = owed_key(&s.bidder);
                storage::set_i128(&k, storage::get_i128(&k).unwrap_or(0) + s.best);
            }
            s.best = bid;
            s.bidder = me();
            save(&s);
            emit(&topic("bid"), &bid.to_le_bytes());
        }
        4 => {
            let k = owed_key(&me());
            let owed = storage::get_i128(&k).unwrap_or(0);
            require!(owed > 0, "nothing waits for you");
            storage::remove(&k);
            value::pay_caller(&s.bid_asset, owed).unwrap_or_else(|_| abort("pay"));
        }
        5 => {
            require!(over, "not over yet");
            let who = me();
            let mut paid = false;
            // No bid: the item goes back to the seller.
            let winner = if s.bidder == NOBODY { s.seller } else { s.bidder };
            if who == winner && s.item_taken == 0 && s.item_amount > 0 {
                s.item_taken = 1;
                value::pay_caller(&s.item, s.item_amount).unwrap_or_else(|_| abort("deliver"));
                paid = true;
            }
            if who == s.seller && s.bidder != NOBODY && s.price_taken == 0 {
                s.price_taken = 1;
                value::pay_caller(&s.bid_asset, s.best).unwrap_or_else(|_| abort("pay"));
                paid = true;
            }
            require!(paid, "nothing here is yours to collect");
            save(&s);
            emit(&topic("collected"), &[s.item_taken, s.price_taken]);
        }
        2 => {
            let v = Writer::new().hash(&s.item).i128(s.item_amount).hash(&s.bid_asset).i128(s.best).u64(s.end).u8(s.item_taken).u8(s.price_taken).finish();
            ret(&v);
        }
        _ => abort("unknown action"),
    }
}
