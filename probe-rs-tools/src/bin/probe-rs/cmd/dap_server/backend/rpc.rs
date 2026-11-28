//! RPC backend for the DAP server.
//!
//! [`RpcBackend`] proxies all session/core operations to a probe-rs RPC
//! server through [`probe_rs_rpc_client::RpcClient`]. The DAP session loop is
//! driven from a [`tokio::task::spawn_blocking`] task on a multi-threaded
//! runtime, so async round trips can be `.await`ed directly — no
//! `block_on`/`block_in_place` bridge is required.

use std::{collections::HashMap, ops::Range, path::PathBuf, time::Duration};

use super::{SemihostingHandleResult, SemihostingUiEvent};
use crate::cmd::dap_server::DebuggerError;
use crate::cmd::dap_server::debug_adapter::dap::dap_types::{
    DisassembledInstruction, EvaluateArguments, EvaluateResponseBody, Scope, Source, Variable,
};
use crate::cmd::dap_server::server::configuration::FlashingConfig;
use crate::rpc::utils::run_loop::VectorCatchConfig;
use crate::rpc::{
    Key, RttClient, Session,
    functions::{
        breakpoints::convert::from_wire_source_location,
        core_ops::convert::{
            from_wire_core_information, from_wire_core_status, from_wire_core_type,
            from_wire_instruction_set, from_wire_register_id, from_wire_register_value,
            to_wire_register_id, to_wire_register_value, to_wire_vector_catch_condition,
        },
    },
};
use probe_rs::{
    Architecture, CoreInformation, CoreRegisters, CoreStatus, CoreType, Error, InstructionSet,
    RegisterId, RegisterValue, VectorCatchCondition,
};
use probe_rs_debug::{
    ColumnType, DebugRegisters, ObjectRef, SourceLocation as DebugSourceLocation, StackFrame,
    SteppingMode, TypedPath, VerifiedBreakpoint,
};
use probe_rs_rpc::RpcError;
use probe_rs_rpc::breakpoints::{
    SourceBreakpointLocation, WireSourceLocation as WireBreakpointSourceLocation,
};
use probe_rs_rpc::chip::MemoryRegion as WireMemoryRegion;
use probe_rs_rpc::core_ops::{WireCoreMetadata, WireCoreStatus, WireRegisterId, WireSteppingMode};
use probe_rs_rpc::disassemble::{WireDisassembledInstruction, WireSource};
use probe_rs_rpc::flash::{
    BootInfo, DownloadOptions as WireDownloadOptions, ProgressEvent as WireProgressEvent,
};
use probe_rs_rpc::info::WireSessionTargetMetadata;
use probe_rs_rpc::monitor::MonitorOptions;
use probe_rs_rpc::semihosting_options::SemihostingOptions;
use probe_rs_rpc::stack_trace::{
    RichStackTraces, SourceLocation as WireSourceLocation, WireDebugRegister,
};
use probe_rs_rpc::test::Test;
use probe_rs_rpc_client::{
    ClientError, CoreInterface as RpcCoreClient, ResolvedUpload, RpcClient, SessionInterface,
};

/// Convert an [`anyhow::Error`] coming out of the RPC client into the
/// [`probe_rs::Error`] surface the DAP server expects.
pub(crate) fn rpc_err(err: impl Into<anyhow::Error>) -> Error {
    let err = err.into();
    // Typed `probe_rs::Error` values lose their variant when crossing the
    // RPC boundary (they come back as an opaque `anyhow::Error` carrying only
    // the `Display` text). Best-effort reconstruct the common variants call
    // sites care about, so features such as vector catch silently fall back
    // on targets that don't support them instead of spamming ERROR logs.
    let text = format!("{err:#}");
    if text.contains("has not yet been implemented") {
        return Error::NotImplemented("remote operation");
    }
    Error::Other(format!("{err:?}"))
}

/// Rebuild a [`DebugRegisters`] from a wire register dump, using the same
/// static [`CoreRegisters`] file the server used so the resulting
/// `DebugRegister` ordering and DWARF ids match what the server's `unwind`
/// started from. The result is metadata for the client stack display cache;
/// all DWARF interpretation remains server-side.
pub(crate) fn rebuild_debug_registers(
    regs: &'static CoreRegisters,
    wire: &[WireDebugRegister],
) -> DebugRegisters {
    let mut lookup: HashMap<RegisterId, RegisterValue> = HashMap::with_capacity(wire.len());
    for w in wire {
        if let Some(value) = w.value {
            lookup.insert(from_wire_register_id(w.id), from_wire_register_value(value));
        }
    }
    DebugRegisters::from_core_registers(regs, |rid| lookup.get(rid).copied())
}

/// Convert a wire `probe_rs_rpc::stack_trace::SourceLocation` (resolved server-side) back into a
/// `probe_rs_debug::SourceLocation`. The wire form encodes `LeftEdge`
/// columns as `1`, so they round-trip as `Column(1)` — a minor, UI-irrelevant
/// difference for the RPC path.
pub(crate) fn from_wire_location(w: &WireSourceLocation) -> DebugSourceLocation {
    DebugSourceLocation {
        path: TypedPath::derive(w.file.as_bytes()).to_path_buf(),
        line: w.line,
        column: w.column.map(ColumnType::Column),
        address: None,
    }
}

/// Small session-scoped target facts returned by the RPC server so the DAP
/// client does not need a local [`probe_rs::Target`] mirror.
#[derive(Clone)]
pub struct SessionTargetMetadata {
    pub target_name: String,
    pub default_format: Option<String>,
    pub cores: Vec<(usize, CoreType)>,
    /// The readable RAM regions that each core can access, by core index. Aliases are included.
    pub ram_regions: HashMap<usize, Vec<Range<u64>>>,
    /// The readable non-volatile memory regions that each core can access, by core index.
    pub nvm_regions: HashMap<usize, Vec<Range<u64>>>,
}

impl SessionTargetMetadata {
    /// The System Control Space of Cortex-M cores. It holds the fault status registers.
    const CORTEX_M_SCS: Range<u64> = 0xE000_E000..0xE000_F000;

