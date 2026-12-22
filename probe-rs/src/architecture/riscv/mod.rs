//! All the interface bits for RISC-V.

use crate::core::{CommonCoreState, CoreDriver};
use crate::{
    CoreInterface, CoreRegister, CoreStatus, CoreType, Error, HaltReason, InstructionSet,
    MemoryInterface, MemoryMappedRegister, Xlen,
    architecture::riscv::sequences::RiscvDebugSequence,
    core::{
        Architecture, BreakpointCause, CoreInformation, CoreRegisters, RegisterId, RegisterValue,
    },
    memory::{CoreMemoryInterface, valid_32bit_address},
    memory_mapped_bitfield_register,
    probe::DebugProbeError,
    semihosting::decode_semihosting_syscall,
    semihosting::{SemihostingCommand, UnknownCommandDetails},
};
use bitfield::bitfield;
use communication_interface::{AbstractCommandErrorKind, RiscvCommunicationInterface, RiscvError};
use registers::{
    FCSR, FFLAGS, FP, FT0, FT11, MSTATUS, RA, RISCV_CORE_REGISTERS, RISCV_RV32E_CORE_REGISTERS,
    RISCV_WITH_FP_CORE_REGISTERS, SP,
};
use registers64::{FP64, PC64, RA64, RISCV64_CORE_REGISTERS, RISCV64_WITH_FP_CORE_REGISTERS, SP64};
use std::{
    marker::PhantomData,
    sync::Arc,
    time::{Duration, Instant},
};

#[macro_use]
pub mod registers;
pub mod registers64;
pub use registers::PC;
pub(crate) mod assembly;
pub mod communication_interface;
pub mod dtm;
pub mod sequences;

pub use dtm::jtag_dtm::JtagDtmBuilder;

/// Time to wait for the core to re-halt after a single instruction step.
const SINGLE_STEP_TIMEOUT: Duration = Duration::from_millis(100);

// ── Trigger-type helpers (RV64 bit layout) ───────────────────────────────────

/// Unpack a 64-bit `tdata1` register value into `(trigger_type, Mcontrol)`.
///
/// On RV64 the trigger type lives in bits \[63:60\] (not \[31:28\] as in the
/// 32-bit `Mcontrol` bitfield). The low 32 bits are position-compatible with
/// `Mcontrol` for the remaining fields.
fn unpack_mcontrol64(raw: u64) -> (u32, Mcontrol) {
    ((raw >> 60) as u32, Mcontrol(raw as u32))
}

/// Repack a modified `Mcontrol` back into a 64-bit `tdata1` value, preserving
/// the upper 32 bits (type, dmode, …) from the original raw read.
fn repack_mcontrol64(raw: u64, ctrl: Mcontrol) -> u64 {
    (raw & 0xFFFF_FFFF_0000_0000) | u64::from(ctrl.0)
}

// ── XlenMode trait ────────────────────────────────────────────────────────────

mod sealed {
    pub trait Sealed {}
}

/// Marker trait that distinguishes RV32 from RV64 operation.
///
/// Implemented only by [`Xlen32`] and [`Xlen64`].  Methods on the trait encode
/// all XLEN-dependent differences so that [`RiscvCore`] can be a single generic
/// struct rather than two near-duplicate types.
pub trait XlenMode: sealed::Sealed + 'static {
    /// The register width of this core.
    const XLEN: Xlen;
    /// Configure the communication interface for this XLEN (e.g. set 64-bit mode).
    fn configure_interface(interface: &mut RiscvCommunicationInterface);
    /// The `CoreType` reported by this core.
    fn core_type() -> CoreType;
    /// The register file for this core, with or without FPU registers, and for RV32E cores.
    fn registers(fp_present: bool, rv32e: bool) -> &'static CoreRegisters;
    /// The program counter register for this core.
    fn program_counter() -> &'static CoreRegister;
    /// The frame pointer register for this core.
    fn frame_pointer() -> &'static CoreRegister;
    /// The stack pointer register for this core.
    fn stack_pointer() -> &'static CoreRegister;
    /// The return address register for this core.
    fn return_address() -> &'static CoreRegister;
    /// Wrap a raw `u64` CSR value as the appropriate `RegisterValue` variant.
    fn csr_to_register_value(v: u64) -> RegisterValue;
    /// Unwrap a `RegisterValue` into a `u64` for writing to a CSR.
    fn register_value_to_csr(v: RegisterValue) -> Result<u64, Error>;
    /// Extract `(trigger_type, mcontrol_low32)` from a raw `tdata1` value.
    ///
    /// `mcontrol_low32` is the low 32 bits of `tdata1`, which is compatible with
    /// the `Mcontrol` bitfield on both RV32 and RV64.
    fn unpack_tdata1(raw: u64) -> (u32, u32);
    /// Repack a mutated low-32 `mcontrol` value back into a full `tdata1`,
    /// preserving XLEN-specific upper bits from the original raw read.
    fn repack_tdata1(raw: u64, ctrl_low32: u32) -> u64;
    /// Build a fresh `tdata1` value for a new execution breakpoint.
    ///
    /// `trigger_type` must be 2 (mcontrol) or 6 (mcontrol6). `ctrl_low32`
    /// holds the common lower-32 control bits (action, match, m, u, execute, …)
    /// which are position-compatible between the two trigger types.
    fn build_new_exec_tdata1(trigger_type: u32, ctrl_low32: u32) -> u64;
    /// Validate a breakpoint address for this XLEN. RV32 restricts to 32 bits.
    fn validate_bp_address(addr: u64) -> Result<u64, Error>;
    /// Handle an unknown semihosting command, potentially forwarding to the
    /// debug sequence.  RV32 forwards to the sequence; RV64 returns it unchanged.
    fn handle_unknown_semihosting(
        core: &mut RiscvCore<Self>,
        details: UnknownCommandDetails,
    ) -> Result<Option<SemihostingCommand>, Error>
    where
        Self: Sized;
}

// ── Concrete XLEN markers ─────────────────────────────────────────────────────

/// Marker type selecting 32-bit RISC-V operation.
pub struct Xlen32;
/// Marker type selecting 64-bit RISC-V operation.
pub struct Xlen64;

impl sealed::Sealed for Xlen32 {}
impl sealed::Sealed for Xlen64 {}

impl XlenMode for Xlen32 {
    const XLEN: Xlen = Xlen::X32;

    fn configure_interface(_interface: &mut RiscvCommunicationInterface) {}

    fn core_type() -> CoreType {
        CoreType::Riscv
    }

