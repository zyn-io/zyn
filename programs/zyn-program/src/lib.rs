//! Write a Zyn program.
//!
//! A Zyn program is a `riscv32im` ELF that the object ledger runs when it is
//! deployed (`init`), called (`call`) or asked (`view`). This crate is
//! everything such a program needs and nothing it does not: the host
//! interface as safe functions, a heap, a panic handler, and a small codec.
//!
//! ```ignore
//! #![no_std]
//! #![no_main]
//! use zyn_program::prelude::*;
//!
//! entry!(main);
//!
//! fn main() {
//!     let n = storage::get_u64(b"n").unwrap_or(0) + 1;
//!     storage::set_u64(b"n", n);
//!     ret(&n.to_le_bytes());
//! }
//! ```
//!
//! Build with `cargo build --release` inside the `programs` workspace (its
//! `.cargo/config.toml` sets the target and the linker script).
//!
//! # The rules a program lives by
//!
//! - **It returns or it fails, and failing undoes everything.** A program that
//!   returns from `main` succeeded. [`abort`], a panic, a fault or running out
//!   of cycles fails the whole intent: every write, payment and event of every
//!   program in it is dropped, and the caller's notes are not spent.
//! - **What it holds is what was attached, minted, or paid to it.** It cannot
//!   reach a holder's notes. [`value::attached`] says what this call brought.
//! - **It pays accounts with claims.** [`value::pay_caller`] makes a claim the
//!   signing account redeems; [`value::pay_account`] makes one under a
//!   reference you tell the recipient.
//! - **It cannot be re-entered.** A program that is already running in this
//!   intent cannot be called again until it returns.
//! - **No floats, no clock, no randomness.** `context::epoch()` is the ledger's
//!   epoch; anything random must come from inputs (commit and reveal).

#![no_std]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

pub mod codec;
pub mod math;
mod rt;

pub use rt::{heap_used, sys};

/// 32-byte ids: accounts, programs, assets, hashes.
pub type Hash = [u8; 32];
pub type Address = [u8; 32];
pub type Asset = [u8; 32];

/// One whole unit of any asset: amounts are 18-decimal fixed point.
pub const WAD: i128 = 1_000_000_000_000_000_000;

/// Syscall numbers. The same table as `objectvm::programs::abi`.
pub mod abi {
    pub const HALT: u32 = 0;
    pub const INPUT_LEN: u32 = 1;
    pub const INPUT_READ: u32 = 2;
    pub const RETURN: u32 = 3;
    pub const ABORT: u32 = 4;
    pub const EMIT: u32 = 5;
    pub const STORAGE_GET: u32 = 10;
    pub const STORAGE_SET: u32 = 11;
    pub const STORAGE_DEL: u32 = 12;
    pub const CONTEXT: u32 = 20;
    pub const INFO: u32 = 21;
    pub const ATTACHED: u32 = 22;
    pub const BALANCE: u32 = 30;
    pub const TRANSFER: u32 = 31;
    pub const MINT: u32 = 32;
    pub const BURN: u32 = 33;
    pub const ASSET_OF: u32 = 34;
    pub const CALL: u32 = 40;
    pub const RETURN_READ: u32 = 41;
    pub const CREATE: u32 = 42;
    pub const PROGRAM_CODE: u32 = 43;
    pub const SHA256: u32 = 50;
    pub const KECCAK256: u32 = 51;
    pub const ED25519_VERIFY: u32 = 52;
    pub const SECP256K1_RECOVER: u32 = 53;
    pub const PRICE: u32 = 60;

    pub const CTX_SELF: u32 = 0;
    pub const CTX_CALLER: u32 = 1;
    pub const CTX_ORIGIN: u32 = 2;
    pub const CTX_CODE: u32 = 3;