    /// The memory ranges that a core dump of `core_index` contains when the user gives none: all
    /// RAM, and the System Control Space on Cortex-M.
    ///
    /// Aliased RAM is included once for each alias.
    pub(crate) fn default_dump_ranges(&self, core_index: usize) -> Vec<Range<u64>> {
        let mut ranges = self
            .ram_regions
            .get(&core_index)
            .cloned()
            .unwrap_or_default();

        let is_cortex_m = self
            .cores
            .iter()
            .any(|(index, core_type)| *index == core_index && core_type.is_cortex_m());
        if is_cortex_m {
            ranges.push(Self::CORTEX_M_SCS);
        }

        ranges
    }

    /// Ranges closer than this are joined into one, to keep the number of reads small.
    const VARIABLE_RANGE_JOIN_DISTANCE: u64 = 0x400;

    /// The ranges of `variable_ranges` that a core dump of `core_index` reads in addition to
    /// `dump_ranges`: those that lie in one RAM or non-volatile memory region of the core, and that
    /// no range of `dump_ranges` holds. Ranges in the same region that are close are joined.
    ///
    /// Memory outside these regions, such as peripheral registers, can change when it is read.
    pub(crate) fn variable_dump_ranges(
        &self,
        core_index: usize,
        dump_ranges: &[Range<u64>],
        mut variable_ranges: Vec<Range<u64>>,
    ) -> Vec<Range<u64>> {
        let contains = |outer: &Range<u64>, inner: &Range<u64>| {
            outer.start <= inner.start && inner.end <= outer.end
        };
        variable_ranges.sort_by_key(|range| range.start);

        let regions = [&self.ram_regions, &self.nvm_regions]
            .into_iter()
            .filter_map(|regions| regions.get(&core_index))
            .flatten();

        let mut ranges = Vec::new();
        for region in regions {
            ranges.extend(join_close_ranges(variable_ranges.iter().filter(|range| {
                contains(region, range) && !dump_ranges.iter().any(|dump| contains(dump, range))
            })));
        }

        ranges
    }
}

/// Joins the sorted `ranges` that are closer than
/// [`SessionTargetMetadata::VARIABLE_RANGE_JOIN_DISTANCE`].
fn join_close_ranges<'a>(ranges: impl Iterator<Item = &'a Range<u64>>) -> Vec<Range<u64>> {
    let mut joined: Vec<Range<u64>> = Vec::new();
    for range in ranges {
        let distance = SessionTargetMetadata::VARIABLE_RANGE_JOIN_DISTANCE;
        match joined.last_mut() {
            Some(last) if range.start <= last.end.saturating_add(distance) => {
                last.end = last.end.max(range.end);
            }
            _ => joined.push(range.clone()),
        }
    }
    joined
}

/// A DAP backend that drives a remote target over RPC.
pub struct RpcBackend {
    client: RpcClient,
    sessid: Key<Session>,
    pub(crate) target_metadata: SessionTargetMetadata,
    /// Per-core metadata cached at attach-time so static-property methods
    /// (register file, architecture, ...) need no round trip.
    pub(crate) core_metadata: Vec<CoreMetadata>,
}

#[derive(Clone)]
pub(crate) struct CoreMetadata {
    pub(crate) architecture: Architecture,
    pub(crate) registers: &'static CoreRegisters,
}

/// Per-core information the [`RpcBackend`] caller has to gather at attach
/// time. Most of these are static properties of the core type once the
/// target has booted, so a single query is enough.
#[derive(Clone, Copy)]
pub struct CorePerAttachInfo {
    pub architecture: Architecture,
    pub fpu_support: bool,
    pub fp_register_count: Option<usize>,
    pub instruction_set: Option<InstructionSet>,
}

impl CorePerAttachInfo {
    pub(crate) async fn query(
        client: &RpcClient,
        sessid: Key<Session>,
        core_index: usize,
        architecture: Architecture,
    ) -> Result<Self, Error> {
        let metadata = RpcCoreClient::new_for_backend(client.clone(), sessid, core_index as u32)
            .metadata()
            .await
            .map_err(rpc_err)?;
        Ok(Self::from_wire(architecture, metadata))
    }

    /// Placeholder for a core the debugger will not attach to.
    ///
    /// A core that firmware has not enabled yet cannot be queried, and the
    /// register file selected here only affects the core being debugged.
    pub(crate) fn not_debugged(architecture: Architecture) -> Self {
        Self {
            architecture,
            fpu_support: false,
            fp_register_count: None,
            instruction_set: None,
        }
    }

    fn from_wire(architecture: Architecture, metadata: WireCoreMetadata) -> Self {
        Self {
            architecture,
            fpu_support: metadata.fpu_support,
            fp_register_count: metadata
                .floating_point_register_count
                .map(|count| count as usize),
            instruction_set: Some(from_wire_instruction_set(metadata.instruction_set)),
        }
    }
}

impl RpcBackend {
    /// The RPC client backing this session, used for session-level
    /// operations that are not expressed as core round trips
    pub(crate) fn session_interface(&self) -> SessionInterface {
        SessionInterface::new(self.client.clone(), self.sessid)
    }

    fn core(&self, core_index: usize) -> RpcCoreClient {
        RpcCoreClient::new_for_backend(self.client.clone(), self.sessid, core_index as u32)
    }

    /// Build a new RPC backend.
    ///
    /// The caller is responsible for:
    /// * having already completed `probe/attach` over RPC (yielding a
    ///   `Key<Session>`),
    /// * fetching [`SessionTargetMetadata`] from the server (`target/metadata`)
    ///   so core lists and image-format defaults match the attached session,
    /// * supplying per-core metadata: either by querying the server at
    ///   attach-time or by inferring it from the target description.
    pub fn new(
        client: RpcClient,
        sessid: Key<Session>,
        target_metadata: SessionTargetMetadata,
        per_core: Vec<CorePerAttachInfo>,
    ) -> Self {
        let cores = target_metadata.cores.clone();
        let core_metadata = cores
            .iter()
            .zip(per_core)
            .map(|((_, core_type), info)| {
                let registers = CoreRegisters::for_core_type(
                    *core_type,
                    info.fpu_support,
                    info.fp_register_count,
                    info.instruction_set,
                );
                CoreMetadata {
                    architecture: info.architecture,
                    registers,
                }
            })
            .collect();

        Self {
            client,
            sessid,
            target_metadata,
            core_metadata,
        }
    }

