use super::{
    DebugError, DebugRegisters, StackFrame, VerifiedBreakpoint, debug_info::DebugInfo,
    debug_info::call_return_offset, exception_handler_for_core, function_die::FunctionDie,
    source_instructions::line_address_ranges,
};
use probe_rs::{
    CoreInterface, CoreStatus, Error, HaltReason, InstructionSet,
    architecture::{
        arm::ArmError, riscv::communication_interface::RiscvError,
        xtensa::communication_interface::XtensaError,
    },
};
use std::{ops::Range, time::Duration};

/// The stack frames that a step plans from: the current function and the functions inlined into
/// it, the first frame of its caller, and the frame after an exception entry. `unwind` adds the
/// frames of a function and of its inlined functions at once.
pub(crate) const STEP_STACK_FRAMES: usize = 16;

/// The most single steps that one statement step makes, so that a line that loops on itself
/// ends.
const MAX_SINGLE_STEPS: usize = 1000;

/// Stepping granularity for stepping through a program during debug.
#[derive(Clone, Debug)]
pub enum SteppingMode {
    /// Special case, where we aren't stepping, but we are trying to find the next valid breakpoint.
    /// - The validity of halt locations are defined as target instructions that live between the end of the prologue, and the start of the end sequence of a [`gimli::read::LineRow`].
    BreakPoint,
    /// Advance one machine instruction at a time.
    StepInstruction,
    /// Step Over the current statement, and halt at the start of the next statement.
    OverStatement,
    /// Step to the next source line, and into a function that the current line calls.
    IntoStatement,
    /// Step to the calling statement, immediately after the current function returns.
    OutOfStatement,
}

/// How a statement step reaches its target.
#[derive(Debug)]
pub(crate) enum StepPlan {
    /// Run to the halt location.
    RunTo(VerifiedBreakpoint),
    /// Single-step while the program counter is in these address ranges, then run to the first
    /// halt location at or after it.
    StepThrough(Vec<Range<u64>>),
}

impl SteppingMode {
    /// Determine the program counter location where the SteppingMode is aimed, and step to it.
    /// Return the new CoreStatus and program_counter value.
    ///
    /// Implementation Notes for stepping at statement granularity:
    /// - If a hardware breakpoint is available, we will set it at the desired location, run to it, and release it.
    /// - If no hardware breakpoints are available, we will do repeated instruction steps until we reach the desired location.
    ///
    /// Usage Note:
    /// - Currently, no special provision is made for the effect of interrupts that get triggered
    ///   during stepping. The user must ensure that interrupts are disabled during stepping, or
    ///   accept that stepping may be diverted by the interrupt processing on the core.
    pub fn step(
        &self,
        core: &mut impl CoreInterface,
        debug_info: Option<&DebugInfo>,
    ) -> Result<(CoreStatus, u64), DebugError> {
        if !matches!(core.status()?, CoreStatus::Halted(_)) {
            return Err(DebugError::Other(
                "Core must be halted before stepping.".to_string(),
            ));
        }
        if let SteppingMode::StepInstruction = self {
            let program_counter = core.step()?.pc;
            return Ok((core.status()?, program_counter));
        }
        let Some(debug_info) = debug_info else {
            return Err(DebugError::Other(
                "Cannot use statement stepping without debug information".to_string(),
            ));
        };

        let plan = self.plan_with_retries(core, debug_info)?;
        let program_counter = core.program_counter_value()?;
        tracing::debug!("Step ({self:?}) from {program_counter:#010x}: {plan:?}");
        match plan {
            StepPlan::RunTo(target) => run_to_address(program_counter, target.address, core),
            StepPlan::StepThrough(ranges) => step_through(core, debug_info, &ranges),
        }
    }