    fn registers(fp_present: bool, rv32e: bool) -> &'static CoreRegisters {
        // RV32E has no standard F extension, so it takes precedence over fp_present
        if rv32e {
            &RISCV_RV32E_CORE_REGISTERS
        } else if fp_present {
            &RISCV_WITH_FP_CORE_REGISTERS
        } else {
            &RISCV_CORE_REGISTERS
        }
    }

    fn program_counter() -> &'static CoreRegister {
        &PC
    }
    fn frame_pointer() -> &'static CoreRegister {
        &FP
    }
    fn stack_pointer() -> &'static CoreRegister {
        &SP
    }
    fn return_address() -> &'static CoreRegister {
        &RA
    }

    fn csr_to_register_value(v: u64) -> RegisterValue {
        (v as u32).into()
    }

    fn register_value_to_csr(v: RegisterValue) -> Result<u64, Error> {
        let u: u32 = v.try_into()?;
        Ok(u64::from(u))
    }

    fn unpack_tdata1(raw: u64) -> (u32, u32) {
        debug_assert!(
            raw <= u32::MAX as u64,
            "RV32 tdata1 read returned value with high bits set"
        );
        let ctrl = Mcontrol(raw as u32);
        (ctrl.type_(), ctrl.0)
    }

    fn repack_tdata1(_raw: u64, ctrl_low32: u32) -> u64 {
        u64::from(ctrl_low32)
    }

    fn build_new_exec_tdata1(trigger_type: u32, ctrl_low32: u32) -> u64 {
        let mut ctrl = Mcontrol(ctrl_low32);
        ctrl.set_type(trigger_type);
        ctrl.set_dmode(true);
        u64::from(ctrl.0)
    }

    fn validate_bp_address(addr: u64) -> Result<u64, Error> {
        valid_32bit_address(addr).map(u64::from)
    }

    fn handle_unknown_semihosting(
        core: &mut RiscvCore<Xlen32>,
        details: UnknownCommandDetails,
    ) -> Result<Option<SemihostingCommand>, Error> {
        core.sequence
            .clone()
            .on_unknown_semihosting_command(core, details)
    }
}

impl XlenMode for Xlen64 {
    const XLEN: Xlen = Xlen::X64;

    fn configure_interface(interface: &mut RiscvCommunicationInterface) {
        interface.set_xlen_64(true);
    }

    fn core_type() -> CoreType {
        CoreType::Riscv64
    }

    fn registers(fp_present: bool, _rv32e: bool) -> &'static CoreRegisters {
        if fp_present {
            &RISCV64_WITH_FP_CORE_REGISTERS
        } else {
            &RISCV64_CORE_REGISTERS
        }
    }

    fn program_counter() -> &'static CoreRegister {
        &PC64
    }
    fn frame_pointer() -> &'static CoreRegister {
        &FP64
    }
    fn stack_pointer() -> &'static CoreRegister {
        &SP64
    }
    fn return_address() -> &'static CoreRegister {
        &RA64
    }

    fn csr_to_register_value(v: u64) -> RegisterValue {
        RegisterValue::U64(v)
    }

    fn register_value_to_csr(v: RegisterValue) -> Result<u64, Error> {
        v.try_into()
    }

    fn unpack_tdata1(raw: u64) -> (u32, u32) {
        let (trigger_type, ctrl) = unpack_mcontrol64(raw);
        (trigger_type, ctrl.0)
    }

    fn repack_tdata1(raw: u64, ctrl_low32: u32) -> u64 {
        repack_mcontrol64(raw, Mcontrol(ctrl_low32))
    }

    fn build_new_exec_tdata1(trigger_type: u32, ctrl_low32: u32) -> u64 {
        (u64::from(trigger_type) << 60) | (1u64 << 59) | u64::from(ctrl_low32)
    }

    fn validate_bp_address(addr: u64) -> Result<u64, Error> {
        Ok(addr)
    }

    fn handle_unknown_semihosting(
        _core: &mut RiscvCore<Xlen64>,
        details: UnknownCommandDetails,
    ) -> Result<Option<SemihostingCommand>, Error> {
        Ok(Some(SemihostingCommand::Unknown(details)))
    }
}

// ── Generic core struct ───────────────────────────────────────────────────────

/// An interface to operate a RISC-V core, parameterised by its word width.
///
/// Use the type aliases [`Riscv32`] and [`Riscv64`] instead of naming this
/// type directly.
pub struct RiscvCore<'state, X: XlenMode> {
    interface: RiscvCommunicationInterface<'state>,
    state: &'state mut RiscvCoreState,
    /// The state of the core that is the same for every architecture.
    common: &'state mut CommonCoreState,
    sequence: Arc<dyn RiscvDebugSequence>,
    _xlen: PhantomData<X>,
}

/// An interface to operate a 32-bit RISC-V (RV32) core.
pub type Riscv32<'state> = RiscvCore<'state, Xlen32>;
/// An interface to operate a 64-bit RISC-V (RV64) core.
pub type Riscv64<'state> = RiscvCore<'state, Xlen64>;

// ── Constructors (XLEN-specific) ──────────────────────────────────────────────

impl<'state> RiscvCore<'state, Xlen32> {
    /// Create a new RV32 RISC-V interface for a particular hart.
    pub(crate) fn new(
        interface: RiscvCommunicationInterface<'state>,
        state: &'state mut RiscvCoreState,
        common: &'state mut CommonCoreState,
        sequence: Arc<dyn RiscvDebugSequence>,
    ) -> Result<Self, RiscvError> {
        Self::new_inner(interface, state, common, sequence)
    }
}

impl<'state> RiscvCore<'state, Xlen64> {
    /// Create a new RV64 RISC-V interface for a particular hart.
    pub(crate) fn new(
        interface: RiscvCommunicationInterface<'state>,
        state: &'state mut RiscvCoreState,
        common: &'state mut CommonCoreState,
        sequence: Arc<dyn RiscvDebugSequence>,
    ) -> Result<Self, RiscvError> {
        Self::new_inner(interface, state, common, sequence)
    }
}

impl<'state, X: XlenMode> RiscvCore<'state, X> {
    fn new_inner(
        mut interface: RiscvCommunicationInterface<'state>,
        state: &'state mut RiscvCoreState,
        common: &'state mut CommonCoreState,
        sequence: Arc<dyn RiscvDebugSequence>,
    ) -> Result<Self, RiscvError> {
        X::configure_interface(&mut interface);

        interface.ensure_debug_on_sw_breakpoint()?;

        // `registers` cannot read `misa`, so read it here. A failed read is retried when the
        // instruction set is needed again.
        if let Err(error) = state.instruction_set::<X>(&mut interface) {
            tracing::debug!("Could not read misa: {error}");
        }

        Ok(Self {
            interface,
            state,
            common,
            sequence,
            _xlen: PhantomData,
        })
    }

