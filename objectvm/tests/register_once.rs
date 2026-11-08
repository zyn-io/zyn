//! One viewing key per account (review M3), from `register_once_from(chain)`.
//!
//! Before the gate a second `Register` overwrote the first, so a taken
//! operator with any two treasury custodians could point every note sealed to
//! the treasury at a key of its own. From the gate the same key again is a
//! no-op and another key is refused. Earlier epochs keep the old rule, so a
//! journal written before it replays to the same state.

use objectvm::{Limits, ObjectVm, Op, Receipt};
use zyn_vm::program;
use zyn_vm::spec::{AccountId, MicrochainVm};

const TREASURY: AccountId = [0x7E; 32];

fn register(vm: &mut ObjectVm, epoch: u64, key: u8) -> Receipt {
    vm.apply(epoch, &Op::Register { account: TREASURY, program: program::register_viewing_key(), viewing: [key; 32] })
        .into_iter()
        .next()
        .unwrap()
}

#[test]
fn from_the_gate_a_second_key_is_refused_and_the_same_key_is_a_no_op() {
    // Chain 7 is not a live chain: the rule holds from genesis.
    assert_eq!(objectvm::register_once_from(7), 0);
    let mut vm = ObjectVm::genesis(7, Limits { max_io: 8 });
    assert_eq!(register(&mut vm, 1, 0x11), Receipt::Registered { account: TREASURY });
    let root = vm.state_root();
    assert_eq!(register(&mut vm, 2, 0xEE), Receipt::Refused("that account's viewing key is registered already"));
    assert_eq!(vm.viewing.get(&TREASURY), Some(&[0x11; 32]));
    assert_eq!(register(&mut vm, 3, 0x11), Receipt::Registered { account: TREASURY });
    assert_eq!(vm.viewing.get(&TREASURY), Some(&[0x11; 32]));
    assert_eq!(vm.state_root(), root, "neither the refusal nor the repeat changed the state");
}

#[test]
fn the_live_chains_keep_the_old_rule_until_their_gate() {
    for chain in [26460u32, 212] {
        assert_eq!(objectvm::register_once_from(chain), u64::MAX);
        let mut vm = ObjectVm::genesis(chain, Limits { max_io: 8 });
        assert_eq!(register(&mut vm, 1, 0x11), Receipt::Registered { account: TREASURY });
        // As before: overwritten. A journal holding this replays unchanged.
        assert_eq!(register(&mut vm, 2, 0xEE), Receipt::Registered { account: TREASURY });
        assert_eq!(vm.viewing.get(&TREASURY), Some(&[0xEE; 32]));
    }
}
