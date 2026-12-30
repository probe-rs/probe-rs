use super::{
    DebugError, DebugRegisters, StackFrame, VerifiedBreakpoint, debug_info::DebugInfo,
    debug_info::call_return_offset, exception_handler_for_core, function_die::FunctionDie,
    source_instructions::line_address_ranges,
};
use probe_rs::{
    Core, CoreInterface, CoreStatus, Error, HaltReason, InstructionSet,
    architecture::{
        arm::ArmError, riscv::communication_interface::RiscvError,
        xtensa::communication_interface::XtensaError,
    },
};
use std::{
    ops::{ControlFlow, Range},
    time::Duration,
};
use typed_path::TypedPathBuf;

mod line_code;

use line_code::LineCode;

/// The stack frames that a step plans from: the current function and the functions inlined into
/// it, the first frame of its caller, and the frame after an exception entry. `unwind` adds the
/// frames of a function and of its inlined functions at once.
pub(crate) const STEP_STACK_FRAMES: usize = 16;

/// The most single steps, and the most runs, that one statement step makes, so that a line that
/// loops on itself ends.
const MAX_SINGLE_STEPS: usize = 1000;

/// Stepping granularity for stepping through a program during debug.
#[derive(Clone, Debug)]
pub enum SteppingMode {
    /// Special case, where we aren't stepping, but we are trying to find the next valid breakpoint.
    /// - The validity of halt locations are defined as target instructions that live between the end of the prologue, and the start of the end sequence of a [`gimli::read::LineRow`].
    BreakPoint,
    /// Advance one machine instruction at a time.
    StepInstruction,
    /// Step to the next source line, over the functions that the current line calls.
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
    /// Single-step through the source line.
    StepThrough(LineStep),
}

/// A step through the source line of a function.
#[derive(Debug)]
pub(crate) struct LineStep {
    /// The address ranges of the line, from [`line_address_ranges`].
    ranges: Vec<Range<u64>>,
    /// The address ranges of the function, with the code inlined into it.
    function: Vec<Range<u64>>,
    /// The number of functions at the program counter: the function and the inlined ones.
    inline_depth: usize,
    /// The address ranges of the innermost of these functions.
    innermost: Vec<Range<u64>>,
    /// The address where the function returns to.
    return_address: Option<u64>,
    /// The file and line.
    line: Option<(TypedPathBuf, u64)>,
    /// The stack depth of the function.
    depth: StackDepth,
    /// Step over the functions that the line calls, instead of into them.
    over_calls: bool,
}

/// How deep a frame is in the stack, which grows down on all supported architectures.
#[derive(Debug, Clone, Copy)]
struct StackDepth {
    canonical_frame_address: Option<u64>,
    stack_pointer: Option<u64>,
}

impl StackDepth {
    fn of(frame: &StackFrame) -> Self {
        Self {
            canonical_frame_address: frame.canonical_frame_address,
            stack_pointer: frame
                .registers
                .get_stack_pointer()
                .and_then(|register| register.value)
                .and_then(|value| value.try_into().ok()),
        }
    }

    /// The canonical frame addresses of `self` and `other`. Without CFI they are unknown, so this
    /// gives the stack pointers.
    fn compare(self, other: StackDepth) -> Option<(u64, u64)> {
        match (self.canonical_frame_address, other.canonical_frame_address) {
            (Some(start), Some(other)) => Some((start, other)),
            _ => self.stack_pointer.zip(other.stack_pointer),
        }
    }

    /// Whether the code at `other`, inside the stepped function or not (`in_function`), is in a
    /// function that the stepped function called.
    fn in_callee(self, other: StackDepth, in_function: bool) -> bool {
        self.compare(other)
            .is_some_and(|(start, other)| other < start || (other == start && !in_function))
    }

    /// Whether `other` is deeper in the stack.
    fn below(self, other: StackDepth) -> bool {
        self.compare(other)
            .is_some_and(|(start, other)| other < start)
    }

    /// Whether `other` is the same frame.
    fn frame_match(self, other: StackDepth) -> FrameMatch {
        match (self.canonical_frame_address, other.canonical_frame_address) {
            (Some(start), Some(other)) if start == other => FrameMatch::Same,
            (Some(_), Some(_)) => FrameMatch::Other,
            _ => FrameMatch::Guess(
                self.stack_pointer
                    .zip(other.stack_pointer)
                    .is_none_or(|(start, other)| start == other),
            ),
        }
    }
}

/// Whether the core is in the stepped frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameMatch {
    /// The canonical frame addresses are the same.
    Same,
    /// The canonical frame addresses differ.
    Other,
    /// Without CFI on a side, whether the stack pointers are the same, or unknown. A function
    /// without CFI can have moved the stack pointer, so a mismatch can be the stepped frame too.
    Guess(bool),
}

impl FrameMatch {
    /// Whether it is the stepped frame, taking the stack pointers at their word.
    fn likely(self) -> bool {
        matches!(self, Self::Same | Self::Guess(true))
    }

    /// Whether it can be the stepped frame.
    fn possible(self) -> bool {
        self != Self::Other
    }
}

/// The instruction where a step left the line.
struct Arrival {
    address: u64,
    depth: StackDepth,
    /// The frame was entered from an exception.
    interrupted: bool,
    /// The address where the function at the instruction returns to.
    returns_to: Result<u64, DebugError>,
    /// It returns where the stepped function does.
    same_return: bool,
}