    // ── Private helpers ───────────────────────────────────────────────────────

    /// Reads the status of the core from the debug module.
    fn read_status(&mut self) -> Result<CoreStatus, Error> {
        // TODO: We should use hartsum to determine if any hart is halted
        //       quickly
        let status: Dmstatus = self.interface.read_dm_register()?;

        if status.allhalted() {
            // determine reason for halt
            let dcsr = Dcsr(self.interface.read_csr(0x7b0)? as u32);

            let reason = match dcsr.cause() {
                // An ebreak instruction was hit
                1 => {
                    // The chip initiated this halt, therefore we need to
                    // update pc_written state
                    self.state.pc_written = false;
                    if let Some(cmd) = self.check_for_semihosting()? {
                        HaltReason::Breakpoint(BreakpointCause::Semihosting(cmd))
                    } else {
                        HaltReason::Breakpoint(BreakpointCause::Software)
                    }
                    // TODO: Add testcase to probe-rs-debugger-test to validate
                    //       semihosting exit/abort work and unknown semihosting
                    //       operations are skipped
                }
                // Trigger module caused halt
                2 => HaltReason::Breakpoint(BreakpointCause::Hardware),
                // Debugger requested a halt
                3 => HaltReason::Request,
                // Core halted after single step
                4 => HaltReason::Step,
                // Core halted directly after reset
                5 => HaltReason::Exception,
                // Reserved for future use in specification
                _ => HaltReason::Unknown,
            };

            Ok(CoreStatus::Halted(reason))
        } else if status.allrunning() {
            Ok(CoreStatus::Running)
        } else if status.allunavail() {
            // A hart can be temporarily unavailable while its clock or reset
            // state changes. Report an unknown state and let the caller poll
            // again instead of treating this as a mixed running/halted state.
            Ok(CoreStatus::Unknown)
        } else {
            Err(Error::Other(
                "Some cores are running while some are halted, this should not happen.".to_string(),
            ))
        }
    }

    fn resume_core(&mut self) -> Result<(), Error> {
        self.state.semihosting_command = None;
        self.interface.resume_core()?;
        self.common.status = CoreStatus::Running;
        // Resume ends this halt, so `pc_written` no longer applies.
        self.state.pc_written = false;
        Ok(())
    }

