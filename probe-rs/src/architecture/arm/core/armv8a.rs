//! Register types and the core interface for armv8-a

use super::{
    BAS_LOWER_HALFWORD, BAS_WORD, CortexARState, breakpoint_offset, byte_address_select,
    instructions::{
        aarch64,
        thumb2::{build_ldr, build_mcr, build_mrc, build_str, build_vmov, build_vmrs},
    },
    is_next_to_breakpoint,
    registers::{aarch32::AARCH32_WITH_FP_32_CORE_REGISTERS, aarch64::AARCH64_CORE_REGISTERS},
    thumb_byte_address_select, thumb_pc,
};
use crate::architecture::arm::ArmCoreInterface;
use crate::core::{BreakpointCause, CommonCoreState, CoreDriver};
use crate::{
    Architecture, CoreInformation, CoreRegister, CoreStatus, CoreType, HaltReason, InstructionSet,
    MemoryInterface,
    architecture::arm::{
        ArmError, DapAccess, FullyQualifiedApAddress,
        ap::{ApRegister, BD0, BD2, BD3, TAR, TAR2},
        core::armv8a_debug_regs::*,
        memory::ArmMemoryInterface,
        sequences::ArmDebugSequence,
    },
    core::{
        CoreRegisters, RegisterId, RegisterValue, memory_mapped_registers::MemoryMappedRegister,
    },
    error::Error,
    memory::{MemoryNotAlignedError, valid_32bit_address},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const OPERATION_TIMEOUT: Duration = Duration::from_millis(250);

/// Access to DBGDTRRX, EDSCR and DBGDTRTX through the banked data registers of the memory AP.
///
/// TAR selects the registers once, so each transfer is a single AP access.
struct BankedAccess<'a> {
    /// Holding the interface prevents other code from changing TAR.
    interface: &'a mut dyn DapAccess,
    ap: FullyQualifiedApAddress,
}

impl BankedAccess<'_> {
    const DTRRX: u64 = BD0::ADDRESS;
    const EDSCR: u64 = BD2::ADDRESS;
    const DTRTX: u64 = BD3::ADDRESS;

    fn edscr(&mut self) -> Result<Edscr, ArmError> {
        self.interface
            .read_raw_ap_register(&self.ap, Self::EDSCR)
            .map(Edscr)
    }

    /// Runs `f`. If it fails, memory access mode is left before the error is returned.
    fn or_leave<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<R, ArmError>,
    ) -> Result<R, ArmError> {
        let result = f(self);
        if result.is_err()
            && let Ok(mut edscr) = self.edscr()
        {
            edscr.set_ma(false);
            let _ = self
                .interface
                .write_raw_ap_register(&self.ap, Self::EDSCR, edscr.into());
        }
        result
    }

    /// Enters memory access mode and performs `transfers` in one batch, then waits for the core
    /// to complete the last of them.
    ///
    /// `values` receives the words read by `transfers`, followed by one more word. Returns
    /// EDSCR, which still has MA set.
    fn transfer(
        &mut self,
        transfers: impl Iterator<Item = (u64, Option<u32>)>,
        values: &mut [u32],
    ) -> Result<Edscr, ArmError> {
        let mut edscr = self.edscr()?;
        edscr.set_ma(true);

        let mut accesses = vec![(Self::EDSCR, Some(edscr.into()))];
        accesses.extend(transfers);
        accesses.push((Self::EDSCR, None));
        self.interface
            .access_raw_ap_registers(&self.ap, &accesses, values)?;

        // The error flags are valid once the last instruction has completed.
        let mut edscr = Edscr(values[values.len() - 1]);
        let start = Instant::now();
        while !edscr.ite() {
            if start.elapsed() > OPERATION_TIMEOUT {
                return Err(ArmError::Timeout);
            }
            edscr = self.edscr()?;
        }
        Ok(edscr)
    }

    /// Writes `data` to DBGDTRRX one word at a time in memory access mode, and returns EDSCR
    /// as read after the last word.
    fn write_in_memory_access_mode(&mut self, data: &[u8]) -> Result<Edscr, ArmError> {
        self.or_leave(|banked| {
            let (words, _) = data.as_chunks::<4>();
            let writes = words
                .iter()
                .map(|word| (Self::DTRRX, Some(u32::from_le_bytes(*word))));
            let mut edscr = banked.transfer(writes, &mut [0])?;

            edscr.set_ma(false);
            banked
                .interface
                .write_raw_ap_register(&banked.ap, Self::EDSCR, edscr.into())?;
            Ok(edscr)
        })
    }

    /// Fills `data` from DBGDTRTX one word at a time in memory access mode, and returns EDSCR
    /// as read after the last word. DBGDTRTX must hold the address of the first word.
    fn read_in_memory_access_mode(&mut self, data: &mut [u8]) -> Result<Edscr, ArmError> {
        self.or_leave(|banked| {
            let (words, _) = data.as_chunks_mut::<4>();
            let count = words.len();

            // Each read returns the content of DBGDTRTX and loads the next word, so the first
            // read returns the address. The last word is read outside memory access mode, where
            // a read does not load another word.
            let mut values = vec![0; count + 1];
            let reads = std::iter::repeat_n((Self::DTRTX, None), count);
            let mut edscr = banked.transfer(reads, &mut values)?;

            edscr.set_ma(false);
            let leave = [
                (Self::EDSCR, Some(edscr.into())),
                (Self::DTRTX, None),
                (Self::EDSCR, None),
            ];
            let mut tail = [0; 2];
            banked
                .interface
                .access_raw_ap_registers(&banked.ap, &leave, &mut tail)?;
            values[count] = tail[0];

            for (word, value) in words.iter_mut().zip(&values[1..]) {
                *word = value.to_le_bytes();
            }
            Ok(Edscr(tail[1]))
        })
    }
}

/// Errors for the ARMv8-A state machine
#[derive(thiserror::Error, Debug)]
pub enum Armv8aError {
    /// Invalid register number
    #[error("Register number {0} is not valid for ARMv8-A in {1}-bit mode")]
    InvalidRegisterNumber(u16, u16),

    /// Not halted
    #[error("Core is running but operation requires it to be halted")]
    NotHalted,

    /// Data Abort occurred
    #[error("A data abort occurred")]
    DataAbort,

    /// A word was written to DBGDTRRX before the core had read the previous one
    #[error("DBGDTRRX overrun: the core did not read a word before the next one was written")]
    DccOverrun,

    /// DBGDTRTX was read before the core had written the next word
    #[error("DBGDTRTX underrun: a word was read before the core had written it")]
    DccUnderrun,
}

/// When in 32-bit mode the two words have to be placed in swapped
fn prep_instr_for_itr_32(instruction: u32) -> u32 {
    ((instruction & 0xFFFF) << 16) | ((instruction & 0xFFFF_0000) >> 16)
}

/// Interface for interacting with an ARMv8-A core
pub struct Armv8a<'probe> {
    memory: Box<dyn ArmMemoryInterface + 'probe>,

    state: &'probe mut CortexARState,

    /// The state of the core that is the same for every architecture.
    common: &'probe mut CommonCoreState,

    base_address: u64,

    cti_address: u64,

    sequence: Arc<dyn ArmDebugSequence>,

    num_breakpoints: Option<u32>,
}

impl<'probe> Armv8a<'probe> {
    pub(crate) fn new(
        mut memory: Box<dyn ArmMemoryInterface + 'probe>,
        state: &'probe mut CortexARState,
        common: &'probe mut CommonCoreState,
        base_address: u64,
        cti_address: u64,
        sequence: Arc<dyn ArmDebugSequence>,
    ) -> Result<Self, Error> {
        if !state.initialized() {
            // determine current state
            let address = Edscr::get_mmio_address_from_base(base_address)?;
            let edscr = Edscr(memory.read_word_32(address)?);

            tracing::debug!("State when connecting: {:x?}", edscr);

            let core_state = if edscr.halted() {
                let reason = edscr.halt_reason();

                tracing::debug!("Core was halted when connecting, reason: {:?}", reason);

                CoreStatus::Halted(reason)
            } else {
                CoreStatus::Running
            };

            common.set_status(core_state);
            state.is_64_bit = edscr.currently_64_bit();
            // Always 32 FP regs for v8-a
            state.fp_reg_count = 32;
        }

        let mut core = Self {
            memory,
            state,
            common,
            base_address,
            cti_address,
            sequence,
            num_breakpoints: None,
        };

        if !core.state.initialized() {
            core.reset_register_cache();
            core.state.initialize();
        }

        Ok(core)
    }

    /// Execute an instruction
    fn execute_instruction(&mut self, instruction: u32) -> Result<Edscr, Error> {
        if !self.common.status.is_halted() {
            return Err(Error::Arm(Armv8aError::NotHalted.into()));
        }

        let mut final_instruction = instruction;

        if !self.state.is_64_bit {
            // ITR 32-bit instruction encoding requires swapping the half words
            final_instruction = prep_instr_for_itr_32(instruction)
        }

        // Run instruction
        let address = Editr::get_mmio_address_from_base(self.base_address)?;
        self.memory.write_word_32(address, final_instruction)?;

        // Wait for completion
        let address = Edscr::get_mmio_address_from_base(self.base_address)?;
        let mut edscr = Edscr(self.memory.read_word_32(address)?);

        let start = Instant::now();
        while !edscr.ite() {
            if start.elapsed() > OPERATION_TIMEOUT {
                return Err(Error::Arm(ArmError::Timeout));
            }
            edscr = Edscr(self.memory.read_word_32(address)?);
        }

        // Check if we had any aborts, if so clear them and fail
        if edscr.err() || edscr.a() {
            let address = Edrcr::get_mmio_address_from_base(self.base_address)?;
            let mut edrcr = Edrcr(0);
            edrcr.set_cse(true);

            self.memory.write_word_32(address, edrcr.into())?;

            return Err(Error::Arm(Armv8aError::DataAbort.into()));
        }

        Ok(edscr)
    }

    /// Execute an instruction on the CPU and return the result
    fn execute_instruction_with_result_32(&mut self, instruction: u32) -> Result<u32, Error> {
        // Run instruction
        let mut edscr = self.execute_instruction(instruction)?;

        // Wait for TXfull
        let start = Instant::now();
        while !edscr.txfull() {
            if start.elapsed() > OPERATION_TIMEOUT {
                return Err(Error::Timeout);
            }
            let address = Edscr::get_mmio_address_from_base(self.base_address)?;
            edscr = Edscr(self.memory.read_word_32(address)?);
        }

        // Read result
        let address = Dbgdtrtx::get_mmio_address_from_base(self.base_address)?;
        let result = self.memory.read_word_32(address)?;

        Ok(result)
    }

