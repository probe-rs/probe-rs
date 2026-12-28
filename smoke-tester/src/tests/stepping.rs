use std::time::{Duration, Instant};

use linkme::distributed_slice;
use probe_rs::{
    Architecture, BreakpointCause, Core, CoreRegister, CoreStatus, Error, HaltReason,
    MemoryInterface, MemoryMappedRegister, architecture::arm::armv7m::Dhcsr, config::MemoryRegion,
    probe::DebugProbeError,
};

use crate::{CORE_TESTS, TestResult, dut_definition::DutDefinition, skip_test};

const TEST_CODE: &[u8] = include_bytes!("test_arm.bin");

/// A test program from `create_assembly.sh`. It steps one instruction, runs to a breakpoint
/// instruction, then runs a loop to a second breakpoint instruction that ends the test.
struct SteppingProgram {
    code: &'static [u8],
    /// The size of each instruction of the program.
    instruction_size: u64,
    /// The offset of the first breakpoint instruction.
    first_break: u64,
    /// The offset of the last breakpoint instruction.
    last_break: u64,
    /// The halt reasons that a breakpoint instruction reports.
    break_causes: &'static [BreakpointCause],
}

fn stepping_program(core: &Core) -> SteppingProgram {
    match core.architecture() {
        Architecture::Arm => SteppingProgram {
            code: TEST_CODE,
            instruction_size: 2,
            first_break: 0x6,
            last_break: 0x10,
            break_causes: &[BreakpointCause::Hardware, BreakpointCause::Unknown],
        },
        Architecture::Xtensa => SteppingProgram {
            code: include_bytes!("test_xtensa.bin"),
            instruction_size: 3,
            first_break: 0x9,
            last_break: 0x15,
            break_causes: &[BreakpointCause::Software],
        },
        Architecture::Riscv => SteppingProgram {
            code: include_bytes!("test_riscv.bin"),
            instruction_size: 4,
            first_break: 0xc,
            last_break: 0x1c,
            break_causes: &[BreakpointCause::Software],
        },
    }
}

#[smoke_tester_macros::test(core)]
fn test_stepping(_definition: &DutDefinition, core: &mut Core) -> TestResult {
    println!("Testing stepping on core {}...", core.id());

    let program = stepping_program(core);

    let Some(code_load_address) = code_load_address(core) else {
        skip_test!("No RAM configured for core, unable to test stepping");
    };

    core.reset_and_halt(Duration::from_millis(500))?;

    core.write_8(code_load_address, program.code)?;

    let registers = core.registers();
    core.write_core_reg(registers.pc().unwrap(), code_load_address)?;

    let core_information = core.step()?;

    let expected_pc = code_load_address + program.instruction_size;

    let core_status = core.status()?;

    assert_eq!(
        core_information.pc, expected_pc,
        "After stepping, PC should be at 0x{:08x}, but is at 0x{:08x}. Core state: {:?}",
        expected_pc, core_information.pc, core_status
    );
    if core_status != CoreStatus::Halted(HaltReason::Step) {
        log::warn!("Unexpected core status: {core_status:?}!");
    }

    let counter_register = registers.argument_register(0);
    let result_register = registers.argument_register(2);

    let counter: u64 = core.read_core_reg(counter_register)?;

    assert_eq!(counter, 0);

    println!("Counter value ok!");

    println!(
        "Core halted at {:#08x}, now trying to run...",
        core_information.pc
    );

    // Run up to the first breakpoint instruction
    let break_address = code_load_address + program.first_break;
    core.run()?;

    wait_for_halt(core, result_register)?;

    println!("Core halted again!");

    expect_break(core, &program, break_address)?;

    println!("Core halted at {break_address:#08x}, now trying to run...");

    // Skip the breakpoint instruction.
    let next_address = break_address + program.instruction_size;
    core.write_core_reg(core.program_counter(), next_address)?;

    println!("Run core again, with pc = {next_address:#010x}");

    // Run to the finish
    core.run()?;

    wait_for_halt(core, result_register)?;

    expect_break(core, &program, code_load_address + program.last_break)?;

    // The result register is 1 at the end of the test.
    let result: u64 = core.read_core_reg(result_register)?;
    assert_eq!(1, result);

    Ok(())
}