    pub const INFO_EPOCH: u32 = 0;
    pub const INFO_SEQ: u32 = 1;
    pub const INFO_CHAIN: u32 = 2;
    pub const INFO_CALLER_KIND: u32 = 3;
    pub const INFO_DEPTH: u32 = 4;
    pub const INFO_CYCLES_LEFT: u32 = 5;
    pub const INFO_ZCASH_HEIGHT: u32 = 6;
    pub const INFO_ATTACHED: u32 = 7;
    pub const INFO_ENTRY: u32 = 8;

    pub const ENTRY_CALL: u32 = 0;
    pub const ENTRY_INIT: u32 = 1;
    pub const ENTRY_VIEW: u32 = 2;

    pub const TO_CALLER: u32 = 0;
    pub const TO_ACCOUNT: u32 = 1;
    pub const TO_PROGRAM: u32 = 2;

    pub const OK: u32 = 0;
    pub const INSUFFICIENT: u32 = 1;
    pub const BAD_RECIPIENT: u32 = 2;
    pub const BAD_AMOUNT: u32 = 3;
    pub const OVERFLOW: u32 = 4;
    pub const NOT_ISSUER: u32 = 5;
    pub const ABSENT: u32 = u32::MAX;
}

/// Declare the program's `main`. It runs for every entry; ask
/// [`context::entry`] which one.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[no_mangle]
        pub extern "C" fn __zyn_main() {
            let f: fn() = $main;
            f();
        }
    };
}

fn p<T>(x: &T) -> u32 {
    x as *const T as u32
}

fn ps(x: &[u8]) -> u32 {
    x.as_ptr() as u32
}

/// Output buffers are passed mutably: the host writes through them.
fn pm<T>(x: &mut T) -> u32 {
    x as *mut T as u32
}

fn pms(x: &mut [u8]) -> u32 {
    x.as_mut_ptr() as u32
}

/// The call's input, whole.
pub fn input() -> Vec<u8> {
    let n = sys(abi::INPUT_LEN, [0; 6]).0 as usize;
    let mut v = vec![0u8; n];
    if n > 0 {
        sys(abi::INPUT_READ, [pms(&mut v), 0, n as u32, 0, 0, 0]);
    }
    v
}

/// What this call returns to its caller (the last call wins).
pub fn ret(data: &[u8]) {
    sys(abi::RETURN, [ps(data), data.len() as u32, 0, 0, 0, 0]);
}

/// Fail the intent with a message (at most 96 bytes are kept).
pub fn abort(message: &str) -> ! {
    abort_with(1, message)
}

/// Fail with a status of your own (non-zero) and a message.
pub fn abort_with(code: u32, message: &str) -> ! {
    sys(abi::ABORT, [message.as_ptr() as u32, message.len() as u32, code.max(1), 0, 0, 0]);
    rt::halt(code.max(1))
}

/// `require!(cond, "message")`: abort unless `cond`.
#[macro_export]
macro_rules! require {
    ($cond:expr, $msg:expr) => {
        if !$cond {
            $crate::abort($msg)
        }
    };
}

/// An event for indexers, in the receipt: a 32-byte topic and data.
pub fn emit(topic: &Hash, data: &[u8]) {
    sys(abi::EMIT, [p(topic), ps(data), data.len() as u32, 0, 0, 0]);
}

/// A topic from a name: `sha256(name)`.
pub fn topic(name: &str) -> Hash {
    crypto::sha256(name.as_bytes())
}

/// This program's key-value store. Keys are at most 64 bytes, values 8 KiB;
/// every byte stored counts against the program's allowance.
pub mod storage {
    use super::*;

