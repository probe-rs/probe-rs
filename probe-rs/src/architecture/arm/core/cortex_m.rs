//! Common functions and data types for Cortex-M core variants

use super::{CortexMState, Dfsr};
use crate::memory::{Operation, OperationKind};
use crate::{
    CoreInformation, CoreInterface, CoreStatus, Error, HaltReason, MemoryMappedRegister,
    architecture::arm::{ArmError, memory::ArmMemoryInterface},
    core::{CommonCoreState, CoreDriver, RegisterId, VectorCatchCondition},
    memory_mapped_bitfield_register,
    semihosting::SemihostingCommand,
    semihosting::decode_semihosting_syscall,
};
use std::time::{Duration, Instant};

memory_mapped_bitfield_register! {
    pub struct Vtor(pub u32);
    0xE000_ED08, "VTOR",
    impl From;
    /// This fields holds bits `[31:7]` of the table offset.
    pub tbloff, set_tbloff: 31, 7;
}

memory_mapped_bitfield_register! {
    pub struct Dhcsr(pub u32);
    0xE000_EDF0, "DHCSR",
    impl From;
    pub s_reset_st, _: 25;
    pub s_retire_st, _: 24;
    pub s_lockup, _: 19;
    pub s_sleep, _: 18;
    pub s_halt, _: 17;
    pub s_regrdy, _: 16;
    pub c_maskints, set_c_maskints: 3;
    pub c_step, set_c_step: 2;
    pub c_halt, set_c_halt: 1;
    pub c_debugen, set_c_debugen: 0;
}

impl Dhcsr {
    /// This function sets the bit to enable writes to this register.
    ///
    /// C1.6.3 Debug Halting Control and Status Register, DHCSR:
    /// Debug key:
    /// Software must write 0xA05F to this field to enable write accesses to bits
    /// `[15:0]`, otherwise the processor ignores the write access.
    pub fn enable_write(&mut self) {
        self.0 &= !(0xffff << 16);
        self.0 |= 0xa05f << 16;
    }
}

memory_mapped_bitfield_register! {
    /// Debug Exception and Monitor Control Register, DEMCR
    ///
    /// Only the vector catch bits that probe-rs uses are modelled here.
    pub struct Demcr(pub u32);
    0xE000_EDFC, "DEMCR",
    impl From;
    /// ARMv8-M with the security extension only.
    pub vc_sferr, set_vc_sferr: 11;
    pub vc_harderr, set_vc_harderr: 10;
    pub vc_corereset, set_vc_corereset: 0;
}

memory_mapped_bitfield_register! {
    pub struct Dcrsr(pub u32);
    0xE000_EDF4, "DCRSR",
    impl From;
    pub _, set_regwnr: 16;
    // If the processor does not implement the FP extension the REGSEL field is bits `[4:0]`, and bits `[6:5]` are Reserved, SBZ.
    // Increased to 7 bits on v8-M
    pub _, set_regsel: 7,0;
}

memory_mapped_bitfield_register! {
    pub struct Dcrdr(pub u32);
    0xE000_EDF8, "DCRDR",
    impl From;
}

memory_mapped_bitfield_register! {
    ///  Coprocessor Access Control Register
    pub struct Cpacr(pub u32);
    0xE000_ED88, "CPACR",
    impl From;
    pub fpu_privilege, _: 21,20;
}

impl Cpacr {
    pub fn fpu_present(&self) -> bool {
        self.fpu_privilege() != 0
    }
}

memory_mapped_bitfield_register! {
    ///  Media and VFP Feature Register 0
    pub struct Mvfr0(pub u32);
    0xE000_EF40, "MVFR0",
    impl From;
    pub fpdp, _: 11, 8;
    pub fpsp, _: 7, 4;
}

impl Mvfr0 {
    pub fn fp_present(&self) -> bool {
        self.fpdp() != 0 || self.fpsp() != 0
    }
}

pub enum SecurityExtension {
    NotImplemented,
    Implemented,
    ImplementedWithStateHandling,
    Reserved,
}