    /// Execute an instruction on the CPU and return the result
    fn execute_instruction_with_result_64(&mut self, instruction: u32) -> Result<u64, Error> {
        // Run instruction
        let mut edscr = self.execute_instruction(instruction)?;

        // Wait for TXfull
        let start = Instant::now();
        while !edscr.txfull() {
            if start.elapsed() > OPERATION_TIMEOUT {
                return Err(Error::Timeout);
            }
            let address = Edscr::get_mmio_address_from_base(self.base_address)?;
            edscr = Edscr(self.memory.read_word_32(address)?);
        }

        // Read result
        let address = Dbgdtrrx::get_mmio_address_from_base(self.base_address)?;
        let mut result: u64 = (self.memory.read_word_32(address)? as u64) << 32;

        let address = Dbgdtrtx::get_mmio_address_from_base(self.base_address)?;
        result |= self.memory.read_word_32(address)? as u64;

        Ok(result)
    }

    fn execute_instruction_with_input_32(
        &mut self,
        instruction: u32,
        value: u32,
    ) -> Result<(), Error> {
        // Move value
        let address = Dbgdtrrx::get_mmio_address_from_base(self.base_address)?;
        self.memory.write_word_32(address, value)?;

        // Wait for RXfull
        let address = Edscr::get_mmio_address_from_base(self.base_address)?;
        let mut edscr = Edscr(self.memory.read_word_32(address)?);

        let start = Instant::now();
        while !edscr.rxfull() {
            if start.elapsed() > OPERATION_TIMEOUT {
                return Err(Error::Timeout);
            }
            edscr = Edscr(self.memory.read_word_32(address)?);
        }

        // Run instruction
        self.execute_instruction(instruction)?;

        Ok(())
    }

    fn execute_instruction_with_input_64(
        &mut self,
        instruction: u32,
        value: u64,
    ) -> Result<(), Error> {
        // Move value
        let high_word = (value >> 32) as u32;
        let low_word = (value & 0xFFFF_FFFF) as u32;

        let address = Dbgdtrtx::get_mmio_address_from_base(self.base_address)?;
        self.memory.write_word_32(address, high_word)?;

        let address = Dbgdtrrx::get_mmio_address_from_base(self.base_address)?;
        self.memory.write_word_32(address, low_word)?;

        // Wait for RXfull
        let address = Edscr::get_mmio_address_from_base(self.base_address)?;
        let mut edscr = Edscr(self.memory.read_word_32(address)?);

        let start = Instant::now();
        while !edscr.rxfull() {
            if start.elapsed() > OPERATION_TIMEOUT {
                return Err(Error::Timeout);
            }
            edscr = Edscr(self.memory.read_word_32(address)?);
        }

        // Run instruction
        self.execute_instruction(instruction)?;

        Ok(())
    }

    /// Makes the breakpoints on the word at the program counter match a single halfword, if the
    /// core is in Thumb state.
    ///
    /// Without this, a breakpoint on the lower halfword can also halt the core on the upper one,
    /// and the core can not leave the upper one.
    fn narrow_breakpoints_at_pc(&mut self) -> Result<bool, Error> {
        let Some(pc) = thumb_pc(self)? else {
            return Ok(false);
        };
        let mut narrowed = false;

        for (unit, address) in self.hw_breakpoints()?.into_iter().enumerate() {
            if address != Some(u64::from(pc & !0b11)) {
                continue;
            }
            let bp_control_addr =
                Dbgbcr::get_mmio_address_from_base(self.base_address)? + (unit * 16) as u64;
            let mut bp_control = Dbgbcr(self.memory.read_word_32(bp_control_addr)?);
            if bp_control.bt() == 0 && bp_control.bas() == BAS_WORD {
                bp_control.set_bas(BAS_LOWER_HALFWORD);
                self.memory
                    .write_word_32(bp_control_addr, bp_control.into())?;
                narrowed = true;
            }
        }
        Ok(narrowed)
    }

    fn reset_register_cache(&mut self) {
        self.state.stepped_thumb_address = None;
        self.common.registers.discard();
    }

    fn writeback_registers_aarch32(&mut self) -> Result<(), Error> {
        // Update SP, PC, CPSR first since they clobber the GP registers
        let writeback_iter = (15u16..=16).chain(17u16..=48).chain(0u16..=14);

        for i in writeback_iter {
            let register = RegisterId(i);
            if self.common.registers.is_dirty(register)
                && let Some(val) = self.common.registers.known(register)
            {
                match i {
                    0..=14 => {
                        let instruction = build_mrc(14, 0, i, 0, 5, 0);

                        self.execute_instruction_with_input_32(instruction, val.try_into()?)?;
                    }
                    15 => {
                        // Move val to r0
                        let instruction = build_mrc(14, 0, 0, 0, 5, 0);

                        self.execute_instruction_with_input_32(instruction, val.try_into()?)?;

                        // Arm A-profile Architecture Registers
                        //   AArch32 Registers
                        //     DLR, Debug Link Register
                        //
                        // In Debug state, holds the address to restart from.
                        //
                        // https://developer.arm.com/documentation/ddi0601/2025-03/AArch32-Registers/DLR--Debug-Link-Register
                        let instruction = build_mcr(15, 3, 0, 4, 5, 1);
                        self.execute_instruction(instruction)?;
                    }
                    17..=48 => {
                        // Move value to r0, r1
                        let value: u64 = val.try_into()?;
                        let low_word = value as u32;
                        let high_word = (value >> 32) as u32;

                        let instruction = build_mrc(14, 0, 0, 0, 5, 0);
                        self.execute_instruction_with_input_32(instruction, low_word)?;

                        let instruction = build_mrc(14, 0, 1, 0, 5, 0);
                        self.execute_instruction_with_input_32(instruction, high_word)?;

                        // VMOV
                        let instruction = build_vmov(0, 0, 1, i - 17);
                        self.execute_instruction(instruction)?;
                    }
                    _ => {
                        panic!("Logic missing for writeback of register {i}");
                    }
                }
            }
        }

        Ok(())
    }

    fn writeback_registers_aarch64(&mut self) -> Result<(), Error> {
        // Update SP, PC, CPSR, FP first since they clobber the GP registers
        let writeback_iter = (31u16..=33).chain(34u16..=65).chain(0u16..=30);

        for i in writeback_iter {
            let register = RegisterId(i);
            if self.common.registers.is_dirty(register)
                && let Some(val) = self.common.registers.known(register)
            {
                match i {
                    0..=30 => {
                        self.set_reg_value(i, val.try_into()?)?;
                    }
                    31 => {
                        // Move val to r0
                        self.set_reg_value(0, val.try_into()?)?;

                        // MSR SP_EL0, X0
                        let instruction = aarch64::build_msr(3, 0, 4, 1, 0, 0);
                        self.execute_instruction(instruction)?;
                    }
                    32 => {
                        // Move val to r0
                        self.set_reg_value(0, val.try_into()?)?;

                        // MSR DLR_EL0, X0
                        let instruction = aarch64::build_msr(3, 3, 4, 5, 1, 0);
                        self.execute_instruction(instruction)?;
                    }
                    34..=65 => {
                        let val: u128 = val.try_into()?;

                        // Move lower word to r0
                        self.set_reg_value(0, val as u64)?;

                        // INS v<x>.d[0], x0
                        let instruction = aarch64::build_ins_gp_to_fp(i - 34, 0, 0);
                        self.execute_instruction(instruction)?;

                        // Move upper word to r0
                        self.set_reg_value(0, (val >> 64) as u64)?;

                        // INS v<x>.d[0], x0
                        let instruction = aarch64::build_ins_gp_to_fp(i - 34, 0, 1);
                        self.execute_instruction(instruction)?;
                    }
                    _ => {
                        panic!("Logic missing for writeback of register {i}");
                    }
                }
            }
        }

        Ok(())
    }

    /// Sync any updated registers back to the core
    fn writeback_registers(&mut self) -> Result<(), Error> {
        if self.state.is_64_bit {
            self.writeback_registers_aarch64()?;
        } else {
            self.writeback_registers_aarch32()?;
        }

        self.reset_register_cache();

        Ok(())
    }

    /// Save register if needed before it gets clobbered by instruction execution
    fn prepare_for_clobber(&mut self, reg: u16) -> Result<(), Error> {
        let register = RegisterId(reg);
        self.read_core_reg(register)?;
        self.common.registers.mark_dirty(register);

        Ok(())
    }

    fn set_reg_value(&mut self, reg: u16, value: u64) -> Result<(), Error> {
        if self.state.is_64_bit {
            // MRS DBGDTR_EL0, X<n>
            let instruction = aarch64::build_mrs(2, 3, 0, 4, 0, reg);

            self.execute_instruction_with_input_64(instruction, value)
        } else {
            let value = valid_32bit_address(value)?;

            let instruction = build_mrc(14, 0, reg, 0, 5, 0);

            self.execute_instruction_with_input_32(instruction, value)
        }
    }

    fn ack_cti_halt(&mut self) -> Result<(), Error> {
        let mut ack = CtiIntack(0);
        ack.set_ack(0, 1);

        let address = CtiIntack::get_mmio_address_from_base(self.cti_address)?;
        self.memory.write_word_32(address, ack.into())?;

        let start = Instant::now();
        loop {
            let address = CtiTrigoutstatus::get_mmio_address_from_base(self.cti_address)?;
            let trig_status = CtiTrigoutstatus(self.memory.read_word_32(address)?);

            if trig_status.status(0) == 0 {
                break;
            }
            if start.elapsed() > OPERATION_TIMEOUT {
                return Err(Error::Timeout);
            }
        }

        Ok(())
    }

    fn read_core_reg_32(&mut self, reg_num: u16) -> Result<RegisterValue, Error> {
        // Generate instruction to extract register
        match reg_num {
            0..=14 => {
                // r0-r14, valid
                // MCR p14, 0, <Rd>, c0, c5, 0 ; Write DBGDTRTXint Register
                let instruction = build_mcr(14, 0, reg_num, 0, 5, 0);

                let reg_value = self.execute_instruction_with_result_32(instruction)?;

                Ok(reg_value.into())
            }
            15 => {
                // PC, must access via r0
                self.prepare_for_clobber(0)?;

                // MRC p15, 3, r0, c4, c5, 1 ; Read DLR to r0
                let instruction = build_mrc(15, 3, 0, 4, 5, 1);
                self.execute_instruction(instruction)?;

                // Read from r0
                let instruction = build_mcr(14, 0, 0, 0, 5, 0);
                let pc = self.execute_instruction_with_result_32(instruction)?;

                Ok(pc.into())
            }
            16 => {
                // CPSR, must access via r0
                self.prepare_for_clobber(0)?;

                // MRC c15, 3, r0, c4, c5, 0
                let instruction = build_mrc(15, 3, 0, 4, 5, 0);
                self.execute_instruction(instruction)?;

                // Read from r0
                let instruction = build_mcr(14, 0, 0, 0, 5, 0);
                let cpsr = self.execute_instruction_with_result_32(instruction)?;

                Ok(cpsr.into())
            }
            17..=48 => {
                // Access via r0, r1
                self.prepare_for_clobber(0)?;
                self.prepare_for_clobber(1)?;

                // VMOV r0, r1, <reg>
                let instruction = build_vmov(1, 0, 1, reg_num - 17);
                self.execute_instruction(instruction)?;

                // Read from r0
                let instruction = build_mcr(14, 0, 0, 0, 5, 0);
                let mut value = self.execute_instruction_with_result_32(instruction)? as u64;

                // Read from r1
                let instruction = build_mcr(14, 0, 1, 0, 5, 0);
                value |= (self.execute_instruction_with_result_32(instruction)? as u64) << 32;

                Ok(value.into())
            }
            49 => {
                // Access via r0
                self.prepare_for_clobber(0)?;

                // VMRS r0, FPSCR
                let instruction = build_vmrs(0, 1);
                self.execute_instruction(instruction)?;

                // Read from r0
                let instruction = build_mcr(14, 0, 0, 0, 5, 0);
                let value = self.execute_instruction_with_result_32(instruction)?;

                Ok(value.into())
            }
            _ => Err(Error::Arm(
                Armv8aError::InvalidRegisterNumber(reg_num, 32).into(),
            )),
        }
    }

