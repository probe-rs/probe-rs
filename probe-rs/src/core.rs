use crate::{
    CoreType, Endian, InstructionSet, MemoryInterface, Target,
    config::DebugSequence,
    error::{BreakpointError, Error},
    memory::CoreMemoryInterface,
    semihosting::{SemihostingCommand, decode_semihosting_syscall},
};
pub(crate) use common_state::{CommonCoreState, CoreStateRef};
pub use probe_rs_target::Architecture;
use probe_rs_target::MemoryRegion;
use std::time::{Duration, Instant};

mod common_state;
pub(crate) mod core_state;
pub mod core_status;
#[cfg(feature = "coredump")]
pub mod dump;
pub mod memory_mapped_registers;
pub(crate) mod register_cache;
pub mod registers;

pub(crate) use core_state::CombinedCoreState;
pub use core_status::*;
pub use memory_mapped_registers::MemoryMappedRegister;
pub use registers::*;

/// An struct for storing the current state of a core.
#[derive(Debug, Clone)]
pub struct CoreInformation {
    /// The current Program Counter.
    pub pc: u64,
}

/// Access to the registers and memory of a core, and its description.
pub trait CoreInterface: MemoryInterface {
    /// Read the value of a core register.
    fn read_core_reg(&mut self, address: RegisterId) -> Result<RegisterValue, Error>;

    /// Write the value of a core register.
    fn write_core_reg(&mut self, address: RegisterId, value: RegisterValue) -> Result<(), Error>;

    /// Returns a list of all the registers of this core.
    fn registers(&self) -> &'static CoreRegisters;

    /// Returns the program counter register.
    fn program_counter(&self) -> &'static CoreRegister;

    /// Returns the frame pointer register.
    fn frame_pointer(&self) -> &'static CoreRegister;

    /// Returns the stack pointer register.
    fn stack_pointer(&self) -> &'static CoreRegister;

    /// Returns the return address register, a.k.a. link register.
    fn return_address(&self) -> &'static CoreRegister;

    /// Get the `Architecture` of the Core.
    fn architecture(&self) -> Architecture;

    /// Get the `CoreType` of the Core
    fn core_type(&self) -> CoreType;

    /// Determine the instruction set the core is operating in
    /// This must be queried while halted as this is a runtime
    /// decision for some core types
    fn instruction_set(&mut self) -> Result<InstructionSet, Error>;

    /// Return which endianness the core is currently in. Some cores
    /// allow for changing the endianness.
    fn endianness(&mut self) -> Result<Endian, Error> {
        // Return little endian, since that is the most common mode by far.
        Ok(Endian::Little)
    }

    /// Determine if an FPU is present.
    /// This must be queried while halted as this is a runtime
    /// decision for some core types.
    fn fpu_support(&mut self) -> Result<bool, Error>;

    /// Determine the number of floating point registers.
    /// This must be queried while halted as this is a runtime
    /// decision for some core types.
    fn floating_point_register_count(&mut self) -> Result<usize, Error>;

    /// Check if the integer size is 64-bit
    fn is_64_bit(&self) -> bool {
        false
    }

    /// Spill registers into memory.
    fn spill_registers(&mut self) -> Result<(), Error> {
        // For most architectures, this is not necessary. Use cases include processors
        // that have a windowed register file, where the whole register file is not visible at once.
        Ok(())
    }
}

/// The registers, memory and execution control of a core, implemented by each architecture.
/// [`Core`] drives it, and adds what is the same for every architecture.
pub(crate) trait CoreDriver: MemoryInterface {
    // See `CoreInterface` for these methods.
    fn read_core_reg(&mut self, address: RegisterId) -> Result<RegisterValue, Error>;
    fn write_core_reg(&mut self, address: RegisterId, value: RegisterValue) -> Result<(), Error>;
    fn registers(&self) -> &'static CoreRegisters;
    fn program_counter(&self) -> &'static CoreRegister;
    fn frame_pointer(&self) -> &'static CoreRegister;
    fn stack_pointer(&self) -> &'static CoreRegister;
    fn return_address(&self) -> &'static CoreRegister;
    fn architecture(&self) -> Architecture;
    fn core_type(&self) -> CoreType;
    fn instruction_set(&mut self) -> Result<InstructionSet, Error>;
    fn endianness(&mut self) -> Result<Endian, Error> {
        Ok(Endian::Little)
    }
    fn fpu_support(&mut self) -> Result<bool, Error>;
    fn floating_point_register_count(&mut self) -> Result<usize, Error>;
    fn is_64_bit(&self) -> bool {
        false
    }
    fn spill_registers(&mut self) -> Result<(), Error> {
        Ok(())
    }