impl From<u8> for SecurityExtension {
    fn from(value: u8) -> Self {
        match value {
            0b0000 => SecurityExtension::NotImplemented,
            0b0001 => SecurityExtension::Implemented,
            0b0011 => SecurityExtension::ImplementedWithStateHandling,
            _ => SecurityExtension::Reserved,
        }
    }
}

memory_mapped_bitfield_register! {
    /// Processor Feature Register 1
    pub struct IdPfr1(pub u32);
    0xE000_ED44, "ID_PFR1",
    impl From;
    /// Identifies support for the M-Profile programmer's model
    pub u8, m_prog_mod, _: 11, 8;
    /// Identifies whether the Security Extension is implemented
    pub u8, security, _: 7, 4;
}

impl IdPfr1 {
    pub fn security_present(&self) -> bool {
        matches!(
            self.security().into(),
            SecurityExtension::Implemented | SecurityExtension::ImplementedWithStateHandling
        )
    }
}

pub(crate) fn read_core_reg(
    memory: &mut dyn ArmMemoryInterface,
    addr: RegisterId,
) -> Result<u32, ArmError> {
    let mut dcrsr_val = Dcrsr(0);
    dcrsr_val.set_regwnr(false); // Perform a read.
    dcrsr_val.set_regsel(addr.into()); // The address of the register to read.

    // Select the register, then read the ready flag and the value. The flag is read first, so a
    // flag that comes back set means the value behind it had already settled.
    let mut ready = 0u32;
    let mut value = 0u32;
    memory.execute_operations(&mut [
        Operation::new(
            Dcrsr::get_mmio_address(),
            OperationKind::WriteWord32(dcrsr_val.into()),
        ),
        Operation::new(
            Dhcsr::get_mmio_address(),
            OperationKind::Read32(std::slice::from_mut(&mut ready)),
        ),
        Operation::new(
            Dcrdr::get_mmio_address(),
            OperationKind::Read32(std::slice::from_mut(&mut value)),
        ),
    ])?;

    if Dhcsr(ready).s_regrdy() {
        return Ok(value);
    }

    // Asked too early, which the flag is there to catch. Wait for it and read the value again.
    wait_for_core_register_transfer(memory, Duration::from_millis(100))?;

    memory.read_word_32(Dcrdr::get_mmio_address())
}

pub(crate) fn write_core_reg(
    memory: &mut dyn ArmMemoryInterface,
    addr: RegisterId,
    value: u32,
) -> Result<(), ArmError> {
    // write the DCRSR value to select the register we want to write.
    let mut dcrsr_val = Dcrsr(0);
    dcrsr_val.set_regwnr(true); // Perform a write.
    dcrsr_val.set_regsel(addr.into()); // The address of the register to write.

    // The DCRSR write clears the ready flag, so a flag that comes back set
    // means the transfer is done.
    let mut ready = 0u32;
    memory.execute_operations(&mut [
        Operation::new(Dcrdr::get_mmio_address(), OperationKind::WriteWord32(value)),
        Operation::new(
            Dcrsr::get_mmio_address(),
            OperationKind::WriteWord32(dcrsr_val.into()),
        ),
        Operation::new(
            Dhcsr::get_mmio_address(),
            OperationKind::Read32(std::slice::from_mut(&mut ready)),
        ),
    ])?;

    if Dhcsr(ready).s_regrdy() {
        return Ok(());
    }

    wait_for_core_register_transfer(memory, Duration::from_millis(100))
}

