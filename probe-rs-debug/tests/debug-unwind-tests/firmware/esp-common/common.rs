//! The parts of the ESP32 unwind test cases that don't depend on the esp-hal version. The case
//! files of each esp-hal version include this file as a module.

use core::arch::asm;
use core::hint::black_box;
use core::ptr::read_volatile;

/// Keeps the call before it from becoming a tail call, and keeps functions with otherwise
/// identical bodies apart. Each caller uses its own `ID`, so that the compiler does not merge them.
#[inline(always)]
pub fn no_tail_call<const ID: u32>() {
    unsafe { read_volatile(&ID as *const u32) };
}

/// Halts the core, and halts it again if the debugger resumes it.
#[inline(always)]
pub fn halt<const ID: u32>() -> ! {
    loop {
        no_tail_call::<ID>();
        #[cfg(target_arch = "riscv32")]
        unsafe {
            asm!("ebreak")
        };
        #[cfg(target_arch = "xtensa")]
        unsafe {
            asm!("break 1, 15")
        };
    }
}

/// Clears the unused part of the main stack. Without it, the RAM holds random power-up contents,
/// which don't compress, so every coredump would add its whole RAM to the repository.
///
/// Call it before `esp_hal::init`: interrupts are still off, so nothing uses the stack below this
/// function. It also zeroes the stack guard word, which is harmless without a stack protector.
#[inline(never)]
pub fn clear_free_stack() {
    unsafe extern "C" {
        static _stack_end: u32;
    }
    /// The stack that this function's own frame may still use below the marker.
    const MARGIN: usize = 256;

    let marker = 0u32;
    let top = black_box(&raw const marker) as usize - MARGIN;
    let mut address = (&raw const _stack_end) as usize;
    while address < top {
        unsafe { core::ptr::write_volatile(address as *mut u32, 0) };
        address += 4;
    }
}

/// Runs a semihosting call with the operation `op` and the parameter `parameter`.
#[inline(always)]
fn semihosting_call(op: u32, parameter: usize) {
    #[cfg(target_arch = "riscv32")]
    unsafe {
        // The sequence starts 2 bytes past a word boundary on purpose. The RISC-V semihosting spec
        // allows that as long as the sequence stays in one page, and the debugger must handle it.
        // The panic case covers the aligned sequence of the semihosting crate.
        asm!(
            ".balign 4",
            "c.nop",
            ".option push",
            ".option norvc",
            "slli x0, x0, 0x1f",
            "ebreak",
            "srai x0, x0, 7",
            ".option pop",
            inout("a0") op => _,
            in("a1") parameter,
        )
    };
    #[cfg(target_arch = "xtensa")]
    unsafe {
        asm!("break 1, 14", inout("a2") op => _, in("a3") parameter)
    };
}

// semihosting_exit and semihosting_exit_extended: the program ends with a semihosting call, which
// the debugger must handle. A debugger that resumes the core gets the same call again.

/// `SYS_EXIT` with the reason `ADP_Stopped_InternalError`. On a 32-bit target, the reason is the
/// parameter itself.
#[inline(never)]
#[unsafe(no_mangle)]
pub fn semihosting_exit_internal_error() -> ! {
    loop {
        semihosting_call(0x18, 0x2_0024);
    }
}

/// `SYS_EXIT_EXTENDED` with the reason `ADP_Stopped_ApplicationExit` and the exit code 3.
#[inline(never)]
#[unsafe(no_mangle)]
pub fn semihosting_exit_extended() -> ! {
    let parameters: [u32; 2] = [0x2_0026, 3];
    loop {
        semihosting_call(0x20, parameters.as_ptr() as usize);
    }
}

// full_unwind: a call chain with locals of many kinds, which the debugger must show in every frame.

pub static GREETING: &str = "Hello from the unwind tests";
pub static mut CALL_COUNT: u32 = 0;
pub static TABLE: [u16; 6] = [1, 1, 2, 3, 5, 8];

#[derive(Clone, Copy, Debug)]
#[allow(dead_code, reason = "only the debugger reads the fields")]
pub enum Shape {
    Circle { radius: f32 },
    Rectangle { width: u16, height: u16 },
    Point,
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code, reason = "only the debugger reads the fields")]
pub struct Sensor<'a> {
    pub name: &'a str,
    pub reading: Option<i32>,
    pub history: [u8; 4],
    pub shape: Shape,
}

#[inline(never)]
#[unsafe(no_mangle)]
pub fn full_unwind() -> ! {
    let sensors = [
        Sensor {
            name: "thermometer",
            reading: Some(-12),
            history: [1, 2, 3, 4],
            shape: Shape::Circle { radius: 1.5 },
        },
        Sensor {
            name: "door",
            reading: None,
            history: [0; 4],
            shape: Shape::Rectangle {
                width: 20,
                height: 210,
            },
        },
        Sensor {
            name: "button",
            reading: Some(1),
            history: [9, 8, 7, 6],
            shape: Shape::Point,
        },
    ];
    let result: Result<u64, &str> = Err("not yet");
    let tuple = (b'x', 0.25f64, true);
    unsafe { CALL_COUNT += 1 };
    black_box((&sensors, &result, &tuple, GREETING, &TABLE));
    walk_sensors(&sensors[..], 0)
}

/// Recurses once per sensor, then halts.
#[inline(never)]
#[unsafe(no_mangle)]
pub fn walk_sensors(sensors: &[Sensor<'_>], index: usize) -> ! {
    let sensor = &sensors[index];
    let label = sensor.name;
    let value = sensor.reading.unwrap_or(i32::MIN);
    black_box((sensor, label, value));
    if index + 1 < sensors.len() {
        walk_sensors(sensors, index + 1)
    } else {
        halt::<1>()
    }
}

// panic_in_call_chain: a panic three calls deep, which ends in the panic handler of
// embedded-test and its semihosting call.

#[inline(never)]
#[unsafe(no_mangle)]
pub fn panic_level_a(value: u32) {
    panic_level_b(value + 1);
    no_tail_call::<2>();
}

#[inline(never)]
#[unsafe(no_mangle)]
pub fn panic_level_b(value: u32) {
    panic_level_c(value * 2);
    no_tail_call::<3>();
}

#[inline(never)]
#[unsafe(no_mangle)]
pub fn panic_level_c(value: u32) {
    if black_box(value) > 0 {
        panic!("the unwind test panics with {}", value);
    }
    no_tail_call::<4>();
}

// exception_in_call_chain: an illegal instruction two calls deep, which ends in the exception
// handler.

#[inline(never)]
#[unsafe(no_mangle)]
pub fn exception_level_a() {
    exception_level_b();
    no_tail_call::<5>();
}

#[inline(never)]
#[unsafe(no_mangle)]
pub fn exception_level_b() {
    #[cfg(target_arch = "riscv32")]
    unsafe {
        asm!("unimp")
    };
    #[cfg(target_arch = "xtensa")]
    unsafe {
        asm!("ill")
    };
    no_tail_call::<6>();
}

// window_spill: a call chain deeper than the Xtensa register file, so that the older frames are
// spilled to the stack.

#[inline(never)]
#[unsafe(no_mangle)]
pub fn window_spill(depth: u32) -> u32 {
    let local = black_box(depth * 3);
    if depth == 0 {
        halt::<7>()
    }
    let result = window_spill(depth - 1);
    black_box(result + local)
}