impl Arrival {
    /// The arrival at the stack `frames`, for a stepped function that returns to
    /// `stepped_return`.
    fn new(
        frames: &[StackFrame],
        instruction_set: Option<InstructionSet>,
        stepped_return: Option<u64>,
    ) -> Result<Self, DebugError> {
        let caller = caller_index(frames, 0);
        let returns_to = return_address(frames, caller, instruction_set);
        Ok(Self {
            address: frames[0].pc.try_into()?,
            depth: StackDepth::of(&frames[0]),
            interrupted: caller < frames.len() && is_exception_entry(frames, caller),
            same_return: returns_to.as_ref().ok() == stepped_return.as_ref(),
            returns_to,
        })
    }
}

/// What a step through a line does at the instruction where it leaves the line.
#[derive(Clone, Debug)]
pub(crate) enum Landing {
    /// Run to the address, which ends the step.
    Stop(u64),
    /// Run to the return address in the stepped function, and step on through the line. A hit of
    /// the return address in another frame resumes the run.
    ReturnTo(u64),
    /// Step on through the line and these address ranges: code that the line calls inlined.
    StepOn(Vec<Range<u64>>),
}

impl LineStep {
    /// The line step at `frames[0]`.
    fn new(
        debug_info: &DebugInfo,
        frames: &[StackFrame],
        instruction_set: Option<InstructionSet>,
        over_calls: bool,
    ) -> Result<Self, DebugError> {
        let frame = &frames[0];
        let program_counter: u64 = frame.pc.try_into()?;
        let ranges = line_address_ranges(debug_info, program_counter)?;
        let functions = debug_info
            .get_function_dies(program_counter)
            .map(|(_, functions)| functions)
            .unwrap_or_default();
        let return_address = return_address(frames, caller_index(frames, 0), instruction_set).ok();
        Ok(Self {
            // A recursive call on the line can return to its own line. Where the function
            // returns, the step leaves the line.
            ranges: match return_address {
                Some(address) if address != program_counter => without(ranges, address),
                _ => ranges,
            },
            function: functions
                .first()
                .map(|function| function.ranges.clone())
                .unwrap_or_default(),
            inline_depth: functions.len(),
            innermost: functions
                .last()
                .map(|function| function.ranges.clone())
                .unwrap_or_default(),
            return_address,
            line: frame
                .source_location
                .as_ref()
                .and_then(|location| Some((location.path.clone(), location.line?))),
            depth: StackDepth::of(frame),
            over_calls,
        })
    }

    /// What the step does where it left the line, with the stack `frames` there.
    pub(crate) fn landing(
        &self,
        debug_info: &DebugInfo,
        frames: &[StackFrame],
        instruction_set: Option<InstructionSet>,
    ) -> Result<Landing, DebugError> {
        let Some(frame) = frames.first() else {
            return Err(DebugError::WarnAndContinue {
                message: "The stack has no frame at the program counter.".to_string(),
            });
        };
        let address: u64 = frame.pc.try_into()?;

        // The function returned. After an exception handler the stack can be another one, so
        // the stack depth does not show it.
        if self.return_address == Some(address) {
            return stop_at(debug_info, address);
        }
        match self.call_landing(debug_info, frames, instruction_set) {
            Ok(Some(landing)) => return Ok(landing),
            Ok(None) => {}
            Err(error) => tracing::debug!("Stopping the step at {address:#010x}: {error}"),
        }
        if self.over_calls
            && let Some(ranges) = self.inlined_call(debug_info, address, self.in_function(address))
        {
            return Ok(Landing::StepOn(ranges));
        }
        stop_at(debug_info, address)
    }

    /// Whether `address` is in the stepped function, or in code inlined into it.
    fn in_function(&self, address: u64) -> bool {
        self.function.iter().any(|range| range.contains(&address))
    }

    /// Whether `frames` are at the stack depth of the stepped function.
    pub(crate) fn in_stepped_frame(&self, frames: &[StackFrame]) -> FrameMatch {
        frames.first().map_or(FrameMatch::Guess(true), |frame| {
            self.depth.frame_match(StackDepth::of(frame))
        })
    }

    /// How the step goes on at `frames[0]` in a function that the line called, or in an exception
    /// handler. `None` when `frames[0]` is in neither.
    fn call_landing(
        &self,
        debug_info: &DebugInfo,
        frames: &[StackFrame],
        instruction_set: Option<InstructionSet>,
    ) -> Result<Option<Landing>, DebugError> {
        let arrival = Arrival::new(frames, instruction_set, self.return_address)?;
        if !self.called(debug_info, &arrival) {
            return Ok(None);
        }

        let stop_in_callee = !arrival.interrupted && !self.over_calls;
        if stop_in_callee
            && let Ok(target) = VerifiedBreakpoint::for_address(debug_info, arrival.address)
        {
            return Ok(Some(Landing::Stop(target.address)));
        }
        let returns_to = arrival.returns_to?;
        // A tail call returns where the stepped function does. A recursive call can too, but its
        // stack is deeper.
        if arrival.same_return && !self.depth.below(arrival.depth) {
            return stop_at(debug_info, returns_to).map(Some);
        }
        Ok(Some(Landing::ReturnTo(returns_to)))
    }

