//! Register types and the core interface for armv7-a and armv7-r

use super::{
    BAS_LOWER_HALFWORD, BAS_WORD, CortexARState, breakpoint_offset, byte_address_select,
    instructions::aarch32::{
        build_ldc, build_mcr, build_mov, build_mrc, build_mrs, build_mrs_spsr, build_msr,
        build_stc, build_vmov, build_vmrs, build_vmsr,
    },
    is_next_to_breakpoint,
    registers::{
        aarch32::{
            AARCH32_CORE_REGISTERS, AARCH32_WITH_FP_16_CORE_REGISTERS,
            AARCH32_WITH_FP_32_CORE_REGISTERS,
        },
        cortex_m::{FP, PC, RA, SP, XPSR},
    },
    thumb_byte_address_select, thumb_pc,
};
use crate::architecture::arm::ArmCoreInterface;
use crate::core::{CommonCoreState, CoreDriver};
use crate::{
    Architecture, CoreInformation, CoreRegister, CoreStatus, CoreType, Endian, HaltReason,
    InstructionSet, MemoryInterface,
    architecture::arm::{
        ArmError, DapAccess, FullyQualifiedApAddress,
        ap::{ApRegister, BD0, BD1, BD2, BD3, TAR, TAR2},
        core::armv7ar_debug_regs::*,
        memory::ArmMemoryInterface,
        sequences::ArmDebugSequence,
    },
    core::{
        BreakpointCause, CoreRegisters, MemoryMappedRegister, RegisterId, RegisterValue,
        VectorCatchCondition, step_without_breakpoints,
    },
    error::Error,
    memory::{MemoryNotAlignedError, Operation, OperationKind, valid_32bit_address},
};
use std::{
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};
use zerocopy::{FromBytes, IntoBytes};

/// The maximum amount of time to wait for the core to respond
const OPERATION_TIMEOUT: Duration = Duration::from_millis(250);

/// Addresses for accessing debug registers when in banked mode
struct BankedAccess<'a> {
    /// Keep a reference to the `interface` to prevent anyone else
    /// from changing the TAR while we're doing banked operations.
    interface: &'a mut dyn DapAccess,
    ap: FullyQualifiedApAddress,
    dtrtx: u64,
    itr: u64,
    dscr: u64,
    dtrrx: u64,
}

impl<'a> BankedAccess<'a> {
    #[expect(dead_code)]
    fn set_dtrrx(&mut self, value: u32) -> Result<(), ArmError> {
        self.interface
            .write_raw_ap_register(&self.ap, self.dtrrx, value)
    }

    fn dscr(&mut self) -> Result<Dbgdscr, ArmError> {
        self.interface
            .read_raw_ap_register(&self.ap, self.dscr)
            .map(Dbgdscr::from)
    }

    fn set_dscr(&mut self, value: Dbgdscr) -> Result<(), ArmError> {
        self.interface
            .write_raw_ap_register(&self.ap, self.dscr, value.into())
    }

    /// Leave DCC Fast mode, then return DBGDSCR.
    ///
    /// Used when a batched exit fails.
    fn leave_fast_mode(&mut self) -> Result<Dbgdscr, ArmError> {
        let mut dscr = self.dscr()?;
        dscr.set_extdccmode(0);
        self.set_dscr(dscr)?;
        self.dscr()
    }

    /// Wait for the instruction to complete, then return DBGDSCR.
    fn exit_value(&mut self, mut dscr: Dbgdscr) -> Result<Dbgdscr, ArmError> {
        let start = Instant::now();
        while !dscr.instrcoml_l() {
            if start.elapsed() >= OPERATION_TIMEOUT {
                return Err(ArmError::Timeout);
            }
            dscr = self.dscr()?;
        }
        dscr.set_extdccmode(0);
        Ok(dscr)
    }

    /// Enter DCC Fast mode and run `instruction` for each word in `data`, returning
    /// DBGDSCR as a result. For more information, see
    /// ARM Architecture Reference Manual ARMv7-A and ARMv7-R edition
    /// section C8.2.2.
    ///
    /// In this mode, writing to the ITR register does not immediately
    /// trigger the instruction. Instead, it waits for a read from DTRTX
    /// (or a write to DTRRX). By placing an instruction with address-increment
    /// in the pipeline this way, a load or store can be retriggered
    /// repeatedly to quickly stream memory.
    ///
    /// Reads lag the loads by one operation so the last word is collected after
    /// leaving Fast mode. In case of failure, the error is returned after leaving
    /// Fast mode.
    fn read_in_fast_mode(
        &mut self,
        instruction: u32,
        data: &mut [u32],
    ) -> Result<Dbgdscr, ArmError> {
        if data.is_empty() {
            // Nothing to stream.
            return self.dscr();
        }
        let count = data.len();
        let mut fast = self.dscr()?;
        fast.set_extdccmode(2);

        let mut accesses = vec![
            (self.dscr, Some(u32::from(fast))),
            (self.itr, Some(instruction)),
        ];
        accesses.extend(std::iter::repeat_n((self.dtrtx, None), count));
        accesses.push((self.dscr, None));
        let mut streamed = vec![0; count + 1];
        if let Err(error) =
            self.interface
                .access_raw_ap_registers(&self.ap, &accesses, &mut streamed)
        {
            let _ = self.leave_fast_mode()?;
            return Err(error);
        }
        // The first word read was left over from before the first load.
        data[..count - 1].copy_from_slice(&streamed[1..count]);
        let non_blocking = match self.exit_value(Dbgdscr(streamed[count])) {
            Ok(val) => val,
            Err(error) => {
                let _ = self.leave_fast_mode()?;
                return Err(error);
            }
        };

        let mut tail = [0; 2];
        let leave = [
            (self.dscr, Some(u32::from(non_blocking))),
            (self.dtrtx, None),
            (self.dscr, None),
        ];
        match self
            .interface
            .access_raw_ap_registers(&self.ap, &leave, &mut tail)
        {
            Ok(()) => {
                data[count - 1] = tail[0];
                Ok(Dbgdscr(tail[1]))
            }
            Err(error) => {
                let _ = self.leave_fast_mode()?;
                Err(error)
            }
        }
    }

    /// Enter DCC Fast mode and run `instruction` for every word of `data`, returning
    /// `DBGDSCR` as a result. See [`Self::read_in_fast_mode`] for more information.
    fn write_in_fast_mode(&mut self, instruction: u32, data: &[u32]) -> Result<Dbgdscr, ArmError> {
        let mut fast = self.dscr()?;
        fast.set_extdccmode(2);

        let mut accesses = vec![
            (self.dscr, Some(u32::from(fast))),
            (self.itr, Some(instruction)),
        ];
        accesses.extend(data.iter().map(|&word| (self.dtrrx, Some(word))));
        accesses.push((self.dscr, None));
        let mut dscr = [0];
        if let Err(error) = self
            .interface
            .access_raw_ap_registers(&self.ap, &accesses, &mut dscr)
        {
            self.leave_fast_mode()?;
            return Err(error);
        }
        let non_blocking = self.exit_value(Dbgdscr(dscr[0]))?;

        let leave = [
            (self.dscr, Some(u32::from(non_blocking))),
            (self.dscr, None),
        ];
        match self
            .interface
            .access_raw_ap_registers(&self.ap, &leave, &mut dscr)
        {
            Ok(()) => Ok(Dbgdscr(dscr[0])),
            Err(error) => {
                self.leave_fast_mode()?;
                Err(error)
            }
        }
    }
}

/// Errors for the ARMv7-A state machine
#[derive(thiserror::Error, Debug)]
pub enum Armv7arError {
    /// Invalid register number
    #[error("Register number {0} is not valid for ARMv7-A")]
    InvalidRegisterNumber(u16),

    /// Not halted
    #[error("Core is running but operation requires it to be halted")]
    NotHalted,

    /// Data Abort occurred
    #[error("A data abort occurred")]
    DataAbort,
}

/// Interface for interacting with an ARMv7-A/R core
pub struct Armv7ar<'probe> {
    memory: Box<dyn ArmMemoryInterface + 'probe>,

    state: &'probe mut CortexARState,

    /// The state of the core that is the same for every architecture.
    common: &'probe mut CommonCoreState,

    base_address: u64,

    sequence: Arc<dyn ArmDebugSequence>,

    num_breakpoints: Option<u32>,

    itr_enabled: bool,

    endianness: Option<Endian>,

    core_type: CoreType,
}

impl<'probe> Armv7ar<'probe> {
    pub(crate) fn new(
        mut memory: Box<dyn ArmMemoryInterface + 'probe>,
        state: &'probe mut CortexARState,
        common: &'probe mut CommonCoreState,
        base_address: u64,
        sequence: Arc<dyn ArmDebugSequence>,
        core_type: CoreType,
    ) -> Result<Self, Error> {
        if !state.initialized() {
            // determine current state
            let address = Dbgdscr::get_mmio_address_from_base(base_address)?;
            let dbgdscr = Dbgdscr(memory.read_word_32(address)?);

            tracing::debug!("State when connecting: {:x?}", dbgdscr);

            let core_state = if dbgdscr.halted() {
                let reason = dbgdscr.halt_reason();

                tracing::debug!("Core was halted when connecting, reason: {:?}", reason);

                CoreStatus::Halted(reason)
            } else {
                CoreStatus::Running
            };

            common.set_status(core_state);

            // DBGVCR persists across sessions. U is shared by HardFault and HLT, count it as HLT.
            let address = Dbgvcr::get_mmio_address_from_base(base_address)?;
            let dbgvcr = Dbgvcr(memory.read_word_32(address)?);
            state.catch_hardfault = dbgvcr.sp() || dbgvcr.sd();
            state.catch_hlt = dbgvcr.su();
        }

        let mut core = Self {
            memory,
            state,
            common,
            base_address,
            sequence,
            num_breakpoints: None,
            itr_enabled: false,
            endianness: None,
            core_type,
        };

        if !core.state.initialized() {
            core.reset_register_cache();
            core.read_fp_reg_count()?;
            core.state.initialize();
        }

        Ok(core)
    }

    fn read_fp_reg_count(&mut self) -> Result<(), Error> {
        if self.state.fp_reg_count == 0 && matches!(self.common.status, CoreStatus::Halted(_)) {
            self.prepare_r0_for_clobber()?;

            // Check CP10/CP11 in CPACR which indicate whether the FPU is enabled;
            // if it's disabled (both 0) then don't try to read MVFR0 as it would fault.
            let instruction = build_mrc(15, 0, 0, 1, 0, 2);
            self.execute_instruction(instruction)?;
            let instruction = build_mcr(14, 0, 0, 0, 5, 0);
            let cpacr = Cpacr(self.execute_instruction_with_result(instruction)?);
            if cpacr.cp(10) == 0 || cpacr.cp(11) == 0 {
                return Ok(());
            }

            // VMRS r0, MVFR0
            let instruction = build_vmrs(0, 0b0111);
            self.execute_instruction(instruction)?;

            // Read from r0
            let instruction = build_mcr(14, 0, 0, 0, 5, 0);
            let vmrs = self.execute_instruction_with_result(instruction)?;

            self.state.fp_reg_count = match vmrs & 0b111 {
                0b001 => 16,
                0b010 => 32,
                _ => 0,
            };
        }

        Ok(())
    }

    /// Execute an instruction
    fn execute_instruction(&mut self, instruction: u32) -> Result<Dbgdscr, ArmError> {
        if !self.common.status.is_halted() {
            return Err(ArmError::CoreNotHalted);
        }

        // Enable ITR if needed
        if !self.itr_enabled {
            let address = Dbgdscr::get_mmio_address_from_base(self.base_address)?;
            let mut dbgdscr = Dbgdscr(self.memory.read_word_32(address)?);
            dbgdscr.set_itren(true);

            self.memory.write_word_32(address, dbgdscr.into())?;

            self.itr_enabled = true;
        }

        execute_instruction(&mut *self.memory, self.base_address, instruction)
    }