/// Returns the start of the RAM that the stepping program runs from.
fn code_load_address(core: &Core) -> Option<u64> {
    let mut ram_regions = core
        .memory_regions()
        .filter_map(MemoryRegion::as_ram_region)
        .filter(|r| r.is_executable());
    // ESP targets list the data bus windows of their RAM, which the core does not fetch
    // instructions from, before the instruction bus windows.
    let ram_region = if core.architecture() != Architecture::Arm {
        ram_regions.last()
    } else {
        ram_regions.next()
    };
    ram_region.map(|region| region.range.start)
}

/// Waits for the core to halt, or halts it and prints where it was.
fn wait_for_halt(core: &mut Core, result_register: &CoreRegister) -> Result<(), Error> {
    match core.wait_for_core_halted(Duration::from_millis(100)) {
        Ok(()) => Ok(()),
        Err(Error::Probe(DebugProbeError::Timeout)) => {
            println!("Core did not halt after timeout!");
            core.halt(Duration::from_millis(100))?;

            let pc: u64 = core.read_core_reg(core.program_counter())?;

            println!("Core stopped at: {pc:#08x}");

            let result: u64 = core.read_core_reg(result_register)?;

            println!("result = {result:#08x}");
            Ok(())
        }
        Err(other) => Err(other),
    }
}

/// Checks that the core halted on the breakpoint instruction at `address` of `program`.
fn expect_break(core: &mut Core, program: &SteppingProgram, address: u64) -> Result<(), Error> {
    let core_status = core.status()?;

    assert!(
        matches!(
            core_status,
            CoreStatus::Halted(HaltReason::Breakpoint(cause)) if program.break_causes.contains(&cause)
        ),
        "Unexpected core status: {core_status:?}"
    );

    let pc: u64 = core.read_core_reg(core.program_counter())?;

    assert_eq!(pc, address, "{pc:#08x} != {address:#08x}");
    Ok(())
}

/// A breakpoint instruction, then `loop: <add 1 to the first argument register>; <jump to loop>`,
/// and the offset of `loop`.
fn breakpoint_then_loop(core: &Core) -> Option<(&'static [u32], u64)> {
    match core.architecture() {
        // `ebreak; addi a0, a0, 1; j loop`
        Architecture::Riscv => Some((&[0x0010_0073, 0x0015_0513, 0xffdf_f06f], 4)),
        // `bkpt 0; adds r0, #1; b loop; nop`
        Architecture::Arm if core.core_type().is_cortex_m() => {
            Some((&[0x3001_be00, 0xbf00_e7fd], 2))
        }
        // `break 0, 0; addi a2, a2, 1; j loop`
        Architecture::Xtensa => Some((&[0x2200_4000, 0xfe46_01c2, 0x0000_00ff], 3)),
        Architecture::Arm => None,
    }
}

#[smoke_tester_macros::test(core)]
fn test_run_from_hw_breakpoint_after_sw_breakpoint(
    _definition: &DutDefinition,
    core: &mut Core,
) -> TestResult {
    let Some((code, loop_offset)) = breakpoint_then_loop(core) else {
        skip_test!("Only implemented for RISC-V, Cortex-M and Xtensa");
    };

    let ram_regions: Vec<_> = core
        .memory_regions()
        .filter_map(MemoryRegion::as_ram_region)
        .filter(|r| r.is_executable())
        .cloned()
        .collect();

    core.reset_and_halt(Duration::from_millis(500))?;

    // ESP targets list a data bus window (ESP32-C3) or a cached alias (ESP32-P4) before the RAM
    // that the core fetches instructions from. Older Cortex-M breakpoint units only reach
    // addresses below 0x2000_0000. The RISC-V semihosting check reads the word before the
    // breakpoint instruction.
    let Some(code_load_address) = ram_regions.iter().rev().find_map(|region| {
        let code_load_address = region.range.start + 16;
        core.set_hw_breakpoint(code_load_address + loop_offset)
            .ok()
            .map(|_| code_load_address)
    }) else {
        skip_test!("No executable RAM region takes a hardware breakpoint");
    };
    let loop_address = code_load_address + loop_offset;

    core.write_32(code_load_address, code)?;

    let counter_register = core.registers().argument_register(0);
    core.write_core_reg(counter_register, 0u32)?;
    core.write_core_reg(core.program_counter(), code_load_address)?;

    // Observe the halt through `status`. `wait_for_core_halted` resets the state of the previous
    // halt.
    core.run()?;
    expect_breakpoint_halt(core, code_load_address)?;

    core.run()?;
    expect_breakpoint_halt(core, loop_address)?;
    let counter: u64 = core.read_core_reg(counter_register)?;
    assert_eq!(counter, 0);

    // Running from a hardware breakpoint executes its instruction once before the next hit.
    core.run()?;
    expect_breakpoint_halt(core, loop_address)?;
    let counter: u64 = core.read_core_reg(counter_register)?;
    assert_eq!(counter, 1, "the core halted again without running the loop");

    // The first instruction of the loop is as long as the breakpoint instruction.
    let stepped = core.step()?;
    assert_eq!(stepped.pc, loop_address + loop_offset);
    let counter: u64 = core.read_core_reg(counter_register)?;
    assert_eq!(counter, 2);

    core.run()?;
    expect_breakpoint_halt(core, loop_address)?;

    core.clear_hw_breakpoint(loop_address)?;

    Ok(())
}

