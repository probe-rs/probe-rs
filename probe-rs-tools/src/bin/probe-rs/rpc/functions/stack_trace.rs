use std::{ops::Range, sync::Arc};

use postcard_rpc::header::VarHeader;
use probe_rs::{Core, CoreInterface, CoreType, Error};
use probe_rs_debug::{
    DebugInfo, DebugRegisters, StackFrame, StackFrameInfo, VariableCache,
    exception_handler_for_core,
};
use probe_rs_rpc::core_ops::{CoreAccessRequest, VariableMemoryRangesResponse};
use probe_rs_rpc::stack_trace::{
    LoadDebugInfoRequest, LoadDebugInfoResponse, RichStackTrace, RichStackTraceFrame,
    RichStackTraces, SourceLocation, StackTrace, StackTraceFrame, StackTraces,
    TakeRichStackTraceRequest, TakeRichStackTraceResponse, TakeStackTraceRequest,
    TakeStackTraceResponse, WireDebugRegister,
};

use crate::rpc::functions::{RpcContext, convert::lift};

/// Eagerly load and cache the authoritative server-side [`DebugInfo`] for a
/// session, keyed by `sessid`, so consumers can resolve source locations
/// before the first halt.
///
/// A subsequent call replaces the cached DWARF and invalidates stack and
/// variable state derived from the previous binary. Parsing completes before
/// the existing state is changed, so a failed reload leaves it intact.
pub async fn load_debug_info(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: LoadDebugInfoRequest,
) -> LoadDebugInfoResponse {
    let path = request.path.checked(ctx)?;
    let debug_info = DebugInfo::from_file(path).map_err(|e| e.to_string())?;
    ctx.with_server_debug_state_mut(request.sessid, |state| {
        state.replace_debug_info(debug_info);
    })
    .await;
    Ok(())
}

/// Shared per-core unwind loop used by [`take_stack_trace`]. Returns
/// `(core_index, frames)` pairs, where each `StackFrame` is converted to `F`
/// via `F::from`.
async fn unwind_all_cores(
    ctx: &mut RpcContext,
    request: &TakeStackTraceRequest,
) -> probe_rs_rpc::RpcResult<Vec<(u32, Vec<StackTraceFrame>)>> {
    let path = request.path.checked(ctx)?;
    let mut session = ctx.session(request.sessid).await;

    let Some(debug_info) = DebugInfo::from_file(path).ok() else {
        Err("No debug info found.")?
    };

    lift(session.halted_access(|session| {
        let mut cores = Vec::new();
        for (idx, core_type) in session.list_cores() {
            let mut core = match session.core(idx) {
                Ok(core) => core,
                Err(Error::CoreDisabled(_)) => continue,
                Err(e) => return Err(e),
            };

            let initial_registers = DebugRegisters::from_core(&mut core);
            let exception_interface = exception_handler_for_core(core_type);
            let instruction_set = core.instruction_set().ok();
            let stack_frames = debug_info.unwind(
                &mut core,
                initial_registers,
                exception_interface.as_ref(),
                instruction_set,
                request.stack_frame_limit as usize,
            )?;

            let frames: Vec<StackTraceFrame> = stack_frames
                .into_iter()
                .map(convert::to_wire_stack_trace_frame)
                .collect();
            cores.push((idx as u32, frames));
        }
        Ok(cores)
    }))
}

pub async fn take_stack_trace(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: TakeStackTraceRequest,
) -> TakeStackTraceResponse {
    let cores = unwind_all_cores(ctx, &request).await?;
    Ok(StackTraces {
        cores: cores
            .into_iter()
            .map(|(core, frames)| StackTrace { core, frames })
            .collect(),
    })
}

