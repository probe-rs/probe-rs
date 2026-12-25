use std::time::Duration;

use probe_rs::{
    CoreInterface, CoreStatus, HaltReason, MemoryInterface, RegisterId, RegisterValue,
    architecture::arm::FullyQualifiedApAddress, probe::WireProtocol,
};

use virtual_targets::{
    ARM_A_DEBUG_BASE, ARM_V8A_CTI_BASE, ARM_V8A_DEBUG_BASE, TargetHandle, attach_from_yaml,
};

fn a_yaml(name: &str, core_type: &str) -> String {
    let (debug_base, cti_base) = if core_type == "armv8a" {
        (ARM_V8A_DEBUG_BASE, Some(ARM_V8A_CTI_BASE))
    } else {
        (ARM_A_DEBUG_BASE, None)
    };
    let cti_line = cti_base
        .map(|base| format!("          cti_base: {base:#x}\n"))
        .unwrap_or_default();
    format!(
        r#"name: {name}
variants:
  - name: {name}
    cores:
      - name: core0
        type: {core_type}
        core_access_options: !Arm
          ap: !v1 0
          debug_base: {debug_base:#x}
{cti_line}    memory_map:
      - !Ram
        name: RAM
        range:
          start: 0x0
          end: 0x10000000
        cores:
          - core0
"#
    )
}

fn attach_a(
    target: TargetHandle,
    name: &str,
    core_type: &str,
    protocol: WireProtocol,
) -> probe_rs::Session {
    let yaml = a_yaml(name, core_type);
    attach_from_yaml(target, protocol, &yaml, name).unwrap()
}

fn wr(core: &mut probe_rs::Core<'_>, id: u16, value: u32) {
    CoreInterface::write_core_reg(core, RegisterId(id), RegisterValue::U32(value)).unwrap();
}

fn rr(core: &mut probe_rs::Core<'_>, id: u16) -> u32 {
    match CoreInterface::read_core_reg(core, RegisterId(id)).unwrap() {
        RegisterValue::U32(value) => value,
        RegisterValue::U64(value) => value as u32,
        other => panic!("unexpected register value {other:?}"),
    }
}

fn write_pc(core: &mut probe_rs::Core<'_>, pc: u32) {
    let id = core.program_counter().id;
    CoreInterface::write_core_reg(core, id, RegisterValue::U32(pc)).unwrap();
}

fn pc(core: &mut probe_rs::Core<'_>) -> u32 {
    let id = core.program_counter().id;
    match CoreInterface::read_core_reg(core, id).unwrap() {
        RegisterValue::U32(value) => value,
        RegisterValue::U64(value) => value as u32,
        other => panic!("unexpected PC {other:?}"),
    }
}

fn set_armv7_watchpoint(session: &mut probe_rs::Session, wvr: u32, wcr: u32) {
    let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
    let interface = session.get_arm_interface().unwrap();
    let mut memory = interface.memory_interface(&ap).unwrap();
    memory.write_word_32(ARM_A_DEBUG_BASE + 0x180, wvr).unwrap();
    memory.write_word_32(ARM_A_DEBUG_BASE + 0x1C0, wcr).unwrap();
}

fn read_armv7_wcr(session: &mut probe_rs::Session) -> u32 {
    let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
    let interface = session.get_arm_interface().unwrap();
    let mut memory = interface.memory_interface(&ap).unwrap();
    memory.read_word_32(ARM_A_DEBUG_BASE + 0x1C0).unwrap()
}

#[test]
fn armv7a_and_armv7r_attach_step_and_halt_over_jtag_and_swd() {
    for core_type in ["armv7a", "armv7r"] {
        for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
            let target = TargetHandle::new_armv7ar();
            target.write_word(0x1000, 0xE1A0_0000);
            target.write_word(0x1004, 0xE1A0_0000);
            let mut session = attach_a(
                target,
                &format!("AProfile-{core_type}-{protocol:?}"),
                core_type,
                protocol,
            );
            let mut core = session.core(0).unwrap();
            let info = core.halt(Duration::from_millis(100)).unwrap();
            assert_eq!(info.pc, 0x1000);
            write_pc(&mut core, 0x1000);
            assert_eq!(core.step().unwrap().pc, 0x1004);
        }
    }
}

