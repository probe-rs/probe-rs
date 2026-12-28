//! Checks that ARMv7 `prepare_for_clobber` marks an already-cached `r0` as dirty.
//!
//! Reading `r0` caches its value with `dirty = false`. Debug instructions that use
//! `r0` as scratch must mark that entry dirty so writeback restores hardware `r0`.

use std::time::Duration;

use probe_rs::{CoreInterface, MemoryInterface, RegisterId, RegisterValue, probe::WireProtocol};

use virtual_targets::{TargetHandle, attach_from_yaml};

const SENTINEL: u32 = 0x1234_5678;
const CODE: u32 = 0x1000;

#[derive(Clone, Copy, Debug)]
enum Clobber {
    MemoryRead,
    MemoryWrite,
    CpsrRead,
    PcRead,
}

fn yaml(name: &str) -> String {
    format!(
        r#"name: {name}
variants:
  - name: {name}
    cores:
      - name: core0
        type: armv7r
        core_access_options: !Arm
          ap: !v1 0
          debug_base: 0x80001000
    memory_map:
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

fn reg_u32(core: &mut probe_rs::Core<'_>, id: u16) -> u32 {
    match CoreInterface::read_core_reg(core, RegisterId(id)).unwrap() {
        RegisterValue::U32(value) => value,
        RegisterValue::U64(value) => value as u32,
        other => panic!("unexpected register value {other:?}"),
    }
}

fn run_clobber_case(clobber: Clobber, protocol: WireProtocol) {
    let name = format!("BlackBoxArmv7Clobber-{clobber:?}-{protocol:?}");
    // ldr r0, [pc] at CODE reads the literal at CODE+8 (pc + 8).
    let target = TargetHandle::new_armv7ar();
    target.write_word(u64::from(CODE), 0xE59F_0000);
    target.write_word(u64::from(CODE + 4), 0xE1A0_0000); // mov r0, r0 (NOP)
    target.write_word(u64::from(CODE + 8), SENTINEL);
    target.write_word(0x2000_0000, 0xCAFE_BABE);
    // Enable CP10 and CP11 so FPU detection sets `fp_reg_count` once. At zero
    // `fp_reg_count`, status polling calls `prepare_r0_for_clobber` and stores a
    // dirty entry for `r0`, which prevents testing an entry with `dirty = false`.
    target.set_cpacr(0xC0F0_0000);

    let mut session = attach_from_yaml(target, protocol, &yaml(&name), &name).unwrap();
    let mut core = session.core(0).unwrap();
    core.halt(Duration::from_millis(100)).unwrap();
    core.set_hw_breakpoint_unit(0, u64::from(CODE + 4)).unwrap();
    let initial_pc_id = core.program_counter().id;
    CoreInterface::write_core_reg(&mut core, initial_pc_id, RegisterValue::U32(CODE)).unwrap();

    // `run()` writes back and clears the register cache, then `LDR r0, [pc]` loads
    // `SENTINEL` into hardware `r0` and stops at the breakpoint at `CODE + 4`.
    core.run().unwrap();
    core.wait_for_core_halted(Duration::from_millis(200))
        .unwrap();

    // Clear the breakpoint through debug memory, which leaves the register cache
    // untouched. Reading `r0` on an empty cache stores it with `dirty = false`.
    core.clear_hw_breakpoint_unit(0).unwrap();
    assert_eq!(reg_u32(&mut core, 0), SENTINEL, "initial r0 sentinel");

    // Each operation calls `prepare_r0_for_clobber` and overwrites hardware `r0`.
    match clobber {
        Clobber::MemoryRead => {
            assert_eq!(core.read_word_32(0x2000_0000).unwrap(), 0xCAFE_BABE);
        }
        Clobber::MemoryWrite => {
            core.write_word_32(0x2000_0000, 0x55AA_55AA).unwrap();
        }
        Clobber::CpsrRead => {
            reg_u32(&mut core, 16);
        }
        Clobber::PcRead => {
            let pc_id = core.program_counter().id;
            let _ = CoreInterface::read_core_reg(&mut core, pc_id).unwrap();
        }
    }

    // The core is still halted at `CODE + 4`. Stepping writes back dirty entries
    // and clears the cache, so hardware `r0` must still hold `SENTINEL`.
    let info = core.step().unwrap();
    assert_eq!(info.pc, u64::from(CODE + 8), "{clobber:?} step PC");
    assert_eq!(
        reg_u32(&mut core, 0),
        SENTINEL,
        "{clobber:?} over {protocol:?}: hardware r0 was clobbered by debug instruction execution \
         while cached clean r0 was never marked dirty for writeback"
    );
}

#[test]
fn clean_cached_r0_survives_memory_read_clobber() {
    for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
        run_clobber_case(Clobber::MemoryRead, protocol);
    }
}

#[test]
fn clean_cached_r0_survives_memory_write_clobber() {
    for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
        run_clobber_case(Clobber::MemoryWrite, protocol);
    }
}

#[test]
fn clean_cached_r0_survives_cpsr_read_clobber() {
    for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
        run_clobber_case(Clobber::CpsrRead, protocol);
    }
}

#[test]
fn clean_cached_r0_survives_pc_read_clobber() {
    for protocol in [WireProtocol::Jtag, WireProtocol::Swd] {
        run_clobber_case(Clobber::PcRead, protocol);
    }
}
