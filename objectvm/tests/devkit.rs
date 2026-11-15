//! `objectvm::devkit`, as a program author would use it.

use objectvm::devkit::{DevChain, DevError};
use objectvm::programs::program_asset;

fn elf(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/programs/{name}.elf", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn a_program_author_tests_a_vault_in_a_few_lines() {
    let w = DevChain::WAD;
    let mut c = DevChain::new();
    let alice = c.account(1);
    c.mint(alice, DevChain::ZEC, 10);
    let vault = c.deploy(alice, &elf("vault"), &[]).unwrap();
    let out = c.call(alice, vault, &[0], &[(DevChain::ZEC, 4 * w)]).unwrap();
    assert_eq!(out.events.len(), 1);
    c.redeem(alice, &out.claims);
    assert_eq!(c.balance(alice, program_asset(&vault, &DevChain::ZEC)), 4 * w);
    let v = c.view(vault, &[&[2u8][..], &DevChain::ZEC].concat()).unwrap();
    assert_eq!(i128::from_le_bytes(v[..16].try_into().unwrap()), 4 * w);
    // A failure comes back with the program's own words.
    match c.call(alice, vault, &[1, 0], &[]) {
        Err(DevError::Failed { message, .. }) => assert_eq!(message, "the input is too short"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn storage_has_a_price_when_the_terms_say_so() {
    let mut c = DevChain::with_terms(zyn_vm::Fixed(1_000_000_000_000), zyn_vm::Fixed::ZERO, 20_000_000);
    let bob = c.account(2);
    c.mint(bob, DevChain::ZEC, 1);
    let before = c.balance(bob, DevChain::ZEC);
    c.deploy(bob, &elf("counter"), &[]).unwrap();
    assert!(c.balance(bob, DevChain::ZEC) < before, "the deploy was paid for");
}
