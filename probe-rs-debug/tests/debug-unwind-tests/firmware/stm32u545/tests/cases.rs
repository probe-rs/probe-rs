//! Unwind test cases for ARMv8-M (Cortex-M33), run on an STM32U545.
//!
//! Each case raises an exception and halts the core with `bkpt` inside the handler. The capture
//! script then writes a coredump. The `SVCall` and `HardFault` vectors are naked trampolines that
//! jump to the handler the case selects, so the trampoline adds no stack frame.
#![no_std]
#![no_main]

use core::arch::{asm, naked_asm};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicUsize, Ordering};

use cortex_m_rt as _;

/// The handler that the `SVCall` trampoline jumps to.
static SVCALL_HANDLER: AtomicUsize = AtomicUsize::new(0);

/// The handler that the `HardFault` trampoline jumps to.
static HARDFAULT_HANDLER: AtomicUsize = AtomicUsize::new(0);

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn SVCall() {
    naked_asm!(
        "movw r0, :lower16:{handler}",
        "movt r0, :upper16:{handler}",
        "ldr r0, [r0]",
        "bx r0",
        handler = sym SVCALL_HANDLER,
    );
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn HardFault() {
    naked_asm!(
        "movw r0, :lower16:{handler}",
        "movt r0, :upper16:{handler}",
        "ldr r0, [r0]",
        "bx r0",
        handler = sym HARDFAULT_HANDLER,
    );
}

fn select_handlers(svcall: extern "C" fn(), hardfault: extern "C" fn() -> !) {
    SVCALL_HANDLER.store(svcall as usize, Ordering::SeqCst);
    HARDFAULT_HANDLER.store(hardfault as usize, Ordering::SeqCst);
}

/// Halts the core, and halts it again if the debugger resumes it. Each caller uses its own `ID`, so
/// that the compiler does not merge callers with the same body.
#[inline(always)]
fn halt<const ID: u8>() -> ! {
    loop {
        unsafe { asm!("bkpt #{id}", id = const ID) };
    }
}

extern "C" fn unexpected_svcall() {
    halt::<1>()
}

extern "C" fn unexpected_hardfault() -> ! {
    halt::<2>()
}

/// Writes to an address that has no memory, which raises a HardFault.
#[inline(always)]
fn fault() {
    unsafe { write_volatile(0xFFFF_FFF0 as *mut u32, 0xDEAD_BEEF) };
}

/// Keeps the call before it from becoming a tail call. Each caller uses its own `ID`, so that the
/// compiler does not merge callers with the same body.
#[inline(always)]
fn no_tail_call<const ID: u32>() {
    unsafe { read_volatile(&ID as *const u32) };
}

// nested_exceptions: main -> level_a -> level_b -> level_c -> SVCall -> svc_inner -> HardFault
// -> hf_inner. Two nested exception frames on the same MSP stack.

#[inline(never)]
#[unsafe(no_mangle)]
fn level_a() {
    level_b();
    no_tail_call::<1>();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn level_b() {
    level_c();
    no_tail_call::<2>();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn level_c() {
    unsafe { asm!("svc 0") };
    no_tail_call::<3>();
}

#[unsafe(no_mangle)]
extern "C" fn nested_svcall() {
    svc_inner();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn svc_inner() {
    fault();
    no_tail_call::<4>();
}

#[unsafe(no_mangle)]
extern "C" fn nested_hardfault() -> ! {
    hf_inner()
}

#[inline(never)]
#[unsafe(no_mangle)]
fn hf_inner() -> ! {
    halt::<3>()
}

// hardfault_fp: fp_level_a -> fp_level_b -> HardFault. R7, the frame pointer, is callee-saved and
// not in the hardware exception frame, so the unwinder must carry it across the exception boundary.

#[inline(never)]
#[unsafe(no_mangle)]
fn fp_level_a() {
    fp_level_b();
    unsafe { asm!("nop") };
}

#[inline(never)]
#[unsafe(no_mangle)]
fn fp_level_b() {
    fault();
    unsafe { asm!("nop") };
}

#[unsafe(no_mangle)]
extern "C" fn trivial_hardfault() -> ! {
    halt::<4>()
}

// exception_no_debuginfo: nodbg_a -> nodbg_b -> SVCall. The handler is naked assembly, so it has
// no DWARF unwind info.

#[inline(never)]
#[unsafe(no_mangle)]
fn nodbg_a() {
    nodbg_b();
    no_tail_call::<5>();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn nodbg_b() {
    unsafe { asm!("svc 0") };
    no_tail_call::<6>();
}

#[unsafe(naked)]
#[unsafe(no_mangle)]
extern "C" fn naked_svcall() {
    naked_asm!("1:", "bkpt #0", "b 1b");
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
    no_tail_call::<7>();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn psp_b() {
    unsafe { asm!("svc 0") };
    no_tail_call::<8>();
}

#[unsafe(no_mangle)]
extern "C" fn psp_svcall() {
    psp_handler_inner();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn psp_handler_inner() -> ! {
    halt::<5>()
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
    halt::<6>()
}

// semihosting_exit and semihosting_exit_extended: the program ends with a semihosting call, which
// the debugger must handle. A debugger that resumes the core gets the same call again.

/// `SYS_EXIT` with the reason `ADP_Stopped_InternalError`.
#[inline(never)]
#[unsafe(no_mangle)]
fn semihosting_exit_internal_error() -> ! {
    loop {
        unsafe { core::arch::asm!("bkpt #0xAB", in("r0") 0x18u32, in("r1") 0x2_0024u32) };
    }
}

/// `SYS_EXIT_EXTENDED` with the reason `ADP_Stopped_ApplicationExit` and the exit code 3.
#[inline(never)]
#[unsafe(no_mangle)]
fn semihosting_exit_extended() -> ! {
    let parameters: [u32; 2] = [0x2_0026, 3];
    loop {
        unsafe { core::arch::asm!("bkpt #0xAB", in("r0") 0x20u32, in("r1") parameters.as_ptr()) };
    }
}

#[cfg(test)]
#[embedded_test::tests]
mod tests {
    use super::*;

    #[test]
    fn nested_exceptions() {
        select_handlers(nested_svcall, nested_hardfault);
        level_a();
    }

    #[test]
    fn hardfault_fp() {
        select_handlers(unexpected_svcall, trivial_hardfault);
        fp_level_a();
    }

    #[test]
    fn exception_no_debuginfo() {
        select_handlers(naked_svcall, unexpected_hardfault);
        nodbg_a();
    }

    #[test]
    fn psp_exception() {
        select_handlers(psp_svcall, unexpected_hardfault);
        run_psp_a_on_process_stack();
    }

    #[test]
    fn semihosting_exit() {
        semihosting_exit_internal_error();
    }

    #[test]
    fn semihosting_exit_extended() {
        super::semihosting_exit_extended();
    }
}