#[test]
fn armv7r_memory_lengths_faults_and_big_endian() {
    const VALID: u64 = 0x2000_1000;
    const FAULT: u64 = 0x2000_0000;
    let target = TargetHandle::new_armv7ar();
    target.write_word(0x1000, 0xE1A0_0000);
    target.push_a32_fault_range(FAULT as u32, FAULT as u32 + 0x100);
    let mut session = attach_a(target, "Armv7rMemFault", "armv7r", WireProtocol::Jtag);
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    for len in [0usize, 1, 2, 3, 4, 5, 17, 33] {
        let words: Vec<u32> = (0..len)
            .map(|i| 0xA500_0000u32.wrapping_add((i as u32) * 0x0101_0101))
            .collect();
        core.write_32(VALID, &words).unwrap();
        let mut read = vec![0u32; len];
        core.read_32(VALID, &mut read).unwrap();
        assert_eq!(read, words);
    }

    core.write_word_32(VALID, 0xCAFE_BABE).unwrap();
    assert!(core.read_32(VALID + 1, &mut [0u32; 4]).is_err());
    assert!(core.write_32(VALID + 1, &[1u32, 2, 3]).is_err());
    assert_eq!(core.read_word_32(VALID).unwrap(), 0xCAFE_BABE);
    assert!(core.read_word_32(FAULT).is_err());
    assert_eq!(core.read_word_32(VALID).unwrap(), 0xCAFE_BABE);

    // Big endian access when CPSR.E is set (bit 9 of 0x213).
    wr(&mut core, 16, 0x213);
    write_pc(&mut core, 0x1000);
    core.step().unwrap();
    let be = 0x2000_4000u64;
    core.write_word_32(be, 0x1122_3344).unwrap();
    assert_eq!(core.read_word_8(be).unwrap(), 0x11);
    assert_eq!(core.read_word_8(be + 3).unwrap(), 0x44);
}

#[test]
fn armv7ar_banked_registers() {
    let target = TargetHandle::new_armv7ar();
    target.write_word(0x1000, 0xE1A0_0000);
    let mut session = attach_a(target, "Armv7rBanked", "armv7r", WireProtocol::Jtag);
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    let modes = [
        (0x13u32, true),
        (0x12, true),
        (0x11, true),
        (0x17, true),
        (0x1B, true),
        (0x1F, false),
        (0x10, false),
    ];
    for (idx, (mode, _)) in modes.iter().enumerate() {
        wr(&mut core, 16, 0x1C0 | mode);
        wr(&mut core, 13, 0x5555_0000 + idx as u32);
        wr(&mut core, 14, 0x6666_0000 + idx as u32);
        write_pc(&mut core, 0x1000);
        core.step().unwrap();
    }
    for (idx, (mode, banked)) in modes.iter().enumerate() {
        wr(&mut core, 16, 0x1C0 | mode);
        write_pc(&mut core, 0x1000);
        core.step().unwrap();
        let expected_idx = if *banked { idx } else { 6 };
        assert_eq!(rr(&mut core, 13), 0x5555_0000 + expected_idx as u32);
        assert_eq!(rr(&mut core, 14), 0x6666_0000 + expected_idx as u32);
    }
}

#[test]
fn armv7ar_fpu_and_cpsr_register_access() {
    let target = TargetHandle::new_armv7ar();
    target.write_word(0x1000, 0xE1A0_0000);
    let mut session = attach_a(target.clone(), "Armv7aFpu", "armv7a", WireProtocol::Jtag);
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    target.set_cpacr(0xC0F0_0000);
    core.status().unwrap();
    assert!(
        core.registers()
            .all_registers()
            .any(|r| r.name() == "FPSCR")
    );

    wr(&mut core, 50, 1 << 30); // FPEXC.EX = 1
    write_pc(&mut core, 0x1000);
    core.step().unwrap();
    CoreInterface::write_core_reg(
        &mut core,
        RegisterId(17),
        RegisterValue::U64(0x1122_3344_5566_7788),
    )
    .unwrap();
    write_pc(&mut core, 0x1000);
    core.step().unwrap();
    wr(&mut core, 50, 0); // Disable FPEXC
    write_pc(&mut core, 0x1000);
    core.step().unwrap();
    wr(&mut core, 50, 1 << 30);
    write_pc(&mut core, 0x1000);
    core.step().unwrap();
    assert_eq!(
        CoreInterface::read_core_reg(&mut core, RegisterId(17)).unwrap(),
        RegisterValue::U64(0x1122_3344_5566_7788)
    );

    wr(&mut core, 16, 0x1D2);
    write_pc(&mut core, 0x1000);
    core.step().unwrap();
    let cpsr = rr(&mut core, 16);
    assert_eq!(cpsr & 0x1F, 0x12);
}