    /// Plans the step on the halted `core`.
    ///
    /// The program counter can be at an instruction without line information, for example in an
    /// epilogue. Then this steps one instruction and tries again, a few times.
    fn plan_with_retries(
        &self,
        core: &mut impl CoreInterface,
        debug_info: &DebugInfo,
    ) -> Result<StepPlan, DebugError> {
        for _ in 0..10 {
            match self.plan_on_core(core, debug_info) {
                Ok(plan) => return Ok(plan),
                Err(DebugError::WarnAndContinue { message }) => {
                    tracing::trace!("Incomplete stepping information: {message}");
                    core.step()?;
                }
                // Report the error. The caller shows where the core is.
                Err(other_error) => {
                    return Err(DebugError::WarnAndContinue {
                        message: other_error.to_string(),
                    });
                }
            }
        }
        Err(DebugError::WarnAndContinue {
            message: "Unable to determine target address for this step request.".to_string(),
        })
    }

    /// Unwinds the stack of the halted `core`, and plans the step from it.
    fn plan_on_core(
        &self,
        core: &mut impl CoreInterface,
        debug_info: &DebugInfo,
    ) -> Result<StepPlan, DebugError> {
        let exception_handler = exception_handler_for_core(core.core_type());
        let instruction_set = core.instruction_set().ok();
        let registers = DebugRegisters::from_core_without_fpu(core);
        let frames = debug_info.unwind(
            core,
            registers,
            exception_handler.as_ref(),
            instruction_set,
            STEP_STACK_FRAMES,
        )?;
        self.plan(debug_info, &frames, instruction_set)
    }

    /// Plans the step from the stack `frames` of the halted core. `frames[0]` is the current
    /// function.
    ///
    /// A [`DebugError::WarnAndContinue`] means that the program counter has no line information.
    /// The caller can step one instruction and try again.
    pub(crate) fn plan(
        &self,
        debug_info: &DebugInfo,
        frames: &[StackFrame],
        instruction_set: Option<InstructionSet>,
    ) -> Result<StepPlan, DebugError> {
        let Some(frame) = frames.first() else {
            return Err(DebugError::WarnAndContinue {
                message: "The stack has no frame at the program counter.".to_string(),
            });
        };
        let program_counter: u64 = frame.pc.try_into()?;
        match self {
            SteppingMode::BreakPoint => {
                VerifiedBreakpoint::for_address(debug_info, program_counter).map(StepPlan::RunTo)
            }
            SteppingMode::OverStatement => {
                // The next halt location after the program counter in its line sequence, else
                // the step out target.
                VerifiedBreakpoint::for_address(debug_info, program_counter.saturating_add(1))
                    .or_else(|_| step_out_target(debug_info, frames, 0, instruction_set))
                    .map(StepPlan::RunTo)
            }
            SteppingMode::IntoStatement => {
                line_address_ranges(debug_info, program_counter).map(StepPlan::StepThrough)
            }
            SteppingMode::OutOfStatement => {
                step_out_target(debug_info, frames, 0, instruction_set).map(StepPlan::RunTo)
            }
            SteppingMode::StepInstruction => Err(DebugError::Other(
                "An instruction step has no statement target.".to_string(),
            )),
        }
    }
}

/// The halt location where a step out of `frames[index]` stops.
///
/// - An inlined function returns at the end of its address range that holds the program counter.
/// - Another function returns to its caller. The target is the first halt location at or after
///   the return address of the call.
/// - An exception handler returns to the interrupted instruction, so the target is the first halt
///   location at or after it.
pub(crate) fn step_out_target(
    debug_info: &DebugInfo,
    frames: &[StackFrame],
    index: usize,
    instruction_set: Option<InstructionSet>,
) -> Result<VerifiedBreakpoint, DebugError> {
    let FrameFunction {
        function,
        address,
        caller,
    } = frame_function(debug_info, frames, index)?;

    if function
        .attribute(debug_info, gimli::DW_AT_noreturn)
        .is_some()
    {
        return Err(DebugError::Other(format!(
            "Function {:?} is marked as `noreturn`. Cannot step out of this function.",
            function
                .function_name(debug_info)
                .as_deref()
                .unwrap_or("<unknown>")
        )));
    }

    if function.is_inline() {
        // The first halt location after the range that holds the program counter, outside the
        // other ranges of the function.
        let mut address = address;
        while let Some(range) = function
            .ranges
            .iter()
            .find(|range| range.contains(&address))
        {
            address = VerifiedBreakpoint::for_address(debug_info, range.end)
                .map_err(final_error)?
                .address;
        }
        return VerifiedBreakpoint::for_address(debug_info, address).map_err(final_error);
    }

    let Some(caller_frame) = frames.get(caller) else {
        return Err(DebugError::Other(
            "The stack has no caller frame to step out to.".to_string(),
        ));
    };
    let caller_pc: u64 = caller_frame.pc.try_into()?;
    let return_address = if is_exception_entry(frames, caller) {
        // A stacked Thumb program counter can have bit 0 set. No instruction starts one byte
        // before an instruction on the other architectures, so clearing it is safe there.
        caller_pc & !1
    } else {
        caller_pc + call_return_offset(&caller_frame.pc, instruction_set)
    };
    VerifiedBreakpoint::for_address(debug_info, return_address).map_err(final_error)
}

