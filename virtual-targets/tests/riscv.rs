use std::time::Duration;

use probe_rs::{
    CoreInterface, CoreStatus, MemoryInterface, RegisterValue,
    architecture::riscv::communication_interface::RiscvError, probe::WireProtocol,
};

use virtual_targets::{TargetHandle, attach_from_yaml};

const START: u64 = 0x8000_0000;
const NOP: u32 = 0x0000_0013;
const ADDI_X1_X1_1: u32 = 0x0010_8093;
const EBREAK: u32 = 0x0010_0073;

fn rv_yaml(chip_name: &str, core_type: &str, hart_id: u32) -> String {
    format!(
        r#"name: {chip_name}
variants:
  - name: {chip_name}
    cores:
      - name: core0
        type: {core_type}
        core_access_options: !Riscv
          hart_id: {hart_id}
          jtag_tap: 0
    memory_map:
      - !Ram
        name: MEM
        range:
          start: 0x0
          end: 0x80010000
        cores:
          - core0
"#
    )
}

fn pc_u64(core: &mut probe_rs::Core<'_>) -> u64 {
    let id = core.program_counter().id;
    match core.read_core_reg(id).unwrap() {
        RegisterValue::U32(value) => u64::from(value),
        RegisterValue::U64(value) => value,
        other => panic!("unexpected PC value {other:?}"),
    }
}

fn set_pc(core: &mut probe_rs::Core<'_>, value: u64) {
    let id = core.program_counter().id;
    let value = if core.core_type() == probe_rs::CoreType::Riscv64 {
        RegisterValue::U64(value)
    } else {
        RegisterValue::U32(value as u32)
    };
    core.write_core_reg(id, value).unwrap();
}

fn prepare_rv(target: &TargetHandle) {
    target.set_riscv_reset_and_pc(START);
    target.write_word(START, ADDI_X1_X1_1);
    target.write_word(START + 4, ADDI_X1_X1_1);
    target.write_word(START + 8, NOP);
}

fn attach_rv(target: TargetHandle, name: &str, core_type: &str) -> probe_rs::Session {
    let yaml = rv_yaml(name, core_type, 0);
    attach_from_yaml(target, WireProtocol::Jtag, &yaml, name).unwrap()
}

#[test]
fn rv32_session_step_breakpoint_and_reset_over_jtag_dmi() {
    let target = TargetHandle::new_riscv(32);
    prepare_rv(&target);
    let mut session = attach_rv(target, "BlackBoxRv32", "riscv");

    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    set_pc(&mut core, START);

    let x1 = core
        .registers()
        .all_registers()
        .find(|r| r.name() == "x1")
        .unwrap()
        .id();
    core.write_core_reg(x1, RegisterValue::U32(10)).unwrap();
    let info = core.step().unwrap();
    assert_eq!(info.pc, START + 4, "RV32 single step PC");
    assert_eq!(
        CoreInterface::read_core_reg(&mut core, x1).unwrap(),
        RegisterValue::U32(11),
        "addi x1, x1, 1 result"
    );

    let units = core.available_breakpoint_units().unwrap();
    assert!(units >= 1);
    core.set_hw_breakpoint_unit(0, START + 8).unwrap();
    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(200))
        .unwrap();
    assert!(matches!(core.status().unwrap(), CoreStatus::Halted(_)));
    assert_eq!(pc_u64(&mut core), START + 8);

    let info = core.reset_and_halt(Duration::from_millis(100)).unwrap();
    assert_eq!(info.pc, START, "RV32 reset PC");
}

#[test]
fn rv64_session_step_and_reset_over_jtag_dmi() {
    let target = TargetHandle::new_riscv(64);
    prepare_rv(&target);
    let mut session = attach_rv(target, "BlackBoxRv64", "riscv64");

    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    set_pc(&mut core, START);
    let info = core.step().unwrap();
    assert_eq!(info.pc, START + 4);

    // 64-bit abstract register write/read above 4 GiB.
    let x1 = core
        .registers()
        .all_registers()
        .find(|r| r.name() == "x1")
        .unwrap()
        .id();
    core.write_core_reg(x1, RegisterValue::U64(0x1234_5678_9ABC_DEF0))
        .unwrap();
    assert_eq!(
        CoreInterface::read_core_reg(&mut core, x1).unwrap(),
        RegisterValue::U64(0x1234_5678_9ABC_DEF0)
    );

    let info = core.reset_and_halt(Duration::from_millis(100)).unwrap();
    assert_eq!(info.pc, START);
}