#[test]
fn armv7ar_all_eight_breakpoints_and_step_over_breakpoint() {
    for core_type in ["armv7a", "armv7r"] {
        let target = TargetHandle::new_armv7ar();
        for index in 0..20 {
            target.write_word(u64::from(0x1000u32 + index * 4), 0xE1A0_0000);
        }
        let mut session = attach_a(
            target,
            &format!("Armv7AllBp-{core_type}"),
            core_type,
            WireProtocol::Jtag,
        );
        let mut core = session.core(0).unwrap();
        core.halt(Duration::from_millis(100)).unwrap();

        for unit in 0..8usize {
            core.set_hw_breakpoint_unit(unit, u64::from(0x1004 + 4 * unit as u32))
                .unwrap();
        }
        let expected: Vec<Option<u64>> = (0..8)
            .map(|u| Some(u64::from(0x1004 + 4 * u as u32)))
            .collect();
        assert_eq!(core.hw_breakpoints().unwrap(), expected);

        write_pc(&mut core, 0x1000);
        for unit in 0..8usize {
            core.run().unwrap();
            core.wait_for_core_halted(Duration::from_millis(100))
                .unwrap();
            assert!(matches!(
                core.status().unwrap(),
                CoreStatus::Halted(HaltReason::Breakpoint(_))
            ));
            assert_eq!(pc(&mut core), 0x1004 + 4 * unit as u32);
            core.clear_hw_breakpoint_unit(unit).unwrap();
        }

        // Step from breakpoint at the current PC must execute and advance.
        core.set_hw_breakpoint_unit(0, 0x1000).unwrap();
        write_pc(&mut core, 0x1000);
        assert_eq!(core.step().unwrap().pc, 0x1004);
    }
}

#[test]
fn armv7ar_reset_preserves_breakpoint() {
    for core_type in ["armv7a", "armv7r"] {
        let target = TargetHandle::new_armv7ar();
        target.write_word(0x1000, 0xE1A0_0000);
        target.write_word(0x1004, 0xE1A0_0000);
        let mut session = attach_a(
            target,
            &format!("Armv7ResetBp-{core_type}"),
            core_type,
            WireProtocol::Jtag,
        );
        let mut core = session.core(0).unwrap();
        let info = core.halt(Duration::from_millis(100)).unwrap();
        assert_eq!(info.pc, 0x1000);
        core.set_hw_breakpoint_unit(0, 0x1004).unwrap();

        let info = core.reset_and_halt(Duration::from_millis(100)).unwrap();
        assert_eq!(info.pc, 0x1000);
        assert_eq!(
            core.hw_breakpoints().unwrap(),
            vec![Some(0x1004), None, None, None, None, None, None, None]
        );

        core.run().unwrap();
        core.wait_for_core_halted(Duration::from_millis(100))
            .unwrap();
        assert!(matches!(
            core.status().unwrap(),
            CoreStatus::Halted(HaltReason::Breakpoint(_))
        ));
        assert_eq!(pc(&mut core), 0x1004);
    }
}

#[test]
fn armv7ar_reset_drains_stale_dtrrx_before_writeback() {
    let target = TargetHandle::new_armv7ar();
    target.write_word(0x1000, 0xE1A0_0000);
    target.write_word(0x1004, 0xE1A0_0000);
    target.inject_dtrrx(0xDEAD_BEEF);
    let mut session = attach_a(
        target.clone(),
        "Armv7ResetDtrrx",
        "armv7r",
        WireProtocol::Jtag,
    );
    let mut core = session.core(0).unwrap();
    let info = core.reset_and_halt(Duration::from_millis(100)).unwrap();
    assert_eq!(info.pc, 0x1000);

    wr(&mut core, 0, 0x1234_5678);
    write_pc(&mut core, 0x1000);
    assert_eq!(core.step().unwrap().pc, 0x1004);
    assert_eq!(rr(&mut core, 0), 0x1234_5678);
    assert!(!target.dtrrx_full());
}

