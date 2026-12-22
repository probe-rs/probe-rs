use std::time::Duration;

use probe_rs::{
    CoreInterface, CoreStatus, HaltReason, MemoryInterface, RegisterValue, probe::WireProtocol,
};

use virtual_targets::{TargetHandle, attach_from_yaml};

const START: u64 = 0x1000;
const CODE_MOV_R0: u16 = 0x2042; // Encodes MOVS r0, #0x42 so a single step writes a known value into r0.

struct CortexMProfile {
    label: &'static str,
    yaml_type: &'static str,
    model_core_type: probe_rs::CoreType,
    core_type: probe_rs::CoreType,
    fpb_units: usize,
}

const PROFILES: &[CortexMProfile] = &[
    CortexMProfile {
        label: "M0p",
        yaml_type: "armv6m",
        model_core_type: probe_rs::CoreType::Armv6m,
        core_type: probe_rs::CoreType::Armv6m,
        fpb_units: 4,
    },
    CortexMProfile {
        label: "M3",
        yaml_type: "armv7m",
        model_core_type: probe_rs::CoreType::Armv7m,
        core_type: probe_rs::CoreType::Armv7m,
        fpb_units: 6,
    },
    CortexMProfile {
        label: "M4_M7",
        yaml_type: "armv7em",
        model_core_type: probe_rs::CoreType::Armv7em,
        core_type: probe_rs::CoreType::Armv7m,
        fpb_units: 8,
    },
    CortexMProfile {
        label: "M33_M55",
        yaml_type: "armv8m",
        model_core_type: probe_rs::CoreType::Armv8m,
        core_type: probe_rs::CoreType::Armv8m,
        fpb_units: 8,
    },
];

fn profile_yaml(profile: &CortexMProfile) -> String {
    let name = format!("BlackBox{}", profile.label);
    format!(
        r#"name: {name}
variants:
  - name: {name}
    cores:
      - name: core0
        type: {yaml_type}
        core_access_options: !Arm
          ap: !v1 0
    memory_map:
      - !Ram
        name: RAM
        range:
          start: 0x0
          end: 0x10000000
        cores:
          - core0
"#,
        name = name,
        yaml_type = profile.yaml_type,
    )
}

#[test]
fn armv8m_mve_exposes_and_accesses_vpr_register() {
    let profile = PROFILES
        .iter()
        .find(|p| p.model_core_type == probe_rs::CoreType::Armv8m)
        .unwrap();
    let target = TargetHandle::new_arm_profile(profile.model_core_type);
    target.set_cortex_m_mvfr(0x1011_0221, 0x1210_0211);
    target.write_vector_table(0x1001, 0x2000_0000);

    let yaml = profile_yaml(profile);
    let mut session =
        attach_from_yaml(target, WireProtocol::Jtag, &yaml, "BlackBoxM33_M55").unwrap();
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();

    let vpr_id = core
        .registers()
        .all_registers()
        .find(|r| r.name() == "VPR")
        .map(|r| r.id())
        .expect("VPR register exposed when MVFR1 reports MVE");
    CoreInterface::write_core_reg(&mut core, vpr_id, RegisterValue::U32(0xF)).unwrap();
    assert_eq!(
        CoreInterface::read_core_reg(&mut core, vpr_id).unwrap(),
        RegisterValue::U32(0xF)
    );
}

#[test]
fn cortex_m_profiles_run_common_black_box_suite() {
    for profile in PROFILES {
        for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
            let target = TargetHandle::new_arm_profile(profile.model_core_type);
            target.write_vector_table((START as u32) | 1, 0x2000_0000);
            target.write_halfwords(START, &[CODE_MOV_R0, 0xBF00, 0xBF00, 0xBF00]);

            let chip_name = format!("BlackBox{}", profile.label);
            let yaml = profile_yaml(profile);
            let mut session = attach_from_yaml(target, protocol, &yaml, &chip_name)
                .unwrap_or_else(|e| panic!("{} {:?} attach failed: {e}", profile.label, protocol));
            assert_eq!(session.core(0).unwrap().core_type(), profile.core_type);

            let mut core = session.core(0).unwrap();
            core.halt(Duration::from_millis(100)).unwrap();
            assert!(matches!(core.status().unwrap(), CoreStatus::Halted(_)));

            let pc_id = core.program_counter().id;
            let r0 = core.registers().get_argument_register(0).unwrap().id();
            CoreInterface::write_core_reg(&mut core, pc_id, RegisterValue::U32(START as u32))
                .unwrap();
            core.step().unwrap();
            assert_eq!(
                CoreInterface::read_core_reg(&mut core, r0).unwrap(),
                RegisterValue::U32(0x42),
                "{} {:?} movs result",
                profile.label,
                protocol
            );

            let units = core.available_breakpoint_units().unwrap() as usize;
            assert_eq!(units, profile.fpb_units, "{} FPB count", profile.label);
            for unit in 0..units {
                core.set_hw_breakpoint_unit(unit, START + 2 * (unit as u64 + 1))
                    .unwrap();
            }
            for unit in 0..units {
                core.clear_hw_breakpoint_unit(unit).unwrap();
            }

            core.set_hw_breakpoint_unit(0, START + 2).unwrap();
            CoreInterface::write_core_reg(&mut core, pc_id, RegisterValue::U32(START as u32))
                .unwrap();
            core.run().unwrap();
            core.wait_for_core_halted(Duration::from_millis(200))
                .unwrap_or_else(|e| {
                    let msg = format!(
                        "{} {:?} breakpoint run timeout ({e:?}): status={:?}",
                        profile.label,
                        protocol,
                        core.status()
                    );
                    panic!("{msg}");
                });
            assert!(matches!(
                core.status().unwrap(),
                CoreStatus::Halted(HaltReason::Breakpoint(_)) | CoreStatus::Halted(_)
            ));
            assert_eq!(
                CoreInterface::read_core_reg(&mut core, pc_id).unwrap(),
                RegisterValue::U32((START + 2) as u32)
            );
            core.clear_hw_breakpoint_unit(0).unwrap();

            let info = core.reset_and_halt(Duration::from_millis(100)).unwrap();
            assert_eq!(info.pc, START, "{} reset PC", profile.label);

            core.write_32(0x4000_0000, &[0x1111_2222, 0x3333_4444, 0x5555_6666])
                .unwrap();
            let mut words = [0u32; 3];
            core.read_32(0x4000_0000, &mut words).unwrap();
            assert_eq!(words, [0x1111_2222, 0x3333_4444, 0x5555_6666]);
        }
    }
}