    /// Whether the step left the line into a function that the line called, or into an
    /// exception handler.
    fn called(&self, debug_info: &DebugInfo, arrival: &Arrival) -> bool {
        // A call can leave the stack pointer as it is until the callee's prologue, as `call8`
        // on Xtensa does, so the entry of a function is a call also at the same stack depth. A
        // branch back to the entry of the stepped function returns where the function does.
        let at_entry = is_function_entry(debug_info, arrival.address) && !arrival.same_return;
        let deeper = self
            .depth
            .in_callee(arrival.depth, self.in_function(arrival.address));
        arrival.interrupted || at_entry || deeper
    }

    /// The address ranges of the function inlined at `address` that the line calls.
    fn inlined_call(
        &self,
        debug_info: &DebugInfo,
        address: u64,
        in_function: bool,
    ) -> Option<Vec<Range<u64>>> {
        if !in_function {
            return None;
        }
        let (_, functions) = debug_info.get_function_dies(address).ok()?;
        // The same instance of the innermost function as at the start of the step.
        let parent_depth = self.inline_depth.checked_sub(1)?;
        let parent = functions.get(parent_depth)?;
        if parent.ranges != self.innermost {
            return None;
        }
        let inlined = functions.get(self.inline_depth)?;
        let call = inlined.inline_call_location(debug_info)?;
        let (path, line) = self.line.as_ref()?;
        (call.path == *path && call.line == Some(*line)).then(|| inlined.ranges.clone())
    }
}

/// Whether `address` is the first instruction of a function.
fn is_function_entry(debug_info: &DebugInfo, address: u64) -> bool {
    debug_info
        .get_function_dies(address)
        .is_ok_and(|(_, functions)| {
            functions.first().and_then(|function| function.low_pc()) == Some(address)
        })
}

/// `ranges` without the instruction at `address`.
fn without(ranges: Vec<Range<u64>>, address: u64) -> Vec<Range<u64>> {
    ranges
        .into_iter()
        .flat_map(|range| {
            if range.contains(&address) {
                vec![range.start..address, address + 1..range.end]
            } else {
                vec![range]
            }
        })
        .filter(|range| !range.is_empty())
        .collect()
}

