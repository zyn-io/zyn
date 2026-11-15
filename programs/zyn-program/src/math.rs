//! Fixed-point arithmetic for value: every intermediate product held in 256
//! bits, so `a·b/c` and `√(a·b)` are exact (rounded down) for any amounts
//! the ledger holds. Amounts are 18-decimal; their products overflow 128 bits
//! (5·10¹⁹ × 10²⁰ already does), which is what these are for.

/// `a × b` as (high, low) 128-bit halves.
pub fn mul_wide(a: u128, b: u128) -> (u128, u128) {
    let (a1, a0) = (a >> 64, a & u64::MAX as u128);
    let (b1, b0) = (b >> 64, b & u64::MAX as u128);
    let p00 = a0 * b0;
    let p01 = a0 * b1;
    let p10 = a1 * b0;
    let p11 = a1 * b1;
    let mid = (p00 >> 64) + (p01 & u64::MAX as u128) + (p10 & u64::MAX as u128);
    let lo = (p00 & u64::MAX as u128) | (mid << 64);
    let hi = p11 + (p01 >> 64) + (p10 >> 64) + (mid >> 64);
    (hi, lo)
}

/// `⌊a·b / c⌋`, or `None` if `c` is zero or the result does not fit.
pub fn mul_div(a: u128, b: u128, c: u128) -> Option<u128> {
    if c == 0 {
        return None;
    }
    let (hi, lo) = mul_wide(a, b);
    if hi >= c {
        return None;
    }
    // Long division of the 256-bit product by c, a bit at a time.
    let (mut rem, mut q) = (hi, 0u128);
    for i in (0..128).rev() {
        let carry = rem >> 127;
        rem = (rem << 1) | ((lo >> i) & 1);
        q <<= 1;
        if carry == 1 || rem >= c {
            rem = rem.wrapping_sub(c);
            q |= 1;
        }
    }
    Some(q)
}

/// `⌊√(a·b)⌋`: the geometric mean, as a pool's first shares are minted.
pub fn sqrt_mul(a: u128, b: u128) -> u128 {
    let target = mul_wide(a, b);
    let le = |x: u128| {
        let sq = mul_wide(x, x);
        sq.0 < target.0 || (sq.0 == target.0 && sq.1 <= target.1)
    };
    // The answer fits in 128 bits; binary search its bits from the top.
    let mut x = 0u128;
    for i in (0..128).rev() {
        let y = x | (1u128 << i);
        if le(y) {
            x = y;
        }
    }
    x
}

/// [`mul_div`] for signed amounts that must not be negative: `None` if one is.
pub fn mul_div_i(a: i128, b: i128, c: i128) -> Option<i128> {
    if a < 0 || b < 0 || c <= 0 {
        return None;
    }
    let q = mul_div(a as u128, b as u128, c as u128)?;
    i128::try_from(q).ok()
}