    fn read_core_reg_64(&mut self, reg_num: u16) -> Result<RegisterValue, Error> {
        match reg_num {
            0..=30 => {
                // GP register

                // MSR DBGDTR_EL0, X<n>
                let instruction = aarch64::build_msr(2, 3, 0, 4, 0, reg_num);

                let reg_value = self.execute_instruction_with_result_64(instruction)?;

                Ok(reg_value.into())
            }
            31 => {
                // SP
                self.prepare_for_clobber(0)?;

                // MRS X0, SP_EL0
                let instruction = aarch64::build_mrs(3, 0, 4, 1, 0, 0);
                self.execute_instruction(instruction)?;

                // Read from x0
                let instruction = aarch64::build_msr(2, 3, 0, 4, 0, 0);
                let sp = self.execute_instruction_with_result_64(instruction)?;

                Ok(sp.into())
            }
            32 => {
                // PC, must access via x0
                self.prepare_for_clobber(0)?;

                // MRS X0, DLR_EL0
                let instruction = aarch64::build_mrs(3, 3, 4, 5, 1, 0);
                self.execute_instruction(instruction)?;

                // Read from x0
                let instruction = aarch64::build_msr(2, 3, 0, 4, 0, 0);
                let pc = self.execute_instruction_with_result_64(instruction)?;

                Ok(pc.into())
            }
            33 => {
                // PSR
                self.prepare_for_clobber(0)?;

                // MRS X0, DSPSR_EL0
                let instruction = aarch64::build_mrs(3, 3, 4, 5, 0, 0);
                self.execute_instruction(instruction)?;

                // Read from x0
                let instruction = aarch64::build_msr(2, 3, 0, 4, 0, 0);
                let psr: u32 = self.execute_instruction_with_result_64(instruction)? as u32;

                Ok(psr.into())
            }
            34..=65 => {
                // v0-v31
                self.prepare_for_clobber(0)?;

                // MOV x0, v<x>.d[0]
                let instruction = aarch64::build_ins_fp_to_gp(0, reg_num - 34, 0);
                self.execute_instruction(instruction)?;

                // Read from x0
                let instruction = aarch64::build_msr(2, 3, 0, 4, 0, 0);
                let mut value: u128 = self.execute_instruction_with_result_64(instruction)? as u128;

                // MOV x0, v<x>.d[1]
                let instruction = aarch64::build_ins_fp_to_gp(0, reg_num - 34, 1);
                self.execute_instruction(instruction)?;

                // Read from x0
                let instruction = aarch64::build_msr(2, 3, 0, 4, 0, 0);
                value |= (self.execute_instruction_with_result_64(instruction)? as u128) << 64;

                Ok(value.into())
            }
            66 => {
                // FPSR
                self.prepare_for_clobber(0)?;

                // MRS X0, FPSR
                let instruction = aarch64::build_mrs(3, 3, 4, 4, 1, 0);
                self.execute_instruction(instruction)?;

                // Read from x0
                let instruction = aarch64::build_msr(2, 3, 0, 4, 0, 0);
                let fpsr: u32 = self.execute_instruction_with_result_64(instruction)? as u32;

                Ok(fpsr.into())
            }
            67 => {
                // FPCR
                self.prepare_for_clobber(0)?;

                // MRS X0, FPCR
                let instruction = aarch64::build_mrs(3, 3, 4, 4, 0, 0);
                self.execute_instruction(instruction)?;

                // Read from x0
                let instruction = aarch64::build_msr(2, 3, 0, 4, 0, 0);
                let fpcr: u32 = self.execute_instruction_with_result_64(instruction)? as u32;

                Ok(fpcr.into())
            }
            _ => Err(Error::Arm(
                Armv8aError::InvalidRegisterNumber(reg_num, 64).into(),
            )),
        }
    }

    fn with_core_halted<F, R>(&mut self, f: F) -> Result<R, Error>
    where
        F: FnOnce(&mut Self) -> Result<R, Error>,
    {
        // save halt status
        let original_halt_status = self.common.status.is_halted();
        if !original_halt_status {
            self.halt(Duration::from_millis(100))?;
        }

        let result = f(self);

        // restore halt status
        if !original_halt_status {
            self.resume()?;
        }
        result
    }

    fn read_cpu_memory_aarch32_32(&mut self, address: u64) -> Result<u32, Error> {
        let address = valid_32bit_address(address)?;

        self.with_core_halted(|armv8a| {
            // Save r0, r1
            armv8a.prepare_for_clobber(0)?;
            armv8a.prepare_for_clobber(1)?;

            // Load r0 with the address to read from
            armv8a.set_reg_value(0, address.into())?;

            // Read data to r1 - LDR r1, [r0], #4
            let instruction = build_ldr(1, 0, 4);

            armv8a.execute_instruction(instruction)?;

            // Move from r1 to transfer buffer - MCR p14, 0, r1, c0, c5, 0
            let instruction = build_mcr(14, 0, 1, 0, 5, 0);
            armv8a.execute_instruction_with_result_32(instruction)
        })
    }

    fn read_cpu_memory_aarch64_bytes(
        &mut self,
        address: u64,
        data: &mut [u8],
    ) -> Result<(), Error> {
        self.with_core_halted(|armv8a| {
            // Save x0, x1
            armv8a.prepare_for_clobber(0)?;
            armv8a.prepare_for_clobber(1)?;

            // Load x0 with the address to read from
            armv8a.set_reg_value(0, address)?;

            for d in data {
                // Read data to w1 - LDRB w1, [x0], #1
                let instruction = aarch64::build_ldrb(1, 0, 1);

                armv8a.execute_instruction(instruction)?;

                // MSR DBGDTRTX_EL0, X1
                let instruction = aarch64::build_msr(2, 3, 0, 5, 0, 1);
                *d = armv8a.execute_instruction_with_result_32(instruction)? as u8;
            }

            Ok(())
        })
    }

    fn read_cpu_memory_aarch64_32(&mut self, address: u64) -> Result<u32, Error> {
        self.with_core_halted(|armv8a| {
            // Save x0, x1
            armv8a.prepare_for_clobber(0)?;
            armv8a.prepare_for_clobber(1)?;

            // Load x0 with the address to read from
            armv8a.set_reg_value(0, address)?;

            // Read data to w1 - LDR w1, [x0], #4
            let instruction = aarch64::build_ldrw(1, 0, 4);

            armv8a.execute_instruction(instruction)?;

            // MSR DBGDTRTX_EL0, X1
            let instruction = aarch64::build_msr(2, 3, 0, 5, 0, 1);
            armv8a.execute_instruction_with_result_32(instruction)
        })
    }

    fn read_cpu_memory_aarch64_64(&mut self, address: u64) -> Result<u64, Error> {
        self.with_core_halted(|armv8a| {
            // Save x0, x1
            armv8a.prepare_for_clobber(0)?;
            armv8a.prepare_for_clobber(1)?;

            // Load x0 with the address to read from
            armv8a.set_reg_value(0, address)?;

            // Read data to x1 - LDR x1, [x0], #8
            let instruction = aarch64::build_ldr(1, 0, 8);

            armv8a.execute_instruction(instruction)?;

            // MSR DBGDTR_EL0, X1
            let instruction = aarch64::build_msr(2, 3, 0, 4, 0, 1);
            armv8a.execute_instruction_with_result_64(instruction)
        })
    }

    fn write_cpu_memory_aarch32_32(&mut self, address: u64, data: u32) -> Result<(), Error> {
        let address = valid_32bit_address(address)?;
        self.with_core_halted(|armv8a| {
            // Save r0, r1
            armv8a.prepare_for_clobber(0)?;
            armv8a.prepare_for_clobber(1)?;

            // Load r0 with the address to write to
            armv8a.set_reg_value(0, address.into())?;
            armv8a.set_reg_value(1, data.into())?;

            // Write data to memory - STR r1, [r0], #4
            let instruction = build_str(1, 0, 4);

            armv8a.execute_instruction(instruction)?;
            Ok(())
        })
    }

    fn write_cpu_memory_aarch64_32(&mut self, address: u64, data: u32) -> Result<(), Error> {
        self.with_core_halted(|armv8a| {
            // Save x0, x1
            armv8a.prepare_for_clobber(0)?;
            armv8a.prepare_for_clobber(1)?;

            // Load x0 with the address to write to
            armv8a.set_reg_value(0, address)?;
            armv8a.set_reg_value(1, data.into())?;

            // Write data to memory - STR x1, [x0], #4
            let instruction = aarch64::build_strw(1, 0, 4);

            armv8a.execute_instruction(instruction)?;
            Ok(())
        })
    }

    fn write_cpu_memory_aarch64_64(&mut self, address: u64, data: u64) -> Result<(), Error> {
        self.with_core_halted(|armv8a| {
            // Save x0, x1
            armv8a.prepare_for_clobber(0)?;
            armv8a.prepare_for_clobber(1)?;

            // Load x0 with the address to write to
            armv8a.set_reg_value(0, address)?;
            armv8a.set_reg_value(1, data)?;

            // Write data to memory - STR x1, [x0], #8
            let instruction = aarch64::build_str(1, 0, 8);

            armv8a.execute_instruction(instruction)?;
            Ok(())
        })
    }

    /// Selects DBGDTRRX, EDSCR and DBGDTRTX with TAR, so that they are accessible through the
    /// banked data registers.
    fn banked_access(&mut self) -> Result<BankedAccess<'_>, Error> {
        let address = Dbgdtrrx::get_mmio_address_from_base(self.base_address)?;
        let ap = self.memory.fully_qualified_address();
        let interface = self.memory.get_arm_debug_interface()?;

        if address > u64::from(u32::MAX) {
            interface.write_raw_ap_register(&ap, TAR2::ADDRESS, (address >> 32) as u32)?;
        }
        interface.write_raw_ap_register(&ap, TAR::ADDRESS, address as u32)?;