    /// Whether the register reads back as it was written, and a write changes no other register.
    fn write_is_exact(&self, address: RegisterId) -> bool;

    /// Returns the state of the core that is the same for every architecture.
    fn common_state(&self) -> &CommonCoreState;

    /// Returns the state of the core that is the same for every architecture.
    fn common_state_mut(&mut self) -> &mut CommonCoreState;

    /// Wait until the core is halted. If the core does not halt on its own,
    /// a [`DebugProbeError::Timeout`](crate::probe::DebugProbeError::Timeout) error will be returned.
    fn wait_for_core_halted(&mut self, timeout: Duration) -> Result<(), Error>;

    /// Check if the core is halted. If the core does not halt on its own,
    /// a [`DebugProbeError::Timeout`](crate::probe::DebugProbeError::Timeout) error will be returned.
    fn core_halted(&mut self) -> Result<bool, Error>;

    /// Returns the current status of the core. A semihosting call is a software breakpoint here,
    /// [`Core::status`] decodes the call.
    fn status(&mut self) -> Result<CoreStatus, Error>;

    /// Whether the breakpoint that halted the core is a semihosting call. Read the status first:
    /// this uses the halt reason of the last status read.
    fn at_semihosting_call(&mut self) -> Result<bool, Error> {
        Ok(false)
    }

    /// Checks whether a breakpoint halted the core on an instruction that it is not set on. If so,
    /// changes the breakpoint, so that it does not halt the core there again, and returns `true`.
    /// The core stays halted.
    fn clear_false_halt(&mut self) -> Result<bool, Error> {
        Ok(false)
    }

    /// Try to halt the core. This function ensures the core is actually halted, and
    /// returns a [`DebugProbeError::Timeout`](crate::probe::DebugProbeError::Timeout) otherwise.
    fn halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error>;

    /// Resumes the halted core at its program counter. A breakpoint on that instruction halts the
    /// core again before the instruction executes. [`Core::run`] steps past it first.
    fn resume(&mut self) -> Result<(), Error>;

    /// Reset the core, and then continue to execute instructions. If the core
    /// should be halted after reset, use the [`reset_and_halt`] function.
    ///
    /// [`reset_and_halt`]: Core::reset_and_halt
    fn reset(&mut self) -> Result<(), Error>;

    /// Reset the core, and then immediately halt. To continue execution after
    /// reset, use the [`reset`] function.
    ///
    /// [`reset`]: Core::reset
    fn reset_and_halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error>;

    /// Executes one instruction and then enters halted state again. A hardware breakpoint on the
    /// instruction can halt the core before the instruction executes. [`Core::step`] turns those
    /// breakpoints off first.
    fn step_instruction(&mut self) -> Result<CoreInformation, Error>;

    /// Returns the size in bytes of the breakpoint instruction that halted the core, or `None` if
    /// something else halted it. The halt reason can be older than the last write of the program
    /// counter, so this also checks that the program counter is on a breakpoint instruction.
    /// Read the status first: this uses the halt reason of the last status read.
    fn breakpoint_instruction_size(&mut self) -> Result<Option<usize>, Error>;

    /// Returns all the available breakpoint units of the core.
    fn available_breakpoint_units(&mut self) -> Result<u32, Error>;

    /// Read the hardware breakpoints from FpComp registers, and adds them to the Result Vector.
    /// A value of None in any position of the Vector indicates that the position is unset/available.
    /// We intentionally return all breakpoints, irrespective of whether they are enabled or not.
    fn hw_breakpoints(&mut self) -> Result<Vec<Option<u64>>, Error>;

    /// Enables breakpoints on this core. If a breakpoint is set, it will halt as soon as it is hit.
    fn enable_breakpoints(&mut self, state: bool) -> Result<(), Error>;

    /// Sets a breakpoint at `addr`. It does so by using unit `bp_unit_index`.
    fn set_hw_breakpoint(&mut self, unit_index: usize, addr: u64) -> Result<(), Error>;

    /// Clears the breakpoint configured in unit `unit_index`.
    fn clear_hw_breakpoint(&mut self, unit_index: usize) -> Result<(), Error>;

