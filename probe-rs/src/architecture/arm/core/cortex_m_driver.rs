//! The core driver of ARMv6-M, ARMv7-M and ARMv8-M

use super::{
    CortexMState, Dfsr,
    armv7m::{FpCtrl, FpRev1CompX},
    cortex_m::{
        self, Dhcsr, IdPfr1, Mvfr0, clear_dfsr_if_set, clear_step_before_reset, exit_halt,
        read_debug_status,
    },
    registers::cortex_m::{FP, PC, RA, SP, XPSR},
};
use crate::{
    Architecture, CoreInformation, CoreRegister, CoreStatus, CoreType, HaltReason, InstructionSet,
    MemoryInterface, MemoryMappedRegister,
    architecture::arm::{ArmError, memory::ArmMemoryInterface, sequences::ArmDebugSequence},
    architecture::register_cache::CachedValue,
    core::{
        CommonCoreState, CoreDriver, CoreRegisters, RegisterId, RegisterValue, VectorCatchCondition,
    },
    error::Error,
    memory::{CoreMemoryInterface, valid_32bit_address},
};
use std::{
    marker::PhantomData,
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};

/// What differs between the Cortex-M architectures.
pub(crate) trait CortexMVariant {
    const CORE_TYPE: CoreType;

    /// The number of floating point registers of a core that has an FPU.
    const FLOATING_POINT_REGISTERS: usize = 32;

    /// Whether a core of this architecture can have the security extension.
    const SECURITY_EXTENSION: bool = false;

    fn registers(fp_present: bool, security: bool) -> &'static CoreRegisters;

    /// Returns the number of breakpoint comparators.
    fn breakpoint_units(fp_ctrl: FpCtrl) -> Result<u32, Error>;

    /// Decodes the address of an enabled comparator.
    fn breakpoint_address(fp_ctrl: FpCtrl, comparator: u32) -> Result<u32, Error>;

    /// Encodes an enabled comparator for `address`.
    fn breakpoint_comparator(fp_ctrl: FpCtrl, address: u32) -> Result<u32, Error>;
}

fn comparator_address(unit: usize) -> u64 {
    FpRev1CompX::get_mmio_address() + (unit * size_of::<u32>()) as u64
}

/// The driver of a Cortex-M core.
pub(crate) struct CortexM<'probe, V> {
    memory: Box<dyn ArmMemoryInterface + 'probe>,

    state: &'probe mut CortexMState,

    /// The state of the core that is the same for every architecture.
    common: &'probe mut CommonCoreState,

    /// True if the core implements the security extension.
    security: bool,

    sequence: Arc<dyn ArmDebugSequence>,

    variant: PhantomData<V>,
}

impl<'probe, V: CortexMVariant> CortexM<'probe, V> {
    pub(crate) fn new(
        mut memory: Box<dyn ArmMemoryInterface + 'probe>,
        state: &'probe mut CortexMState,
        common: &'probe mut CommonCoreState,
        sequence: Arc<dyn ArmDebugSequence>,
    ) -> Result<Self, Error> {
        if !state.initialized() {
            // determine current state
            let dhcsr = Dhcsr(memory.read_word_32(Dhcsr::get_mmio_address())?);

            let core_state = if dhcsr.s_sleep() {
                CoreStatus::Sleeping
            } else if dhcsr.s_halt() {
                let dfsr = Dfsr(memory.read_word_32(Dfsr::get_mmio_address())?);

                let reason = dfsr.halt_reason();

                tracing::debug!("Core was halted when connecting, reason: {:?}", reason);

                CoreStatus::Halted(reason)
            } else {
                CoreStatus::Running
            };

            // Clear DFSR register. The bits in the register are sticky,
            // so we clear them here to ensure that none are set.
            let dfsr_clear = Dfsr::clear_all();

            memory.write_word_32(Dfsr::get_mmio_address(), dfsr_clear.into())?;

            common.status = core_state;
            if V::FLOATING_POINT_REGISTERS > 0 {
                let mvfr0 = Mvfr0(memory.read_word_32(Mvfr0::get_mmio_address())?);
                state.fp_present = mvfr0.fp_present();
            }

            state.initialize();
        }

        let security = V::SECURITY_EXTENSION
            && IdPfr1(memory.read_word_32(IdPfr1::get_mmio_address())?).security_present();

        Ok(Self {
            memory,
            state,
            common,
            security,
            sequence,
            variant: PhantomData,
        })
    }

