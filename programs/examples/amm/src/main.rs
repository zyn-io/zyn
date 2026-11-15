//! A constant-product pool between two assets fixed at init, with its own LP
//! asset (tag "lp"). Swaps pay a fee to the pool. Every amount is in the
//! ledger's 18-decimal units; the arithmetic is u128/i128 and checked.
//!
//! init(asset_a, asset_b, fee_bps)
//! 0 add            attach both assets → LP to the caller
//! 1 remove         attach LP → both assets to the caller
//! 2 swap(min_out)  attach one asset → the other to the caller
//! 3 view → (reserve_a, reserve_b, lp_supply, fee_bps)
#![no_std]
#![no_main]
use zyn_program::prelude::*;

entry!(main);

const LP_TAG: [u8; 32] = *b"lp\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
const MINIMUM: i128 = 1000;

fn mul_div(a: i128, b: i128, c: i128) -> i128 {
    math::mul_div_i(a, b, c).unwrap_or_else(|| abort("overflow"))
}

struct Pool {
    a: Asset,
    b: Asset,
    fee_bps: u32,
    lp: i128,
}

fn load() -> Pool {
    let v = storage::get(b"pool").unwrap_or_else(|| abort("not set up"));
    let mut r = Reader::new(&v);
    Pool { a: r.hash(), b: r.hash(), fee_bps: r.u32(), lp: r.i128() }
}

fn save(p: &Pool) {
    storage::set(b"pool", &Writer::new().hash(&p.a).hash(&p.b).u32(p.fee_bps).i128(p.lp).finish());
}

fn main() {
    let input = input();
    let mut r = Reader::new(&input);
    let me = context::this();
    let lp_asset = value::asset_of(&me, &LP_TAG);
    if context::entry() == Entry::Init {
        let (a, b, fee_bps) = (r.hash(), r.hash(), r.u32());
        r.finish();
        require!(a != b && fee_bps <= 1000, "two different assets and a fee of at most 10%");
        return save(&Pool { a, b, fee_bps, lp: 0 });
    }
    let mut p = load();
    // Reserves are what the pool holds less what this call just attached.
    let (in_a, in_b, in_lp) = (value::attached_of(&p.a), value::attached_of(&p.b), value::attached_of(&lp_asset));
    let (ra, rb) = (value::balance(&p.a) - in_a, value::balance(&p.b) - in_b);
    match r.u8() {
        0 => {
            require!(in_a > 0 && in_b > 0, "attach both assets");
            let minted = if p.lp == 0 {
                let root = math::sqrt_mul(in_a as u128, in_b as u128) as i128;
                require!(root > MINIMUM, "too little to open the pool");
                // The minimum stays locked in the pool for good.
                value::mint(&LP_TAG, MINIMUM).unwrap_or_else(|_| abort("mint"));
                p.lp = MINIMUM;
                root - MINIMUM
            } else {
                mul_div(in_a, p.lp, ra).min(mul_div(in_b, p.lp, rb))
            };
            require!(minted > 0, "too little to add");
            value::mint(&LP_TAG, minted).unwrap_or_else(|_| abort("mint"));
            value::pay_caller(&lp_asset, minted).unwrap_or_else(|_| abort("pay"));
            p.lp += minted;
            save(&p);
            emit(&topic("added"), &Writer::new().i128(in_a).i128(in_b).i128(minted).finish());
        }
        1 => {
            require!(in_lp > 0, "attach LP to remove");
            let out_a = mul_div(in_lp, ra, p.lp);
            let out_b = mul_div(in_lp, rb, p.lp);
            value::burn(&lp_asset, in_lp).unwrap_or_else(|_| abort("burn"));
            p.lp -= in_lp;
            for (asset, out) in [(p.a, out_a), (p.b, out_b)] {
                if out > 0 {
                    value::pay_caller(&asset, out).unwrap_or_else(|_| abort("pay"));
                }
            }
            save(&p);
            emit(&topic("removed"), &Writer::new().i128(out_a).i128(out_b).i128(in_lp).finish());
        }
        2 => {
            let min_out = r.i128();
            r.finish();
            require!((in_a > 0) != (in_b > 0) && in_lp == 0, "attach one of the pool's assets");
            let (amount, x, y, out_asset) = if in_a > 0 { (in_a, ra, rb, p.b) } else { (in_b, rb, ra, p.a) };
            require!(x > 0 && y > 0, "the pool is empty");
            let after_fee = mul_div(amount, 10_000 - p.fee_bps as i128, 10_000);
            let out = mul_div(after_fee, y, x + after_fee);
            require!(out > 0 && out >= min_out, "less out than the floor");
            value::pay_caller(&out_asset, out).unwrap_or_else(|_| abort("pay"));
            emit(&topic("swapped"), &Writer::new().i128(amount).i128(out).finish());
            ret(&out.to_le_bytes());
        }
        3 => ret(&Writer::new().i128(ra).i128(rb).i128(p.lp).u32(p.fee_bps).finish()),
        _ => abort("unknown action"),
    }
}