    pub fn get(key: &[u8]) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; 256];
        let cap = buf.len() as u32;
        let n = sys(abi::STORAGE_GET, [ps(key), key.len() as u32, pms(&mut buf), cap, 0, 0]).0;
        if n == abi::ABSENT {
            return None;
        }
        let n = n as usize;
        if n > buf.len() {
            buf = vec![0u8; n];
            sys(abi::STORAGE_GET, [ps(key), key.len() as u32, pms(&mut buf), n as u32, 0, 0]);
        }
        buf.truncate(n);
        Some(buf)
    }

    /// Write `value` at `key`. Aborts if the program's storage is full.
    pub fn set(key: &[u8], value: &[u8]) {
        sys(abi::STORAGE_SET, [ps(key), key.len() as u32, ps(value), value.len() as u32, 0, 0]);
    }

    /// Remove `key`; whether it held anything.
    pub fn remove(key: &[u8]) -> bool {
        sys(abi::STORAGE_DEL, [ps(key), key.len() as u32, 0, 0, 0, 0]).0 == 1
    }

    pub fn get_u64(key: &[u8]) -> Option<u64> {
        get(key).and_then(|v| Some(u64::from_le_bytes(v.get(..8)?.try_into().ok()?)))
    }

    pub fn set_u64(key: &[u8], v: u64) {
        set(key, &v.to_le_bytes())
    }

    pub fn get_i128(key: &[u8]) -> Option<i128> {
        get(key).and_then(|v| Some(i128::from_le_bytes(v.get(..16)?.try_into().ok()?)))
    }

    pub fn set_i128(key: &[u8], v: i128) {
        set(key, &v.to_le_bytes())
    }

    pub fn get_hash(key: &[u8]) -> Option<Hash> {
        get(key).and_then(|v| v.get(..32)?.try_into().ok())
    }

    /// A key made of a prefix and an id: `prefix ‖ id`, for maps.
    pub fn key(prefix: &[u8], id: &[u8]) -> Vec<u8> {
        let mut k = Vec::with_capacity(prefix.len() + id.len());
        k.extend_from_slice(prefix);
        k.extend_from_slice(id);
        k
    }
}

/// Who and when.
pub mod context {
    use super::*;

    /// Why the program is running.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Entry {
        /// A `Call` intent, or another program's `call`.
        Call,
        /// Its deploy (or creation by another program).
        Init,
        /// A read-only view: writes, payments and events abort. Nobody
        /// signed it: `caller()` and `origin()` are the zero account.
        View,
    }

    fn ctx(which: u32) -> Hash {
        let mut h = [0u8; 32];
        sys(abi::CONTEXT, [which, pm(&mut h), 0, 0, 0, 0]);
        h
    }

    fn info(which: u32) -> u64 {
        let (lo, hi) = sys(abi::INFO, [which, 0, 0, 0, 0, 0]);
        lo as u64 | ((hi as u64) << 32)
    }

    /// This program's address.
    pub fn this() -> Address {
        ctx(abi::CTX_SELF)
    }

    /// The account or program that called this one.
    pub fn caller() -> Hash {
        ctx(abi::CTX_CALLER)
    }

    /// Whether the caller is a program rather than an account.
    pub fn caller_is_program() -> bool {
        info(abi::INFO_CALLER_KIND) == 1
    }

    /// The account that signed the intent, however deep this call is.
    pub fn origin() -> Hash {
        ctx(abi::CTX_ORIGIN)
    }

    /// The id of the code running now.
    pub fn code() -> Hash {
        ctx(abi::CTX_CODE)
    }

    pub fn epoch() -> u64 {
        info(abi::INFO_EPOCH)
    }

    pub fn seq() -> u64 {
        info(abi::INFO_SEQ)
    }

    pub fn chain() -> u32 {
        info(abi::INFO_CHAIN) as u32
    }

    /// 0 when an intent called this program directly.
    pub fn depth() -> u32 {
        info(abi::INFO_DEPTH) as u32
    }

    pub fn cycles_left() -> u64 {
        info(abi::INFO_CYCLES_LEFT)
    }

    /// The Zcash height the ledger last recorded (0 if it has none).
    pub fn zcash_height() -> u64 {
        info(abi::INFO_ZCASH_HEIGHT)
    }

    pub fn entry() -> Entry {
        match info(abi::INFO_ENTRY) as u32 {
            abi::ENTRY_INIT => Entry::Init,
            abi::ENTRY_VIEW => Entry::View,
            _ => Entry::Call,
        }
    }
}