/// `error` as an error that a retry one instruction later does not fix: the stack frames give
/// the same target.
fn final_error(error: DebugError) -> DebugError {
    match error {
        DebugError::WarnAndContinue { message } => DebugError::Other(message),
        error => error,
    }
}

/// Whether `frames[index]` is the frame that the unwinder adds for the entry of an exception
/// handler. It has the registers of the interrupted frame after it.
fn is_exception_entry(frames: &[StackFrame], index: usize) -> bool {
    !frames[index].is_inlined
        && frames
            .get(index + 1)
            .is_some_and(|next| next.registers == frames[index].registers)
}

/// The function of a stack frame.
struct FrameFunction<'debug_info> {
    function: FunctionDie<'debug_info>,
    /// The program counter of the frame's function, and of the functions inlined into it.
    address: u64,
    /// The index of the first frame of the caller.
    caller: usize,
}

/// The function of `frames[index]`.
fn frame_function<'debug_info>(
    debug_info: &'debug_info DebugInfo,
    frames: &[StackFrame],
    index: usize,
) -> Result<FrameFunction<'debug_info>, DebugError> {
    if is_exception_entry(frames, index) {
        return Err(DebugError::Other(
            "The frame is the entry of an exception handler.".to_string(),
        ));
    }
    // The frames of the functions inlined into a function come before it, the innermost first.
    let first = frames[..index]
        .iter()
        .rposition(|frame| !frame.is_inlined)
        .map_or(0, |position| position + 1);
    let caller = frames[index..]
        .iter()
        .position(|frame| !frame.is_inlined)
        .map_or(frames.len(), |position| index + position + 1);

    let address: u64 = frames[first].pc.try_into()?;
    let (_, mut functions) = debug_info.get_function_dies(address)?;
    if functions.len() != caller - first {
        return Err(DebugError::Other(format!(
            "The inlined functions at {address:#010x} do not match the stack."
        )));
    }
    let function = functions.swap_remove(functions.len() - 1 - (index - first));
    Ok(FrameFunction {
        function,
        address,
        caller,
    })
}

/// The core operations that run a planned step.
pub(crate) trait StepCore {
    fn core_status(&mut self) -> Result<CoreStatus, Error>;
    fn program_counter_value(&mut self) -> Result<u64, DebugError>;
    /// Steps one instruction, and returns the new program counter.
    fn single_step(&mut self) -> Result<u64, Error>;
    fn resume(&mut self) -> Result<(), Error>;
    fn wait_for_halt(&mut self, timeout: Duration) -> Result<(), Error>;
    /// Halts the core, and returns the program counter.
    fn force_halt(&mut self, timeout: Duration) -> Result<u64, Error>;
    fn breakpoints(&mut self) -> Result<Vec<Option<u64>>, Error>;
    fn set_breakpoint(&mut self, unit: usize, address: u64) -> Result<(), Error>;
    fn clear_breakpoint(&mut self, unit: usize) -> Result<(), Error>;
}

impl<T: CoreInterface> StepCore for T {
    fn core_status(&mut self) -> Result<CoreStatus, Error> {
        self.status()
    }

    fn program_counter_value(&mut self) -> Result<u64, DebugError> {
        let value = self.read_core_reg(self.program_counter().id())?;
        Ok(value.try_into()?)
    }

    fn single_step(&mut self) -> Result<u64, Error> {
        Ok(self.step()?.pc)
    }

