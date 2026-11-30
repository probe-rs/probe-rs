use std::time::{Duration, Instant};

use linkme::distributed_slice;
use probe_rs::{
    Architecture, BreakpointCause, Core, CoreStatus, Error, HaltReason, MemoryInterface,
    MemoryMappedRegister, architecture::arm::armv7m::Dhcsr, config::MemoryRegion,
    probe::DebugProbeError,
};

use crate::{CORE_TESTS, TestResult, dut_definition::DutDefinition, skip_test};

const TEST_CODE: &[u8] = include_bytes!("test_arm.bin");

#[smoke_tester_macros::test(core)]
fn test_stepping(_definition: &DutDefinition, core: &mut Core) -> TestResult {
    println!("Testing stepping on core {}...", core.id());

    if core.architecture() != Architecture::Arm {
        skip_test!("Not implemented for architectures other than ARM");

        /*
        // Not implemented for RISC-V yet
        return Err(TestFailure::UnimplementedForTarget(
            Box::new(definition.chip.clone()),
            format!(
                "Testing stepping is not implemented for {:?} yet.",
                core.architecture()
            ),
        ));
        */
    }

    let ram_region = core
        .memory_regions()
        .filter_map(MemoryRegion::as_ram_region)
        .find(|r| r.is_executable());

    let Some(ram_region) = ram_region else {
        skip_test!("No RAM configured for core, unable to test stepping");
    };

    let code_load_address = ram_region.range.start;

    core.reset_and_halt(Duration::from_millis(500))?;

    core.write_8(code_load_address, TEST_CODE)?;

    let registers = core.registers();
    core.write_core_reg(registers.pc().unwrap(), code_load_address)?;

    let core_information = core.step()?;

    let expected_pc = code_load_address + 2;

    let core_status = core.status()?;

    assert_eq!(
        core_information.pc, expected_pc,
        "After stepping, PC should be at 0x{:08x}, but is at 0x{:08x}. Core state: {:?}",
        expected_pc, core_information.pc, core_status
    );
    if core_status != CoreStatus::Halted(HaltReason::Step) {
        log::warn!("Unexpected core status: {core_status:?}!");
    }

    let r0_value: u64 = core.read_core_reg(registers.core_register(0))?;

    assert_eq!(r0_value, 0);

    println!("R0 value ok!");

    println!(
        "Core halted at {:#08x}, now trying to run...",
        core_information.pc
    );

    // Run up to the software breakpoint (bkpt) at offset 0x6
    let break_address = code_load_address + 0x6;
    core.run()?;

    match core.wait_for_core_halted(Duration::from_millis(100)) {
        Ok(()) => {}
        Err(Error::Probe(DebugProbeError::Timeout)) => {
            println!("Core did not halt after timeout!");
            core.halt(Duration::from_millis(100))?;

            let pc: u64 = core.read_core_reg(core.program_counter())?;

            println!("Core stopped at: {pc:#08x}");

            let r2_val: u64 = core.read_core_reg(registers.core_register(2))?;

            println!("$r2 = {r2_val:#08x}");
        }
        Err(other) => return Err(other.into()),
    }

    println!("Core halted again!");

    let core_status = core.status()?;

    assert!(matches!(
        core_status,
        CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Hardware))
            | CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Unknown))
    ));

    let pc: u64 = core.read_core_reg(core.program_counter())?;

    assert_eq!(pc, break_address);

    println!("Core halted at {pc:#08x}, now trying to run...");

    // Increase PC by 2 to skip breakpoint.
    core.write_core_reg(core.program_counter(), pc + 2)?;

    println!("Run core again, with pc = {:#010x}", pc + 2);

    // Run to the finish
    core.run()?;

    // Final breakpoint is at offset 0x10

    let break_address = code_load_address + 0x10;

    match core.wait_for_core_halted(Duration::from_millis(100)) {
        Ok(()) => {}
        Err(Error::Probe(DebugProbeError::Timeout)) => {
            println!("Core did not halt after timeout!");
            core.halt(Duration::from_millis(100))?;

            let pc: u64 = core.read_core_reg(core.program_counter())?;

            println!("Core stopped at: {pc:#08x}");

            let r2_val: u64 = core.read_core_reg(registers.core_register(2))?;

            println!("$r2 = {r2_val:#08x}");
        }
        Err(other) => return Err(other.into()),
    }

    let core_status = core.status()?;

    assert!(matches!(
        core_status,
        CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Hardware))
            | CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Unknown))
    ));

    let pc: u64 = core.read_core_reg(core.program_counter())?;

    assert_eq!(pc, break_address, "{pc:#08x} != {break_address:#08x}");

    // Register r2 should be 1 to indicate end of test.
    let r2_val: u64 = core.read_core_reg(registers.core_register(2))?;
    assert_eq!(1, r2_val);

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