/// Read DHCSR, and DFSR when DHCSR shows the core halted.
///
/// With `expect_halt`, both are read in one batch. Otherwise DFSR is read only after DHCSR shows
/// a halt, so a probe that cannot batch polls a running core with one access. DHCSR is read
/// first: a halt between the two reads shows as running, and leaves DFSR for the next call.
pub(crate) fn read_debug_status(
    memory: &mut dyn ArmMemoryInterface,
    expect_halt: bool,
) -> Result<(Dhcsr, Option<Dfsr>), ArmError> {
    let mut dhcsr = 0u32;
    let mut dfsr = 0u32;
    if expect_halt {
        memory.execute_operations(&mut [
            Operation::new(
                Dhcsr::get_mmio_address(),
                OperationKind::Read32(std::slice::from_mut(&mut dhcsr)),
            ),
            Operation::new(
                Dfsr::get_mmio_address(),
                OperationKind::Read32(std::slice::from_mut(&mut dfsr)),
            ),
        ])?;
    } else {
        dhcsr = memory.read_word_32(Dhcsr::get_mmio_address())?;
    }

    let dhcsr = Dhcsr(dhcsr);
    if !dhcsr.s_halt() {
        return Ok((dhcsr, None));
    }
    if !expect_halt {
        dfsr = memory.read_word_32(Dfsr::get_mmio_address())?;
    }
    Ok((dhcsr, Some(Dfsr(dfsr))))
}

/// Clear DFSR, unless `dfsr`, its value as read, has no bit set.
pub(crate) fn clear_dfsr_if_set(
    memory: &mut dyn ArmMemoryInterface,
    dfsr: Dfsr,
) -> Result<(), ArmError> {
    if dfsr.0 == 0 {
        return Ok(());
    }
    clear_dfsr(memory)
}

/// Leave Debug state, either running freely or stepping one instruction.
///
/// A single DHCSR write cannot clear C_HALT and change C_MASKINTS, so C_MASKINTS is settled in
/// its own write first. See ARM DDI 0419E C1.6.3, DDI 0403E.e C1.6.3 and DDI 0553B.v D1.2.38.
pub(crate) fn exit_halt(memory: &mut dyn ArmMemoryInterface, step: bool) -> Result<(), ArmError> {
    let mut dhcsr = Dhcsr(memory.read_word_32(Dhcsr::get_mmio_address())?);

    if !dhcsr.c_debugen() {
        tracing::warn!("Leaving halt while DHCSR.C_DEBUGEN is false");
    }

    // C_HALT stays 1 in this write, which is what makes the C_MASKINTS change predictable.
    if dhcsr.c_maskints() != step {
        dhcsr.set_c_maskints(step);
        dhcsr.enable_write();
        memory.write_word_32(Dhcsr::get_mmio_address(), dhcsr.into())?;
        memory.flush()?;
    }

    dhcsr.set_c_step(step);
    dhcsr.set_c_debugen(true);
    release_halt(memory, dhcsr)
}

/// Write DHCSR with C_HALT 0, clearing DFSR just before it
fn release_halt(memory: &mut dyn ArmMemoryInterface, mut dhcsr: Dhcsr) -> Result<(), ArmError> {
    dhcsr.set_c_halt(false);
    dhcsr.enable_write();
    clear_dfsr(memory)?;
    memory.write_word_32(Dhcsr::get_mmio_address(), dhcsr.into())?;
    memory.flush()
}

/// Clear every DFSR bit (write one to clear)
pub(crate) fn clear_dfsr(memory: &mut dyn ArmMemoryInterface) -> Result<(), ArmError> {
    memory.write_word_32(Dfsr::get_mmio_address(), Dfsr::clear_all().into())
}

/// Clear C_STEP and C_MASKINTS left by a step since a system reset does not clear DHCSR.
///
/// C_HALT is set in the write that changes C_MASKINTS as exit_halt does.
/// When halt is false and the core was running a second write clears C_HALT again.
/// A system reset can leave DFSR set: clear it after any C_HALT=1 write
pub(crate) fn clear_step_before_reset(
    memory: &mut dyn ArmMemoryInterface,
    halt: bool,
) -> Result<(), ArmError> {
    let mut dhcsr = Dhcsr(memory.read_word_32(Dhcsr::get_mmio_address())?);
    if dhcsr.c_step() || dhcsr.c_maskints() {
        let was_halted = dhcsr.c_halt();

        dhcsr.set_c_step(false);
        dhcsr.set_c_maskints(false);
        dhcsr.set_c_halt(true);
        dhcsr.enable_write();
        memory.write_word_32(Dhcsr::get_mmio_address(), dhcsr.into())?;
        memory.flush()?;

        if !halt && !was_halted {
            // The release already cleared DFSR
            return release_halt(memory, dhcsr);
        }
    }
    clear_dfsr(memory)?;
    memory.flush()
}

