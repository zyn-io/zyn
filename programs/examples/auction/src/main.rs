//! An English auction: the seller sends the item, bids are in one asset and
//! each must beat the last by 5%, an outbid bidder is refunded at once, and
//! after the end epoch anyone settles it: the item to the winner, the price
//! to the seller. Payments are claims under `payId(auction, account, ref)`,
//! one reference per kind of payment (a reference names one asset):
//! `sha256("auction.refund")`, `sha256("auction.item")`, `sha256("auction.price")`.
//!
//! init(bid_asset, reserve, end_epoch)
//! 3 send the item  seller, attach it, before bids
//! 0 bid            attach the bid asset
//! 1 settle         after end_epoch
//! 2 view → (seller, item, item_amount, bid_asset, best, bidder, end, settled)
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
    settled: u8,
}

fn load() -> State {
    let v = storage::get(b"auction").unwrap_or_else(|| abort("not set up"));
    let mut r = Reader::new(&v);
    State { seller: r.hash(), item: r.hash(), item_amount: r.i128(), bid_asset: r.hash(), best: r.i128(), bidder: r.hash(), end: r.u64(), settled: r.u8() }
}

fn save(s: &State) {
    let v = Writer::new().hash(&s.seller).hash(&s.item).i128(s.item_amount).hash(&s.bid_asset).i128(s.best).hash(&s.bidder).u64(s.end).u8(s.settled).finish();
    storage::set(b"auction", &v);
}

fn main() {
    let input = input();
    let mut r = Reader::new(&input);
    let refund = crypto::sha256(b"auction.refund");
    let item_ref = crypto::sha256(b"auction.item");
    let price_ref = crypto::sha256(b"auction.price");
    if context::entry() == Entry::Init {
        let (bid_asset, reserve, end) = (r.hash(), r.i128(), r.u64());
        r.finish();
        let att = value::attached();
        // An init carries no attachment: the seller sends the item in a
        // first call (action 3) before the auction opens to bids.
        require!(att.is_empty() && reserve > 0 && end > context::epoch(), "a reserve above nothing and an end in the future");
        return save(&State { seller: context::caller(), item: [0; 32], item_amount: 0, bid_asset, best: reserve, bidder: [0; 32], end, settled: 0 });
    }
    let mut s = load();
    match r.u8() {
        3 => {
            require!(context::caller() == s.seller && s.item_amount == 0, "only the seller, once");
            let att = value::attached();
            require!(att.len() == 1 && att[0].0 != s.bid_asset, "attach the item, one asset, not the bid asset");
            s.item = att[0].0;
            s.item_amount = att[0].1;
            save(&s);
        }
        0 => {
            require!(s.item_amount > 0, "the seller has not sent the item yet");
            require!(context::epoch() <= s.end && s.settled == 0, "the auction is over");
            let bid = value::attached_of(&s.bid_asset);
            require!(value::attached().len() == 1 && bid > 0, "attach the bid asset only");
            let floor = if s.bidder == [0; 32] { s.best } else { s.best + s.best / 20 };
            require!(bid >= floor, "a bid must beat the last by 5%");
            if s.bidder != [0; 32] {
                value::pay_account(&s.bid_asset, s.best, &s.bidder, &refund).unwrap_or_else(|_| abort("refund"));
            }
            s.best = bid;
            s.bidder = context::caller();
            save(&s);
            emit(&topic("bid"), &bid.to_le_bytes());
        }
        1 => {
            require!(context::epoch() > s.end && s.settled == 0, "not over yet, or settled");
            s.settled = 1;
            if s.bidder == [0; 32] {
                if s.item_amount > 0 {
                    value::pay_account(&s.item, s.item_amount, &s.seller, &item_ref).unwrap_or_else(|_| abort("return"));
                }
            } else {
                value::pay_account(&s.item, s.item_amount, &s.bidder, &item_ref).unwrap_or_else(|_| abort("deliver"));
                value::pay_account(&s.bid_asset, s.best, &s.seller, &price_ref).unwrap_or_else(|_| abort("pay"));
            }
            save(&s);
            emit(&topic("settled"), &s.bidder);
        }
        2 => {
            let v = Writer::new().hash(&s.seller).hash(&s.item).i128(s.item_amount).hash(&s.bid_asset).i128(s.best).hash(&s.bidder).u64(s.end).u8(s.settled).finish();
            ret(&v);
        }
        _ => abort("unknown action"),
    }
}