#[test]
fn rv32_ebreak_halts_and_step_skips_it() {
    let target = TargetHandle::new_riscv(32);
    prepare_rv(&target);
    target.write_word(START, NOP);
    target.write_word(START + 4, EBREAK);
    target.write_word(START + 8, NOP);

    let mut session = attach_rv(target, "BlackBoxRvEbreak", "riscv");
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    set_pc(&mut core, START);
    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(100))
        .unwrap();
    assert!(matches!(
        core.status().unwrap(),
        CoreStatus::Halted(probe_rs::HaltReason::Breakpoint(
            probe_rs::BreakpointCause::Software
        ))
    ));
    assert_eq!(pc_u64(&mut core), START + 4);
    assert_eq!(core.step().unwrap().pc, START + 8);
}

#[test]
fn riscv_dmi_busy_and_failed_requests_recover_via_public_memory_reads() {
    let target = TargetHandle::new_riscv(32);
    prepare_rv(&target);
    target.write_word(0x1000, 0xDEAD_BEEF);

    let mut session = attach_rv(target.clone(), "BlackBoxRvDmiFault", "riscv");
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    target.inject_dmi_read_status(3);
    let value = core.read_word_32(0x1000).unwrap();
    assert_eq!(value, 0xDEAD_BEEF, "value after DMI busy recovery");

    target.inject_dmi_read_status(2);
    let failed = core.read_word_32(0x1000);
    assert!(
        failed.is_err(),
        "expected DMI failure error, got {failed:?}"
    );
    assert_eq!(
        core.read_word_32(0x1000).unwrap(),
        0xDEAD_BEEF,
        "read after DMI failure recovery"
    );
}

#[test]
fn riscv_abstract_command_errors_report_kind_and_recover() {
    let target = TargetHandle::new_riscv(32);
    prepare_rv(&target);
    let mut session = attach_rv(target.clone(), "BlackBoxRvAbstractErr", "riscv");

    for kind_code in [3u32, 1, 5, 7] {
        target.queue_cmderr(kind_code);
        let result = {
            let mut interface = session.get_riscv_interface(0).unwrap();
            interface.write_csr(0x7b1, START)
        };
        assert!(
            matches!(result, Err(RiscvError::AbstractCommand(_))),
            "expected abstract command error for code {kind_code}, got {result:?}"
        );
        {
            let mut interface = session.get_riscv_interface(0).unwrap();
            interface.clear_abstractauto();
            interface.write_csr(0x7b1, START + 4).unwrap();
        }
    }

    // mcontrol6 / tdata1 trigger CSRs through public RISC-V interface.
    {
        let mut interface = session.get_riscv_interface(0).unwrap();
        interface.write_csr(0x7a0, 0).unwrap();
        let illegal_tdata1 = (2u64 << 28) | (1 << 12) | (1 << 6) | 1; // action=1 with dmode=0
        interface.write_csr(0x7a1, illegal_tdata1).unwrap();
        let readback = interface.read_csr_progbuf(0x7a1).unwrap();
        assert_eq!((readback >> 12) & 0xF, 0, "dmode WARL field");
    }
}

#[test]
fn riscv_mcontrol_load_trigger_halts_and_reports_timing() {
    for timing_after in [false, true] {
        let target = TargetHandle::new_riscv(32);
        prepare_rv(&target);
        target.write_word(START, 0x2000_00B7); // lui x1, 0x20000
        target.write_word(START + 4, 0x0000_A103); // lw x2, 0(x1)
        target.write_word(START + 8, NOP);
        target.write_word(0x2000_0000, 0xDEAD_BEEF);

        let mut session = attach_rv(target.clone(), "BlackBoxRvTrigger", "riscv");
        {
            let mut interface = session.get_riscv_interface(0).unwrap();
            interface.enter_debug_mode().unwrap();
            interface.halt(Duration::from_millis(100)).unwrap();
            interface.write_csr(0x7a0, 0).unwrap(); // tselect = 0
            let timing = if timing_after { 1u64 << 18 } else { 0 };
            let tdata1 = (2u64 << 28) | (1 << 27) | timing | (1 << 12) | (1 << 6) | 1;
            interface.write_csr(0x7a1, tdata1).unwrap();
            interface.write_csr(0x7a2, 0x2000_0000).unwrap();
            interface.clear_abstractauto();
        }

        let mut core = session.core(0).unwrap();
        core.halt(Duration::from_millis(100)).unwrap();
        let x2 = core
            .registers()
            .all_registers()
            .find(|r| r.name() == "x2")
            .unwrap()
            .id();
        core.write_core_reg(x2, RegisterValue::U32(0x1111_2222))
            .unwrap();
        set_pc(&mut core, START);
        core.run().unwrap();
        core.wait_for_core_halted(Duration::from_millis(200))
            .unwrap();
        assert!(matches!(
            core.status().unwrap(),
            CoreStatus::Halted(probe_rs::HaltReason::Breakpoint(
                probe_rs::BreakpointCause::Hardware
            ))
        ));
        assert_eq!(
            pc_u64(&mut core),
            START + 4 + if timing_after { 4 } else { 0 }
        );
    }
}