    /// Execute an instruction on the CPU and return the result
    fn execute_instruction_with_result(&mut self, instruction: u32) -> Result<u32, Error> {
        // Run instruction
        let mut dbgdscr = self.execute_instruction(instruction)?;

        // Wait for TXfull
        let start = Instant::now();
        while !dbgdscr.txfull_l() {
            let address = Dbgdscr::get_mmio_address_from_base(self.base_address)?;
            dbgdscr = Dbgdscr(self.memory.read_word_32(address)?);
            // Check if we had any aborts, if so clear them and fail
            check_and_clear_data_abort(&mut *self.memory, self.base_address, dbgdscr)?;
            if start.elapsed() >= OPERATION_TIMEOUT {
                return Err(Error::Timeout);
            }
        }

        // Read result
        let address = Dbgdtrtx::get_mmio_address_from_base(self.base_address)?;
        let result = self.memory.read_word_32(address)?;

        Ok(result)
    }

    fn execute_instruction_with_input(
        &mut self,
        instruction: u32,
        value: u32,
    ) -> Result<(), Error> {
        // Move `value`, and see whether the core has it
        let address = Dbgdtrrx::get_mmio_address_from_base(self.base_address)?;
        let mut dbgdscr =
            write_then_read_dbgdscr(&mut *self.memory, self.base_address, address, value)?;

        // Wait for RXfull
        let address = Dbgdscr::get_mmio_address_from_base(self.base_address)?;
        let start = Instant::now();
        while !dbgdscr.rxfull_l() {
            dbgdscr = Dbgdscr(self.memory.read_word_32(address)?);
            // Check if we had any aborts, if so clear them and fail
            check_and_clear_data_abort(&mut *self.memory, self.base_address, dbgdscr)?;
            if start.elapsed() >= OPERATION_TIMEOUT {
                return Err(Error::Timeout);
            }
        }

        // Run instruction
        self.execute_instruction(instruction)?;

        Ok(())
    }

    fn reset_register_cache(&mut self) {
        self.state.stepped_thumb_address = None;
        self.common.registers.discard();
    }

    /// Saves the registers that a write-back overwrites, and returns the order to write the
    /// registers in.
    fn prepare_writeback(&mut self) -> Result<impl Iterator<Item = u16> + use<>, Error> {
        // A CPSR write leaves the restart address undefined until the PC is written.
        if self.common.registers.is_dirty(XPSR.id()) {
            self.prepare_for_clobber(PC.id().0)?;
        }

        let is_dirty = |reg: u16| self.common.registers.is_dirty(RegisterId(reg));
        let through_r0 = (15..=50).any(is_dirty);
        let through_r1 = (17..=48).any(is_dirty);
        if through_r0 {
            self.prepare_for_clobber(0)?;
        }
        if through_r1 {
            self.prepare_for_clobber(1)?;
        }

        // The floating point registers are only accessible while FPEXC.EN is set.
        let enables_fpu = match self.common.registers.known(RegisterId(50)) {
            Some(RegisterValue::U32(fpexc)) => fpexc & (1 << 30) != 0,
            _ => false,
        };
        let (fpexc_first, fpexc_last) = if enables_fpu {
            (Some(50), None)
        } else {
            (None, Some(50))
        };

        // The other registers are written through r0 and r1, so r0-r14 come last.
        let order = fpexc_first
            .into_iter()
            .chain(17..=49)
            .chain(fpexc_last)
            .chain([16, 15])
            .chain(0..=14);
        Ok(order)
    }

    /// Makes the breakpoints on the word at the program counter match a single halfword, if the
    /// core is in Thumb state.
    ///
    /// Without this, a breakpoint on the lower halfword also halts the core on the upper one, and
    /// the core can not leave the upper one.
    fn narrow_breakpoints_at_pc(&mut self) -> Result<bool, Error> {
        let Some(pc) = thumb_pc(self)? else {
            return Ok(false);
        };
        let mut narrowed = false;

        for bp_unit_index in 0..self.available_breakpoint_units()? {
            let offset = u64::from(bp_unit_index) * size_of::<u32>() as u64;
            let bp_control_addr = Dbgbcr::get_mmio_address_from_base(self.base_address)? + offset;
            let mut bp_control = Dbgbcr(self.memory.read_word_32(bp_control_addr)?);
            let is_word_breakpoint =
                bp_control.e() && bp_control.bt() == 0 && bp_control.bas() == BAS_WORD;
            if !is_word_breakpoint {
                continue;
            }

            let bp_value_addr = Dbgbvr::get_mmio_address_from_base(self.base_address)? + offset;
            if self.memory.read_word_32(bp_value_addr)? == pc & !0b11 {
                bp_control.set_bas(BAS_LOWER_HALFWORD);
                self.memory
                    .write_word_32(bp_control_addr, bp_control.into())?;
                narrowed = true;
            }
        }
        Ok(narrowed)
    }

    /// Moves r0 to CPSR.
    fn write_cpsr_from_r0(&mut self) -> Result<(), Error> {
        // msr cpsr_fsxc, r0
        self.execute_instruction(build_msr(0))?;

        // CP15ISB. The core must synchronize after a CPSR write before it uses the new
        // instruction set state or leaves Debug state (DDI 0406C.d C5.3.1).
        self.execute_instruction(build_mcr(15, 0, 0, 7, 5, 4))?;
        Ok(())
    }

    /// Writes the address that the core restarts from. This overwrites r0.
    fn write_pc(&mut self, mut pc: u32) -> Result<(), Error> {
        if let InstructionSet::Thumb2 = self.instruction_set()? {
            // In Debug state, a PC write in Thumb state needs bit 0 set (DDI 0406C.d Table C5-2).
            pc |= 1;
        }

        // Move pc to r0
        self.set_r0(pc)?;

        // Use `mov pc, r0` rather than `bx r0` because the `bx` instruction is
        // `UNPREDICTABLE` in the debug state (ARM Architecture Reference Manual,
        // ARMv7-A and ARMv7-R edition, C5.3: "Executing instructions in Debug state").
        self.execute_instruction(build_mov(15, 0))?;
        Ok(())
    }

    /// Sync any updated registers back to the core
    fn writeback_registers(&mut self) -> Result<(), Error> {
        let writeback_iter = self.prepare_writeback()?;

        for i in writeback_iter {
            let register = RegisterId(i);
            if self.common.registers.is_dirty(register)
                && let Some(val) = self.common.registers.known(register)
            {
                match i {
                    0..=14 => {
                        let instruction = build_mrc(14, 0, i, 0, 5, 0);

                        self.execute_instruction_with_input(instruction, val.try_into()?)?;
                    }
                    15 => self.write_pc(val.try_into()?)?,
                    16 => {
                        self.set_r0(val.try_into()?)?;
                        self.write_cpsr_from_r0()?;
                    }
                    17..=48 => {
                        // Move value to r0, r1
                        let value: u64 = val.try_into()?;
                        let low_word = value as u32;
                        let high_word = (value >> 32) as u32;

                        let instruction = build_mrc(14, 0, 0, 0, 5, 0);
                        self.execute_instruction_with_input(instruction, low_word)?;

                        let instruction = build_mrc(14, 0, 1, 0, 5, 0);
                        self.execute_instruction_with_input(instruction, high_word)?;

                        // VMOV
                        let instruction = build_vmov(0, 0, 1, i - 17);
                        self.execute_instruction(instruction)?;
                    }
                    49 | 50 => {
                        self.set_r0(val.try_into()?)?;

                        // VMSR FPSCR, r0 or VMSR FPEXC, r0
                        let control = if i == 49 { 0b0001 } else { 0b1000 };
                        self.execute_instruction(build_vmsr(0, control))?;
                    }
                    _ => {
                        panic!("Logic missing for writeback of register {i}");
                    }
                }
            }
        }

        self.reset_register_cache();

        Ok(())
    }

    /// Save r0 if needed before it gets clobbered by instruction execution
    fn prepare_r0_for_clobber(&mut self) -> Result<(), Error> {
        self.prepare_for_clobber(0)
    }

    /// Save `r<n>` if needed before it gets clobbered by instruction execution
    fn prepare_for_clobber(&mut self, reg: u16) -> Result<(), Error> {
        let register = RegisterId(reg);
        self.read_core_reg(register)?;
        self.common.registers.mark_dirty(register);

        Ok(())
    }

    /// Reads the PC of the halted core. CPSR must not have been written since the halt.
    fn read_pc(&mut self) -> Result<u32, Error> {
        // PC, must access via r0
        self.prepare_r0_for_clobber()?;

        // The offset added to the preferred return address depends on
        // the instruction set state at Debug state entry: 8 in ARM
        // state, 4 in Thumb/ThumbEE state (DDI 0406C.b Table C5-1).
        let offset = match self.instruction_set()? {
            InstructionSet::Thumb2 => 4,
            _ => 8,
        };

        // MOV r0, PC
        let instruction = build_mov(0, 15);
        self.execute_instruction(instruction)?;

        // Read from r0
        let instruction = build_mcr(14, 0, 0, 0, 5, 0);
        let pra_plus_offset = self.execute_instruction_with_result(instruction)?;

        Ok(pra_plus_offset.wrapping_sub(offset))
    }

    fn set_r0(&mut self, value: u32) -> Result<(), Error> {
        let instruction = build_mrc(14, 0, 0, 0, 5, 0);

        self.execute_instruction_with_input(instruction, value)
    }

    fn set_core_status(&mut self, new_status: CoreStatus) {
        super::update_core_status(&mut self.memory, self.common, new_status);
    }

    fn set_vector_catch(
        &mut self,
        condition: VectorCatchCondition,
        enable: bool,
    ) -> Result<(), Error> {
        let address = Dbgvcr::get_mmio_address_from_base(self.base_address)?;
        let mut dbgvcr = Dbgvcr(self.memory.read_word_32(address)?);

        match condition {
            VectorCatchCondition::CoreReset => dbgvcr.set_r(enable),
            VectorCatchCondition::Svc => dbgvcr.set_ss(enable),
            // Undefined Instruction, Prefetch Abort and Data Abort.
            VectorCatchCondition::HardFault => {
                self.state.catch_hardfault = enable;
                dbgvcr.set_sp(enable);
                dbgvcr.set_sd(enable);
            }
            VectorCatchCondition::Hlt => self.state.catch_hlt = enable,
            VectorCatchCondition::SecureFault | VectorCatchCondition::All => {
                return Err(Error::NotImplemented(
                    "vector catch condition SecureFault/All",
                ));
            }
        }
        if matches!(
            condition,
            VectorCatchCondition::HardFault | VectorCatchCondition::Hlt
        ) {
            dbgvcr.set_su(self.state.catch_hardfault || self.state.catch_hlt);
        }

        self.memory.write_word_32(address, dbgvcr.into())?;
        Ok(())
    }

    /// Whether the core halted on the Undefined Instruction vector catch, which only HLT
    /// semihosting asked for. Call it after [`is_semihosting_call`] found no semihosting call.
    fn undef_left_to_application(&mut self) -> Result<bool, Error> {
        if !self.state.catch_hlt || self.state.catch_hardfault {
            return Ok(false);
        }
        let pc: u32 = self.read_core_reg(self.program_counter().id)?.try_into()?;
        Ok(pc & VECTOR_TABLE_MASK == UNDEF_VECTOR_OFFSET)
    }