    fn resume(&mut self) -> Result<(), Error> {
        self.run()
    }

    fn wait_for_halt(&mut self, timeout: Duration) -> Result<(), Error> {
        self.wait_for_core_halted(timeout)
    }

    fn force_halt(&mut self, timeout: Duration) -> Result<u64, Error> {
        Ok(self.halt(timeout)?.pc)
    }

    fn breakpoints(&mut self) -> Result<Vec<Option<u64>>, Error> {
        self.hw_breakpoints()
    }

    fn set_breakpoint(&mut self, unit: usize, address: u64) -> Result<(), Error> {
        self.set_hw_breakpoint(unit, address)
    }

    fn clear_breakpoint(&mut self, unit: usize) -> Result<(), Error> {
        self.clear_hw_breakpoint(unit)
    }
}

/// Single-steps the core through the address `ranges` of a source line, then runs it to the first
/// halt location at or after the instruction where it left them. A breakpoint on the way ends
/// the step.
fn step_through(
    core: &mut impl StepCore,
    debug_info: &DebugInfo,
    ranges: &[Range<u64>],
) -> Result<(CoreStatus, u64), DebugError> {
    let (status, landing) = step_while(core, |pc| ranges.iter().any(|range| range.contains(&pc)))?;
    if matches!(status, CoreStatus::Halted(HaltReason::Breakpoint(_))) {
        return Ok((status, landing));
    }
    let target = VerifiedBreakpoint::for_address(debug_info, landing)?;
    run_to_address(landing, target.address, core)
}

/// Runs the core from `program_counter` to `target_address` with a hardware breakpoint. Without a
/// free breakpoint unit, it single-steps to the target.
///
/// Returns the status and the program counter when the core reaches the target, halts at
/// another breakpoint, or does not halt within 1 s (then the core is halted where it is).
fn run_to_address(
    program_counter: u64,
    target_address: u64,
    core: &mut impl StepCore,
) -> Result<(CoreStatus, u64), DebugError> {
    if target_address == program_counter {
        return Ok((core.core_status()?, program_counter));
    }

    let breakpoints = core.breakpoints()?;
    let unit = breakpoints.iter().position(Option::is_none).unwrap_or(0);
    if core.set_breakpoint(unit, target_address).is_err() {
        return step_while(core, |pc| pc != target_address);
    }

    core.resume()?;
    // It is possible that we are stepping over long running instructions.
    let status = core.wait_for_halt(Duration::from_millis(1000));

    // Restore the breakpoint that the unit held.
    if let Some(Some(previous)) = breakpoints.get(unit) {
        core.set_breakpoint(unit, *previous)?;
    } else {
        core.clear_breakpoint(unit)?;
    }

    match status {
        // The core can halt at another breakpoint before the target. Control goes back to the
        // user there.
        Ok(()) => {
            let status = core.core_status()?;
            Ok((status, core.program_counter_value()?))
        }
        Err(error) => {
            let program_counter = core.force_halt(Duration::from_millis(500))?;
            if matches!(
                error,
                Error::Arm(ArmError::Timeout)
                    | Error::Riscv(RiscvError::Timeout)
                    | Error::Xtensa(XtensaError::Timeout)
            ) {
                tracing::error!(
                    "The core did not halt after stepping to {target_address:#010X}. Forced a halt at {program_counter:#010X}. Long running operations between debug steps are not currently supported."
                );
                Ok((core.core_status()?, program_counter))
            } else {
                Err(DebugError::Other(format!(
                    "Unexpected error while waiting for the core to halt after stepping to {target_address:#010X}. Forced a halt at {program_counter:#010X}. {error:?}."
                )))
            }
        }
    }
}