#[test]
fn riscv_memory_access_widths_and_program_buffer_override() {
    let target = TargetHandle::new_riscv(32);
    prepare_rv(&target);
    let yaml = r#"name: BlackBoxRvMem
variants:
  - name: BlackBoxRvMem
    cores:
      - name: core0
        type: riscv
        core_access_options: !Riscv
          hart_id: 0
          jtag_tap: 0
          memory_access:
            - range:
                start: 0x2000
                end: 0x3000
              method: program_buffer
    memory_map:
      - !Ram
        name: MEM
        range:
          start: 0x0
          end: 0x80010000
        cores:
          - core0
"#;
    let mut session = attach_from_yaml(target, WireProtocol::Jtag, yaml, "BlackBoxRvMem").unwrap();
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    for base in [0x1000u64, 0x2000u64] {
        core.write_word_32(base, 0x1234_5678).unwrap();
        assert_eq!(core.read_word_32(base).unwrap(), 0x1234_5678);
        assert_eq!(core.read_word_16(base).unwrap(), 0x5678);
        assert_eq!(core.read_word_8(base + 1).unwrap(), 0x56);
        core.write_word_16(base, 0xBEEF).unwrap();
        assert_eq!(core.read_word_32(base).unwrap(), 0x1234_BEEF);
        core.write_32(base + 0x20, &[1, 2, 3, 4]).unwrap();
        let mut block = [0u32; 4];
        core.read_32(base + 0x20, &mut block).unwrap();
        assert_eq!(block, [1, 2, 3, 4]);
    }
}

#[test]
fn riscv_hart_zero_unavailable_keeps_hart_one_enabled() {
    let target = TargetHandle::new_riscv_multi(2, 1, true);
    prepare_rv(&target);
    target.set_hart_unavailable(0);

    // Target YAML exposes the available hart (hart 1) as core0.
    let yaml = rv_yaml("BlackBoxRvHart1", "riscv", 1);
    let mut session =
        attach_from_yaml(target, WireProtocol::Jtag, &yaml, "BlackBoxRvHart1").unwrap();

    {
        let mut interface = session.get_riscv_interface(0).unwrap();
        interface.enter_debug_mode().unwrap();
        assert_eq!(interface.num_harts(), 2);
        assert!(!interface.hart_enabled(0), "hart 0 reported unavailable");
        assert!(interface.hart_enabled(1), "hart 1 reported available");
        assert!(matches!(
            interface.select_hart(0),
            Err(RiscvError::HartUnavailable)
        ));
        interface.select_hart(1).unwrap();
    }

    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    set_pc(&mut core, START);
    assert_eq!(core.step().unwrap().pc, START + 4);
}

#[test]
fn riscv_multi_hart_hartsel_isolates_core_state() {
    let target = TargetHandle::new_riscv_multi(2, 1, true);
    prepare_rv(&target);
    target.write_word(START + 0x100, ADDI_X1_X1_1);
    target.write_word(START + 0x104, NOP);
    target.set_riscv_pc(START + 0x100);

    let yaml = r#"name: BlackBoxRvMulti
variants:
  - name: BlackBoxRvMulti
    cores:
      - name: core0
        type: riscv
        core_access_options: !Riscv
          hart_id: 0
          jtag_tap: 0
      - name: core1
        type: riscv
        core_access_options: !Riscv
          hart_id: 1
          jtag_tap: 0
    memory_map:
      - !Ram
        name: MEM
        range:
          start: 0x0
          end: 0x80010000
        cores:
          - core0
          - core1
"#;
    let mut session =
        attach_from_yaml(target.clone(), WireProtocol::Jtag, yaml, "BlackBoxRvMulti").unwrap();

    {
        let mut core0 = session.core(0).unwrap();
        core0.halt(Duration::from_millis(100)).unwrap();
        set_pc(&mut core0, START);
        core0.step().unwrap();
        assert_eq!(pc_u64(&mut core0), START + 4);
    }
    {
        let mut core1 = session.core(1).unwrap();
        core1.halt(Duration::from_millis(100)).unwrap();
        set_pc(&mut core1, START + 0x100);
        core1.step().unwrap();
        assert_eq!(pc_u64(&mut core1), START + 0x104);
    }
    {
        let mut core0 = session.core(0).unwrap();
        assert_eq!(pc_u64(&mut core0), START + 4, "hart 0 PC preserved");
    }
}
