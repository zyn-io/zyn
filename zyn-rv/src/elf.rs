//! Reading a program: an ELF32 little-endian RISC-V executable, as untrusted
//! bytes.
//!
//! Only what running needs is read: the header, and the `PT_LOAD` segments of
//! the program header table. Sections, symbols and relocations are ignored, so
//! a stripped binary and an unstripped one with the same segments are the same
//! program to the machine (their code hashes still differ: the hash is over
//! the bytes deployed).
//!
//! Refused: anything not ELF32 LE, not `EM_RISCV`, not `ET_EXEC`, more than
//! [`MAX_SEGMENTS`] loadable segments, a segment below [`crate::GUARD`],
//! overlapping segments, a file range outside the file, `filesz > memsz`, an
//! entry point outside every executable segment, or an image that does not
//! fit in `mem_size`.

use alloc::vec::Vec;

pub const MAX_SEGMENTS: usize = 8;
const EM_RISCV: u16 = 243;
const ET_EXEC: u16 = 2;
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;

/// Why an ELF was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ElfError {
    NotElf32Le,
    NotRiscvExecutable,
    Truncated,
    TooManySegments,
    BadSegment,
    Overlap,
    EntryNotExecutable,
    TooLarge,
    /// The ELF declares floating-point or another ABI this machine lacks.
    WrongAbi,
}

/// One loadable segment: `data` goes at `vaddr`; the rest of `memsz` is zero.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Segment {
    pub vaddr: u32,
    pub memsz: u32,
    pub data: Vec<u8>,
    pub exec: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Image {
    pub entry: u32,
    pub segments: Vec<Segment>,
    /// One past the highest byte any segment occupies: where a guest's heap
    /// may start.
    pub end: u32,
}

// Offsets come from the file, so every sum is checked: on a 32-bit host
// (a zkVM guest) an offset near the top of usize must not wrap or panic.
fn at(o: usize, n: usize) -> Result<core::ops::Range<usize>, ElfError> {
    Ok(o..o.checked_add(n).ok_or(ElfError::Truncated)?)
}

fn u16_at(b: &[u8], o: usize) -> Result<u16, ElfError> {
    let s = b.get(at(o, 2)?).ok_or(ElfError::Truncated)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], o: usize) -> Result<u32, ElfError> {
    let s = b.get(at(o, 4)?).ok_or(ElfError::Truncated)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Parse `bytes` for a machine with `mem_size` bytes of memory.
pub fn parse(bytes: &[u8], mem_size: u32) -> Result<Image, ElfError> {
    if bytes.len() < 52 || &bytes[0..4] != b"\x7fELF" || bytes[4] != 1 || bytes[5] != 1 || bytes[6] != 1 {
        return Err(ElfError::NotElf32Le);
    }
    if u16_at(bytes, 16)? != ET_EXEC || u16_at(bytes, 18)? != EM_RISCV || u32_at(bytes, 20)? != 1 {
        return Err(ElfError::NotRiscvExecutable);
    }
    // e_flags: RVC (bit 0) and any float ABI (bits 1-2) or RVE (bit 3) mean
    // code built for a machine that is not this one.
    if u32_at(bytes, 36)? & 0xf != 0 {
        return Err(ElfError::WrongAbi);
    }
    let entry = u32_at(bytes, 24)?;
    let phoff = u32_at(bytes, 28)? as usize;
    let phentsize = u16_at(bytes, 42)? as usize;
    let phnum = u16_at(bytes, 44)? as usize;
    if phnum > 64 || (phnum > 0 && phentsize < 32) {
        return Err(ElfError::BadSegment);
    }
    let mut segments: Vec<Segment> = Vec::new();
    for i in 0..phnum {
        let o = phoff.checked_add(i.checked_mul(phentsize).ok_or(ElfError::Truncated)?).ok_or(ElfError::Truncated)?;
        if u32_at(bytes, o)? != PT_LOAD {
            continue;
        }
        let field = |k: usize| o.checked_add(k).ok_or(ElfError::Truncated).and_then(|x| u32_at(bytes, x));
        let offset = field(4)? as usize;
        let vaddr = field(8)?;
        let filesz = field(16)?;
        let memsz = field(20)?;
        let flags = field(24)?;
        if memsz == 0 {
            continue;
        }
        if segments.len() == MAX_SEGMENTS {
            return Err(ElfError::TooManySegments);
        }
        if filesz > memsz || vaddr < crate::GUARD {
            return Err(ElfError::BadSegment);
        }
        let end = vaddr.checked_add(memsz).ok_or(ElfError::TooLarge)?;
        if end > mem_size {
            return Err(ElfError::TooLarge);
        }
        let data = bytes.get(offset..offset.checked_add(filesz as usize).ok_or(ElfError::Truncated)?).ok_or(ElfError::Truncated)?;
        if segments.iter().any(|s| vaddr < s.vaddr.saturating_add(s.memsz) && s.vaddr < end) {
            return Err(ElfError::Overlap);
        }
        segments.push(Segment { vaddr, memsz, data: data.to_vec(), exec: flags & PF_X != 0 });
    }
    if !segments.iter().any(|s| s.exec && entry >= s.vaddr && entry < s.vaddr.saturating_add(s.memsz)) || entry % 4 != 0 {
        return Err(ElfError::EntryNotExecutable);
    }
    let end = segments.iter().map(|s| s.vaddr.saturating_add(s.memsz)).max().unwrap_or(crate::GUARD);
    Ok(Image { entry, segments, end })
}