    /// Check if the current breakpoint is a semihosting call.
    ///
    /// The Riscv Semihosting Specification, specifies the following sequence of instructions,
    /// to trigger a semihosting call:
    /// <https://github.com/riscv-software-src/riscv-semihosting/blob/main/riscv-semihosting-spec.adoc>
    fn check_for_semihosting(&mut self) -> Result<Option<SemihostingCommand>, Error> {
        const TRAP_INSTRUCTIONS: [u32; 3] = [
            0x01f01013, // slli x0, x0, 0x1f (Entry NOP)
            0x00100073, // ebreak (Break to debugger)
            0x40705013, // srai x0, x0, 7 (NOP encoding the semihosting call number 7)
        ];

        // We only want to decode the semihosting command once, since answering
        // it might change some of the registers.
        if let Some(command) = self.state.semihosting_command {
            return Ok(Some(command));
        }

        let pc: u64 = self.interface.read_csr(X::program_counter().id.0)?;

        let command = if pc < 4 {
            None
        } else {
            // Read the actual instructions, starting at the instruction before the ebreak (PC-4).
            // The spec does not require the sequence to be word-aligned, and with compressed
            // instructions it can start at any halfword.
            let mut bytes = [0u8; 12];
            self.read(pc - 4, &mut bytes)?;
            let actual_instructions: [u32; 3] = std::array::from_fn(|i| {
                u32::from_le_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap())
            });

            tracing::debug!(
                "Semihosting check pc={pc:#x} instructions={0:#08x} {1:#08x} {2:#08x}",
                actual_instructions[0],
                actual_instructions[1],
                actual_instructions[2]
            );

            if TRAP_INSTRUCTIONS == actual_instructions {
                let syscall = decode_semihosting_syscall(self)?;
                if let SemihostingCommand::Unknown(details) = syscall {
                    X::handle_unknown_semihosting(self, details)?
                } else {
                    Some(syscall)
                }
            } else {
                None
            }
        };
        self.state.semihosting_command = command;
        Ok(command)
    }

    fn determine_number_of_hardware_breakpoints(&mut self) -> Result<u32, RiscvError> {
        tracing::debug!("Determining number of HW breakpoints supported");

        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        const TINFO: u16 = 0x7a4;

        let mut tselect_index: u64 = 0;

        // These steps follow the debug specification 0.13, section 5.1 Enumeration
        loop {
            tracing::debug!("Trying tselect={}", tselect_index);
            if let Err(e) = self.interface.write_csr(TSELECT, tselect_index) {
                match e {
                    RiscvError::AbstractCommand(AbstractCommandErrorKind::Exception) => break,
                    other_error => return Err(other_error),
                }
            }

            let readback = self.interface.read_csr(TSELECT)?;
            if readback != tselect_index {
                break;
            }

            match self.interface.read_csr(TINFO) {
                Ok(tinfo_val) => {
                    if tinfo_val & 0xffff == 1 {
                        // Trigger doesn't exist, break the loop
                        break;
                    } else {
                        tracing::info!(
                            "Discovered trigger with index {} and type {}",
                            tselect_index,
                            tinfo_val & 0xffff
                        );
                    }
                }
                // An exception means we have to read tdata1 to discover the type
                Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::Exception)) => {
                    let (trigger_type, _) = X::unpack_tdata1(self.interface.read_csr(TDATA1)?);
                    if trigger_type == 0 {
                        break;
                    }
                    tracing::info!(
                        "Discovered trigger with index {} and type {}",
                        tselect_index,
                        trigger_type,
                    );
                }
                Err(other) => return Err(other),
            }

            tselect_index += 1;
        }

        tracing::debug!("Target supports {} breakpoints.", tselect_index);
        Ok(tselect_index as u32)
    }

    /// Returns whether a breakpoint stops the core on its current instruction when it runs.
    fn breakpoint_at_pc(&mut self) -> Result<bool, Error> {
        let status = self.status()?;
        let on_ebreak = matches!(
            status,
            CoreStatus::Halted(HaltReason::Breakpoint(
                BreakpointCause::Software | BreakpointCause::Semihosting(_)
            ))
        );
        Ok(on_ebreak || self.trigger_at_pc(status)?)
    }

    /// Returns whether a hardware breakpoint is set on the current instruction of the core, which
    /// has `status`.
    fn trigger_at_pc(&mut self, status: CoreStatus) -> Result<bool, Error> {
        match status {
            CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Hardware)) => Ok(true),
            CoreStatus::Halted(_) => {
                let pc = self.interface.read_csr(X::program_counter().id.0)?;
                Ok(self.hw_breakpoints()?.contains(&Some(pc)))
            }
            _ => Ok(false),
        }
    }

    fn on_halted(&mut self) -> Result<(), Error> {
        let status = self.status()?;
        tracing::debug!("Core halted: {:#?}", status);
        if status.is_halted() {
            self.sequence.on_halt(&mut self.interface)?;
        }
        Ok(())
    }

    /// Runs `access` with the FPU on if `address` is an FPU register and `mstatus.FS` is Off.
    ///
    /// A hart may raise an exception for an access to its FPU registers while the FPU
    /// is off. The hart stays halted until `mstatus` is put back, so it cannot change
    /// `mstatus` in between.
    fn with_fpu_for<T>(
        &mut self,
        address: RegisterId,
        access: impl FnOnce(&mut RiscvCommunicationInterface<'_>) -> Result<T, RiscvError>,
    ) -> Result<T, RiscvError> {
        const FS_MASK: u64 = 0b11 << 13;
        const FS_INITIAL: u64 = 0b01 << 13;
        let mstatus_id = MSTATUS.id.0;

        // fflags, frm and fcsr, then f0 (ft0) to f31 (ft11)
        let fpu_register =
            (FFLAGS.id..=FCSR.id).contains(&address) || (FT0.id..=FT11.id).contains(&address);
        if !fpu_register {
            return access(&mut self.interface);
        }

        self.interface.halted_access(|interface| {
            let mstatus = interface.read_csr(mstatus_id)?;
            if mstatus & FS_MASK != 0 {
                return access(interface);
            }

            interface.write_csr(mstatus_id, mstatus | FS_INITIAL)?;
            let result = access(interface);
            let restored = interface.write_csr(mstatus_id, mstatus);
            let value = result?;
            restored?;
            Ok(value)
        })
    }

    /// Sets trigger `bp_unit_index` to halt the core when it executes the instruction at `addr`.
    pub fn set_hw_breakpoint(&mut self, bp_unit_index: usize, addr: u64) -> Result<(), Error> {
        let addr = X::validate_bp_address(addr)?;

        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        const TDATA2: u16 = 0x7a2;

        tracing::info!("Setting breakpoint {} at {:#x}", bp_unit_index, addr);

        // select requested trigger
        self.interface.write_csr(TSELECT, bp_unit_index as u64)?;

        // Verify the trigger is a supported type for execution breakpoints:
        // type 2 = mcontrol (spec 0.13), type 6 = mcontrol6 (spec 1.0).
        let (trigger_type, _) = X::unpack_tdata1(self.interface.read_csr(TDATA1)?);
        if trigger_type != 2 && trigger_type != 6 {
            return Err(RiscvError::UnexpectedTriggerType(trigger_type).into());
        }

        // Build the control word. Bits 0–15 are position-compatible between
        // mcontrol and mcontrol6, so a single Mcontrol value covers both.
        let mut instruction_breakpoint = Mcontrol(0);
        // Enter debug mode on trigger fire
        instruction_breakpoint.set_action(1);
        // Exact address match
        instruction_breakpoint.set_match(0);
        instruction_breakpoint.set_m(true);
        instruction_breakpoint.set_u(true);
        // Trigger on instruction fetch
        instruction_breakpoint.set_execute(true);
        // Match on address, not data value
        instruction_breakpoint.set_select(false);

        let tdata1_val = X::build_new_exec_tdata1(trigger_type, instruction_breakpoint.0);

        self.interface.write_csr(TDATA1, 0)?;
        self.interface.write_csr(TDATA2, addr)?;
        self.interface.write_csr(TDATA1, tdata1_val)?;

        Ok(())
    }

    /// Clears trigger `unit_index`. A running core is halted for the change, and resumed after.
    pub fn clear_hw_breakpoint(&mut self, unit_index: usize) -> Result<(), Error> {
        // This can be called w/o halting the core via Session::new -
        // temporarily halt if not halted.
        tracing::info!("Clearing breakpoint {}", unit_index);

        let was_running = !self.core_halted()?;
        if was_running {
            self.halt(Duration::from_millis(100))?;
        }

        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        const TDATA2: u16 = 0x7a2;

        self.interface.write_csr(TSELECT, unit_index as u64)?;
        self.interface.write_csr(TDATA1, 0)?;
        self.interface.write_csr(TDATA2, 0)?;

        if was_running {
            self.resume_core()?;
        }

        Ok(())
    }
}

// ── CoreInterface and CoreDriver implementations ─────────────────────────────

impl<X: XlenMode> CoreInterface for RiscvCore<'_, X> {
    fn read_core_reg(&mut self, address: RegisterId) -> Result<RegisterValue, Error> {
        self.with_fpu_for(address, |interface| interface.read_csr(address.0))
            .map(X::csr_to_register_value)
            .map_err(Error::from)
    }

    fn write_core_reg(&mut self, address: RegisterId, value: RegisterValue) -> Result<(), Error> {
        let v = X::register_value_to_csr(value)?;
        if address == X::program_counter().id {
            self.state.pc_written = true;
        }
        self.with_fpu_for(address, |interface| interface.write_csr(address.0, v))
            .map_err(Error::from)
    }

    fn registers(&self) -> &'static CoreRegisters {
        let (fp_present, rv32e) = match self.state.instruction_set {
            Some(InstructionSet::Riscv { f, e, .. }) => (f, e),
            _ => (false, false),
        };
        X::registers(fp_present, rv32e)
    }

    fn program_counter(&self) -> &'static CoreRegister {
        X::program_counter()
    }

    fn frame_pointer(&self) -> &'static CoreRegister {
        X::frame_pointer()
    }

    fn stack_pointer(&self) -> &'static CoreRegister {
        X::stack_pointer()
    }

    fn return_address(&self) -> &'static CoreRegister {
        X::return_address()
    }

    fn architecture(&self) -> Architecture {
        Architecture::Riscv
    }

    fn core_type(&self) -> CoreType {
        X::core_type()
    }

    fn is_64_bit(&self) -> bool {
        matches!(X::core_type(), CoreType::Riscv64)
    }

    fn instruction_set(&mut self) -> Result<InstructionSet, Error> {
        Ok(self.state.instruction_set::<X>(&mut self.interface)?)
    }

    fn floating_point_register_count(&mut self) -> Result<usize, Error> {
        Ok(self
            .registers()
            .all_registers()
            .filter(|r| r.register_has_role(crate::RegisterRole::FloatingPoint))
            .count())
    }

    fn fpu_support(&mut self) -> Result<bool, Error> {
        Ok(matches!(
            self.instruction_set()?,
            InstructionSet::Riscv { f: true, .. }
        ))
    }
}