#[test]
fn armv7r_thumb_step_and_halfword_breakpoint() {
    let target = TargetHandle::new_armv7ar();
    target.write_word(0x1000, 0xBF00_BF00);
    target.write_word(0x1004, 0xBF00_BF00);
    let mut session = attach_a(target, "Armv7rThumb", "armv7r", WireProtocol::Jtag);
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    wr(&mut core, 16, 0x20);
    write_pc(&mut core, 0x1000);
    assert_eq!(core.step().unwrap().pc, 0x1002);

    core.set_hw_breakpoint_unit(0, 0x1002).unwrap();
    write_pc(&mut core, 0x1000);
    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(100))
        .unwrap();
    assert!(matches!(
        core.status().unwrap(),
        CoreStatus::Halted(HaltReason::Breakpoint(_))
    ));
    assert_eq!(pc(&mut core), 0x1002);
}

#[test]
fn armv7ar_watchpoint_before_access_and_step_from_watchpoint() {
    for (instruction, lsc) in [
        (0xE592_3000u32, 0b01), // LDR r3, [r2]
        (0xE582_3000u32, 0b10), // STR r3, [r2]
    ] {
        let target = TargetHandle::new_armv7ar();
        let watched = 0x2000_0000u32;
        target.write_word(0x1000, instruction);
        target.write_word(0x1004, 0xE1A0_0000);
        target.write_word(u64::from(watched), 0xCAFE_BABE);

        let mut session = attach_a(
            target.clone(),
            "Armv7Watchpoint",
            "armv7a",
            WireProtocol::Jtag,
        );
        let wcr = 1 | (0b01 << 1) | (lsc << 3) | (0x0F << 5);
        set_armv7_watchpoint(&mut session, watched, wcr);

        let mut core = session.core(0).unwrap();
        core.halt(Duration::from_millis(100)).unwrap();
        wr(&mut core, 2, watched);
        wr(&mut core, 3, 0x1111_2222);
        write_pc(&mut core, 0x1000);
        core.run().unwrap();
        core.wait_for_core_halted(Duration::from_millis(100))
            .unwrap();
        assert!(matches!(
            core.status().unwrap(),
            CoreStatus::Halted(HaltReason::Watchpoint)
        ));
        assert_eq!(pc(&mut core), 0x1000);
        assert_eq!(rr(&mut core, 3), 0x1111_2222);
        assert_eq!(
            target.read_target_memory_word(u64::from(watched)),
            0xCAFE_BABE
        );
    }

    // Step from a halted-at-watchpoint state must complete the load and leave PC.
    {
        let target = TargetHandle::new_armv7ar();
        target.write_word(0x1000, 0xE591_0000); // ldr r0, [r1]
        target.write_word(0x1004, 0xE1A0_0000);
        target.write_word(0x2000_0000, 0xCAFE_BABE);
        let mut session = attach_a(target, "Armv7WatchStep", "armv7a", WireProtocol::Jtag);
        set_armv7_watchpoint(
            &mut session,
            0x2000_0000,
            1 | (0b01 << 1) | (0b01 << 3) | (0x0F << 5),
        );
        let mut core = session.core(0).unwrap();
        core.halt(Duration::from_millis(100)).unwrap();
        wr(&mut core, 0, 0x1111_2222);
        wr(&mut core, 1, 0x2000_0000);
        write_pc(&mut core, 0x1000);
        core.run().unwrap();
        core.wait_for_core_halted(Duration::from_millis(100))
            .unwrap();
        assert!(matches!(
            core.status().unwrap(),
            CoreStatus::Halted(HaltReason::Watchpoint)
        ));
        assert_eq!(core.step().unwrap().pc, 0x1004);
        assert_eq!(rr(&mut core, 0), 0xCAFE_BABE);
        drop(core);
        assert_ne!(read_armv7_wcr(&mut session) & 1, 0);
    }
}