        Ok(BankedAccess { interface, ap })
    }

    fn write_cpu_memory_fast(&mut self, address: u64, data: &[u8]) -> Result<(), Error> {
        self.with_core_halted(|armv8a| {
            let (prefix, aligned, suffix) = armv8a.aligned_to_32(address, data);
            let mut address = address;

            // write unaligned part
            for d in prefix {
                armv8a.write_word_8(address, *d)?;
                address += 1;
            }

            // write aligned part
            armv8a.write_cpu_memory_fast_inner(address, aligned)?;
            address += u64::try_from(aligned.len()).unwrap();

            // write unaligned part
            for d in suffix {
                armv8a.write_word_8(address, *d)?;
                address += 1;
            }

            Ok(())
        })
    }

    /// Fast data download method
    /// ref. ARM DDI 0487D.a, K9-7312, Figure K9-1 Fast data download in AArch64 state
    fn write_cpu_memory_fast_inner(&mut self, address: u64, data: &[u8]) -> Result<(), Error> {
        // assume only call from write_cpu_memory_fast
        if data.is_empty() {
            return Ok(());
        }
        if !data.len().is_multiple_of(4) || !address.is_multiple_of(4) {
            return Err(MemoryNotAlignedError {
                address,
                alignment: 4,
            }
            .into());
        }

        // ref. ARM DDI 0600B.a shared/debug/dccanditr/DBGDTRRX_EL0 pseudocode
        // x0/r0 will be used for the address, and x1/r1 is clobbered.
        self.prepare_for_clobber(0)?;
        self.prepare_for_clobber(1)?;

        // Load x0/r0 with the address to write to.
        self.set_reg_value(0, address)?;

        // With EDSCR.MA=1, any write to DBGDTRRX turns into:
        // AArch64:
        //  "MRS X1,DBGDTRRX_EL0"
        //  "STR W1,[X0],#4"
        // AArch32:
        //  "MRS R1,DBGDTRRXint"
        //  "STR R1,[R0],#4"
        let edscr = self.banked_access()?.write_in_memory_access_mode(data)?;
        self.check_memory_access_error(edscr)
    }

    /// Checks `edscr` for an error from a transfer in memory access mode, and clears it.
    fn check_memory_access_error(&mut self, edscr: Edscr) -> Result<(), Error> {
        if !edscr.err() {
            return Ok(());
        }

        // clear error flag
        let edrcr_address = Edrcr::get_mmio_address_from_base(self.base_address)?;
        let mut edrcr = Edrcr(0);
        edrcr.set_cse(true);
        self.memory.write_word_32(edrcr_address, edrcr.into())?;

        let error = if edscr.rxo() {
            Armv8aError::DccOverrun
        } else if edscr.txu() {
            Armv8aError::DccUnderrun
        } else {
            Armv8aError::DataAbort
        };
        Err(Error::Arm(ArmError::Armv8a(error)))
    }

    /// Splits an access of `len` bytes at `address` into the size of the unaligned prefix and
    /// the size of the 32-bit aligned main section. The remaining bytes are the unaligned suffix.
    ///
    /// An access that does not reach the next word boundary is entirely prefix.
    fn aligned_to_32_split_offset(address: u64, len: usize) -> (usize, usize) {
        // bytes up to the next word boundary without exceeding 32-bits.
        let unaligned_prefix_size = usize::from(address.wrapping_neg() as u8 % 4).min(len);
        let word_aligned_size = (len - unaligned_prefix_size) & !0x03;

        (unaligned_prefix_size, word_aligned_size)
    }

    fn aligned_to_32_mut<'a>(
        &self,
        address: u64,
        data: &'a mut [u8],
    ) -> (&'a mut [u8], &'a mut [u8], &'a mut [u8]) {
        // take out 32-bit aligned part
        let (unaligned_prefix_size, word_aligned_size) =
            Self::aligned_to_32_split_offset(address, data.len());

        // take out 32-bit aligned part
        let (prefix, rest) = data.split_at_mut(unaligned_prefix_size);
        let (aligned, suffix) = rest.split_at_mut(word_aligned_size);
        (prefix, aligned, suffix)
    }

    fn aligned_to_32<'a>(&self, address: u64, data: &'a [u8]) -> (&'a [u8], &'a [u8], &'a [u8]) {
        // take out 32-bit aligned part
        let (unaligned_prefix_size, word_aligned_size) =
            Self::aligned_to_32_split_offset(address, data.len());

        // take out 32-bit aligned part
        let (prefix, rest) = data.split_at(unaligned_prefix_size);
        let (aligned, suffix) = rest.split_at(word_aligned_size);
        (prefix, aligned, suffix)
    }

    fn read_cpu_memory_fast(&mut self, address: u64, data: &mut [u8]) -> Result<(), Error> {
        self.with_core_halted(|armv8a| {
            let (prefix, aligned, suffix) = armv8a.aligned_to_32_mut(address, data);
            let mut address = address;

            // read unaligned part
            armv8a.read_cpu_memory_bytes(address, prefix)?;
            address += u64::try_from(prefix.len()).unwrap();

            // read aligned part
            armv8a.read_cpu_memory_fast_inner(address, aligned)?;
            address += u64::try_from(aligned.len()).unwrap();

            // read unaligned part
            armv8a.read_cpu_memory_bytes(address, suffix)
        })
    }

    /// Reads the bytes before or after the word-aligned part of a block.
    fn read_cpu_memory_bytes(&mut self, address: u64, data: &mut [u8]) -> Result<(), Error> {
        if data.is_empty() {
            return Ok(());
        }
        if self.state.is_64_bit {
            return self.read_cpu_memory_aarch64_bytes(address, data);
        }

        for (offset, byte) in (0..).zip(data) {
            *byte = self.read_word_8(address + offset)?;
        }
        Ok(())
    }

    /// Fast data upload method, for both AArch64 and AArch32 state
    /// ref. ARM DDI 0487D.a, K9-7313, Figure K9-2 Fast data upload in AArch64 state
    fn read_cpu_memory_fast_inner(&mut self, address: u64, data: &mut [u8]) -> Result<(), Error> {
        if data.is_empty() {
            return Ok(());
        }
        if !data.len().is_multiple_of(4) || !address.is_multiple_of(4) {
            return Err(MemoryNotAlignedError {
                address,
                alignment: 4,
            }
            .into());
        }

        // ref. ARM DDI 0600B.a shared/debug/dccanditr/DBGDTRRX_EL0 pseudocode
        // x0/r0 will be used for the address, and x1/r1 is clobbered.
        self.prepare_for_clobber(0)?;
        self.prepare_for_clobber(1)?;

        // Load x0 with the address to read from
        self.set_reg_value(0, address)?;

        // Copy the address to DBGDTRTX: "MSR DBGDTR_EL0, X0" in AArch64 state,
        // "MCR p14, 0, R0, c0, c5, 0" in AArch32 state.
        let prime_instruction = if self.state.is_64_bit {
            aarch64::build_msr(2, 3, 0, 4, 0, 0)
        } else {
            prep_instr_for_itr_32(build_mcr(14, 0, 0, 0, 5, 0))
        };
        let editr_address = Editr::get_mmio_address_from_base(self.base_address)?;
        self.memory
            .write_word_32(editr_address, prime_instruction)?;

        // wait for TXfull == 1
        let edscr_address = Edscr::get_mmio_address_from_base(self.base_address)?;
        let start = Instant::now();
        while !{
            if start.elapsed() > OPERATION_TIMEOUT {
                return Err(Error::Timeout);
            }
            Edscr(self.memory.read_word_32(edscr_address)?)
        }
        .txfull()
        {}

        let edscr = self.banked_access()?.read_in_memory_access_mode(data)?;
        self.check_memory_access_error(edscr)
    }

    fn set_core_status(&mut self, new_status: CoreStatus) {
        super::update_core_status(&mut self.memory, self.common, new_status);
    }
}