impl<X: XlenMode> CoreDriver for RiscvCore<'_, X> {
    fn common_state(&self) -> &CommonCoreState {
        self.common
    }

    fn wait_for_core_halted(&mut self, timeout: Duration) -> Result<(), Error> {
        self.interface.wait_for_core_halted(timeout)?;
        // Unknown until the next status read: the halt reason was not read.
        self.common.status = CoreStatus::Unknown;
        self.on_halted()?;
        self.state.pc_written = false;
        Ok(())
    }

    fn core_halted(&mut self) -> Result<bool, Error> {
        Ok(self.interface.core_halted()?)
    }

    fn status(&mut self) -> Result<CoreStatus, Error> {
        let status = self.read_status()?;
        self.common.status = status;
        Ok(status)
    }

    fn halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error> {
        self.interface.halt(timeout)?;
        // Unknown until the next status read: the halt reason was not read.
        self.common.status = CoreStatus::Unknown;
        self.on_halted()?;
        Ok(self.interface.core_info()?)
    }

    fn run(&mut self) -> Result<(), Error> {
        // Step past a breakpoint on the current instruction first, or the core halts on it
        // again. Step only then: a hart that the firmware stalled cannot step.
        if !self.state.pc_written && self.breakpoint_at_pc()? {
            self.step()?;
        }
        self.resume_core()?;
        Ok(())
    }

    fn reset(&mut self) -> Result<(), Error> {
        self.reset_and_halt(Duration::from_secs(1))?;
        self.resume_core()?;
        Ok(())
    }

    fn reset_and_halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error> {
        self.common.status = CoreStatus::Unknown;
        self.sequence
            .reset_system_and_halt(&mut self.interface, timeout)?;
        // Chip reset clears hardware breakpoint state
        self.state.hw_breakpoints_enabled = false;
        self.on_halted()?;
        let pc = self.interface.read_csr(0x7b1)?;
        Ok(CoreInformation { pc })
    }

    fn step(&mut self) -> Result<CoreInformation, Error> {
        // `dcsr.cause` keeps the reason of the last entry into debug mode, and `status` clears
        // this flag. Read it first to tell a fresh halt on a breakpoint from a dpc that a
        // previous step already advanced past that breakpoint.
        let stepped_over_breakpoint = self.state.pc_written;
        let halt_reason = self.status()?;
        if !stepped_over_breakpoint
            && matches!(
                halt_reason,
                CoreStatus::Halted(HaltReason::Breakpoint(
                    BreakpointCause::Software | BreakpointCause::Semihosting(_)
                ))
            )
        {
            // If we are halted on a software breakpoint, we can skip the
            // single step and manually advance the dpc.
            let mut debug_pc = self.read_core_reg(RegisterId(0x7b1))?;
            // Advance the dpc by the size of the EBREAK (ebreak or c.ebreak) instruction.
            if let InstructionSet::Riscv { c: true, .. } = self.instruction_set()? {
                // We may have been halted by either an EBREAK or a C.EBREAK instruction.
                // We need to read back the instruction to determine how many bytes to skip.
                // Its first halfword says whether it is compressed, and with compressed
                // instructions it is only 2-byte aligned. Read the word that holds it, because
                // not every core supports 16-bit memory access.
                let address: u64 = debug_pc.try_into().unwrap();
                let word = self.read_word_32(address & !3)?;
                let instruction = word >> ((address & 2) * 8);
                if instruction & 0x3 != 0x3 {
                    // Compressed instruction.
                    debug_pc.increment_address(2)?;
                } else {
                    debug_pc.increment_address(4)?;
                }
            } else {
                debug_pc.increment_address(4)?;
            }
            self.write_core_reg(RegisterId(0x7b1), debug_pc)?;
            self.state.semihosting_command = None;
            return Ok(CoreInformation {
                pc: debug_pc.try_into()?,
            });
        }

        // A hardware breakpoint on the current instruction would halt the step before the
        // instruction runs, also when the core halted for another reason, such as a step.
        let on_trigger = self.trigger_at_pc(halt_reason)?;
        if on_trigger {
            self.enable_breakpoints(false)?;
        }

        // Set it up, so that the next `self.run()` will only do a single step
        let mut dcsr = Dcsr(self.interface.read_csr(0x7b0)? as u32);
        dcsr.set_step(true);
        // Disable any interrupts during single step.
        dcsr.set_stepie(false);
        dcsr.set_stopcount(true);
        self.interface.write_csr(0x7b0, u64::from(dcsr.0))?;

        // Now we can resume the core for the single step.
        self.resume_core()?;
        let step_result = self.wait_for_core_halted(SINGLE_STEP_TIMEOUT);

        // On timeout, force a halt so the restore below can run; otherwise
        // `dcsr.step` stays set and hardware breakpoints stay disabled.
        if step_result.is_err() {
            tracing::warn!("Single step did not halt within {SINGLE_STEP_TIMEOUT:?}; forcing halt");
            if let Err(e) = self.interface.halt(Duration::from_millis(100)) {
                tracing::warn!("Could not force halt after failed single step: {:?}", e);
            }
            self.common.status = CoreStatus::Unknown;
        }

        // Restore step configuration unconditionally, even after a failed step.
        let mut dcsr = Dcsr(self.interface.read_csr(0x7b0)? as u32);
        dcsr.set_step(false);
        //Re-enable interrupts for single step.
        dcsr.set_stepie(true);
        dcsr.set_stopcount(false);
        self.interface.write_csr(0x7b0, u64::from(dcsr.0))?;

        // Re-enable breakpoints before we continue.
        if on_trigger {
            self.enable_breakpoints(true)?;
        }

        step_result?;

        let pc = self.read_core_reg(RegisterId(0x7b1))?;

        self.on_halted()?;
        self.state.pc_written = false;
        Ok(CoreInformation { pc: pc.try_into()? })
    }

    fn available_breakpoint_units(&mut self) -> Result<u32, Error> {
        match self.state.hw_breakpoints {
            Some(bp) => Ok(bp),
            None => {
                let bp = self.determine_number_of_hardware_breakpoints()?;
                self.state.hw_breakpoints = Some(bp);
                Ok(bp)
            }
        }
    }

    /// See docs on the [`CoreDriver::hw_breakpoints`] trait.
    ///
    /// NOTE: For riscv, this assumes that only execution breakpoints are used.
    fn hw_breakpoints(&mut self) -> Result<Vec<Option<u64>>, Error> {
        // This can be called w/o halting the core via Session::new -
        // temporarily halt if not halted.
        let was_running = !self.core_halted()?;
        if was_running {
            self.halt(Duration::from_millis(100))?;
        }

        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;
        const TDATA2: u16 = 0x7a2;

        let mut breakpoints = vec![];
        let num_hw_breakpoints = self.available_breakpoint_units()? as usize;
        for bp_unit_index in 0..num_hw_breakpoints {
            // Select the trigger.
            self.interface.write_csr(TSELECT, bp_unit_index as u64)?;
            // Read the trigger "configuration" data.
            let tdata_raw = self.interface.read_csr(TDATA1)?;
            let (trigger_type, ctrl_low32) = X::unpack_tdata1(tdata_raw);
            let tdata_value = Mcontrol(ctrl_low32);

            tracing::debug!(
                "Breakpoint {}: type={}, {:?}",
                bp_unit_index,
                trigger_type,
                tdata_value
            );

            // The trigger must be active in at least a single mode
            let trigger_any_mode_active = tdata_value.m() || tdata_value.s() || tdata_value.u();
            let trigger_any_action_enabled =
                tdata_value.execute() || tdata_value.store() || tdata_value.load();

            // Only return if the trigger is for an execution debug action in all modes.
            // Accept both type 2 (mcontrol) and type 6 (mcontrol6, spec 1.0).
            if (trigger_type == 2 || trigger_type == 6)
                && tdata_value.action() == 1
                && tdata_value.match_() == 0
                && trigger_any_mode_active
                && trigger_any_action_enabled
            {
                let breakpoint = self.interface.read_csr(TDATA2)?;
                breakpoints.push(Some(breakpoint));
            } else {
                breakpoints.push(None);
            }
        }

        if was_running {
            self.resume_core()?;
        }

        Ok(breakpoints)
    }

    fn enable_breakpoints(&mut self, state: bool) -> Result<(), Error> {
        const TSELECT: u16 = 0x7a0;
        const TDATA1: u16 = 0x7a1;

        // Loop through all triggers, and enable/disable them.
        for bp_unit_index in 0..self.available_breakpoint_units()? as usize {
            // Select the trigger.
            self.interface.write_csr(TSELECT, bp_unit_index as u64)?;
            // Read the trigger "configuration" data.
            let tdata_raw = self.interface.read_csr(TDATA1)?;
            let (trigger_type, ctrl_low32) = X::unpack_tdata1(tdata_raw);
            let mut tdata_value = Mcontrol(ctrl_low32);

            // Only modify the trigger if it is for an execution debug action
            // in all modes (probe-rs enabled it) or no modes (we previously
            // disabled it). Accept both type 2 (mcontrol) and type 6 (mcontrol6).
            if (trigger_type == 2 || trigger_type == 6)
                && tdata_value.action() == 1
                && tdata_value.match_() == 0
                && tdata_value.execute()
                && ((tdata_value.m() && tdata_value.u()) || (!tdata_value.m() && !tdata_value.u()))
            {
                tracing::debug!(
                    "Will modify breakpoint enabled={} for {}: {:?}",
                    state,
                    bp_unit_index,
                    tdata_value
                );
                tdata_value.set_m(state);
                tdata_value.set_u(state);
                self.interface
                    .write_csr(TDATA1, X::repack_tdata1(tdata_raw, tdata_value.0))?;
            }
        }

        self.state.hw_breakpoints_enabled = state;
        Ok(())
    }

    fn set_hw_breakpoint(&mut self, unit_index: usize, addr: u64) -> Result<(), Error> {
        RiscvCore::set_hw_breakpoint(self, unit_index, addr)
    }

    fn clear_hw_breakpoint(&mut self, unit_index: usize) -> Result<(), Error> {
        RiscvCore::clear_hw_breakpoint(self, unit_index)
    }

    fn hw_breakpoints_enabled(&self) -> bool {
        self.state.hw_breakpoints_enabled
    }

    fn reset_catch_set(&mut self) -> Result<(), Error> {
        self.sequence.reset_catch_set(&mut self.interface)?;
        Ok(())
    }

    fn reset_catch_clear(&mut self) -> Result<(), Error> {
        self.sequence.reset_catch_clear(&mut self.interface)?;
        Ok(())
    }

    fn debug_core_stop(&mut self) -> Result<(), Error> {
        self.interface.disable_debug_module()?;
        Ok(())
    }
}

