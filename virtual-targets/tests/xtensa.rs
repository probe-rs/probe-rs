use std::time::Duration;

use probe_rs::{
    CoreInterface, CoreStatus, HaltReason, MemoryInterface, RegisterValue, probe::WireProtocol,
};

use virtual_targets::{TargetHandle, attach_from_yaml};

const START: u32 = 0x1000;

fn xtensa_yaml(name: &str, windowed: bool, fpu: bool) -> String {
    let window = if windowed {
        "window_properties: { num_aregs: 64 }"
    } else {
        "window_properties: null"
    };
    let fpu_yaml = if fpu {
        "fpu: { double_precision: false }"
    } else {
        "fpu: null"
    };
    format!(
        r#"name: {name}
variants:
  - name: {name}
    cores:
      - name: core0
        type: xtensa
        core_access_options: !Xtensa
          jtag_tap: 0
          core_properties:
            debug_level: 6
            hw_breakpoint_num: 2
            {window}
            {fpu_yaml}
    memory_map:
      - !Ram
        name: MEM
        range:
          start: 0x0
          end: 0x100000
        cores:
          - core0
    jtag:
      scan_chain:
        - name: xtensa
          ir_len: 5
"#
    )
}

fn attach_xtensa(target: TargetHandle, name: &str) -> probe_rs::Session {
    let yaml = xtensa_yaml(name, false, false);
    attach_from_yaml(target, WireProtocol::Jtag, &yaml, name).unwrap()
}

fn read_pc(core: &mut probe_rs::Core<'_>) -> u32 {
    let id = core.program_counter().id;
    match CoreInterface::read_core_reg(core, id).unwrap() {
        RegisterValue::U32(value) => value,
        RegisterValue::U64(value) => value as u32,
        other => panic!("unexpected PC value {other:?}"),
    }
}

fn write_pc(core: &mut probe_rs::Core<'_>, pc: u32) {
    let id = core.program_counter().id;
    CoreInterface::write_core_reg(core, id, RegisterValue::U32(pc)).unwrap();
}

#[test]
fn xtensa_halts_steps_breaks_and_resets_over_jtag_xdm() {
    let target = TargetHandle::new_xtensa(START);
    let mut session = attach_xtensa(target.clone(), "BlackBoxXtensa");

    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    assert!(matches!(core.status().unwrap(), CoreStatus::Halted(_)));
    write_pc(&mut core, START);
    let info = core.step().unwrap();
    assert_eq!(
        info.pc,
        u64::from(START + 3),
        "step advances 3-byte instruction"
    );
    assert_eq!(read_pc(&mut core), START + 3);

    let units = core.available_breakpoint_units().unwrap();
    assert_eq!(units, 2);
    core.set_hw_breakpoint_unit(0, u64::from(START + 6))
        .unwrap();
    assert_eq!(
        core.hw_breakpoints().unwrap(),
        vec![Some(u64::from(START + 6)), None]
    );
    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(200))
        .unwrap();
    assert!(matches!(
        core.status().unwrap(),
        CoreStatus::Halted(HaltReason::Breakpoint(_))
    ));
    assert_eq!(read_pc(&mut core), START + 6);

    let info = core.reset_and_halt(Duration::from_millis(100)).unwrap();
    assert_eq!(info.pc, u64::from(START));
    assert_eq!(read_pc(&mut core), START, "PC register reflects reset PC");
}

#[test]
fn xtensa_step_from_hardware_breakpoint_advances_once() {
    let target = TargetHandle::new_xtensa(START);
    let mut session = attach_xtensa(target, "BlackBoxXtensaBpStep");
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    write_pc(&mut core, START);
    core.set_hw_breakpoint_unit(0, u64::from(START + 3))
        .unwrap();

    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(100))
        .unwrap();
    assert!(matches!(
        core.status().unwrap(),
        CoreStatus::Halted(HaltReason::Breakpoint(_))
    ));
    assert_eq!(read_pc(&mut core), START + 3);

    let info = core.step().unwrap();
    assert_eq!(
        info.pc,
        u64::from(START + 6),
        "step from breakpoint must execute one instruction"
    );
    assert_eq!(
        core.hw_breakpoints().unwrap(),
        vec![Some(u64::from(START + 3)), None],
        "breakpoint configuration preserved"
    );
}

#[test]
fn xtensa_slow_memory_write_is_flushed_on_return() {
    let target = TargetHandle::new_xtensa(START);
    let mut session = attach_xtensa(target.clone(), "BlackBoxXtensaFlush");
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    let addr = 0x3000u64;
    core.write_word_32(addr, 0xA5A5_5A5A).unwrap();
    assert_eq!(
        target.read_target_memory_word(addr),
        0xA5A5_5A5A,
        "slow memory write must reach target memory before write_word_32 returns"
    );
}

#[test]
fn xtensa_memory_access_via_session() {
    let target = TargetHandle::new_xtensa(START);
    let mut session = attach_xtensa(target, "BlackBoxXtensaMem");
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    core.write_word_32(0x2000, 0xCAFE_BABE).unwrap();
    assert_eq!(core.read_word_32(0x2000).unwrap(), 0xCAFE_BABE);
    core.write_word_32(0x2004, 0x1234_5678).unwrap();
    let mut words = [0u32; 2];
    core.read_32(0x2000, &mut words).unwrap();
    assert_eq!(words, [0xCAFE_BABE, 0x1234_5678]);
}