    /// Returns `true` if hardware breakpoints are enabled, `false` otherwise.
    fn hw_breakpoints_enabled(&self) -> bool;

    /// Set the reset catch setting.
    ///
    /// This configures the core to halt after a reset.
    ///
    /// use `reset_catch_clear` to clear the setting again.
    fn reset_catch_set(&mut self) -> Result<(), Error>;

    /// Clear the reset catch setting.
    ///
    /// This will reset the changes done by `reset_catch_set`.
    fn reset_catch_clear(&mut self) -> Result<(), Error>;

    /// Called when we stop debugging a core.
    fn debug_core_stop(&mut self) -> Result<(), Error>;

    /// Enables vector catching for the given `condition`
    fn enable_vector_catch(&mut self, _condition: VectorCatchCondition) -> Result<(), Error> {
        Err(Error::NotImplemented("vector catch"))
    }

    /// Disables vector catching for the given `condition`
    fn disable_vector_catch(&mut self, _condition: VectorCatchCondition) -> Result<(), Error> {
        Err(Error::NotImplemented("vector catch"))
    }
}

/// Generic core handle representing a physical core on an MCU.
///
/// This should be considered as a temporary view of the core which locks the debug probe driver to as single consumer by borrowing it.
///
/// As soon as you did your atomic task (e.g. halt the core, read the core state and all other debug relevant info) you should drop this object,
/// to allow potential other shareholders of the session struct to grab a core handle too.
pub struct Core<'probe> {
    inner: Box<dyn CoreDriver + 'probe>,
    target: &'probe Target,
}

impl CoreMemoryInterface for Core<'_> {
    type ErrorType = Error;

    fn memory(&self) -> &dyn MemoryInterface<Self::ErrorType> {
        self.inner.as_ref()
    }

    fn memory_mut(&mut self) -> &mut dyn MemoryInterface<Self::ErrorType> {
        self.inner.as_mut()
    }

    fn memory_for_write(&mut self) -> &mut dyn MemoryInterface<Self::ErrorType> {
        // The write can reset the core, or change its registers through its debug registers.
        self.inner.common_state_mut().registers.forget_clean();
        self.inner.as_mut()
    }
}