/// Set DHCSR.C_DEBUGEN. While it is clear, the other control bits can read as anything, so they are
/// not written back.
pub(crate) fn enable_halting_debug(memory: &mut dyn ArmMemoryInterface) -> Result<(), ArmError> {
    if Dhcsr(memory.read_word_32(Dhcsr::get_mmio_address())?).c_debugen() {
        return Ok(());
    }
    let mut dhcsr = Dhcsr(0);
    dhcsr.set_c_debugen(true);
    dhcsr.enable_write();
    memory.write_word_32(Dhcsr::get_mmio_address(), dhcsr.into())
}

/// The DEMCR bits of a vector catch condition. `security` is true if the core has the ARMv8-M
/// security extension.
fn vector_catch_bits(condition: VectorCatchCondition, security: bool) -> Result<u32, Error> {
    let mut demcr = Demcr(0);
    match condition {
        VectorCatchCondition::HardFault => demcr.set_vc_harderr(true),
        VectorCatchCondition::CoreReset => demcr.set_vc_corereset(true),
        VectorCatchCondition::All => {
            demcr.set_vc_harderr(true);
            demcr.set_vc_corereset(true);
            demcr.set_vc_sferr(security);
        }
        VectorCatchCondition::SecureFault if security => demcr.set_vc_sferr(true),
        VectorCatchCondition::SecureFault => {
            return Err(Error::Arm(ArmError::ExtensionRequired(&["Security"])));
        }
        VectorCatchCondition::Svc | VectorCatchCondition::Hlt => {
            return Err(Error::NotImplemented("vector catch condition Svc/Hlt"));
        }
    }
    Ok(demcr.into())
}

impl CortexMState {
    /// Enables a vector catch, and halting debug, which it needs.
    pub(crate) fn enable_vector_catch(
        &mut self,
        memory: &mut dyn ArmMemoryInterface,
        common: &mut CommonCoreState,
        condition: VectorCatchCondition,
        security: bool,
    ) -> Result<(), Error> {
        let bits = vector_catch_bits(condition, security)?;
        self.check_debug_reset(memory, common)?;
        enable_halting_debug(memory)?;
        let demcr = memory.read_word_32(Demcr::get_mmio_address())?;
        memory.write_word_32(Demcr::get_mmio_address(), demcr | bits)?;
        self.vector_catches |= bits;
        Ok(())
    }

    pub(crate) fn disable_vector_catch(
        &mut self,
        memory: &mut dyn ArmMemoryInterface,
        condition: VectorCatchCondition,
        security: bool,
    ) -> Result<(), Error> {
        let bits = vector_catch_bits(condition, security)?;
        let demcr = memory.read_word_32(Demcr::get_mmio_address())?;
        memory.write_word_32(Demcr::get_mmio_address(), demcr & !bits)?;
        self.vector_catches &= !bits;
        Ok(())
    }

    /// Turns halting debug and the vector catches on again, if C_DEBUGEN shows that the debug
    /// logic was reset.
    ///
    /// A system reset keeps them, but firmware can reset a core together with its debug logic, for
    /// example core 1 of the RP2040.
    pub(crate) fn restore_after_debug_reset(
        &mut self,
        memory: &mut dyn ArmMemoryInterface,
        common: &mut CommonCoreState,
        c_debugen: bool,
    ) -> Result<(), Error> {
        if c_debugen || !self.expects_halting_debug(common.status) {
            return Ok(());
        }

        tracing::debug!("The debug logic of the core was reset, restoring the vector catches");
        self.restore_vector_catches(memory)?;
        // C_DEBUGEN comes last: while it is clear, the next status read tries again.
        enable_halting_debug(memory)?;
        self.forget_debug_state(common);
        Ok(())
    }