    fn set_core_status(&mut self, new_status: CoreStatus) {
        if !new_status.is_halted() {
            self.state.register_cache.clear();
        }
        super::update_core_status(&mut self.memory, self.common, new_status);
    }

    /// Poll the status until `predicate` accepts it, and return that status.
    fn wait_for_status(
        &mut self,
        timeout: Duration,
        predicate: impl Fn(CoreStatus) -> bool,
    ) -> Result<CoreStatus, Error> {
        let start = Instant::now();
        // The wait is for a halt, which the first poll usually finds, so it reads DFSR together
        // with DHCSR. A core still running after that is polled with DHCSR alone.
        let mut expect_halt = true;

        loop {
            let status = self.read_status(expect_halt)?;
            if predicate(status) {
                return Ok(status);
            }
            if start.elapsed() >= timeout {
                return Err(Error::Arm(ArmError::Timeout));
            }
            expect_halt = false;
            // Wait a bit before polling again.
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Read the core status, and update the cached one.
    ///
    /// `expect_halt` reads DHCSR and DFSR in one batch, see [`read_debug_status`].
    fn read_status(&mut self, expect_halt: bool) -> Result<CoreStatus, Error> {
        let (dhcsr, dfsr) = read_debug_status(&mut *self.memory, expect_halt)?;

        self.state
            .restore_after_debug_reset(&mut *self.memory, self.common, dhcsr.c_debugen())?;

        if dhcsr.s_lockup() {
            tracing::debug!(
                "The core is in locked up status as a result of an unrecoverable exception"
            );

            self.state.clear_pending_step();
            self.set_core_status(CoreStatus::LockedUp);

            return Ok(CoreStatus::LockedUp);
        }

        if dhcsr.s_sleep() {
            // Check if we assumed the core to be halted
            if self.common.status.is_halted() {
                tracing::warn!("Expected core to be halted, but core is running");
            }

            self.set_core_status(CoreStatus::Sleeping);

            return Ok(CoreStatus::Sleeping);
        }

        if let Some(dfsr) = dfsr {
            let reason = self.state.resolve_halt_reason(dfsr.halt_reason());

            // Clear bits from Dfsr register
            clear_dfsr_if_set(&mut *self.memory, dfsr)?;

            // If the core was halted before, we cannot read the halt reason from the chip,
            // because we clear it directly after reading.
            if self.common.status.is_halted() {
                // There shouldn't be any bits set, otherwise it means
                // that the reason for the halt has changed. No bits set
                // means that we have an unknown HaltReason.
                if reason == HaltReason::Unknown {
                    tracing::debug!("Cached halt reason: {:?}", self.common.status);
                    return Ok(self.common.status);
                }

                tracing::debug!(
                    "Reason for halt has changed, old reason was {:?}, new reason is {:?}",
                    &self.common.status,
                    &reason
                );
            }

            // A new halt reason can come from a reset of the halted core.
            self.state.register_cache.clear();
            self.set_core_status(CoreStatus::Halted(reason));

            return Ok(CoreStatus::Halted(reason));
        }

        // Core is neither halted nor sleeping, so we assume it is running.
        if self.common.status.is_halted() {
            tracing::warn!("Core is running, but we expected it to be halted");
        }

        self.set_core_status(CoreStatus::Running);

        Ok(CoreStatus::Running)
    }
}

impl<V: CortexMVariant> CoreDriver for CortexM<'_, V> {
    fn read_core_reg(&mut self, address: RegisterId) -> Result<RegisterValue, Error> {
        if !self.common.status.is_halted() {
            return Err(Error::Arm(ArmError::CoreNotHalted));
        }
        if let Some(CachedValue::Known(value)) = self.state.register_cache.get(address) {
            return Ok((*value).into());
        }
        let value = cortex_m::read_core_reg(&mut *self.memory, address)?;
        self.state.register_cache.store(address, value);
        Ok(value.into())
    }

    fn write_core_reg(&mut self, address: RegisterId, value: RegisterValue) -> Result<(), Error> {
        if self.common.status.is_halted() {
            // Registers can share storage: SP is MSP or PSP, and CONTROL selects which.
            self.state.register_cache.clear();
            cortex_m::write_core_reg(&mut *self.memory, address, value.try_into()?)?;
            if address == self.program_counter().id() {
                self.common.pc_written = true;
            }
            Ok(())
        } else {
            Err(Error::Arm(ArmError::CoreNotHalted))
        }
    }

    fn registers(&self) -> &'static CoreRegisters {
        V::registers(self.state.fp_present, self.security)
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
        V::CORE_TYPE
    }