    /// Resumes a core halted by the Undefined Instruction vector catch into the exception handler.
    fn resume_into_undef_handler(&mut self) -> Result<(), Error> {
        let address = Dbgvcr::get_mmio_address_from_base(self.base_address)?;
        let dbgvcr = Dbgvcr(self.memory.read_word_32(address)?);

        // The catch and a breakpoint may match the vector address, so step over the vector with
        // them disabled.
        let mut stepping = dbgvcr;
        stepping.set_su(false);
        self.memory.write_word_32(address, stepping.into())?;
        let stepped = step_without_breakpoints(self);
        self.memory.write_word_32(address, dbgvcr.into())?;
        stepped?;

        self.resume()
    }

    /// Reads the core status. Unlike [`CoreDriver::status`], it never resumes the core.
    fn update_status(&mut self) -> Result<CoreStatus, Error> {
        let address = Dbgdscr::get_mmio_address_from_base(self.base_address)?;
        let dbgdscr = Dbgdscr(self.memory.read_word_32(address)?);

        if dbgdscr.halted() {
            let mut reason = dbgdscr.halt_reason();

            // Set the status so semihosting decoding can read registers
            self.set_core_status(CoreStatus::Halted(reason));

            self.read_fp_reg_count()?;

            // Check for semihosting on SVC & HLT (UNDEF) vector catch
            if let HaltReason::Exception = reason {
                let lr: u32 = self.read_core_reg(RegisterId(14))?.try_into()?;
                let catch_hlt = self.state.catch_hlt;

                if !self.state.at_semihosting_call {
                    self.state.at_semihosting_call = is_semihosting_call(self, lr, catch_hlt)?;
                }
                if self.state.at_semihosting_call {
                    reason = HaltReason::Breakpoint(BreakpointCause::Software);
                    self.set_core_status(CoreStatus::Halted(reason));
                }
            }

            return Ok(CoreStatus::Halted(reason));
        }
        // Core is neither halted nor sleeping, so we assume it is running.
        if self.common.status.is_halted() {
            tracing::warn!("Core is running, but we expected it to be halted");
        }

        // The core can leave the halt without the debugger, for example through a reset.
        self.state.at_semihosting_call = false;
        self.reset_register_cache();
        self.set_core_status(CoreStatus::Running);

        Ok(CoreStatus::Running)
    }

    pub(crate) fn halted_access<R>(
        &mut self,
        op: impl FnOnce(&mut Self) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let was_running = !(self.common.status.is_halted() || self.update_status()?.is_halted());

        if was_running {
            self.halt(Duration::from_millis(100))?;
        }

        let result = op(self);

        if was_running {
            self.resume()?
        }

        result
    }

    /// For greater performance, place DBGDTRTX, DBGDTRRX, DBGITR, and DBGDCSR
    /// into the banked register window. This will allow us to directly access
    /// these four values.
    fn banked_access(&mut self) -> Result<BankedAccess<'_>, Error> {
        let address = Dbgdtrrx::get_mmio_address_from_base(self.base_address)?;
        let ap = self.memory.fully_qualified_address();
        let is_64_bit = self.is_64_bit();
        let interface = self.memory.get_arm_debug_interface()?;

        if is_64_bit {
            interface.write_raw_ap_register(&ap, TAR2::ADDRESS, (address >> 32) as u32)?;
        }
        interface.write_raw_ap_register(&ap, TAR::ADDRESS, address as u32)?;

        Ok(BankedAccess {
            interface,
            ap,
            dtrrx: BD0::ADDRESS,
            itr: BD1::ADDRESS,
            dscr: BD2::ADDRESS,
            dtrtx: BD3::ADDRESS,
        })
    }
}

// These helper functions allow access to the ARMv7-A/R core from Sequences.
// They are also used by the `CoreDriver` to avoid code duplication.

/// Request the core to halt. Does not wait for the core to halt.
pub(crate) fn request_halt(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
) -> Result<(), ArmError> {
    let address = Dbgdrcr::get_mmio_address_from_base(base_address)?;
    let mut value = Dbgdrcr(0);
    value.set_hrq(true);

    memory.write_word_32(address, value.into())?;
    Ok(())
}

/// Start the core running. This does not flush any state.
pub(crate) fn run(memory: &mut dyn ArmMemoryInterface, base_address: u64) -> Result<(), ArmError> {
    let address = Dbgdrcr::get_mmio_address_from_base(base_address)?;
    let mut value = Dbgdrcr(0);
    value.set_rrq(true);

    memory.write_word_32(address, value.into())?;

    // Wait for ack
    let address = Dbgdscr::get_mmio_address_from_base(base_address)?;

    let start = Instant::now();
    loop {
        let dbgdscr = Dbgdscr(memory.read_word_32(address)?);
        if dbgdscr.restarted() {
            return Ok(());
        }
        if start.elapsed() > OPERATION_TIMEOUT {
            return Err(ArmError::Timeout);
        }
    }
}

/// Wait for the core to be halted. If the core does not halt, then
/// this will return `ArmError::Timeout`.
pub(crate) fn wait_for_core_halted(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    timeout: Duration,
) -> Result<(), ArmError> {
    // Wait until halted state is active again.
    let start = Instant::now();

    while !core_halted(memory, base_address)? {
        if start.elapsed() >= timeout {
            return Err(ArmError::Timeout);
        }
        // Wait a bit before polling again.
        std::thread::sleep(Duration::from_millis(1));
    }

    Ok(())
}

/// Return whether or not the core is halted.
pub(crate) fn core_halted(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
) -> Result<bool, ArmError> {
    let address = Dbgdscr::get_mmio_address_from_base(base_address)?;
    let dbgdscr = Dbgdscr(memory.read_word_32(address)?);

    Ok(dbgdscr.halted())
}

/// Set and enable a specific breakpoint. If the breakpoint is in use, it
/// will be cleared.
pub(crate) fn set_hw_breakpoint(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    bp_unit_index: usize,
    addr: u32,
) -> Result<(), ArmError> {
    write_hw_breakpoint(
        memory,
        base_address,
        bp_unit_index,
        addr,
        byte_address_select(addr),
    )
}

/// Sets and enables a breakpoint that matches the selected bytes of the word at `addr`.
fn write_hw_breakpoint(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    bp_unit_index: usize,
    addr: u32,
    byte_address_select: u32,
) -> Result<(), ArmError> {
    let bp_value_addr = Dbgbvr::get_mmio_address_from_base(base_address)?
        + (bp_unit_index * size_of::<u32>()) as u64;
    let bp_control_addr = Dbgbcr::get_mmio_address_from_base(base_address)?
        + (bp_unit_index * size_of::<u32>()) as u64;
    let mut bp_control = Dbgbcr(0);

    // Breakpoint type - address match
    bp_control.set_bt(0b0000);
    // Match on all modes
    bp_control.set_hmc(true);
    bp_control.set_pmc(0b11);
    bp_control.set_bas(byte_address_select);
    // Enable
    bp_control.set_e(true);

    memory.write_word_32(bp_value_addr, addr & !0b11)?;
    memory.write_word_32(bp_control_addr, bp_control.into())?;

    Ok(())
}

/// If a specified breakpoint is set, disable it and clear it.
pub(crate) fn clear_hw_breakpoint(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    bp_unit_index: usize,
) -> Result<(), ArmError> {
    let bp_value_addr = Dbgbvr::get_mmio_address_from_base(base_address)?
        + (bp_unit_index * size_of::<u32>()) as u64;
    let bp_control_addr = Dbgbcr::get_mmio_address_from_base(base_address)?
        + (bp_unit_index * size_of::<u32>()) as u64;

    memory.write_word_32(bp_value_addr, 0)?;
    memory.write_word_32(bp_control_addr, 0)?;
    Ok(())
}

/// Get a specific hardware breakpoint. If the breakpoint is not set, return `None`.
pub(crate) fn get_hw_breakpoint(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    bp_unit_index: usize,
) -> Result<Option<u32>, ArmError> {
    let bp_value_addr = Dbgbvr::get_mmio_address_from_base(base_address)?
        + (bp_unit_index * size_of::<u32>()) as u64;
    let bp_value = memory.read_word_32(bp_value_addr)?;

    let bp_control_addr = Dbgbcr::get_mmio_address_from_base(base_address)?
        + (bp_unit_index * size_of::<u32>()) as u64;
    let bp_control = Dbgbcr(memory.read_word_32(bp_control_addr)?);

    if !bp_control.e() {
        return Ok(None);
    }
    Ok(Some(bp_value + breakpoint_offset(bp_control.bas())))
}

fn check_and_clear_data_abort(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    dbgdscr: Dbgdscr,
) -> Result<(), ArmError> {
    // Check if we had any aborts, if so clear them and fail
    if dbgdscr.adabort_l() || dbgdscr.sdabort_l() || dbgdscr.und_l() {
        let address = Dbgdrcr::get_mmio_address_from_base(base_address)?;
        let mut dbgdrcr = Dbgdrcr(0);
        dbgdrcr.set_cse(true);

        memory.write_word_32(address, dbgdrcr.into())?;
        return Err(ArmError::Armv7ar(
            crate::architecture::arm::armv7ar::Armv7arError::DataAbort,
        ));
    }
    Ok(())
}

/// Write a debug register and read back DBGDSCR in one batched probe transaction.
fn write_then_read_dbgdscr(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    address: u64,
    value: u32,
) -> Result<Dbgdscr, ArmError> {
    let dbgdscr_address = Dbgdscr::get_mmio_address_from_base(base_address)?;
    let mut dbgdscr = 0;
    {
        let mut operations = [
            Operation::new(address, OperationKind::WriteWord32(value)),
            Operation::new(
                dbgdscr_address,
                OperationKind::Read32(std::slice::from_mut(&mut dbgdscr)),
            ),
        ];
        memory.execute_operations(&mut operations)?;
    }
    Ok(Dbgdscr(dbgdscr))
}

/// Execute a single instruction.
fn execute_instruction(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    instruction: u32,
) -> Result<Dbgdscr, ArmError> {
    // Run instruction and see whether it has completed
    let address = Dbgitr::get_mmio_address_from_base(base_address)?;
    let mut dbgdscr = write_then_read_dbgdscr(memory, base_address, address, instruction)?;

    // Wait for completion
    let address = Dbgdscr::get_mmio_address_from_base(base_address)?;
    let start = Instant::now();
    while !dbgdscr.instrcoml_l() {
        dbgdscr = Dbgdscr(memory.read_word_32(address)?);
        // Check if we had any aborts, if so clear them and fail
        check_and_clear_data_abort(memory, base_address, dbgdscr)?;
        if start.elapsed() >= OPERATION_TIMEOUT {
            return Err(ArmError::Timeout);
        }
    }

    // Check if we had any aborts, if so clear them and fail
    check_and_clear_data_abort(memory, base_address, dbgdscr)?;

    Ok(dbgdscr)
}

/// Set the DBGDBGDTRRX register, which can be accessed with an
/// `STC p14, c5, ..., #4` instruction.
fn set_instruction_input(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    value: u32,
) -> Result<(), ArmError> {
    // Move value, and see whether the core has it
    let address = Dbgdtrrx::get_mmio_address_from_base(base_address)?;
    let mut dbgdscr = write_then_read_dbgdscr(memory, base_address, address, value)?;

    // Wait for RXfull
    let address = Dbgdscr::get_mmio_address_from_base(base_address)?;
    let start = Instant::now();
    while !dbgdscr.rxfull_l() {
        dbgdscr = Dbgdscr(memory.read_word_32(address)?);
        // Check if we had any aborts, if so clear them and fail
        check_and_clear_data_abort(memory, base_address, dbgdscr)?;
        if start.elapsed() >= OPERATION_TIMEOUT {
            return Err(ArmError::Timeout);
        }
    }

    Ok(())
}