    pub(crate) async fn read_memory_8(
        &self,
        core_index: usize,
        address: u64,
        count: usize,
    ) -> Result<Vec<u8>, Error> {
        self.core(core_index)
            .read_memory_8(address, count)
            .await
            .map_err(rpc_err)
    }

    pub(crate) async fn read_bytes(
        &self,
        core_index: usize,
        address: u64,
        count: usize,
    ) -> Result<Vec<u8>, Error> {
        self.core(core_index)
            .read_bytes(address, count)
            .await
            .map_err(rpc_err)
    }

    pub(crate) async fn write_bytes(
        &self,
        core_index: usize,
        address: u64,
        data: Vec<u8>,
    ) -> Result<(), Error> {
        self.core(core_index)
            .write_bytes(address, data)
            .await
            .map_err(rpc_err)
    }

    pub(crate) async fn reset_and_halt(
        &self,
        core_index: usize,
        timeout: Duration,
    ) -> Result<CoreInformation, Error> {
        self.core(core_index)
            .reset_and_halt(timeout)
            .await
            .map(from_wire_core_information)
            .map_err(rpc_err)
    }

    pub(crate) async fn kickoff_test(&self, core_index: usize, test: Test) -> Result<(), Error> {
        self.core(core_index)
            .kickoff_test(test)
            .await
            .map_err(rpc_err)
    }

    /// Resets the target and runs it until an embedded-test binary reports its tests. The vector
    /// catches that are `true` in `vector_catch` are enabled and the others disabled, during the
    /// listing and after it. When all are `false`, the catches stay as they are.
    pub(crate) async fn list_tests(
        &self,
        vector_catch: VectorCatchConfig,
    ) -> Result<Vec<Test>, Error> {
        self.session_interface()
            .list_tests(
                BootInfo::Other,
                MonitorOptions {
                    catch_reset: vector_catch.catch_reset,
                    catch_hardfault: vector_catch.catch_hardfault,
                    catch_svc: vector_catch.catch_svc,
                    catch_hlt: vector_catch.catch_hlt,
                    rtt_client: None,
                    semihosting_options: SemihostingOptions::default(),
                },
                async |_| {},
            )
            .await
            .map(|tests| tests.tests)
            .map_err(rpc_err)
    }

    pub(crate) async fn resolve_source_breakpoints(
        &self,
        locations: Vec<SourceBreakpointLocation>,
    ) -> Result<Vec<Result<VerifiedBreakpoint, String>>, Error> {
        let resolved = self
            .session_interface()
            .resolve_source_breakpoints(locations)
            .await
            .map_err(rpc_err)?;
        Ok(resolved
            .into_iter()
            .map(
                |resolution| match (resolution.breakpoint, resolution.error) {
                    (Some(breakpoint), _) => Ok(VerifiedBreakpoint {
                        address: breakpoint.address,
                        source_location: from_wire_source_location(breakpoint.source_location),
                    }),
                    (None, Some(error)) => Err(error),
                    (None, None) => {
                        Err("Server returned an empty breakpoint resolution.".to_string())
                    }
                },
            )
            .collect())
    }

    pub(crate) async fn resolve_source_locations(
        &self,
        addresses: Vec<u64>,
    ) -> Result<Vec<Option<DebugSourceLocation>>, Error> {
        self.session_interface()
            .resolve_source_locations(addresses)
            .await
            .map(|locations| {
                locations
                    .into_iter()
                    .map(|location: Option<WireBreakpointSourceLocation>| {
                        location.map(from_wire_source_location)
                    })
                    .collect()
            })
            .map_err(rpc_err)
    }

    /// The wire conversion surfaces `GetCommandLine` as a placeholder
    /// `SemihostingCommand`; the server-side `core/handle_semihosting`
    /// endpoint re-derives the real command from the live core, so the
    /// client never needs target memory access here.
    pub(crate) async fn status(&mut self, core_index: usize) -> Result<CoreStatus, Error> {
        let client = self.core(core_index);
        let wire: WireCoreStatus = client.status().await.map_err(rpc_err)?;
        Ok(from_wire_core_status(wire))
    }

    /// Set a batch of hardware breakpoints, reporting per-address failures in
    /// place rather than failing the whole batch.
    pub(crate) async fn set_hw_breakpoints(
        &mut self,
        core_index: usize,
        addresses: Vec<u64>,
    ) -> Result<Vec<Result<(), RpcError>>, Error> {
        let client = self.core(core_index);
        client.set_hw_breakpoints(addresses).await.map_err(rpc_err)
    }

    pub(crate) async fn clear_hw_breakpoints(
        &mut self,
        core_index: usize,
        addresses: Vec<u64>,
    ) -> Result<(), Error> {
        let client = self.core(core_index);
        client
            .clear_hw_breakpoints(addresses)
            .await
            .map_err(rpc_err)
    }

    pub(crate) async fn halt(
        &mut self,
        core_index: usize,
        timeout: Duration,
    ) -> Result<CoreInformation, Error> {
        let client = self.core(core_index);
        let info = client.halt(timeout).await.map_err(rpc_err)?;
        Ok(from_wire_core_information(info))
    }

    pub(crate) async fn run(&mut self, core_index: usize) -> Result<(), Error> {
        // The server-owned VariableCache is about to go stale: drop it so
        // stale variable handles are not served before the next halt
        // rebuilds them.
        self.session_interface()
            .clear_core_debug_state(core_index as u32)
            .await
            .map_err(rpc_err)?;
        let client = self.core(core_index);
        client.run().await.map_err(rpc_err)
    }

    pub(crate) async fn core_halted(&mut self, core_index: usize) -> Result<bool, Error> {
        Ok(self.status(core_index).await?.is_halted())
    }

    pub(crate) async fn program_counter_id(
        &mut self,
        core_index: usize,
    ) -> Result<RegisterId, Error> {
        self.core_metadata
            .get(core_index)
            .and_then(|m| m.registers.pc())
            .map(|r| r.id)
            .ok_or_else(|| Error::Other(format!("No PC register for core {core_index}")))
    }