    /// Sets the vector catches again if a reset cleared them. Firmware that runs can change other
    /// DEMCR bits at any time, so nothing is written if the catches are still on.
    pub(crate) fn restore_vector_catches(
        &self,
        memory: &mut dyn ArmMemoryInterface,
    ) -> Result<(), Error> {
        if self.vector_catches == 0 {
            return Ok(());
        }
        let demcr = memory.read_word_32(Demcr::get_mmio_address())?;
        if demcr & self.vector_catches != self.vector_catches {
            memory.write_word_32(Demcr::get_mmio_address(), demcr | self.vector_catches)?;
        }
        Ok(())
    }

    /// Like [`Self::restore_vector_catches`], for a core that runs after a reset. Some cores can not
    /// be accessed until other firmware starts them, so an error does not fail the reset.
    pub(crate) fn try_restore_vector_catches(&self, memory: &mut dyn ArmMemoryInterface) {
        if let Err(error) = self.restore_vector_catches(memory) {
            tracing::warn!("Failed to restore the vector catches after the reset: {error:?}");
        }
    }

    /// Restores the vector catches before a write that sets C_DEBUGEN, which would hide a reset of
    /// the debug logic.
    pub(crate) fn check_debug_reset(
        &mut self,
        memory: &mut dyn ArmMemoryInterface,
        common: &mut CommonCoreState,
    ) -> Result<(), Error> {
        if self.vector_catches == 0 {
            return Ok(());
        }
        let dhcsr = Dhcsr(memory.read_word_32(Dhcsr::get_mmio_address())?);
        self.restore_after_debug_reset(memory, common, dhcsr.c_debugen())
    }
}

/// Check if the current breakpoint is a semihosting call.
///
/// Call this if you get some kind of breakpoint. Works on ARMv6-M, ARMv7-M and ARMv8-M.
pub(crate) fn check_for_semihosting(
    cached_command: Option<SemihostingCommand>,
    core: &mut dyn CoreInterface,
) -> Result<Option<SemihostingCommand>, Error> {
    // The Arm Semihosting Specification, specifies that the instruction
    // "BKPT 0xAB" (encoded as 0xBEAB) triggers a semihosting call.
    // <https://github.com/ARM-software/abi-aa/blob/main/semihosting/semihosting.rst#the-semihosting-interface>
    const TRAP_INSTRUCTION: [u8; 2] = [
        // instruction encoded as little endian
        0xAB, 0xBE,
    ];

    // We only want to decode the semihosting command once, since answering it might change some of the registers
    if let Some(command) = cached_command {
        return Ok(Some(command));
    }

    let pc: u32 = core.read_core_reg(core.program_counter().id)?.try_into()?;

    let mut actual_instruction = [0u8; 2];
    core.read_8(pc as u64, &mut actual_instruction)?;
    let actual_instruction = actual_instruction.as_slice();

    tracing::debug!(
        "Semihosting check pc={pc:#x} instruction={0:#02x}{1:#02x}",
        actual_instruction[1],
        actual_instruction[0]
    );

    let command = if TRAP_INSTRUCTION == actual_instruction {
        Some(decode_semihosting_syscall(core)?)
    } else {
        None
    };

    Ok(command)
}

/// Returns true if `instruction` is a Thumb `BKPT` (`0xBExx`).
pub(crate) fn is_bkpt_instruction(instruction: u16) -> bool {
    const BKPT_MASK: u16 = 0xFF00;
    const BKPT_ENCODING: u16 = 0xBE00;

    instruction & BKPT_MASK == BKPT_ENCODING
}