/// Return the contents of DBGDTRTX, which is set as a result of an
/// `LDC, p14, c5, ..., #4` instruction.
fn get_instruction_result(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
) -> Result<u32, ArmError> {
    // Wait for TXfull
    let address = Dbgdscr::get_mmio_address_from_base(base_address)?;
    let start = Instant::now();
    loop {
        let dbgdscr = Dbgdscr(memory.read_word_32(address)?);
        if dbgdscr.txfull_l() {
            break;
        }
        if start.elapsed() > OPERATION_TIMEOUT {
            return Err(ArmError::Timeout);
        }
    }

    // Read result
    let address = Dbgdtrtx::get_mmio_address_from_base(base_address)?;
    memory.read_word_32(address)
}

/// Write a 32-bit value to main memory. Assumes that the core is halted. Note that
/// this clobbers $r0.
pub(crate) fn write_word_32(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    address: u32,
    data: u32,
) -> Result<(), ArmError> {
    // Load address into r0
    set_instruction_input(memory, base_address, address)?;
    execute_instruction(memory, base_address, build_mrc(14, 0, 0, 0, 5, 0))?;

    // Store the value in the DBGDBGDTRRX register and store that value into RAM.
    // STC p14, c5, [r0], #4
    set_instruction_input(memory, base_address, data)?;
    execute_instruction(memory, base_address, build_stc(14, 5, 0, 4))?;
    Ok(())
}

/// Read a 32-bit value from main memory. Assumes that the core is halted. Note that
/// this clobbers $r0.
pub(crate) fn read_word_32(
    memory: &mut dyn ArmMemoryInterface,
    base_address: u64,
    address: u32,
) -> Result<u32, ArmError> {
    // Load address into r0
    set_instruction_input(memory, base_address, address)?;
    execute_instruction(memory, base_address, build_mrc(14, 0, 0, 0, 5, 0))?;

    // Execute the instruction and store the result in the DBGDTRTX register.
    // LDC p14, c5, [r0], #4
    execute_instruction(memory, base_address, build_ldc(14, 5, 0, 4))?;
    get_instruction_result(memory, base_address)
}