impl<X: XlenMode> CoreMemoryInterface for RiscvCore<'_, X> {
    type ErrorType = Error;

    fn memory(&self) -> &dyn MemoryInterface<Self::ErrorType> {
        &self.interface
    }

    fn memory_mut(&mut self) -> &mut dyn MemoryInterface<Self::ErrorType> {
        &mut self.interface
    }
}

#[derive(Debug)]
/// The state that the RISC-V architecture code caches about a core between attaches.
pub struct RiscvCoreState {
    /// A flag to remember whether we want to use hw_breakpoints during stepping of the core.
    hw_breakpoints_enabled: bool,

    hw_breakpoints: Option<u32>,

    /// Whether the PC was written since we last halted. Used to avoid incrementing the PC on
    /// resume.
    pc_written: bool,

    /// The semihosting command that was decoded at the current program counter
    semihosting_command: Option<SemihostingCommand>,

    /// The instruction set from `misa`, or `None` if `misa` was not read yet.
    instruction_set: Option<InstructionSet>,
}

impl RiscvCoreState {
    pub(crate) fn new() -> Self {
        Self {
            hw_breakpoints_enabled: false,
            hw_breakpoints: None,
            pc_written: false,
            semihosting_command: None,
            instruction_set: None,
        }
    }

    /// Returns the instruction set of the core. Reads `misa` only until a read succeeds.
    fn instruction_set<X: XlenMode>(
        &mut self,
        interface: &mut RiscvCommunicationInterface,
    ) -> Result<InstructionSet, RiscvError> {
        if let Some(instruction_set) = self.instruction_set {
            return Ok(instruction_set);
        }

        let misa_val = interface.read_csr(Misa::get_mmio_address() as u16)?;
        let isa_extensions = (misa_val & 0x3ff_ffff) as u32;
        // FPU presence from the F, D, or Q extensions
        let fp_mask = (1 << 3) | (1 << 5) | (1 << 16);
        let instruction_set = InstructionSet::Riscv {
            xlen: X::XLEN,
            c: isa_extensions & (1 << 2) != 0,
            f: isa_extensions & fp_mask != 0,
            e: isa_extensions & (1 << 4) != 0,
        };
        self.instruction_set = Some(instruction_set);

        Ok(instruction_set)
    }
}

