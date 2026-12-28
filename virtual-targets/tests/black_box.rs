use std::time::Duration;

use probe_rs::{CoreInterface, CoreStatus, MemoryInterface, RegisterValue, probe::WireProtocol};

use virtual_targets::{TargetHandle, attach_cortex_m3};

const CODE: u64 = 0x1000;

fn prepare_program(target: &TargetHandle) {
    target.write_vector_table(CODE as u32, 0x2000_0000);
    target.write_halfwords(CODE, &[0x2042, 0x3001, 0xBF00, 0xE7FE]);
}

fn reg_u32(core: &mut impl CoreInterface, id: probe_rs::RegisterId) -> u32 {
    match core.read_core_reg(id).unwrap() {
        RegisterValue::U32(value) => value,
        RegisterValue::U64(value) => value as u32,
        other => panic!("unexpected register value {other:?}"),
    }
}

#[test]
fn jtag_attach_halt_step_reset_and_memory() {
    let target = TargetHandle::new_arm_m3();
    prepare_program(&target);
    target.write_word(0x2000_0000, 0xCAFE_BABE);

    let mut session = attach_cortex_m3(target, WireProtocol::Jtag).expect("JTAG attach failed");
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    assert_eq!(core.read_word_32(0x2000_0000).unwrap(), 0xCAFE_BABE);
    core.write_word_32(0x2000_0004, 0x1234_5678).unwrap();
    assert_eq!(core.read_word_32(0x2000_0004).unwrap(), 0x1234_5678);

    core.write_core_reg(core.program_counter().id(), RegisterValue::U32(CODE as u32))
        .unwrap();
    core.step().unwrap();
    let pc_id = core.program_counter().id();
    let r0_id = core.registers().get_argument_register(0).unwrap().id();
    assert_eq!(reg_u32(&mut core, pc_id), (CODE + 2) as u32);
    assert_eq!(reg_u32(&mut core, r0_id), 0x42);

    let info = core.reset_and_halt(Duration::from_millis(100)).unwrap();
    assert_eq!(info.pc, CODE);
}

#[test]
fn jtag_wait_retry_clears_overrun_with_abort_bits() {
    let target = TargetHandle::new_arm_m3();
    prepare_program(&target);
    target.write_word(0x2000_1000, 0x5566_7788);

    let mut session = attach_cortex_m3(target.clone(), WireProtocol::Jtag).unwrap();
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    target.fail_next_jtag_ap_with_wait();
    let value = core.read_word_32(0x2000_1000).unwrap();
    assert_eq!(value, 0x5566_7788);
    assert!(!target.sticky_flags_set(), "ABORT did not clear STICKYORUN");
}

#[test]
fn swd_attach_step_and_breakpoint() {
    let target = TargetHandle::new_arm_m3();
    prepare_program(&target);

    let mut session = attach_cortex_m3(target, WireProtocol::Swd).expect("SWD attach failed");
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    core.write_core_reg(core.program_counter().id(), RegisterValue::U32(CODE as u32))
        .unwrap();
    core.set_hw_breakpoint_unit(0, CODE + 4).unwrap();
    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(100))
        .unwrap();
    assert!(matches!(core.status().unwrap(), CoreStatus::Halted(_)));
    let pc_id = core.program_counter().id();
    assert_eq!(reg_u32(&mut core, pc_id), (CODE + 4) as u32);
}