fn expect_breakpoint_halt(core: &mut Core, address: u64) -> Result<(), Error> {
    let start = Instant::now();
    loop {
        if let CoreStatus::Halted(reason) = core.status()? {
            let pc: u64 = core.read_core_reg(core.program_counter())?;
            assert!(
                matches!(reason, HaltReason::Breakpoint(_)) && pc == address,
                "Expected a breakpoint at {address:#010x}, the core halted at {pc:#010x}: {reason:?}"
            );
            return Ok(());
        }
        if start.elapsed() > Duration::from_millis(100) {
            core.halt(Duration::from_millis(100))?;
            let pc: u64 = core.read_core_reg(core.program_counter())?;
            panic!("Core did not halt, stopped it at {pc:#010x}");
        }
    }
}

#[smoke_tester_macros::test(core)]
fn test_reset_after_step(_definition: &DutDefinition, core: &mut Core) -> TestResult {
    if !core.core_type().is_cortex_m() {
        skip_test!("Only implemented for Cortex-M");
    }

    let ram_region = core
        .memory_regions()
        .filter_map(MemoryRegion::as_ram_region)
        .find(|r| r.is_executable());

    let Some(ram_region) = ram_region else {
        skip_test!("No RAM configured for core, unable to test reset after a step");
    };

    let code_load_address = ram_region.range.start;
    let pc = core.registers().pc().unwrap();

    core.write_8(code_load_address, TEST_CODE)?;
    core.write_core_reg(pc, code_load_address)?;
    core.step()?;
    core.reset()?;
    // The program in flash may hit a BKPT with halting debug still enabled after reset(), so a
    // halt on a breakpoint is accepted. Any other halt reason means the core stayed halted.
    let status = core.status()?;
    let dhcsr = Dhcsr(core.read_word_32(Dhcsr::ADDRESS_OFFSET)?);
    if let CoreStatus::Halted(reason) = status {
        let pc_value: u64 = core.read_core_reg(pc)?;
        assert!(
            matches!(reason, HaltReason::Breakpoint(_)),
            "Core halted after a reset following a step: {reason:?}, PC {pc_value:#010x}, DHCSR {:#010x}",
            dhcsr.0
        );
    }
    assert!(
        !dhcsr.c_step() && !dhcsr.c_maskints(),
        "DHCSR after reset following a step: {:#010x}",
        dhcsr.0
    );

    core.halt(Duration::from_millis(100))?;
    core.write_8(code_load_address, TEST_CODE)?;
    core.write_core_reg(pc, code_load_address)?;
    core.step()?;
    core.reset_and_halt(Duration::from_millis(500))?;
    let dhcsr = Dhcsr(core.read_word_32(Dhcsr::ADDRESS_OFFSET)?);
    assert!(
        !dhcsr.c_step() && !dhcsr.c_maskints() && dhcsr.c_debugen(),
        "DHCSR after reset_and_halt following a step: {:#010x}",
        dhcsr.0
    );

    Ok(())
}