    pub(crate) async fn set_hw_breakpoint(
        &mut self,
        core_index: usize,
        address: u64,
    ) -> Result<(), Error> {
        let client = self.core(core_index);
        client.set_hw_breakpoint(address).await.map_err(rpc_err)
    }

    pub(crate) async fn set_variable(
        &mut self,
        core_index: usize,
        parent_key: i64,
        name: String,
        value: String,
    ) -> Result<probe_rs_rpc::debug_vars::WireSetVariableResponse, Error> {
        self.session_interface()
            .set_variable(core_index as u32, parent_key, name, value)
            .await
            .map_err(rpc_err)
    }

    pub(crate) async fn disassemble(
        &mut self,
        core_index: usize,
        memory_reference: u64,
        byte_offset: i64,
        instruction_offset: i64,
        instruction_count: i64,
    ) -> Result<
        Vec<crate::cmd::dap_server::debug_adapter::dap::dap_types::DisassembledInstruction>,
        Error,
    > {
        let wire = self
            .session_interface()
            .disassemble(
                core_index as u32,
                memory_reference,
                byte_offset,
                instruction_offset,
                instruction_count,
            )
            .await
            .map_err(rpc_err)?;
        Ok(wire.into_iter().map(Into::into).collect())
    }

    pub(crate) async fn read_core_reg(
        &mut self,
        core_index: usize,
        register_id: RegisterId,
    ) -> Result<RegisterValue, Error> {
        let client = self.core(core_index);
        let wire = client
            .read_core_reg(to_wire_register_id(register_id))
            .await
            .map_err(rpc_err)?;
        Ok(from_wire_register_value(wire))
    }

    pub(crate) async fn write_core_reg(
        &mut self,
        core_index: usize,
        register_id: RegisterId,
        value: RegisterValue,
    ) -> Result<(), Error> {
        let client = self.core(core_index);
        client
            .write_core_reg(
                to_wire_register_id(register_id),
                to_wire_register_value(value),
            )
            .await
            .map_err(rpc_err)
    }

    pub(crate) async fn read_core_registers(
        &mut self,
        core_index: usize,
        ids: Vec<RegisterId>,
    ) -> Result<Vec<Option<RegisterValue>>, Error> {
        let wire_ids: Vec<WireRegisterId> = ids.iter().copied().map(to_wire_register_id).collect();
        let client = self.core(core_index);
        let results = client.read_registers(wire_ids).await.map_err(rpc_err)?;
        Ok(results
            .into_iter()
            .map(|r| r.result.ok().map(from_wire_register_value))
            .collect())
    }

    pub(crate) async fn dump_core(
        &mut self,
        core_index: usize,
        ranges: Vec<std::ops::Range<u64>>,
    ) -> Result<probe_rs::CoreDump, Error> {
        let client = self.core(core_index);
        let wire = client.dump_core(ranges).await.map_err(rpc_err)?;
        Ok(probe_rs::CoreDump {
            registers: wire
                .registers
                .into_iter()
                .map(|(id, v)| (from_wire_register_id(id), from_wire_register_value(v)))
                .collect(),
            data: wire.data,
            instruction_set: from_wire_instruction_set(wire.instruction_set),
            supports_native_64bit_access: wire.supports_native_64bit_access,
            core_type: from_wire_core_type(wire.core_type),
            fpu_support: wire.fpu_support,
            floating_point_register_count: wire.floating_point_register_count.map(|c| c as usize),
        })
    }

    /// The largest range that [`Self::dump_core_default`] reads. Larger RAM regions are usually
    /// external memory, which takes minutes to read and can exceed the RPC reply limit.
    const MAX_DEFAULT_DUMP_RANGE: u64 = 16 * 1024 * 1024;

    /// Dumps the registers of `core_index`, the memory ranges of
    /// [`SessionTargetMetadata::default_dump_ranges`], and the memory that the variables of the core
    /// cover outside those ranges, for example data in flash that a pointer points at.
    ///
    /// Each range is read on its own. A range that the target cannot read, or that is larger than
    /// [`Self::MAX_DEFAULT_DUMP_RANGE`], is left out of the dump and returned with the reason. A
    /// failed connection to the RPC server or to the probe fails the dump.
    pub(crate) async fn dump_core_default(
        &mut self,
        core_index: usize,
    ) -> Result<(probe_rs::CoreDump, Vec<(Range<u64>, String)>), Error> {
        let mut dump = self.dump_core(core_index, Vec::new()).await?;

        let ranges = self.target_metadata.default_dump_ranges(core_index);
        let variable_ranges = match self.core(core_index).variable_memory_ranges().await {
            Ok(variable_ranges) => variable_ranges,
            Err(ClientError::Remote(error)) => {
                tracing::warn!("The coredump leaves out the memory of the variables: {error}");
                Vec::new()
            }
            Err(error) => return Err(rpc_err(error)),
        };
        let (small, large): (Vec<_>, Vec<_>) = ranges
            .into_iter()
            .partition(|range| range.end - range.start <= Self::MAX_DEFAULT_DUMP_RANGE);
        // A variable in a range that is too large to dump is still dumped on its own.
        let variable_ranges =
            self.target_metadata
                .variable_dump_ranges(core_index, &small, variable_ranges);
        let limit_mib = Self::MAX_DEFAULT_DUMP_RANGE / (1024 * 1024);
        let mut skipped: Vec<_> = large
            .into_iter()
            .map(|range| (range, format!("larger than {limit_mib} MiB")))
            .collect();

        let (mut data, small_skipped) = self.dump_each_range(core_index, small).await?;
        skipped.extend(small_skipped);

        // The variable ranges are small and many, so read them together when the target can read
        // all of them.
        if !variable_ranges.is_empty() {
            match self
                .dump_ranges(core_index, variable_ranges.clone())
                .await?
            {
                Ok(variable_data) => data.extend(variable_data),
                Err(_) => {
                    let (variable_data, variable_skipped) =
                        self.dump_each_range(core_index, variable_ranges).await?;
                    data.extend(variable_data);
                    skipped.extend(variable_skipped);
                }
            }
        }
        dump.data = merge_adjacent_ranges(data);

        Ok((dump, skipped))
    }

