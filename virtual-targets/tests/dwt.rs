use std::time::Duration;

use probe_rs::{
    CoreInterface, CoreStatus, HaltReason, MemoryInterface, RegisterValue, Session,
    architecture::arm::{
        FullyQualifiedApAddress,
        component::Dwt,
        memory::romtable::{Component, CoresightComponent},
    },
    probe::WireProtocol,
};

use virtual_targets::{DWT_BASE, DWT_FUNCTION0, TargetHandle, attach_cortex_m3};

const CODE: u64 = 0x1000;
const WATCHED: u32 = 0x2000_0000;
const DEMCR: u64 = 0xE000_EDFC;
const DEMCR_TRCENA: u32 = 1 << 24;

// DATAVADDR1 [19:16], DATAVADDR0 [15:12], DATAVSIZE [11:10].
const ADDRESS_COMPARE_SBZ: u32 = 0x000F_FC00;

#[derive(Debug, Clone, Copy)]
enum Access {
    Read,
    Write,
    ReadWrite,
}

impl Access {
    fn armv7m_function_code(self) -> u32 {
        match self {
            Access::Read => 0b0101,
            Access::Write => 0b0110,
            Access::ReadWrite => 0b0111,
        }
    }
}

fn make_dwt_component(session: &mut Session) -> CoresightComponent {
    let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
    let interface = session.get_arm_interface().unwrap();
    let mut memory = interface.memory_interface(&ap).unwrap();
    let component = Component::try_parse(&mut *memory, DWT_BASE).unwrap();
    CoresightComponent::new(component, ap)
}

/// Write DWT registers through public memory APIs so the test builds on branches
/// that lack `Dwt` watchpoint helpers.
fn configure_watchpoint(session: &mut Session, _component: &CoresightComponent, access: Access) {
    let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
    let interface = session.get_arm_interface().unwrap();
    let mut memory = interface.memory_interface(&ap).unwrap();
    memory.write_word_32(DWT_BASE + 0x20, WATCHED).unwrap();
    memory.write_word_32(DWT_BASE + 0x24, 0).unwrap();
    memory
        .write_word_32(DWT_FUNCTION0, access.armv7m_function_code())
        .unwrap();
}

fn read_dwt_function(session: &mut Session, component: &CoresightComponent) -> u32 {
    let interface = session.get_arm_interface().unwrap();
    component.read_reg(interface, 0x28).unwrap()
}

fn read_reg(core: &mut probe_rs::Core<'_>, register: probe_rs::RegisterId) -> u32 {
    match CoreInterface::read_core_reg(core, register).unwrap() {
        RegisterValue::U32(value) => value,
        RegisterValue::U64(value) => value as u32,
        other => panic!("unexpected register value {other:?}"),
    }
}

fn write_pc(core: &mut probe_rs::Core<'_>, pc: u32) {
    let id = core.program_counter().id();
    CoreInterface::write_core_reg(core, id, RegisterValue::U32(pc)).unwrap();
}

fn run_watchpoint_case(
    protocol: WireProtocol,
    access: Access,
    code: &[u16],
    watched_initial: u32,
    r0_initial: u32,
) -> (CoreStatus, u32, u32, u32, u32) {
    let target = TargetHandle::new_arm_m3();
    target.write_vector_table((CODE | 1) as u32, 0x2001_0000);
    target.write_halfwords(CODE, code);
    target.write_word(u64::from(WATCHED), watched_initial);

    let mut session = attach_cortex_m3(target, protocol).unwrap();
    let component = make_dwt_component(&mut session);
    configure_watchpoint(&mut session, &component, access);

    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    let trcena = core.read_word_32(DEMCR).unwrap() | DEMCR_TRCENA;
    core.write_word_32(DEMCR, trcena).unwrap();
    let r0 = core.registers().get_argument_register(0).unwrap().id();
    let r1 = core.registers().get_argument_register(1).unwrap().id();
    let r2 = core.registers().get_argument_register(2).unwrap().id();
    CoreInterface::write_core_reg(&mut core, r0, RegisterValue::U32(r0_initial)).unwrap();
    CoreInterface::write_core_reg(&mut core, r1, RegisterValue::U32(WATCHED)).unwrap();
    CoreInterface::write_core_reg(&mut core, r2, RegisterValue::U32(0)).unwrap();
    write_pc(&mut core, CODE as u32);

    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(100))
        .unwrap();

    let status = core.status().unwrap();
    let pc_id = core.program_counter().id();
    let pc = read_reg(&mut core, pc_id);
    let r0 = read_reg(&mut core, r0);
    let r2 = read_reg(&mut core, r2);
    let memory = core.read_word_32(u64::from(WATCHED)).unwrap();
    (status, pc, r0, r2, memory)
}