#[test]
fn armv8a_aarch64_and_aarch32_step_breakpoint_reset_memory() {
    for aarch32 in [false, true] {
        let target = if aarch32 {
            TargetHandle::new_armv8a_aarch32()
        } else {
            TargetHandle::new_armv8a()
        };
        target.write_word(0x1000, if aarch32 { 0xE1A0_0000 } else { 0xD503_201F });
        target.write_word(0x1004, if aarch32 { 0xE1A0_0000 } else { 0xD503_201F });

        for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
            let mut session = attach_a(
                target.clone(),
                &format!("Armv8a-{aarch32}-{protocol:?}"),
                "armv8a",
                protocol,
            );
            let mut core = session.core(0).unwrap();
            core.halt(Duration::from_millis(100)).unwrap();
            assert_eq!(core.step().unwrap().pc, 0x1004);

            core.set_hw_breakpoint_unit(0, 0x1004).unwrap();
            write_pc(&mut core, 0x1000);
            core.run().unwrap();
            core.wait_for_core_halted(Duration::from_millis(100))
                .unwrap();
            assert!(matches!(
                core.status().unwrap(),
                CoreStatus::Halted(HaltReason::Breakpoint(_))
            ));

            let info = core.step().unwrap();
            assert_eq!(info.pc, 0x1008, "step from breakpoint PC");
            assert_eq!(
                core.hw_breakpoints().unwrap(),
                vec![Some(0x1004), None, None, None]
            );

            core.write_word_32(0x2000_0000, 0x1234_5678).unwrap();
            assert_eq!(core.read_word_32(0x2000_0000).unwrap(), 0x1234_5678);
            core.write_word_64(0x2000_0010, 0x0123_4567_89AB_CDEF)
                .unwrap();
            assert_eq!(
                core.read_word_64(0x2000_0010).unwrap(),
                0x0123_4567_89AB_CDEF
            );

            assert_eq!(
                core.reset_and_halt(Duration::from_millis(100)).unwrap().pc,
                0x1000
            );
        }
    }
}

#[test]
fn armv7r_reset_sequence_receives_armv7r_core_type() {
    use std::sync::{Arc, Mutex};

    use probe_rs::{
        CoreType, Permissions,
        architecture::arm::{
            ArmDebugInterface, ArmError, FullyQualifiedApAddress,
            memory::ArmMemoryInterface,
            sequences::{ArmDebugSequence, DefaultArmSequence},
        },
        config::{DebugSequence, Registry, TargetSelector},
        probe::{Probe, WireProtocol},
    };

    #[derive(Debug)]
    struct RecordingSequence {
        reset_types: Arc<Mutex<Vec<CoreType>>>,
    }

    impl ArmDebugSequence for RecordingSequence {
        fn reset_catch_set(
            &self,
            core: &mut dyn ArmMemoryInterface,
            core_type: CoreType,
            debug_base: Option<u64>,
        ) -> Result<(), ArmError> {
            self.reset_types.lock().unwrap().push(core_type);
            DefaultArmSequence::create().reset_catch_set(core, core_type, debug_base)
        }

        fn reset_system(
            &self,
            interface: &mut dyn ArmMemoryInterface,
            core_type: CoreType,
            debug_base: Option<u64>,
        ) -> Result<(), ArmError> {
            self.reset_types.lock().unwrap().push(core_type);
            DefaultArmSequence::create().reset_system(interface, core_type, debug_base)
        }

        fn reset_catch_clear(
            &self,
            core: &mut dyn ArmMemoryInterface,
            core_type: CoreType,
            debug_base: Option<u64>,
        ) -> Result<(), ArmError> {
            self.reset_types.lock().unwrap().push(core_type);
            DefaultArmSequence::create().reset_catch_clear(core, core_type, debug_base)
        }

        fn debug_core_start(
            &self,
            interface: &mut dyn ArmDebugInterface,
            core_ap: &FullyQualifiedApAddress,
            core_type: CoreType,
            debug_base: Option<u64>,
            cti_base: Option<u64>,
        ) -> Result<(), ArmError> {
            DefaultArmSequence::create()
                .debug_core_start(interface, core_ap, core_type, debug_base, cti_base)
        }
    }

    let target = TargetHandle::new_armv7ar();
    target.write_word(0x1000, 0xE1A0_0000);
    let name = "BlackBoxArmv7rResetSeq";
    let yaml = a_yaml(name, "armv7r");
    let mut registry = Registry::from_builtin_families();
    registry.add_target_family_from_yaml(&yaml).unwrap();
    let mut description = registry.get_target_by_name(name).unwrap();
    let reset_types = Arc::new(Mutex::new(Vec::new()));
    description.debug_sequence = DebugSequence::Arm(Arc::new(RecordingSequence {
        reset_types: reset_types.clone(),
    }));

    let mut probe = Probe::new(virtual_targets::FakeProbe::new(target, WireProtocol::Jtag));
    probe.select_protocol(WireProtocol::Jtag).unwrap();
    let mut session = probe
        .attach_with_registry(
            TargetSelector::Specified(Box::new(description)),
            Permissions::new(),
            &registry,
        )
        .unwrap();

    reset_types.lock().unwrap().clear();
    {
        let mut core = session.core(0).unwrap();
        core.reset_and_halt(Duration::from_millis(100)).unwrap();
    }
    let recorded = reset_types.lock().unwrap().clone();
    assert!(
        recorded.len() >= 3,
        "expected reset sequence callbacks, got {recorded:?}"
    );
    assert!(
        recorded.iter().all(|&t| t == CoreType::Armv7r),
        "reset callbacks must receive Armv7r, got {recorded:?}"
    );
}