impl CoreDriver for Armv8a<'_> {
    fn read_core_reg(&mut self, address: RegisterId) -> Result<RegisterValue, Error> {
        let reg_num = address.0;

        // check cache
        if let Some(value) = self.common.registers.known(address) {
            return Ok(value);
        }

        let result = if self.state.is_64_bit {
            self.read_core_reg_64(reg_num)
        } else {
            self.read_core_reg_32(reg_num)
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
        // The numbers match what GDB defines.
        let (current_mode, last_register) = if self.state.is_64_bit {
            // 31 general purpose registers, SP, PC, PSR, 32 FP registers, FPSR, FPCR
            (64, 67)
        } else {
            // 16 general purpose registers, CPSR, 32 FP registers, FPSCR
            (32, 49)
        };

        if reg_num > last_register {
            return Err(Error::Arm(
                Armv8aError::InvalidRegisterNumber(reg_num, current_mode).into(),
            ));
        }
        self.common.registers.store_dirty(address, value);
        if address == self.program_counter().id() && self.common.status.is_halted() {
            self.common.pc_written = true;
        }

        Ok(())
    }

    fn write_is_exact(&self, address: RegisterId) -> bool {
        // X0 to X30, or R0 to R12: SP and LR are banked in the 32-bit state.
        let last_register = if self.state.is_64_bit { 30 } else { 12 };
        address.0 <= last_register
    }

    fn registers(&self) -> &'static CoreRegisters {
        if self.state.is_64_bit {
            &AARCH64_CORE_REGISTERS
        } else {
            &AARCH32_WITH_FP_32_CORE_REGISTERS
        }
    }

    fn program_counter(&self) -> &'static CoreRegister {
        if self.state.is_64_bit {
            &super::registers::aarch64::PC
        } else {
            &super::registers::cortex_m::PC
        }
    }

    fn frame_pointer(&self) -> &'static CoreRegister {
        if self.state.is_64_bit {
            &super::registers::aarch64::FP
        } else {
            &super::registers::cortex_m::FP
        }
    }

    fn stack_pointer(&self) -> &'static CoreRegister {
        if self.state.is_64_bit {
            &super::registers::aarch64::SP
        } else {
            &super::registers::cortex_m::SP
        }
    }

    fn return_address(&self) -> &'static CoreRegister {
        if self.state.is_64_bit {
            &super::registers::aarch64::RA
        } else {
            &super::registers::cortex_m::RA
        }
    }

    fn architecture(&self) -> Architecture {
        Architecture::Arm
    }

    fn core_type(&self) -> CoreType {
        CoreType::Armv8a
    }

    fn instruction_set(&mut self) -> Result<InstructionSet, Error> {
        if self.state.is_64_bit {
            Ok(InstructionSet::A64)
        } else {
            let cpsr: u32 = self.read_core_reg(RegisterId(16))?.try_into()?;

            // CPSR bit 5 - T - Thumb mode
            match (cpsr >> 5) & 1 {
                1 => Ok(InstructionSet::Thumb2),
                _ => Ok(InstructionSet::A32),
            }
        }
    }

    fn fpu_support(&mut self) -> Result<bool, crate::error::Error> {
        // Always available for v8-a
        Ok(true)
    }

    fn floating_point_register_count(&mut self) -> Result<usize, crate::error::Error> {
        // Always available for v8-a
        Ok(self.state.fp_reg_count)
    }

    fn is_64_bit(&self) -> bool {
        self.state.is_64_bit
    }

    fn common_state(&self) -> &CommonCoreState {
        self.common
    }

    fn common_state_mut(&mut self) -> &mut CommonCoreState {
        self.common
    }

    fn wait_for_core_halted(&mut self, timeout: Duration) -> Result<(), Error> {
        // Wait until halted state is active again.
        let start = Instant::now();

        while !self.core_halted()? {
            if start.elapsed() >= timeout {
                return Err(Error::Arm(ArmError::Timeout));
            }
            // Wait a bit before polling again.
            std::thread::sleep(Duration::from_millis(1));
        }

        Ok(())
    }

    fn core_halted(&mut self) -> Result<bool, Error> {
        let address = Edscr::get_mmio_address_from_base(self.base_address)?;
        let edscr = Edscr(self.memory.read_word_32(address)?);
        if !edscr.halted() {
            self.common.set_not_halted();
            self.reset_register_cache();
        }

        Ok(edscr.halted())
    }

    fn status(&mut self) -> Result<crate::core::CoreStatus, Error> {
        // determine current state
        let address = Edscr::get_mmio_address_from_base(self.base_address)?;
        let edscr = Edscr(self.memory.read_word_32(address)?);

        if edscr.halted() {
            let reason = edscr.halt_reason();

            self.set_core_status(CoreStatus::Halted(reason));
            self.state.is_64_bit = edscr.currently_64_bit();

            return Ok(CoreStatus::Halted(reason));
        }
        // Core is neither halted nor sleeping, so we assume it is running.
        if self.common.status.is_halted() {
            tracing::warn!("Core is running, but we expected it to be halted");
        }

        // The core can leave the halt without the debugger, for example through a reset.
        self.reset_register_cache();
        self.set_core_status(CoreStatus::Running);

        Ok(CoreStatus::Running)
    }

    fn clear_false_halt(&mut self) -> Result<bool, Error> {
        // The halt reason of a hardware breakpoint has no known cause.
        if self.status()? != CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Unknown)) {
            return Ok(false);
        }
        Ok(is_next_to_breakpoint(self)? && self.narrow_breakpoints_at_pc()?)
    }

    fn halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error> {
        if !matches!(self.common.status, CoreStatus::Halted(_)) {
            // Ungate halt CTI channel
            let mut cti_gate = CtiGate(0);
            cti_gate.set_en(0, 1);

            let address = CtiGate::get_mmio_address_from_base(self.cti_address)?;
            self.memory.write_word_32(address, cti_gate.into())?;

            // Pulse it
            let mut pulse = CtiApppulse(0);
            pulse.set_apppulse(0, 1);

            let address = CtiApppulse::get_mmio_address_from_base(self.cti_address)?;
            self.memory.write_word_32(address, pulse.into())?;

            // Wait for halt
            self.wait_for_core_halted(timeout)?;

            // Reset our cached values
            self.reset_register_cache();
        }

        // Update core status
        let _ = self.status()?;

        // Gate halt channel
        let cti_gate = CtiGate(0);

        let address = CtiGate::get_mmio_address_from_base(self.cti_address)?;
        self.memory.write_word_32(address, cti_gate.into())?;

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

        self.narrow_breakpoints_at_pc()?;

        // set writeback values
        self.writeback_registers()?;

        self.ack_cti_halt()?;

        // Ungate restart CTI channel
        let mut cti_gate = CtiGate(0);
        cti_gate.set_en(1, 1);

        let address = CtiGate::get_mmio_address_from_base(self.cti_address)?;
        self.memory.write_word_32(address, cti_gate.into())?;

        // Pulse it
        let mut pulse = CtiApppulse(0);
        pulse.set_apppulse(1, 1);

        let address = CtiApppulse::get_mmio_address_from_base(self.cti_address)?;
        self.memory.write_word_32(address, pulse.into())?;

        // Wait for ack
        let address = Edprsr::get_mmio_address_from_base(self.base_address)?;

        let start = Instant::now();
        loop {
            let edprsr = Edprsr(self.memory.read_word_32(address)?);
            if edprsr.sdr() {
                break;
            }
            if start.elapsed() > OPERATION_TIMEOUT {
                return Err(Error::Timeout);
            }
        }

        // Recompute / verify current state
        self.set_core_status(CoreStatus::Running);
        let _ = self.status()?;

        // Gate restart channel
        let cti_gate = CtiGate(0);

        let address = CtiGate::get_mmio_address_from_base(self.cti_address)?;
        self.memory.write_word_32(address, cti_gate.into())?;

        Ok(())
    }

    fn reset(&mut self) -> Result<(), Error> {
        self.sequence.reset_system(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            crate::CoreType::Armv8a,
            Some(self.base_address),
        )?;

        // Reset our cached values
        self.reset_register_cache();

        // Recompute / verify current state
        self.set_core_status(CoreStatus::Running);
        let _ = self.status()?;

        Ok(())
    }

    fn reset_and_halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error> {
        self.sequence.reset_catch_set(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            crate::CoreType::Armv8a,
            Some(self.base_address),
        )?;
        self.sequence.reset_system(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            crate::CoreType::Armv8a,
            Some(self.base_address),
        )?;

        // Release from reset
        self.sequence.reset_catch_clear(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            crate::CoreType::Armv8a,
            Some(self.base_address),
        )?;

        self.wait_for_core_halted(timeout)?;

        // Update core status
        let _ = self.status()?;

        // Reset our cached values
        self.reset_register_cache();

        // try to read the program counter
        let pc_value = self.read_core_reg(self.program_counter().into())?;

        // get pc
        Ok(CoreInformation {
            pc: pc_value.try_into()?,
        })
    }

    fn step_instruction(&mut self) -> Result<CoreInformation, Error> {
        let thumb_address = thumb_pc(self)?;

        // Load EDECR, set SS bit for step mode
        let edecr_address = Edecr::get_mmio_address_from_base(self.base_address)?;
        let mut edecr = Edecr(self.memory.read_word_32(edecr_address)?);

        edecr.set_ss(true);
        self.memory.write_word_32(edecr_address, edecr.into())?;

        // Resume and wait for halt
        let stepped = self
            .resume()
            .and_then(|()| self.wait_for_core_halted(Duration::from_millis(100)));
        self.state.stepped_thumb_address = thumb_address;
        stepped?;

        // Reset EDECR
        edecr.set_ss(false);
        self.memory.write_word_32(edecr_address, edecr.into())?;

        // `resume` can record the core as running before the step completes.
        self.status()?;

        // try to read the program counter
        let pc_value = self.read_core_reg(self.program_counter().into())?;

        // get pc
        Ok(CoreInformation {
            pc: pc_value.try_into()?,
        })
    }

    fn breakpoint_instruction_size(&mut self) -> Result<Option<usize>, Error> {
        if !matches!(
            self.common.status,
            CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Software))
        ) {
            return Ok(None);
        }
        super::instruction_size_at_pc(self, is_hlt_instruction)
    }

    fn available_breakpoint_units(&mut self) -> Result<u32, Error> {
        if self.num_breakpoints.is_none() {
            let address = Eddfr::get_mmio_address_from_base(self.base_address)?;
            let eddfr = Eddfr(self.memory.read_word_32(address)?);

            self.num_breakpoints = Some(eddfr.brps() + 1);
        }
        Ok(self.num_breakpoints.unwrap())
    }

    /// See docs on the [`CoreDriver::hw_breakpoints`] trait
    fn hw_breakpoints(&mut self) -> Result<Vec<Option<u64>>, Error> {
        let mut breakpoints = vec![];
        let num_hw_breakpoints = self.available_breakpoint_units()? as usize;

        for bp_unit_index in 0..num_hw_breakpoints {
            let bp_value_addr = Dbgbvr::get_mmio_address_from_base(self.base_address)?
                + (bp_unit_index * 16) as u64;
            let mut bp_value = self.memory.read_word_32(bp_value_addr)? as u64;
            bp_value |= (self.memory.read_word_32(bp_value_addr + 4)? as u64) << 32;

            let bp_control_addr = Dbgbcr::get_mmio_address_from_base(self.base_address)?
                + (bp_unit_index * 16) as u64;
            let bp_control = Dbgbcr(self.memory.read_word_32(bp_control_addr)?);

            if bp_control.e() {
                let offset = breakpoint_offset(bp_control.bas());
                breakpoints.push(Some(bp_value + u64::from(offset)));
            } else {
                breakpoints.push(None);
            }
        }
        Ok(breakpoints)
    }

    fn enable_breakpoints(&mut self, _state: bool) -> Result<(), Error> {
        // Breakpoints are always on with v7-A
        Ok(())
    }

    fn set_hw_breakpoint(&mut self, bp_unit_index: usize, addr: u64) -> Result<(), Error> {
        let bp_value_addr =
            Dbgbvr::get_mmio_address_from_base(self.base_address)? + (bp_unit_index * 16) as u64;
        let bp_control_addr =
            Dbgbcr::get_mmio_address_from_base(self.base_address)? + (bp_unit_index * 16) as u64;
        let addr_low = addr as u32;
        let addr_high = (addr >> 32) as u32;
        let stepped_in_thumb_state = self.state.stepped_thumb_address.map(u64::from) == Some(addr);
        let mut bp_control = Dbgbcr(0);

        // Breakpoint type - address match
        bp_control.set_bt(0b0000);
        // Match on all modes
        bp_control.set_hmc(true);
        bp_control.set_pmc(0b11);
        bp_control.set_bas(if stepped_in_thumb_state {
            // Do not widen a breakpoint that was removed for the step.
            thumb_byte_address_select(addr_low)
        } else {
            byte_address_select(addr_low)
        });
        // Enable
        bp_control.set_e(true);

        self.memory.write_word_32(bp_value_addr, addr_low & !0b11)?;
        self.memory.write_word_32(bp_value_addr + 4, addr_high)?;
        self.memory
            .write_word_32(bp_control_addr, bp_control.into())?;

        Ok(())
    }

    fn clear_hw_breakpoint(&mut self, bp_unit_index: usize) -> Result<(), Error> {
        let bp_value_addr =
            Dbgbvr::get_mmio_address_from_base(self.base_address)? + (bp_unit_index * 16) as u64;
        let bp_control_addr =
            Dbgbcr::get_mmio_address_from_base(self.base_address)? + (bp_unit_index * 16) as u64;

        self.memory.write_word_32(bp_value_addr, 0)?;
        self.memory.write_word_32(bp_value_addr + 4, 0)?;
        self.memory.write_word_32(bp_control_addr, 0)?;

        Ok(())
    }

    fn hw_breakpoints_enabled(&self) -> bool {
        true
    }

    #[tracing::instrument(skip(self))]
    fn reset_catch_set(&mut self) -> Result<(), Error> {
        self.sequence.reset_catch_set(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            CoreType::Armv8a,
            Some(self.base_address),
        )?;

        Ok(())
    }

    #[tracing::instrument(skip(self))]
    fn reset_catch_clear(&mut self) -> Result<(), Error> {
        self.sequence.reset_catch_clear(
            &mut ArmCoreInterface::new(&mut *self.memory, self.common),
            CoreType::Armv8a,
            Some(self.base_address),
        )?;

        Ok(())
    }

    #[tracing::instrument(skip(self))]
    fn debug_core_stop(&mut self) -> Result<(), Error> {
        if matches!(self.common.status, CoreStatus::Halted(_)) {
            // We may have clobbered registers we wrote during debugging
            // Best effort attempt to put them back before we exit
            self.writeback_registers()?;
        }

        self.sequence
            .debug_core_stop(&mut *self.memory, CoreType::Armv8a)?;

        Ok(())
    }
}

