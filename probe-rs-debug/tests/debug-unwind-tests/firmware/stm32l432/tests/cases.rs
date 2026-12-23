//! Unwind test cases for ARMv7E-M (Cortex-M4F), run on an STM32L432.
//!
//! Each case raises an exception and halts the core with `bkpt` inside the handler. The capture
//! script then writes a coredump. The `SVCall` vector is a naked trampoline that jumps to the
//! handler, so the trampoline adds no stack frame.
#![no_std]
#![no_main]

use core::arch::{asm, naked_asm};
use core::ptr::read_volatile;

use cortex_m_rt as _;

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn SVCall() {
    naked_asm!("b {handler}", handler = sym psp_svcall);
}

/// Halts the core, and halts it again if the debugger resumes it. Each caller uses its own `ID`, so
/// that the compiler does not merge callers with the same body.
#[inline(always)]
fn halt<const ID: u8>() -> ! {
    loop {
        unsafe { asm!("bkpt #{id}", id = const ID) };
    }
}

/// Keeps the call before it from becoming a tail call. Each caller uses its own `ID`, so that the
/// compiler does not merge callers with the same body.
#[inline(always)]
fn no_tail_call<const ID: u32>() {
    unsafe { read_volatile(&ID as *const u32) };
}

// psp_exception: thread mode switches to the process stack, then psp_a -> psp_b -> SVCall. The
// exception frame is on the PSP, while the handler runs on the MSP.

#[repr(align(8))]
struct ProcessStack(#[expect(dead_code, reason = "only the address is used")] [u8; 2048]);
static mut PROCESS_STACK: ProcessStack = ProcessStack([0; 2048]);

#[inline(never)]
#[unsafe(no_mangle)]
fn psp_a() {
    psp_b();
    no_tail_call::<1>();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn psp_b() {
    unsafe { asm!("svc 0") };
    no_tail_call::<2>();
}

#[unsafe(no_mangle)]
extern "C" fn psp_svcall() {
    psp_handler_inner();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn psp_handler_inner() -> ! {
    halt::<1>()
}

/// Switches thread mode to the process stack, then runs `psp_a` on it. Never returns, because the
/// old stack frame is no longer in use.
#[inline(never)]
fn run_psp_a_on_process_stack() -> ! {
    unsafe {
        let top = core::ptr::addr_of_mut!(PROCESS_STACK) as u32 + 2048;
        asm!(
            "msr psp, {top}",
            "mrs {tmp}, control",
            "orr {tmp}, {tmp}, #2",
            "msr control, {tmp}",
            "isb",
            top = in(reg) top,
            tmp = out(reg) _,
            options(nostack),
        );
    }
    psp_a();
    halt::<2>()
}

// realigned_frame: realign_a -> realign_b -> PendSV, on the main stack. realign_b saves one
// register, so SP is 4 mod 8 when the exception is taken. The core then realigns the exception
// frame and sets bit 9 of the stacked xPSR. realign_b is assembly because rustc keeps a frame
// pointer and an 8-byte aligned stack here. It has the shape of a GCC leaf function without them.

#[inline(never)]
#[unsafe(no_mangle)]
fn realign_a() {
    realign_b();
    no_tail_call::<3>();
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn realign_b() {
    naked_asm!(
        ".cfi_startproc",
        ".cfi_same_value lr",
        "push {{r7}}",
        ".cfi_adjust_cfa_offset 4",
        ".cfi_offset r7, -4",
        "ldr r7, ={icsr}",
        "mov.w r0, #{pendsvset}",
        "str r0, [r7]",
        "dsb",
        "isb",
        "pop {{r7}}",
        ".cfi_adjust_cfa_offset -4",
        ".cfi_restore r7",
        "bx lr",
        ".cfi_endproc",
        icsr = const 0xE000_ED04u32,
        pendsvset = const 1u32 << 28,
    );
}

#[unsafe(no_mangle)]
extern "C" fn PendSV() {
    realign_handler_inner();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn realign_handler_inner() -> ! {
    halt::<3>()
}

#[cfg(test)]
#[embedded_test::tests]
mod tests {
    use super::*;

    #[test]
    fn psp_exception() {
        run_psp_a_on_process_stack();
    }

    #[test]
    fn realigned_frame() {
        realign_a();
    }
}
