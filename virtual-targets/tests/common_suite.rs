use std::time::Duration;

use probe_rs::{
    CoreInterface, CoreStatus, HaltReason, MemoryInterface, RegisterValue, probe::WireProtocol,
};

use virtual_targets::{TargetHandle, attach_cortex_m3};

const START: u64 = 0x1000;
const DATA: u64 = 0x2000_0000;

fn reg_u32(core: &mut probe_rs::Core<'_>, id: probe_rs::RegisterId) -> u32 {
    match CoreInterface::read_core_reg(core, id).unwrap() {
        RegisterValue::U32(value) => value,
        RegisterValue::U64(value) => value as u32,
        other => panic!("unexpected register value {other:?}"),
    }
}

fn write_pc(core: &mut probe_rs::Core<'_>, pc: u32) {
    let id = core.program_counter().id();
    CoreInterface::write_core_reg(core, id, RegisterValue::U32(pc)).unwrap();
}

fn check_common_core_suite(protocol: WireProtocol) {
    let target = TargetHandle::new_arm_m3();
    target.write_vector_table((START | 1) as u32, (DATA + 0x1000) as u32);
    // MOVS r0, #0x42; ADDS r0, #1; NOP; B .
    target.write_halfwords(START, &[0x2042, 0x3001, 0xBF00, 0xE7FE]);

    let mut session = attach_cortex_m3(target, protocol).unwrap();
    assert_eq!(session.target().cores.len(), 1);
    let mut core = session.core(0).unwrap();

    core.halt(Duration::from_millis(100)).unwrap();
    assert!(matches!(core.status().unwrap(), CoreStatus::Halted(_)));

    write_pc(&mut core, START as u32);
    core.step().unwrap();
    let pc_id = core.program_counter().id();
    let r0 = core.registers().get_argument_register(0).unwrap().id();
    assert_eq!(reg_u32(&mut core, pc_id), (START + 2) as u32);
    assert_eq!(reg_u32(&mut core, r0), 0x42);

    core.step().unwrap();
    assert_eq!(reg_u32(&mut core, pc_id), (START + 4) as u32);
    assert_eq!(reg_u32(&mut core, r0), 0x43);

    let units = core.available_breakpoint_units().unwrap() as usize;
    assert_eq!(units, 6);
    for unit in 0..units {
        core.set_hw_breakpoint_unit(unit, START + 2 * (unit as u64 + 1))
            .unwrap();
    }
    let configured = core.hw_breakpoints().unwrap();
    assert_eq!(configured.len(), units);
    for (unit, address) in configured.iter().enumerate() {
        assert_eq!(
            *address,
            Some(START + 2 * (unit as u64 + 1)),
            "unit {unit} mismatch"
        );
    }

    // Clear all breakpoints, then run into unit 0 at the second instruction.
    for unit in 0..units {
        core.clear_hw_breakpoint_unit(unit).unwrap();
    }
    assert!(core.hw_breakpoints().unwrap().iter().all(Option::is_none));

    core.set_hw_breakpoint_unit(0, START + 2).unwrap();
    write_pc(&mut core, START as u32);
    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(100))
        .unwrap();
    assert!(matches!(
        core.status().unwrap(),
        CoreStatus::Halted(HaltReason::Breakpoint(_))
    ));
    assert_eq!(reg_u32(&mut core, pc_id), (START + 2) as u32);

    for unit in 0..units {
        core.clear_hw_breakpoint_unit(unit).unwrap();
    }

    let words: Vec<u32> = (0..16).map(|i| 0xA500_0000 | (i * 37)).collect();
    core.write_32(DATA, &words).unwrap();
    let mut read_back = vec![0u32; words.len()];
    core.read_32(DATA, &mut read_back).unwrap();
    assert_eq!(read_back, words);

    let reset = core.reset_and_halt(Duration::from_millis(100)).unwrap();
    assert_eq!(reset.pc, START);
    let sp = core.stack_pointer().id();
    assert_eq!(reg_u32(&mut core, sp), (DATA + 0x1000) as u32);
}

#[test]
fn jtag_common_core_suite() {
    check_common_core_suite(WireProtocol::Jtag);
}

#[test]
fn swd_common_core_suite() {
    check_common_core_suite(WireProtocol::Swd);
}

#[test]
fn jtag_multiple_waits_during_block_reads_and_writes() {
    let target = TargetHandle::new_arm_m3();
    target.write_vector_table(0x1001, 0x2000_4000);
    let mut session = attach_cortex_m3(target.clone(), WireProtocol::Jtag).unwrap();
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    for attempt in 0..4 {
        for i in 0..12u32 {
            target.write_word(DATA + u64::from(i) * 4, attempt + i * 101);
        }
        for _ in 0..3 {
            target.fail_next_jtag_ap_with_wait();
        }
        let mut values = vec![0u32; 12];
        core.read_32(DATA, &mut values).unwrap();
        assert!(!target.sticky_flags_set());
        let expected: Vec<u32> = (0..12).map(|i| attempt + i * 101).collect();
        assert_eq!(values, expected);

        for _ in 0..2 {
            target.fail_next_jtag_ap_with_wait();
        }
        let written: Vec<u32> = (0..8).map(|i| 0xF000_0000 | (attempt << 8) | i).collect();
        core.write_32(DATA + 0x200, &written).unwrap();
        assert!(!target.sticky_flags_set());
        let mut written_back = vec![0u32; written.len()];
        core.read_32(DATA + 0x200, &mut written_back).unwrap();
        assert_eq!(written_back, written);
    }
}

#[test]
fn swd_wait_retries_clear_overrun_and_preserve_values() {
    let target = TargetHandle::new_arm_m3();
    target.write_vector_table(0x1001, 0x2000_4000);
    for i in 0..8u32 {
        target.write_word(DATA + u64::from(i) * 4, 0x1234_0000 + i);
    }

    let mut session = attach_cortex_m3(target.clone(), WireProtocol::Swd).unwrap();
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    for _ in 0..3 {
        target.fail_next_swd_ap_with_wait();
    }
    let mut values = vec![0u32; 8];
    core.read_32(DATA, &mut values).unwrap();
    assert!(!target.sticky_flags_set());
    let expected: Vec<u32> = (0..8).map(|i| 0x1234_0000 + i).collect();
    assert_eq!(values, expected);
}