memory_mapped_bitfield_register! {
    /// `dmcontrol` register, located at address 0x10
    pub struct Dmcontrol(pub u32);
    0x10, "dmcontrol",
    impl From;

    /// Requests the currently selected harts to halt.
    pub _, set_haltreq: 31;

    /// Requests the currently selected harts to resume.
    pub _, set_resumereq: 30;

    /// Requests the currently selected harts to reset. Optional.
    pub hartreset, set_hartreset: 29;

    /// Writing 1 clears the `havereset` flag of selected harts.
    pub _, set_ackhavereset: 28;

    /// Clears the `unavail` state for any selected harts that are currently
    /// available. When `stickyunavail` is 1 in `dmstatus`, a hart's `unavail`
    /// bit will not clear on its own; this bit must be written 1 to clear it.
    /// Optional (spec 1.0).
    pub _, set_ackunavail: 27;

    /// Selects the definition of currently selected harts. If 1, multiple harts may be selected.
    pub hasel, set_hasel: 26;

    /// The lower 10 bits of the currently selected harts.
    pub hartsello, set_hartsello: 25, 16;

    /// The upper 10 bits of the currently selected harts.
    pub hartselhi, set_hartselhi: 15, 6;

    /// Writes the halt-on-reset request bit for all currently selected hart. Optional.
    pub _, set_resethaltreq: 3;

    /// Clears the halt-on-reset request bit for all currently selected harts. Optional.
    pub _, set_clrresethaltreq: 2;

    /// Sets the `keepalive` hint for all currently selected harts. When set,
    /// hardware should attempt to keep the hart powered and available for the
    /// debugger (e.g. prevent entry into a low-power state). Optional (spec 1.0).
    pub _, set_setkeepalive: 5;

    /// Clears the `keepalive` hint for all currently selected harts. Optional
    /// (spec 1.0).
    pub _, set_clrkeepalive: 4;

    /// This bit controls the reset signal from the DM to the rest of the system.
    pub ndmreset, set_ndmreset: 1;

    /// Reset signal for the debug module.
    pub dmactive, set_dmactive: 0;
}

impl Dmcontrol {
    /// Currently selected harts
    ///
    /// Combination of the `hartselhi` and `hartsello` registers.
    pub fn hartsel(&self) -> u32 {
        (self.hartselhi() << 10) | self.hartsello()
    }

    /// Set the currently selected harts
    ///
    /// This sets the `hartselhi` and `hartsello` registers.
    /// This is a 20 bit register, larger values will be truncated.
    pub fn set_hartsel(&mut self, value: u32) {
        self.set_hartsello(value & 0x3ff);
        self.set_hartselhi((value >> 10) & 0x3ff);
    }
}

memory_mapped_bitfield_register! {
    /// Readonly `dmstatus` register.
    ///
    /// Located at address 0x11
    pub struct Dmstatus(pub u32);
    0x11, "dmstatus",
    impl From;

    /// 1 when the Debug Module is in the process of performing an ndmreset.
    /// Reads as 1 whenever `ndmreset` in `dmcontrol` is 1. Optional; hardwired
    /// to 0 on implementations that do not support this field (spec 1.0).
    pub ndmresetpending, _: 24;

    /// When 1, the `allunavail` and `anyunavail` fields become sticky: once set
    /// they remain set until explicitly cleared via `ackunavail` in `dmcontrol`.
    /// Optional; hardwired to 0 on implementations that do not support this
    /// field (spec 1.0).
    pub stickyunavail, _: 23;

    /// If 1, then there is an implicit ebreak instruction
    /// at the non-existent word immediately after the
    /// Program Buffer. This saves the debugger from
    /// having to write the ebreak itself, and allows the
    /// Program Buffer to be one word smaller.
    /// This must be 1 when progbufsize is 1.
    pub impebreak, _: 22;

    /// This field is 1 when all currently selected harts
    /// have been reset and reset has not been acknowledged for any of them.
    pub allhavereset, _: 19;

    /// This field is 1 when at least one currently selected hart
    /// has been reset and reset has not been acknowledged for any of them.
    pub anyhavereset, _: 18;

    /// This field is 1 when all currently selected harts
    /// have acknowledged their last resume request.
    pub allresumeack, _: 17;

    /// This field is 1 when any currently selected hart
    /// has acknowledged its last resume request.
    pub anyresumeack, _: 16;

    /// This field is 1 when all currently selected harts do
    /// not exist in this platform.
    pub allnonexistent, _: 15;

    /// This field is 1 when any currently selected hart
    /// does not exist in this platform.
    pub anynonexistent, _: 14;

    /// This field is 1 when all currently selected harts are unavailable.
    pub allunavail, _: 13;

    /// This field is 1 when any currently selected hart is unavailable.
    pub anyunavail, _: 12;

    /// This field is 1 when all currently selected harts are running.
    pub allrunning, _: 11;

    /// This field is 1 when any currently selected hart is running.
    pub anyrunning, _: 10;

    /// This field is 1 when all currently selected harts are halted.
    pub allhalted, _: 9;

    /// This field is 1 when any currently selected hart is halted.
    pub anyhalted, _: 8;

    /// If 0, authentication is required before using the DM.
    pub authenticated, _: 7;

    /// If 0, the authentication module is ready to process the next read/write to `authdata`.
    pub authbusy, _: 6;

    /// 1 if this Debug Module supports halt-on-reset functionality controllable by the
    /// `setresethaltreq` and `clrresethaltreq` bits.
    pub hasresethaltreq, _: 5;

    /// 1 if `confstrptr0`–`confstrptr3` hold the address of the configuration string.
    pub confstrptrvalid, _: 4;

    /// Version of the debug module.
    pub version, _: 3, 0;
}