impl CoreDriver for Armv7ar<'_> {
    fn read_core_reg(&mut self, address: RegisterId) -> Result<RegisterValue, Error> {
        let reg_num = address.0;

        // check cache
        if let Some(value) = self.common.registers.known(address) {
            return Ok(value);
        }

        // Generate instruction to extract register
        let result: Result<RegisterValue, Error> = match reg_num {
            0..=14 => {
                // r0-r14, valid
                // MCR p14, 0, <Rd>, c0, c5, 0 ; Write DBGDTRTXint Register
                let instruction = build_mcr(14, 0, reg_num, 0, 5, 0);

                let val = self.execute_instruction_with_result(instruction)?;

                Ok(val.into())
            }
            15 => {
                let pc = self.read_pc()?;

                Ok(pc.into())
            }
            16 => {
                // CPSR, must access via r0
                self.prepare_r0_for_clobber()?;

                // MRS r0, CPSR
                let instruction = build_mrs(0);
                self.execute_instruction(instruction)?;

                // Read from r0
                let instruction = build_mcr(14, 0, 0, 0, 5, 0);
                let cpsr = self.execute_instruction_with_result(instruction)?;

                Ok(cpsr.into())
            }
            17..=48 => {
                // Access via r0, r1
                self.prepare_for_clobber(0)?;
                self.prepare_for_clobber(1)?;

                // If FPEXC.EN = 0, then these registers aren't safe to access.  Read as zero
                let fpexc: u32 = self.read_core_reg(50.into())?.try_into()?;
                if (fpexc & (1 << 30)) == 0 {
                    // Disabled
                    return Ok(0u32.into());
                }

                // VMOV r0, r1, <reg>
                let instruction = build_vmov(1, 0, 1, reg_num - 17);
                self.execute_instruction(instruction)?;

                // Read from r0
                let instruction = build_mcr(14, 0, 0, 0, 5, 0);
                let mut value = self.execute_instruction_with_result(instruction)? as u64;

                // Read from r1
                let instruction = build_mcr(14, 0, 1, 0, 5, 0);
                value |= (self.execute_instruction_with_result(instruction)? as u64) << 32;

                Ok(value.into())
            }
            49 => {
                // Access via r0
                self.prepare_for_clobber(0)?;

                // If FPEXC.EN = 0, then these registers aren't safe to access.  Read as zero
                let fpexc: u32 = self.read_core_reg(50.into())?.try_into()?;
                if (fpexc & (1 << 30)) == 0 {
                    // Disabled
                    return Ok(0u32.into());
                }

                // VMRS r0, FPSCR
                let instruction = build_vmrs(0, 1);
                self.execute_instruction(instruction)?;

                // Read from r0
                let instruction = build_mcr(14, 0, 0, 0, 5, 0);
                let value = self.execute_instruction_with_result(instruction)?;

                Ok(value.into())
            }
            50 => {
                // Access via r0
                self.prepare_for_clobber(0)?;

                // VMRS r0, FPEXC
                let instruction = build_vmrs(0, 0b1000);
                self.execute_instruction(instruction)?;

                let instruction = build_mcr(14, 0, 0, 0, 5, 0);
                let value = self.execute_instruction_with_result(instruction)?;

                Ok(value.into())
            }
            _ => Err(Error::Arm(
                Armv7arError::InvalidRegisterNumber(reg_num).into(),
            )),
        };

        if let Ok(value) = result {
            self.common.registers.store(address, value);

            Ok(value)
        } else {
            Err(result.err().unwrap())
        }
    }

    fn write_core_reg(&mut self, address: RegisterId, value: RegisterValue) -> Result<(), Error> {
        let reg_num = address.0;

        if reg_num > 50 {
            return Err(Error::Arm(
                Armv7arError::InvalidRegisterNumber(reg_num).into(),
            ));
        }
        if address == XPSR.id() && self.common.status.is_halted() {
            // The PC can not be read after CPSR is written.
            let pc = self.program_counter().id();
            self.read_core_reg(pc)?;
            self.common.registers.mark_dirty(pc);
        }
        self.common.registers.store_dirty(address, value);
        if address == self.program_counter().id() && self.common.status.is_halted() {
            self.common.pc_written = true;
        }

        Ok(())
    }

    fn write_is_exact(&self, address: RegisterId) -> bool {
        // SP and LR are banked, and a CPSR write can switch the bank.
        address.0 <= 12
    }

    fn registers(&self) -> &'static CoreRegisters {
        match self.state.fp_reg_count {
            16 => &AARCH32_WITH_FP_16_CORE_REGISTERS,
            32 => &AARCH32_WITH_FP_32_CORE_REGISTERS,
            _ => &AARCH32_CORE_REGISTERS,
        }
    }

    fn program_counter(&self) -> &'static CoreRegister {
        &PC
    }

    fn frame_pointer(&self) -> &'static CoreRegister {
        &FP
    }

    fn stack_pointer(&self) -> &'static CoreRegister {
        &SP
    }

    fn return_address(&self) -> &'static CoreRegister {
        &RA
    }

    fn architecture(&self) -> Architecture {
        Architecture::Arm
    }

    fn core_type(&self) -> CoreType {
        self.core_type
    }

    fn instruction_set(&mut self) -> Result<InstructionSet, Error> {
        let cpsr: u32 = self.read_core_reg(XPSR.id())?.try_into()?;

        // CPSR bit 5 - T - Thumb mode
        match (cpsr >> 5) & 1 {
            1 => Ok(InstructionSet::Thumb2),
            _ => Ok(InstructionSet::A32),
        }
    }

    fn endianness(&mut self) -> Result<Endian, Error> {
        if let Some(endianness) = self.endianness {
            return Ok(endianness);
        }
        self.halted_access(|core| {
            let endianness = {
                let psr = TryInto::<u32>::try_into(core.read_core_reg(XPSR.id())?).unwrap();
                if psr & 1 << 9 == 0 {
                    Endian::Little
                } else {
                    Endian::Big
                }
            };
            core.endianness = Some(endianness);
            Ok(endianness)
        })
    }

    fn fpu_support(&mut self) -> Result<bool, Error> {
        Ok(self.state.fp_reg_count != 0)
    }

    fn floating_point_register_count(&mut self) -> Result<usize, Error> {
        Ok(self.state.fp_reg_count)
    }

    fn common_state(&self) -> &CommonCoreState {
        self.common
    }

    fn common_state_mut(&mut self) -> &mut CommonCoreState {
        self.common
    }

    fn wait_for_core_halted(&mut self, timeout: Duration) -> Result<(), Error> {
        wait_for_core_halted(&mut *self.memory, self.base_address, timeout).map_err(|e| e.into())
    }

    fn core_halted(&mut self) -> Result<bool, Error> {
        let halted = core_halted(&mut *self.memory, self.base_address)?;
        if !halted {
            self.common.set_not_halted();
            self.state.at_semihosting_call = false;
            self.reset_register_cache();
        }
        Ok(halted)
    }

    fn status(&mut self) -> Result<crate::core::CoreStatus, Error> {
        let status = self.update_status()?;
        if status == CoreStatus::Halted(HaltReason::Exception)
            && self.undef_left_to_application()?
        {
            self.resume_into_undef_handler()?;
            return Ok(CoreStatus::Running);
        }
        Ok(status)
    }

    fn clear_false_halt(&mut self) -> Result<bool, Error> {
        // Leave any other halt to `status`, which can resume the core.
        let address = Dbgdscr::get_mmio_address_from_base(self.base_address)?;
        let dbgdscr = Dbgdscr(self.memory.read_word_32(address)?);
        if dbgdscr.halt_reason() != HaltReason::Breakpoint(BreakpointCause::Hardware) {
            return Ok(false);
        }
        self.update_status()?;
        Ok(is_next_to_breakpoint(self)? && self.narrow_breakpoints_at_pc()?)
    }

    fn at_semihosting_call(&mut self) -> Result<bool, Error> {
        Ok(self.state.at_semihosting_call)
    }

    fn halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error> {
        if !matches!(self.common.status, CoreStatus::Halted(_)) {
            request_halt(&mut *self.memory, self.base_address)?;
            self.wait_for_core_halted(timeout)?;

            // Reset our cached values
            self.reset_register_cache();
        }
        // Update core status
        let _ = self.update_status()?;

        // try to read the program counter
        let pc_value = self.read_core_reg(self.program_counter().into())?;

        // get pc
        Ok(CoreInformation {
            pc: pc_value.try_into()?,
        })
    }

    fn resume(&mut self) -> Result<(), Error> {
        if matches!(self.common.status, CoreStatus::Running) {
            return Ok(());
        }

        if self.state.at_semihosting_call {
            // We're in an exception mode after vector catch (SVC mode for
            // SVC vector catch, or Undefined mode for HLT/UNDEF vector catch).
            // Need to:
            // 1. Restore CPSR from SPSR (to return to original mode)
            // 2. Set PC to LR (return address)

            // Read LR (r14) - this is the banked LR for the current exception mode
            let lr: u32 = self.read_core_reg(RegisterId(14))?.try_into()?;

            // Save r0 in case it was modified by semihosting result
            self.prepare_for_clobber(0)?;

            // Read SPSR into r0: mrs r0, spsr
            let mrs_spsr = build_mrs_spsr(0);
            self.execute_instruction(mrs_spsr)?;

            // Write r0 to CPSR: msr cpsr_fsxc, r0
            self.write_cpsr_from_r0()?;
            self.common.registers.discard_register(XPSR.id());

            // Set PC to LR (return address)
            self.write_core_reg(self.program_counter().into(), lr.into())?;

            tracing::debug!(
                "Semihosting resume: restoring CPSR from SPSR, setting PC to LR={:#x}",
                lr
            );
        }

        self.state.at_semihosting_call = false;

        self.narrow_breakpoints_at_pc()?;

        // set writeback values
        self.writeback_registers()?;

        // Disable ITRen before sending RRQ (per ARM C5.7)
        if self.itr_enabled {
            let address = Dbgdscr::get_mmio_address_from_base(self.base_address)?;
            let mut dbgdscr = Dbgdscr(self.memory.read_word_32(address)?);
            dbgdscr.set_itren(false);
            self.memory.write_word_32(address, dbgdscr.into())?;
            self.itr_enabled = false;
        }

        run(&mut *self.memory, self.base_address)?;

        // Recompute / verify current state
        self.set_core_status(CoreStatus::Running);
        let _ = self.update_status()?;

        Ok(())
    }

    fn reset(&mut self) -> Result<(), Error> {
        self.sequence.reset_system(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            crate::CoreType::Armv7a,
            Some(self.base_address),
        )?;

        // Reset our cached values
        self.reset_register_cache();
        self.state.at_semihosting_call = false;

        // Recompute / verify current state
        self.set_core_status(CoreStatus::Running);
        let _ = self.update_status()?;

        Ok(())
    }

    fn reset_and_halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error> {
        self.sequence.reset_catch_set(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            crate::CoreType::Armv7a,
            Some(self.base_address),
        )?;
        self.sequence.reset_system(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            crate::CoreType::Armv7a,
            Some(self.base_address),
        )?;

        if !self.core_halted()? {
            tracing::warn!("Core not halted after reset, platform-specific setup may be required");
            tracing::warn!("Requesting halt anyway, but system may already be initialised");
            let address = Dbgdrcr::get_mmio_address_from_base(self.base_address)?;
            let mut value = Dbgdrcr(0);
            value.set_hrq(true);
            self.memory.write_word_32(address, value.into())?;
        }

        self.sequence.reset_catch_clear(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            crate::CoreType::Armv7a,
            Some(self.base_address),
        )?;
        self.wait_for_core_halted(timeout)?;

        self.reset_register_cache();

        self.state.at_semihosting_call = false;

        let _ = self.update_status()?;

        // try to read the program counter
        let pc_value = self.read_core_reg(self.program_counter().into())?;

        // get pc
        Ok(CoreInformation {
            pc: pc_value.try_into()?,
        })
    }

    fn step_instruction(&mut self) -> Result<CoreInformation, Error> {
        // Save current breakpoint
        let bp_unit_index = (self.available_breakpoint_units()? - 1) as usize;
        let bp_value_addr = Dbgbvr::get_mmio_address_from_base(self.base_address)?
            + (bp_unit_index * size_of::<u32>()) as u64;
        let saved_bp_value = self.memory.read_word_32(bp_value_addr)?;

        let bp_control_addr = Dbgbcr::get_mmio_address_from_base(self.base_address)?
            + (bp_unit_index * size_of::<u32>()) as u64;
        let saved_bp_control = self.memory.read_word_32(bp_control_addr)?;

        // Set breakpoint for any change
        let current_pc: u32 = self
            .read_core_reg(self.program_counter().into())?
            .try_into()?;
        let mut bp_control = Dbgbcr(0);

        // Breakpoint type - address mismatch
        bp_control.set_bt(0b0100);
        // Match on all modes
        bp_control.set_hmc(true);
        bp_control.set_pmc(0b11);
        // Match on the current instruction only, so that the next one halts the core
        let is_thumb = matches!(self.instruction_set()?, InstructionSet::Thumb2);
        bp_control.set_bas(if is_thumb {
            thumb_byte_address_select(current_pc)
        } else {
            BAS_WORD
        });
        // Enable
        bp_control.set_e(true);

        self.memory
            .write_word_32(bp_value_addr, current_pc & !0b11)?;
        self.memory
            .write_word_32(bp_control_addr, bp_control.into())?;

        // Resume and wait for halt
        let stepped = self
            .resume()
            .and_then(|()| self.wait_for_core_halted(Duration::from_millis(100)));

        // Reset breakpoint
        self.memory.write_word_32(bp_value_addr, saved_bp_value)?;
        self.memory
            .write_word_32(bp_control_addr, saved_bp_control)?;
        self.state.stepped_thumb_address = is_thumb.then_some(current_pc);
        stepped?;

        // `resume` can record the core as running before the step completes.
        self.update_status()?;

        // try to read the program counter
        let pc_value = self.read_core_reg(self.program_counter().into())?;

        // get pc
        Ok(CoreInformation {
            pc: pc_value.try_into()?,
        })
    }

    fn breakpoint_instruction_size(&mut self) -> Result<Option<usize>, Error> {
        // A semihosting call halts the core on the exception vector, not on the instruction.
        if self.state.at_semihosting_call
            || self.common.status
                != CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Software))
        {
            return Ok(None);
        }
        super::instruction_size_at_pc(self, is_bkpt_instruction)
    }

    fn available_breakpoint_units(&mut self) -> Result<u32, Error> {
        if self.num_breakpoints.is_none() {
            let address = Dbgdidr::get_mmio_address_from_base(self.base_address)?;
            let dbgdidr = Dbgdidr(self.memory.read_word_32(address)?);

            self.num_breakpoints = Some(dbgdidr.brps() + 1);
        }
        Ok(self.num_breakpoints.unwrap())
    }

    /// See docs on the [`CoreDriver::hw_breakpoints`] trait
    fn hw_breakpoints(&mut self) -> Result<Vec<Option<u64>>, Error> {
        let mut breakpoints = vec![];
        let num_hw_breakpoints = self.available_breakpoint_units()? as usize;

        for bp_unit_index in 0..num_hw_breakpoints {
            let address = get_hw_breakpoint(&mut *self.memory, self.base_address, bp_unit_index)?;
            breakpoints.push(address.map(u64::from));
        }
        Ok(breakpoints)
    }

    fn enable_breakpoints(&mut self, _state: bool) -> Result<(), Error> {
        // Breakpoints are always on with v7-A
        Ok(())
    }

    fn set_hw_breakpoint(&mut self, bp_unit_index: usize, addr: u64) -> Result<(), Error> {
        let addr = valid_32bit_address(addr)?;
        if self.state.stepped_thumb_address == Some(addr) {
            // Do not widen a breakpoint that was removed for the step.
            write_hw_breakpoint(
                &mut *self.memory,
                self.base_address,
                bp_unit_index,
                addr,
                thumb_byte_address_select(addr),
            )?;
        } else {
            set_hw_breakpoint(&mut *self.memory, self.base_address, bp_unit_index, addr)?;
        }
        Ok(())
    }

    fn clear_hw_breakpoint(&mut self, bp_unit_index: usize) -> Result<(), Error> {
        clear_hw_breakpoint(&mut *self.memory, self.base_address, bp_unit_index)?;
        Ok(())
    }

    fn hw_breakpoints_enabled(&self) -> bool {
        true
    }

    #[tracing::instrument(skip(self))]
    fn reset_catch_set(&mut self) -> Result<(), Error> {
        self.halted_access(|core| {
            core.sequence.reset_catch_set(
                &mut ArmCoreInterface::new(&mut *core.memory, core.common),
                CoreType::Armv7a,
                Some(core.base_address),
            )?;
            Ok(())
        })?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    fn reset_catch_clear(&mut self) -> Result<(), Error> {
        // Clear the reset_catch bit which was set earlier.
        self.halted_access(|core| {
            core.sequence.reset_catch_clear(
                &mut ArmCoreInterface::new(&mut *core.memory, core.common),
                CoreType::Armv7a,
                Some(core.base_address),
            )?;
            Ok(())
        })?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    fn debug_core_stop(&mut self) -> Result<(), Error> {
        if matches!(self.common.status, CoreStatus::Halted(_)) {
            // We may have clobbered registers we wrote during debugging
            // Best effort attempt to put them back before we exit debug mode
            self.writeback_registers()?;
        }

        self.sequence
            .debug_core_stop(&mut *self.memory, CoreType::Armv7a)?;

        Ok(())
    }

    fn enable_vector_catch(&mut self, condition: VectorCatchCondition) -> Result<(), Error> {
        self.set_vector_catch(condition, true)
    }

    fn disable_vector_catch(&mut self, condition: VectorCatchCondition) -> Result<(), Error> {
        self.set_vector_catch(condition, false)
    }
}

impl MemoryInterface for Armv7ar<'_> {
    fn supports_native_64bit_access(&mut self) -> bool {
        false
    }

    fn read_word_64(&mut self, address: u64) -> Result<u64, Error> {
        self.halted_access(|core| {
            #[repr(align(4))]
            struct AlignedBytes([u8; 8]);
            let mut bytes = AlignedBytes([0u8; 8]);
            core.read(address, &mut bytes.0)?;
            let ret = match core.endianness()? {
                Endian::Little => u64::from_le_bytes(bytes.0),
                Endian::Big => u64::from_be_bytes(bytes.0),
            };

            Ok(ret)
        })
    }

    fn read_word_32(&mut self, address: u64) -> Result<u32, Error> {
        self.halted_access(|core| {
            let address = valid_32bit_address(address)?;

            // LDC p14, c5, [r0], #4
            let instr = build_ldc(14, 5, 0, 4);

            // Save r0
            core.prepare_r0_for_clobber()?;

            // Load r0 with the address to read from
            core.set_r0(address)?;

            // Read memory from [r0]
            core.execute_instruction_with_result(instr)
        })
    }

    fn read_word_16(&mut self, address: u64) -> Result<u16, Error> {
        self.halted_access(|core| {
            // Find the word this is in and its byte offset
            let mut byte_offset = address % 4;
            let word_start = address - byte_offset;

            // Read the word
            let data = core.read_word_32(word_start)?;

            // We do 32-bit reads, so we need to take a different field
            // if we're running on a big endian device.
            if Endian::Big == core.endianness()? {
                // TODO: This doesn't work accessing 16-bit words that are not aligned.
                if address & 1 != 0 {
                    return Err(Error::MemoryNotAligned(MemoryNotAlignedError {
                        address,
                        alignment: 2,
                    }));
                }
                byte_offset = 2 - byte_offset;
            }

            // Return the 16-bit word
            Ok((data >> (byte_offset * 8)) as u16)
        })
    }

    fn read_word_8(&mut self, address: u64) -> Result<u8, Error> {
        self.halted_access(|core| {
            // Find the word this is in and its byte offset
            let mut byte_offset = address % 4;

            let word_start = address - byte_offset;

            // Read the word
            let data = core.read_word_32(word_start)?;

            // We do 32-bit reads, so we need to take a different field
            // if we're running on a big endian device.
            if Endian::Big == core.endianness()? {
                byte_offset = 3 - byte_offset;
            }

            // Return the byte
            Ok(data.to_le_bytes()[byte_offset as usize])
        })
    }

    fn read_64(&mut self, address: u64, data: &mut [u64]) -> Result<(), Error> {
        self.halted_access(|core| {
            for (i, word) in data.iter_mut().enumerate() {
                *word = core.read_word_64(address + ((i as u64) * 8))?;
            }

            Ok(())
        })
    }

    fn read_32(&mut self, address: u64, data: &mut [u32]) -> Result<(), Error> {
        self.halted_access(|core| {
            let count = data.len();
            if count > 2 {
                // Save r0
                core.prepare_r0_for_clobber()?;
                core.set_r0(valid_32bit_address(address)?)?;

                let mut banked = core.banked_access()?;

                // LDC p14, c5, [r0], #4
                let dscr = match banked.read_in_fast_mode(build_ldc(14, 5, 0, 4), data) {
                    Ok(dscr) => dscr,
                    Err(error) => {
                        if let Ok(dscr) = banked.dscr() {
                            let _ = check_and_clear_data_abort(
                                &mut *core.memory,
                                core.base_address,
                                dscr,
                            );
                        }
                        return Err(error.into());
                    }
                };

                // Check if we had any aborts, if so clear them and fail
                check_and_clear_data_abort(&mut *core.memory, core.base_address, dscr)?;
            } else {
                for (i, word) in data.iter_mut().enumerate() {
                    *word = core.read_word_32(address + ((i as u64) * 4))?;
                }
            }

            Ok(())
        })
    }

    fn read_16(&mut self, address: u64, data: &mut [u16]) -> Result<(), Error> {
        self.halted_access(|core| {
            for (i, word) in data.iter_mut().enumerate() {
                *word = core.read_word_16(address + ((i as u64) * 2))?;
            }

            Ok(())
        })
    }

    fn read_8(&mut self, address: u64, data: &mut [u8]) -> Result<(), Error> {
        self.read(address, data)
    }

    fn read(&mut self, address: u64, data: &mut [u8]) -> Result<(), Error> {
        self.halted_access(|core| {
            if address.is_multiple_of(4) && data.len().is_multiple_of(4) {
                // Avoid heap allocation and copy if we don't need it.
                if let Ok((aligned_buffer, _)) =
                    <[u32]>::mut_from_prefix_with_elems(data, data.len() / 4)
                {
                    core.read_32(address, aligned_buffer)?;
                } else {
                    let mut temporary_buffer = vec![0u32; data.len() / 4];
                    core.read_32(address, &mut temporary_buffer)?;
                    data.copy_from_slice(temporary_buffer.as_bytes());
                }

                // We used 32-bit accesses, so swap the 32-bit values if necessary.
                if core.endianness()? == Endian::Big {
                    let (chunks, _rem) = data.as_chunks_mut::<4>();
                    for word in chunks.iter_mut() {
                        word.reverse();
                    }
                }
            } else {
                let start_address = address & !3;
                let end_address = address + (data.len() as u64);
                let end_address = end_address + (4 - (end_address & 3));
                let start_extra_count = address as usize % 4;
                let mut buffer = vec![0u32; (end_address - start_address) as usize / 4];
                core.read_32(start_address, &mut buffer)?;
                if core.endianness()? == Endian::Big {
                    for word in buffer.iter_mut() {
                        *word = word.swap_bytes();
                    }
                }
                data.copy_from_slice(
                    &buffer.as_bytes()[start_extra_count..start_extra_count + data.len()],
                );
            }
            Ok(())
        })
    }

    fn write_word_64(&mut self, address: u64, data: u64) -> Result<(), Error> {
        self.halted_access(|core| {
            let (data_low, data_high) = match core.endianness()? {
                Endian::Little => (data as u32, (data >> 32) as u32),
                Endian::Big => ((data >> 32) as u32, data as u32),
            };

            core.write_32(address, &[data_low, data_high])
        })
    }

    fn write_word_32(&mut self, address: u64, data: u32) -> Result<(), Error> {
        self.halted_access(|core| {
            let address = valid_32bit_address(address)?;

            // STC p14, c5, [r0], #4
            let instr = build_stc(14, 5, 0, 4);

            // Save r0
            core.prepare_r0_for_clobber()?;

            // Load r0 with the address to write to
            core.set_r0(address)?;

            // Write to [r0]
            core.execute_instruction_with_input(instr, data)
        })
    }

    fn write_word_8(&mut self, address: u64, data: u8) -> Result<(), Error> {
        self.halted_access(|core| {
            // Find the word this is in and its byte offset
            let mut byte_offset = address % 4;
            let word_start = address - byte_offset;

            // We do 32-bit reads and writes, so we need to take a different field
            // if we're running on a big endian device.
            if Endian::Big == core.endianness()? {
                byte_offset = 3 - byte_offset;
            }

            // Get the current word value
            let current_word = core.read_word_32(word_start)?;
            let mut word_bytes = current_word.to_le_bytes();
            word_bytes[byte_offset as usize] = data;

            core.write_word_32(word_start, u32::from_le_bytes(word_bytes))
        })
    }

    fn write_word_16(&mut self, address: u64, data: u16) -> Result<(), Error> {
        self.halted_access(|core| {
            // Find the word this is in and its byte offset
            let mut byte_offset = address % 4;
            let word_start = address - byte_offset;

            // We do 32-bit reads and writes, so we need to take a different field
            // if we're running on a big endian device.
            if Endian::Big == core.endianness()? {
                // TODO: This doesn't work when accessing 16-bit words that are not aligned.
                if address & 1 != 0 {
                    return Err(Error::MemoryNotAligned(MemoryNotAlignedError {
                        address,
                        alignment: 2,
                    }));
                }
                byte_offset = 2 - byte_offset;
            }

            // Get the current word value
            let mut word = core.read_word_32(word_start)?;

            // patch the word into it
            word &= !(0xFFFFu32 << (byte_offset * 8));
            word |= (data as u32) << (byte_offset * 8);

            core.write_word_32(word_start, word)
        })
    }

    fn write_64(&mut self, address: u64, data: &[u64]) -> Result<(), Error> {
        self.halted_access(|core| {
            for (i, word) in data.iter().enumerate() {
                core.write_word_64(address + ((i as u64) * 8), *word)?;
            }

            Ok(())
        })
    }

    fn write_32(&mut self, address: u64, data: &[u32]) -> Result<(), Error> {
        self.halted_access(|core| {
            if data.len() > 2 {
                // Save r0
                core.prepare_r0_for_clobber()?;
                core.set_r0(valid_32bit_address(address)?)?;

                let mut banked = core.banked_access()?;

                // STC p14, c5, [r0], #4
                // Check if we had any aborts, if so clear them and fail
                let dscr = match banked.write_in_fast_mode(build_stc(14, 5, 0, 4), data) {
                    Ok(dscr) => dscr,
                    Err(error) => {
                        if let Ok(dscr) = banked.dscr() {
                            let _ = check_and_clear_data_abort(
                                &mut *core.memory,
                                core.base_address,
                                dscr,
                            );
                        }
                        return Err(error.into());
                    }
                };
                check_and_clear_data_abort(&mut *core.memory, core.base_address, dscr)?;
            } else {
                // Slow path -- perform multiple writes
                for (i, word) in data.iter().enumerate() {
                    core.write_word_32(address + ((i as u64) * 4), *word)?;
                }
            }

            Ok(())
        })
    }

    fn write_16(&mut self, address: u64, data: &[u16]) -> Result<(), Error> {
        self.halted_access(|core| {
            for (i, word) in data.iter().enumerate() {
                core.write_word_16(address + ((i as u64) * 2), *word)?;
            }

            Ok(())
        })
    }

    fn write_8(&mut self, address: u64, data: &[u8]) -> Result<(), Error> {
        self.write(address, data)
    }

    fn write(&mut self, address: u64, data: &[u8]) -> Result<(), Error> {
        self.halted_access(|core| {
            let len = data.len();
            // Bytes needed to reach the next 4-byte-aligned address, and bytes left over
            // after the aligned middle section. Each of these is at most 3.
            let start_extra_count = ((4 - (address % 4) as usize) % 4).min(len);
            let end_extra_count = (len - start_extra_count) % 4;
            assert!(start_extra_count < 4);
            assert!(end_extra_count < 4);

            let (head, rest) = data.split_at(start_extra_count);
            let (middle, tail) = rest.split_at(rest.len() - end_extra_count);

            // Peel off the few unaligned leading bytes, if any. Each of these is a slow,
            // individual read-modify-write, but there are at most 3 of them.
            for (i, byte) in head.iter().enumerate() {
                core.write_word_8(address + i as u64, *byte)?;
            }

            // Write the aligned middle section in one go, so it can use the fast DCC
            // streaming path in `write_32` regardless of how large it is.
            if !middle.is_empty() {
                let endianness = core.endianness()?;
                let (chunks, _rem) = middle.as_chunks::<4>();
                let words: Vec<u32> = chunks
                    .iter()
                    .map(|bytes| match endianness {
                        Endian::Little => u32::from_le_bytes(*bytes),
                        Endian::Big => u32::from_be_bytes(*bytes),
                    })
                    .collect();
                core.write_32(address + start_extra_count as u64, &words)?;
            }

            // Peel off the few unaligned trailing bytes, if any.
            let tail_address = address + start_extra_count as u64 + middle.len() as u64;
            for (i, byte) in tail.iter().enumerate() {
                core.write_word_8(tail_address + i as u64, *byte)?;
            }

            Ok(())
        })
    }

    fn supports_8bit_transfers(&self) -> Result<bool, Error> {
        Ok(false)
    }

    fn flush(&mut self) -> Result<(), Error> {
        // Nothing to do - this runs through the CPU which automatically handles any caching
        Ok(())
    }
}