/// Single-steps the core while `keep_stepping` holds for the program counter.
///
/// Returns the status and the program counter at the first instruction where `keep_stepping` is
/// false, or where the core halts at a breakpoint.
fn step_while(
    core: &mut impl StepCore,
    keep_stepping: impl Fn(u64) -> bool,
) -> Result<(CoreStatus, u64), DebugError> {
    for _ in 0..MAX_SINGLE_STEPS {
        let program_counter = core.single_step()?;
        let status = core.core_status()?;
        if !keep_stepping(program_counter) {
            return Ok((status, program_counter));
        }
        match status {
            CoreStatus::Halted(HaltReason::Step | HaltReason::Request) => {}
            CoreStatus::Halted(HaltReason::Breakpoint(_)) => {
                tracing::debug!(
                    "Encountered a breakpoint at {program_counter:#010x} before the step ended."
                );
                return Ok((status, program_counter));
            }
            // This is a recoverable error kind, and can be reported to the user higher up in the call stack.
            CoreStatus::Halted(other_halt_reason) => {
                return Err(DebugError::WarnAndContinue {
                    message: format!(
                        "Target halted unexpectedly before we reached the destination address of a step operation: {other_halt_reason:?}"
                    ),
                });
            }
            // This is not a recoverable error, and will result in the debug session ending (we have no predictable way of successfully continuing the session)
            other_status => {
                return Err(DebugError::Other(format!(
                    "Target failed to reach the destination address of a step operation: {other_status:?}"
                )));
            }
        }
    }
    Err(DebugError::WarnAndContinue {
        message: format!("Stopped the step after {MAX_SINGLE_STEPS} instructions."),
    })
}

#[cfg(test)]
pub(crate) mod test {
    use super::{
        StepCore, StepPlan, SteppingMode, frame_function, is_exception_entry, run_to_address,
        step_out_target, step_while,
    };
    use crate::{
        ColumnType, DebugError, DebugInfo, SourceLocation, StackFrame, VerifiedBreakpoint,
    };
    use probe_rs::{
        BreakpointCause, CoreStatus, Error, HaltReason, InstructionSet,
        architecture::riscv::communication_interface::RiscvError,
    };
    use std::{collections::VecDeque, fmt::Write, path::PathBuf, time::Duration};

    /// The step targets for each of `frames`, as text with one block per frame.
    ///
    /// - Frame 0 gets the plan of step over, step into and step out, from `step_frames`: the
    ///   frames that a step unwinds, [`super::STEP_STACK_FRAMES`] at most.
    /// - Every other frame gets its step out target, and the target of a step into that lands at
    ///   the entry of the function in the frame before it. An exception entry calls no function.
    pub(crate) fn stepping_report(
        debug_info: &DebugInfo,
        step_frames: &[StackFrame],
        frames: &[StackFrame],
        instruction_set: Option<InstructionSet>,
    ) -> String {
        let mut report = String::new();
        for (index, frame) in frames.iter().enumerate() {
            let pc: u64 = frame.pc.try_into().unwrap();
            let inlined = if frame.is_inlined { " (inlined)" } else { "" };
            writeln!(
                report,
                "#{index} {}{inlined} @ {pc:#010x}",
                frame.function_name
            )
            .unwrap();
            if let Some(location) = &frame.source_location {
                write_location(&mut report, "     at", location);
            }

            if index == 0 {
                for (name, mode) in [
                    ("over", SteppingMode::OverStatement),
                    ("into", SteppingMode::IntoStatement),
                    ("out ", SteppingMode::OutOfStatement),
                ] {
                    match mode.plan(debug_info, step_frames, instruction_set) {
                        Ok(StepPlan::RunTo(target)) => write_target(&mut report, name, &target),
                        Ok(StepPlan::StepThrough(ranges)) => {
                            let ranges = ranges
                                .iter()
                                .map(|range| format!("{:#010x}..{:#010x}", range.start, range.end))
                                .collect::<Vec<_>>()
                                .join(", ");
                            writeln!(report, "  {name} steps through {ranges}").unwrap();
                        }
                        Err(error) => write_error(&mut report, name, &error),
                    }
                }
            } else if is_exception_entry(frames, index) {
                report.push_str("  exception entry\n");
            } else {
                match step_out_target(debug_info, frames, index, instruction_set) {
                    Ok(target) => write_target(&mut report, "out ", &target),
                    Err(error) => write_error(&mut report, "out ", &error),
                }
                if !is_exception_entry(frames, index - 1) {
                    write_landing(&mut report, debug_info, frames, index - 1);
                }
            }
            report.push('\n');
        }
        report
    }