impl MemoryInterface for Armv8a<'_> {
    fn supports_native_64bit_access(&mut self) -> bool {
        self.state.is_64_bit
    }

    fn read_word_64(&mut self, address: u64) -> Result<u64, Error> {
        if self.state.is_64_bit {
            self.read_cpu_memory_aarch64_64(address)
        } else {
            let mut ret = self.read_cpu_memory_aarch32_32(address)? as u64;
            ret |= (self.read_cpu_memory_aarch32_32(address + 4)? as u64) << 32;

            Ok(ret)
        }
    }

    fn read_word_32(&mut self, address: u64) -> Result<u32, Error> {
        if self.state.is_64_bit {
            self.read_cpu_memory_aarch64_32(address)
        } else {
            self.read_cpu_memory_aarch32_32(address)
        }
    }

    fn read_word_16(&mut self, address: u64) -> Result<u16, Error> {
        // Find the word this is in and its byte offset
        let byte_offset = address % 4;
        let word_start = address - byte_offset;

        // Read the word
        let data = self.read_word_32(word_start)?;

        // Return the byte
        Ok((data >> (byte_offset * 8)) as u16)
    }

    fn read_word_8(&mut self, address: u64) -> Result<u8, Error> {
        // Find the word this is in and its byte offset
        let byte_offset = address % 4;
        let word_start = address - byte_offset;

        // Read the word
        let data = self.read_word_32(word_start)?;

        // Return the byte
        Ok(data.to_le_bytes()[byte_offset as usize])
    }

    fn read_64(&mut self, address: u64, data: &mut [u64]) -> Result<(), Error> {
        let (_prefix, data, _suffix) = unsafe { data.align_to_mut::<u8>() };
        self.read_cpu_memory_fast(address, data)?;

        Ok(())
    }

    fn read_32(&mut self, address: u64, data: &mut [u32]) -> Result<(), Error> {
        let (_prefix, data, _suffix) = unsafe { data.align_to_mut::<u8>() };
        self.read_cpu_memory_fast(address, data)?;

        Ok(())
    }

    fn read_16(&mut self, address: u64, data: &mut [u16]) -> Result<(), Error> {
        let (_prefix, data, _suffix) = unsafe { data.align_to_mut::<u8>() };
        self.read_cpu_memory_fast(address, data)?;

        Ok(())
    }

    fn read_8(&mut self, address: u64, data: &mut [u8]) -> Result<(), Error> {
        self.read_cpu_memory_fast(address, data)?;

        Ok(())
    }

    fn write_word_64(&mut self, address: u64, data: u64) -> Result<(), Error> {
        if self.state.is_64_bit {
            self.write_cpu_memory_aarch64_64(address, data)
        } else {
            let low_word = data as u32;
            let high_word = (data >> 32) as u32;

            self.write_cpu_memory_aarch32_32(address, low_word)?;
            self.write_cpu_memory_aarch32_32(address + 4, high_word)
        }
    }

    fn write_word_32(&mut self, address: u64, data: u32) -> Result<(), Error> {
        if self.state.is_64_bit {
            self.write_cpu_memory_aarch64_32(address, data)
        } else {
            self.write_cpu_memory_aarch32_32(address, data)
        }
    }

    fn write_word_16(&mut self, address: u64, data: u16) -> Result<(), Error> {
        // Find the word this is in and its byte offset
        let byte_offset = address % 4;
        let word_start = address - byte_offset;

        // Get the current word value
        let mut word = self.read_word_32(word_start)?;

        // patch the word into it
        word &= !(0xFFFFu32 << (byte_offset * 8));
        word |= (data as u32) << (byte_offset * 8);

        self.write_word_32(word_start, word)
    }

    fn write_word_8(&mut self, address: u64, data: u8) -> Result<(), Error> {
        // Find the word this is in and its byte offset
        let byte_offset = address % 4;
        let word_start = address - byte_offset;

        // Get the current word value
        let current_word = self.read_word_32(word_start)?;
        let mut word_bytes = current_word.to_le_bytes();
        word_bytes[byte_offset as usize] = data;

        self.write_word_32(word_start, u32::from_le_bytes(word_bytes))
    }

    fn write_64(&mut self, address: u64, data: &[u64]) -> Result<(), Error> {
        // Note that the fast write path splits data into 32-bit words and does not guarantee 64-bit bus accesses.
        let (_prefix, data, _suffix) = unsafe { data.align_to::<u8>() };
        self.write_cpu_memory_fast(address, data)?;

        Ok(())
    }

    fn write_32(&mut self, address: u64, data: &[u32]) -> Result<(), Error> {
        let (_prefix, data, _suffix) = unsafe { data.align_to::<u8>() };
        self.write_cpu_memory_fast(address, data)?;

        Ok(())
    }

    fn write_16(&mut self, address: u64, data: &[u16]) -> Result<(), Error> {
        let (_prefix, data, _suffix) = unsafe { data.align_to::<u8>() };
        self.write_cpu_memory_fast(address, data)?;

        Ok(())
    }

    fn write_8(&mut self, address: u64, data: &[u8]) -> Result<(), Error> {
        self.write_cpu_memory_fast(address, data)?;

        Ok(())
    }

    fn supports_8bit_transfers(&self) -> Result<bool, Error> {
        Ok(false)
    }

    fn flush(&mut self) -> Result<(), Error> {
        // Nothing to do - this runs through the CPU which automatically handles any caching
        Ok(())
    }
}

/// Whether `instruction` is an `HLT`. `BRK` and `BKPT` raise an exception on ARMv8-A instead of
/// halting the core.
fn is_hlt_instruction(instruction_set: InstructionSet, instruction: u32) -> bool {
    match instruction_set {
        InstructionSet::A64 => instruction & 0xFFE0_001F == 0xD440_0000,
        InstructionSet::A32 => instruction & 0xFFF0_00F0 == 0xE100_0070,
        InstructionSet::Thumb2 => instruction & 0xFFC0 == 0xBA80,
        _ => false,
    }
}

#[cfg(test)]
mod test {
    use crate::architecture::arm::sequences::DefaultArmSequence;

    use super::*;
    use crate::architecture::arm::core::mock::{MockProbe, RecordingDap};

    const TEST_BASE_ADDRESS: u64 = 0x8000_1000;
    const TEST_CTI_ADDRESS: u64 = 0x8000_2000;

    fn add_status_expectations(probe: &mut MockProbe, halted: bool) {
        add_status_expectations_with_width(probe, halted, false);
    }

    fn add_64_bit_status_expectations(probe: &mut MockProbe, halted: bool) {
        add_status_expectations_with_width(probe, halted, true);
    }

    fn add_status_expectations_with_width(probe: &mut MockProbe, halted: bool, is_64_bit: bool) {
        let mut edscr = Edscr(0);
        edscr.set_status(if halted { 0b010011 } else { 0b000010 });
        if is_64_bit {
            edscr.set_rw(0b1111);
        }
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
    }