/// Reads the halfword at `address` and checks if it is a `BKPT`.
///
/// If the read fails we treat it as not a `BKPT`, so we never skip an instruction we couldn't read.
fn is_bkpt_at(core: &mut dyn CoreInterface, address: u64) -> bool {
    let mut instruction = [0u8; 2];
    match core.read_8(address, &mut instruction) {
        Ok(()) => is_bkpt_instruction(u16::from_le_bytes(instruction)),
        Err(error) => {
            tracing::warn!(
                "Could not read the instruction at {address:#010x}, not advancing the PC: {error}"
            );
            false
        }
    }
}

/// If `core` halted on the `BKPT` at its program counter, moves the program counter past it.
pub(crate) fn skip_breakpoint_instruction(
    core: &mut dyn CoreDriver,
) -> Result<Option<CoreInformation>, Error> {
    if !matches!(
        core.common_state().status,
        CoreStatus::Halted(HaltReason::Breakpoint(_))
    ) {
        return Ok(None);
    }
    let pc_register = core.program_counter().id;
    let mut pc = core.read_core_reg(pc_register)?;
    if !is_bkpt_at(core, pc.try_into()?) {
        return Ok(None);
    }

    // The core halts on a `BKPT` without executing it. `BKPT` is 2 bytes long.
    pc.increment_address(2)?;
    core.write_core_reg(pc_register, pc)?;

    Ok(Some(CoreInformation { pc: pc.try_into()? }))
}

fn wait_for_core_register_transfer(
    memory: &mut dyn ArmMemoryInterface,
    timeout: Duration,
) -> Result<(), ArmError> {
    // now we have to poll the dhcsr register, until the dhcsr.s_regrdy bit is set
    // (see C1-292, cortex m0 arm)
    let start = Instant::now();

    while start.elapsed() < timeout {
        let dhcsr_val = Dhcsr(memory.read_word_32(Dhcsr::get_mmio_address())?);

        if dhcsr_val.s_regrdy() {
            return Ok(());
        }
    }
    Err(ArmError::Timeout)
}

#[cfg(test)]
mod tests {
    use super::{clear_step_before_reset, exit_halt, is_bkpt_instruction, vector_catch_bits};
    use crate::CoreType;
    use crate::VectorCatchCondition;
    use crate::architecture::arm::ArmError;
    use crate::architecture::arm::core::{CortexMState, mock::MockProbe};
    use crate::architecture::arm::memory::ArmMemoryInterface;
    use crate::architecture::arm::sequences::DefaultArmSequence;

    // Register addresses of DHCSR, DFSR and DEMCR
    const DHCSR: u64 = 0xE000_EDF0;
    const DFSR: u64 = 0xE000_ED30;
    const DEMCR: u64 = 0xE000_EDFC;
    const KEY: u32 = 0xA05F << 16;
    const C_DEBUGEN: u32 = 1 << 0;
    const C_HALT: u32 = 1 << 1;
    const C_STEP: u32 = 1 << 2;
    const C_MASKINTS: u32 = 1 << 3;
    const S_HALT: u32 = 1 << 17;
    const DFSR_ALL: u32 = 0b1_1111;

    #[derive(Clone, Copy)]
    enum Op {
        Read(u64, u32),
        Write(u64, u32),
    }

    /// Run a call on a mock that allows exactly these operations, in this order
    fn recorded(
        ops: &[Op],
        call: impl FnOnce(&mut dyn ArmMemoryInterface) -> Result<(), ArmError>,
    ) {
        let mut probe = MockProbe::new(0);
        for op in ops {
            match *op {
                Op::Read(address, value) => probe.expected_read(address, value),
                Op::Write(address, value) => probe.expected_write(address, value),
            }
        }
        call(&mut probe).unwrap();
    }

