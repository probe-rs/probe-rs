//! Unwind test cases for the ESP32-C3, ESP32-C6 and ESP32-S3 on esp-hal 1.0.0-beta.1.
//!
//! Each case halts the core in a state that the unwinder must handle: with `ebreak` or
//! `break 1, 15`, or in a semihosting call. The capture script then writes a coredump.
#![no_std]
#![no_main]
#![cfg_attr(target_arch = "xtensa", feature(asm_experimental_arch))]

#[path = "../../esp-common/common.rs"]
mod common;

use common::{halt, no_tail_call};
use esp_hal::interrupt::software::SoftwareInterrupt;

esp_bootloader_esp_idf::esp_app_desc!();

/// On RISC-V, the default exception handler of this esp-hal version spins without halting, so the
/// firmware brings its own, as esp-backtrace does.
#[cfg(target_arch = "riscv32")]
#[allow(non_snake_case, reason = "the runtime calls it by this name")]
#[unsafe(no_mangle)]
fn ExceptionHandler(trap_frame: &esp_hal::interrupt::TrapFrame) -> ! {
    core::hint::black_box(trap_frame);
    halt::<14>()
}

// interrupt_in_call_chain: a software interrupt that is raised two calls deep, and halts in its
// handler.

#[esp_hal::handler]
fn software_interrupt_handler() {
    interrupt_handler_inner();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn interrupt_handler_inner() {
    halt::<10>()
}

#[inline(never)]
#[unsafe(no_mangle)]
fn interrupt_level_a(interrupt: &SoftwareInterrupt<1>) {
    interrupt_level_b(interrupt);
    no_tail_call::<11>();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn interrupt_level_b(interrupt: &SoftwareInterrupt<1>) {
    interrupt.raise();
    // The interrupt is taken within a few instructions.
    loop {
        no_tail_call::<12>();
    }
}

// async_task: an embassy task on esp-hal-embassy halts while another task waits for a timer.

#[embassy_executor::task]
async fn waiting_task() {
    embassy_time::Timer::after_secs(3600).await;
}

#[inline(never)]
async fn async_level_a(count: u32) {
    embassy_time::Timer::after_millis(1).await;
    async_level_b(count + 1).await;
}

#[inline(never)]
async fn async_level_b(count: u32) {
    embassy_time::Timer::after_millis(1).await;
    core::hint::black_box(count);
    halt::<13>()
}

#[cfg(test)]
#[embedded_test::tests(executor = esp_hal_embassy::Executor::new())]
mod tests {
    use embassy_executor::SendSpawner;
    use esp_hal::{interrupt::software::SoftwareInterruptControl, peripherals::Peripherals};

    #[init]
    fn init() -> Peripherals {
        super::common::clear_free_stack();
        esp_hal::init(esp_hal::Config::default())
    }

    #[test]
    fn full_unwind() {
        super::common::full_unwind();
    }

    #[test]
    fn panic_in_call_chain() {
        super::common::panic_level_a(20);
    }

    #[test]
    fn exception_in_call_chain() {
        super::common::exception_level_a();
    }

    #[test]
    fn interrupt_in_call_chain(peripherals: Peripherals) {
        let mut interrupt = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT).software_interrupt1;
        interrupt.set_interrupt_handler(super::software_interrupt_handler);
        super::interrupt_level_a(&interrupt);
    }

    #[test]
    async fn async_task(peripherals: Peripherals) {
        let timer = esp_hal::timer::systimer::SystemTimer::new(peripherals.SYSTIMER);
        esp_hal_embassy::init(timer.alarm0);
        let spawner = SendSpawner::for_current_executor().await;
        spawner.spawn(super::waiting_task()).unwrap();
        super::async_level_a(1).await;
    }

    #[cfg(target_arch = "xtensa")]
    #[test]
    fn window_spill() {
        super::common::window_spill(20);
    }

    #[test]
    fn semihosting_exit() {
        super::common::semihosting_exit_internal_error();
    }

    #[test]
    fn semihosting_exit_extended() {
        super::common::semihosting_exit_extended();
    }
}