impl<'probe> Core<'probe> {
    /// Create a new [`Core`].
    pub(crate) fn new(target: &'probe Target, core: impl CoreDriver + 'probe) -> Core<'probe> {
        Self {
            inner: Box::new(core),
            target,
        }
    }

    /// Returns the memory regions associated with this core.
    pub fn memory_regions(&self) -> impl Iterator<Item = &MemoryRegion> {
        let name = self.name();
        self.target
            .memory_map
            .iter()
            .filter(move |r| r.cores().iter().any(|m| m == name))
    }

    /// Returns the name of the core.
    pub fn name(&self) -> &str {
        &self.target.cores[self.id()].name
    }

    /// Returns the target descriptor of the current `Session`.
    pub fn target(&self) -> &Target {
        self.target
    }

    /// Returns the ID of this core.
    pub fn id(&self) -> usize {
        self.inner.common_state().id
    }

    /// Wait until the core is halted. If the core does not halt on its own,
    /// a [`DebugProbeError::Timeout`](crate::probe::DebugProbeError::Timeout) error will be returned.
    #[tracing::instrument(skip(self))]
    pub fn wait_for_core_halted(&mut self, timeout: Duration) -> Result<(), Error> {
        let start = Instant::now();
        loop {
            self.inner
                .wait_for_core_halted(timeout.saturating_sub(start.elapsed()))?;
            if !self.resume_from_false_halt()? {
                return Ok(());
            }
        }
    }

    /// Check if the core is halted. If the core does not halt on its own,
    /// a [`DebugProbeError::Timeout`](crate::probe::DebugProbeError::Timeout) error will be returned.
    pub fn core_halted(&mut self) -> Result<bool, Error> {
        if !self.inner.core_halted()? {
            return Ok(false);
        }
        let resumed = self.resume_from_false_halt()?;
        Ok(!resumed)
    }

    /// Resumes the core if it halted on an instruction that no breakpoint is set on. Returns
    /// whether it resumed the core.
    ///
    /// Only checks the first halt after the core ran: a step or a halt request can also end next to
    /// a breakpoint.
    fn resume_from_false_halt(&mut self) -> Result<bool, Error> {
        if !self.inner.common_state().halt_unchecked {
            return Ok(false);
        }
        // The core did not halt at a program counter that was written.
        if !self.pc_written() && self.inner.clear_false_halt()? {
            tracing::debug!("No breakpoint is set where the core halted, resuming it");
            self.resume()?;
            return Ok(true);
        }
        self.inner.common_state_mut().halt_unchecked = false;
        Ok(false)
    }

    /// Try to halt the core. This function ensures the core is actually halted, and
    /// returns a [`DebugProbeError::Timeout`](crate::probe::DebugProbeError::Timeout) otherwise.
    #[tracing::instrument(skip(self))]
    pub fn halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error> {
        self.inner.common_state_mut().registers.forget_clean();
        let info = self.inner.halt(timeout)?;
        self.inner.common_state_mut().halt_unchecked = false;
        Ok(info)
    }

    /// Continue to execute instructions. A halted core first executes the instruction of a
    /// breakpoint at its program counter, unless the program counter was written since the halt.
    #[tracing::instrument(skip(self))]
    pub fn run(&mut self) -> Result<(), Error> {
        if !self.pc_written() && self.read_halt_reason()? {
            self.step_past_breakpoint()?;
        }
        self.resume()
    }

    fn resume(&mut self) -> Result<(), Error> {
        // The core can run even if the driver returns an error.
        self.inner.common_state_mut().registers.forget_clean();
        self.inner.resume()
    }

    /// Reset the core, and then continue to execute instructions. If the core
    /// should be halted after reset, use the [`reset_and_halt`] function.
    ///
    /// [`reset_and_halt`]: Core::reset_and_halt
    #[tracing::instrument(skip(self))]
    pub fn reset(&mut self) -> Result<(), Error> {
        self.inner.common_state_mut().end_halt();
        self.inner.reset()
    }

    /// Reset the core, and then immediately halt. To continue execution after
    /// reset, use the [`reset`] function.
    ///
    /// [`reset`]: Core::reset
    #[tracing::instrument(skip(self))]
    pub fn reset_and_halt(&mut self, timeout: Duration) -> Result<CoreInformation, Error> {
        self.inner.common_state_mut().end_halt();
        let info = self.inner.reset_and_halt(timeout)?;
        self.inner.common_state_mut().halt_unchecked = false;
        Ok(info)
    }

    /// Steps one instruction and then enters halted state again. A breakpoint instruction that
    /// halted the core is skipped, and a hardware breakpoint at the program counter does not stop
    /// the step.
    #[tracing::instrument(skip(self))]
    pub fn step(&mut self) -> Result<CoreInformation, Error> {
        if !self.pc_written() {
            self.read_halt_reason()?;
            if let Some(info) = self.skip_breakpoint_instruction()? {
                return Ok(info);
            }
        }
        step_without_breakpoints(self.inner.as_mut())
    }

    /// Moves the program counter past the breakpoint instruction that halted the core, if there is
    /// one, without executing it. The target gets the failure result of a semihosting call that
    /// nobody answered.
    fn skip_breakpoint_instruction(&mut self) -> Result<Option<CoreInformation>, Error> {
        if let CoreStatus::Halted(HaltReason::Breakpoint(_)) = self.inner.common_state().status
            && let Err(error) = self.semihosting_command()
        {
            tracing::debug!("Could not check a breakpoint for a semihosting call: {error}");
        }

        let Some(size) = self.inner.breakpoint_instruction_size()? else {
            return Ok(None);
        };

        let pc_register = self.program_counter().id;
        let mut pc: RegisterValue = self.read_core_reg(pc_register)?;
        pc.increment_address(size)?;
        self.write_core_reg(pc_register, pc)?;
        // The core can be on another breakpoint now, which the next run or step must handle.
        self.inner.common_state_mut().end_halt();

        Ok(Some(CoreInformation { pc: pc.try_into()? }))
    }

    /// Reads the status if the last one that was read is not a halt. Returns whether the core is
    /// halted.
    fn read_halt_reason(&mut self) -> Result<bool, Error> {
        // Reading the status of a halted core again can resume it: ARMv7-A/R leaves some undefined
        // instructions to the handler of the application.
        if self.inner.common_state().status.is_halted() {
            return Ok(true);
        }
        Ok(self.status()?.is_halted())
    }

    /// Whether the program counter was written since the core last halted.
    fn pc_written(&self) -> bool {
        self.inner.common_state().pc_written
    }

    /// Executes the instruction of a breakpoint at the program counter, or skips a breakpoint
    /// instruction, so that resuming does not halt on the same breakpoint again.
    fn step_past_breakpoint(&mut self) -> Result<(), Error> {
        if self.skip_breakpoint_instruction()?.is_some() {
            return Ok(());
        }
        let pc = self.read_core_reg(self.program_counter())?;
        let at_breakpoint = self
            .inner
            .hw_breakpoints()
            .map_or(true, |breakpoints| breakpoints.contains(&Some(pc)));
        if at_breakpoint {
            step_without_breakpoints(self.inner.as_mut())?;
        }
        Ok(())
    }

    /// Returns the current status of the core.
    #[tracing::instrument(level = "trace", skip(self))]
    pub fn status(&mut self) -> Result<CoreStatus, Error> {
        let status = loop {
            let status = self.inner.status()?;
            if !status.is_halted() || !self.resume_from_false_halt()? {
                break status;
            }
        };
        if let CoreStatus::Halted(HaltReason::Breakpoint(_)) = status
            && let Some(command) = self.semihosting_command()?
        {
            return Ok(CoreStatus::Halted(HaltReason::Breakpoint(
                BreakpointCause::Semihosting(command),
            )));
        }
        Ok(status)
    }

    /// Returns the semihosting call for the host, if one halted the core on a breakpoint.
    fn semihosting_command(&mut self) -> Result<Option<SemihostingCommand>, Error> {
        // The core has not executed the instruction at a program counter that was written.
        if self.pc_written() {
            return Ok(None);
        }

        if let Some((call_pc, command)) = self.inner.common_state().semihosting_command {
            if call_pc == self.read_pc()? {
                return Ok(command);
            }
            // The core ran and halted again between two reads of the status, for example because
            // of a reset. An ARMv7-A/R core halts for every call at the same exception vector, so
            // this cannot find it there.
            self.inner.common_state_mut().end_halt();
        }

        let breakpoint = self
            .read_pc()
            .and_then(|pc| Ok((pc, self.inner.at_semihosting_call()?)));
        let (pc, at_call) = match breakpoint {
            Ok(breakpoint) => breakpoint,
            Err(error) => {
                // The core is halted, also when its memory is not readable. The next read tries again.
                tracing::warn!("Could not check a breakpoint for a semihosting call: {error}");
                return Ok(None);
            }
        };
        // Decoding changes the registers, so a failed attempt must not run again. The hook of the
        // debug sequence can also read the status.
        self.inner.common_state_mut().semihosting_command = Some((pc, None));
        if !at_call {
            return Ok(None);
        }
        let command = self.decode_semihosting_call()?;

        // The hook can also have resumed the core.
        let current = &mut self.inner.common_state_mut().semihosting_command;
        if current.is_some() {
            *current = Some((pc, command));
        }
        Ok(command)
    }

    /// Reads the program counter from the core.
    fn read_pc(&mut self) -> Result<u64, Error> {
        let pc_register = self.inner.program_counter().id;
        self.inner.read_core_reg(pc_register)?.try_into()
    }

    /// Decodes the semihosting call that halted the core. Returns `None` if the debug sequence of
    /// the target handled it.
    fn decode_semihosting_call(&mut self) -> Result<Option<SemihostingCommand>, Error> {
        let command = decode_semihosting_syscall(self)?;
        let SemihostingCommand::Unknown(details) = command else {
            return Ok(Some(command));
        };

        // The sequence of the target can be for another architecture than this core.
        let target = self.target;
        match (&target.debug_sequence, self.architecture()) {
            (DebugSequence::Riscv(sequence), Architecture::Riscv) => {
                sequence.on_unknown_semihosting_command(self, details)
            }
            (DebugSequence::Xtensa(sequence), Architecture::Xtensa) => {
                sequence.on_unknown_semihosting_command(self, details)
            }
            _ => Ok(Some(command)),
        }
    }

    /// Read the value of a core register.
    ///
    /// # Remarks
    ///
    /// `T` can be an unsigned integer type, such as [u32] or [u64], or
    /// it can be [RegisterValue] to allow the caller to support arbitrary
    /// length registers.
    ///
    /// To add support to convert to a custom type implement [`TryInto<CustomType>`]
    /// for [RegisterValue].
    ///
    /// # Errors
    ///
    /// If `T` isn't large enough to hold the register value an error will be raised.
    #[tracing::instrument(skip(self, address), fields(address))]
    pub fn read_core_reg<T>(&mut self, address: impl Into<RegisterId>) -> Result<T, Error>
    where
        RegisterValue: TryInto<T>,
        Result<T, <RegisterValue as TryInto<T>>::Error>: RegisterValueResultExt<T>,
    {
        let address = address.into();

        tracing::Span::current().record("address", format!("{address:?}"));

        let value = self.read_register(address)?;

        value.try_into().into_crate_error()
    }

    /// Reads a register, once per halt if its value cannot change while the core is halted.
    fn read_register(&mut self, address: RegisterId) -> Result<RegisterValue, Error> {
        if !self.inner.common_state().status.is_halted() || self.listed_register(address).is_none()
        {
            return self.inner.read_core_reg(address);
        }
        if let Some(value) = self.inner.common_state().registers.known(address) {
            return Ok(value);
        }

        let value = self.inner.read_core_reg(address)?;
        self.cache_register(address, value);
        Ok(value)
    }

    /// Returns the register with this ID from the list of the core. The counters of a RISC-V hart
    /// can go on while it is halted, and they are not in the list.
    fn listed_register(&self, address: RegisterId) -> Option<&'static CoreRegister> {
        self.registers()
            .all_registers()
            .find(|register| register.id() == address)
    }

    /// Remembers the value of a register after an access, which can find out that the core is not
    /// halted.
    fn cache_register(&mut self, address: RegisterId, value: RegisterValue) {
        let common = self.inner.common_state_mut();
        if common.status.is_halted() {
            common.registers.store_if_absent(address, value);
        }
    }

    /// Write the value of a core register.
    ///
    /// # Errors
    ///
    /// If T is too large to write to the target register an error will be raised.
    #[tracing::instrument(skip(self, address, value))]
    pub fn write_core_reg<T>(
        &mut self,
        address: impl Into<RegisterId>,
        value: T,
    ) -> Result<(), Error>
    where
        T: Into<RegisterValue>,
    {
        let address = address.into();
        let value = value.into();

        // A value of another width reads back as another variant.
        let width = match value {
            RegisterValue::U32(_) => 32,
            RegisterValue::U64(_) => 64,
            RegisterValue::U128(_) => 128,
        };
        let reads_back = self.inner.write_is_exact(address)
            && self
                .listed_register(address)
                .is_some_and(|register| register.size_in_bits() == width);

        let registers = &mut self.inner.common_state_mut().registers;
        if !reads_back {
            registers.forget_clean();
            return self.inner.write_core_reg(address, value);
        }
        registers.forget_clean_register(address);
        self.inner.write_core_reg(address, value)?;
        self.cache_register(address, value);
        Ok(())
    }

    /// Returns all the available breakpoint units of the core.
    pub fn available_breakpoint_units(&mut self) -> Result<u32, Error> {
        self.inner.available_breakpoint_units()
    }

    /// Returns the address of each hardware breakpoint unit, or `None` for a free unit, whether or
    /// not breakpoints are enabled on the core.
    pub fn hw_breakpoints(&mut self) -> Result<Vec<Option<u64>>, Error> {
        self.inner.hw_breakpoints()
    }

    /// Enables breakpoints on this core. If a breakpoint is set, it will halt as soon as it is hit.
    fn enable_breakpoints(&mut self, state: bool) -> Result<(), Error> {
        self.inner.enable_breakpoints(state)
    }

    /// Returns a list of all the registers of this core.
    pub fn registers(&self) -> &'static CoreRegisters {
        self.inner.registers()
    }

    /// Returns the program counter register.
    pub fn program_counter(&self) -> &'static CoreRegister {
        self.inner.program_counter()
    }

    /// Returns the frame pointer register.
    pub fn frame_pointer(&self) -> &'static CoreRegister {
        self.inner.frame_pointer()
    }

    /// Returns the stack pointer register.
    pub fn stack_pointer(&self) -> &'static CoreRegister {
        self.inner.stack_pointer()
    }

    /// Returns the return address register, a.k.a. link register.
    pub fn return_address(&self) -> &'static CoreRegister {
        self.inner.return_address()
    }

    /// Set a hardware breakpoint
    ///
    /// This function will try to set a hardware breakpoint at `address`.
    ///
    /// The amount of hardware breakpoints which are supported is chip specific,
    /// and can be queried using the `get_available_breakpoint_units` function.
    #[tracing::instrument(skip(self))]
    pub fn set_hw_breakpoint(&mut self, address: u64) -> Result<(), Error> {
        if !self.inner.hw_breakpoints_enabled() {
            self.enable_breakpoints(true)?;
        }

        // If there is a breakpoint set already, return its bp_unit_index, else find the next free index.
        let breakpoints = self.inner.hw_breakpoints()?;
        let breakpoint_comparator_index =
            match breakpoints.iter().position(|&bp| bp == Some(address)) {
                Some(breakpoint_comparator_index) => breakpoint_comparator_index,
                None => breakpoints
                    .iter()
                    .position(|bp| bp.is_none())
                    .ok_or_else(|| Error::Other("No available hardware breakpoints".to_string()))?,
            };

        tracing::debug!(
            "Trying to set HW breakpoint #{} with comparator address  {:#08x}",
            breakpoint_comparator_index,
            address
        );

        // Actually set the breakpoint. Even if it has been set, set it again so it will be active.
        self.inner
            .set_hw_breakpoint(breakpoint_comparator_index, address)
    }

    /// Set a hardware breakpoint
    ///
    /// This function will try to set a given hardware breakpoint unit to `address`.
    ///
    /// The amount of hardware breakpoints which are supported is chip specific,
    /// and can be queried using the `get_available_breakpoint_units` function.
    #[tracing::instrument(skip(self))]
    pub fn set_hw_breakpoint_unit(&mut self, unit_index: usize, addr: u64) -> Result<(), Error> {
        if !self.inner.hw_breakpoints_enabled() {
            self.enable_breakpoints(true)?;
        }

        tracing::debug!(
            "Trying to set HW breakpoint #{} with comparator address  {:#08x}",
            unit_index,
            addr
        );

        self.inner.set_hw_breakpoint(unit_index, addr)
    }

    /// Clears the hardware breakpoint unit `unit_index`.
    #[tracing::instrument(skip(self))]
    pub fn clear_hw_breakpoint_unit(&mut self, unit_index: usize) -> Result<(), Error> {
        self.inner.clear_hw_breakpoint(unit_index)
    }

    /// Set a hardware breakpoint
    ///
    /// This function will try to clear a hardware breakpoint at `address` if there exists a breakpoint at that address.
    #[tracing::instrument(skip(self))]
    pub fn clear_hw_breakpoint(&mut self, address: u64) -> Result<(), Error> {
        let bp_position = self
            .inner
            .hw_breakpoints()?
            .iter()
            .position(|bp| *bp == Some(address));

        tracing::debug!(
            "Will clear HW breakpoint    #{} with comparator address    {:#08x}",
            bp_position.unwrap_or(usize::MAX),
            address
        );

        match bp_position {
            Some(bp_position) => {
                self.inner.clear_hw_breakpoint(bp_position)?;
                Ok(())
            }
            None => Err(Error::BreakpointOperation(BreakpointError::NotFound(
                address,
            ))),
        }
    }

    /// Clear all hardware breakpoints
    ///
    /// This function will clear all HW breakpoints which are configured on the target,
    /// regardless if they are set by probe-rs, AND regardless if they are enabled or not.
    /// Also used as a helper function in [`Session::drop`](crate::session::Session).
    #[tracing::instrument(skip(self))]
    pub fn clear_all_hw_breakpoints(&mut self) -> Result<(), Error> {
        for breakpoint in (self.inner.hw_breakpoints()?).into_iter().flatten() {
            self.clear_hw_breakpoint(breakpoint)?
        }
        Ok(())
    }

    /// Returns the architecture of the core.
    pub fn architecture(&self) -> Architecture {
        self.inner.architecture()
    }

    /// Returns the core type of the core
    pub fn core_type(&self) -> CoreType {
        self.inner.core_type()
    }

    /// Determine the instruction set the core is operating in
    /// This must be queried while halted as this is a runtime
    /// decision for some core types
    pub fn instruction_set(&mut self) -> Result<InstructionSet, Error> {
        self.inner.instruction_set()
    }

    /// Determine if an FPU is present.
    /// This must be queried while halted as this is a runtime
    /// decision for some core types.
    pub fn fpu_support(&mut self) -> Result<bool, Error> {
        self.inner.fpu_support()
    }

    /// Determine the number of floating point registers.
    /// This must be queried while halted as this is a runtime decision for some core types.
    pub fn floating_point_register_count(&mut self) -> Result<usize, Error> {
        self.inner.floating_point_register_count()
    }

    pub(crate) fn reset_catch_clear(&mut self) -> Result<(), Error> {
        let result = self.inner.reset_catch_clear();
        // A debug sequence only gets the memory of the core, so register writes through DCRSR
        // bypass the cache, also when the sequence fails later.
        self.inner.common_state_mut().registers.forget_clean();
        result
    }

    pub(crate) fn debug_core_stop(&mut self) -> Result<(), Error> {
        self.inner.debug_core_stop()
    }

    /// Enables vector catching for the given `condition`
    pub fn enable_vector_catch(&mut self, condition: VectorCatchCondition) -> Result<(), Error> {
        self.inner.enable_vector_catch(condition)
    }

    /// Disables vector catching for the given `condition`
    pub fn disable_vector_catch(&mut self, condition: VectorCatchCondition) -> Result<(), Error> {
        self.inner.disable_vector_catch(condition)
    }

    /// Check if the integer size is 64-bit
    pub fn is_64_bit(&self) -> bool {
        self.inner.is_64_bit()
    }

    /// Spill registers into memory.
    pub fn spill_registers(&mut self) -> Result<(), Error> {
        self.inner.spill_registers()
    }
}