    /// Reads `ranges`. The inner error is the reason why the target cannot read them. A failed
    /// connection to the RPC server or to the probe is the outer error.
    async fn dump_ranges(
        &mut self,
        core_index: usize,
        ranges: Vec<Range<u64>>,
    ) -> Result<Result<Vec<(Range<u64>, Vec<u8>)>, String>, Error> {
        match self.core(core_index).dump_core(ranges).await {
            Ok(range_dump) => Ok(Ok(range_dump.data)),
            Err(ClientError::Remote(error)) => {
                // The server reports a failed memory read and a failed probe the same way.
                // A failed probe also fails the status read.
                self.status(core_index).await?;
                Ok(Err(error.to_string()))
            }
            Err(error) => Err(rpc_err(error)),
        }
    }

    /// Reads each of `ranges` on its own, and returns the data and the ranges that the target
    /// cannot read, with the reason.
    async fn dump_each_range(
        &mut self,
        core_index: usize,
        ranges: Vec<Range<u64>>,
    ) -> Result<(Vec<(Range<u64>, Vec<u8>)>, Vec<(Range<u64>, String)>), Error> {
        let mut data = Vec::new();
        let mut skipped = Vec::new();
        for range in ranges {
            match self.dump_ranges(core_index, vec![range.clone()]).await? {
                Ok(range_data) => data.extend(range_data),
                Err(reason) => skipped.push((range, reason)),
            }
        }
        Ok((data, skipped))
    }

    pub(crate) async fn handle_semihosting(
        &mut self,
        core_index: usize,
    ) -> Result<SemihostingHandleResult, Error> {
        use probe_rs_rpc::core_ops::WireSemihostingUiEvent;

        let client = self.core(core_index);
        let result = client.handle_semihosting().await.map_err(rpc_err)?;
        let events = result
            .events
            .into_iter()
            .map(|e| match e {
                WireSemihostingUiEvent::RttWindow {
                    handle,
                    path,
                    format,
                } => SemihostingUiEvent::RttWindow {
                    handle,
                    path,
                    format,
                },
                WireSemihostingUiEvent::LogToConsole(s) => SemihostingUiEvent::LogToConsole(s),
                WireSemihostingUiEvent::RttOutput { handle, data } => {
                    SemihostingUiEvent::RttOutput { handle, data }
                }
            })
            .collect();
        Ok(SemihostingHandleResult {
            status: from_wire_core_status(result.status),
            events,
        })
    }

    pub(crate) async fn enable_vector_catch(
        &mut self,
        core_index: usize,
        condition: VectorCatchCondition,
    ) -> Result<(), Error> {
        let client = self.core(core_index);
        client
            .enable_vector_catch(to_wire_vector_catch_condition(condition))
            .await
            .map_err(rpc_err)
    }

    /// Halt if running, enable each requested condition, then resume if the
    /// core was halted on entry.
    pub(crate) async fn apply_vector_catch(
        &mut self,
        core_index: usize,
        config: &crate::cmd::dap_server::server::configuration::CoreConfig,
    ) -> Result<(), Error> {
        let needs_vector_catch =
            config.catch_hardfault || config.catch_reset || config.catch_svc || config.catch_hlt;
        if !needs_vector_catch {
            return Ok(());
        }
        let was_halted = self.core_halted(core_index).await?;
        if !was_halted {
            self.halt(core_index, Duration::from_millis(100)).await?;
        }
        let requested: [(bool, VectorCatchCondition); 4] = [
            (config.catch_hardfault, VectorCatchCondition::HardFault),
            (config.catch_reset, VectorCatchCondition::CoreReset),
            (config.catch_svc, VectorCatchCondition::Svc),
            (config.catch_hlt, VectorCatchCondition::Hlt),
        ];
        for (enabled, condition) in requested {
            if enabled && let Err(e) = self.enable_vector_catch(core_index, condition).await {
                // A target that has no vector catch must not raise an error
                // popup in the client on every attach.
                if matches!(e, Error::NotImplemented(_)) {
                    tracing::debug!("The target does not support vector catch: {e}");
                } else {
                    tracing::error!("Failed to enable_vector_catch: {e}");
                }
            }
        }
        if was_halted {
            self.run(core_index).await?;
        }
        Ok(())
    }

    pub(crate) async fn debug_step(
        &mut self,
        core_index: usize,
        mode: SteppingMode,
    ) -> Result<(CoreStatus, u64, Option<String>), Error> {
        let wire_mode = match mode {
            SteppingMode::StepInstruction => WireSteppingMode::StepInstruction,
            SteppingMode::OverStatement => WireSteppingMode::OverStatement,
            SteppingMode::IntoStatement => WireSteppingMode::IntoStatement,
            SteppingMode::OutOfStatement => WireSteppingMode::OutOfStatement,
            // Not exposed over the wire; map to a safe default.
            SteppingMode::BreakPoint => WireSteppingMode::OverStatement,
        };
        let resp = self
            .session_interface()
            .debug_step(core_index as u32, wire_mode)
            .await
            .map_err(rpc_err)?;
        Ok((
            from_wire_core_status(resp.status),
            resp.program_counter,
            resp.warning,
        ))
    }