#[test]
fn xtensa_execution_error_paths_via_public_memory_access() {
    use virtual_targets::InjectedExecError;

    let target = TargetHandle::new_xtensa(START);
    target.write_word(0x2000, 0x1234_5678);
    let mut session = attach_xtensa(target.clone(), "BlackBoxXtensaExecErr");
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    target.set_xtensa_exec_error(Some(InjectedExecError::Exception));
    let err = core.read_word_32(0x2000);
    assert!(err.is_err(), "expected ExecException error, got {err:?}");
    assert_eq!(core.read_word_32(0x2000).unwrap(), 0x1234_5678);

    target.set_xtensa_exec_error(Some(InjectedExecError::Ignored));
    let err = core.read_word_32(0x2000);
    assert!(
        err.is_err(),
        "expected InstructionIgnored error, got {err:?}"
    );
    assert_eq!(core.read_word_32(0x2000).unwrap(), 0x1234_5678);

    target.set_xtensa_exec_error(Some(InjectedExecError::Overrun));
    assert_eq!(core.read_word_32(0x2000).unwrap(), 0x1234_5678);

    target.set_xtensa_exec_error(Some(InjectedExecError::Busy));
    assert_eq!(core.read_word_32(0x2000).unwrap(), 0x1234_5678);
}

#[test]
fn xtensa_tap_nar_status_busy_and_error() {
    let target = TargetHandle::new_xtensa(START);
    target.write_word(0x2000, 0x1234_5678);
    let mut session = attach_xtensa(target.clone(), "BlackBoxXtensaNarStatus");
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    target.set_xtensa_nar_status(Some(2)); // busy
    assert_eq!(core.read_word_32(0x2000).unwrap(), 0x1234_5678);

    target.set_xtensa_nar_status(Some(1)); // error
    let err = core.read_word_32(0x2000);
    assert!(err.is_err(), "expected NAR status error, got {err:?}");
}

#[test]
fn xtensa_fpu_and_windowed_registers() {
    // FPU profile.
    {
        let target = TargetHandle::new_xtensa(START);
        let yaml = xtensa_yaml("BlackBoxXtensaFpu", false, true);
        let mut session =
            attach_from_yaml(target, WireProtocol::Jtag, &yaml, "BlackBoxXtensaFpu").unwrap();
        let mut core = session.core(0).unwrap();
        core.halt(Duration::from_millis(100)).unwrap();
        assert!(core.fpu_support().unwrap());
        assert_eq!(core.floating_point_register_count().unwrap(), 16);

        let f0 = probe_rs::RegisterId(0x0200);
        let f15 = probe_rs::RegisterId(0x020F);
        CoreInterface::write_core_reg(&mut core, f0, RegisterValue::U32(0x1234_5678)).unwrap();
        CoreInterface::write_core_reg(&mut core, f15, RegisterValue::U32(0xDEAD_BEEF)).unwrap();
        assert_eq!(
            CoreInterface::read_core_reg(&mut core, f0).unwrap(),
            RegisterValue::U32(0x1234_5678)
        );
        assert_eq!(
            CoreInterface::read_core_reg(&mut core, f15).unwrap(),
            RegisterValue::U32(0xDEAD_BEEF)
        );

        let fcr = probe_rs::RegisterId(0x0300 | 232);
        let fsr = probe_rs::RegisterId(0x0300 | 233);
        CoreInterface::write_core_reg(&mut core, fcr, RegisterValue::U32(0xA5A5_5A5A)).unwrap();
        CoreInterface::write_core_reg(&mut core, fsr, RegisterValue::U32(0x5A5A_A5A5)).unwrap();
        assert_eq!(
            CoreInterface::read_core_reg(&mut core, fcr).unwrap(),
            RegisterValue::U32(0xA5A5_5A5A)
        );
        assert_eq!(
            CoreInterface::read_core_reg(&mut core, fsr).unwrap(),
            RegisterValue::U32(0x5A5A_A5A5)
        );
    }

    // Windowed register profile.
    {
        let target = TargetHandle::new_xtensa(START);
        target.seed_xtensa_window_state();
        let yaml = xtensa_yaml("BlackBoxXtensaWin", true, false);
        let mut session = attach_from_yaml(
            target.clone(),
            WireProtocol::Jtag,
            &yaml,
            "BlackBoxXtensaWin",
        )
        .unwrap();
        let mut core = session.core(0).unwrap();
        core.halt(Duration::from_millis(100)).unwrap();
        core.spill_registers().unwrap();

        let a0 = probe_rs::RegisterId(0);
        let a15 = probe_rs::RegisterId(15);
        assert_eq!(
            CoreInterface::read_core_reg(&mut core, a0).unwrap(),
            RegisterValue::U32(0x1000_0004)
        );
        assert_eq!(
            CoreInterface::read_core_reg(&mut core, a15).unwrap(),
            RegisterValue::U32(0x1000_0013)
        );

        CoreInterface::write_core_reg(&mut core, a0, RegisterValue::U32(0xCAFE_BABE)).unwrap();
        assert_eq!(target.xtensa_cpu_register(4), 0xCAFE_BABE);
    }
}
