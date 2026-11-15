//! `zyn-rv` — the rv32im machine a Zyn program runs on.
//!
//! A Zyn program is a `riscv32im` ELF (ZVM.md, DECISIONS §2.5). This crate is
//! the whole machine: 32 registers, a program counter, one flat bounded
//! memory, a cycle budget, and `ecall` handed to the host. Nothing else.
//!
//! # Why every choice here is about replay
//!
//! The sequencer and every replica run the same program over the same input
//! and must arrive at the same registers, the same memory and the same cycle
//! count, or they disagree about the state root. So:
//!
//! - **No floating point.** rv32im has no `F` or `D`: a float instruction is an
//!   illegal instruction, and illegal instructions fault (S1 by absence).
//! - **One cycle per instruction**, plus what the host charges for an `ecall`.
//!   The count is part of the result: a program that runs out of cycles fails
//!   at the same instruction on every machine.
//! - **No panics on input** (S10). Every memory access is bounds-checked, every
//!   division follows the ISA's defined result for zero and overflow, and an
//!   ELF is parsed as untrusted bytes. A fault is a value, not an unwind.
//! - **Memory below [`GUARD`] is unmapped**, so a null pointer faults instead of
//!   reading the program's own code.
//! - **Misaligned loads and stores are allowed** and assembled byte by byte:
//!   the ISA permits either trapping or handling them, and handling them the
//!   same way everywhere is the deterministic choice that also keeps
//!   `#[repr(packed)]` guest code working.
//! - **Instruction fetch must be 4-byte aligned**: there is no `C` extension.
//!
//! What is not here: CSRs, interrupts, privilege levels, atomics, compressed
//! instructions. `fence` is a no-op (one hart, no devices); `ebreak` faults.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

pub mod elf;

/// Addresses below this are unmapped: a null or near-null pointer faults.
pub const GUARD: u32 = 0x1000;

/// Why a run stopped without halting.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    /// The cycle budget ran out.
    OutOfCycles,
    /// A load, store or copy touched memory outside `[GUARD, size)`.
    Memory { addr: u32 },
    /// The program counter is not 4-aligned or not in memory.
    Fetch { pc: u32 },
    /// A word that is not an rv32im instruction (floats, CSRs, atomics...).
    Illegal { pc: u32, word: u32 },
    /// `ebreak`: a guest's deliberate trap.
    Breakpoint { pc: u32 },
    /// The host refused an `ecall`. The code is the host's.
    Host(u32),
}

/// What the host says after an `ecall`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Control {
    /// Carry on at the next instruction.
    Continue,
    /// Stop the run with this status.
    Halt(u32),
}

/// What a program calls out to. `ecall` with the syscall number in `a7` and
/// arguments in `a0`..`a5`; the host writes results back into registers and
/// may charge cycles with [`Cpu::charge`].
pub trait Host {
    fn ecall(&mut self, cpu: &mut Cpu) -> Result<Control, Fault>;
}

/// Flat memory `[0, size)`, of which `[0, GUARD)` faults.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Memory {
    bytes: Vec<u8>,
}

impl Memory {
    /// `size` is rounded down to a multiple of 16 and must exceed [`GUARD`].
    pub fn new(size: u32) -> Option<Memory> {
        let size = size & !15;
        if size <= GUARD {
            return None;
        }
        Some(Memory { bytes: vec![0u8; size as usize] })
    }

    pub fn size(&self) -> u32 {
        self.bytes.len() as u32
    }

    fn range(&self, addr: u32, len: u32) -> Result<core::ops::Range<usize>, Fault> {
        let end = addr.checked_add(len).ok_or(Fault::Memory { addr })?;
        if addr < GUARD || end as usize > self.bytes.len() {
            return Err(Fault::Memory { addr });
        }
        Ok(addr as usize..end as usize)
    }

    /// `len` bytes at `addr`, or a fault. A zero-length read at any mapped
    /// address (or at the very end) succeeds.
    pub fn slice(&self, addr: u32, len: u32) -> Result<&[u8], Fault> {
        if len == 0 {
            return Ok(&[]);
        }
        let r = self.range(addr, len)?;
        Ok(&self.bytes[r])
    }

    pub fn slice_mut(&mut self, addr: u32, len: u32) -> Result<&mut [u8], Fault> {
        if len == 0 {
            return Ok(&mut []);
        }
        let r = self.range(addr, len)?;
        Ok(&mut self.bytes[r])
    }