    /// Single-round-trip stack unwind: the server unwinds AND owns the
    /// `local_variables`/`static_variables` caches (keyed by `sessid`+core),
    /// returning per-frame metadata plus the server-assigned frame id. We
    /// rebuild lightweight [`StackFrame`]s with `local_variables: None` —
    /// subsequent `scopes`/`variables` requests resolve server-side. Source
    /// locations are taken from the wire (the server already resolved them).
    pub(crate) async fn unwind_stack(
        &mut self,
        core_index: usize,
        max_frames: usize,
    ) -> Result<Vec<StackFrame>, Error> {
        let session = self.session_interface();
        let rich: RichStackTraces = session
            .take_rich_stack_trace(Some(core_index as u32), max_frames as u32)
            .await
            .map_err(rpc_err)?;

        // The server omits cores it cannot unwind: one that is not enabled, or
        // any core in a session that has no debug info. Neither is an error
        // here — the core simply has no frames to display.
        let Some(rich_core) = rich.cores.into_iter().find(|c| c.core == core_index as u32) else {
            return Ok(Vec::new());
        };

        // Clone metadata before borrowing `self` via `self.core(...)`.
        let metadata = self
            .target_metadata
            .cores
            .iter()
            .zip(self.core_metadata.iter())
            .find_map(|((idx, _), meta)| (*idx == core_index).then_some(meta.clone()))
            .ok_or(Error::CoreNotFound(core_index))?;

        let wire_frames = rich_core.frames;
        let mut frames: Vec<StackFrame> = Vec::with_capacity(wire_frames.len());

        let mut idx = 0;
        while idx < wire_frames.len() {
            let group_start = idx;
            let group_regs = wire_frames[idx].registers.clone();
            while idx < wire_frames.len() && wire_frames[idx].registers == group_regs {
                idx += 1;
            }
            let group = &wire_frames[group_start..idx];
            let cfa = group[0].canonical_frame_address;
            let registers = rebuild_debug_registers(metadata.registers, &group_regs);

            for wf in group {
                let pc_value: RegisterValue = from_wire_register_value(wf.program_counter);
                frames.push(StackFrame {
                    id: ObjectRef::from(wf.id as i64),
                    function_name: wf.function_name.clone(),
                    source_location: wf.location.as_ref().map(from_wire_location),
                    registers: registers.clone(),
                    pc: pc_value,
                    frame_base: wf.frame_base,
                    is_inlined: wf.is_inlined,
                    local_variables: None,
                    canonical_frame_address: cfa,
                });
            }
        }

        Ok(frames)
    }

    /// Synchronize the server's per-core SVD state with the configured path.
    /// `None` removes any existing peripheral cache. Non-fatal: callers
    /// should warn and continue on error.
    pub(crate) async fn load_svd(
        &mut self,
        core_index: usize,
        path: Option<PathBuf>,
    ) -> Result<(), Error> {
        self.session_interface()
            .load_svd(core_index as u32, path)
            .await
            .map_err(rpc_err)?;
        Ok(())
    }

    pub(crate) async fn program_counter(&mut self, core_index: usize) -> Option<u64> {
        match self.program_counter_id(core_index).await {
            Ok(id) => self
                .read_core_reg(core_index, id)
                .await
                .ok()
                .and_then(|v| v.try_into().ok()),
            Err(_) => None,
        }
    }

    /// The source location of a single address. `None` when the address has no
    /// debug information, or when the server cannot be reached.
    pub(crate) async fn source_location(&self, address: u64) -> Option<DebugSourceLocation> {
        self.resolve_source_locations(vec![address])
            .await
            .ok()?
            .pop()
            .flatten()
    }

    pub(crate) async fn scopes(
        &mut self,
        core_index: usize,
        frame_id: u32,
    ) -> Result<Vec<Scope>, Error> {
        let session = self.session_interface();
        let wire = session
            .scopes(core_index as u32, frame_id)
            .await
            .map_err(rpc_err)?;
        Ok(wire
            .into_iter()
            .map(|w| Scope {
                name: w.name,
                presentation_hint: w.presentation_hint,
                variables_reference: w.variables_reference,
                named_variables: None,
                indexed_variables: None,
                expensive: w.expensive,
                line: w.line,
                column: w.column,
                end_line: None,
                end_column: None,
                source: None,
            })
            .collect())
    }

    pub(crate) async fn variables(
        &mut self,
        core_index: usize,
        variables_reference: u32,
        filter: Option<String>,
    ) -> Result<Vec<Variable>, Error> {
        let session = self.session_interface();
        let wire = session
            .variables(core_index as u32, variables_reference, filter)
            .await
            .map_err(rpc_err)?;
        Ok(wire
            .into_iter()
            .map(|w| Variable {
                name: w.name,
                evaluate_name: w.evaluate_name,
                memory_reference: w.memory_reference,
                indexed_variables: w.indexed_variables,
                named_variables: w.named_variables,
                presentation_hint: None,
                type_: w.type_,
                value: w.value,
                variables_reference: w.variables_reference,
                declaration_location_reference: None,
                value_location_reference: None,
            })
            .collect())
    }

    fn evaluate_response_body(
        wire: probe_rs_rpc::debug_vars::WireEvaluateResponse,
    ) -> EvaluateResponseBody {
        EvaluateResponseBody {
            result: wire.result,
            type_: wire.type_,
            variables_reference: wire.variables_reference,
            named_variables: wire.named_variables,
            indexed_variables: wire.indexed_variables,
            memory_reference: wire.memory_reference,
            presentation_hint: None,
            value_location_reference: None,
        }
    }

    pub(crate) async fn evaluate(
        &mut self,
        core_index: usize,
        arguments: &EvaluateArguments,
    ) -> Result<EvaluateResponseBody, Error> {
        let wire = self
            .session_interface()
            .evaluate(
                core_index as u32,
                arguments.frame_id.map(|id| id as u32),
                arguments.expression.clone(),
            )
            .await
            .map_err(rpc_err)?;
        Ok(Self::evaluate_response_body(wire))
    }

    /// Resolve one REPL variable against the server-owned cache.
    pub(crate) async fn evaluate_repl_variable(
        &mut self,
        core_index: usize,
        frame_id: u32,
        expression: String,
    ) -> Result<EvaluateResponseBody, Error> {
        let wire = self
            .session_interface()
            .evaluate(core_index as u32, Some(frame_id), expression)
            .await
            .map_err(rpc_err)?;
        Ok(Self::evaluate_response_body(wire))
    }

    pub(crate) async fn flash_binary_resolved(
        &mut self,
        upload: &ResolvedUpload,
        config: &FlashingConfig,
        rtt_client: Option<Key<RttClient>>,
        progress: &mut dyn FnMut(WireProgressEvent),
    ) -> Result<(), DebuggerError> {
        let session = self.session_interface();

        let format = config.format_options.to_rpc(&session.client()).await?;
        let build_result = session
            .build_flash_loader_resolved(upload, format, None, false, rtt_client)
            .await
            .map_err(|e| DebuggerError::Other(anyhow::anyhow!(e)))?;

        let loader_key = build_result.loader;

        // Clear the control block of the program that ran before, so that its
        // header does not leak into the first poll cycle. The build above told
        // the client whether this image writes the block itself, in which case
        // the clear is skipped.
        if let Some(rtt_client) = rtt_client {
            session
                .clear_rtt_control_block(rtt_client)
                .await
                .map_err(|e| DebuggerError::Other(anyhow::anyhow!(e)))?;
        }

        let options = WireDownloadOptions {
            keep_unwritten_bytes: config.restore_unwritten_bytes,
            do_chip_erase: config.full_chip_erase,
            skip_erase: false,
            preverify: config.verify_before_flashing,
            verify: config.verify_after_flashing,
            disable_double_buffering: false,
            preferred_algos: Vec::new(),
            ram_chunk_size: None,
        };

        session
            .flash(options, loader_key, async |event| {
                progress(event);
            })
            .await
            .map_err(|e| DebuggerError::Other(anyhow::anyhow!(e)))?;

        Ok(())
    }
}