/// Like [`take_stack_trace`], but the server owns the per-core
/// `local_variables`/`static_variables` `VariableCache` trees (cached in
/// [`crate::rpc::debug_state::ServerDebugState`], keyed by `sessid`). It
/// returns per-frame register state + metadata plus the server-assigned
/// `id` handles, so an RPC-backed
/// DAP client can resolve `scopes`/`variables` server-side.
///
/// Requires preloaded session debug state from [`load_debug_info`]. Missing
/// state is a deterministic lifecycle error; no path upload or fallback
/// DWARF parsing is performed here.
pub async fn take_rich_stack_trace(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: TakeRichStackTraceRequest,
) -> TakeRichStackTraceResponse {
    let debug_info = ctx
        .with_server_debug_state(request.sessid, |state| state.debug_info.clone())
        .await;

    let mut session = ctx.session(request.sessid).await;

    // Per core: unwind, build locals via `get_stackframe_info`, build the
    // static scope cache.
    let cores: Vec<(
        u32,
        Vec<StackFrame>,
        VariableCache,
        Vec<RichStackTraceFrame>,
    )> = lift(session.halted_access(|session| {
        let mut cores = Vec::new();
        for (idx, core_type) in session.list_cores() {
            if let Some(requested_core) = request.core
                && idx as u32 != requested_core
            {
                continue;
            }

            let mut core = match session.core(idx) {
                Ok(core) => core,
                Err(Error::CoreDisabled(_)) => continue,
                Err(e) => return Err(e),
            };

            // Sessions attached without a program binary have no DWARF. Unwind anyway: the
            // fallback unwinder still walks the call stack, reporting each frame's program
            // counter without a name or source location.
            let debug_info = match &debug_info {
                Some(debug_info) => debug_info.clone(),
                None => Arc::new(DebugInfo::empty(core.endianness()?)),
            };

            let stack_frames = unwind_with_locals(
                &debug_info,
                &mut core,
                core_type,
                request.stack_frame_limit as usize,
            )?;

            let static_variables = debug_info.create_static_scope_cache();

            let rich_frames = stack_frames
                .iter()
                .map(|f| RichStackTraceFrame {
                    function_name: f.function_name.clone(),
                    program_counter:
                        crate::rpc::functions::core_ops::convert::to_wire_register_value(f.pc),
                    is_inlined: f.is_inlined,
                    location: f
                        .source_location
                        .as_ref()
                        .map(convert::to_wire_source_location),
                    frame_base: f.frame_base,
                    canonical_frame_address: f.canonical_frame_address,
                    registers: f
                        .registers
                        .0
                        .iter()
                        .map(convert::to_wire_debug_register)
                        .collect(),
                    id: i64::from(f.id) as u32,
                })
                .collect();

            cores.push((idx as u32, stack_frames, static_variables, rich_frames));
        }
        Ok(cores)
    }))?;

    drop(session);

    Ok(ctx
        .with_server_debug_state_mut(request.sessid, |state| {
            let wire_cores: Vec<RichStackTrace> = cores
                .into_iter()
                .map(|(core, frames, static_variables, rich_frames)| {
                    state.store_core(core as usize, frames, Some(static_variables));
                    RichStackTrace {
                        core,
                        frames: rich_frames,
                    }
                })
                .collect();
            RichStackTraces { cores: wire_cores }
        })
        .await)
}

/// Unwinds `core` and fills in the local variables of each frame.
fn unwind_with_locals(
    debug_info: &DebugInfo,
    core: &mut Core<'_>,
    core_type: CoreType,
    stack_frame_limit: usize,
) -> Result<Vec<StackFrame>, Error> {
    let initial_registers = DebugRegisters::from_core(core);
    let exception_interface = exception_handler_for_core(core_type);
    let instruction_set = core.instruction_set().ok();
    let mut stack_frames = debug_info.unwind(
        core,
        initial_registers,
        exception_interface.as_ref(),
        instruction_set,
        stack_frame_limit,
    )?;

    // Group consecutive frames sharing a register dump (an inlined
    // chain from one `get_stackframe_info` call) and populate
    // `local_variables` for each frame in the group.
    let mut i = 0;
    while i < stack_frames.len() {
        let group_start = i;
        let group_regs = stack_frames[i].registers.clone();
        while i < stack_frames.len() && stack_frames[i].registers == group_regs {
            i += 1;
        }
        let step_pc: u64 = stack_frames[group_start].pc.try_into().unwrap_or(0);
        let cfa = stack_frames[group_start].canonical_frame_address;
        let mut chain = debug_info
            .get_stackframe_info(core, step_pc, cfa, &group_regs)
            .ok()
            .unwrap_or_default();
        // DIE order is outermost-first; wire order is innermost-first.
        chain.reverse();
        for (offset, frame) in stack_frames[group_start..i].iter_mut().enumerate() {
            if let Some(cf) = chain.get(offset) {
                frame.local_variables = cf.local_variables.clone();
                if frame.source_location.is_none() {
                    frame.source_location = cf.source_location.clone();
                }
            }
        }
    }

    Ok(stack_frames)
}

/// The depth to which [`variable_memory_ranges`] expands variables, to reach the data behind nested
/// pointers.
const VARIABLE_MEMORY_DEPTH: usize = 14;

/// The number of stack frames that [`variable_memory_ranges`] unwinds at most.
const VARIABLE_MEMORY_FRAME_LIMIT: usize = 1000;