    fn instruction_set(&mut self) -> Result<InstructionSet, Error> {
        Ok(InstructionSet::Thumb2)
    }

    fn fpu_support(&mut self) -> Result<bool, Error> {
        Ok(self.state.fp_present)
    }

    fn floating_point_register_count(&mut self) -> Result<usize, Error> {
        Ok(V::FLOATING_POINT_REGISTERS)
    }

    fn common_state(&self) -> &CommonCoreState {
        self.common
    }

    fn common_state_mut(&mut self) -> &mut CommonCoreState {
        self.common
    }

    fn wait_for_core_halted(&mut self, timeout: Duration) -> Result<(), Error> {
        // Wait until halted state is active again.
        self.wait_for_status(timeout, |s| s.is_halted())?;
        Ok(())
    }

    fn core_halted(&mut self) -> Result<bool, Error> {
        Ok(self.status()?.is_halted())
    }

    fn status(&mut self) -> Result<CoreStatus, Error> {
        self.read_status(self.common.status.is_halted())
    }

    fn at_semihosting_call(&mut self) -> Result<bool, Error> {
        if !matches!(
            self.common.status,
            CoreStatus::Halted(HaltReason::Breakpoint(_))
        ) {
            return Ok(false);
        }
        let pc = self.read_core_reg(PC.id())?.try_into()?;
        let mut instruction = [0; 2];
        self.read_8(pc, &mut instruction)?;
        let instruction = u16::from_le_bytes(instruction);

        tracing::debug!("Semihosting check pc={pc:#x} instruction={instruction:#06x}");

        Ok(instruction == cortex_m::SEMIHOSTING_BKPT)
    }

    fn halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error> {
        self.state
            .check_debug_reset(&mut *self.memory, self.common)?;
        self.state.clear_pending_step();
        self.state.register_cache.clear();

        let mut value = Dhcsr(0);
        value.set_c_halt(true);
        value.set_c_debugen(true);
        value.enable_write();

        self.memory
            .write_word_32(Dhcsr::get_mmio_address(), value.into())?;

        self.wait_for_core_halted(timeout)?;

        // try to read the program counter
        let pc_value = self.read_core_reg(self.program_counter().into())?;

        // get pc
        Ok(CoreInformation {
            pc: pc_value.try_into()?,
        })
    }

    fn resume(&mut self) -> Result<(), Error> {
        self.state.clear_pending_step();
        self.state.register_cache.clear();

        exit_halt(&mut *self.memory, false)?;

        // We assume that the core is running now.
        self.set_core_status(CoreStatus::Running);

        Ok(())
    }

    fn reset(&mut self) -> Result<(), Error> {
        self.state.clear_pending_step();
        self.common.pc_written = false;
        self.state.register_cache.clear();

        clear_step_before_reset(&mut *self.memory, false)?;

        self.sequence
            .reset_system(&mut *self.memory, V::CORE_TYPE, None)?;
        // Invalidate cached state: chip reset clears FP_CTRL and core status
        self.set_core_status(CoreStatus::Unknown);
        self.state.hw_breakpoints_enabled = false;
        // The reset can clear DEMCR.
        self.state.try_restore_vector_catches(&mut *self.memory);
        Ok(())
    }