/// Steps one instruction of `core` with the hardware breakpoints at its program counter turned off.
pub(crate) fn step_without_breakpoints(
    core: &mut dyn CoreDriver,
) -> Result<CoreInformation, Error> {
    /// The halt after a step is not a false halt.
    fn step_instruction(core: &mut dyn CoreDriver) -> Result<CoreInformation, Error> {
        let info = core.step_instruction()?;
        core.common_state_mut().halt_unchecked = false;
        Ok(info)
    }

    let pc: u64 = core.read_core_reg(core.program_counter().id)?.try_into()?;
    let breakpoints = match core.hw_breakpoints() {
        Ok(breakpoints) => breakpoints,
        Err(error) => {
            // The firmware can set a comparator that has no breakpoint address, such as a flash
            // patch.
            tracing::debug!("Turning all breakpoints off for a step: {error}");
            core.enable_breakpoints(false)?;
            core.common_state_mut().end_halt();
            let stepped = step_instruction(core);
            core.enable_breakpoints(true)?;
            return stepped;
        }
    };
    let units: Vec<usize> = breakpoints
        .iter()
        .enumerate()
        .filter(|(_, breakpoint)| **breakpoint == Some(pc))
        .map(|(unit, _)| unit)
        .collect();

    for &unit in &units {
        core.clear_hw_breakpoint(unit)?;
    }
    core.common_state_mut().end_halt();
    let stepped = step_instruction(core);
    for &unit in &units {
        core.set_hw_breakpoint(unit, pc)?;
    }
    stepped
}