/// Value: what this program holds, receives, pays, issues.
pub mod value {
    use super::*;

    /// Why a payment did not happen.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum PayError {
        Insufficient,
        BadRecipient,
        BadAmount,
        Overflow,
        NotIssuer,
    }

    fn result(code: u32) -> Result<(), PayError> {
        match code {
            abi::OK => Ok(()),
            abi::INSUFFICIENT => Err(PayError::Insufficient),
            abi::BAD_RECIPIENT => Err(PayError::BadRecipient),
            abi::BAD_AMOUNT => Err(PayError::BadAmount),
            abi::NOT_ISSUER => Err(PayError::NotIssuer),
            _ => Err(PayError::Overflow),
        }
    }

    /// What this call brought: each asset once, above nothing. It is already
    /// in this program's balance.
    pub fn attached() -> Vec<(Asset, i128)> {
        let n = {
            let (lo, _) = sys(abi::INFO, [abi::INFO_ATTACHED, 0, 0, 0, 0, 0]);
            lo
        };
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            let mut buf = [0u8; 48];
            sys(abi::ATTACHED, [i, pm(&mut buf), 0, 0, 0, 0]);
            let mut a = [0u8; 32];
            a.copy_from_slice(&buf[..32]);
            out.push((a, i128::from_le_bytes(buf[32..].try_into().unwrap())));
        }
        out
    }

    /// How much of `asset` came with this call (0 if none).
    pub fn attached_of(asset: &Asset) -> i128 {
        attached().iter().find(|(a, _)| a == asset).map_or(0, |(_, v)| *v)
    }

    pub fn balance(asset: &Asset) -> i128 {
        let mut buf = [0u8; 16];
        sys(abi::BALANCE, [p(asset), pm(&mut buf), 0, 0, 0, 0]);
        i128::from_le_bytes(buf)
    }

    fn transfer(asset: &Asset, amount: i128, kind: u32, to: &Hash, reference: &Hash) -> Result<(), PayError> {
        let a = amount.to_le_bytes();
        result(sys(abi::TRANSFER, [p(asset), ps(&a), kind, p(to), p(reference), 0]).0)
    }

    /// Pay whoever called: a claim for an account (redeemed from the call's
    /// nonce), a balance for a program.
    pub fn pay_caller(asset: &Asset, amount: i128) -> Result<(), PayError> {
        transfer(asset, amount, abi::TO_CALLER, &[0; 32], &[0; 32])
    }

    /// Pay `account` a claim it finds under `pay_id(this, account,
    /// reference)`: tell it the reference.
    pub fn pay_account(asset: &Asset, amount: i128, account: &Hash, reference: &Hash) -> Result<(), PayError> {
        transfer(asset, amount, abi::TO_ACCOUNT, account, reference)
    }

    /// Move a balance to another program.
    pub fn pay_program(asset: &Asset, amount: i128, program: &Address) -> Result<(), PayError> {
        transfer(asset, amount, abi::TO_PROGRAM, program, &[0; 32])
    }

    /// Issue `amount` of this program's asset `tag` to this program. Returns
    /// the asset's id (`asset_of(this(), tag)`).
    pub fn mint(tag: &Hash, amount: i128) -> Result<Asset, PayError> {
        let a = amount.to_le_bytes();
        let mut asset = [0u8; 32];
        result(sys(abi::MINT, [p(tag), ps(&a), pm(&mut asset), 0, 0, 0]).0)?;
        Ok(asset)
    }

    /// Destroy `amount` of an asset this program issued, from its balance.
    pub fn burn(asset: &Asset, amount: i128) -> Result<(), PayError> {
        let a = amount.to_le_bytes();
        result(sys(abi::BURN, [p(asset), ps(&a), 0, 0, 0, 0]).0)
    }

    /// The asset `program` issues under `tag`.
    pub fn asset_of(program: &Address, tag: &Hash) -> Asset {
        let mut out = [0u8; 32];
        sys(abi::ASSET_OF, [p(program), p(tag), pm(&mut out), 0, 0, 0]);
        out
    }
}