    fn add_read_reg_expectations(probe: &mut MockProbe, reg: u16, value: u32) {
        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            prep_instr_for_itr_32(build_mcr(14, 0, reg, 0, 5, 0)),
        );
        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_txfull(true);

        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
        probe.expected_read(
            Dbgdtrtx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            value,
        );
    }

    fn add_read_reg_64_expectations(probe: &mut MockProbe, reg: u16, value: u64) {
        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            aarch64::build_msr(2, 3, 0, 4, 0, reg),
        );
        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_txfull(true);

        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
        probe.expected_read(
            Dbgdtrrx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            (value >> 32) as u32,
        );
        probe.expected_read(
            Dbgdtrtx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            value as u32,
        );
    }

    fn add_read_pc_expectations(probe: &mut MockProbe, value: u32) {
        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_txfull(true);

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            prep_instr_for_itr_32(build_mrc(15, 3, 0, 4, 5, 1)),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
        add_read_reg_expectations(probe, 0, value);
    }

    fn add_read_pc_64_expectations(probe: &mut MockProbe, value: u64) {
        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_txfull(true);

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            aarch64::build_mrs(3, 3, 4, 5, 1, 0),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
        add_read_reg_64_expectations(probe, 0, value);
    }

    fn add_read_cpsr_expectations(probe: &mut MockProbe, value: u32) {
        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_txfull(true);

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            prep_instr_for_itr_32(build_mrc(15, 3, 0, 4, 5, 0)),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
        add_read_reg_expectations(probe, 0, value);
    }

    fn add_read_cpsr_64_expectations(probe: &mut MockProbe, value: u32) {
        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_txfull(true);

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            aarch64::build_mrs(3, 3, 4, 5, 0, 0),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
        add_read_reg_64_expectations(probe, 0, value.into());
    }

    fn add_halt_expectations(probe: &mut MockProbe) {
        let mut cti_gate = CtiGate(0);
        cti_gate.set_en(0, 1);

        probe.expected_write(
            CtiGate::get_mmio_address_from_base(TEST_CTI_ADDRESS).unwrap(),
            cti_gate.into(),
        );

        let mut pulse = CtiApppulse(0);
        pulse.set_apppulse(0, 1);

        probe.expected_write(
            CtiApppulse::get_mmio_address_from_base(TEST_CTI_ADDRESS).unwrap(),
            pulse.into(),
        );
    }

    fn add_halt_cleanup_expectations(probe: &mut MockProbe) {
        let cti_gate = CtiGate(0);

        probe.expected_write(
            CtiGate::get_mmio_address_from_base(TEST_CTI_ADDRESS).unwrap(),
            cti_gate.into(),
        );
    }

    fn add_resume_expectations(probe: &mut MockProbe) {
        let mut ack = CtiIntack(0);
        ack.set_ack(0, 1);

        probe.expected_write(
            CtiIntack::get_mmio_address_from_base(TEST_CTI_ADDRESS).unwrap(),
            ack.into(),
        );

        let status = CtiTrigoutstatus(0);
        probe.expected_read(
            CtiTrigoutstatus::get_mmio_address_from_base(TEST_CTI_ADDRESS).unwrap(),
            status.into(),
        );

        let mut cti_gate = CtiGate(0);
        cti_gate.set_en(1, 1);
        probe.expected_write(
            CtiGate::get_mmio_address_from_base(TEST_CTI_ADDRESS).unwrap(),
            cti_gate.into(),
        );

        let mut pulse = CtiApppulse(0);
        pulse.set_apppulse(1, 1);
        probe.expected_write(
            CtiApppulse::get_mmio_address_from_base(TEST_CTI_ADDRESS).unwrap(),
            pulse.into(),
        );

        let mut edprsr = Edprsr(0);
        edprsr.set_sdr(true);
        probe.expected_read(
            Edprsr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edprsr.into(),
        );
    }

    fn add_resume_cleanup_expectations(probe: &mut MockProbe) {
        let cti_gate = CtiGate(0);
        probe.expected_write(
            CtiGate::get_mmio_address_from_base(TEST_CTI_ADDRESS).unwrap(),
            cti_gate.into(),
        );
    }

    fn add_idr_expectations(probe: &mut MockProbe, bp_count: u32) {
        let mut eddfr = Eddfr(0);
        eddfr.set_brps(bp_count - 1);
        probe.expected_read(
            Eddfr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            eddfr.into(),
        );
    }

    fn add_set_r0_expectation(probe: &mut MockProbe, value: u32) {
        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_rxfull(true);

        probe.expected_write(
            Dbgdtrrx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            value,
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            prep_instr_for_itr_32(build_mrc(14, 0, 0, 0, 5, 0)),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
    }

    fn add_set_x0_expectation(probe: &mut MockProbe, value: u64) {
        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_rxfull(true);

        probe.expected_write(
            Dbgdtrtx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            (value >> 32) as u32,
        );
        probe.expected_write(
            Dbgdtrrx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            value as u32,
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            aarch64::build_mrs(2, 3, 0, 4, 0, 0),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
    }

    fn add_read_memory_expectations(probe: &mut MockProbe, address: u64, value: u32) {
        add_set_r0_expectation(probe, address as u32);

        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_txfull(true);

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            prep_instr_for_itr_32(build_ldr(1, 0, 4)),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            prep_instr_for_itr_32(build_mcr(14, 0, 1, 0, 5, 0)),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
        probe.expected_read(
            Dbgdtrtx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            value,
        );
    }

    fn add_read_memory_aarch64_expectations(probe: &mut MockProbe, address: u64, value: u32) {
        add_set_x0_expectation(probe, address);

        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_txfull(true);

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            aarch64::build_ldrw(1, 0, 4),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        probe.expected_write(
            Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            aarch64::build_msr(2, 3, 0, 5, 0, 1),
        );
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );
        probe.expected_read(
            Dbgdtrtx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            value,
        );
    }

    #[test]
    fn armv8a_new() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);

        // Add expectations
        add_status_expectations(&mut probe, true);

        let mock_mem = Box::new(probe) as _;

        let mut state = CortexARState::new();

        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        let core = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert!(!core.state.is_64_bit);
    }

    #[test]
    fn armv8a_core_halted() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        let mut edscr = Edscr(0);
        edscr.set_status(0b000010);
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        edscr.set_status(0b010011);
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        // First read false, second read true
        assert!(!armv8a.core_halted().unwrap());
        assert!(armv8a.core_halted().unwrap());
    }

    #[test]
    fn armv8a_wait_for_core_halted() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        let mut edscr = Edscr(0);
        edscr.set_status(0b000010);
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        edscr.set_status(0b010011);
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        // Should halt on second read
        armv8a
            .wait_for_core_halted(Duration::from_millis(100))
            .unwrap();
    }

    #[test]
    fn armv8a_status_running() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        let mut edscr = Edscr(0);
        edscr.set_status(0b000010);
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert_eq!(CoreStatus::Running, armv8a.status().unwrap());
    }

    #[test]
    fn armv8a_status_halted() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        let mut edscr = Edscr(0);
        edscr.set_status(0b010011);
        probe.expected_read(
            Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            edscr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert_eq!(
            CoreStatus::Halted(crate::HaltReason::Request),
            armv8a.status().unwrap()
        );
    }

    #[test]
    fn armv8a_read_core_reg_common() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        // Read register
        add_read_reg_expectations(&mut probe, 2, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        // First read will hit expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(2)).unwrap()
        );

        // Second read will cache, no new expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(2)).unwrap()
        );
    }

    #[test]
    fn armv8a_read_core_reg_common_64() {
        const REG_VALUE: u64 = 0xFFFF_EEEE_0000_ABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_64_bit_status_expectations(&mut probe, true);

        // Read register
        add_read_reg_64_expectations(&mut probe, 2, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        // First read will hit expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(2)).unwrap()
        );

        // Second read will cache, no new expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(2)).unwrap()
        );
    }

    #[test]
    fn armv8a_read_core_reg_pc() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        // Read PC
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_pc_expectations(&mut probe, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        // First read will hit expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(15)).unwrap()
        );

        // Second read will cache, no new expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(15)).unwrap()
        );
    }

    #[test]
    fn armv8a_read_core_64_reg_pc() {
        const REG_VALUE: u64 = 0xFFFF_EEEE_0000_ABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_64_bit_status_expectations(&mut probe, true);

        // Read PC
        add_read_reg_64_expectations(&mut probe, 0, 0);
        add_read_pc_64_expectations(&mut probe, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        // First read will hit expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(32)).unwrap()
        );

        // Second read will cache, no new expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(32)).unwrap()
        );
    }

    #[test]
    fn armv8a_read_core_reg_cpsr() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        // Read CPSR
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_cpsr_expectations(&mut probe, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        // First read will hit expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(16)).unwrap()
        );

        // Second read will cache, no new expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(16)).unwrap()
        );
    }

    #[test]
    fn armv8a_read_core_64_reg_cpsr() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_64_bit_status_expectations(&mut probe, true);

        // Read CPSR
        add_read_reg_64_expectations(&mut probe, 0, 0);
        add_read_cpsr_64_expectations(&mut probe, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        // First read will hit expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(33)).unwrap()
        );

        // Second read will cache, no new expectations
        assert_eq!(
            RegisterValue::from(REG_VALUE),
            armv8a.read_core_reg(RegisterId(33)).unwrap()
        );
    }

    #[test]
    fn armv8a_halt() {
        const REG_VALUE: u32 = 0xABCD;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, false);

        // Write halt request
        add_halt_expectations(&mut probe);

        // Wait for halted
        add_status_expectations(&mut probe, true);

        // Read status
        add_status_expectations(&mut probe, true);
        add_halt_cleanup_expectations(&mut probe);

        // Read PC
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_pc_expectations(&mut probe, REG_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        // Verify PC
        assert_eq!(
            REG_VALUE as u64,
            armv8a.halt(Duration::from_millis(100)).unwrap().pc
        );
    }

    #[test]
    fn armv8a_resume() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        // Read the instruction set state
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_cpsr_expectations(&mut probe, 0);
        add_set_r0_expectation(&mut probe, 0);

        // Write resume request
        add_resume_expectations(&mut probe);

        // Read status
        add_status_expectations(&mut probe, false);

        add_resume_cleanup_expectations(&mut probe);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        armv8a.resume().unwrap();
    }

    #[test]
    fn armv8a_step_records_a_halt_that_comes_after_the_resume() {
        let edecr = Edecr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap();
        let mut single_step = Edecr(0);
        single_step.set_ss(true);

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        add_status_expectations(&mut probe, true);

        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_cpsr_expectations(&mut probe, 0);

        probe.expected_read(edecr, 0);
        probe.expected_write(edecr, single_step.into());
        add_set_r0_expectation(&mut probe, 0);
        add_resume_expectations(&mut probe);
        add_status_expectations(&mut probe, false);
        add_resume_cleanup_expectations(&mut probe);
        add_status_expectations(&mut probe, true);
        probe.expected_write(edecr, 0);

        add_status_expectations(&mut probe, true);
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_pc_expectations(&mut probe, 0x2004);

        let mut armv8a = Armv8a::new(
            Box::new(probe),
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert_eq!(armv8a.step_instruction().unwrap().pc, 0x2004);
        assert!(armv8a.common.status.is_halted());
    }

    #[test]
    fn armv8a_available_breakpoint_units() {
        const BP_COUNT: u32 = 4;
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        // Read breakpoint count
        add_idr_expectations(&mut probe, BP_COUNT);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert_eq!(BP_COUNT, armv8a.available_breakpoint_units().unwrap());
    }

    #[test]
    fn armv8a_hw_breakpoints() {
        const BP_COUNT: u32 = 4;
        const BP1: u64 = 0x2346;
        const BP2: u64 = 0x8000_0000;
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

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
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4,
            0,
        );
        probe.expected_read(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            upper_halfword.into(),
        );

        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 16,
            BP2 as u32,
        );
        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4 + 16,
            0,
        );
        probe.expected_read(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 16,
            1,
        );

        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + (2 * 16),
            0,
        );
        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4 + (2 * 16),
            0,
        );
        probe.expected_read(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + (2 * 16),
            0,
        );

        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + (3 * 16),
            0,
        );
        probe.expected_read(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4 + (3 * 16),
            0,
        );
        probe.expected_read(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + (3 * 16),
            0,
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        let results = armv8a.hw_breakpoints().unwrap();
        assert_eq!(Some(BP1), results[0]);
        assert_eq!(Some(BP2), results[1]);
        assert_eq!(None, results[2]);
        assert_eq!(None, results[3]);
    }

    #[test]
    fn armv8a_set_hw_breakpoint() {
        const BP_VALUE: u64 = 0x2346;
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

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
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4,
            0,
        );
        probe.expected_write(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            dbgbcr.into(),
        );

        // A word aligned address matches the whole word
        dbgbcr.set_bas(0b1111);
        probe.expected_write(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 16,
            0x2344,
        );
        probe.expected_write(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 16 + 4,
            0,
        );
        probe.expected_write(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 16,
            dbgbcr.into(),
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        armv8a.set_hw_breakpoint(0, BP_VALUE).unwrap();
        armv8a.set_hw_breakpoint(1, 0x2344).unwrap();
    }

    #[test]
    fn armv8a_clear_hw_breakpoint() {
        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        // Update BP value and control
        probe.expected_write(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            0,
        );
        probe.expected_write(
            Dbgbvr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap() + 4,
            0,
        );
        probe.expected_write(
            Dbgbcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
            0,
        );

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        armv8a.clear_hw_breakpoint(0).unwrap();
    }

    #[test]
    fn armv8a_read_word_32() {
        const MEMORY_VALUE: u32 = 0xBA5EBA11;
        const MEMORY_ADDRESS: u64 = 0x12345678;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        // Read memory
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_reg_expectations(&mut probe, 1, 0);

        add_read_memory_expectations(&mut probe, MEMORY_ADDRESS, MEMORY_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert_eq!(MEMORY_VALUE, armv8a.read_word_32(MEMORY_ADDRESS).unwrap());
    }

    #[test]
    fn armv8a_read_word_32_aarch64() {
        const MEMORY_VALUE: u32 = 0xBA5EBA11;
        const MEMORY_ADDRESS: u64 = 0x12345678;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_64_bit_status_expectations(&mut probe, true);

        // Read memory
        add_read_reg_64_expectations(&mut probe, 0, 0);
        add_read_reg_64_expectations(&mut probe, 1, 0);

        add_read_memory_aarch64_expectations(&mut probe, MEMORY_ADDRESS, MEMORY_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert_eq!(MEMORY_VALUE, armv8a.read_word_32(MEMORY_ADDRESS).unwrap());
    }

    #[test]
    fn armv8a_read_word_8() {
        const MEMORY_VALUE: u32 = 0xBA5EBA11;
        const MEMORY_ADDRESS: u64 = 0x12345679;
        const MEMORY_WORD_ADDRESS: u64 = 0x12345678;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_status_expectations(&mut probe, true);

        // Read memory
        add_read_reg_expectations(&mut probe, 0, 0);
        add_read_reg_expectations(&mut probe, 1, 0);
        add_read_memory_expectations(&mut probe, MEMORY_WORD_ADDRESS, MEMORY_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert_eq!(0xBA, armv8a.read_word_8(MEMORY_ADDRESS).unwrap());
    }

    #[test]
    fn armv8a_read_word_aarch64_8() {
        const MEMORY_VALUE: u32 = 0xBA5EBA11;
        const MEMORY_ADDRESS: u64 = 0x12345679;
        const MEMORY_WORD_ADDRESS: u64 = 0x12345678;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_64_bit_status_expectations(&mut probe, true);

        // Read memory
        add_read_reg_64_expectations(&mut probe, 0, 0);
        add_read_reg_64_expectations(&mut probe, 1, 0);
        add_read_memory_aarch64_expectations(&mut probe, MEMORY_WORD_ADDRESS, MEMORY_VALUE);

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert_eq!(0xBA, armv8a.read_word_8(MEMORY_ADDRESS).unwrap());
    }

    /// Returns the (prefix, aligned, suffix) sizes for an access of `len` bytes at `address`.
    fn split_sizes(address: u64, len: usize) -> (usize, usize, usize) {
        let (prefix, aligned) = Armv8a::aligned_to_32_split_offset(address, len);
        (prefix, aligned, len - prefix - aligned)
    }

    #[test]
    fn armv8a_aligned_split_aligned() {
        assert_eq!(split_sizes(0x1000, 4), (0, 4, 0));
        assert_eq!(split_sizes(0x1000, 8), (0, 8, 0));
        assert_eq!(split_sizes(0x1000, 6), (0, 4, 2));
        assert_eq!(split_sizes(0x1000, 3), (0, 0, 3));
    }

    #[test]
    fn armv8a_aligned_split_unaligned_within_one_word() {
        assert_eq!(split_sizes(0x1001, 1), (1, 0, 0));
        assert_eq!(split_sizes(0x1001, 2), (2, 0, 0));
        assert_eq!(split_sizes(0x1001, 3), (3, 0, 0));
        assert_eq!(split_sizes(0x1002, 1), (1, 0, 0));
        assert_eq!(split_sizes(0x1002, 2), (2, 0, 0));
        assert_eq!(split_sizes(0x1003, 1), (1, 0, 0));
    }

    #[test]
    fn armv8a_aligned_split_unaligned_crossing_one_boundary() {
        assert_eq!(split_sizes(0x1003, 2), (1, 0, 1));
        assert_eq!(split_sizes(0x1001, 4), (3, 0, 1));
        assert_eq!(split_sizes(0x1002, 5), (2, 0, 3));
        assert_eq!(split_sizes(0x1002, 6), (2, 4, 0));
    }

    #[test]
    fn armv8a_aligned_split_unaligned_several_words() {
        assert_eq!(split_sizes(0x1001, 12), (3, 8, 1));
        assert_eq!(split_sizes(0x1003, 10), (1, 8, 1));
        assert_eq!(split_sizes(0x1002, 13), (2, 8, 3));
    }

    #[test]
    fn armv8a_aligned_split_zero_length() {
        for address in 0x1000..0x1004 {
            assert_eq!(split_sizes(address, 0), (0, 0, 0));
        }
    }

    #[test]
    fn armv8a_aligned_split_end_of_address_space() {
        assert_eq!(split_sizes(u64::MAX, 1), (1, 0, 0));
        assert_eq!(split_sizes(u64::MAX - 3, 4), (0, 4, 0));
    }

    #[test]
    fn armv8a_aligned_split_invariants() {
        for address in 0x1000..0x1008u64 {
            for len in 0..20 {
                let (prefix, aligned, suffix) = split_sizes(address, len);
                let to_boundary = usize::try_from(address.next_multiple_of(4) - address).unwrap();

                assert_eq!(prefix, to_boundary.min(len), "{address:#x}+{len}");
                assert_eq!(aligned % 4, 0, "{address:#x}+{len}");
                assert!(suffix < 4, "{address:#x}+{len}");
                if aligned + suffix > 0 {
                    let rest = address + u64::try_from(prefix).unwrap();
                    assert!(rest.is_multiple_of(4), "{address:#x}+{len}");
                }
            }
        }
    }

    #[test]
    fn armv8a_read_8_aarch64_unaligned_within_word() {
        const MEMORY_ADDRESS: u64 = 0x12345679;
        const MEMORY_VALUE: [u8; 2] = [0xBA, 0x5E];

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        // Add expectations
        add_64_bit_status_expectations(&mut probe, true);

        // Read memory one byte at a time
        add_read_reg_64_expectations(&mut probe, 0, 0);
        add_read_reg_64_expectations(&mut probe, 1, 0);
        add_set_x0_expectation(&mut probe, MEMORY_ADDRESS);

        let mut edscr = Edscr(0);
        edscr.set_ite(true);
        edscr.set_txfull(true);

        for value in MEMORY_VALUE {
            probe.expected_write(
                Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
                aarch64::build_ldrb(1, 0, 1),
            );
            probe.expected_read(
                Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
                edscr.into(),
            );
            probe.expected_write(
                Editr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
                aarch64::build_msr(2, 3, 0, 5, 0, 1),
            );
            probe.expected_read(
                Edscr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
                edscr.into(),
            );
            probe.expected_read(
                Dbgdtrtx::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap(),
                value.into(),
            );
        }

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        let mut data = [0u8; 2];
        armv8a.read_8(MEMORY_ADDRESS, &mut data).unwrap();
        assert_eq!(data, MEMORY_VALUE);
    }

    #[test]
    fn armv8a_reports_dcc_overrun_and_underrun() {
        const ERR: u32 = 1 << 6;
        const TXU: u32 = 1 << 26;
        const RXO: u32 = 1 << 27;

        let mut probe = MockProbe::new(TEST_BASE_ADDRESS);
        let mut state = CortexARState::new();
        let mut common = CommonCoreState::for_test(CoreStatus::Unknown);

        add_status_expectations(&mut probe, true);

        // Each error is cleared.
        let mut edrcr = Edrcr(0);
        edrcr.set_cse(true);
        let edrcr_address = Edrcr::get_mmio_address_from_base(TEST_BASE_ADDRESS).unwrap();
        probe.expected_write(edrcr_address, edrcr.into());
        probe.expected_write(edrcr_address, edrcr.into());

        let mock_mem = Box::new(probe) as _;

        let mut armv8a = Armv8a::new(
            mock_mem,
            &mut state,
            &mut common,
            TEST_BASE_ADDRESS,
            TEST_CTI_ADDRESS,
            DefaultArmSequence::create(),
        )
        .unwrap();

        assert!(matches!(
            armv8a.check_memory_access_error(Edscr(ERR | RXO)),
            Err(Error::Arm(ArmError::Armv8a(Armv8aError::DccOverrun)))
        ));
        assert!(matches!(
            armv8a.check_memory_access_error(Edscr(ERR | TXU)),
            Err(Error::Arm(ArmError::Armv8a(Armv8aError::DccUnderrun)))
        ));
    }

    fn banked(dap: &mut RecordingDap) -> BankedAccess<'_> {
        BankedAccess {
            interface: dap,
            ap: FullyQualifiedApAddress::v1_with_default_dp(1),
        }
    }

    /// EDSCR with the last instruction complete: outside memory access mode, and in it.
    fn idle_and_ma() -> (u32, u32) {
        let mut idle = Edscr(0);
        idle.set_ite(true);
        let mut ma = idle;
        ma.set_ma(true);
        (idle.into(), ma.into())
    }

    #[test]
    fn a_memory_access_mode_write_sends_every_word_in_one_batch() {
        let (idle, ma) = idle_and_ma();
        // EDSCR before, and after the last word.
        let mut dap = RecordingDap::new(&[idle, ma]);

        let edscr = banked(&mut dap)
            .write_in_memory_access_mode(&[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0])
            .unwrap();

        assert_eq!(u32::from(edscr), idle);
        assert_eq!(
            dap.batches,
            vec![
                vec![(BD2::ADDRESS, None)],
                vec![
                    (BD2::ADDRESS, Some(ma)),
                    (BD0::ADDRESS, Some(1)),
                    (BD0::ADDRESS, Some(2)),
                    (BD0::ADDRESS, Some(3)),
                    (BD2::ADDRESS, None),
                ],
                vec![(BD2::ADDRESS, Some(idle))],
            ]
        );
    }

    #[test]
    fn a_memory_access_mode_read_collects_the_last_word_after_leaving() {
        let (idle, ma) = idle_and_ma();
        // EDSCR before; the address, two loaded words and EDSCR in memory access mode; the last
        // word and EDSCR after leaving.
        let mut dap = RecordingDap::new(&[idle, 0x2000_0000, 11, 22, ma, 33, idle]);
        let mut data = [0; 12];

        let edscr = banked(&mut dap)
            .read_in_memory_access_mode(&mut data)
            .unwrap();

        assert_eq!(data, [11, 0, 0, 0, 22, 0, 0, 0, 33, 0, 0, 0]);
        assert_eq!(u32::from(edscr), idle);
        assert_eq!(
            dap.batches,
            vec![
                vec![(BD2::ADDRESS, None)],
                vec![
                    (BD2::ADDRESS, Some(ma)),
                    (BD3::ADDRESS, None),
                    (BD3::ADDRESS, None),
                    (BD3::ADDRESS, None),
                    (BD2::ADDRESS, None),
                ],
                vec![
                    (BD2::ADDRESS, Some(idle)),
                    (BD3::ADDRESS, None),
                    (BD2::ADDRESS, None),
                ],
            ]
        );
    }

    #[test]
    fn a_failed_transfer_leaves_memory_access_mode() {
        let (idle, ma) = idle_and_ma();
        // EDSCR before the transfer, and when memory access mode is left.
        let mut dap = RecordingDap::new(&[idle, ma]);
        dap.failing_batch = Some(1);

        let error = banked(&mut dap)
            .write_in_memory_access_mode(&[1, 0, 0, 0])
            .unwrap_err();

        assert!(matches!(error, ArmError::Probe(_)), "{error:?}");
        assert_eq!(dap.batches.last(), Some(&vec![(BD2::ADDRESS, Some(idle))]));
    }

    #[test]
    fn recognises_hlt_in_each_instruction_set() {
        for (instruction_set, instruction, expected) in [
            (InstructionSet::A64, 0xD440_0000, true),  // hlt #0
            (InstructionSet::A64, 0xD45E_0000, true),  // hlt #0xf000
            (InstructionSet::A64, 0xD420_0000, false), // brk #0
            (InstructionSet::A64, 0xD503_201F, false), // nop
            (InstructionSet::A32, 0xE10F_0070, true),  // hlt #0xf000
            (InstructionSet::A32, 0xE120_0070, false), // bkpt #0
            (InstructionSet::Thumb2, 0xBABC, true),    // hlt #0x3c
            (InstructionSet::Thumb2, 0xBE00, false),   // bkpt #0
            (InstructionSet::Thumb2, 0xBAC0, false),   // revsh r0, r0
        ] {
            assert_eq!(
                is_hlt_instruction(instruction_set, instruction),
                expected,
                "{instruction_set:?} {instruction:#x}"
            );
        }
    }
}