#[test]
fn armv7m_dwt_address_comparisons_clear_sbz_fields() {
    for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
        let target = TargetHandle::new_arm_m3();
        target.write_vector_table(0x1001, 0x2000_0000);
        let mut session = attach_cortex_m3(target, protocol).unwrap();
        let component = make_dwt_component(&mut session);

        {
            let interface = session.get_arm_interface().unwrap();
            let mut dwt = Dwt::new(interface, &component);
            dwt.enable_data_trace(0, WATCHED).unwrap();
        }
        let trace_function = read_dwt_function(&mut session, &component);
        assert_eq!(trace_function & 0xF, 0b0011);
        assert_eq!(
            trace_function & ADDRESS_COMPARE_SBZ,
            0,
            "address comparison SBZ fields must be zero (datavsize/datavaddr)"
        );
        assert_eq!(
            trace_function & ((1 << 8) | (1 << 7) | (1 << 5)),
            0,
            "data-value/cycle match and emitrange must be off"
        );
    }
}

#[test]
fn armv8m_dwt_layout_uses_match_action_and_preserves_id() {
    for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
        let target = TargetHandle::new_arm_m3();
        let id_bits = 0x2800_0000;
        target.write_word(DWT_FUNCTION0, id_bits);
        let mut session = attach_cortex_m3(target, protocol).unwrap();
        let component = make_dwt_component(&mut session);

        {
            let interface = session.get_arm_interface().unwrap();
            let mut dwt = Dwt::new(interface, &component);
            dwt.enable_data_trace(0, WATCHED).unwrap();
        }
        let function = read_dwt_function(&mut session, &component);
        assert_eq!(
            function & 0xFF,
            0x24,
            "Armv8-M data trace must set ACTION=data-trace (0b10) and MATCH=data address (0b0100)"
        );
        assert_eq!(function & 0xF800_0000, id_bits, "ID bits preserved");
    }
}

#[test]
fn armv7m_watchpoint_triggers_and_access_filtering() {
    for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
        // Read watchpoint sees LDR r0, [r1].
        let (status, pc, r0, _, memory) = run_watchpoint_case(
            protocol,
            Access::Read,
            &[0x6808, 0x2201, 0x2202, 0xE7FE],
            0xCAFE_BABE,
            0x1111_2222,
        );
        assert!(
            matches!(status, CoreStatus::Halted(HaltReason::Watchpoint)),
            "expected watchpoint halt, got {status:?}"
        );
        assert_eq!(pc, (CODE + 2) as u32);
        assert_eq!(r0, 0xCAFE_BABE);
        assert_eq!(memory, 0xCAFE_BABE);

        // Write watchpoint sees STR r0, [r1].
        let (status, pc, _, _, memory) = run_watchpoint_case(
            protocol,
            Access::Write,
            &[0x6008, 0x2201, 0x2202, 0xE7FE],
            0,
            0xAABB_CCDD,
        );
        assert!(matches!(status, CoreStatus::Halted(HaltReason::Watchpoint)));
        assert_eq!(pc, (CODE + 2) as u32);
        assert_eq!(memory, 0xAABB_CCDD);

        // Read-only watchpoint ignores STR and execution reaches BKPT.
        let (status, pc, r0, _, memory) = run_watchpoint_case(
            protocol,
            Access::Read,
            &[0x6008, 0xBE00, 0xE7FE],
            0,
            0x5566_7788,
        );
        assert!(matches!(
            status,
            CoreStatus::Halted(HaltReason::Breakpoint(_))
        ));
        assert_eq!(pc, (CODE + 2) as u32);
        assert_eq!(r0, 0x5566_7788);
        assert_eq!(memory, 0x5566_7788);

        // Write-only watchpoint ignores LDR.
        let (status, _, r0, _, _) = run_watchpoint_case(
            protocol,
            Access::Write,
            &[0x6808, 0xBE00, 0xE7FE],
            0x89AB_CDEF,
            0,
        );
        assert!(matches!(
            status,
            CoreStatus::Halted(HaltReason::Breakpoint(_))
        ));
        assert_eq!(r0, 0x89AB_CDEF);

        // Read/write watchpoint also triggers on STR r0, [r1].
        let (status, pc, _, _, memory) = run_watchpoint_case(
            protocol,
            Access::ReadWrite,
            &[0x6008, 0x2201, 0x2202, 0xE7FE],
            0,
            0x1357_9BDF,
        );
        assert!(matches!(status, CoreStatus::Halted(HaltReason::Watchpoint)));
        assert_eq!(pc, (CODE + 2) as u32);
        assert_eq!(memory, 0x1357_9BDF);
    }
}