impl CoreInterface for Core<'_> {
    fn read_core_reg(&mut self, address: RegisterId) -> Result<RegisterValue, Error> {
        self.read_core_reg(address)
    }

    fn write_core_reg(&mut self, address: RegisterId, value: RegisterValue) -> Result<(), Error> {
        self.write_core_reg(address, value)
    }

    fn registers(&self) -> &'static CoreRegisters {
        self.registers()
    }

    fn program_counter(&self) -> &'static CoreRegister {
        self.program_counter()
    }

    fn frame_pointer(&self) -> &'static CoreRegister {
        self.frame_pointer()
    }

    fn stack_pointer(&self) -> &'static CoreRegister {
        self.stack_pointer()
    }

    fn return_address(&self) -> &'static CoreRegister {
        self.return_address()
    }

    fn architecture(&self) -> Architecture {
        self.architecture()
    }

    fn core_type(&self) -> CoreType {
        self.core_type()
    }

    /// Returns the endianness of the current operating mode
    /// of the core.
    fn endianness(&mut self) -> Result<Endian, Error> {
        self.inner.endianness()
    }

    fn instruction_set(&mut self) -> Result<InstructionSet, Error> {
        self.instruction_set()
    }

    fn fpu_support(&mut self) -> Result<bool, Error> {
        self.fpu_support()
    }

    fn floating_point_register_count(&mut self) -> Result<usize, crate::error::Error> {
        self.floating_point_register_count()
    }

    fn is_64_bit(&self) -> bool {
        self.is_64_bit()
    }

    fn spill_registers(&mut self) -> Result<(), Error> {
        self.spill_registers()
    }
}