    /// Writes where a step into stops when it lands at the entry of the function of
    /// `frames[callee]`.
    fn write_landing(
        report: &mut String,
        debug_info: &DebugInfo,
        frames: &[StackFrame],
        callee: usize,
    ) {
        let landing = frame_function(debug_info, frames, callee).and_then(|frame| {
            frame
                .function
                .low_pc()
                .ok_or_else(|| DebugError::Other("no address".to_string()))
        });
        let landing = match landing {
            Ok(landing) => landing,
            Err(error) => return write_error(report, "into", &error),
        };
        match VerifiedBreakpoint::for_address(debug_info, landing) {
            Ok(target) => write_target(report, "into", &target),
            Err(error) => write_error(report, "into", &error),
        }
    }

    fn write_target(report: &mut String, name: &str, target: &VerifiedBreakpoint) {
        write_location(
            report,
            &format!("  {name} {:#010x}", target.address),
            &target.source_location,
        );
    }

    fn write_error(report: &mut String, name: &str, error: &DebugError) {
        writeln!(report, "  {name} error: {error}").unwrap();
    }

    /// Writes `prefix`, the short path and position of `location`, and the source line under it
    /// when the file is in this repository.
    fn write_location(report: &mut String, prefix: &str, location: &SourceLocation) {
        let path = location.path.to_string_lossy().replace('\\', "/");
        write!(report, "{prefix} {}", short_path(&path)).unwrap();
        if let Some(line) = location.line {
            write!(report, ":{line}").unwrap();
        }
        if let Some(ColumnType::Column(column)) = location.column {
            write!(report, ":{column}").unwrap();
        }
        report.push('\n');

        if let Some(line) = location.line
            && let Some(text) = repository_source_line(&path, line)
        {
            writeln!(report, "{:>12} | {}", line, text.trim_end()).unwrap();
        }
    }

    /// `path` without the parts that depend on the machine that built the firmware.
    fn short_path(path: &str) -> &str {
        if let Some((_, rest)) = path.split_once("/debug-unwind-tests/") {
            rest
        } else if let Some((_, rest)) = path
            .split_once("/rustc/")
            .or_else(|| path.split_once("/rustlib/src/rust/"))
            && let Some((_, rest)) = rest.split_once("library/")
        {
            rest
        } else if let Some((_, rest)) = path.split_once("/index.crates.io-")
            && let Some((_, rest)) = rest.split_once('/')
        {
            rest
        } else {
            path
        }
    }

    /// The text of `line` in `path`, when `path` is a file in the `tests` folder of this crate.
    fn repository_source_line(path: &str, line: u64) -> Option<String> {
        let (_, relative) = path.split_once("/probe-rs-debug/tests/")?;
        let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join(relative);
        let source = std::fs::read_to_string(file).ok()?;
        let index = usize::try_from(line).ok()?.checked_sub(1)?;
        source.lines().nth(index).map(str::to_string)
    }

    /// A core that runs a fixed sequence of program counters.
    struct MockCore {
        pc: u64,
        /// The program counters that the core goes through. The core stays at the last one.
        trace: VecDeque<u64>,
        status: CoreStatus,
        /// The hardware breakpoint units.
        breakpoints: Vec<Option<u64>>,
        /// A single step to this address halts at a breakpoint.
        step_breakpoint: Option<u64>,
    }

    impl MockCore {
        fn new(pc: u64, trace: &[u64], breakpoints: &[Option<u64>]) -> Self {
            Self {
                pc,
                trace: trace.iter().copied().collect(),
                status: CoreStatus::Halted(HaltReason::Request),
                breakpoints: breakpoints.to_vec(),
                step_breakpoint: None,
            }
        }
    }

    impl StepCore for MockCore {
        fn core_status(&mut self) -> Result<CoreStatus, Error> {
            Ok(self.status)
        }

        fn program_counter_value(&mut self) -> Result<u64, DebugError> {
            Ok(self.pc)
        }