impl From<WireSessionTargetMetadata> for SessionTargetMetadata {
    fn from(wire: WireSessionTargetMetadata) -> Self {
        let regions_by_core = |region_of: fn(&WireMemoryRegion, &str) -> Option<Range<u64>>| {
            wire.cores
                .iter()
                .map(|core| {
                    let ranges = wire
                        .memory_map
                        .iter()
                        .filter_map(|region| region_of(region, &core.name))
                        .collect();
                    (core.index as usize, ranges)
                })
                .collect::<HashMap<_, _>>()
        };
        let ram_regions = regions_by_core(readable_ram_region);
        let nvm_regions = regions_by_core(readable_nvm_region);

        Self {
            target_name: wire.target_name,
            default_format: wire.default_format,
            cores: wire
                .cores
                .into_iter()
                .map(|core| (core.index as usize, from_wire_core_type(core.core_type)))
                .collect(),
            ram_regions,
            nvm_regions,
        }
    }
}

/// The range of `region` if it is RAM that `core` can read.
fn readable_ram_region(region: &WireMemoryRegion, core: &str) -> Option<Range<u64>> {
    let WireMemoryRegion::Ram(ram) = region else {
        return None;
    };
    let readable = ram.access.unwrap_or_default().read && ram.cores.iter().any(|c| c == core);
    readable.then_some(ram.range.0..ram.range.1)
}

/// The range of `region` if it is non-volatile memory that `core` can read.
fn readable_nvm_region(region: &WireMemoryRegion, core: &str) -> Option<Range<u64>> {
    let WireMemoryRegion::Nvm(nvm) = region else {
        return None;
    };
    let readable = nvm.access.unwrap_or_default().read && nvm.cores.iter().any(|c| c == core);
    readable.then_some(nvm.range.0..nvm.range.1)
}

/// Joins memory chunks that touch, so that a read across a region boundary finds one chunk.
fn merge_adjacent_ranges(mut data: Vec<(Range<u64>, Vec<u8>)>) -> Vec<(Range<u64>, Vec<u8>)> {
    data.sort_by_key(|(range, _)| range.start);

    let mut merged: Vec<(Range<u64>, Vec<u8>)> = Vec::with_capacity(data.len());
    for (range, bytes) in data {
        match merged.last_mut() {
            Some((last, last_bytes)) if last.end == range.start => {
                last.end = range.end;
                last_bytes.extend(bytes);
            }
            _ => merged.push((range, bytes)),
        }
    }

    merged
}

impl From<WireSource> for Source {
    fn from(s: WireSource) -> Self {
        Source {
            name: s.name,
            path: s.path,
            source_reference: None,
            presentation_hint: None,
            origin: None,
            sources: None,
            adapter_data: None,
            checksums: None,
        }
    }
}

impl From<WireDisassembledInstruction> for DisassembledInstruction {
    fn from(i: WireDisassembledInstruction) -> Self {
        DisassembledInstruction {
            address: i.address,
            column: i.column,
            end_column: None,
            end_line: None,
            instruction: i.instruction,
            instruction_bytes: i.instruction_bytes,
            line: i.line,
            location: i.location.map(Source::from),
            symbol: None,
            presentation_hint: None,
        }
    }
}

#[cfg(test)]
mod test {
    use probe_rs::{Architecture, CoreRegisters, CoreType, RegisterRole};

    use super::CorePerAttachInfo;
    use probe_rs_rpc::core_ops::{WireCoreMetadata, WireInstructionSet, WireXlen};

    #[test]
    fn rv32e_metadata_selects_rv32e_registers() {
        let info = CorePerAttachInfo::from_wire(
            Architecture::Riscv,
            WireCoreMetadata {
                fpu_support: false,
                floating_point_register_count: None,
                instruction_set: WireInstructionSet::Riscv {
                    xlen: WireXlen::X32,
                    c: true,
                    f: false,
                    e: true,
                },
            },
        );

        let registers = CoreRegisters::for_core_type(
            CoreType::Riscv,
            info.fpu_support,
            info.fp_register_count,
            info.instruction_set,
        );

        assert!(
            registers
                .all_registers()
                .all(|register| register.name() != "x16")
        );
    }

    #[test]
    fn live_fpu_metadata_selects_floating_point_registers() {
        let info = CorePerAttachInfo::from_wire(
            Architecture::Arm,
            WireCoreMetadata {
                fpu_support: true,
                floating_point_register_count: Some(32),
                instruction_set: WireInstructionSet::Thumb2,
            },
        );

        let registers = CoreRegisters::for_core_type(
            CoreType::Armv7em,
            info.fpu_support,
            info.fp_register_count,
            info.instruction_set,
        );

        assert_eq!(info.fp_register_count, Some(32));
        assert!(
            registers
                .all_registers()
                .any(|register| register.register_has_role(RegisterRole::FloatingPoint))
        );
    }

    #[test]
    fn absent_fpu_metadata_selects_core_registers_only() {
        let info = CorePerAttachInfo::from_wire(
            Architecture::Arm,
            WireCoreMetadata {
                fpu_support: false,
                floating_point_register_count: None,
                instruction_set: WireInstructionSet::Thumb2,
            },
        );

        let registers = CoreRegisters::for_core_type(
            CoreType::Armv7em,
            info.fpu_support,
            info.fp_register_count,
            info.instruction_set,
        );

        assert!(
            registers
                .all_registers()
                .all(|register| !register.register_has_role(RegisterRole::FloatingPoint))
        );
    }