    /// Copy `data` to `addr`.
    pub fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), Fault> {
        let len = u32::try_from(data.len()).map_err(|_| Fault::Memory { addr })?;
        self.slice_mut(addr, len)?.copy_from_slice(data);
        Ok(())
    }

    /// `len` bytes from `addr`, copied out.
    pub fn read(&self, addr: u32, len: u32) -> Result<Vec<u8>, Fault> {
        Ok(self.slice(addr, len)?.to_vec())
    }

    pub fn read_array<const N: usize>(&self, addr: u32) -> Result<[u8; N], Fault> {
        let s = self.slice(addr, N as u32)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }

    fn load(&self, addr: u32, n: u32) -> Result<u32, Fault> {
        let s = self.slice(addr, n)?;
        let mut v = 0u32;
        for (i, b) in s.iter().enumerate() {
            v |= (*b as u32) << (8 * i);
        }
        Ok(v)
    }

    fn store(&mut self, addr: u32, n: u32, v: u32) -> Result<(), Fault> {
        let s = self.slice_mut(addr, n)?;
        for (i, b) in s.iter_mut().enumerate() {
            *b = (v >> (8 * i)) as u8;
        }
        Ok(())
    }

    pub fn load_u32(&self, addr: u32) -> Result<u32, Fault> {
        self.load(addr, 4)
    }

    pub fn store_u32(&mut self, addr: u32, v: u32) -> Result<(), Fault> {
        self.store(addr, 4, v)
    }
}

/// Register numbers the host reads and writes.
pub mod reg {
    pub const ZERO: usize = 0;
    pub const RA: usize = 1;
    pub const SP: usize = 2;
    pub const GP: usize = 3;
    pub const A0: usize = 10;
    pub const A1: usize = 11;
    pub const A2: usize = 12;
    pub const A3: usize = 13;
    pub const A4: usize = 14;
    pub const A5: usize = 15;
    pub const A6: usize = 16;
    pub const A7: usize = 17;
}

/// One hart.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Cpu {
    pub regs: [u32; 32],
    pub pc: u32,
    pub mem: Memory,
    /// Cycles still allowed. A run that needs one more faults with
    /// [`Fault::OutOfCycles`].
    pub cycles_left: u64,
    /// Cycles spent so far, instructions and host charges together.
    pub cycles_used: u64,
}

impl Cpu {
    /// A hart at `entry` with the stack pointer at the top of memory.
    pub fn new(mem: Memory, entry: u32, cycles: u64) -> Cpu {
        let mut regs = [0u32; 32];
        regs[reg::SP] = mem.size();
        Cpu { regs, pc: entry, mem, cycles_left: cycles, cycles_used: 0 }
    }

    /// Spend `n` cycles, or fault without spending any.
    pub fn charge(&mut self, n: u64) -> Result<(), Fault> {
        if n > self.cycles_left {
            self.cycles_used = self.cycles_used.saturating_add(self.cycles_left);
            self.cycles_left = 0;
            return Err(Fault::OutOfCycles);
        }
        self.cycles_left -= n;
        self.cycles_used += n;
        Ok(())
    }

    pub fn arg(&self, i: usize) -> u32 {
        self.regs[reg::A0 + i]
    }

    pub fn set(&mut self, r: usize, v: u32) {
        if r != 0 {
            self.regs[r] = v;
        }
    }

    /// Run until the host halts it, or a fault.
    pub fn run<H: Host>(&mut self, host: &mut H) -> Result<u32, Fault> {
        loop {
            if let Some(status) = self.step(host)? {
                return Ok(status);
            }
        }
    }