    #[test]
    fn a_restore_writes_only_lost_catches() {
        const TRCENA: u32 = 1 << 24;
        let mut state = CortexMState::new();
        state.vector_catches = vector_catch_bits(VectorCatchCondition::All, true).unwrap();
        assert_eq!(state.vector_catches, 1 << 11 | 1 << 10 | 1 << 0);

        let cases = [
            vec![Op::Read(DEMCR, TRCENA | state.vector_catches)],
            vec![
                Op::Read(DEMCR, TRCENA),
                Op::Write(DEMCR, TRCENA | state.vector_catches),
            ],
        ];
        for ops in cases {
            recorded(&ops, |memory| {
                state.restore_vector_catches(memory).unwrap();
                Ok(())
            });
        }
    }

    #[test]
    fn exit_halt_clears_dfsr_directly_before_the_release() {
        let halted = S_HALT | C_HALT | C_DEBUGEN;
        let clear = Op::Write(DFSR, DFSR_ALL);
        let cases = [
            (
                false,
                vec![
                    Op::Read(DHCSR, halted),
                    clear,
                    Op::Write(DHCSR, KEY | C_DEBUGEN),
                ],
            ),
            (
                false,
                vec![
                    Op::Read(DHCSR, halted | C_MASKINTS),
                    Op::Write(DHCSR, KEY | C_HALT | C_DEBUGEN),
                    clear,
                    Op::Write(DHCSR, KEY | C_DEBUGEN),
                ],
            ),
            (
                true,
                vec![
                    Op::Read(DHCSR, halted),
                    Op::Write(DHCSR, KEY | C_HALT | C_DEBUGEN | C_MASKINTS),
                    clear,
                    Op::Write(DHCSR, KEY | C_DEBUGEN | C_MASKINTS | C_STEP),
                ],
            ),
            (
                true,
                vec![
                    Op::Read(DHCSR, halted | C_MASKINTS),
                    clear,
                    Op::Write(DHCSR, KEY | C_DEBUGEN | C_MASKINTS | C_STEP),
                ],
            ),
        ];
        for (step, ops) in cases {
            recorded(&ops, |memory| exit_halt(memory, step));
        }
    }

    #[test]
    fn clear_step_before_reset_leaves_dfsr_clear_on_every_path() {
        let stepped = C_DEBUGEN | C_STEP | C_MASKINTS;
        let halt_write = Op::Write(DHCSR, KEY | C_HALT | C_DEBUGEN);
        let clear = Op::Write(DFSR, DFSR_ALL);
        let paths = [
            // Neither C_STEP nor C_MASKINTS set
            (
                true,
                vec![Op::Read(DHCSR, S_HALT | C_HALT | C_DEBUGEN), clear],
            ),
            // Stays halted for the reset
            (true, vec![Op::Read(DHCSR, stepped), halt_write, clear]),
            // Was halted, so no release
            (
                false,
                vec![
                    Op::Read(DHCSR, S_HALT | C_HALT | stepped),
                    halt_write,
                    clear,
                ],
            ),
            // Was running, so released again
            (
                false,
                vec![
                    Op::Read(DHCSR, stepped),
                    halt_write,
                    clear,
                    Op::Write(DHCSR, KEY | C_DEBUGEN),
                ],
            ),
        ];
        for (halt, ops) in paths {
            recorded(&ops, |memory| clear_step_before_reset(memory, halt));
        }
    }

    #[test]
    fn debug_core_stop_clears_dfsr_directly_before_the_dhcsr_write() {
        let ops = [
            Op::Write(DFSR, DFSR_ALL),
            Op::Write(DHCSR, KEY),
            Op::Write(DEMCR, 0),
        ];
        let sequence = DefaultArmSequence::create();
        recorded(&ops, |memory| {
            sequence.debug_core_stop(memory, CoreType::Armv7m)
        });
    }

    #[test]
    fn is_bkpt_instruction_tells_bkpt_from_branch_to_self() {
        for (instruction, expected) in [
            (0xBE00, true),  // BKPT #0
            (0xBEAB, true),  // BKPT #0xAB (semihosting)
            (0xE7FE, false), // B . (branch to itself)
            (0xBF00, false), // NOP
        ] {
            assert_eq!(
                is_bkpt_instruction(instruction),
                expected,
                "{instruction:#06x}"
            );
        }
    }
}
