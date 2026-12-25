//! Unwind test case for ARMv7E-M (Cortex-M4F), run on an STM32L432: an interrupt taken right
//! after a `push`.
//!
//! The stacked PC of an interrupt is the next instruction to run. Here the instruction before it
//! is a `push`, so the address one below the stacked PC is still in the unwind row from before the
//! push, which has the wrong offset to the caller's frame. The case is its own binary, so that the
//! fixtures of `cases.rs` keep their `firmware.elf`.
#![no_std]
#![no_main]

use core::arch::{asm, naked_asm};
use core::ptr::read_volatile;

use cortex_m_rt as _;

/// Halts the core, and halts it again if the debugger resumes it.
#[inline(always)]
fn halt() -> ! {
    loop {
        unsafe { asm!("bkpt #1") };
    }
}

// after_push: after_push_a -> after_push_b -> PendSV, on the main stack. after_push_b is assembly
// so that each push has its own unwind row. It pends PendSV with a store to ICSR and no barrier,
// and the Cortex-M4 takes the exception a few instructions later, inside the run of pushes; no
// outside event is involved, so it lands at the same place on every run. If this case is captured
// again, check that the stacked PC in the coredump is right after one of the pushes.

#[inline(never)]
#[unsafe(no_mangle)]
fn after_push_a() {
    after_push_b();
    // Keeps the call from becoming a tail call
    unsafe { read_volatile(&0u32 as *const u32) };
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn after_push_b() {
    naked_asm!(
        ".cfi_startproc",
        "push {{r7, lr}}",
        ".cfi_adjust_cfa_offset 8",
        ".cfi_offset lr, -4",
        ".cfi_offset r7, -8",
        "ldr r7, ={icsr}",
        "mov.w r0, #{pendsvset}",
        "str r0, [r7]",
        "push {{r0}}",
        ".cfi_adjust_cfa_offset 4",
        "push {{r0}}",
        ".cfi_adjust_cfa_offset 4",
        "push {{r0}}",
        ".cfi_adjust_cfa_offset 4",
        "push {{r0}}",
        ".cfi_adjust_cfa_offset 4",
        "add sp, #16",
        ".cfi_adjust_cfa_offset -16",
        "pop {{r7, pc}}",
        ".cfi_endproc",
        icsr = const 0xE000_ED04u32,
        pendsvset = const 1u32 << 28,
    );
}

#[unsafe(no_mangle)]
extern "C" fn PendSV() {
    after_push_handler_inner();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn after_push_handler_inner() -> ! {
    halt()
}

#[cfg(test)]
#[embedded_test::tests]
mod tests {
    use super::*;

    #[test]
    fn after_push() {
        after_push_a();
    }
}