/// Offset of the Undefined Instruction vector in the vector table.
const UNDEF_VECTOR_OFFSET: u32 = 0x04;
/// The vector table is 32-byte aligned.
const VECTOR_TABLE_MASK: u32 = 32 - 1;

/// Check if the current vector catch halt is a semihosting call.
///
/// Supports two semihosting mechanisms on A/R-profile cores:
/// - SVC-based: `SVC #0x123456` (ARM) or `SVC #0xAB` (Thumb) - vectors to 0x08
/// - HLT-based: `HLT #0xF000` (ARM) or `HLT #0x3C` (Thumb) - undefined on ARMv7, vectors to 0x04
///
/// HLT-based semihosting is preferred as it doesn't interfere with baremetal/OS/RTOS SVC usage.
/// Spec: <https://github.com/ARM-software/abi-aa/blob/2025Q1/semihosting/semihosting.rst#the-semihosting-interface>
fn is_semihosting_call(core: &mut dyn CoreDriver, lr: u32, catch_hlt: bool) -> Result<bool, Error> {
    // Vector table layout (32-byte aligned):
    //   0x00=Reset, 0x04=Undef, 0x08=SVC, ...
    //
    // We check for semihosting on:
    // - SVC vector (0x08): Traditional semihosting via SVC instruction
    // - UNDEF vector (0x04): HLT-based semihosting (HLT is undefined on ARMv7)
    let pc: u32 = core.read_core_reg(core.program_counter().id)?.try_into()?;

    const SVC_VECTOR_OFFSET: u32 = 0x08;

    let vector_offset = pc & VECTOR_TABLE_MASK;

    // Early return if we're not at a semihosting vector, to not reading potentially invalid memory
    // at LR-4
    if vector_offset != UNDEF_VECTOR_OFFSET && vector_offset != SVC_VECTOR_OFFSET {
        tracing::debug!(
            "Vector catch at PC={:#x} (offset {:#x}), not SVC/UNDEF vector, not semihosting",
            pc,
            vector_offset
        );
        return Ok(false);
    }

    // The Undefined Instruction vector catch is also used by HardFault, only service HLT when
    // asked to.
    if vector_offset == UNDEF_VECTOR_OFFSET && !catch_hlt {
        return Ok(false);
    }

    // Semihosting instruction encodings:
    // SVC-based:
    // - ARM state:   `SVC #0x123456` encoded as 0xEF123456
    // - Thumb state: `SVC #0xAB`     encoded as 0xDFAB
    // HLT-based:
    // - ARM state:   `HLT #0xF000`   encoded as 0xE10F0070
    // - Thumb state: `HLT #64`       encoded as 0xBABC
    const ARM_SEMIHOSTING_SVC: [u8; 4] = 0xEF123456_u32.to_le_bytes();
    const THUMB_SEMIHOSTING_SVC: [u8; 2] = 0xDFAB_u16.to_le_bytes();
    const ARM_SEMIHOSTING_HLT: [u8; 4] = 0xE10F0070_u32.to_le_bytes();
    const THUMB_SEMIHOSTING_HLT: [u8; 2] = 0xBABC_u16.to_le_bytes();

    // Read word at LR-4 to check instructions
    let instruction_address = lr.wrapping_sub(4);
    let mut instruction = [0u8; 4];
    core.read_8(instruction_address as u64, &mut instruction)?;

    let (is_semihosting, mechanism) = match vector_offset {
        SVC_VECTOR_OFFSET => {
            let is_arm = instruction == ARM_SEMIHOSTING_SVC;
            let is_thumb = instruction[2..] == THUMB_SEMIHOSTING_SVC;
            (is_arm || is_thumb, "SVC")
        }
        UNDEF_VECTOR_OFFSET => {
            let is_arm = instruction == ARM_SEMIHOSTING_HLT;
            let is_thumb = instruction[2..] == THUMB_SEMIHOSTING_HLT;
            (is_arm || is_thumb, "HLT")
        }
        _ => unreachable!(), // Already handled above in early return
    };

    tracing::debug!(
        "{} instruction check: LR={:#x}, bytes at {:#x} = {:#010x}, match={}",
        mechanism,
        lr,
        instruction_address,
        u32::from_le_bytes(instruction),
        is_semihosting
    );
    Ok(is_semihosting)
}

