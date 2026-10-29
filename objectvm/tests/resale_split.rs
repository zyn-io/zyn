//! `resale_split` multiplied before dividing, so a large enough sale or fee
//! overflowed — and with `overflow-checks` on in release, a panic under the
//! node's lock halts every replica at that seq (LF-13). It now splits without
//! the product, and gives the same parts wherever the old one did not panic.

use objectvm::market::resale_split;
use zyn_vm::Fixed;

fn old(taken: i128) -> (i128, i128, i128) {
    let to_floor = taken * 40 / 100;
    let to_creator = taken * 10 / 100;
    (taken - to_floor - to_creator, to_floor, to_creator)
}

#[test]
fn the_same_parts_as_before() {
    let mut x: i128 = 1;
    let mut samples = vec![0, 1, 99, 100, 101, 12_345_678_901, -7, -101];
    while x < i128::MAX / 400 {
        samples.extend([x, x + 37, x * 3 + 11]);
        x = x * 7 + 3;
    }
    for t in samples {
        let (a, b, c) = resale_split(Fixed(t));
        assert_eq!((a.0, b.0, c.0), old(t), "{t}");
    }
}

#[test]
fn the_largest_amounts_split_without_a_panic() {
    for t in [i128::MAX, i128::MAX - 1, i128::MAX / 40 + 1, i128::MIN + 1] {
        let (a, b, c) = resale_split(Fixed(t));
        assert_eq!(a.0 + b.0 + c.0, t, "the parts add up to {t}");
        assert!(b.0.abs() <= t.abs() / 100 * 40 + 40 && c.0.abs() <= t.abs() / 10 + 10);
    }
}