/// The memory ranges that the static variables and the local variables of every stack frame of a
/// halted core cover, including the data that they point at.
pub async fn variable_memory_ranges(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: CoreAccessRequest,
) -> VariableMemoryRangesResponse {
    let debug_info = ctx
        .with_server_debug_state(request.sessid, |state| state.debug_info.clone())
        .await;
    let Some(debug_info) = debug_info else {
        return Ok(Vec::new());
    };

    let mut session = ctx.session(request.sessid).await;
    let mut core = lift(session.core(request.core as usize))?;
    if !lift(core.core_halted())? {
        Err("The core must be halted to find the memory of its variables")?;
    }
    let core_type = core.core_type();
    let mut frames = lift(unwind_with_locals(
        &debug_info,
        &mut core,
        core_type,
        VARIABLE_MEMORY_FRAME_LIMIT,
    ))?;

    // Static variables need no stack frame, only the registers of the core.
    let core_registers = DebugRegisters::from_core(&mut core);
    let mut static_variables = debug_info.create_static_scope_cache();
    static_variables.recurse_deferred_variables(
        &debug_info,
        &mut core,
        VARIABLE_MEMORY_DEPTH,
        &StackFrameInfo {
            registers: &core_registers,
            frame_base: None,
            canonical_frame_address: None,
            caller: None,
        },
    );
    let mut ranges = static_variables.get_discrete_memory_ranges();

    ranges.extend(frame_variable_ranges(&debug_info, &mut core, &mut frames));

    Ok(ranges)
}

/// The memory ranges that the local variables of `frames` cover, including the data that they
/// point at.
fn frame_variable_ranges(
    debug_info: &DebugInfo,
    core: &mut Core<'_>,
    frames: &mut [StackFrame],
) -> Vec<Range<u64>> {
    let mut ranges = Vec::new();
    for i in 0..frames.len() {
        let caller = frames.get(i + 1).map(|frame| {
            (
                frame.registers.clone(),
                frame.frame_base,
                frame.canonical_frame_address,
            )
        });
        let caller = caller
            .as_ref()
            .map(
                |(registers, frame_base, canonical_frame_address)| StackFrameInfo {
                    registers,
                    frame_base: *frame_base,
                    canonical_frame_address: *canonical_frame_address,
                    caller: None,
                },
            );

        let StackFrame {
            local_variables,
            registers,
            frame_base,
            canonical_frame_address,
            ..
        } = &mut frames[i];
        if let Some(local_variables) = local_variables {
            local_variables.recurse_deferred_variables(
                debug_info,
                core,
                VARIABLE_MEMORY_DEPTH,
                &StackFrameInfo {
                    registers,
                    frame_base: *frame_base,
                    canonical_frame_address: *canonical_frame_address,
                    caller: caller.as_ref(),
                },
            );
            ranges.extend(local_variables.get_discrete_memory_ranges());
        }
    }
    ranges
}

pub(crate) mod convert {
    use super::{SourceLocation, StackTraceFrame, WireDebugRegister};
    use crate::rpc::functions::core_ops::convert::{to_wire_register_id, to_wire_register_value};
    use probe_rs_debug::{DebugRegister, StackFrame};

    pub(crate) fn to_wire_source_location(
        location: &probe_rs_debug::SourceLocation,
    ) -> SourceLocation {
        SourceLocation {
            file: location.path.to_path().display().to_string(),
            line: location.line,
            column: location.column.map(|col| match col {
                probe_rs_debug::ColumnType::LeftEdge => 1,
                probe_rs_debug::ColumnType::Column(c) => c,
            }),
        }
    }

    pub(crate) fn to_wire_stack_trace_frame(frame: StackFrame) -> StackTraceFrame {
        to_wire_stack_trace_frame_ref(&frame)
    }

    pub(crate) fn to_wire_stack_trace_frame_ref(frame: &StackFrame) -> StackTraceFrame {
        StackTraceFrame {
            function_name: frame.function_name.clone(),
            program_counter: frame.pc.try_into().unwrap_or(0),
            is_inlined: frame.is_inlined,
            location: frame.source_location.as_ref().map(to_wire_source_location),
        }
    }

    pub(crate) fn to_wire_debug_register(r: &DebugRegister) -> WireDebugRegister {
        WireDebugRegister {
            id: to_wire_register_id(r.core_register.id),
            dwarf_id: r.dwarf_id,
            value: r.value.map(to_wire_register_value),
        }
    }
}
