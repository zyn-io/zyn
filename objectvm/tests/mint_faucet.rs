//! `Op::Mint` is the devnet faucet: an object from nothing, on the operator's
//! word. Mainnet issues only against deposits, so the faucet is closed there
//! (LF-9). No mainnet record has ever been one, so no sealed root moves.

use objectvm::{Limits, ObjectVm, Op, Receipt};
use zyn_vm::spec::MicrochainVm;
use zyn_vm::Fixed;

fn mint() -> Op {
    Op::Mint { asset: [3; 32], amount: Fixed::whole(1_000), owner: [7; 32], nonce: [5; 32] }
}

#[test]
fn the_faucet_is_closed_on_mainnet() {
    let mut vm = ObjectVm::genesis(26460, Limits { max_io: 16 });
    assert_eq!(vm.apply(1, &mint()), vec![Receipt::Refused("Mint is the devnet faucet; mainnet issues only against deposits")]);
    assert!(vm.live.is_empty(), "nothing was created");
}

#[test]
fn the_faucet_stays_open_on_testnet() {
    let mut vm = ObjectVm::genesis(212, Limits { max_io: 16 });
    assert!(matches!(vm.apply(1, &mint())[0], Receipt::Minted { .. }));
}