    fn reset_and_halt(&mut self, _timeout: Duration) -> Result<CoreInformation, Error> {
        // Set the vc_corereset bit in the DEMCR register.
        // This will halt the core after reset.
        self.reset_catch_set()?;
        self.state.clear_pending_step();
        self.common.pc_written = false;
        self.state.register_cache.clear();

        clear_step_before_reset(&mut *self.memory, true)?;

        self.sequence
            .reset_system(&mut *self.memory, V::CORE_TYPE, None)?;

        // Invalidate cached state: chip reset clears FP_CTRL and core status
        self.set_core_status(CoreStatus::Unknown);
        self.state.hw_breakpoints_enabled = false;

        // Some processors may not enter the halt state immediately after clearing the reset state.
        // Particularly: on PSOC 6, vector catch takes effect after the core's boot ROM finishes
        // executing, when jumping to the reset vector of the user application.
        match self.wait_for_core_halted(Duration::from_millis(100)) {
            Ok(()) => (),
            Err(Error::Arm(ArmError::Timeout)) if self.status()? == CoreStatus::Sleeping => {
                // On PSOC 6, if no application is loaded in flash, or if this core is waiting for
                // another core to boot it, the boot ROM sleeps and vector catch is not triggered.
                tracing::warn!(
                    "reset_and_halt timed out and core is sleeping; assuming core is quiescent"
                );
                self.halt(Duration::from_millis(100))?;
            }
            Err(e) => return Err(e),
        }

        const XPSR_THUMB: u32 = 1 << 24;

        let xpsr_value: u32 = self.read_core_reg(XPSR.id())?.try_into()?;
        if xpsr_value & XPSR_THUMB == 0 {
            self.write_core_reg(XPSR.id(), (xpsr_value | XPSR_THUMB).into())?;
        }

        self.reset_catch_clear()?;
        self.state.restore_vector_catches(&mut *self.memory)?;

        // try to read the program counter
        let pc_value = self.read_core_reg(self.program_counter().into())?;

        // get pc
        Ok(CoreInformation {
            pc: pc_value.try_into()?,
        })
    }

    fn step_instruction(&mut self) -> Result<CoreInformation, Error> {
        self.state.register_cache.clear();
        // Only arm the pending step once the write has landed.
        exit_halt(&mut *self.memory, true)?;
        self.state.begin_step();

        // The single-step might put the core in lockup state. Lockup isn't considered "halted"
        // so we can't use `wait_for_core_halted` here.
        // So we wait for halted OR lockup, and if we entered lockup we halt.
        let status = match self.wait_for_status(Duration::from_millis(100), |s| {
            matches!(s, CoreStatus::Halted(_) | CoreStatus::LockedUp)
        }) {
            Ok(status) => status,
            Err(err) => {
                self.state.clear_pending_step();
                return Err(err);
            }
        };
        if status == CoreStatus::LockedUp {
            self.halt(Duration::from_millis(100))?;
        }

        let pc = self.read_core_reg(self.program_counter().into())?;

        self.common.pc_written = false;

        Ok(CoreInformation { pc: pc.try_into()? })
    }

    fn skip_breakpoint_instruction(&mut self) -> Result<Option<CoreInformation>, Error> {
        if !matches!(
            self.common.status,
            CoreStatus::Halted(HaltReason::Breakpoint(_))
        ) {
            return Ok(None);
        }
        let mut pc = self.read_core_reg(PC.id())?;
        if !cortex_m::is_bkpt_at(self, pc.try_into()?) {
            return Ok(None);
        }

        // The core halts on a `BKPT` without executing it. `BKPT` is 2 bytes long.
        pc.increment_address(2)?;
        self.write_core_reg(PC.id(), pc)?;
        // The next skip checks the instruction, so the old halt reason does no harm.
        self.common.pc_written = false;

        Ok(Some(CoreInformation { pc: pc.try_into()? }))
    }

