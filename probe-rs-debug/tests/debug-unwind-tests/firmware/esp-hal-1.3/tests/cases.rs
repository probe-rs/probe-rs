//! Unwind test cases for esp-hal's assembly frames on the ESP32-S31.
//!
//! Each case halts the core, or is halted at a breakpoint by the capture, in code that runs
//! behind one of esp-hal's assembly frames. The interrupted code holds known values in the
//! caller-saved FPU registers, which only those frames save.
#![no_std]
#![no_main]

use core::arch::asm;

use esp_hal::interrupt::ipc::IpcRequest;

esp_bootloader_esp_idf::esp_app_desc!();

/// Halts the core, and halts it again if the debugger resumes it.
#[inline(always)]
fn halt() -> ! {
    loop {
        unsafe { asm!("ebreak") };
    }
}

/// Loads known values into caller-saved FPU registers: 1.0 in `ft0`, 2.0 in `ft11`, 3.0 in `fa0`
/// and 4.0 in `fa7`.
#[inline(always)]
fn load_fpu_values() {
    unsafe {
        asm!(
            "li {t}, 0x3f800000",
            "fmv.w.x ft0, {t}",
            "li {t}, 0x40000000",
            "fmv.w.x ft11, {t}",
            "li {t}, 0x40400000",
            "fmv.w.x fa0, {t}",
            "li {t}, 0x40800000",
            "fmv.w.x fa7, {t}",
            t = out(reg) _,
            out("ft0") _, out("ft11") _, out("fa0") _, out("fa7") _,
        )
    };
}

/// Spins with the FPU values loaded, until a trap stops it.
#[inline(never)]
#[unsafe(no_mangle)]
fn spin_with_fpu_values() -> ! {
    load_fpu_values();
    loop {
        unsafe { asm!("nop", options(nomem, nostack, preserves_flags)) };
    }
}

// interrupt_with_fpu: a software interrupt arrives while `spin_with_fpu_values` runs, and its
// handler halts. esp-riscv-rt saves the FPU registers in `handle_interrupts_save_fpu`.

#[esp_hal::handler]
fn software_interrupt_handler() {
    interrupt_handler_inner();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn interrupt_handler_inner() {
    halt()
}

// ipc_request: a request posted to the own core runs in `drain_handler`, behind `ipc_handler`,
// and halts.

extern "C" fn ipc_request() {
    ipc_request_inner();
}

#[inline(never)]
#[unsafe(no_mangle)]
fn ipc_request_inner() {
    halt()
}

static REQUEST: IpcRequest = IpcRequest::new(ipc_request);

// scheduler: the main task sleeps, so esp-rtos switches between the main task and the idle hook
// through `swint_handler_trampoline`. The capture halts at breakpoints along that path.

#[cfg(test)]
#[embedded_test::tests(executor = esp_rtos::embassy::Executor::new())]
mod tests {
    use esp_hal::{
        interrupt::{ipc::Ipc, software::SoftwareInterrupt},
        peripherals::Peripherals,
        system::Cpu,
    };

    #[init]
    fn init() -> Peripherals {
        esp_hal::init(esp_hal::Config::default())
    }

    #[test]
    fn interrupt_with_fpu(peripherals: Peripherals) {
        let mut interrupt = SoftwareInterrupt::new(peripherals.FROM_CPU_INTR2);
        interrupt.set_interrupt_handler(super::software_interrupt_handler);
        super::load_fpu_values();
        interrupt.raise();
        super::spin_with_fpu_values();
    }

    #[test]
    fn ipc_request(peripherals: Peripherals) {
        super::load_fpu_values();
        Ipc::new(peripherals.IPC).post(Cpu::ProCpu, &super::REQUEST).unwrap();
        super::spin_with_fpu_values();
    }

    #[test]
    async fn scheduler(peripherals: Peripherals) {
        let timer = esp_hal::timer::systimer::SystemTimer::new(peripherals.SYSTIMER);
        esp_rtos::start(timer.alarm0);
        // The capture sets its breakpoint here, after `esp_hal::init` has set up the core.
        unsafe { core::arch::asm!("ebreak") };
        loop {
            embassy_time::Timer::after_millis(5).await;
        }
    }
}
