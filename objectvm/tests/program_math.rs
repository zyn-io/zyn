//! `programs/zyn-program/src/math.rs`, run on the host: the 256-bit
//! arithmetic programs use for value, against independent arithmetic.

#[path = "../../programs/zyn-program/src/math.rs"]
mod math;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn u128(&mut self) -> u128 {
        let bits = self.next() % 129;
        let v = ((self.next() as u128) << 64) | self.next() as u128;
        if bits == 128 { v } else { v & ((1u128 << bits) - 1) }
    }
}

/// a × b as four 64-bit limbs, little-endian, by schoolbook on u64 halves.
fn limbs(a: u128, b: u128) -> [u64; 4] {
    let a = [a as u64, (a >> 64) as u64];
    let b = [b as u64, (b >> 64) as u64];
    let mut r = [0u128; 4];
    for i in 0..2 {
        let mut carry = 0u128;
        for j in 0..2 {
            let t = r[i + j] + (a[i] as u128) * (b[j] as u128) + carry;
            r[i + j] = t & u64::MAX as u128;
            carry = t >> 64;
        }
        r[i + 2] += carry;
    }
    [r[0] as u64, r[1] as u64, r[2] as u64, r[3] as u64]
}

#[test]
fn mul_wide_is_the_full_product() {
    let mut g = Rng(7);
    for _ in 0..200_000 {
        let (a, b) = (g.u128(), g.u128());
        let (hi, lo) = math::mul_wide(a, b);
        let l = limbs(a, b);
        assert_eq!((lo as u64, (lo >> 64) as u64, hi as u64, (hi >> 64) as u64), (l[0], l[1], l[2], l[3]), "{a} × {b}");
    }
    assert_eq!(math::mul_wide(u128::MAX, u128::MAX), (u128::MAX - 1, 1));
}

#[test]
fn mul_div_is_exact_and_refuses_what_does_not_fit() {
    let mut g = Rng(11);
    for _ in 0..100_000 {
        let (a, b, c) = (g.u128(), g.u128(), g.u128().max(1));
        match (a.checked_mul(b), math::mul_div(a, b, c)) {
            (Some(p), q) => assert_eq!(q, Some(p / c), "{a}·{b}/{c}"),
            (None, Some(q)) => {
                // q·c ≤ a·b < (q+1)·c, compared in 256 bits.
                let lt = |x: (u128, u128), y: (u128, u128)| x.0 < y.0 || (x.0 == y.0 && x.1 < y.1);
                let ab = math::mul_wide(a, b);
                let qc = math::mul_wide(q, c);
                assert!(!lt(ab, qc), "q·c above a·b");
                let next = math::mul_wide(q + 1, c);
                assert!(lt(ab, next), "(q+1)·c not above a·b");
            }
            (None, None) => assert!(math::mul_wide(a, b).0 >= c, "refused only when it does not fit"),
        }
    }
    assert_eq!(math::mul_div(5, 7, 0), None);
    // The pool case that overflows 128 bits.
    let w = 1_000_000_000_000_000_000u128;
    assert_eq!(math::mul_div(50 * w, 100 * w, 25 * w), Some(200 * w));
}

#[test]
fn sqrt_mul_is_the_floor_of_the_geometric_mean() {
    let mut g = Rng(13);
    for _ in 0..20_000 {
        let (a, b) = (g.u128(), g.u128());
        let r = math::sqrt_mul(a, b);
        let le = |x: u128| { let s = math::mul_wide(x, x); let t = math::mul_wide(a, b); s.0 < t.0 || (s.0 == t.0 && s.1 <= t.1) };
        assert!(le(r), "r² above a·b");
        assert!(r == u128::MAX || !le(r + 1), "(r+1)² not above a·b");
    }
    let w = 1_000_000_000_000_000_000u128;
    assert_eq!(math::sqrt_mul(50 * w, 100 * w), 70_710_678_118_654_752_440);
    assert_eq!(math::mul_div_i(-1, 2, 3), None);
}