    fn available_breakpoint_units(&mut self) -> Result<u32, Error> {
        let fp_ctrl = self.memory.read_word_32(FpCtrl::get_mmio_address())?;
        V::breakpoint_units(FpCtrl(fp_ctrl))
    }

    /// See docs on the [`CoreDriver::hw_breakpoints`] trait.
    fn hw_breakpoints(&mut self) -> Result<Vec<Option<u64>>, Error> {
        let fp_ctrl = FpCtrl(self.memory.read_word_32(FpCtrl::get_mmio_address())?);
        let mut breakpoints = vec![];
        for unit in 0..V::breakpoint_units(fp_ctrl)? as usize {
            let comparator = self.memory.read_word_32(comparator_address(unit))?;
            let enabled = comparator & 1 == 1;
            let breakpoint = if enabled {
                Some(V::breakpoint_address(fp_ctrl, comparator)?.into())
            } else {
                None
            };
            breakpoints.push(breakpoint);
        }
        Ok(breakpoints)
    }

    fn enable_breakpoints(&mut self, state: bool) -> Result<(), Error> {
        let mut val = FpCtrl::from(0);
        val.set_key(true);
        val.set_enable(state);

        self.memory
            .write_word_32(FpCtrl::get_mmio_address(), val.into())?;
        self.memory.flush()?;

        self.state.hw_breakpoints_enabled = state;

        Ok(())
    }

    fn set_hw_breakpoint(&mut self, unit: usize, address: u64) -> Result<(), Error> {
        let address = valid_32bit_address(address)?;
        let fp_ctrl = self.memory.read_word_32(FpCtrl::get_mmio_address())?;
        let comparator = V::breakpoint_comparator(FpCtrl(fp_ctrl), address)?;
        self.memory
            .write_word_32(comparator_address(unit), comparator)?;
        Ok(())
    }

    fn clear_hw_breakpoint(&mut self, unit: usize) -> Result<(), Error> {
        self.memory.write_word_32(comparator_address(unit), 0)?;
        Ok(())
    }

    fn hw_breakpoints_enabled(&self) -> bool {
        self.state.hw_breakpoints_enabled
    }

    #[tracing::instrument(skip(self))]
    fn reset_catch_set(&mut self) -> Result<(), Error> {
        // The debug sequence can write registers.
        self.state.register_cache.clear();
        self.sequence
            .reset_catch_set(&mut *self.memory, V::CORE_TYPE, None)?;

        Ok(())
    }

    #[tracing::instrument(skip(self))]
    fn reset_catch_clear(&mut self) -> Result<(), Error> {
        // The debug sequence can write registers.
        self.state.register_cache.clear();
        self.sequence
            .reset_catch_clear(&mut *self.memory, V::CORE_TYPE, None)?;

        Ok(())
    }

    #[tracing::instrument(skip(self))]
    fn debug_core_stop(&mut self) -> Result<(), Error> {
        // The debug sequence can write registers.
        self.state.register_cache.clear();
        self.sequence
            .debug_core_stop(&mut *self.memory, V::CORE_TYPE)?;
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    fn enable_vector_catch(&mut self, condition: VectorCatchCondition) -> Result<(), Error> {
        self.state
            .enable_vector_catch(&mut *self.memory, self.common, condition, self.security)
    }

    fn disable_vector_catch(&mut self, condition: VectorCatchCondition) -> Result<(), Error> {
        self.state
            .disable_vector_catch(&mut *self.memory, condition, self.security)
    }
}

impl<V: CortexMVariant> CoreMemoryInterface for CortexM<'_, V> {
    type ErrorType = ArmError;

    fn memory(&self) -> &dyn MemoryInterface<Self::ErrorType> {
        self.memory.as_ref()
    }
    fn memory_mut(&mut self) -> &mut dyn MemoryInterface<Self::ErrorType> {
        self.memory.as_mut()
    }
}