/// Stops at the first halt location at or after `address`.
fn stop_at(debug_info: &DebugInfo, address: u64) -> Result<Landing, DebugError> {
    VerifiedBreakpoint::for_address(debug_info, address).map(|target| Landing::Stop(target.address))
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
        core: &mut Core<'_>,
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
        let instruction_set = core.instruction_set().ok();
        match plan {
            StepPlan::RunTo(target) => run_to_address(program_counter, target.address, core),
            StepPlan::StepThrough(line) => step_through(
                core,
                line.ranges.clone(),
                |core| match unwind_core(core, debug_info) {
                    Ok((frames, instruction_set)) if !frames.is_empty() => {
                        line.landing(debug_info, &frames, instruction_set)
                    }
                    _ => stop_at(debug_info, core.program_counter_value()?),
                },
                |core| {
                    Ok(unwind_core(core, debug_info)
                        .map_or(FrameMatch::Guess(true), |(frames, _)| {
                            line.in_stepped_frame(&frames)
                        }))
                },
                |ranges| LineCode::scan(debug_info, instruction_set, ranges),
            ),
        }
    }

    /// Plans the step on the halted `core`.
    ///
    /// The program counter can be at an instruction without line information, for example in an
    /// epilogue. Then this steps one instruction and tries again, a few times.
    fn plan_with_retries(
        &self,
        core: &mut Core<'_>,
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
        let (frames, instruction_set) = unwind_core(core, debug_info)?;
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
                LineStep::new(debug_info, frames, instruction_set, true).map(StepPlan::StepThrough)
            }
            SteppingMode::IntoStatement => {
                LineStep::new(debug_info, frames, instruction_set, false).map(StepPlan::StepThrough)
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

/// The stack frames of the halted `core`, [`STEP_STACK_FRAMES`] at most, and its instruction set.
fn unwind_core(
    core: &mut impl CoreInterface,
    debug_info: &DebugInfo,
) -> Result<(Vec<StackFrame>, Option<InstructionSet>), DebugError> {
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
    Ok((frames, instruction_set))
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

    let return_address = return_address(frames, caller, instruction_set)?;
    VerifiedBreakpoint::for_address(debug_info, return_address).map_err(final_error)
}

/// The address where the function before `frames[caller]` returns to: the return address of
/// the call, or the interrupted instruction when `frames[caller]` is an exception entry.
fn return_address(
    frames: &[StackFrame],
    caller: usize,
    instruction_set: Option<InstructionSet>,
) -> Result<u64, DebugError> {
    let Some(caller_frame) = frames.get(caller) else {
        return Err(DebugError::Other(
            "The stack has no caller frame to step out to.".to_string(),
        ));
    };
    let caller_pc: u64 = caller_frame.pc.try_into()?;
    Ok(if is_exception_entry(frames, caller) {
        // A stacked Thumb program counter can have bit 0 set. No instruction starts one byte
        // before an instruction on the other architectures, so clearing it is safe there.
        caller_pc & !1
    } else {
        caller_pc + call_return_offset(&caller_frame.pc, instruction_set)
    })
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

/// The index of the first frame of the caller of `frames[index]`.
fn caller_index(frames: &[StackFrame], index: usize) -> usize {
    frames[index..]
        .iter()
        .position(|frame| !frame.is_inlined)
        .map_or(frames.len(), |position| index + position + 1)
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
    let caller = caller_index(frames, index);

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
    /// Whether the program counter is inside a Thumb `it` block, where the line's decoded
    /// instructions do not show which ones are conditional.
    fn in_it_block(&mut self) -> Result<bool, DebugError>;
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

impl StepCore for Core<'_> {
    fn core_status(&mut self) -> Result<CoreStatus, Error> {
        self.status()
    }

    fn program_counter_value(&mut self) -> Result<u64, DebugError> {
        Ok(self.read_core_reg(self.program_counter().id())?)
    }

    fn in_it_block(&mut self) -> Result<bool, DebugError> {
        if !matches!(self.instruction_set(), Ok(InstructionSet::Thumb2)) {
            return Ok(false);
        }
        let Some(status) = self.registers().psr() else {
            return Ok(false);
        };
        let status: u32 = self.read_core_reg(status.id())?;
        // The IT bits of xPSR and CPSR: IT[1:0] in bits 26:25, IT[7:2] in bits 15:10.
        Ok(status & 0x0600_fc00 != 0)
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
        self.set_hw_breakpoint_unit(unit, address)
    }

    fn clear_breakpoint(&mut self, unit: usize) -> Result<(), Error> {
        self.clear_hw_breakpoint_unit(unit)
    }
}

/// How a step through a line goes on.
struct LineRules<L, F, S> {
    /// What the step does where it leaves the line.
    landing: L,
    /// Whether the core, at a return address, is in the stepped frame.
    in_stepped_frame: F,
    /// The decoded instructions of address ranges.
    scan: S,
}

/// Steps the core through the address `ranges` of a source line. Where it leaves them, `landing`
/// says how the step goes on, and `in_stepped_frame` whether a return address is hit in the
/// stepped frame. `scan` decodes the instructions of the ranges. A breakpoint on the way ends the
/// step.
fn step_through<C: StepCore>(
    core: &mut C,
    mut ranges: Vec<Range<u64>>,
    landing: impl FnMut(&mut C) -> Result<Landing, DebugError>,
    in_stepped_frame: impl FnMut(&mut C) -> Result<FrameMatch, DebugError>,
    scan: impl FnMut(&[Range<u64>]) -> LineCode,
) -> Result<(CoreStatus, u64), DebugError> {
    let mut rules = LineRules {
        landing,
        in_stepped_frame,
        scan,
    };
    let mut program_counter = core.program_counter_value()?;
    for _ in 0..MAX_SINGLE_STEPS {
        match step_to_landing(core, &mut ranges, program_counter, &mut rules)? {
            ControlFlow::Continue(pc) => program_counter = pc,
            ControlFlow::Break(stop) => return Ok(stop),
        }
    }
    Err(DebugError::WarnAndContinue {
        message: format!("Stopped the step after {MAX_SINGLE_STEPS} calls."),
    })
}

/// Steps through `ranges` from `program_counter` to the next landing, and follows it. Continues
/// with the program counter where the step goes on through the line, or breaks with the status
/// where the step ends.
fn step_to_landing<C: StepCore>(
    core: &mut C,
    ranges: &mut Vec<Range<u64>>,
    program_counter: u64,
    rules: &mut LineRules<
        impl FnMut(&mut C) -> Result<Landing, DebugError>,
        impl FnMut(&mut C) -> Result<FrameMatch, DebugError>,
        impl FnMut(&[Range<u64>]) -> LineCode,
    >,
) -> Result<ControlFlow<(CoreStatus, u64), u64>, DebugError> {
    let code = (rules.scan)(ranges);
    let program_counter =
        match step_in_ranges(core, &code, program_counter, &mut rules.in_stepped_frame)? {
            ControlFlow::Continue(pc) => pc,
            ControlFlow::Break(stop) => return Ok(ControlFlow::Break(stop)),
        };
    match (rules.landing)(core)? {
        Landing::Stop(target) => {
            run_to_address(program_counter, target, core).map(ControlFlow::Break)
        }
        Landing::ReturnTo(address) => {
            return_to(core, program_counter, address, &mut rules.in_stepped_frame)
        }
        Landing::StepOn(more) => {
            ranges.extend(more);
            Ok(ControlFlow::Continue(program_counter))
        }
    }
}

/// Steps the core from `program_counter` while it is in the line of `code`. From a decoded
/// instruction it runs the core to the stops of `code`, and it single-steps the other
/// instructions. Continues with the program counter outside the line, or breaks with the status
/// at another breakpoint.
fn step_in_ranges<C: StepCore>(
    core: &mut C,
    code: &LineCode,
    mut program_counter: u64,
    in_stepped_frame: &mut impl FnMut(&mut C) -> Result<FrameMatch, DebugError>,
) -> Result<ControlFlow<(CoreStatus, u64), u64>, DebugError> {
    for _ in 0..MAX_SINGLE_STEPS {
        if !code.contains(program_counter) {
            return Ok(ControlFlow::Continue(program_counter));
        }
        let moved = if can_run(core, code, program_counter)? {
            run_through(core, code, program_counter, in_stepped_frame)?
        } else {
            single_step_while(core, |pc| code.contains(pc) && !code.runs_from(pc))?
        };
        match moved {
            ControlFlow::Continue(pc) => program_counter = pc,
            ControlFlow::Break(stop) => return Ok(ControlFlow::Break(stop)),
        }
    }
    Err(DebugError::WarnAndContinue {
        message: format!("Stopped the step after {MAX_SINGLE_STEPS} runs through the line."),
    })
}

/// Whether the core can run from `program_counter` to the stops of `code`: the instruction there
/// is decoded and does not go anywhere, the line has stops, and the core is not in a Thumb `it`
/// block.
fn can_run(
    core: &mut impl StepCore,
    code: &LineCode,
    program_counter: u64,
) -> Result<bool, DebugError> {
    if !code.runs_from(program_counter) || code.stops().is_empty() {
        return Ok(false);
    }
    Ok(!core.in_it_block()?)
}

/// Runs the core from the decoded instruction at `program_counter` to one of the stops of `code`
/// in the stepped frame. Without enough free breakpoint units for all of them, it runs to the
/// next branch instead, and single-steps it, or to the end of the decoded instructions. Continues
/// with the program counter there, or breaks with the status where the core halted at another
/// breakpoint.
fn run_through<C: StepCore>(
    core: &mut C,
    code: &LineCode,
    program_counter: u64,
    in_stepped_frame: &mut impl FnMut(&mut C) -> Result<FrameMatch, DebugError>,
) -> Result<ControlFlow<(CoreStatus, u64), u64>, DebugError> {
    let stops = code.stops();
    let breakpoints = core.breakpoints()?;
    let free = breakpoints.iter().filter(|unit| unit.is_none()).count();
    if stops.len() == 1 || missing_breakpoints(&breakpoints, &stops) <= free {
        return run_in_frame(core, &stops, in_stepped_frame, FrameMatch::possible);
    }

    let Some(branch) = code.next_branch(program_counter) else {
        return Ok(ControlFlow::Continue(program_counter));
    };
    if branch != program_counter {
        match run_in_frame(core, &[branch], in_stepped_frame, FrameMatch::possible)? {
            ControlFlow::Continue(_) => {}
            stop => return Ok(stop),
        }
    }
    if !code.runs_from(branch) {
        return Ok(ControlFlow::Continue(branch));
    }
    single_step_while(core, |_| false)
}

/// Single-steps like [`step_while`]. Breaks with the status at a breakpoint, and continues with
/// the program counter otherwise.
fn single_step_while(
    core: &mut impl StepCore,
    keep_stepping: impl Fn(u64) -> bool,
) -> Result<ControlFlow<(CoreStatus, u64), u64>, DebugError> {
    let (status, pc) = step_while(core, keep_stepping)?;
    let moved = if matches!(status, CoreStatus::Halted(HaltReason::Breakpoint(_))) {
        ControlFlow::Break((status, pc))
    } else {
        ControlFlow::Continue(pc)
    };
    Ok(moved)
}

/// The number of `targets` that no breakpoint unit holds.
fn missing_breakpoints(breakpoints: &[Option<u64>], targets: &[u64]) -> usize {
    targets
        .iter()
        .filter(|target| !breakpoints.contains(&Some(**target)))
        .count()
}

/// Runs the core from `program_counter` to the return address `address` in the stepped frame.
/// Continues there, or breaks with the status where the core halted at another breakpoint.
fn return_to<C: StepCore>(
    core: &mut C,
    program_counter: u64,
    address: u64,
    in_stepped_frame: &mut impl FnMut(&mut C) -> Result<FrameMatch, DebugError>,
) -> Result<ControlFlow<(CoreStatus, u64), u64>, DebugError> {
    if program_counter == address && in_stepped_frame(core)?.likely() {
        return Ok(ControlFlow::Continue(address));
    }
    run_in_frame(core, &[address], in_stepped_frame, FrameMatch::likely)
}

/// Runs the core until it halts at one of `targets` in the stepped frame, as `accept` judges the
/// frame match. A hit of a target in another frame resumes the run. Continues with the target, or
/// breaks with the status where the core halted at another breakpoint.
fn run_in_frame<C: StepCore>(
    core: &mut C,
    targets: &[u64],
    in_stepped_frame: &mut impl FnMut(&mut C) -> Result<FrameMatch, DebugError>,
    accept: fn(FrameMatch) -> bool,
) -> Result<ControlFlow<(CoreStatus, u64), u64>, DebugError> {
    for _ in 0..MAX_SINGLE_STEPS {
        let (status, pc) = run_until_any(core, targets)?;
        if !targets.contains(&pc) {
            return Ok(ControlFlow::Break((status, pc)));
        }
        if accept(in_stepped_frame(core)?) {
            return Ok(ControlFlow::Continue(pc));
        }
    }
    Err(DebugError::WarnAndContinue {
        message: format!("Stopped the step after {MAX_SINGLE_STEPS} halts in other frames."),
    })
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
    run_until(core, target_address)
}

/// Runs the core until it reaches `target_address`, like [`run_to_address`], also when it is
/// there already.
fn run_until(
    core: &mut impl StepCore,
    target_address: u64,
) -> Result<(CoreStatus, u64), DebugError> {
    let breakpoints = core.breakpoints()?;
    let unit = breakpoints.iter().position(Option::is_none).unwrap_or(0);
    if core.set_breakpoint(unit, target_address).is_err() {
        return step_while(core, |pc| pc != target_address);
    }

    let halt = resume_and_wait(core);

    // Restore the breakpoint that the unit held.
    if let Some(Some(previous)) = breakpoints.get(unit) {
        core.set_breakpoint(unit, *previous)?;
    } else {
        core.clear_breakpoint(unit)?;
    }

    halted_at(core, halt, &[target_address])
}

/// Runs the core until it reaches one of `targets`, like [`run_until`]. The free breakpoint
/// units must hold the targets that no unit holds yet; otherwise it single-steps to a target.
fn run_until_any(
    core: &mut impl StepCore,
    targets: &[u64],
) -> Result<(CoreStatus, u64), DebugError> {
    if let [target] = targets {
        return run_until(core, *target);
    }
    let (used, complete) = set_breakpoints(core, targets)?;
    let halt = complete.then(|| resume_and_wait(core));
    // Clear every unit, also after an error.
    let cleared: Vec<_> = used
        .into_iter()
        .map(|unit| core.clear_breakpoint(unit))
        .collect();
    cleared.into_iter().collect::<Result<(), _>>()?;
    match halt {
        Some(halt) => halted_at(core, halt, targets),
        None => step_while(core, |pc| !targets.contains(&pc)),
    }
}

/// Sets breakpoints at the `targets` that no unit holds yet, in free units. Returns the units that
/// it set, and whether all targets have a breakpoint.
fn set_breakpoints(
    core: &mut impl StepCore,
    targets: &[u64],
) -> Result<(Vec<usize>, bool), DebugError> {
    let breakpoints = core.breakpoints()?;
    let mut free = breakpoints
        .iter()
        .enumerate()
        .filter(|(_, unit)| unit.is_none())
        .map(|(unit, _)| unit);
    let mut used = Vec::new();
    let missing = targets
        .iter()
        .filter(|target| !breakpoints.contains(&Some(**target)));
    for &target in missing {
        match free.next() {
            Some(unit) if core.set_breakpoint(unit, target).is_ok() => used.push(unit),
            _ => return Ok((used, false)),
        }
    }
    Ok((used, true))
}

/// Resumes the core, and waits for it to halt.
fn resume_and_wait(core: &mut impl StepCore) -> Result<(), Error> {
    core.resume()?;
    // It is possible that we are stepping over long running instructions.
    core.wait_for_halt(Duration::from_millis(1000))
}

/// The status and the program counter after a run to `targets` that ended with `halt`. A core
/// that did not halt within the time limit is halted where it is.
fn halted_at(
    core: &mut impl StepCore,
    halt: Result<(), Error>,
    targets: &[u64],
) -> Result<(CoreStatus, u64), DebugError> {
    match halt {
        // The core can halt at another breakpoint before the target. Control goes back to the
        // user there.
        Ok(()) => {
            let status = core.core_status()?;
            Ok((status, core.program_counter_value()?))
        }
        Err(error) => {
            let program_counter = core.force_halt(Duration::from_millis(500))?;
            let targets = targets
                .iter()
                .map(|target| format!("{target:#010X}"))
                .collect::<Vec<_>>()
                .join(", ");
            if matches!(
                error,
                Error::Arm(ArmError::Timeout)
                    | Error::Riscv(RiscvError::Timeout)
                    | Error::Xtensa(XtensaError::Timeout)
            ) {
                tracing::error!(
                    "The core did not halt after stepping to {targets}. Forced a halt at {program_counter:#010X}. Long running operations between debug steps are not currently supported."
                );
                Ok((core.core_status()?, program_counter))
            } else {
                Err(DebugError::Other(format!(
                    "Unexpected error while waiting for the core to halt after stepping to {targets}. Forced a halt at {program_counter:#010X}. {error:?}."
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
        FrameMatch, Landing, LineCode, StackDepth, StepCore, StepPlan, SteppingMode,
        frame_function, is_exception_entry, line_code::Flow, run_to_address, step_out_target,
        step_through, step_while,
    };
    use crate::{
        ColumnType, DebugError, DebugInfo, SourceLocation, StackFrame, VerifiedBreakpoint,
    };
    use probe_rs::{
        BreakpointCause, CoreStatus, Error, HaltReason, InstructionSet,
        architecture::riscv::communication_interface::RiscvError,
    };
    use std::{collections::VecDeque, fmt::Write, ops::Range, path::PathBuf, time::Duration};

    /// The step targets for each of `frames`, as text with one block per frame.
    ///
    /// - Frame 0 gets the plan of step over, step into and step out, from `step_frames`: the
    ///   frames that a step unwinds, [`super::STEP_STACK_FRAMES`] at most.
    /// - Every other frame gets its step out target, and the target of a step into that lands at
    ///   the entry of the function in the frame before it. An exception entry calls no function.
    ///   A frame that called the function before it also gets the address where a step over of
    ///   the call goes on.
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
                        Ok(StepPlan::StepThrough(line)) => {
                            let ranges = line
                                .ranges
                                .iter()
                                .map(|range| format!("{:#010x}..{:#010x}", range.start, range.end))
                                .collect::<Vec<_>>()
                                .join(", ");
                            writeln!(report, "  {name} steps through {ranges}").unwrap();
                            let stops = LineCode::scan(debug_info, instruction_set, &line.ranges)
                                .stops()
                                .iter()
                                .map(|stop| format!("{stop:#010x}"))
                                .collect::<Vec<_>>()
                                .join(", ");
                            writeln!(report, "       stops at {stops}").unwrap();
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
                    if !frames[index - 1].is_inlined {
                        write_return(&mut report, debug_info, frames, index, instruction_set);
                    }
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

    /// Writes how a step over the line of `frames[index]` goes on in the function that the line
    /// called, the frame before it.
    fn write_return(
        report: &mut String,
        debug_info: &DebugInfo,
        frames: &[StackFrame],
        index: usize,
        instruction_set: Option<InstructionSet>,
    ) {
        let callee = frames[..index - 1]
            .iter()
            .rposition(|frame| !frame.is_inlined)
            .map_or(0, |position| position + 1);
        let landing = SteppingMode::OverStatement
            .plan(debug_info, &frames[index..], instruction_set)
            .and_then(|plan| match plan {
                StepPlan::StepThrough(line) => {
                    line.landing(debug_info, &frames[callee..], instruction_set)
                }
                StepPlan::RunTo(_) => unreachable!("a step over steps through the line"),
            });
        match landing {
            Ok(Landing::ReturnTo(address)) => {
                writeln!(report, "  over returns to {address:#010x}").unwrap()
            }
            Ok(other) => writeln!(report, "  over {other:?}").unwrap(),
            Err(error) => write_error(report, "over", &error),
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
        /// The number of single steps.
        single_steps: usize,
        /// The program counter is in a Thumb `it` block.
        it_block: bool,
    }

    impl MockCore {
        fn new(pc: u64, trace: &[u64], breakpoints: &[Option<u64>]) -> Self {
            Self {
                pc,
                trace: trace.iter().copied().collect(),
                status: CoreStatus::Halted(HaltReason::Request),
                breakpoints: breakpoints.to_vec(),
                step_breakpoint: None,
                single_steps: 0,
                it_block: false,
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

        fn in_it_block(&mut self) -> Result<bool, DebugError> {
            Ok(self.it_block)
        }

        fn single_step(&mut self) -> Result<u64, Error> {
            self.single_steps += 1;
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

    /// The code of ranges without a decoder.
    fn no_code(ranges: &[Range<u64>]) -> LineCode {
        LineCode::undecoded(ranges)
    }

    /// Returns the landings in order.
    fn landings(landings: &[Landing]) -> impl FnMut(&mut MockCore) -> Result<Landing, DebugError> {
        let mut landings = landings.iter().cloned().collect::<VecDeque<_>>();
        move |_| Ok(landings.pop_front().unwrap())
    }

    #[test]
    fn step_through_returns_from_a_call_and_steps_on() {
        let mut core = MockCore::new(0x14, &[0x18, 0x100, 0x104, 0x1c, 0x40], &[None]);

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[Landing::ReturnTo(0x1c), Landing::Stop(0x40)]),
            |_| Ok(FrameMatch::Same),
            no_code,
        )
        .unwrap();

        assert_eq!(pc, 0x40);
    }

    #[test]
    fn step_through_ends_at_a_breakpoint_in_a_call() {
        let mut core = MockCore::new(
            0x14,
            &[0x18, 0x100, 0x104, 0x1c, 0x40],
            &[Some(0x104), None],
        );

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[Landing::ReturnTo(0x1c)]),
            |_| Ok(FrameMatch::Same),
            no_code,
        )
        .unwrap();

        assert_eq!(pc, 0x104);
    }

    #[test]
    fn step_through_steps_on_through_inlined_code() {
        let mut core = MockCore::new(0x14, &[0x18, 0x30, 0x34, 0x1c, 0x40], &[None]);

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[Landing::StepOn(vec![INLINED]), Landing::Stop(0x40)]),
            |_| Ok(FrameMatch::Same),
            no_code,
        )
        .unwrap();

        assert_eq!(pc, 0x40);
    }

    #[test]
    fn step_through_resumes_at_a_return_address_in_another_frame() {
        // A recursive call returns to 0x1c in a deeper frame first.
        let mut core = MockCore::new(0x14, &[0x18, 0x100, 0x1c, 0x108, 0x1c, 0x1e, 0x40], &[None]);
        let mut in_stepped_frame = [FrameMatch::Other, FrameMatch::Same].into_iter();
        let mut first_landing = true;

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            |core| {
                if std::mem::take(&mut first_landing) {
                    Ok(Landing::ReturnTo(0x1c))
                } else {
                    Ok(Landing::Stop(core.pc))
                }
            },
            |_| Ok(in_stepped_frame.next().unwrap()),
            no_code,
        )
        .unwrap();

        assert_eq!(pc, 0x40);
    }

    /// A line that branches out at 0x18, and falls through at its end.
    const BRANCHING_LINE: &[(u64, u64, Flow)] = &[
        (0x10, 4, Flow::Next),
        (0x14, 4, Flow::Next),
        (
            0x18,
            4,
            Flow::Jump {
                target: 0x40,
                conditional: true,
            },
        ),
        (0x1c, 4, Flow::Next),
    ];

    fn code(instructions: &'static [(u64, u64, Flow)]) -> impl FnMut(&[Range<u64>]) -> LineCode {
        move |_| LineCode::from_instructions(instructions)
    }

    #[test]
    fn step_through_runs_to_the_stops_of_the_line() {
        let mut core = MockCore::new(0x10, &[0x14, 0x18, 0x1c, 0x18, 0x40, 0x44], &[None, None]);

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[Landing::Stop(0x40)]),
            |_| Ok(FrameMatch::Same),
            code(BRANCHING_LINE),
        )
        .unwrap();

        assert_eq!(pc, 0x40);
        assert_eq!(core.single_steps, 0);
        assert_eq!(core.breakpoints, [None, None]);
    }

    #[test]
    fn step_through_single_steps_a_call() {
        let mut core = MockCore::new(
            0x10,
            &[0x14, 0x100, 0x104, 0x18, 0x1c, 0x20, 0x24],
            &[None, None],
        );

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[Landing::ReturnTo(0x18), Landing::Stop(0x20)]),
            |_| Ok(FrameMatch::Same),
            code(&[
                (0x10, 4, Flow::Next),
                (0x14, 4, Flow::Other),
                (0x18, 4, Flow::Next),
                (0x1c, 4, Flow::Next),
            ]),
        )
        .unwrap();

        assert_eq!(pc, 0x20);
        assert_eq!(core.single_steps, 1);
    }

    #[test]
    fn step_through_runs_to_the_next_branch_without_enough_breakpoint_units() {
        let mut core = MockCore::new(0x10, &[0x14, 0x18, 0x40, 0x44], &[Some(0x80)]);

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[Landing::Stop(0x40)]),
            |_| Ok(FrameMatch::Same),
            code(BRANCHING_LINE),
        )
        .unwrap();

        assert_eq!(pc, 0x40);
        assert_eq!(core.single_steps, 1);
        assert_eq!(core.breakpoints, [Some(0x80)]);
    }

    #[test]
    fn step_through_runs_over_the_last_instruction_without_enough_breakpoint_units() {
        let mut core = MockCore::new(0x1c, &[0x100, 0x104, 0x20, 0x24], &[Some(0x80)]);

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[Landing::Stop(0x20)]),
            |_| Ok(FrameMatch::Same),
            code(BRANCHING_LINE),
        )
        .unwrap();

        assert_eq!(pc, 0x20);
        assert_eq!(core.single_steps, 0);
        assert_eq!(core.breakpoints, [Some(0x80)]);
    }

    #[test]
    fn step_through_single_steps_inside_an_it_block() {
        let mut core = MockCore::new(0x10, &[0x14, 0x18, 0x40, 0x44], &[None, None]);
        core.it_block = true;

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[Landing::Stop(0x40)]),
            |_| Ok(FrameMatch::Same),
            code(BRANCHING_LINE),
        )
        .unwrap();

        assert_eq!(pc, 0x40);
        assert_eq!(core.single_steps, 3);
    }

    #[test]
    fn step_through_accepts_a_stop_where_the_frame_is_unknown() {
        // A tail call to a function without CFI moved the stack pointer.
        let mut core = MockCore::new(0x10, &[0x14, 0x18, 0x40, 0x44, 0x40], &[None, None]);

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[Landing::Stop(0x40)]),
            |_| Ok(FrameMatch::Guess(false)),
            code(BRANCHING_LINE),
        )
        .unwrap();

        assert_eq!(pc, 0x40);
        assert_eq!(core.trace, [0x44, 0x40]);
    }

    #[test]
    fn step_through_ends_at_a_breakpoint_before_the_stops() {
        let mut core = MockCore::new(0x10, &[0x14, 0x18, 0x1c, 0x20], &[Some(0x14), None, None]);

        let (_, pc) = step_through(
            &mut core,
            vec![LINE],
            landings(&[]),
            |_| Ok(FrameMatch::Same),
            code(BRANCHING_LINE),
        )
        .unwrap();

        assert_eq!(pc, 0x14);
        assert_eq!(core.breakpoints, [Some(0x14), None, None]);
    }

    #[test]
    fn stack_depth_finds_callees() {
        let depth = |canonical_frame_address, stack_pointer| StackDepth {
            canonical_frame_address,
            stack_pointer: Some(stack_pointer),
        };
        let start = depth(Some(0x1000), 0x0f00);

        assert!(start.in_callee(depth(Some(0x0f00), 0x0e00), true));
        assert!(start.in_callee(depth(Some(0x1000), 0x0f00), false));
        assert!(!start.in_callee(depth(Some(0x1000), 0x0f00), true));
        assert!(!start.in_callee(depth(Some(0x1100), 0x1000), false));
        // Without CFI on one side, the stack pointers decide.
        assert!(start.in_callee(depth(None, 0x0e00), true));
        assert!(!start.in_callee(depth(None, 0x0f00), true));
    }

    /// The address range of the stepped line, and of code inlined into it.
    const LINE: Range<u64> = 0x10..0x20;
    const INLINED: Range<u64> = 0x30..0x38;

    fn in_line(pc: u64) -> bool {
        LINE.contains(&pc)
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
