//! Unwind test cases for ARMv6-M (Cortex-M0+), run on an RP2040 (Raspberry Pi Pico).
//!
//! Taken from the `RP2040` binary of https://github.com/probe-rs/probe-rs-debugger-test
//! (131a5a9), where a cargo feature selected the case. Each case halts the core with `bkpt`.
#![no_std]
#![no_main]

use core::sync::atomic::{AtomicBool, Ordering};

use cortex_m::peripheral::syst::SystClkSource;
use cortex_m_rt::exception;
use debugger_test::{setup_data_types, shared_loop_processing, software_breakpoint};

/// The second-stage bootloader that the RP2040 boot ROM loads from flash.
#[link_section = ".boot2"]
#[no_mangle]
#[used]
static BOOT2_FIRMWARE: [u8; 256] = rp2040_boot2::BOOT_LOADER_W25Q080;

/// Makes the `SysTick` handler raise a bus fault before it halts.
static FAULT_IN_SYSTICK: AtomicBool = AtomicBool::new(false);

/// Cause an escalated hardfault, by reading from an invalid address.
fn trigger_hardfault_from_busfault() {
    unsafe {
        core::ptr::read_volatile(0x3FFF_FFFC as *const u32);
    }
}

/// Cause a UDF, by executing an invalid instruction.
fn trigger_hardfault_from_usagefault() {
    cortex_m::asm::udf();
}

/// Cause a SVC, by executing an SVC instruction.
fn trigger_supervisor_call() {
    unsafe {
        core::arch::asm!("svc 0");
    }
}

/// Configures the system timer to trigger a SysTick exception, and waits for it.
fn enable_systick() -> ! {
    let mut syst = cortex_m::Peripherals::take().unwrap().SYST;
    syst.set_clock_source(SystClkSource::Core);
    // The value of the original firmware, which set up a 12 MHz clock.
    syst.set_reload(12_000_000);
    syst.clear_current();
    syst.enable_counter();
    syst.enable_interrupt();
    // Hang out here for long enough to let the Systick interrupt fire
    loop {
        cortex_m::asm::delay(1_000_000);
    }
}

#[exception]
fn SysTick() {
    if FAULT_IN_SYSTICK.load(Ordering::Relaxed) {
        trigger_hardfault_from_busfault();
    }
    software_breakpoint();
}

// `cortex-m-rt` has a default trampoline, that overwrites the ARM EXC_RETURN value,
// and makes it impossible for the debugger to identify an exception frame,
// and to identify where it was called from. Disable with `trampoline = false`.
#[exception(trampoline = false)]
unsafe fn HardFault() -> ! {
    loop {
        software_breakpoint();
    }
}

#[exception]
fn SVCall() {
    software_breakpoint();
}

// semihosting_exit and semihosting_exit_extended: the program ends with a semihosting call, which
// the debugger must handle. A debugger that resumes the core gets the same call again.

/// `SYS_EXIT` with the reason `ADP_Stopped_InternalError`.
#[inline(never)]
#[no_mangle]
fn semihosting_exit_internal_error() -> ! {
    loop {
        unsafe { core::arch::asm!("bkpt #0xAB", in("r0") 0x18u32, in("r1") 0x2_0024u32) };
    }
}

/// `SYS_EXIT_EXTENDED` with the reason `ADP_Stopped_ApplicationExit` and the exit code 3.
#[inline(never)]
#[no_mangle]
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
    fn full_unwind() {
        let (mut loop_counter, mut binary_rtt_channel) = setup_data_types();
        loop {
            shared_loop_processing(&mut binary_rtt_channel, &mut loop_counter);
        }
    }

    #[test]
    fn systick() {
        enable_systick();
    }

    #[test]
    fn svcall() {
        trigger_supervisor_call();
    }

    #[test]
    fn hardfault_from_usagefault() {
        trigger_hardfault_from_usagefault();
    }

    #[test]
    fn hardfault_from_busfault() {
        trigger_hardfault_from_busfault();
    }

    #[test]
    fn hardfault_in_systick() {
        FAULT_IN_SYSTICK.store(true, Ordering::Relaxed);
        enable_systick();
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
