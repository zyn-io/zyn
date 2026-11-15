//! What runs before and around `main`: `_start`, the heap, the panic
//! handler, and the `ecall` itself.

use core::alloc::{GlobalAlloc, Layout};
use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;

// The host sets sp to the top of memory and jumps here. gp is set without
// relaxation (it is what relaxation is relative to), then main runs and the
// program halts with status 0: returning from main is success.
global_asm!(
    ".section .text._start, \"ax\"",
    ".global _start",
    "_start:",
    ".option push",
    ".option norelax",
    "la gp, __global_pointer$",
    ".option pop",
    "call __zyn_main",
    "li a0, 0",
    "li a7, 0",
    "ecall",
    "unimp",
);

/// One `ecall`: syscall `n` with six arguments; `a0` and `a1` back.
#[inline(always)]
pub fn sys(n: u32, a: [u32; 6]) -> (u32, u32) {
    let (r0, r1);
    unsafe {
        asm!(
            "ecall",
            inlateout("a0") a[0] => r0,
            inlateout("a1") a[1] => r1,
            in("a2") a[2],
            in("a3") a[3],
            in("a4") a[4],
            in("a5") a[5],
            in("a7") n,
            options(nostack),
        );
    }
    (r0, r1)
}

pub fn halt(status: u32) -> ! {
    sys(crate::abi::HALT, [status, 0, 0, 0, 0, 0]);
    // The host never resumes a halted program.
    loop {}
}

extern "C" {
    static _end: u8;
    static _heap_end: u8;
}

/// A bump allocator: a program runs once and its memory is dropped with it,
/// so nothing is ever freed.
struct Bump {
    next: UnsafeCell<usize>,
}

unsafe impl Sync for Bump {}

unsafe impl GlobalAlloc for Bump {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let next = &mut *self.next.get();
        if *next == 0 {
            *next = core::ptr::addr_of!(_end) as usize;
        }
        let start = (*next + layout.align() - 1) & !(layout.align() - 1);
        let end = match start.checked_add(layout.size()) {
            Some(e) => e,
            None => return core::ptr::null_mut(),
        };
        if end > core::ptr::addr_of!(_heap_end) as usize {
            return core::ptr::null_mut();
        }
        *next = end;
        start as *mut u8
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
}

#[global_allocator]
static ALLOC: Bump = Bump { next: UnsafeCell::new(0) };

/// Bytes of heap handed out so far.
pub fn heap_used() -> usize {
    let next = unsafe { *ALLOC.next.get() };
    if next == 0 {
        0
    } else {
        next - core::ptr::addr_of!(_end) as usize
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    crate::abort("panicked")
}
