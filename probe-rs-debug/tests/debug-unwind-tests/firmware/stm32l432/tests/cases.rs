//! Unwind test case for ARMv7E-M (Cortex-M4F), run on an STM32L432.
//!
//! The case raises an exception and halts the core with `bkpt` inside the handler. The capture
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

#[cfg(test)]
#[embedded_test::tests]
mod tests {
    use super::*;

    #[test]
    fn psp_exception() {
        run_psp_a_on_process_stack();
    }
}