    #[test]
    fn wire_session_core_converts_to_backend_core_list() {
        use super::SessionTargetMetadata;
        use probe_rs_rpc::info::{WireSessionCore, WireSessionTargetMetadata};

        let wire = WireSessionTargetMetadata {
            target_name: "stm32f407vgtx".to_string(),
            default_format: Some("elf".to_string()),
            cores: vec![
                WireSessionCore {
                    index: 0,
                    name: "core0".to_string(),
                    core_type: probe_rs_rpc::core_ops::WireCoreType::Armv7em,
                },
                WireSessionCore {
                    index: 1,
                    name: "core1".to_string(),
                    core_type: probe_rs_rpc::core_ops::WireCoreType::Armv7em,
                },
            ],
            memory_map: vec![],
            flash_sectors: vec![],
        };

        let metadata = SessionTargetMetadata::from(wire);

        assert_eq!(metadata.cores.len(), 2);
        assert_eq!(metadata.target_name, "stm32f407vgtx");
        assert_eq!(metadata.default_format.as_deref(), Some("elf"));
    }

    fn wire_metadata(
        core_type: probe_rs_rpc::core_ops::WireCoreType,
    ) -> probe_rs_rpc::info::WireSessionTargetMetadata {
        use probe_rs_rpc::chip::{
            GenericRegion, MemoryAccess, MemoryRegion as WireMemoryRegion, NvmRegion, RamRegion,
        };
        use probe_rs_rpc::info::{WireSessionCore, WireSessionTargetMetadata};

        let ram = |start, end, cores: &[&str], access| {
            WireMemoryRegion::Ram(RamRegion {
                name: None,
                range: (start, end),
                cores: cores.iter().map(|core| core.to_string()).collect(),
                access,
            })
        };

        WireSessionTargetMetadata {
            target_name: "test".to_string(),
            default_format: None,
            cores: vec![
                WireSessionCore {
                    index: 0,
                    name: "app".to_string(),
                    core_type,
                },
                WireSessionCore {
                    index: 1,
                    name: "net".to_string(),
                    core_type,
                },
            ],
            memory_map: vec![
                WireMemoryRegion::Nvm(NvmRegion {
                    name: None,
                    range: (0x0000_0000, 0x0004_0000),
                    cores: vec!["app".to_string()],
                    is_alias: false,
                    access: None,
                }),
                ram(0x0080_0000, 0x0082_0000, &["app", "net"], None),
                WireMemoryRegion::Generic(GenericRegion {
                    name: None,
                    range: (0x4000_0000, 0x5000_0000),
                    cores: vec!["app".to_string()],
                    access: None,
                }),
                ram(0x2000_0000, 0x2002_0000, &["app"], None),
                ram(0x2100_0000, 0x2101_0000, &["net"], None),
                ram(
                    0x3000_0000,
                    0x3000_1000,
                    &["app", "net"],
                    Some(MemoryAccess {
                        read: false,
                        ..MemoryAccess::default()
                    }),
                ),
            ],
            flash_sectors: vec![],
        }
    }

    #[test]
    fn default_dump_ranges_are_the_cores_readable_ram_and_the_cortex_m_scs() {
        use super::SessionTargetMetadata;

        let metadata = SessionTargetMetadata::from(wire_metadata(
            probe_rs_rpc::core_ops::WireCoreType::Armv8m,
        ));

        assert_eq!(
            metadata.default_dump_ranges(0),
            vec![
                0x0080_0000..0x0082_0000,
                0x2000_0000..0x2002_0000,
                0xE000_E000..0xE000_F000,
            ]
        );
        assert_eq!(
            metadata.default_dump_ranges(1),
            vec![
                0x0080_0000..0x0082_0000,
                0x2100_0000..0x2101_0000,
                0xE000_E000..0xE000_F000,
            ]
        );
    }

    #[test]
    fn default_dump_ranges_of_a_risc_v_core_have_no_scs() {
        use super::SessionTargetMetadata;

        let metadata =
            SessionTargetMetadata::from(wire_metadata(probe_rs_rpc::core_ops::WireCoreType::Riscv));

        assert_eq!(
            metadata.default_dump_ranges(0),
            vec![0x0080_0000..0x0082_0000, 0x2000_0000..0x2002_0000]
        );
    }

    #[test]
    fn variable_dump_ranges_are_the_new_ranges_in_memory_regions_joined() {
        use super::SessionTargetMetadata;

        let metadata = SessionTargetMetadata::from(wire_metadata(
            probe_rs_rpc::core_ops::WireCoreType::Armv8m,
        ));
        let dump_ranges = metadata.default_dump_ranges(0);

        let variable_ranges = vec![
            // Flash, close together: joined.
            0x0000_1000..0x0000_1010,
            0x0000_1200..0x0000_1204,
            // Flash, far from the others.
            0x0000_8000..0x0000_8004,
            // Inside a RAM range that the dump already reads.
            0x2000_0100..0x2000_0104,
            // Peripheral registers, and memory outside every region.
            0x4000_0000..0x4000_0004,
            0x6000_0000..0x6000_0004,
            // Runs past the end of flash.
            0x0003_FFFC..0x0004_0004,
        ];

        assert_eq!(
            metadata.variable_dump_ranges(0, &dump_ranges, variable_ranges),
            vec![0x0000_1000..0x0000_1204, 0x0000_8000..0x0000_8004]
        );
    }

    #[test]
    fn adjacent_dump_ranges_are_merged() {
        let data = vec![
            (0x2003_0000..0x2004_0000, vec![2; 0x1_0000]),
            (0xE000_E000..0xE000_F000, vec![3; 0x1000]),
            (0x2000_0000..0x2003_0000, vec![1; 0x3_0000]),
        ];

        let merged = super::merge_adjacent_ranges(data);

        let ranges = merged
            .iter()
            .map(|(range, _)| range.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            ranges,
            vec![0x2000_0000..0x2004_0000, 0xE000_E000..0xE000_F000]
        );
        assert_eq!(merged[0].1[0x2_FFFF], 1);
        assert_eq!(merged[0].1[0x3_0000], 2);
        assert_eq!(merged[0].1.len(), 0x4_0000);
    }
}