        fn single_step(&mut self) -> Result<u64, Error> {
            self.pc = self.trace.pop_front().unwrap_or(self.pc);
            self.status = if self.step_breakpoint == Some(self.pc) {
                CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Hardware))
            } else {
                CoreStatus::Halted(HaltReason::Step)
            };
            Ok(self.pc)
        }

        fn resume(&mut self) -> Result<(), Error> {
            self.status = CoreStatus::Running;
            while let Some(pc) = self.trace.pop_front() {
                self.pc = pc;
                if self.breakpoints.contains(&Some(pc)) {
                    self.status =
                        CoreStatus::Halted(HaltReason::Breakpoint(BreakpointCause::Hardware));
                    break;
                }
            }
            Ok(())
        }

        fn wait_for_halt(&mut self, _timeout: Duration) -> Result<(), Error> {
            match self.status {
                CoreStatus::Halted(_) => Ok(()),
                _ => Err(Error::Riscv(RiscvError::Timeout)),
            }
        }

        fn force_halt(&mut self, _timeout: Duration) -> Result<u64, Error> {
            self.status = CoreStatus::Halted(HaltReason::Request);
            Ok(self.pc)
        }

        fn breakpoints(&mut self) -> Result<Vec<Option<u64>>, Error> {
            Ok(self.breakpoints.clone())
        }

        fn set_breakpoint(&mut self, unit: usize, address: u64) -> Result<(), Error> {
            let unit = self
                .breakpoints
                .get_mut(unit)
                .ok_or_else(|| Error::Other("no breakpoint unit".to_string()))?;
            *unit = Some(address);
            Ok(())
        }

        fn clear_breakpoint(&mut self, unit: usize) -> Result<(), Error> {
            self.breakpoints[unit] = None;
            Ok(())
        }
    }

    fn in_line(pc: u64) -> bool {
        (0x10..0x20).contains(&pc)
    }

    #[test]
    fn step_while_stops_at_a_breakpoint_in_the_line() {
        let mut core = MockCore::new(0x14, &[0x18, 0x1c, 0x40], &[None]);
        core.step_breakpoint = Some(0x1c);

        let (status, pc) = step_while(&mut core, in_line).unwrap();

        assert_eq!(pc, 0x1c);
        assert!(matches!(
            status,
            CoreStatus::Halted(HaltReason::Breakpoint(_))
        ));
    }

    #[test]
    fn step_while_ends_a_line_that_loops_on_itself() {
        let mut core = MockCore::new(0x14, &[0x18], &[None]);

        let result = step_while(&mut core, in_line);

        assert!(matches!(result, Err(DebugError::WarnAndContinue { .. })));
    }

    #[test]
    fn run_to_address_clears_the_unit_that_it_used() {
        let mut core = MockCore::new(0x14, &[0x18, 0x40, 0x44], &[Some(0x100), None]);

        let (_, pc) = run_to_address(0x14, 0x40, &mut core).unwrap();

        assert_eq!(pc, 0x40);
        assert_eq!(core.breakpoints, [Some(0x100), None]);
    }

    #[test]
    fn run_to_address_restores_the_breakpoint_that_it_replaced() {
        let mut core = MockCore::new(0x14, &[0x18, 0x40, 0x44], &[Some(0x100)]);

        let (_, pc) = run_to_address(0x14, 0x40, &mut core).unwrap();

        assert_eq!(pc, 0x40);
        assert_eq!(core.breakpoints, [Some(0x100)]);
    }

    #[test]
    fn run_to_address_without_breakpoint_units_steps_to_the_target() {
        let mut core = MockCore::new(0x14, &[0x08, 0x30, 0x40, 0x44], &[]);

        let (_, pc) = run_to_address(0x14, 0x40, &mut core).unwrap();

        assert_eq!(pc, 0x40);
    }

    #[test]
    fn run_to_address_halts_a_core_that_does_not_reach_the_target() {
        let mut core = MockCore::new(0x14, &[0x18, 0x1c], &[None]);

        let (status, pc) = run_to_address(0x14, 0x40, &mut core).unwrap();

        assert_eq!(pc, 0x1c);
        assert_eq!(status, CoreStatus::Halted(HaltReason::Request));
        assert_eq!(core.breakpoints, [None]);
    }
}