#[test]
fn armv8a_sp_alias_and_fpsr_fpcr_writeback() {
    let target = TargetHandle::new_bcm2711_a72();
    target.write_word(0x10458, 0xD503_201F); // NOP

    let mut session = attach_a(target, "BlackBoxBcm2711", "armv8a", WireProtocol::Jtag);
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    let sp_id = core.stack_pointer().id;
    CoreInterface::write_core_reg(&mut core, sp_id, RegisterValue::U64(0x7FFA0)).unwrap();
    CoreInterface::write_core_reg(&mut core, RegisterId(66), RegisterValue::U32(u32::MAX)).unwrap();
    CoreInterface::write_core_reg(&mut core, RegisterId(67), RegisterValue::U32(u32::MAX)).unwrap();
    core.step().unwrap();

    assert_eq!(
        CoreInterface::read_core_reg(&mut core, sp_id).unwrap(),
        RegisterValue::U64(0x7FFA0)
    );
    assert_eq!(
        CoreInterface::read_core_reg(&mut core, RegisterId(66)).unwrap(),
        RegisterValue::U32(0xF800_009F)
    );
    assert_eq!(
        CoreInterface::read_core_reg(&mut core, RegisterId(67)).unwrap(),
        RegisterValue::U32(0x07C0_0000)
    );
}

#[test]
fn armv8a_data_watchpoint_halts_before_access() {
    for (instruction, lsc) in [
        (0xF840_0485u32, 0b01), // LDR x5, [x4], #0
        (0xF800_0485u32, 0b10), // STR x5, [x4], #0
    ] {
        let target = TargetHandle::new_armv8a();
        let watched = 0x2000_0000u64;
        target.write_word(0x1000, instruction);
        target.write_word(0x1004, 0xD503_201F);
        target.write_word(watched, 0x89AB_CDEF);

        let mut session = attach_a(
            target.clone(),
            "Armv8aWatchpoint",
            "armv8a",
            WireProtocol::Jtag,
        );
        {
            let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
            let interface = session.get_arm_interface().unwrap();
            let mut memory = interface.memory_interface(&ap).unwrap();
            memory
                .write_word_32(ARM_V8A_DEBUG_BASE + 0x800, watched as u32)
                .unwrap();
            memory
                .write_word_32(ARM_V8A_DEBUG_BASE + 0x804, (watched >> 32) as u32)
                .unwrap();
            let wcr = 1 | (0b11 << 1) | (lsc << 3) | (0xFF << 5);
            memory
                .write_word_32(ARM_V8A_DEBUG_BASE + 0x808, wcr)
                .unwrap();
        }

        let mut core = session.core(0).unwrap();
        core.halt(Duration::from_millis(100)).unwrap();
        target.set_a64_xreg(4, watched);
        target.set_a64_xreg(5, 0x1111_2222_3333_4444);
        core.run().unwrap();
        core.wait_for_core_halted(Duration::from_millis(100))
            .unwrap();
        assert!(matches!(
            core.status().unwrap(),
            CoreStatus::Halted(HaltReason::Watchpoint)
        ));
        assert_eq!(pc(&mut core) as u64, 0x1000);
        assert_eq!(target.read_target_memory_word(watched), 0x89AB_CDEF);
    }
}