/// Whether `instruction` is a `BKPT`, which halts an ARMv7-A/R core.
fn is_bkpt_instruction(instruction_set: InstructionSet, instruction: u32) -> bool {
    match instruction_set {
        InstructionSet::A32 => instruction & 0xFFF0_00F0 == 0xE120_0070,
        InstructionSet::Thumb2 => super::cortex_m::is_bkpt_instruction(instruction as u16),
        _ => false,
    }
}

#[cfg(test)]
mod test {
    use crate::architecture::arm::{FullyQualifiedApAddress, sequences::DefaultArmSequence};

    use super::*;
    use crate::architecture::arm::core::mock::{MockProbe, RecordingDap};

    const TEST_BASE_ADDRESS: u64 = 0x8000_1000;

    fn add_status_expectations(probe: &mut MockProbe, halted: bool) {
        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_halted(halted);
        dbgdscr.set_restarted(true);
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
    }

    fn add_vector_catch_expectations(probe: &mut MockProbe) {
        probe.expected_read(
            Dbgvcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            0,
        );
    }

    fn add_enable_itr_expectations(probe: &mut MockProbe) {
        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_halted(true);
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
        dbgdscr.set_itren(true);
        probe.expected_write(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
    }

    fn add_read_reg_expectations(probe: &mut MockProbe, reg: u16, value: u32) {
        probe.expected_write(
            Dbgitr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            build_mcr(14, 0, reg, 0, 5, 0),
        );
        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_instrcoml_l(true);
        dbgdscr.set_txfull_l(true);

        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
        probe.expected_read(
            Dbgdtrtx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            value,
        );
    }

    fn add_read_pc_expectations(probe: &mut MockProbe, value: u32) {
        add_read_pc_expectations_with_cpsr(probe, value, 0);
    }

    fn add_read_pc_expectations_with_cpsr(probe: &mut MockProbe, value: u32, cpsr: u32) {
        add_read_cpsr_expectations(probe, cpsr);

        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_instrcoml_l(true);
        dbgdscr.set_txfull_l(true);

        probe.expected_write(
            Dbgitr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            build_mov(0, 15),
        );
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
        // ARM state reads PC+8, Thumb state reads PC+4 (DDI0406C.b Table C5-1).
        let offset = if cpsr & (1 << 5) != 0 { 4 } else { 8 };
        add_read_reg_expectations(probe, 0, value + offset);
    }

    fn add_read_fp_count_expectations(probe: &mut MockProbe) {
        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_instrcoml_l(true);
        dbgdscr.set_txfull_l(true);
        let mut cpacr = Cpacr(0);
        cpacr.set_cp(10, 0b11);
        cpacr.set_cp(11, 0b11);

        // CPACR read: MRC
        probe.expected_write(
            Dbgitr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            build_mrc(15, 0, 0, 1, 0, 2),
        );
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
        // CPACR read: MCR
        add_read_reg_expectations(probe, 0, cpacr.0);

        // MVFR0 read
        probe.expected_write(
            Dbgitr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            build_vmrs(0, 0b0111),
        );
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
        add_read_reg_expectations(probe, 0, 0b010);
    }

    fn add_read_cpsr_expectations(probe: &mut MockProbe, value: u32) {
        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_instrcoml_l(true);
        dbgdscr.set_txfull_l(true);

        probe.expected_write(
            Dbgitr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            build_mrs(0),
        );
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
        add_read_reg_expectations(probe, 0, value);
    }

    fn add_idr_expectations(probe: &mut MockProbe, bp_count: u32) {
        let mut dbgdidr = Dbgdidr(0);
        dbgdidr.set_brps(bp_count - 1);
        probe.expected_read(
            Dbgdidr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdidr.into(),
        );
    }

    fn add_set_r0_expectation(probe: &mut MockProbe, value: u32) {
        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_instrcoml_l(true);
        dbgdscr.set_rxfull_l(true);

        probe.expected_write(
            Dbgdtrrx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            value,
        );
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );

        probe.expected_write(
            Dbgitr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            build_mrc(14, 0, 0, 0, 5, 0),
        );
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
    }

    /// The core has not halted again when `resume` reads its status.
    fn add_resume_expectations(probe: &mut MockProbe) {
        // Writeback r0
        add_set_r0_expectation(probe, 0);

        // Disable ITRen
        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_itren(true);
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
        dbgdscr.set_itren(false);
        probe.expected_write(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );

        // Write resume request
        let mut dbgdrcr = Dbgdrcr(0);
        dbgdrcr.set_rrq(true);
        probe.expected_write(
            Dbgdrcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdrcr.into(),
        );

        // Wait for running
        add_status_expectations(probe, false);

        // Read status
        add_status_expectations(probe, false);
    }