bitfield! {
    struct Dcsr(pub u32);
    impl Debug;

    /// Debug module version. Value 4 indicates spec 1.0; value 3 indicates 0.13.
    xdebugver, _: 31, 28;
    /// 1 causes ebreak in VS-mode to be redirected to Debug Mode (spec 1.0).
    ebreakvs, set_ebreakvs: 17;
    /// 1 causes ebreak in VU-mode to be redirected to Debug Mode (spec 1.0).
    ebreakvu, set_ebreakvu: 16;
    ebreakm, set_ebreakm: 15;
    ebreaks, set_ebreaks: 13;
    ebreaku, set_ebreaku: 12;
    stepie, set_stepie: 11;
    stopcount, set_stopcount: 10;
    stoptime, set_stoptime: 9;
    cause, set_cause: 8, 6;
    /// Virtualization mode (V) the hart was in when Debug Mode was entered.
    /// 0 on harts that do not support the hypervisor extension (spec 1.0).
    v, set_v: 5;
    mprven, set_mprven: 4;
    nmip, _: 3;
    step, set_step: 2;
    prv, set_prv: 1,0;
}

memory_mapped_bitfield_register! {
    /// Abstract Control and Status (see 3.12.6)
    pub struct Abstractcs(pub u32);
    0x16, "abstractcs",
    impl From;

    progbufsize, _: 28, 24;
    busy, _: 12;
    /// When 1, abstract commands execute with the hart's current privilege level
    /// and `mstatus.MPRV` setting instead of being forced to machine mode.
    /// Optional; hardwired to 0 if not implemented (spec 1.0).
    relaxedpriv, set_relaxedpriv: 11;
    cmderr, set_cmderr: 10, 8;
    datacount, _: 3, 0;
}

memory_mapped_bitfield_register! {
    /// Hart Info (see 3.12.3)
    pub struct Hartinfo(pub u32);
    0x12, "hartinfo",
    impl From;

    nscratch, _: 23, 20;
    dataaccess, _: 16;
    datasize, _: 15, 12;
    dataaddr, _: 11, 0;
}

memory_mapped_bitfield_register! { pub struct Data0(pub u32); 0x04, "data0", impl From; }
memory_mapped_bitfield_register! { pub struct Data1(pub u32); 0x05, "data1", impl From; }
memory_mapped_bitfield_register! { pub struct Data2(pub u32); 0x06, "data2", impl From; }
memory_mapped_bitfield_register! { pub struct Data3(pub u32); 0x07, "data3", impl From; }
memory_mapped_bitfield_register! { pub struct Data4(pub u32); 0x08, "data4", impl From; }
memory_mapped_bitfield_register! { pub struct Data5(pub u32); 0x09, "data5", impl From; }
memory_mapped_bitfield_register! { pub struct Data6(pub u32); 0x0A, "data6", impl From; }
memory_mapped_bitfield_register! { pub struct Data7(pub u32); 0x0B, "data7", impl From; }
memory_mapped_bitfield_register! { pub struct Data8(pub u32); 0x0C, "data8", impl From; }
memory_mapped_bitfield_register! { pub struct Data9(pub u32); 0x0D, "data9", impl From; }
memory_mapped_bitfield_register! { pub struct Data10(pub u32); 0x0E, "data10", impl From; }
memory_mapped_bitfield_register! { pub struct Data11(pub u32); 0x0f, "data11", impl From; }

memory_mapped_bitfield_register! { struct Command(pub u32); 0x17, "command", impl From; }

memory_mapped_bitfield_register! { pub struct Progbuf0(pub u32); 0x20, "progbuf0", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf1(pub u32); 0x21, "progbuf1", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf2(pub u32); 0x22, "progbuf2", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf3(pub u32); 0x23, "progbuf3", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf4(pub u32); 0x24, "progbuf4", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf5(pub u32); 0x25, "progbuf5", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf6(pub u32); 0x26, "progbuf6", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf7(pub u32); 0x27, "progbuf7", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf8(pub u32); 0x28, "progbuf8", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf9(pub u32); 0x29, "progbuf9", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf10(pub u32); 0x2A, "progbuf10", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf11(pub u32); 0x2B, "progbuf11", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf12(pub u32); 0x2C, "progbuf12", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf13(pub u32); 0x2D, "progbuf13", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf14(pub u32); 0x2E, "progbuf14", impl From; }
memory_mapped_bitfield_register! { pub struct Progbuf15(pub u32); 0x2F, "progbuf15", impl From; }

bitfield! {
    /// Trigger type 2 — legacy address/data match control (mcontrol).
    struct Mcontrol(pub u32);
    impl Debug;

    type_, set_type: 31, 28;
    dmode, set_dmode: 27;
    maskmax, _: 26, 21;
    hit, set_hit: 20;
    select, set_select: 19;
    timing, set_timing: 18;
    sizelo, set_sizelo: 17, 16;
    action, set_action: 15, 12;
    chain, set_chain: 11;
    match_, set_match: 10, 7;
    m, set_m: 6;
    s, set_s: 4;
    u, set_u: 3;
    execute, set_execute: 2;
    store, set_store: 1;
    load, set_load: 0;
}

bitfield! {
    /// Trigger type 6 — new address/data match control (mcontrol6, spec 1.0).
    ///
    /// Low bits 0–15 are position-compatible with `Mcontrol`. Differences start
    /// at bit 16: a unified 4-bit `size` field replaces the split `sizelo`/`sizehi`
    /// of the legacy type, and new `hit0`, `vu`, `vs`, and `hit1` bits are added.
    struct Mcontrol6(pub u32);
    impl Debug;

    type_, set_type: 31, 28;
    dmode, set_dmode: 27;
    /// MSB of the 2-bit `{hit1, hit0}` field. Hardware sets this on a trigger
    /// fire; the debugger should write 0 to clear after observing it.
    hit1, set_hit1: 25;
    /// When 1, the trigger is active in VS-mode (hypervisor guest supervisor).
    vs, set_vs: 24;
    /// When 1, the trigger is active in VU-mode (hypervisor guest user).
    vu, set_vu: 23;
    /// LSB of the 2-bit `{hit1, hit0}` field.
    hit0, set_hit0: 22;
    select, set_select: 21;
    /// Unified size field (4 bits). Replaces the `sizelo`/`sizehi` split of
    /// `mcontrol`. Values match those of `sizelo` from the legacy trigger.
    size, set_size: 19, 16;
    action, set_action: 15, 12;
    chain, set_chain: 11;
    match_, set_match: 10, 7;
    m, set_m: 6;
    s, set_s: 4;
    u, set_u: 3;
    execute, set_execute: 2;
    store, set_store: 1;
    load, set_load: 0;
}

memory_mapped_bitfield_register! {
    /// Isa and Extensions (see RISC-V Privileged Spec, 3.1.1)
    pub struct Misa(pub u32);
    0x301, "misa",
    impl From;

    /// Machine XLEN
    mxl, _: 31, 30;
    /// Standard RISC-V extensions
    extensions, _: 25, 0;
}