/// Other programs.
pub mod programs {
    use super::*;

    fn last(n: u32) -> Vec<u8> {
        let mut v = vec![0u8; n as usize];
        if n > 0 {
            sys(abi::RETURN_READ, [pms(&mut v), 0, n, 0, 0, 0]);
        }
        v
    }

    /// Call `target` with `input`, moving `attach` from this program's
    /// balance to it first. Returns what it returned. If it fails, this
    /// intent fails: there is nothing to catch.
    pub fn call(target: &Address, input: &[u8], attach: &[(Asset, i128)]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(attach.len() * 48);
        for (a, v) in attach {
            buf.extend_from_slice(a);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        let n = sys(abi::CALL, [p(target), ps(input), input.len() as u32, ps(&buf), attach.len() as u32, 0]).0;
        last(n)
    }

    /// Create a program from uploaded code at `program_address(this, salt)`,
    /// giving it `allowance` bytes of this program's storage, and run its init.
    pub fn create(code: &Hash, salt: &Hash, init: &[u8], allowance: u32) -> (Address, Vec<u8>) {
        let mut addr = [0u8; 32];
        let n = sys(abi::CREATE, [p(code), p(salt), ps(init), init.len() as u32, allowance, pm(&mut addr)]).0;
        (addr, last(n))
    }

    /// The code `program` runs, if it exists.
    pub fn code_of(program: &Address) -> Option<Hash> {
        let mut out = [0u8; 32];
        (sys(abi::PROGRAM_CODE, [p(program), pm(&mut out), 0, 0, 0, 0]).0 == 1).then_some(out)
    }
}

/// Hashes and signatures, run by the host.
pub mod crypto {
    use super::*;

    pub fn sha256(data: &[u8]) -> Hash {
        let mut out = [0u8; 32];
        sys(abi::SHA256, [ps(data), data.len() as u32, pm(&mut out), 0, 0, 0]);
        out
    }

    pub fn keccak256(data: &[u8]) -> Hash {
        let mut out = [0u8; 32];
        sys(abi::KECCAK256, [ps(data), data.len() as u32, pm(&mut out), 0, 0, 0]);
        out
    }

    /// Strict Ed25519 verification.
    pub fn ed25519_verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
        sys(abi::ED25519_VERIFY, [p(public_key), ps(message), message.len() as u32, p(signature), 0, 0]).0 == 1
    }

    /// The Ethereum address that signed `hash` (`r ‖ s`, recovery id 0/1 or
    /// 27/28; high-s refused).
    pub fn secp256k1_recover(hash: &Hash, signature: &[u8; 64], recovery: u8) -> Option<[u8; 20]> {
        let mut out = [0u8; 20];
        (sys(abi::SECP256K1_RECOVER, [p(hash), p(signature), recovery as u32, pm(&mut out), 0, 0]).0 == 1).then_some(out)
    }
}

/// Prices the operator posts for lending (`LendPrices`), in USD, 18 decimals.
/// Trusted as the operator is; a program that needs another source verifies
/// signed data with [`crypto`].
pub mod oracle {
    use super::*;

    pub fn price(asset: &Asset) -> Option<i128> {
        let mut out = [0u8; 16];
        (sys(abi::PRICE, [p(asset), pm(&mut out), 0, 0, 0, 0]).0 == 1).then(|| i128::from_le_bytes(out))
    }
}

pub mod prelude {
    pub use crate::codec::{Reader, Writer};
    pub use crate::math;
    pub use crate::context::{self, Entry};
    pub use crate::{abort, abort_with, crypto, emit, entry, input, oracle, programs, require, ret, storage, topic, value, Address, Asset, Hash, WAD};
    pub use alloc::vec;
    pub use alloc::vec::Vec;
}