    fn add_read_memory_expectations(probe: &mut MockProbe, address: u64, value: u32) {
        add_set_r0_expectation(probe, address as u32);

        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_instrcoml_l(true);
        dbgdscr.set_txfull_l(true);

        probe.expected_write(
            Dbgitr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            build_ldc(14, 5, 0, 4),
        );
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );
        probe.expected_read(
            Dbgdtrtx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            value,
        );
    }

    /// Feeding the core is a write to a debug register followed by a read of DBGDSCR. The two
    /// reach the memory interface as one batch, or every step would cost two probe round trips.
    #[test]
    fn a_debug_register_write_and_the_dbgdscr_read_are_one_batch() {
        let dtrrx = Dbgdtrrx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap();
        let dbgdscr = Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap();
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        probe.expected_write(dtrrx, 0x1234_5678);
        probe.expected_read(dbgdscr, 0x4000_0000);

        let read =
            write_then_read_dbgdscr(&mut probe, TEST_BASE_ADDRESS, dtrrx, 0x1234_5678).unwrap();

        assert_eq!(u32::from(read), 0x4000_0000);
        assert_eq!(
            probe.batches,
            vec![vec![(dtrrx, Some(0x1234_5678)), (dbgdscr, None)]]
        );
    }

    /// The values written to DBGDSCR, in order.
    fn dscr_writes(dap: &RecordingDap) -> Vec<Dbgdscr> {
        dap.batches
            .iter()
            .flatten()
            .filter(|(address, _)| *address == BD2::ADDRESS)
            .filter_map(|(_, value)| value.map(Dbgdscr))
            .collect()
    }

    fn banked(dap: &mut RecordingDap) -> BankedAccess<'_> {
        BankedAccess {
            interface: dap,
            ap: FullyQualifiedApAddress::v1_with_default_dp(1),
            dtrrx: BD0::ADDRESS,
            itr: BD1::ADDRESS,
            dscr: BD2::ADDRESS,
            dtrtx: BD3::ADDRESS,
        }
    }

    /// DBGDSCR with the last instruction complete: in Non-blocking mode, and in Fast mode.
    fn done_and_fast() -> (u32, u32) {
        let mut done = Dbgdscr(0);
        done.set_instrcoml_l(true);
        let done = u32::from(done);
        let mut fast = Dbgdscr(done);
        fast.set_extdccmode(2);
        (done, u32::from(fast))
    }

    const LDC: u32 = 0xEC50_5E04;
    const STC: u32 = 0xEC40_5E04;

    #[test]
    fn a_fast_mode_read_is_three_batches_with_the_last_word_after_leaving() {
        let (done, fast) = done_and_fast();
        // DBGDSCR before; the stale word, two loaded words and DBGDSCR while streaming; the last
        // word and DBGDSCR after leaving.
        let mut dap = RecordingDap::new(&[done, 0xDEAD, 11, 22, fast, 33, done]);
        let mut data = [0; 3];

        let dscr = banked(&mut dap).read_in_fast_mode(LDC, &mut data).unwrap();

        assert_eq!(data, [11, 22, 33]);
        assert_eq!(u32::from(dscr), done);
        assert_eq!(
            dap.batches,
            vec![
                vec![(BD2::ADDRESS, None)],
                vec![
                    (BD2::ADDRESS, Some(fast)),
                    (BD1::ADDRESS, Some(LDC)),
                    (BD3::ADDRESS, None),
                    (BD3::ADDRESS, None),
                    (BD3::ADDRESS, None),
                    (BD2::ADDRESS, None),
                ],
                vec![
                    (BD2::ADDRESS, Some(done)),
                    (BD3::ADDRESS, None),
                    (BD2::ADDRESS, None),
                ],
            ]
        );
    }

    #[test]
    fn a_fast_mode_write_is_three_batches() {
        let (done, fast) = done_and_fast();
        let mut dap = RecordingDap::new(&[done, fast, done]);

        let dscr = banked(&mut dap)
            .write_in_fast_mode(STC, &[1, 2, 3])
            .unwrap();

        assert_eq!(u32::from(dscr), done);
        assert_eq!(
            dap.batches,
            vec![
                vec![(BD2::ADDRESS, None)],
                vec![
                    (BD2::ADDRESS, Some(fast)),
                    (BD1::ADDRESS, Some(STC)),
                    (BD0::ADDRESS, Some(1)),
                    (BD0::ADDRESS, Some(2)),
                    (BD0::ADDRESS, Some(3)),
                    (BD2::ADDRESS, None),
                ],
                vec![(BD2::ADDRESS, Some(done)), (BD2::ADDRESS, None)],
            ]
        );
    }

    /// A probe error while streaming is returned, after Fast mode has been left so that the
    /// next read of DTRTX does not run the load again.
    #[test]
    fn a_failed_stream_leaves_fast_mode_and_returns_the_error() {
        let (done, fast) = done_and_fast();
        // DBGDSCR before; then, leaving by hand, DBGDSCR in Fast mode and after.
        let mut dap = RecordingDap::new(&[done, fast, done]);
        dap.failing_batch = Some(1);
        let mut data = [0; 3];

        let error = banked(&mut dap)
            .read_in_fast_mode(LDC, &mut data)
            .unwrap_err();

        assert!(matches!(error, ArmError::Probe(_)), "{error:?}");
        assert_eq!(data, [0; 3]);
        assert_eq!(dap.batches.len(), 5);
        let left = dscr_writes(&dap).last().map(|dscr| dscr.extdccmode());
        assert_eq!(left, Some(0));
    }

    #[test]
    fn an_empty_fast_mode_read_only_reads_dbgdscr() {
        let (done, _) = done_and_fast();
        let mut dap = RecordingDap::new(&[done]);

        let dscr = banked(&mut dap).read_in_fast_mode(LDC, &mut []).unwrap();

        assert_eq!(u32::from(dscr), done);
        assert_eq!(dap.batches, vec![vec![(BD2::ADDRESS, None)]]);
    }

    #[test]
    fn armv7a_new() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        let mock_mem = Box::new(probe) as _;

        let _ = Armv7ar::new(
            mock_mem,
            &mut CortexARState::new(),
            &mut CommonCoreState::for_test(CoreStatus::Unknown),
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();
    }

    #[test]
    fn armv7a_core_halted() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_halted(false);
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );

        dbgdscr.set_halted(true);
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        // First read false, second read true
        assert!(!armv7ar.core_halted().unwrap());
        assert!(armv7ar.core_halted().unwrap());
    }

    #[test]
    fn armv7a_wait_for_core_halted() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_halted(false);
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );

        dbgdscr.set_halted(true);
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        // Should halt on second read
        armv7ar
            .wait_for_core_halted(Duration::from_millis(100))
            .unwrap();
    }

    #[test]
    fn armv7a_status_running() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_halted(false);
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        let lr = RegisterId(14);
        armv7ar.common.registers.store_dirty(lr, 0x1234_u32.into());

        assert_eq!(CoreStatus::Running, armv7ar.status().unwrap());
        // The core left the halt without the debugger, so its registers changed.
        assert!(armv7ar.common.registers.get(lr).is_none());
    }

    #[test]
    fn armv7a_status_halted() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        let mut dbgdscr = Dbgdscr(0);
        dbgdscr.set_halted(true);
        probe.expected_read(
            Dbgdscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdscr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        // Should halt on second read
        assert_eq!(
            CoreStatus::Halted(crate::HaltReason::Request),
            armv7ar.status().unwrap()
        );
    }

    #[test]
    fn armv7a_read_core_reg_common() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Read register
        add_read_reg_expectations(&mut probe, 2, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        // First read will hit expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv7ar.read_core_reg(RegisterId(2)).unwrap()
        );

        // Second read will cache, no new expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv7ar.read_core_reg(RegisterId(2)).unwrap()
        );
    }

    #[test]
    fn armv7a_read_core_reg_pc() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Read PC
        add_read_pc_expectations(&mut probe, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        // First read will hit expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv7ar.read_core_reg(RegisterId(15)).unwrap()
        );

        // Second read will cache, no new expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv7ar.read_core_reg(RegisterId(15)).unwrap()
        );
    }

    #[test]
    fn armv7a_read_core_reg_pc_thumb() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        add_read_pc_expectations_with_cpsr(&mut probe, REG_VALUE, 1 << 5);

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv7ar.read_core_reg(RegisterId(15)).unwrap()
        );
    }

    #[test]
    fn armv7a_read_core_reg_cpsr() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Read CPSR
        add_read_cpsr_expectations(&mut probe, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        // First read will hit expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv7ar.read_core_reg(XPSR.id()).unwrap()
        );

        // Second read will cache, no new expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv7ar.read_core_reg(XPSR.id()).unwrap()
        );
    }

    #[test]
    fn armv7a_cpsr_write_keeps_the_pc() {
        const PC_VALUE: u32 = 0x1000;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);
        add_read_pc_expectations(&mut probe, PC_VALUE);

        let mut armv7ar = Armv7ar::new(
            Box::new(probe),
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        let thumb_state = RegisterValue::U32(1 << 5);
        armv7ar.write_core_reg(XPSR.id(), thumb_state).unwrap();
        armv7ar.common.registers.forget_clean();

        // The core reports another PC once CPSR changed, so this must not read it again.
        let pc = armv7ar.read_core_reg(PC.id()).unwrap();
        assert_eq!(pc, RegisterValue::U32(PC_VALUE));
    }

    #[test]
    fn armv7a_halt() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, false);
        add_vector_catch_expectations(&mut probe);

        // Write halt request
        let mut dbgdrcr = Dbgdrcr(0);
        dbgdrcr.set_hrq(true);
        probe.expected_write(
            Dbgdrcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgdrcr.into(),
        );

        // Wait for halted
        add_status_expectations(&mut probe, true);

        // Read status
        add_status_expectations(&mut probe, true);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Read PC
        add_read_pc_expectations(&mut probe, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        // Verify PC
        assert_eq!(
            REG_VALUE as u64,
            armv7ar.halt(Duration::from_millis(100)).unwrap().pc
        );
    }

    #[test]
    fn armv7a_resume() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        add_read_cpsr_expectations(&mut probe, 0);
        add_resume_expectations(&mut probe);

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        armv7ar.resume().unwrap();
    }

    #[test]
    fn armv7a_step_records_a_halt_that_comes_after_the_resume() {
        let bvr = Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap();
        let bcr = Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap();
        let mut address_mismatch = Dbgbcr(0);
        address_mismatch.set_bt(0b0100);
        address_mismatch.set_hmc(true);
        address_mismatch.set_pmc(0b11);
        address_mismatch.set_bas(0b1111);
        address_mismatch.set_e(true);

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        add_idr_expectations(&mut probe, 1);
        probe.expected_read(bvr, 0);
        probe.expected_read(bcr, 0);
        add_read_pc_expectations(&mut probe, 0x2000);
        probe.expected_write(bvr, 0x2000);
        probe.expected_write(bcr, address_mismatch.into());
        add_resume_expectations(&mut probe);
        add_status_expectations(&mut probe, true);
        probe.expected_write(bvr, 0);
        probe.expected_write(bcr, 0);

        add_status_expectations(&mut probe, true);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_pc_expectations(&mut probe, 0x2004);

        let mut armv7ar = Armv7ar::new(
            Box::new(probe),
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        assert_eq!(armv7ar.step_instruction().unwrap().pc, 0x2004);
        assert!(armv7ar.common.status.is_halted());
    }

    #[test]
    fn armv7a_available_breakpoint_units() {
        const BP_COUNT: u32 = 4;
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Read breakpoint count
        add_idr_expectations(&mut probe, BP_COUNT);

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        assert_eq!(BP_COUNT, armv7ar.available_breakpoint_units().unwrap());
    }

    #[test]
    fn armv7a_hw_breakpoints() {
        const BP_COUNT: u32 = 4;
        const BP1: u64 = 0x2346;
        const BP2: u64 = 0x8000_0000;
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Read breakpoint count
        add_idr_expectations(&mut probe, BP_COUNT);

        let mut upper_halfword = Dbgbcr(0);
        upper_halfword.set_bas(0b1100);
        upper_halfword.set_e(true);

        // Read BP values and controls
        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            0x2344,
        );
        probe.expected_read(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            upper_halfword.into(),
        );

        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4,
            BP2 as u32,
        );
        probe.expected_read(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4,
            1,
        );

        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + (2 * 4),
            0,
        );
        probe.expected_read(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + (2 * 4),
            0,
        );

        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + (3 * 4),
            0,
        );
        probe.expected_read(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + (3 * 4),
            0,
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        let results = armv7ar.hw_breakpoints().unwrap();
        assert_eq!(Some(BP1), results[0]);
        assert_eq!(Some(BP2), results[1]);
        assert_eq!(None, results[2]);
        assert_eq!(None, results[3]);
    }

    #[test]
    fn armv7a_set_hw_breakpoint() {
        const BP_VALUE: u64 = 0x2346;
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Update BP value and control
        let mut dbgbcr = Dbgbcr(0);
        // Match on all modes
        dbgbcr.set_hmc(true);
        dbgbcr.set_pmc(0b11);
        // Match on the upper halfword
        dbgbcr.set_bas(0b1100);
        // Enable
        dbgbcr.set_e(true);

        probe.expected_write(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            0x2344,
        );
        probe.expected_write(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgbcr.into(),
        );

        // A word aligned address matches the whole word
        dbgbcr.set_bas(0b1111);
        probe.expected_write(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4,
            0x2344,
        );
        probe.expected_write(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4,
            dbgbcr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        armv7ar.set_hw_breakpoint(0, BP_VALUE).unwrap();
        armv7ar.set_hw_breakpoint(1, 0x2344).unwrap();
    }

    #[test]
    fn armv7a_clear_hw_breakpoint() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Update BP value and control
        probe.expected_write(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            0,
        );
        probe.expected_write(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            0,
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        armv7ar.clear_hw_breakpoint(0).unwrap();
    }

    #[test]
    fn armv7a_read_word_32() {
        const MEMORY_VALUE: u32 = 0xBA5EBA11;
        const MEMORY_ADDRESS: u64 = 0x12345678;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Read memory
        add_read_memory_expectations(&mut probe, MEMORY_ADDRESS, MEMORY_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();

        assert_eq!(MEMORY_VALUE, armv7ar.read_word_32(MEMORY_ADDRESS).unwrap());
    }

    fn test_read_word(value: u32, address: u64, memory_word_address: u64, endian: Endian) -> u8 {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);
        add_vector_catch_expectations(&mut probe);
        add_enable_itr_expectations(&mut probe);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_fp_count_expectations(&mut probe);

        // Read memory
        add_read_memory_expectations(&mut probe, memory_word_address, value);

        // Set endianx
        let cpsr = if endian == Endian::Big { 1 << 9 } else { 0 };
        add_read_cpsr_expectations(&mut probe, cpsr);

        let mock_mem = Box::new(probe) as _;

        let mut armv7ar = Armv7ar::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            DefaultArmSequence::create(),
            CoreType::Armv7a,
        )
        .unwrap();
        armv7ar.read_word_8(address).unwrap()
    }

    #[test]
    fn armv7a_read_word_8() {
        const MEMORY_VALUE: u32 = 0xBA5EBB11;
        const MEMORY_ADDRESS: u64 = 0x12345679;
        const MEMORY_WORD_ADDRESS: u64 = 0x12345678;

        assert_eq!(
            0xBB,
            test_read_word(
                MEMORY_VALUE,
                MEMORY_ADDRESS,
                MEMORY_WORD_ADDRESS,
                Endian::Little
            )
        );
    }

    #[test]
    fn armv7a_read_word_8_be() {
        const MEMORY_VALUE: u32 = 0xBA5EBB11;
        const MEMORY_ADDRESS: u64 = 0x12345679;
        const MEMORY_WORD_ADDRESS: u64 = 0x12345678;

        assert_eq!(
            0x5E,
            test_read_word(
                MEMORY_VALUE,
                MEMORY_ADDRESS,
                MEMORY_WORD_ADDRESS,
                Endian::Big
            )
        );
    }

    #[test]
    fn recognises_bkpt_in_each_instruction_set() {
        for (instruction_set, instruction, expected) in [
            (InstructionSet::A32, 0xE120_0070, true),  // bkpt #0
            (InstructionSet::A32, 0xE12F_FF7F, true),  // bkpt #0xffff
            (InstructionSet::A32, 0xE12F_FF1E, false), // bx lr
            (InstructionSet::A32, 0xE10F_0070, false), // hlt #0xf000
            (InstructionSet::Thumb2, 0xBE00, true),    // bkpt #0
            (InstructionSet::Thumb2, 0xBEFF, true),    // bkpt #0xff
            (InstructionSet::Thumb2, 0xBF00, false),   // nop
        ] {
            assert_eq!(
                is_bkpt_instruction(instruction_set, instruction),
                expected,
                "{instruction_set:?} {instruction:#x}"
            );
        }
    }
}