    /// One instruction. `Some(status)` once the host halts.
    pub fn step<H: Host>(&mut self, host: &mut H) -> Result<Option<u32>, Fault> {
        let pc = self.pc;
        if pc % 4 != 0 {
            return Err(Fault::Fetch { pc });
        }
        let word = self.mem.load_u32(pc).map_err(|_| Fault::Fetch { pc })?;
        self.charge(1)?;
        let illegal = Fault::Illegal { pc, word };
        let op = word & 0x7f;
        let rd = ((word >> 7) & 31) as usize;
        let f3 = (word >> 12) & 7;
        let rs1 = ((word >> 15) & 31) as usize;
        let rs2 = ((word >> 20) & 31) as usize;
        let f7 = word >> 25;
        let a = self.regs[rs1];
        let b = self.regs[rs2];
        let imm_i = ((word as i32) >> 20) as u32;
        let imm_s = ((((word as i32) >> 25) << 5) as u32) | ((word >> 7) & 31);
        let imm_b = {
            let w = word as i32;
            ((((w >> 31) << 12) as u32) | ((word & 0x80) << 4) | ((word >> 20) & 0x7e0) | ((word >> 7) & 0x1e)) as u32
        };
        let imm_u = word & 0xffff_f000;
        let imm_j = {
            let w = word as i32;
            (((w >> 31) << 20) as u32) | (word & 0xff000) | ((word >> 9) & 0x800) | ((word >> 20) & 0x7fe)
        };
        let mut next = pc.wrapping_add(4);
        match op {
            0x37 => self.set(rd, imm_u),                     // lui
            0x17 => self.set(rd, pc.wrapping_add(imm_u)),    // auipc
            0x6f => {
                // jal
                self.set(rd, next);
                next = pc.wrapping_add(imm_j);
            }
            0x67 => {
                // jalr
                if f3 != 0 {
                    return Err(illegal);
                }
                let target = a.wrapping_add(imm_i) & !1;
                self.set(rd, next);
                next = target;
            }
            0x63 => {
                let taken = match f3 {
                    0 => a == b,
                    1 => a != b,
                    4 => (a as i32) < (b as i32),
                    5 => (a as i32) >= (b as i32),
                    6 => a < b,
                    7 => a >= b,
                    _ => return Err(illegal),
                };
                if taken {
                    next = pc.wrapping_add(imm_b);
                }
            }
            0x03 => {
                let addr = a.wrapping_add(imm_i);
                let v = match f3 {
                    0 => self.mem.load(addr, 1)? as u8 as i8 as i32 as u32,
                    1 => self.mem.load(addr, 2)? as u16 as i16 as i32 as u32,
                    2 => self.mem.load(addr, 4)?,
                    4 => self.mem.load(addr, 1)?,
                    5 => self.mem.load(addr, 2)?,
                    _ => return Err(illegal),
                };
                self.set(rd, v);
            }
            0x23 => {
                let addr = a.wrapping_add(imm_s);
                match f3 {
                    0 => self.mem.store(addr, 1, b)?,
                    1 => self.mem.store(addr, 2, b)?,
                    2 => self.mem.store(addr, 4, b)?,
                    _ => return Err(illegal),
                }
            }
            0x13 => {
                let shamt = (word >> 20) & 31;
                let v = match f3 {
                    0 => a.wrapping_add(imm_i),
                    2 => ((a as i32) < (imm_i as i32)) as u32,
                    3 => (a < imm_i) as u32,
                    4 => a ^ imm_i,
                    6 => a | imm_i,
                    7 => a & imm_i,
                    1 if f7 == 0 => a << shamt,
                    5 if f7 == 0 => a >> shamt,
                    5 if f7 == 0x20 => ((a as i32) >> shamt) as u32,
                    _ => return Err(illegal),
                };
                self.set(rd, v);
            }
            0x33 => {
                let v = match (f7, f3) {
                    (0, 0) => a.wrapping_add(b),
                    (0x20, 0) => a.wrapping_sub(b),
                    (0, 1) => a << (b & 31),
                    (0, 2) => ((a as i32) < (b as i32)) as u32,
                    (0, 3) => (a < b) as u32,
                    (0, 4) => a ^ b,
                    (0, 5) => a >> (b & 31),
                    (0x20, 5) => ((a as i32) >> (b & 31)) as u32,
                    (0, 6) => a | b,
                    (0, 7) => a & b,
                    // M: results the ISA defines for every input, zero and
                    // overflow included, so none of these can trap.
                    (1, 0) => a.wrapping_mul(b),
                    (1, 1) => (((a as i32 as i64) * (b as i32 as i64)) >> 32) as u32,
                    (1, 2) => (((a as i32 as i64) * (b as u64 as i64)) >> 32) as u32,
                    (1, 3) => (((a as u64) * (b as u64)) >> 32) as u32,
                    (1, 4) => {
                        let (x, y) = (a as i32, b as i32);
                        if y == 0 {
                            u32::MAX
                        } else {
                            x.wrapping_div(y) as u32
                        }
                    }
                    (1, 5) => {
                        if b == 0 {
                            u32::MAX
                        } else {
                            a / b
                        }
                    }
                    (1, 6) => {
                        let (x, y) = (a as i32, b as i32);
                        if y == 0 {
                            a
                        } else {
                            x.wrapping_rem(y) as u32
                        }
                    }
                    (1, 7) => {
                        if b == 0 {
                            a
                        } else {
                            a % b
                        }
                    }
                    _ => return Err(illegal),
                };
                self.set(rd, v);
            }
            0x0f => {
                // fence / fence.i: one hart, no devices, nothing to order.
                if f3 > 1 {
                    return Err(illegal);
                }
            }
            0x73 => match word {
                0x0000_0073 => {
                    self.pc = next;
                    return match host.ecall(self)? {
                        Control::Continue => Ok(None),
                        Control::Halt(s) => Ok(Some(s)),
                    };
                }
                0x0010_0073 => return Err(Fault::Breakpoint { pc }),
                _ => return Err(illegal),
            },
            _ => return Err(illegal),
        }
        self.pc = next;
        Ok(None)
    }
}

/// A loaded program ready to run: its memory and entry point.
pub fn boot(image: &elf::Image, mem_size: u32, cycles: u64) -> Option<Cpu> {
    let mut mem = Memory::new(mem_size)?;
    for s in &image.segments {
        mem.write(s.vaddr, &s.data).ok()?;
    }
    if image.end > mem.size() {
        return None;
    }
    Some(Cpu::new(mem, image.entry, cycles))
}
