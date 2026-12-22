use std::time::Duration;

use probe_rs::{
    CoreInterface, CoreStatus, HaltReason, Permissions, RegisterValue,
    config::{Registry, TargetSelector},
    probe::{BitSequence, JtagBatch, Port, Probe, TapState, WireProtocol},
};

use virtual_targets::{FakeProbe, TargetHandle};

const START: u64 = 0x1000;

#[test]
fn jtag_tap_resting_states_and_sequences_preserve_dp_access() {
    let target = TargetHandle::new_arm_m3();
    target.write_vector_table((START | 1) as u32, 0x2000_1000);
    target.write_halfwords(START, &[0x2042, 0xBF00, 0xE7FE, 0xBF00]);

    let mut probe = Probe::new(FakeProbe::new(target, WireProtocol::Jtag));
    probe.select_protocol(WireProtocol::Jtag).unwrap();
    probe.attach_to_unspecified().unwrap();

    // Park the TAP in each public stable state, then run normal DP transactions.
    for state in [
        TapState::TestLogicReset,
        TapState::RunTestIdle,
        TapState::ShiftIr,
        TapState::ShiftDr,
        TapState::PauseIr,
        TapState::PauseDr,
    ] {
        let mut batch = JtagBatch::new();
        batch.enter(state);
        let mut chain = probe.try_as_jtag_chain().expect("JTAG chain access");
        chain.run(batch).unwrap();

        let dpidr = probe
            .with_debug_port_wire(|wire| wire.raw_read_register(Port::Dp, 0))
            .unwrap();
        assert_eq!(dpidr, 0x2BA0_1477, "DPIDR after parking in {state:?}");
    }

    // TMS-only sequences through DebugPortWire also leave known TAP states.
    probe
        .with_debug_port_wire(|wire| {
            wire.jtag_sequence(true, &BitSequence::from_u64(5, 0))?;
            wire.jtag_sequence(false, &BitSequence::from_u64(4, 0))?;
            let id = wire.raw_read_register(Port::Dp, 0)?;
            assert_eq!(id, 0x2BA0_1477);
            Ok(())
        })
        .unwrap();

    // Attach a full Session on top of the already-attached probe and run code.
    let registry = Registry::from_builtin_families();
    let mut session = probe
        .attach_with_registry(
            TargetSelector::Unspecified("Cortex-M3".to_owned()),
            Permissions::new(),
            &registry,
        )
        .expect("Session attach after JTAG sequences");

    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    let pc_id = core.program_counter().id();
    CoreInterface::write_core_reg(&mut core, pc_id, probe_rs::RegisterValue::U32(START as u32))
        .unwrap();
    core.set_hw_breakpoint_unit(0, START + 4).unwrap();
    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(100))
        .unwrap();
    assert!(matches!(
        core.status().unwrap(),
        CoreStatus::Halted(HaltReason::Breakpoint(_))
    ));
    let pc = CoreInterface::read_core_reg(&mut core, pc_id).unwrap();
    let pc = match pc {
        RegisterValue::U32(value) => value,
        RegisterValue::U64(value) => value as u32,
        other => panic!("unexpected PC value {other:?}"),
    };
    assert_eq!(pc, (START + 4) as u32);
}

#[test]
fn repeated_tap_resets_do_not_corrupt_jtag_scan_chain() {
    let target = TargetHandle::new_arm_m3();
    let mut probe = Probe::new(FakeProbe::new(target, WireProtocol::Jtag));
    probe.select_protocol(WireProtocol::Jtag).unwrap();
    probe.attach_to_unspecified().unwrap();

    for _ in 0..16 {
        probe
            .with_debug_port_wire(|wire| {
                wire.jtag_sequence(true, &BitSequence::from_u64(6, 0))?;
                wire.jtag_sequence(false, &BitSequence::from_u64(2, 0))?;
                Ok(())
            })
            .unwrap();
        probe
            .with_debug_port_wire(|wire| {
                assert_eq!(wire.raw_read_register(Port::Dp, 0)?, 0x2BA0_1477);
                Ok(())
            })
            .unwrap();
    }
}
