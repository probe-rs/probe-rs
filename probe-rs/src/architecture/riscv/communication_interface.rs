//! Debug Module Communication
//!
//! This module implements communication with a
//! Debug Module, as described in the RISC-V debug
//! specification v0.13 and v1.0.

use crate::architecture::riscv::dtm::DtmAccess;
use crate::core::{CommonCoreState, RegisterValue};
use crate::memory::{MemoryNotAlignedError, valid_32bit_address};
use crate::probe::{CommandResult, queue::Handle};
use crate::{
    Error as ProbeRsError, architecture::riscv::*, config::Target, memory_mapped_bitfield_register,
};
use probe_rs_target::{RiscvMemoryAccessMethod, RiscvMemoryAccessOverride};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::ops::Range;
use std::sync::Arc;

/// Some error occurred when working with the RISC-V core.
#[derive(thiserror::Error, Debug)]
pub enum RiscvError {
    /// An error occurred during transport
    #[error("Error during transport")]
    DtmOperationFailed,
    /// DMI operation is in progress
    #[error("Transport operation in progress")]
    DtmOperationInProcess,
    /// An error with operating the debug probe occurred.
    #[error("Debug Probe Error")]
    DebugProbe(#[from] DebugProbeError),
    /// A timeout occurred during DMI access.
    #[error("Timeout during DMI access.")]
    Timeout,
    /// An error occurred during the execution of an abstract command.
    #[error("Error occurred during execution of an abstract command: {0:?}")]
    AbstractCommand(AbstractCommandErrorKind),
    /// Value does not fit into the abstract command argument width
    #[error("Abstract command argument value {0:#x} does not fit in 32 bits")]
    AbstractArgumentOutOfRange(u64),
    /// The request for reset, resume or halt was not acknowledged.
    #[error("The core did not acknowledge a request for reset, resume or halt")]
    RequestNotAcknowledged,
    /// This debug transport module (DTM) version is currently not supported.
    #[error("The version '{0}' of the debug transport module (DTM) is currently not supported.")]
    UnsupportedDebugTransportModuleVersion(u8),
    /// This version of the debug module is not supported.
    #[error("The version '{0:?}' of the debug module is currently not supported.")]
    UnsupportedDebugModuleVersion(DebugModuleVersion),
    /// The provided csr address was invalid/unsupported
    #[error("CSR at address '{0:x}' is unsupported.")]
    UnsupportedCsrAddress(u16),
    /// The given program buffer register is not supported.
    #[error("Program buffer register '{0}' is currently not supported.")]
    UnsupportedProgramBufferRegister(usize),
    /// The program buffer is too small for the supplied program.
    #[error(
        "Program buffer is too small for supplied program. Required: {required}, Actual: {actual}"
    )]
    ProgramBufferTooSmall {
        /// The required size of the program buffer.
        required: usize,
        /// The actual size of the program buffer.
        actual: usize,
    },
    /// Memory width larger than 32 bits is not supported yet.
    #[error("Memory width larger than 32 bits is not supported yet.")]
    UnsupportedBusAccessWidth(RiscvBusAccess),
    /// An error during system bus access occurred.
    #[error("Error using system bus")]
    SystemBusAccess,
    /// The given trigger type is not available for the address breakpoint.
    #[error("Unexpected trigger type {0} for address breakpoint.")]
    UnexpectedTriggerType(u32),
    /// The connected target is not a RISC-V device.
    #[error("Connected target is not a RISC-V device.")]
    NoRiscvTarget,
    /// The target does not support halt after reset.
    #[error("The target does not support halt after reset.")]
    ResetHaltRequestNotSupported,
    /// The result index of a batched command is not available.
    #[error("The requested data is not available due to a previous error.")]
    BatchedResultNotAvailable,
    /// The hart is unavailable
    #[error("The requested hart is unavailable.")]
    HartUnavailable,
}

impl From<RiscvError> for ProbeRsError {
    fn from(err: RiscvError) -> Self {
        match err {
            RiscvError::DebugProbe(e) => e.into(),
            other => ProbeRsError::Riscv(other),
        }
    }
}

/// Errors which can occur while executing an abstract command.
#[derive(Debug)]
pub enum AbstractCommandErrorKind {
    /// An abstract command was executing
    /// while command, `abstractcs`, or `abstractauto`
    /// was written, or when one of the `data` or `progbuf`
    /// registers was read or written. This status is only
    /// written if `cmderr` contains 0.
    Busy = 1,
    /// The requested command is not supported
    NotSupported = 2,
    /// An exception occurred while executing the command (e.g. while executing the Program Buffer).
    Exception = 3,
    /// The abstract command couldn’t
    /// execute because the hart wasn’t in the required
    /// state (running/halted), or unavailable.
    HaltResume = 4,
    /// The abstract command failed due to a
    /// bus error (e.g. alignment, access size, or timeout).
    Bus = 5,
    /// A reserved code. Should not occur.
    _Reserved = 6,
    /// The command failed for another reason.
    Other = 7,
}

impl From<AbstractCommandErrorKind> for RiscvError {
    fn from(err: AbstractCommandErrorKind) -> Self {
        RiscvError::AbstractCommand(err)
    }
}

impl AbstractCommandErrorKind {
    fn parse(status: Abstractcs) -> Result<(), Self> {
        let err = match status.cmderr() {
            0 => return Ok(()),
            1 => Self::Busy,
            2 => Self::NotSupported,
            3 => Self::Exception,
            4 => Self::HaltResume,
            5 => Self::Bus,
            6 => Self::_Reserved,
            7 => Self::Other,
            _ => unreachable!("cmderr is a 3 bit value, values higher than 7 should not occur."),
        };

        Err(err)
    }
}

/// List of all debug module versions.
///
/// The version of the debug module can be read from the version field of the `dmstatus`
/// register.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum DebugModuleVersion {
    /// There is no debug module present.
    NoModule,
    /// The debug module conforms to the version 0.11 of the RISC-V Debug Specification.
    Version0_11,
    /// The debug module conforms to the version 0.13 of the RISC-V Debug Specification.
    Version0_13,
    /// The debug module conforms to the version 1.0 of the RISC-V Debug Specification.
    Version1_0,
    /// The debug module is present, but does not conform to any available version of the RISC-V Debug Specification.
    NonConforming,
    /// Unknown debug module version.
    Unknown(u8),
}

impl DebugModuleVersion {
    fn is_implemented(self) -> bool {
        matches!(
            self,
            DebugModuleVersion::Version0_13 | DebugModuleVersion::Version1_0
        )
    }
}

impl From<u8> for DebugModuleVersion {
    fn from(raw: u8) -> Self {
        match raw {
            0 => Self::NoModule,
            1 => Self::Version0_11,
            2 => Self::Version0_13,
            3 => Self::Version1_0,
            15 => Self::NonConforming,
            other => Self::Unknown(other),
        }
    }
}

/// The ISA of a hart, as the `misa` CSR reports it.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct HartIsa {
    /// The width of the base integer ISA in bits: 32, 64 or 128. `None` when `misa.MXL` is not
    /// known.
    pub xlen: Option<u32>,
    /// The `Extensions` field of `misa`. Bit 0 is extension `A`, bit 25 is extension `Z`.
    pub extensions: u32,
}

impl HartIsa {
    /// Decodes a `misa` value that was read with a 32-bit or a 64-bit access.
    ///
    /// Returns `None` for the value 0, which tells that the hart does not implement `misa`.
    pub fn from_misa(misa: u64) -> Option<Self> {
        if misa == 0 {
            return None;
        }

        // On RV64 and RV128, bits 31:30 are in the reserved zero field. A 32-bit access on such a
        // hart returns only these bits, so MXL is not known then.
        let mxl = match (misa >> 30) & 0b11 {
            0 => (misa >> 62) & 0b11,
            mxl => mxl,
        };
        let xlen = match mxl {
            1 => Some(32),
            2 => Some(64),
            3 => Some(128),
            _ => None,
        };

        Some(Self {
            xlen,
            extensions: (misa & 0x3ff_ffff) as u32,
        })
    }

    /// Returns `true` when the hart implements the extension with the letter `extension`.
    pub fn has_extension(&self, extension: char) -> bool {
        let extension = extension.to_ascii_uppercase();
        extension.is_ascii_uppercase() && self.extensions & (1 << (extension as u8 - b'A')) != 0
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
struct CoreRegisterAbstractCmdSupport(pub u8);

impl CoreRegisterAbstractCmdSupport {
    const READ: Self = Self(1 << 0);
    const WRITE: Self = Self(1 << 1);
    const BOTH: Self = Self(Self::READ.0 | Self::WRITE.0);

    fn supports(&self, o: Self) -> bool {
        self.0 & o.0 == o.0
    }

    fn unset(&mut self, o: Self) {
        self.0 &= !(o.0);
    }
}

#[derive(Copy, Clone, Debug)]
struct MemoryAbstractCmdSupport(pub u8);

impl MemoryAbstractCmdSupport {
    const READ: Self = Self(1 << 0);
    const WRITE: Self = Self(1 << 1);
    const BOTH: Self = Self(Self::READ.0 | Self::WRITE.0);

    fn supports(&self, o: Self) -> bool {
        self.0 & o.0 == o.0
    }

    fn unset(&mut self, o: Self) {
        self.0 &= !(o.0);
    }
}

/// Synchronises the caches that the debug module cannot see.
///
/// The system bus master of a debug module is not always coherent with the
/// caches of the core. Memory that the core caches then needs a write back
/// before a system bus access reads it, and an invalidation after a system bus
/// access writes it.
pub trait CacheSync: Debug + Send + Sync {
    /// Writes the caches that hold `range` back to memory.
    fn writeback(
        &self,
        interface: &mut RiscvCommunicationInterface<'_>,
        range: Range<u64>,
    ) -> Result<(), crate::Error>;

    /// Invalidates the caches that hold `range`.
    fn invalidate(
        &self,
        interface: &mut RiscvCommunicationInterface<'_>,
        range: Range<u64>,
    ) -> Result<(), crate::Error>;
}

/// Describes the method which should be used to access memory.
#[derive(Default, Debug)]
pub struct MemoryAccessConfig {
    has_program_buffer: bool,

    cache_sync: Option<Arc<dyn CacheSync>>,

    /// Describes, which memory access method should be used for a given access width
    default_method: HashMap<RiscvBusAccess, MemoryAccessMethod>,

    region_override: HashMap<(Range<u64>, RiscvBusAccess), MemoryAccessMethod>,

    /// Describes if the abstract command supports read or write access
    /// at the given `aamsize`.
    aamsize_info: HashMap<RiscvBusAccess, MemoryAbstractCmdSupport>,

    /// Overrides from the target description, kept across [`Self::reset`].
    target_overrides: Vec<RiscvMemoryAccessOverride>,
}

impl MemoryAccessConfig {
    /// Sets the default memory access method for the given access width.
    pub fn set_default_method(&mut self, access: RiscvBusAccess, method: MemoryAccessMethod) {
        self.default_method.insert(access, method);
    }

    /// Sets a memory access method override for the given access size and address range.
    pub fn set_region_override(
        &mut self,
        access: RiscvBusAccess,
        range: Range<u64>,
        method: MemoryAccessMethod,
    ) {
        self.region_override.insert((range, access), method);
    }

    /// Applies the memory access overrides of a target description to all access widths.
    ///
    /// They describe the chip rather than the debug module's state, so they survive
    /// [`Self::reset`].
    pub(crate) fn set_target_overrides(&mut self, overrides: &[RiscvMemoryAccessOverride]) {
        self.target_overrides = overrides.to_vec();
        for o in overrides {
            for access in [
                RiscvBusAccess::A8,
                RiscvBusAccess::A16,
                RiscvBusAccess::A32,
                RiscvBusAccess::A64,
                RiscvBusAccess::A128,
            ] {
                self.set_region_override(access, o.range.clone(), o.method.into());
            }
        }
    }

    /// Forgets everything learned from the debug module, keeping the target's overrides.
    pub(crate) fn reset(&mut self) {
        let overrides = std::mem::take(&mut self.target_overrides);
        *self = Self::default();
        self.set_target_overrides(&overrides);
    }

    /// Installs the cache maintenance implementation of the target.
    pub fn set_cache_sync(&mut self, cache_sync: Arc<dyn CacheSync>) {
        self.cache_sync = Some(cache_sync);
    }

    /// Returns the default memory access method for the given access width.
    pub fn default_method(&self, access: RiscvBusAccess) -> MemoryAccessMethod {
        self.default_method
            .get(&access)
            .copied()
            .unwrap_or(if self.has_program_buffer {
                MemoryAccessMethod::ProgramBuffer
            } else {
                MemoryAccessMethod::AbstractCommand
            })
    }

    /// Returns the memory access method for the given address and access width.
    pub fn method(&self, address: u64, access: RiscvBusAccess) -> MemoryAccessMethod {
        for ((range, method_access), method) in &self.region_override {
            if range.contains(&address) && method_access == &access {
                return *method;
            }
        }

        self.default_method(access)
    }

    /// Returns the memory access method for the given address range and access width.
    pub fn range_method(
        &self,
        address_range: Range<u64>,
        access: RiscvBusAccess,
    ) -> MemoryAccessMethod {
        fn range_overlaps(range: &Range<u64>, address_range: &Range<u64>) -> bool {
            range.start < address_range.end && address_range.start < range.end
        }

        let mut max = self.default_method(access);

        for ((range, method_access), method) in &self.region_override {
            if range_overlaps(range, &address_range) && method_access == &access {
                max = std::cmp::min(*method, max);
            }
        }

        max
    }

    /// Check if an `aamsize` is supported
    fn check_abstract_cmd_aamsize_support(
        &self,
        aamsize: RiscvBusAccess,
        rw: MemoryAbstractCmdSupport,
    ) -> bool {
        if let Some(status) = self.aamsize_info.get(&aamsize) {
            status.supports(rw)
        } else {
            // If not cached yet, assume the aamsize supported
            true
        }
    }

    /// Remember that the given `aamsize` is not supported.
    fn set_abstract_cmd_aamsize_unsupported(
        &mut self,
        aamsize: RiscvBusAccess,
        rw: MemoryAbstractCmdSupport,
    ) {
        let entry = self
            .aamsize_info
            .entry(aamsize)
            .or_insert(MemoryAbstractCmdSupport::BOTH);

        entry.unset(rw);
    }
}

/// A state to carry all the state data across multiple core switches in a session.
#[derive(Debug)]
pub struct RiscvCommunicationInterfaceState {
    /// Debug specification version
    debug_version: DebugModuleVersion,

    /// Size of the program buffer, in 32-bit words
    progbuf_size: u8,

    /// Cache for the program buffer.
    progbuf_cache: [u32; 16],

    /// Number of valid words in the program buffer cache.
    progbuf_cache_len: usize,

    /// Implicit `ebreak` instruction is present after the
    /// the program buffer.
    implicit_ebreak: bool,

    /// Number of data registers for abstract commands
    data_register_count: u8,

    /// Number of scratch registers
    nscratch: u8,

    /// Whether the target supports autoexecuting the program buffer
    supports_autoexec: bool,

    /// Whether a program was still running when the next access of a batch came in. A batch
    /// then waits for each program.
    progbuf_needs_wait: bool,

    /// Whether an abstract register read was still running when its result was read in the same
    /// batch. A register read then waits for the command first.
    register_read_needs_wait: bool,

    /// Pointer to the configuration string
    confstrptr: Option<u128>,

    /// Width of the `hartsel` register
    hartsellen: u8,

    /// Number of harts
    num_harts: u32,

    /// describes, if the given register can be read / written with an
    /// abstract command at the given access width
    abstract_cmd_register_info:
        HashMap<(RegisterId, RiscvBusAccess), CoreRegisterAbstractCmdSupport>,

    /// The harts that are enabled
    enabled_harts: HashSet<u32>,

    /// When 1, `allunavail` / `anyunavail` stay set until `ackunavail` is written.
    sticky_unavail: bool,

    /// The index of the last selected hart
    last_selected_hart: u32,

    /// Store the value of the `hasresethaltreq` bit of the `dmstatus` register.
    hasresethaltreq: Option<bool>,

    /// Whether the core is currently halted.
    is_halted: bool,

    /// Whether an abstract command is retried after halting the core.
    retrying_abstract_command: bool,

    /// The result of the test for an exception handler that overwrites A0. It stays `None` until
    /// a test completes.
    exception_test: Option<ExceptionTest>,

    /// The register accesses of each hart that succeeded and cannot take an exception later.
    exception_free_accesses: HashSet<(u32, RegisterAccess)>,

    /// Whether a cache maintenance operation is in progress. The memory access
    /// that carries the operation must not start another one.
    syncing_caches: bool,

    /// The current value of the `dmcontrol` register.
    current_dmcontrol: Dmcontrol,

    memory_access_config: MemoryAccessConfig,

    /// The harts that have `dcsr.ebreak*` set to enter debug mode.
    sw_breakpoint_debug_enabled: HashSet<u32>,

    /// Whether the connected core is 64-bit (RV64). When true, memory access
    /// methods will accept 64-bit addresses and CSR access uses 64-bit data registers.
    pub(super) xlen_64: bool,

    /// When true, `halted_access` will set `dcsr.prv = M` (machine mode) after
    /// every internal halt and restore the original `prv` before resuming.
    ///
    /// Use this on targets (e.g. Nuclei UX600 running Linux) whose ILM/DLM are
    /// not mapped in the supervisor page table: the program buffer must execute
    /// at M-privilege so that physical addresses are used directly.
    pub(crate) force_machine_mode_progbuf: bool,
}

/// Timeout for RISC-V operations.
const RISCV_TIMEOUT: Duration = Duration::from_secs(5);

/// RiscV only supports 12bit CSRs. See
/// [Zicsr](https://riscv.org/wp-content/uploads/2019/06/riscv-spec.pdf#chapter.9) extension
const RISCV_MAX_CSR_ADDR: u16 = 0xFFF;

/// A debug-mode CSR that the debug specification leaves unallocated.
///
/// Reading it takes an exception on a hart that follows the specification.
const UNALLOCATED_DEBUG_CSR: u16 = 0x7bf;

/// The values that the test writes to A0, one before each exception.
///
/// A debug module that overwrites A0 stores one value there, which can equal at most one of
/// them.
const A0_TEST_PATTERNS: [u64; 2] = [0x5555_5555, 0x2aaa_aaaa];

/// The result of the test for a debug module whose exception handler overwrites A0.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum ExceptionTest {
    /// An exception in an abstract command keeps A0.
    KeepsA0,
    /// An exception in an abstract command overwrites A0, or the test failed after it read A0.
    OverwritesA0 {
        /// Whether the hart's GPRs are 64 bits wide, as the test measured. The test can run before
        /// the XLEN is known.
        gpr_64: bool,
    },
}

/// An access to a register with an abstract command.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
struct RegisterAccess {
    regno: RegisterId,
    width: RiscvBusAccess,
    direction: CoreRegisterAbstractCmdSupport,
}

impl RegisterAccess {
    /// Whether every hart with a debug module has the register.
    ///
    /// Every hart has x0 to x15, and the debug specification requires `dcsr` and `dpc`.
    fn is_always_present(self) -> bool {
        (registers::ZERO.id..=registers::A5.id).contains(&self.regno)
            || self.regno.0 == RiscvCommunicationInterface::DCSR_REGNO
            || self.regno == registers::PC.id
    }

    /// Whether the access cannot take an exception after it succeeded once.
    ///
    /// An access to other registers can depend on the state of the hart. For example,
    /// `mstatus.FS` gates the FPU registers, and `miselect` selects what `mireg` accesses.
    fn stays_accessible(self) -> bool {
        match self.regno.0 {
            // `mcause` and `tselect`. A write can take an exception for an unsupported value.
            0x342 | 0x7a0 => self.direction == CoreRegisterAbstractCmdSupport::READ,
            // The machine trap setup and trap handling CSRs, the other trigger CSRs, and the GPRs.
            0x300..=0x34f | 0x7a1..=0x7af | 0x1000..=0x101f => true,
            _ => false,
        }
    }

    /// The registers that an exception in this access can overwrite.
    fn overwritten_registers(self) -> &'static [CoreRegister] {
        if self.direction == CoreRegisterAbstractCmdSupport::WRITE {
            &[registers::A0, registers::S0]
        } else {
            &[registers::A0]
        }
    }
}

impl RiscvCommunicationInterfaceState {
    /// Create a new interface state.
    pub fn new() -> Self {
        RiscvCommunicationInterfaceState {
            // Set to the minimum here, will be set to the correct value below
            progbuf_size: 0,
            progbuf_cache: [0u32; 16],
            progbuf_cache_len: 0,

            debug_version: DebugModuleVersion::NonConforming,

            // Assume the implicit ebreak is not present
            implicit_ebreak: false,

            // Set to the minimum here, will be set to the correct value below
            data_register_count: 1,

            nscratch: 0,

            supports_autoexec: false,

            progbuf_needs_wait: false,

            register_read_needs_wait: false,

            confstrptr: None,

            // Assume maximum value, will be determined exactly alter.
            hartsellen: 20,

            // We assume only a singe hart exists initially
            num_harts: 1,

            abstract_cmd_register_info: HashMap::new(),

            enabled_harts: HashSet::new(),
            sticky_unavail: false,
            last_selected_hart: 0,
            hasresethaltreq: None,
            is_halted: false,
            retrying_abstract_command: false,
            exception_test: None,
            exception_free_accesses: HashSet::new(),
            syncing_caches: false,

            current_dmcontrol: Dmcontrol(0),

            memory_access_config: MemoryAccessConfig::default(),

            sw_breakpoint_debug_enabled: HashSet::new(),

            xlen_64: false,
            force_machine_mode_progbuf: false,
        }
    }

    /// Whether `access` on the selected hart can take an exception that overwrites registers.
    fn may_overwrite_registers(&self, access: RegisterAccess) -> bool {
        let succeeded_before = self
            .exception_free_accesses
            .contains(&(self.last_selected_hart, access));

        !access.is_always_present()
            && !succeeded_before
            && self.exception_test != Some(ExceptionTest::KeepsA0)
    }

    /// Forget the contents of the program buffer, so that the next program is written again.
    fn invalidate_progbuf_cache(&mut self) {
        self.progbuf_cache_len = 0;
    }

    /// Get the memory access method which should be used for an
    /// access with the specified width.
    fn memory_access_method(
        &mut self,
        access_width: RiscvBusAccess,
        address: u64,
    ) -> MemoryAccessMethod {
        self.memory_access_config.method(address, access_width)
    }

    fn memory_range_access_method(
        &self,
        width: RiscvBusAccess,
        address_range: Range<u64>,
    ) -> MemoryAccessMethod {
        self.memory_access_config.range_method(address_range, width)
    }
}

impl Default for RiscvCommunicationInterfaceState {
    fn default() -> Self {
        Self::new()
    }
}

/// The combined state of a RISC-V debug module and its transport interface.
pub struct RiscvDebugInterfaceState {
    pub(crate) interface_state: RiscvCommunicationInterfaceState,
    pub(super) dtm_state: Box<dyn Any + Send>,
}

impl RiscvDebugInterfaceState {
    pub(crate) fn new(dtm_state: Box<dyn Any + Send>) -> Self {
        Self {
            interface_state: RiscvCommunicationInterfaceState::new(),
            dtm_state,
        }
    }
}

/// A single-use factory for creating RISC-V communication interfaces and their states.
pub trait RiscvInterfaceBuilder<'probe> {
    /// Creates a new RISC-V communication interface state object.
    ///
    /// The state object needs to be stored separately from the communication interface
    /// and can be used to restore the state of the interface at a later time.
    fn create_state(&self) -> RiscvDebugInterfaceState;

    /// Consumes the factory and creates a communication interface
    /// object initialised with the given state. `core` is the state of the selected hart.
    fn attach<'state>(
        self: Box<Self>,
        state: &'state mut RiscvDebugInterfaceState,
        core: &'state mut CommonCoreState,
    ) -> Result<RiscvCommunicationInterface<'state>, DebugProbeError>
    where
        'probe: 'state;

    /// Consumes the factory and creates a communication interface
    /// object using a JTAG tunnel initialised with the given state.
    fn attach_tunneled<'state>(
        self: Box<Self>,
        _tunnel_ir_id: u32,
        _tunnel_ir_width: u32,
        _state: &'state mut RiscvDebugInterfaceState,
        _core: &'state mut CommonCoreState,
    ) -> Result<RiscvCommunicationInterface<'state>, DebugProbeError>
    where
        'probe: 'state,
    {
        Err(DebugProbeError::InterfaceNotAvailable {
            interface_name: "Tunneled RISC-V",
        })
    }

    /// Consumes the factory and creates a communication interface
    /// object initialised with the given state. `core` is the state of the selected hart.
    ///
    /// Automatically determines whether to use JTAG tunneling or not from the target.
    fn attach_auto<'state>(
        self: Box<Self>,
        target: &Target,
        state: &'state mut RiscvDebugInterfaceState,
        core: &'state mut CommonCoreState,
    ) -> Result<RiscvCommunicationInterface<'state>, DebugProbeError>
    where
        'probe: 'state,
    {
        let maybe_tunnel = target.jtag.as_ref().and_then(|j| j.riscv_tunnel.as_ref());
        if let Some(tunnel) = maybe_tunnel {
            self.attach_tunneled(tunnel.ir_id, tunnel.ir_width, state, core)
        } else {
            self.attach(state, core)
        }
    }
}

/// A interface that implements controls for RISC-V cores.
#[derive(Debug)]
pub struct RiscvCommunicationInterface<'state> {
    /// The Debug Transport Module (DTM) is used to
    /// communicate with the Debug Module on the target chip.
    dtm: Box<dyn DtmAccess + 'state>,
    state: &'state mut RiscvCommunicationInterfaceState,

    /// The state of the hart. A dirty register is a GPR that debug access overwrote.
    pub(super) core: &'state mut CommonCoreState,
}

impl Drop for RiscvCommunicationInterface<'_> {
    fn drop(&mut self) {
        // The debugger can go away before it uses this hart again. After a failure, the values stay
        // in the state for the next interface.
        if let Err(error) = self.write_back_gprs() {
            tracing::warn!("Failed to restore the registers of the hart: {error}");
        }
    }
}

impl<'state> RiscvCommunicationInterface<'state> {
    /// Creates a new RISC-V communication interface with a given probe driver.
    ///
    /// `core` keeps the registers that debug access overwrites until they are written back. It must
    /// be the state of the hart that is selected.
    pub fn new(
        dtm: Box<dyn DtmAccess + 'state>,
        state: &'state mut RiscvCommunicationInterfaceState,
        core: &'state mut CommonCoreState,
    ) -> Self {
        Self {
            dtm,
            state,
            core: core.begin_access(),
        }
    }

    /// Select current hart. The core state of this interface describes the new hart from then on.
    pub fn select_hart(&mut self, hart: u32) -> Result<(), RiscvError> {
        if self.is_hart_selected(hart) {
            return Ok(());
        }

        // The registers belong to the hart that is selected now. If it is gone, that must not keep
        // us from selecting another one.
        if let Err(error) = self.write_back_gprs() {
            tracing::warn!("Failed to restore registers before a hart switch: {error}");
        }
        self.core.registers.discard();

        self.switch_hart(hart)
    }

    /// Selects the hart that the core state of this interface belongs to.
    ///
    /// Registers that are not written back yet stay saved, because they are not from the hart that
    /// is selected now. They are lost if the selection fails.
    pub(crate) fn select_own_hart(&mut self, hart: u32) -> Result<(), RiscvError> {
        if self.is_hart_selected(hart) {
            return Ok(());
        }

        let result = self.switch_hart(hart);
        if result.is_err() {
            // Another hart can still be selected, and must not get these values on drop.
            self.core.registers.discard();
        }
        result
    }

    fn is_hart_selected(&self, hart: u32) -> bool {
        self.hart_enabled(hart) && self.state.last_selected_hart == hart
    }

    fn switch_hart(&mut self, hart: u32) -> Result<(), RiscvError> {
        // Since we changed harts, we don't know the state of the Dmcontrol register anymore.
        let mut control = self.read_dm_register::<Dmcontrol>()?;
        control.set_dmactive(true);
        control.set_hartsel(hart);
        // A hart that was unavailable at attach (for example held in reset) may now
        // be running. `ackunavail` clears sticky unavail so we can observe that.
        if self.state.sticky_unavail {
            control.set_ackunavail(true);
        }
        self.write_dm_register(control)?;
        self.state.last_selected_hart = hart;
        self.state.is_halted = false;

        // The currently-selected hart is reflected in `dmstatus`. We selected a new hart above,
        // but if the hart isn't active then the value won't actually change. Read the value
        // back to make sure the hart is active.
        let selected: Dmcontrol = self.read_dm_register()?;
        if selected.hartsello() != control.hartsello()
            || selected.hartselhi() != control.hartselhi()
        {
            tracing::debug!(
                "hartsel did not take: asked for hart {hart}, DM reports {}:{}",
                selected.hartsello(),
                selected.hartselhi()
            );
            self.state.enabled_harts.remove(&hart);
            return Err(RiscvError::HartUnavailable);
        }

        let status: Dmstatus = self.read_dm_register()?;
        if status.anynonexistent() || status.allunavail() {
            self.state.enabled_harts.remove(&hart);
            return Err(RiscvError::HartUnavailable);
        }

        self.state.enabled_harts.insert(hart);

        if status.anyhavereset() {
            self.acknowledge_reset(hart)?;
        }

        Ok(())
    }

    /// Acknowledge that `hart` was reset, and forget the debug configuration that the reset
    /// cleared.
    ///
    /// A reset clears `dcsr`, so halt-on-`ebreak` must be enabled again. This happens when
    /// firmware starts a secondary core: without it, an `ebreak` on that hart traps into the
    /// firmware exception handler instead of entering debug mode.
    fn acknowledge_reset(&mut self, hart: u32) -> Result<(), RiscvError> {
        tracing::debug!("Hart {hart} was reset, re-applying the debug configuration");
        self.state.sw_breakpoint_debug_enabled.remove(&hart);

        let mut control = self.read_dm_register::<Dmcontrol>()?;
        control.set_dmactive(true);
        control.set_ackhavereset(true);
        self.write_dm_register(control)?;

        Ok(())
    }

    /// Check if the given hart is enabled
    pub fn hart_enabled(&self, hart: u32) -> bool {
        self.state.enabled_harts.contains(&hart)
    }

    /// Returns the number of harts that the debug module reports.
    ///
    /// The value is valid after [`Self::enter_debug_mode`].
    pub fn num_harts(&self) -> u32 {
        self.state.num_harts
    }

    /// Returns the version of the debug module.
    ///
    /// The value is valid after [`Self::enter_debug_mode`].
    pub fn debug_module_version(&self) -> DebugModuleVersion {
        self.state.debug_version
    }

    /// Reads the ISA of the selected hart from the `misa` CSR.
    ///
    /// A running hart is halted for the read, and resumed after it. Returns `None` when the hart
    /// does not implement `misa`.
    pub fn read_hart_isa(&mut self) -> Result<Option<HartIsa>, RiscvError> {
        self.forget_gprs_if_running()?;
        let status: Dmstatus = self.read_dm_register()?;
        if status.anynonexistent() || status.allunavail() {
            return Err(RiscvError::HartUnavailable);
        }

        self.state.is_halted = status.allhalted();
        let was_running = !self.state.is_halted;
        if was_running {
            self.halt_selected_hart(Duration::from_millis(100))?;
        }

        let misa = self.read_misa();

        if was_running {
            self.resume_core()?;
        } else {
            // The caller can turn the debug module off next.
            self.write_back_gprs()?;
        }

        Ok(HartIsa::from_misa(misa?))
    }

    /// Halts the selected hart.
    ///
    /// Unlike [`Self::halt`], this does not change the debug configuration of the hart.
    fn halt_selected_hart(&mut self, timeout: Duration) -> Result<(), RiscvError> {
        let mut dmcontrol = self.state.current_dmcontrol;
        dmcontrol.set_dmactive(true);
        dmcontrol.set_haltreq(true);
        self.write_dm_register(dmcontrol)?;

        let halted = self.wait_for_core_halted(timeout);

        // A halt request that stays set halts the hart again when it comes out of reset.
        dmcontrol.set_haltreq(false);
        self.write_dm_register(dmcontrol)?;

        if halted.is_err() && self.core_halted()? {
            self.resume_core()?;
        }

        halted
    }

    /// Reads `misa` of the halted hart at the width of the hart.
    fn read_misa(&mut self) -> Result<u64, RiscvError> {
        // The debug specification requires abstract access to the GPRs at XLEN, and an RV32 hart
        // rejects a 64-bit access. A program buffer access saves and restores `s0` at the XLEN
        // that is set, so a wrong XLEN corrupts `s0` of an RV64 hart.
        let xlen_64 = match self.abstract_cmd_register_read_64(registers::S0) {
            Ok(_) => true,
            Err(RiscvError::AbstractCommand(_)) => false,
            Err(error) => return Err(error),
        };

        let saved_xlen_64 = std::mem::replace(&mut self.state.xlen_64, xlen_64);
        let misa = self.read_csr(Misa::ADDRESS_OFFSET as u16);
        self.state.xlen_64 = saved_xlen_64;

        misa
    }

    /// Assert the target reset
    pub fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
        self.dtm.target_reset_assert()
    }

    /// Deassert the target reset.
    pub fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
        self.dtm.target_reset_deassert()
    }

    /// Read the targets idcode used as hint for chip detection
    pub fn read_idcode(&mut self) -> Result<Option<u32>, DebugProbeError> {
        self.dtm.read_idcode()
    }

    /// Save a GPR that debug access is about to overwrite, at the XLEN that is set.
    /// [`Self::write_back_gprs`] gives it the old value back before the hart runs.
    fn save_gpr(&mut self, regno: impl Into<RegisterId>) -> Result<(), RiscvError> {
        self.save_gpr_with_width(regno, self.state.xlen_64)
    }

    fn save_gpr_with_width(
        &mut self,
        regno: impl Into<RegisterId>,
        is_64_bit: bool,
    ) -> Result<(), RiscvError> {
        let regno = regno.into();

        if self.saved_gpr(regno, is_64_bit)?.is_some() {
            return Ok(());
        }

        let value = self.read_gpr(regno, is_64_bit)?;
        if !self.core_halted()? {
            // The hart ran on its own, and runs again after the read. Its registers cannot be used.
            return Err(RiscvError::AbstractCommand(
                AbstractCommandErrorKind::HaltResume,
            ));
        }
        let value = if is_64_bit {
            RegisterValue::U64(value)
        } else {
            RegisterValue::U32(value as u32)
        };
        self.core.registers.store_dirty(regno, value);

        Ok(())
    }

    /// Returns the value that `regno` has for the program, if debug access overwrote it.
    ///
    /// The XLEN can be found out while a value is saved. A value of the wrong width goes back to
    /// the hart, so that the caller reads the register again.
    fn saved_gpr(&mut self, regno: RegisterId, is_64_bit: bool) -> Result<Option<u64>, RiscvError> {
        // The hart can have reset itself since a clean value was read.
        if !self.core.registers.is_dirty(regno) {
            return Ok(None);
        }
        match self.core.registers.known(regno) {
            Some(RegisterValue::U32(value)) if !is_64_bit => {
                let value = u64::from(value);
                Ok(Some(value))
            }
            Some(RegisterValue::U64(value)) if is_64_bit => Ok(Some(value)),
            _ => {
                self.write_back_gpr(regno)?;
                Ok(None)
            }
        }
    }

    /// Give the GPRs that debug access overwrote their old values back. Call it before the hart
    /// runs.
    fn write_back_gprs(&mut self) -> Result<(), RiscvError> {
        self.forget_gprs_if_running()?;

        let dirty: Vec<_> = self.core.registers.dirty_registers().collect();
        for regno in dirty {
            self.write_back_gpr(regno)?;
        }

        Ok(())
    }

    fn has_saved_gprs(&self) -> bool {
        self.core.registers.dirty_registers().next().is_some()
    }

    /// Forget the saved GPRs if the hart left debug mode on its own, for example because a watchdog
    /// reset it. They belong to the program that ran before.
    fn forget_gprs_if_running(&mut self) -> Result<(), RiscvError> {
        if !self.has_saved_gprs() {
            return Ok(());
        }
        // Another core can have selected its own hart in the same debug module.
        self.schedule_clear_dmcontrol_requests()?;
        let status: Dmstatus = self.read_dm_register()?;
        if !status.allhalted() {
            tracing::debug!("The hart ran on its own, forgetting its saved registers");
            self.core.registers.discard();
        }

        Ok(())
    }

    /// Records that the hart was seen running.
    pub(crate) fn set_running(&mut self) {
        self.state.is_halted = false;
    }

    fn write_back_gpr(&mut self, regno: RegisterId) -> Result<(), RiscvError> {
        let (value, is_64_bit) = match self.core.registers.known(regno) {
            Some(RegisterValue::U32(value)) => (u64::from(value), false),
            Some(RegisterValue::U64(value)) => (value, true),
            _ => unreachable!("save_gpr stores 32-bit and 64-bit values"),
        };
        let result = match self.write_gpr(regno, value, is_64_bit) {
            // The program buffer of a failed access can still run, and the debug module rejects an
            // abstract command while it runs.
            Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::Busy)) => {
                self.clear_abstract_command_error()?;
                self.wait_for_abstract_idle(PROGBUF_TIMEOUT)?;
                self.write_gpr(regno, value, is_64_bit)
            }
            other => other,
        };
        if result.is_ok() {
            self.core.registers.mark_clean(regno);
        }
        result
    }

    /// Enable the debug module on the target and detect which features
    /// are supported.
    pub fn enter_debug_mode(&mut self) -> Result<(), RiscvError> {
        tracing::debug!("Building RISC-V interface");
        self.dtm.init()?;

        // Reset error bits from previous connections
        self.dtm.clear_error_state()?;

        // enable the debug module
        let mut control = Dmcontrol(0);
        control.set_dmactive(true);
        self.schedule_write_dm_register(control)?;

        // read the  version of the debug module
        let status: Dmstatus = self.read_dm_register()?;

        self.state.invalidate_progbuf_cache();
        self.core.registers.discard();
        self.state.memory_access_config.reset();
        self.state.debug_version = DebugModuleVersion::from(status.version() as u8);
        self.state.is_halted = status.allhalted();

        if !self.state.debug_version.is_implemented() {
            return Err(RiscvError::UnsupportedDebugModuleVersion(
                self.state.debug_version,
            ));
        }

        self.state.implicit_ebreak = status.impebreak();

        // check if the configuration string pointer is valid, and retrieve it, if valid
        self.state.confstrptr = if status.confstrptrvalid() {
            let confstrptr_0: Confstrptr0 = self.read_dm_register()?;
            let confstrptr_1: Confstrptr1 = self.read_dm_register()?;
            let confstrptr_2: Confstrptr2 = self.read_dm_register()?;
            let confstrptr_3: Confstrptr3 = self.read_dm_register()?;
            let confstrptr = (u32::from(confstrptr_0) as u128)
                | ((u32::from(confstrptr_1) as u128) << 32)
                | ((u32::from(confstrptr_2) as u128) << 64)
                | ((u32::from(confstrptr_3) as u128) << 96);
            Some(confstrptr)
        } else {
            None
        };

        tracing::debug!("dmstatus: {:?}", status);

        // Select all harts to determine the width
        // of the hartsel register.
        let mut control = Dmcontrol(0);
        control.set_dmactive(true);
        control.set_hartsel(0xffff_ffff);

        self.schedule_write_dm_register(control)?;

        let control = self.read_dm_register::<Dmcontrol>()?;

        self.state.hartsellen = control.hartsel().count_ones() as u8;

        tracing::debug!("HARTSELLEN: {}", self.state.hartsellen);

        // Determine number of harts

        let max_hart_index = 2u32.pow(self.state.hartsellen as u32);

        // Hart 0 exists on every chip
        let mut num_harts = 1;
        self.state.enabled_harts.clear();
        self.state.enabled_harts.insert(0);

        // Spec 1.0: stickyunavail means allunavail/anyunavail stay set until
        // the debugger writes ackunavail=1. Check once and apply throughout.
        self.state.sticky_unavail = status.stickyunavail();

        // The search ends at the first hart that reports `anynonexistent`.
        if self.reports_nonexistent_harts(max_hart_index)? {
            for hart_index in 1..max_hart_index {
                let mut control = Dmcontrol(0);
                control.set_dmactive(true);
                control.set_hartsel(hart_index);
                // Clear any sticky unavail state so we read fresh availability.
                if self.state.sticky_unavail {
                    control.set_ackunavail(true);
                }

                self.schedule_write_dm_register(control)?;

                // Check if the current hart exists
                let status: Dmstatus = self.read_dm_register()?;

                if status.anynonexistent() {
                    break;
                }

                if !status.allunavail() {
                    self.state.enabled_harts.insert(num_harts);
                }

                num_harts += 1;
            }
        }

        tracing::debug!("Number of harts: {}", num_harts);

        self.state.num_harts = num_harts;

        // Select hart 0 again - assuming all harts are same in regards of discovered features.
        // For spec 1.0 DMs, set the keepalive hint to discourage the hart from
        // entering a low-power state while we are attached.
        let mut control = Dmcontrol(0);
        control.set_dmactive(true);
        control.set_hartsel(0);
        if self.state.debug_version == DebugModuleVersion::Version1_0 {
            control.set_setkeepalive(true);
        }

        self.schedule_write_dm_register(control)?;
        self.state.last_selected_hart = 0;

        // determine size of the program buffer, and number of data
        // registers for abstract commands
        let abstractcs: Abstractcs = self.read_dm_register()?;

        self.state.progbuf_size = abstractcs.progbufsize() as u8;
        self.state.memory_access_config.has_program_buffer = self.state.progbuf_size != 0;
        tracing::debug!("Program buffer size: {}", self.state.progbuf_size);

        self.state.data_register_count = abstractcs.datacount() as u8;
        tracing::debug!(
            "Number of data registers: {}",
            self.state.data_register_count
        );

        // determine more information about hart
        let hartinfo: Hartinfo = self.read_dm_register()?;

        self.state.nscratch = hartinfo.nscratch() as u8;
        tracing::debug!("Number of dscratch registers: {}", self.state.nscratch);

        // determine if autoexec works
        let mut abstractauto = Abstractauto(0);
        abstractauto.set_autoexecprogbuf(2u32.pow(self.state.progbuf_size as u32) - 1);
        abstractauto.set_autoexecdata(2u32.pow(self.state.data_register_count as u32) - 1);

        self.schedule_write_dm_register(abstractauto)?;

        let abstractauto_readback: Abstractauto = self.read_dm_register()?;

        self.state.supports_autoexec = abstractauto_readback == abstractauto;
        tracing::debug!("Support for autoexec: {}", self.state.supports_autoexec);

        // clear abstractauto
        abstractauto = Abstractauto(0);
        self.schedule_write_dm_register(abstractauto)?;

        // determine support system bus access
        let sbcs = self.read_dm_register::<Sbcs>()?;

        // Only version 1 is supported, this means that
        // the system bus access conforms to the debug
        // specification 13.2.
        if sbcs.sbversion() == 1 {
            // When possible, we use system bus access for memory access

            if sbcs.sbaccess8() {
                self.state
                    .memory_access_config
                    .set_default_method(RiscvBusAccess::A8, MemoryAccessMethod::SystemBus);
            }

            if sbcs.sbaccess16() {
                self.state
                    .memory_access_config
                    .set_default_method(RiscvBusAccess::A16, MemoryAccessMethod::SystemBus);
            }

            if sbcs.sbaccess32() {
                self.state
                    .memory_access_config
                    .set_default_method(RiscvBusAccess::A32, MemoryAccessMethod::SystemBus);
            }

            if sbcs.sbaccess64() {
                self.state
                    .memory_access_config
                    .set_default_method(RiscvBusAccess::A64, MemoryAccessMethod::SystemBus);
            }

            if sbcs.sbaccess128() {
                self.state
                    .memory_access_config
                    .set_default_method(RiscvBusAccess::A128, MemoryAccessMethod::SystemBus);
            }
        } else {
            tracing::debug!(
                "System bus interface version {} is not supported.",
                sbcs.sbversion()
            );
        }

        Ok(())
    }

    /// Returns whether the search for harts can rely on `dmstatus.anynonexistent`.
    ///
    /// A `hartsel` field of up to 10 bits (`hartsello` only) can have a hart at every index, as
    /// the two harts of the ESP32-P4 behind a 1-bit field do, so the search trusts
    /// `anynonexistent` there, as the debug specification requires. A debug module without it
    /// is then counted as 2^HARTSELLEN harts, at most 1024. Behind a wider field, a hart at the
    /// highest index means that the debug module does not implement `anynonexistent`: the
    /// CH32V103 has a 20-bit field and one hart.
    fn reports_nonexistent_harts(&mut self, max_hart_index: u32) -> Result<bool, RiscvError> {
        if self.state.hartsellen <= 10 {
            return Ok(true);
        }

        let mut control = Dmcontrol(0);
        control.set_dmactive(true);
        control.set_hartsel(max_hart_index - 1);
        self.schedule_write_dm_register(control)?;

        let status: Dmstatus = self.read_dm_register()?;
        Ok(status.anynonexistent())
    }

    /// Disable debugging on the target.
    ///
    /// Always attempts to deassert `dmcontrol.dmactive` even when earlier
    /// cleanup steps (e.g. clearing software-breakpoint enable in DCSR)
    /// fail.  Without this, a stuck DM (dmistat=3) caused by an abrupt
    /// disconnect leaves the debug module active with no way to recover
    /// short of a full power cycle.
    pub fn disable_debug_module(&mut self) -> Result<(), RiscvError> {
        // Best-effort: try to clear ebreak bits in DCSR, but do not let
        // failure prevent us from deactivating the debug module below.
        if let Err(e) = self.debug_on_sw_breakpoint(false) {
            tracing::warn!(
                "disable_debug_module: could not clear sw-breakpoint state: {:?}",
                e
            );
        }

        // The hart can run once the debug module is off.
        if let Err(e) = self.write_back_gprs() {
            tracing::warn!("disable_debug_module: could not restore registers: {e:?}");
        }

        // Clear any sticky DMI errors (dmistat=3) that may have accumulated
        // from timed-out operations, so the final dmactive=0 write can
        // actually reach the debug module.
        if let Err(e) = self.dtm.clear_error_state() {
            tracing::warn!(
                "disable_debug_module: could not clear DMI error state: {:?}",
                e
            );
        }

        let mut control = Dmcontrol(0);
        control.set_dmactive(false);
        self.write_dm_register(control)?;

        Ok(())
    }

    /// Halt all harts on the target.
    pub fn halt(&mut self, timeout: Duration) -> Result<(), RiscvError> {
        self.forget_gprs_if_running()?;

        // Fast path.
        // Try to do the halt, in a single step.
        let mut dmcontrol = self.state.current_dmcontrol;
        tracing::debug!(
            "Before requesting halt, the Dmcontrol register value was: {:?}",
            dmcontrol
        );

        dmcontrol.set_dmactive(true);
        dmcontrol.set_haltreq(true);

        self.schedule_write_dm_register(dmcontrol)?;

        let result_status_idx = self.schedule_read_dm_register::<Dmstatus>()?;

        // clear the halt request
        dmcontrol.set_haltreq(false);
        self.write_dm_register(dmcontrol)?;

        let result_status = Dmstatus(self.dtm.read_deferred_result(result_status_idx)?.into_u32());

        if !result_status.allhalted() {
            // Not every core has halted in time. Let's do things slowly.

            // set the halt request again
            dmcontrol.set_haltreq(true);
            self.write_dm_register(dmcontrol)?;

            // Wait until halted state is active again.
            self.wait_for_core_halted(timeout)?;

            // clear the halt request
            dmcontrol.set_haltreq(false);
            self.write_dm_register(dmcontrol)?;
        }

        // Both paths above guarantee the core is halted here.
        self.state.is_halted = true;

        if !self
            .state
            .sw_breakpoint_debug_enabled
            .contains(&self.state.last_selected_hart)
        {
            self.debug_on_sw_breakpoint(true)?;
        }

        Ok(())
    }

    /// Halts the core and returns `true` if the core was running before the halt.
    pub(crate) fn halt_with_previous(&mut self, timeout: Duration) -> Result<bool, RiscvError> {
        let was_running = if self.state.is_halted {
            // Core is already halted, we don't need to do anything.
            false
        } else {
            // If we have not halted the core, it may still be halted on a breakpoint, for example.
            // Let's check status.
            let status_idx = self.schedule_read_dm_register::<Dmstatus>()?;
            self.halt(timeout)?;
            let before_status = Dmstatus(self.dtm.read_deferred_result(status_idx)?.into_u32());

            !before_status.allhalted()
        };

        Ok(was_running)
    }

    pub(crate) fn core_info(&mut self) -> Result<CoreInformation, RiscvError> {
        Ok(CoreInformation {
            pc: self.read_csr(super::registers::PC.id().0)?,
        })
    }

    /// Return whether or not the core is halted.
    pub fn core_halted(&mut self) -> Result<bool, RiscvError> {
        if !self.state.is_halted {
            // This comes first, because the hart can halt between the two reads.
            self.forget_gprs_if_running()?;
            let dmstatus: Dmstatus = self.read_dm_register()?;

            tracing::trace!("{:?}", dmstatus);

            self.state.is_halted = dmstatus.allhalted();
        }

        Ok(self.state.is_halted)
    }

    pub(crate) fn wait_for_core_halted(&mut self, timeout: Duration) -> Result<(), RiscvError> {
        // Wait until halted state is active again.
        let start = Instant::now();

        while !self.core_halted()? {
            if start.elapsed() >= timeout {
                return Err(RiscvError::Timeout);
            }
            // Wait a bit before polling again.
            std::thread::sleep(Duration::from_millis(1));
        }

        Ok(())
    }

    // DCSR register number and privilege-level constants, shared across
    // halted_access setup and restore paths.
    const DCSR_REGNO: u16 = 0x7b0;
    const PRV_MASK: u32 = 0x3;
    const PRV_M: u32 = 0x3;
    /// Bit 15: ebreakm -- when set, `ebreak` in M-mode enters debug mode
    /// rather than taking a normal M-mode exception.  Without this bit the
    /// implicit `ebreak` at the end of the program buffer would exit debug
    /// mode and set cmderr=4 (halt/resume).
    const EBREAKM: u32 = 1 << 15;

    /// Executes an operation while the core is halted.
    pub fn halted_access<R>(
        &mut self,
        op: impl FnOnce(&mut Self) -> Result<R, RiscvError>,
    ) -> Result<R, RiscvError> {
        let was_running = self.halt_with_previous(Duration::from_millis(100))?;

        // If requested, force the program buffer privilege level to machine mode
        // so that memory accesses bypass the MMU and use physical addresses.
        //
        // `dcsr.prv` is a hardware-written field: the CPU sets it to the
        // privilege level at which it halted.  When Linux halts in supervisor
        // mode (dcsr.prv = S), virtual memory is active in the program buffer,
        // and on-chip SRAMs at their physical addresses (ILM 0x80000000, DLM
        // 0x90000000) may not be mapped or may be write-protected in the
        // supervisor page table.  Forcing prv = M gives direct physical access.
        //
        // IMPORTANT: we first try abstract register commands.  If they return
        // NotSupported (e.g. FU740 DM has no abstract CSR support), fall back
        // to an *inline* program-buffer CSR read that does NOT call
        // halted_access (avoiding infinite recursion).  The inline approach
        // saves/restores s0 via abstract GPR commands (which the DM does
        // support) and uses csrr/csrw instructions in the program buffer.
        let saved_prv: Option<u32> = if self.state.force_machine_mode_progbuf {
            // Try abstract command first, then progbuf fallback.
            match self.read_dcsr_inline() {
                Ok(dcsr) => {
                    let prv = dcsr & Self::PRV_MASK;
                    let need_prv = prv != Self::PRV_M;
                    let need_ebreakm = (dcsr & Self::EBREAKM) == 0;
                    if need_prv || need_ebreakm {
                        let dcsr_new =
                            (dcsr & !Self::PRV_MASK & !Self::EBREAKM) | Self::PRV_M | Self::EBREAKM;
                        tracing::trace!(
                            "halted_access: updating DCSR {:#010x} -> {:#010x}",
                            dcsr,
                            dcsr_new,
                        );
                        if let Err(e) = self.write_dcsr_inline(dcsr_new) {
                            tracing::warn!("halted_access: could not update DCSR: {:?}", e);
                            // Write failed -- do not record prv so the restore
                            // path is skipped and op() errors are not masked.
                            None
                        } else {
                            Some(prv)
                        }
                    } else {
                        Some(prv)
                    }
                }
                Err(e) => {
                    tracing::warn!("halted_access: could not read DCSR: {:?}", e);
                    None
                }
            }
        } else {
            None
        };

        let result = op(self);

        if let Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::HaltResume)) = result {
            // The hart can have left debug mode on its own. Ask it before the next access.
            self.state.is_halted = false;
        }

        // Restore the original dcsr.prv when it was not already M-mode.
        // Note: ebreakm is intentionally left set -- it must remain enabled
        // for progbuf-based debug access to work on targets like FU740.
        if let Some(prv) = saved_prv
            && prv != Self::PRV_M
        {
            match self.read_dcsr_inline() {
                Ok(dcsr) => {
                    let new_dcsr = (dcsr & !Self::PRV_MASK) | prv;
                    let _ = self.write_dcsr_inline(new_dcsr);
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to restore dcsr.prv after halted_access: {e}. \
                         Core may resume with incorrect privilege level."
                    );
                }
            }
        }

        if was_running {
            self.resume_core()?;
        }

        result
    }

    /// Read DCSR without recursing into `halted_access`.
    ///
    /// Tries abstract CSR command first.  If that returns `NotSupported`
    /// (e.g. FU740 DM), falls back to an inline program-buffer `csrr`
    /// that saves/restores s0 via abstract GPR commands.
    ///
    /// Uses the correct aarsize for the target's XLEN so that strict DM
    /// implementations do not reject the access.
    fn read_dcsr_inline(&mut self) -> Result<u32, RiscvError> {
        match self.abstract_cmd_csr_read(Self::DCSR_REGNO) {
            Ok(v) => return Ok(v),
            Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {}
            Err(e) => return Err(e),
        }

        let csrr_cmd = assembly::csrr(8, Self::DCSR_REGNO);
        self.schedule_setup_program_buffer(&[csrr_cmd])?;

        let postexec_cmd = self.postexec_command();

        self.save_gpr(registers::S0)?;
        self.execute_abstract_command(postexec_cmd.0)?;
        self.read_register_xlen(registers::S0).map(|v| v as u32)
    }

    /// Write DCSR without recursing into `halted_access`.
    ///
    /// Same strategy as [`Self::read_dcsr_inline`]: abstract first, then
    /// inline progbuf.
    fn write_dcsr_inline(&mut self, value: u32) -> Result<(), RiscvError> {
        match self.abstract_cmd_csr_write(Self::DCSR_REGNO, value) {
            Ok(()) => return Ok(()),
            Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {}
            Err(e) => return Err(e),
        }

        let csrw_cmd = assembly::csrw(Self::DCSR_REGNO, 8);
        self.schedule_setup_program_buffer(&[csrw_cmd])?;

        let postexec_cmd = self.postexec_command();

        self.save_gpr(registers::S0)?;
        self.write_register_xlen(registers::S0, value as u64)?;
        self.execute_abstract_command(postexec_cmd.0)
    }

    /// Read a CSR register, returning its value as a `u64`.
    ///
    /// Dispatches to a 32- or 64-bit abstract command based on the XLEN mode.  Falls back to the
    /// program buffer if abstract commands are not supported.  On RV32 the result is zero-extended
    /// to `u64`; callers that need a `u32` should truncate with `as u32`.
    pub(super) fn read_csr(&mut self, address: u16) -> Result<u64, RiscvError> {
        // We need to use the "Access Register Command", which has cmdtype 0
        // write needs to be clear, transfer has to be set
        tracing::debug!("Reading CSR {:#x}", address);
        if let Some(value) = self.saved_gpr(RegisterId(address), self.state.xlen_64)? {
            return Ok(value);
        }

        // Always try to read register with abstract command, fallback to
        // program buffer if not supported.
        let result = if self.state.xlen_64 {
            self.abstract_cmd_register_read_64(address)
        } else {
            self.abstract_cmd_register_read(address).map(u64::from)
        };

        match result {
            Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {
                tracing::debug!(
                    "Could not read CSR {:#x} with abstract command, falling back to program buffer",
                    address
                );
                self.read_csr_progbuf(address)
            }
            other => other,
        }
    }

    /// Write a CSR register.
    ///
    /// Dispatches to a 32- or 64-bit abstract command based on the XLEN mode.  Falls back to the
    /// program buffer if abstract commands are not supported.
    pub fn write_csr(&mut self, address: u16, value: u64) -> Result<(), RiscvError> {
        tracing::debug!("Writing CSR {:#x}", address);
        let result = if self.state.xlen_64 {
            self.abstract_cmd_register_write_64(address, value)
        } else {
            self.abstract_cmd_register_write(address, value as u32)
        };
        let result = match result {
            Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {
                tracing::debug!(
                    "Could not write CSR {:#x} with abstract command, falling back to program buffer",
                    address
                );
                self.write_csr_progbuf(address, value)
            }
            other => other,
        };
        if result.is_ok() {
            // The hart holds the value for the program again.
            self.core.registers.discard_register(RegisterId(address));
        }
        result
    }

    /// Read a 64-bit general-purpose or CSR register using an abstract command with aarsize=A64.
    ///
    /// On success, returns the 64-bit value assembled from `data1` (high) and `data0` (low).
    pub(super) fn abstract_cmd_register_read_64(
        &mut self,
        regno: impl Into<RegisterId>,
    ) -> Result<u64, RiscvError> {
        let regno = regno.into();
        let access = RegisterAccess {
            regno,
            width: RiscvBusAccess::A64,
            direction: CoreRegisterAbstractCmdSupport::READ,
        };
        self.keep_on_exception(access, |core| core.do_abstract_cmd_register_read_64(regno))
    }

    fn do_abstract_cmd_register_read_64(
        &mut self,
        regno: impl Into<RegisterId>,
    ) -> Result<u64, RiscvError> {
        let regno = regno.into();

        if !self.check_abstract_cmd_register_support(
            regno,
            RiscvBusAccess::A64,
            CoreRegisterAbstractCmdSupport::READ,
        ) {
            return Err(RiscvError::AbstractCommand(
                AbstractCommandErrorKind::NotSupported,
            ));
        }

        let mut command = AccessRegisterCommand(0);
        command.set_cmd_type(0);
        command.set_transfer(true);
        command.set_aarsize(RiscvBusAccess::A64);
        command.set_regno(regno.0 as u32);

        match self.execute_abstract_command(command.0) {
            Ok(_) => (),
            err @ Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {
                self.set_abstract_cmd_register_unsupported(
                    regno,
                    RiscvBusAccess::A64,
                    CoreRegisterAbstractCmdSupport::READ,
                );
                err?;
            }
            Err(e) => return Err(e),
        }

        let data0: Data0 = self.read_dm_register()?;
        let data1: Data1 = self.read_dm_register()?;
        let low: u32 = data0.into();
        let high: u32 = data1.into();

        Ok(((high as u64) << 32) | (low as u64))
    }

    /// Write a 64-bit general-purpose or CSR register using an abstract command with aarsize=A64.
    pub(super) fn abstract_cmd_register_write_64(
        &mut self,
        regno: impl Into<RegisterId>,
        value: u64,
    ) -> Result<(), RiscvError> {
        let regno = regno.into();
        let access = RegisterAccess {
            regno,
            width: RiscvBusAccess::A64,
            direction: CoreRegisterAbstractCmdSupport::WRITE,
        };
        self.keep_on_exception(access, |core| {
            core.do_abstract_cmd_register_write_64(regno, value)
        })
    }

    fn do_abstract_cmd_register_write_64(
        &mut self,
        regno: impl Into<RegisterId>,
        value: u64,
    ) -> Result<(), RiscvError> {
        let regno = regno.into();

        if !self.check_abstract_cmd_register_support(
            regno,
            RiscvBusAccess::A64,
            CoreRegisterAbstractCmdSupport::WRITE,
        ) {
            return Err(RiscvError::AbstractCommand(
                AbstractCommandErrorKind::NotSupported,
            ));
        }

        let low = (value & 0xffff_ffff) as u32;
        let high = (value >> 32) as u32;

        // Write data1 (high) then data0 (low); side-effects triggered by data0 write.
        self.schedule_write_dm_register(Data1(high))?;
        self.schedule_write_dm_register(Data0(low))?;

        let mut command = AccessRegisterCommand(0);
        command.set_cmd_type(0);
        command.set_transfer(true);
        command.set_write(true);
        command.set_aarsize(RiscvBusAccess::A64);
        command.set_regno(regno.0 as u32);

        match self.execute_abstract_command(command.0) {
            Ok(()) => Ok(()),
            err @ Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {
                self.set_abstract_cmd_register_unsupported(
                    regno,
                    RiscvBusAccess::A64,
                    CoreRegisterAbstractCmdSupport::WRITE,
                );
                err
            }
            Err(e) => Err(e),
        }
    }

    fn abstract_cmd_csr_read(&mut self, csr: u16) -> Result<u32, RiscvError> {
        if self.state.xlen_64 {
            self.abstract_cmd_register_read_64(csr).map(|v| v as u32)
        } else {
            self.abstract_cmd_register_read(csr)
        }
    }

    fn abstract_cmd_csr_write(&mut self, csr: u16, value: u32) -> Result<(), RiscvError> {
        if self.state.xlen_64 {
            self.abstract_cmd_register_write_64(csr, value as u64)
        } else {
            self.abstract_cmd_register_write(csr, value)
        }
    }

    /// Read a register with an abstract command of the target's XLEN width.
    fn read_register_xlen(&mut self, regno: impl Into<RegisterId>) -> Result<u64, RiscvError> {
        let regno = regno.into();

        if self.state.xlen_64 {
            self.abstract_cmd_register_read_64(regno)
        } else {
            self.abstract_cmd_register_read(regno).map(u64::from)
        }
    }

    /// Write a register with an abstract command of the target's XLEN width.
    ///
    /// On RV64 a narrow (A32) abstract write sign-extends the value, turning an address
    /// with bit 31 set (e.g. 0x8000_0000) into a large negative 64-bit value.
    fn write_register_xlen(
        &mut self,
        regno: impl Into<RegisterId>,
        value: u64,
    ) -> Result<(), RiscvError> {
        let regno = regno.into();

        if self.state.xlen_64 {
            self.abstract_cmd_register_write_64(regno, value)
        } else {
            self.abstract_cmd_register_write(regno, value as u32)
        }
    }

    /// Run `op`, the abstract command for `access`, and keep A0 and S0 if it takes an
    /// exception.
    ///
    /// The exception handler in the debug ROM of PULP riscv-dbg before commit 4897a1b overwrites
    /// the hart's saved A0 with the debug module's base address. An abstract write that takes an
    /// exception also leaves the written value in S0. Accesses that may take an exception test the
    /// debug module for this until one test completes. On a debug module that passes the test,
    /// `op` runs alone.
    ///
    /// `op` also runs alone when the access cannot take an exception, because each saved register
    /// costs an abstract command.
    fn keep_on_exception<R>(
        &mut self,
        access: RegisterAccess,
        op: impl FnOnce(&mut Self) -> Result<R, RiscvError>,
    ) -> Result<R, RiscvError> {
        if !self.state.may_overwrite_registers(access) {
            return op(self);
        }

        // The hart must not run between the test, the save, `op` and the restore.
        if !self.state.is_halted {
            return self.halted_access(|core| core.keep_on_exception(access, op));
        }

        let test = match self.state.exception_test {
            Some(test) => test,
            None => self.detect_exception_overwrites_a0()?,
        };
        let ExceptionTest::OverwritesA0 { gpr_64 } = test else {
            return op(self);
        };

        for register in access.overwritten_registers() {
            self.save_gpr_with_width(register, gpr_64)?;
        }
        let result = op(self);
        if result.is_ok() && access.stays_accessible() {
            let hart = self.state.last_selected_hart;
            self.state.exception_free_accesses.insert((hart, access));
        }
        result
    }

    /// Test whether an exception in an abstract command overwrites the hart's A0.
    ///
    /// For each of [`A0_TEST_PATTERNS`], the test writes the pattern to A0, reads
    /// [`UNALLOCATED_DEBUG_CSR`], and reads A0 back. The test restores A0 at the end. The hart
    /// must be halted.
    ///
    /// Only a test that completes goes into the cache. A test that fails after it read A0 counts as
    /// an overwrite for this access, and the next access tests again. A failed read of A0 is an
    /// error.
    fn detect_exception_overwrites_a0(&mut self) -> Result<ExceptionTest, RiscvError> {
        let (saved, gpr_64) = self.read_a0_and_gpr_width()?;
        let result = A0_TEST_PATTERNS
            .iter()
            .try_fold(false, |overwritten, &pattern| {
                Ok::<_, RiscvError>(overwritten | self.exception_changes_a0(pattern, gpr_64)?)
            });
        if let Err(error) = self.write_gpr(registers::A0, saved, gpr_64) {
            tracing::warn!(
                "Failed to restore A0 to {saved:#x} after the exception test, so it may hold a test value: {error}"
            );
        }
        let overwrites = match result {
            Ok(overwrites) => overwrites,
            Err(error) => {
                tracing::warn!(
                    "Could not test whether an exception overwrites A0, assuming it does: {error}"
                );
                return Ok(ExceptionTest::OverwritesA0 { gpr_64 });
            }
        };
        tracing::debug!("An exception in an abstract command overwrites A0: {overwrites}");
        let test = if overwrites {
            ExceptionTest::OverwritesA0 { gpr_64 }
        } else {
            ExceptionTest::KeepsA0
        };
        self.state.exception_test = Some(test);
        Ok(test)
    }

    /// Read A0 at the width of the hart's GPRs, and tell whether that width is 64 bits.
    ///
    /// The test can run before the XLEN is known, for example in a vendor `on_connect` sequence.
    /// A 32-bit read of a GPR is always legal, so it comes first. An RV32 hart rejects the 64-bit
    /// read that follows, as in [`Self::read_misa`]. That rejection can be an exception that
    /// overwrites A0. The test restores A0 from the 32-bit read at the end. A busy debug module is
    /// an error.
    fn read_a0_and_gpr_width(&mut self) -> Result<(u64, bool), RiscvError> {
        let a0 = self.do_abstract_cmd_register_read(registers::A0)?;
        match self.do_abstract_cmd_register_read_64(registers::A0) {
            Ok(a0) => Ok((a0, true)),
            Err(error @ RiscvError::AbstractCommand(AbstractCommandErrorKind::Busy)) => Err(error),
            Err(RiscvError::AbstractCommand(_)) => Ok((a0.into(), false)),
            Err(error) => Err(error),
        }
    }

    /// Write `pattern` to A0, read [`UNALLOCATED_DEBUG_CSR`], and tell whether A0 changed.
    ///
    /// A0 is read back only after an exception. A busy debug module and a hart in the wrong state
    /// are errors. Neither says anything about the exception handler. Any other answer of the
    /// debug module counts as no change.
    fn exception_changes_a0(&mut self, pattern: u64, gpr_64: bool) -> Result<bool, RiscvError> {
        self.write_gpr(registers::A0, pattern, gpr_64)?;

        let read = if gpr_64 {
            self.do_abstract_cmd_register_read_64(UNALLOCATED_DEBUG_CSR)
        } else {
            self.do_abstract_cmd_register_read(UNALLOCATED_DEBUG_CSR)
                .map(u64::from)
        };
        match read {
            Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::Exception)) => {}
            Err(
                error @ RiscvError::AbstractCommand(
                    AbstractCommandErrorKind::Busy | AbstractCommandErrorKind::HaltResume,
                ),
            ) => return Err(error),
            Ok(_) | Err(RiscvError::AbstractCommand(_)) => return Ok(false),
            Err(error) => return Err(error),
        }

        let a0 = self.read_gpr(registers::A0, gpr_64)?;
        tracing::debug!("A0 after an exception: {a0:#x}, written {pattern:#x}");
        Ok(a0 != pattern)
    }

    /// Read a GPR with a 64-bit abstract command if `gpr_64` is set, else with a 32-bit one.
    fn read_gpr(&mut self, regno: impl Into<RegisterId>, gpr_64: bool) -> Result<u64, RiscvError> {
        if gpr_64 {
            self.do_abstract_cmd_register_read_64(regno)
        } else {
            self.do_abstract_cmd_register_read(regno).map(u64::from)
        }
    }

    /// Write a GPR with a 64-bit abstract command if `gpr_64` is set, else with a 32-bit one.
    fn write_gpr(
        &mut self,
        regno: impl Into<RegisterId>,
        value: u64,
        gpr_64: bool,
    ) -> Result<(), RiscvError> {
        if gpr_64 {
            self.do_abstract_cmd_register_write_64(regno, value)
        } else {
            self.do_abstract_cmd_register_write(regno, value as u32)
        }
    }

    /// Write an address into S0 and schedule a progbuf execution.
    ///
    /// On RV64 the abstract command used for the write cannot set `postexec` at
    /// the same time as a 64-bit register transfer (the DM would interpret it as
    /// two separate operations).  Instead we write S0 via a plain register write
    /// first, then issue a separate execute-only abstract command.
    ///
    /// On RV32 the write and execute are combined in a single `transfer=true,
    /// postexec=true` A32 command, matching the existing behaviour.
    fn schedule_write_address_to_s0_and_exec(&mut self, address: u64) -> Result<(), RiscvError> {
        if self.state.xlen_64 {
            self.abstract_cmd_register_write_64(registers::S0, address)?;
            let mut command = AccessRegisterCommand(0);
            command.set_cmd_type(0);
            command.set_transfer(false);
            command.set_postexec(true);
            command.set_regno(registers::S0.id.0 as u32);
            self.schedule_write_dm_register(command)
        } else {
            // Another core can have selected its own hart in the same debug module.
            self.schedule_clear_dmcontrol_requests()?;
            // Clear old errors before the DATA0 write: if the debug module rejects that write, the
            // new error must stop the command.
            self.schedule_clear_abstract_command_error()?;
            self.schedule_write_dm_register(Data0(address as u32))?;
            let mut command = AccessRegisterCommand(0);
            command.set_cmd_type(0);
            command.set_transfer(true);
            command.set_write(true);
            command.set_aarsize(RiscvBusAccess::A32);
            command.set_postexec(true);
            command.set_regno(registers::S0.id.0 as u32);
            self.schedule_write_dm_register(command)
        }
    }

    /// Mark this interface as operating in RV64 mode.
    ///
    /// In RV64 mode, memory access methods accept 64-bit addresses without
    /// the `valid_32bit_address` restriction.
    pub(crate) fn set_xlen_64(&mut self, is_64: bool) {
        self.state.xlen_64 = is_64;
    }

    /// Enable machine-mode execution inside `halted_access`.
    ///
    /// When set, `halted_access` writes `dcsr.prv = M` after every internal
    /// halt so that program-buffer instructions use physical addresses
    /// regardless of the privilege level at which the hart was interrupted.
    pub(crate) fn set_force_machine_mode_progbuf(&mut self, force: bool) {
        self.state.force_machine_mode_progbuf = force;
    }

    /// Schedules a DM register read, flushes the queue and returns the result.
    pub fn read_dm_register<R: MemoryMappedRegister<u32>>(&mut self) -> Result<R, RiscvError> {
        tracing::debug!(
            "Reading DM register '{}' at {:#010x}",
            R::NAME,
            R::get_mmio_address()
        );

        let register_value = self.read_dm_register_untyped(R::get_mmio_address())?.into();

        tracing::debug!(
            "Read DM register '{}' at {:#010x} = {:x?}",
            R::NAME,
            R::get_mmio_address(),
            register_value
        );

        Ok(register_value)
    }

    /// Schedules a DM register read, flushes the queue and returns the untyped result.
    ///
    /// Use the [`Self::read_dm_register()`] function if possible.
    fn read_dm_register_untyped(&mut self, address: u64) -> Result<u32, RiscvError> {
        let read_idx = self.schedule_read_dm_register_untyped(address)?;
        let register_value = self.dtm.read_deferred_result(read_idx)?.into_u32();

        Ok(register_value)
    }

    /// Schedules a DM register write and flushes the queue.
    pub fn write_dm_register<R: MemoryMappedRegister<u32>>(
        &mut self,
        register: R,
    ) -> Result<(), RiscvError> {
        // write write command to dmi register

        tracing::debug!(
            "Write DM register '{}' at {:#010x} = {:x?}",
            R::NAME,
            R::get_mmio_address(),
            register
        );

        self.write_dm_register_untyped(R::get_mmio_address(), register.into())
    }

    /// Write to a DM register
    ///
    /// Use the [`Self::write_dm_register()`] function if possible.
    fn write_dm_register_untyped(&mut self, address: u64, value: u32) -> Result<(), RiscvError> {
        self.cache_write(address, value);
        self.dtm.write_with_timeout(address, value, RISCV_TIMEOUT)?;

        Ok(())
    }

    fn cache_write(&mut self, address: u64, value: u32) {
        if address == Dmcontrol::ADDRESS_OFFSET {
            self.state.current_dmcontrol = Dmcontrol(value);
            if !self.state.current_dmcontrol.dmactive() {
                // A later write-back would turn the debug module on again.
                self.core.registers.discard();
            }
        }
    }

    fn schedule_write_progbuf(&mut self, index: usize, value: u32) -> Result<(), RiscvError> {
        match index {
            0 => self.schedule_write_dm_register(Progbuf0(value)),
            1 => self.schedule_write_dm_register(Progbuf1(value)),
            2 => self.schedule_write_dm_register(Progbuf2(value)),
            3 => self.schedule_write_dm_register(Progbuf3(value)),
            4 => self.schedule_write_dm_register(Progbuf4(value)),
            5 => self.schedule_write_dm_register(Progbuf5(value)),
            6 => self.schedule_write_dm_register(Progbuf6(value)),
            7 => self.schedule_write_dm_register(Progbuf7(value)),
            8 => self.schedule_write_dm_register(Progbuf8(value)),
            9 => self.schedule_write_dm_register(Progbuf9(value)),
            10 => self.schedule_write_dm_register(Progbuf10(value)),
            11 => self.schedule_write_dm_register(Progbuf11(value)),
            12 => self.schedule_write_dm_register(Progbuf12(value)),
            13 => self.schedule_write_dm_register(Progbuf13(value)),
            14 => self.schedule_write_dm_register(Progbuf14(value)),
            15 => self.schedule_write_dm_register(Progbuf15(value)),
            e => Err(RiscvError::UnsupportedProgramBufferRegister(e)),
        }
    }

    pub(crate) fn schedule_setup_program_buffer(&mut self, data: &[u32]) -> Result<(), RiscvError> {
        let required_len = if self.state.implicit_ebreak {
            data.len()
        } else {
            data.len() + 1
        };

        if required_len > self.state.progbuf_size as usize {
            return Err(RiscvError::ProgramBufferTooSmall {
                required: required_len,
                actual: self.state.progbuf_size as usize,
            });
        }

        // The length is part of the comparison. A shorter program that is a prefix of the
        // cached one needs a new `ebreak`, or the target executes the remaining words.
        if self.state.progbuf_cache_len == data.len()
            && data == &self.state.progbuf_cache[..data.len()]
        {
            tracing::debug!("Program buffer is up-to-date, skipping write.");
            return Ok(());
        }

        for (index, word) in data.iter().enumerate() {
            self.schedule_write_progbuf(index, *word)?;
        }

        // Add manual ebreak if necessary.
        //
        // This is necessary when we either don't need the full program buffer,
        // or if there is no implicit ebreak after the last program buffer word.
        if !self.state.implicit_ebreak || data.len() < self.state.progbuf_size as usize {
            self.schedule_write_progbuf(data.len(), assembly::EBREAK)?;
        }

        // Update the cache
        self.state.progbuf_cache[..data.len()].copy_from_slice(data);
        self.state.progbuf_cache_len = data.len();

        Ok(())
    }

    /// Perform a single read from a memory location, using system bus access.
    fn perform_memory_read_sysbus<V: RiscvValue32>(
        &mut self,
        address: u64,
    ) -> Result<V, RiscvError> {
        let start = Instant::now();
        loop {
            let mut sbcs = Sbcs(0);

            // Reset the systembus busy error flag.
            sbcs.set_sbbusyerror(true);
            // `sberror` is sticky and blocks all accesses until it is cleared.
            sbcs.set_sberror(0b111);

            sbcs.set_sbaccess(V::WIDTH as u32);

            sbcs.set_sbreadonaddr(true);

            self.schedule_write_dm_register(sbcs)?;
            if self.state.xlen_64 {
                self.schedule_write_dm_register(Sbaddress1((address >> 32) as u32))?;
            }
            self.schedule_write_dm_register(Sbaddress0(address as u32))?;

            let mut results = vec![];
            self.schedule_read_large_dtm_register::<V, Sbdata>(&mut results)?;

            // Check that the read was successful
            let sbcs = self.read_dm_register::<Sbcs>()?;
            if sbcs.sberror() != 0 {
                break Err(RiscvError::SystemBusAccess);
            }
            if !sbcs.sbbusyerror() {
                break V::read_scheduled_result(self, &mut results.into_iter());
            }
            tracing::debug!("System bus was busy while reading, repeating operation");
            self.wait_for_sysbus_idle(sbcs, start)?;
        }
    }

    /// Perform multiple reads from consecutive memory locations
    /// using system bus access.
    /// Only reads up to a width of 32 bits are currently supported.
    fn perform_memory_read_multiple_sysbus<V: RiscvValue32>(
        &mut self,
        address: u64,
        data: &mut [V],
    ) -> Result<(), RiscvError> {
        let width = V::WIDTH.byte_width() as u64;

        // The number of words at the start of `data` that are correct.
        let mut done = 0;
        // The largest number of words in one access. A read that comes in while the bus is busy
        // makes the rest of the access fail, and the debug module does not tell which word
        // that was. A smaller access fails less often, and it repeats fewer words.
        let mut limit = data.len();
        let mut start = Instant::now();
        while done < data.len() {
            let end = data.len().min(done + limit);
            let remaining = &mut data[done..end];
            let address = address + done as u64 * width;

            let mut sbcs = Sbcs(0);

            // Reset the systembus busy error flag.
            sbcs.set_sbbusyerror(true);
            // `sberror` is sticky and blocks all accesses until it is cleared.
            sbcs.set_sberror(0b111);

            sbcs.set_sbaccess(V::WIDTH as u32);

            sbcs.set_sbreadonaddr(true);

            sbcs.set_sbreadondata(true);
            sbcs.set_sbautoincrement(true);

            self.schedule_write_dm_register(sbcs)?;

            if self.state.xlen_64 {
                self.schedule_write_dm_register(Sbaddress1((address >> 32) as u32))?;
            }
            self.schedule_write_dm_register(Sbaddress0(address as u32))?;

            let data_len = remaining.len();

            let mut read_results = Vec::with_capacity(data_len);
            for _ in remaining[..data_len - 1].iter() {
                self.schedule_read_large_dtm_register::<V, Sbdata>(&mut read_results)?;
            }

            self.schedule_write_dm_register(Sbcs(0))?;

            // Read last value
            self.schedule_read_large_dtm_register::<V, Sbdata>(&mut read_results)?;

            let sbcs = self.read_dm_register::<Sbcs>()?;

            let mut read_results_iter = read_results.into_iter();

            for out in remaining.iter_mut() {
                *out = V::read_scheduled_result(self, &mut read_results_iter)?;
            }

            // Check that the read was successful
            if sbcs.sberror() != 0 {
                return Err(RiscvError::SystemBusAccess);
            }
            if sbcs.sbbusyerror() {
                tracing::debug!("System bus was busy while reading {data_len} words, repeating");
                self.wait_for_sysbus_idle(sbcs, start)?;
                limit = (data_len / 2).max(1);
            } else {
                done = end;
                limit = limit.saturating_mul(2);
                start = Instant::now();
            }
        }

        Ok(())
    }

    /// Wait for the abstract command to complete, then report the error of the
    /// command.
    ///
    /// `cmderr` is sticky, so the report covers every command since the last time
    /// that `cmderr` got cleared.
    // TODO: this would be best executed on the probe. RiscvCommunicationInterface should be refactored to allow that.
    fn wait_for_abstract_idle(&mut self, timeout: Duration) -> Result<(), RiscvError> {
        let start = Instant::now();
        loop {
            let status: Abstractcs = self.read_dm_register()?;
            if !status.busy() {
                AbstractCommandErrorKind::parse(status)?;
                return Ok(());
            }
            if start.elapsed() > timeout {
                return Err(RiscvError::Timeout);
            }
        }
    }

    /// Clear the sticky `cmderr` field.
    fn clear_abstract_command_error(&mut self) -> Result<(), RiscvError> {
        let mut clear = Abstractcs(0);
        clear.set_cmderr(0x7);
        self.write_dm_register(clear)
    }

    /// Wait until the program that the debug module started has finished.
    ///
    /// A debug module accepts the command that starts the program buffer before the
    /// program has run, and it does not always report `cmderr` for an access that
    /// arrives while the program still runs. Such an access reads the value that a
    /// register held before the program wrote it. Every access that depends on a
    /// program therefore waits for the program buffer.
    fn wait_for_progbuf(&mut self) -> Result<(), RiscvError> {
        self.wait_for_abstract_idle(PROGBUF_TIMEOUT)
    }

    /// Wait for the program buffer between two accesses of a batch.
    ///
    /// The wait is a read of `abstractcs` in the batch. The debug module needs time for it,
    /// and the result tells if the program was still running. [`Self::check_progbuf_waits`]
    /// tests the results. If a program was too slow before, this function waits for the
    /// program immediately.
    fn schedule_progbuf_wait(
        &mut self,
        waits: &mut Vec<Handle<CommandResult>>,
    ) -> Result<(), RiscvError> {
        if self.state.progbuf_needs_wait {
            self.wait_for_progbuf()
        } else {
            waits.push(self.schedule_read_dm_register::<Abstractcs>()?);
            Ok(())
        }
    }

    /// Report `Busy` if a program was still running at a wait of the batch. The access that
    /// came after that wait is then not reliable.
    fn check_progbuf_waits(&mut self, waits: Vec<Handle<CommandResult>>) -> Result<(), RiscvError> {
        let mut busy = false;
        for wait in waits {
            busy |= Abstractcs(self.dtm.read_deferred_result(wait)?.into_u32()).busy();
        }
        if busy {
            self.state.progbuf_needs_wait = true;
            return Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::Busy));
        }

        Ok(())
    }

    /// Run an access that uses [`Self::schedule_progbuf_wait`]. Repeat the access with a
    /// wait for each program when the target is too slow for the batch.
    ///
    /// The access must be safe to repeat.
    fn batched_progbuf_access<T>(
        &mut self,
        mut access: impl FnMut(&mut Self) -> Result<T, RiscvError>,
    ) -> Result<T, RiscvError> {
        let waited = self.state.progbuf_needs_wait;
        match access(self) {
            Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::Busy))
                if !waited && self.state.progbuf_needs_wait =>
            {
                tracing::debug!("The program buffer was busy, waiting for each word");
                // The error of the last program has no meaning, because the access runs again.
                let _ = self.wait_for_abstract_idle(PROGBUF_TIMEOUT);
                self.write_dm_register(Abstractauto(0))?;
                self.clear_abstract_command_error()?;

                access(self)
            }
            result => result,
        }
    }

    /// Perform memory read from a single location using the program buffer.
    /// Only reads up to a width of 32 bits are currently supported.
    fn perform_memory_read_progbuf<V: RiscvValue32>(
        &mut self,
        address: u64,
    ) -> Result<V, RiscvError> {
        self.halted_access(|core| {
            // assemble
            //  lb s1, 0(s0)

            core.save_gpr(registers::S0)?;

            let lw_command = assembly::lw(0, 8, V::WIDTH as u8, 8);

            core.schedule_setup_program_buffer(&[lw_command])?;

            let value = core
                .schedule_write_address_to_s0_and_exec(address)
                .and_then(|()| core.wait_for_progbuf())
                .and_then(|()| core.abstract_cmd_register_read(registers::S0));

            Ok(V::from_register_value(value?))
        })
    }

    /// Prime the autoexec pipeline for a batch memory read.
    ///
    /// The program buffer must already contain:
    ///   `lw/ld s1, 0(s0); addi s0, s0, width`
    ///
    /// After this returns successfully:
    /// - DATA0 contains the value at `address` (data\[0\])
    /// - S1 contains the value at `address + width` (data\[1\])
    /// - S0 = `address + 2 * width`
    /// - `abstractauto` is enabled (DATA0 reads trigger the command)
    ///
    /// Follows OpenOCD's `read_memory_progbuf_inner_startup` pattern.
    fn autoexec_prime_pipeline(&mut self, address: u64) -> Result<(), RiscvError> {
        // Step 1: Write starting address into S0.
        self.write_register_xlen(registers::S0, address)?;

        // Step 2: "Read S1 + postexec" — the command autoexec will repeat.
        // Transfers S1 -> DATA0 (garbage, old value) then executes progbuf:
        //   s1 = M[s0], s0 += width
        let aarsize = if self.state.xlen_64 {
            RiscvBusAccess::A64
        } else {
            RiscvBusAccess::A32
        };
        let mut cmd = AccessRegisterCommand(0);
        cmd.set_cmd_type(0);
        cmd.set_transfer(true);
        cmd.set_write(false);
        cmd.set_aarsize(aarsize);
        cmd.set_postexec(true);
        cmd.set_regno((registers::S1).id.0 as u32);
        self.execute_abstract_command(cmd.0)?;

        // Step 3: Enable autoexec on DATA0 reads.
        let mut abstractauto = Abstractauto(0);
        abstractauto.set_autoexecdata(1);
        self.write_dm_register(abstractauto)?;

        // Step 4: Read DATA0 (discard garbage from old S1).
        // This triggers autoexec: transfer S1->DATA0 = M[addr], then progbuf:
        //   s1 = M[addr+width], s0 = addr+2*width
        let _: Data0 = self.read_dm_register()?;

        // Step 5: Wait for the autoexec-triggered command to complete.
        self.wait_for_abstract_idle(Duration::from_millis(100))?;

        Ok(())
    }

    fn read_multiple_autoexec<V: RiscvValue32>(
        &mut self,
        address: u64,
        data: &mut [V],
    ) -> Result<(), RiscvError> {
        let data_len = data.len();

        // Follows OpenOCD's read_memory_progbuf_inner pattern.
        //
        // Prime the pipeline.  After this returns:
        //   DATA0 = data[0], s1 = data[1], s0 = addr + 2*width
        //   abstractauto enabled (DATA0 reads fire the command)
        self.autoexec_prime_pipeline(address)?;

        // Pipeline accounting (N = data_len):
        //   After priming: DATA0 = data[0], s1 = data[1]
        //   Bulk loop: N-2 DATA0 reads yield data[0..N-2]
        //     Each read returns data[i] and triggers autoexec
        //     which advances the pipeline by one position.
        //   Teardown: read DATA0 -> data[N-2], read S1 -> data[N-1]
        let loop_count = data_len.saturating_sub(2);
        let chunk_size: usize = 256;
        let mut out_idx = 0;

        while out_idx < loop_count {
            let batch_end = core::cmp::min(out_idx + chunk_size, loop_count);
            let batch_len = batch_end - out_idx;

            let mut result_idxs = Vec::with_capacity(batch_len);
            let mut waits = Vec::with_capacity(batch_len);
            for _ in 0..batch_len {
                let idx = self.schedule_read_dm_register::<Data0>()?;
                result_idxs.push(idx);
                self.schedule_progbuf_wait(&mut waits)?;
            }
            self.check_progbuf_waits(waits)?;

            for (i, idx) in result_idxs.into_iter().enumerate() {
                let value = self.dtm.read_deferred_result(idx)?.into_u32();
                data[out_idx + i] = V::from_register_value(value);
            }

            match self.wait_for_abstract_idle(PROGBUF_TIMEOUT) {
                Ok(()) => {
                    out_idx = batch_end;
                }
                Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::Busy)) => {
                    self.clear_abstract_command_error()?;
                    self.write_dm_register(Abstractauto(0))?;

                    let current_addr = self.read_register_xlen(registers::S0)?;
                    let width = V::WIDTH.byte_width() as u64;
                    let progress = ((current_addr - address) / width) as usize;
                    let reliable = progress.saturating_sub(2);

                    tracing::warn!(
                        "Autoexec Busy during chunk [{}, {}). \
                         S0={:#x}, progress={}, reliable={}",
                        out_idx,
                        batch_end,
                        current_addr,
                        progress,
                        reliable,
                    );

                    if reliable <= out_idx {
                        return Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::Busy));
                    }

                    let new_addr = address + reliable as u64 * width;
                    self.autoexec_prime_pipeline(new_addr)?;
                    out_idx = reliable;
                }
                Err(e) => return Err(e),
            }
        }

        // Teardown: disable autoexec, read final two values.
        self.write_dm_register(Abstractauto(0))?;

        let penult: Data0 = self.read_dm_register()?;
        data[data_len - 2] = V::from_register_value(penult.0);

        let last_val = self.read_register_xlen(registers::S1)? as u32;
        data[data_len - 1] = V::from_register_value(last_val);

        Ok(())
    }

    fn read_multiple_no_autoexec<V: RiscvValue32>(
        &mut self,
        address: u64,
        data: &mut [V],
    ) -> Result<(), RiscvError> {
        let data_len = data.len();

        self.schedule_write_address_to_s0_and_exec(address)?;
        self.wait_for_progbuf()?;

        let aarsize = if self.state.xlen_64 {
            RiscvBusAccess::A64
        } else {
            RiscvBusAccess::A32
        };
        let mut result_idxs = Vec::with_capacity(data_len - 1);
        let mut waits = Vec::with_capacity(data_len - 1);
        for out_idx in 0..data_len - 1 {
            let mut command = AccessRegisterCommand(0);
            command.set_cmd_type(0);
            command.set_transfer(true);
            command.set_write(false);
            command.set_aarsize(aarsize);
            command.set_postexec(true);
            command.set_regno((registers::S1).id.0 as u32);

            self.schedule_write_dm_register(command)?;

            // The command writes DATA0 at its start, but it can start late.
            self.schedule_progbuf_wait(&mut waits)?;

            let value_idx = self.schedule_read_dm_register::<Data0>()?;
            result_idxs.push((out_idx, value_idx));
        }
        self.check_progbuf_waits(waits)?;

        let last_value = self.read_register_xlen(registers::S1)? as u32;
        data[data_len - 1] = V::from_register_value(last_value);

        for (out_idx, value_idx) in result_idxs {
            let value = self.dtm.read_deferred_result(value_idx)?.into_u32();
            data[out_idx] = V::from_register_value(value);
        }

        Ok(())
    }

    fn perform_memory_read_multiple_progbuf<V: RiscvValue32>(
        &mut self,
        address: u64,
        data: &mut [V],
    ) -> Result<(), RiscvError> {
        if data.is_empty() {
            return Ok(());
        }

        if data.len() == 1 {
            data[0] = self.perform_memory_read_progbuf(address)?;
            return Ok(());
        }

        self.halted_access(|core| {
            core.save_gpr(registers::S0)?;
            core.save_gpr(registers::S1)?;

            let lw_command: u32 = assembly::lw(0, 8, V::WIDTH as u8, 9);

            core.schedule_setup_program_buffer(&[
                lw_command,
                assembly::addi(8, 8, V::WIDTH.byte_width() as i16),
            ])?;

            let use_autoexec = core.state.supports_autoexec && data.len() >= 16;

            let read_result = core.batched_progbuf_access(|core| {
                if use_autoexec {
                    core.read_multiple_autoexec(address, data)
                } else {
                    core.read_multiple_no_autoexec(address, data)
                }
            });

            let _ = core.write_dm_register(Abstractauto(0));
            let _ = core.clear_abstract_command_error();
            core.state.invalidate_progbuf_cache();

            read_result
        })
    }

    /// [About DXLEN, aamsize, and Argument Width](https://github.com/riscv/riscv-debug-spec/issues/1148)
    fn check_abstract_cmd_memory_support<V: RiscvValue>(
        &self,
        rw: MemoryAbstractCmdSupport,
    ) -> Result<(), RiscvError> {
        let maximum_aamsize = if self.state.xlen_64 {
            RiscvBusAccess::A64
        } else {
            RiscvBusAccess::A32
        };

        if V::WIDTH > maximum_aamsize {
            return Err(RiscvError::AbstractCommand(
                AbstractCommandErrorKind::NotSupported,
            ));
        }

        // Using arg0 and arg1 consumes twice as much Abstract Data.
        if self.state.data_register_count < if self.state.xlen_64 { 4 } else { 2 } {
            return Err(RiscvError::AbstractCommand(
                AbstractCommandErrorKind::NotSupported,
            ));
        }

        if !self
            .state
            .memory_access_config
            .check_abstract_cmd_aamsize_support(V::WIDTH, rw)
        {
            return Err(RiscvError::AbstractCommand(
                AbstractCommandErrorKind::NotSupported,
            ));
        }

        Ok(())
    }

    fn schedule_write_abstract_cmd_arg1(&mut self, arg1: u64) -> Result<(), RiscvError> {
        if self.state.xlen_64 {
            self.schedule_write_dm_register(Data3((arg1 >> 32) as u32))?;
            self.schedule_write_dm_register(Data2(arg1 as u32))?;
        } else {
            if arg1 > u32::MAX as u64 {
                return Err(RiscvError::AbstractArgumentOutOfRange(arg1));
            }

            self.schedule_write_dm_register(Data1(arg1 as u32))?;
        }

        Ok(())
    }

    /// Perform a single read from a memory location, using abstract commands.
    fn perform_memory_read_abstract_cmd<V: RiscvValue>(
        &mut self,
        address: u64,
        aamvirtual: bool,
    ) -> Result<V, RiscvError> {
        self.check_abstract_cmd_memory_support::<V>(MemoryAbstractCmdSupport::READ)?;

        let mut command = AccessMemoryCommand(0);
        command.set_cmd_type(2);
        command.set_aamvirtual(aamvirtual);
        command.set_aamsize(V::WIDTH);

        if self.state.xlen_64 {
            self.schedule_write_abstract_cmd_arg1(address)?;
        } else {
            self.schedule_write_abstract_cmd_arg1((address as u32) as u64)?;
        }

        match self.execute_abstract_command(command.0) {
            Ok(_) => (),
            err @ Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {
                // Remember, that this aamsize is unsupported
                self.state
                    .memory_access_config
                    .set_abstract_cmd_aamsize_unsupported(V::WIDTH, MemoryAbstractCmdSupport::READ);
                err?;
            }
            Err(e) => return Err(e),
        }

        let mut results = vec![];
        self.schedule_read_large_dtm_register::<V, Arg0>(&mut results)?;

        V::read_scheduled_result(self, &mut results.into_iter())
    }

    /// Perform multiple reads from consecutive memory locations
    /// using abstract commands.
    ///
    /// `aampostincrement` is not currently supported.
    fn perform_memory_read_multiple_abstract_cmd<V: RiscvValue>(
        &mut self,
        address: u64,
        data: &mut [V],
        aamvirtual: bool,
    ) -> Result<(), RiscvError> {
        if data.is_empty() {
            return Ok(());
        }

        self.check_abstract_cmd_memory_support::<V>(MemoryAbstractCmdSupport::READ)?;

        let mut command = AccessMemoryCommand(0);
        command.set_cmd_type(2);
        command.set_aamvirtual(aamvirtual);
        command.set_aamsize(V::WIDTH);

        let mut address = address;
        for out in data {
            if self.state.xlen_64 {
                self.schedule_write_abstract_cmd_arg1(address)?;
            } else {
                self.schedule_write_abstract_cmd_arg1((address as u32) as u64)?;
            }

            match self.execute_abstract_command(command.0) {
                Ok(_) => (),
                err @ Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {
                    // Remember, that this aamsize is unsupported
                    self.state
                        .memory_access_config
                        .set_abstract_cmd_aamsize_unsupported(
                            V::WIDTH,
                            MemoryAbstractCmdSupport::READ,
                        );
                    err?;
                }
                Err(e) => return Err(e),
            }

            let mut results = vec![];
            self.schedule_read_large_dtm_register::<V, Arg0>(&mut results)?;

            *out = V::read_scheduled_result(self, &mut results.into_iter())?;

            address = address.wrapping_add(V::WIDTH.byte_width() as u64);
        }

        Ok(())
    }

    /// Memory write using system bus
    fn perform_memory_write_sysbus<V: RiscvValue>(
        &mut self,
        address: u64,
        data: &[V],
    ) -> Result<(), RiscvError> {
        if data.is_empty() {
            return Ok(());
        }

        let start = Instant::now();
        loop {
            let mut sbcs = Sbcs(0);
            // Reset busy error flag;
            sbcs.set_sbbusyerror(true);
            // `sberror` is sticky and blocks all accesses until it is cleared.
            sbcs.set_sberror(0b111);
            // Set correct access width
            sbcs.set_sbaccess(V::WIDTH as u32);
            sbcs.set_sbautoincrement(true);

            self.schedule_write_dm_register(sbcs)?;

            if self.state.xlen_64 {
                self.schedule_write_dm_register(Sbaddress1((address >> 32) as u32))?;
            }
            self.schedule_write_dm_register(Sbaddress0(address as u32))?;
            for value in data {
                self.schedule_write_large_dtm_register::<V, Sbdata>(*value)?;
            }

            // Check that the write was successful. The last write can still be in progress, and
            // the next access clears the error that it reports.
            let sbcs = self.read_dm_register::<Sbcs>()?;
            let sbcs = self.wait_for_sysbus_idle(sbcs, Instant::now())?;
            if sbcs.sberror() != 0 {
                break Err(RiscvError::SystemBusAccess);
            }
            if !sbcs.sbbusyerror() {
                break Ok(());
            }
            tracing::debug!("System bus was busy while writing, repeating write");
            self.wait_for_sysbus_idle(sbcs, start)?;
        }
    }

    /// Wait until `sbbusy` is clear, so that a system bus access can start again.
    /// Returns the last value of `sbcs`.
    ///
    /// Fails if the access that started at `start` takes longer than `RISCV_TIMEOUT`.
    fn wait_for_sysbus_idle(&mut self, mut sbcs: Sbcs, start: Instant) -> Result<Sbcs, RiscvError> {
        loop {
            if start.elapsed() > RISCV_TIMEOUT {
                tracing::warn!("System bus access timed out, sbcs: {:?}", sbcs);
                return Err(RiscvError::Timeout);
            }
            if !sbcs.sbbusy() {
                return Ok(sbcs);
            }
            std::thread::sleep(Duration::from_millis(1));
            sbcs = self.read_dm_register::<Sbcs>()?;
        }
    }

    /// Perform memory write to a single location using the program buffer.
    /// Only writes up to a width of 32 bits are currently supported.
    fn perform_memory_write_progbuf<V: RiscvValue32>(
        &mut self,
        address: u64,
        data: V,
    ) -> Result<(), RiscvError> {
        self.halted_access(|core| {
            tracing::debug!(
                "Memory write using progbuf - {:#010x} = {:#?}",
                address,
                data
            );

            // Backup registers s0 and s1
            core.save_gpr(registers::S0)?;
            core.save_gpr(registers::S1)?;

            let sw_command = assembly::sw(0, 8, V::WIDTH as u32, 9);

            core.schedule_setup_program_buffer(&[sw_command])?;

            // Write the target address into S0 with XLEN-correct width.
            core.write_register_xlen(registers::S0, address)?;

            // write data into data 0
            core.schedule_write_dm_register(Data0(data.into()))?;

            // Write s1, then execute program buffer
            let mut command = AccessRegisterCommand(0);
            command.set_cmd_type(0);
            command.set_transfer(true);
            command.set_write(true);

            // registers are 32 bit, so we have size 2 here
            command.set_aarsize(RiscvBusAccess::A32);
            command.set_postexec(true);

            // register s1, ie. 0x1009
            command.set_regno((registers::S1).id.0 as u32);

            core.schedule_write_dm_register(command)?;

            core.wait_for_progbuf()
        })
    }

    /// Memory write using abstract commands.
    ///
    /// `aampostincrement` is not currently supported.
    fn perform_memory_write_abstract_cmd<V: RiscvValue>(
        &mut self,
        address: u64,
        data: &[V],
        aamvirtual: bool,
    ) -> Result<(), RiscvError> {
        if data.is_empty() {
            return Ok(());
        }

        self.check_abstract_cmd_memory_support::<V>(MemoryAbstractCmdSupport::WRITE)?;

        let mut command = AccessMemoryCommand(0);
        command.set_cmd_type(2);
        command.set_aamvirtual(aamvirtual);
        command.set_aamsize(V::WIDTH);

        command.set_write(true);

        let mut address = address;
        for value in data {
            self.schedule_write_large_dtm_register::<V, Arg0>(*value)?;
            if self.state.xlen_64 {
                self.schedule_write_abstract_cmd_arg1(address)?;
            } else {
                self.schedule_write_abstract_cmd_arg1((address as u32) as u64)?;
            }

            match self.execute_abstract_command(command.0) {
                Ok(_) => (),
                err @ Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {
                    // Remember, that this aamsize is unsupported
                    self.state
                        .memory_access_config
                        .set_abstract_cmd_aamsize_unsupported(
                            V::WIDTH,
                            MemoryAbstractCmdSupport::WRITE,
                        );
                    err?;
                }
                Err(e) => return Err(e),
            }

            address = address.wrapping_add(V::WIDTH.byte_width() as u64);
        }

        Ok(())
    }

    /// The abstract command that transfers DATA0 into S1 and then executes the program buffer.
    ///
    /// `abstractauto` repeats the last command, so a write of DATA0 stores one more word.
    fn write_transfer_command() -> AccessRegisterCommand {
        let mut command = AccessRegisterCommand(0);
        command.set_cmd_type(0);
        command.set_transfer(true);
        command.set_write(true);

        // registers are 32 bit, so we have size 2 here
        command.set_aarsize(RiscvBusAccess::A32);
        command.set_postexec(true);

        command.set_regno((registers::S1).id.0 as u32);

        command
    }

    /// Prime the autoexec pipeline for a batch memory write.
    ///
    /// The program buffer must already contain:
    ///   `sw/sd s1, 0(s0); addi s0, s0, width`
    ///
    /// This function writes `first` to `address`. After this returns successfully:
    /// - S0 = `address + width`
    /// - `abstractauto` is enabled, thus a write of DATA0 stores one more word
    fn autoexec_prime_write_pipeline(
        &mut self,
        address: u64,
        first: u32,
    ) -> Result<(), RiscvError> {
        self.write_register_xlen(registers::S0, address)?;

        // Store the first word with an explicit command. `abstractauto` repeats this command.
        // `execute_abstract_command` waits for the command and it tests the result.
        self.schedule_write_dm_register(Data0(first))?;
        self.execute_abstract_command(Self::write_transfer_command().0)?;

        let mut abstractauto = Abstractauto(0);
        abstractauto.set_autoexecdata(1);
        self.write_dm_register(abstractauto)?;

        Ok(())
    }

    /// Write multiple words with one DM transaction for each word.
    fn write_multiple_autoexec<V: RiscvValue32>(
        &mut self,
        address: u64,
        data: &[V],
    ) -> Result<(), RiscvError> {
        let width = V::WIDTH.byte_width() as u64;

        self.autoexec_prime_write_pipeline(address, data[0].into())?;

        // A write of DATA0 that arrives while the debug module is busy makes a `Busy` error
        // and it does not store the word. The status of the command therefore gets a test
        // after each group of words, and the group that lost a word runs again.
        let chunk_size: usize = 256;
        let mut index = 1;

        while index < data.len() {
            let chunk_end = core::cmp::min(index + chunk_size, data.len());

            let mut waits = Vec::with_capacity(chunk_end - index);
            for value in &data[index..chunk_end] {
                self.schedule_write_dm_register(Data0((*value).into()))?;
                self.schedule_progbuf_wait(&mut waits)?;
            }
            self.check_progbuf_waits(waits)?;

            match self.wait_for_abstract_idle(PROGBUF_TIMEOUT) {
                Ok(()) => index = chunk_end,
                Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::Busy)) => {
                    self.clear_abstract_command_error()?;
                    self.write_dm_register(Abstractauto(0))?;

                    // S0 shows the number of words that the target stored.
                    let current_addr = self.read_register_xlen(registers::S0)?;
                    let written = ((current_addr - address) / width) as usize;

                    tracing::warn!(
                        "Autoexec Busy during chunk [{}, {}). S0={:#x}, written={}",
                        index,
                        chunk_end,
                        current_addr,
                        written,
                    );

                    if written == 0 || written >= data.len() {
                        return Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::Busy));
                    }

                    self.autoexec_prime_write_pipeline(
                        address + written as u64 * width,
                        data[written].into(),
                    )?;
                    index = written + 1;
                }
                Err(e) => return Err(e),
            }
        }

        self.write_dm_register(Abstractauto(0))?;

        Ok(())
    }

    fn write_multiple_no_autoexec<V: RiscvValue32>(
        &mut self,
        data: &[V],
    ) -> Result<(), RiscvError> {
        let mut waits = Vec::with_capacity(data.len());
        for value in data {
            // write data into data 0
            self.schedule_write_dm_register(Data0((*value).into()))?;

            // Write s0, then execute program buffer
            self.schedule_write_dm_register(Self::write_transfer_command())?;

            self.schedule_progbuf_wait(&mut waits)?;
        }
        self.check_progbuf_waits(waits)?;

        if let Err(error) = self.wait_for_abstract_idle(PROGBUF_TIMEOUT) {
            tracing::error!(
                "Executing the abstract command for write_multiple_{} failed: {:?}",
                V::WIDTH.byte_width() * 8,
                error,
            );

            return Err(error);
        }

        Ok(())
    }

    /// Perform multiple memory writes to consecutive locations using the program buffer.
    /// Only writes up to a width of 32 bits are currently supported.
    fn perform_memory_write_multiple_progbuf<V: RiscvValue32>(
        &mut self,
        address: u64,
        data: &[V],
    ) -> Result<(), RiscvError> {
        if data.is_empty() {
            return Ok(());
        }

        if data.len() == 1 {
            self.perform_memory_write_progbuf(address, data[0])?;
            return Ok(());
        }

        self.halted_access(|core| {
            core.save_gpr(registers::S0)?;
            core.save_gpr(registers::S1)?;

            // Setup program buffer for multiple writes
            // Store value from register s9 into memory,
            // then increase the address for next write.
            core.schedule_setup_program_buffer(&[
                assembly::sw(0, 8, V::WIDTH as u32, 9),
                assembly::addi(8, 8, V::WIDTH.byte_width() as i16),
            ])?;

            let use_autoexec = core.state.supports_autoexec && data.len() >= 16;

            let write_result = core.batched_progbuf_access(|core| {
                if use_autoexec {
                    core.write_multiple_autoexec(address, data)
                } else {
                    core.write_register_xlen(registers::S0, address)
                        .and_then(|()| core.write_multiple_no_autoexec(data))
                }
            });

            if use_autoexec {
                let _ = core.write_dm_register(Abstractauto(0));
                let _ = core.clear_abstract_command_error();
                core.state.invalidate_progbuf_cache();
            }

            write_result
        })
    }

    /// Build a postexec-only abstract command (run the program buffer without a
    /// register transfer) that strict DM implementations accept.
    ///
    /// A `postexec=1, transfer=0` command with `aarsize=0` is rejected as
    /// `NotSupported` (abstractcs.cmderr=2) by some DMs — notably the HiSilicon
    /// WS63. Set a valid `aarsize` and `regno=x0` explicitly so the program
    /// buffer can be executed on those implementations.
    fn postexec_command(&self) -> AccessRegisterCommand {
        let mut cmd = AccessRegisterCommand(0);
        cmd.set_cmd_type(0);
        cmd.set_postexec(true);
        cmd.set_transfer(false);
        cmd.set_aarsize(if self.state.xlen_64 {
            RiscvBusAccess::A64
        } else {
            RiscvBusAccess::A32
        });
        cmd.set_regno(0x1000); // x0
        cmd
    }

    /// Schedule the `dmcontrol` write that an abstract command needs before it.
    fn schedule_clear_dmcontrol_requests(&mut self) -> Result<(), RiscvError> {
        // ensure that preconditions are fulfilled
        // haltreq      = 0
        // resumereq    = 0
        // ackhavereset = 0

        let mut dmcontrol = self.state.current_dmcontrol;
        dmcontrol.set_dmactive(true);
        dmcontrol.set_haltreq(false);
        dmcontrol.set_resumereq(false);
        dmcontrol.set_ackhavereset(false);
        self.schedule_write_dm_register(dmcontrol)
    }

    fn schedule_abstract_command(&mut self, command: Command) -> Result<(), RiscvError> {
        self.schedule_clear_abstract_command_error()?;
        self.schedule_write_dm_register(command)
    }

    fn schedule_clear_abstract_command_error(&mut self) -> Result<(), RiscvError> {
        let mut abstractcs_clear = Abstractcs(0);
        abstractcs_clear.set_cmderr(0x7);
        self.schedule_write_dm_register(abstractcs_clear)
    }

    /// Poll `abstractcs` until the abstract command completes.
    fn wait_for_abstract_command(&mut self) -> Result<Abstractcs, RiscvError> {
        let start_time = Instant::now();

        loop {
            let abstractcs = self.read_dm_register::<Abstractcs>()?;

            if !abstractcs.busy() {
                return Ok(abstractcs);
            }

            if start_time.elapsed() > RISCV_TIMEOUT {
                return Err(RiscvError::Timeout);
            }
        }
    }

    /// Run an abstract command and read `data0`, in one batch.
    ///
    /// Returns `None` if the command failed, or if it does not complete in time on this target. The
    /// debug module is idle then, and the caller can run the command again.
    fn try_batched_abstract_read(&mut self, command: Command) -> Result<Option<u32>, RiscvError> {
        if self.state.register_read_needs_wait {
            return Ok(None);
        }

        self.schedule_clear_dmcontrol_requests()?;
        self.schedule_abstract_command(command)?;
        let abstractcs = self.schedule_read_dm_register::<Abstractcs>()?;
        let data0 = self.schedule_read_dm_register::<Data0>()?;

        let abstractcs = Abstractcs(self.dtm.read_deferred_result(abstractcs)?.into_u32());
        let data0 = self.dtm.read_deferred_result(data0)?.into_u32();

        if abstractcs.busy() {
            // The read of `data0` during the command can set `cmderr`, which hides the result of
            // the command.
            self.wait_for_abstract_command()?;
            self.state.register_read_needs_wait = true;
            return Ok(None);
        }

        Ok((abstractcs.cmderr() == 0).then_some(data0))
    }

    pub(crate) fn execute_abstract_command(&mut self, command: u32) -> Result<(), RiscvError> {
        self.schedule_clear_dmcontrol_requests()?;

        fn do_execute_abstract_command(
            core: &mut RiscvCommunicationInterface,
            command: Command,
        ) -> Result<(), RiscvError> {
            core.schedule_abstract_command(command)?;
            let abstractcs = core.wait_for_abstract_command()?;

            tracing::debug!("abstracts: {:?}", abstractcs);

            // Check command result for error.
            AbstractCommandErrorKind::parse(abstractcs)?;

            Ok(())
        }

        match do_execute_abstract_command(self, Command(command)) {
            err @ Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::HaltResume)) => {
                // Re-query the hardware; cached `is_halted` may be stale after
                // a self-reboot (e.g. watchdog reset).
                self.state.is_halted = false;
                // A debug module that reports the hart as running while it rejects the
                // command would recurse through `halted_access` without an end, so retry
                // only once. A command that belongs to an access that uses the saved registers as
                // scratch must not run on a hart that started again.
                let may_retry = !self.state.retrying_abstract_command && !self.has_saved_gprs();
                if may_retry && !self.core_halted()? {
                    // This command requires the core to be halted.
                    // We can do that, so let's try again.
                    self.state.retrying_abstract_command = true;
                    let result = self.halted_access(|core| {
                        // The command can access a register that the halt overwrote. A later
                        // write-back would also overwrite the result in `data0`.
                        core.write_back_gprs()?;
                        do_execute_abstract_command(core, Command(command))
                    });
                    self.state.retrying_abstract_command = false;

                    result
                } else {
                    // This command requires the core to be resumed. This is a bit more drastic than
                    // what we want to do here, so we bubble up the error.
                    err
                }
            }
            other => other,
        }
    }

    /// Check if a register can be accessed via abstract commands at the given access width
    fn check_abstract_cmd_register_support(
        &self,
        regno: RegisterId,
        width: RiscvBusAccess,
        rw: CoreRegisterAbstractCmdSupport,
    ) -> bool {
        if let Some(status) = self.state.abstract_cmd_register_info.get(&(regno, width)) {
            status.supports(rw)
        } else {
            // If not cached yet, assume the register is accessible
            true
        }
    }

    /// Remember, that the given register can not be accessed via abstract commands
    /// at the given access width.
    ///
    /// A debug module may implement one `aarsize` but not another for the same register,
    /// so a rejected access must not disable the widths that were not tried.
    fn set_abstract_cmd_register_unsupported(
        &mut self,
        regno: RegisterId,
        width: RiscvBusAccess,
        rw: CoreRegisterAbstractCmdSupport,
    ) {
        let entry = self
            .state
            .abstract_cmd_register_info
            .entry((regno, width))
            .or_insert(CoreRegisterAbstractCmdSupport::BOTH);

        entry.unset(rw);
    }

    // Read a core register using an abstract command
    pub(crate) fn abstract_cmd_register_read(
        &mut self,
        regno: impl Into<RegisterId>,
    ) -> Result<u32, RiscvError> {
        let regno = regno.into();
        let access = RegisterAccess {
            regno,
            width: RiscvBusAccess::A32,
            direction: CoreRegisterAbstractCmdSupport::READ,
        };
        self.keep_on_exception(access, |core| core.do_abstract_cmd_register_read(regno))
    }

    fn do_abstract_cmd_register_read(
        &mut self,
        regno: impl Into<RegisterId>,
    ) -> Result<u32, RiscvError> {
        let regno = regno.into();

        // Check if the register was already tried via abstract cmd
        if !self.check_abstract_cmd_register_support(
            regno,
            RiscvBusAccess::A32,
            CoreRegisterAbstractCmdSupport::READ,
        ) {
            return Err(RiscvError::AbstractCommand(
                AbstractCommandErrorKind::NotSupported,
            ));
        }

        // read from data0
        let mut command = AccessRegisterCommand(0);
        command.set_cmd_type(0);
        command.set_transfer(true);
        command.set_aarsize(RiscvBusAccess::A32);

        command.set_regno(regno.0 as u32);

        if let Some(value) = self.try_batched_abstract_read(Command(command.0))? {
            return Ok(value);
        }

        match self.execute_abstract_command(command.0) {
            Ok(_) => (),
            err @ Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {
                // Remember, that this register is unsupported
                self.set_abstract_cmd_register_unsupported(
                    regno,
                    RiscvBusAccess::A32,
                    CoreRegisterAbstractCmdSupport::READ,
                );
                err?;
            }
            Err(e) => return Err(e),
        }

        let register_value: Data0 = self.read_dm_register()?;

        Ok(register_value.into())
    }

    pub(crate) fn abstract_cmd_register_write<V: RiscvValue>(
        &mut self,
        regno: impl Into<RegisterId>,
        value: V,
    ) -> Result<(), RiscvError> {
        let regno = regno.into();
        let access = RegisterAccess {
            regno,
            width: V::WIDTH,
            direction: CoreRegisterAbstractCmdSupport::WRITE,
        };
        self.keep_on_exception(access, |core| {
            core.do_abstract_cmd_register_write(regno, value)
        })
    }

    fn do_abstract_cmd_register_write<V: RiscvValue>(
        &mut self,
        regno: impl Into<RegisterId>,
        value: V,
    ) -> Result<(), RiscvError> {
        let regno = regno.into();

        // Check if the register was already tried via abstract cmd
        if !self.check_abstract_cmd_register_support(
            regno,
            V::WIDTH,
            CoreRegisterAbstractCmdSupport::WRITE,
        ) {
            return Err(RiscvError::AbstractCommand(
                AbstractCommandErrorKind::NotSupported,
            ));
        }

        // write to data0
        let mut command = AccessRegisterCommand(0);
        command.set_cmd_type(0);
        command.set_transfer(true);
        command.set_write(true);
        command.set_aarsize(V::WIDTH);

        command.set_regno(regno.0 as u32);

        self.schedule_write_large_dtm_register::<V, Arg0>(value)?;

        match self.execute_abstract_command(command.0) {
            Ok(_) => Ok(()),
            err @ Err(RiscvError::AbstractCommand(AbstractCommandErrorKind::NotSupported)) => {
                // Remember, that this register is unsupported
                self.set_abstract_cmd_register_unsupported(
                    regno,
                    V::WIDTH,
                    CoreRegisterAbstractCmdSupport::WRITE,
                );
                err
            }
            Err(e) => Err(e),
        }
    }

    /// Read a CSR value via the program buffer (fallback when abstract commands are unsupported).
    ///
    /// Executes `csrr s0, addr` in the program buffer, then reads back S0. Width is selected
    /// automatically based on the XLEN mode of the interface.
    pub fn read_csr_progbuf(&mut self, address: u16) -> Result<u64, RiscvError> {
        self.halted_access(|core| {
            // Validate that the CSR address is valid
            if address > RISCV_MAX_CSR_ADDR {
                return Err(RiscvError::UnsupportedCsrAddress(address));
            }
            // Read CSR value into register 8 (s0)
            let csrr_cmd = assembly::csrr(8, address);
            core.schedule_setup_program_buffer(&[csrr_cmd])?;
            let postexec_cmd = core.postexec_command();
            core.save_gpr(registers::S0)?;
            core.execute_abstract_command(postexec_cmd.0)?;
            core.read_register_xlen(registers::S0)
        })
    }

    /// Read a CSR via the program buffer, forcing 64-bit abstract-command width.
    ///
    /// Unlike [`Self::read_csr_progbuf`], which uses the XLEN mode that has already been
    /// detected, this method temporarily sets `xlen_64 = true` so that S0 is saved and
    /// read back with 64-bit abstract commands.  This is necessary when reading CSRs
    /// (such as MISA) before XLEN has been determined, e.g. in a vendor `on_connect`
    /// sequence.
    ///
    /// On RV32 targets the underlying 64-bit abstract command will fail with
    /// [`AbstractCommandErrorKind::NotSupported`], which is propagated as an error so that
    /// callers can handle RV32/RV64 detection gracefully.
    pub(crate) fn read_csr_progbuf_64(&mut self, address: u16) -> Result<u64, RiscvError> {
        let saved_xlen = self.state.xlen_64;
        self.state.xlen_64 = true;
        let result = self.read_csr_progbuf(address);
        self.state.xlen_64 = saved_xlen;
        result
    }

    /// Write a CSR value via the program buffer (fallback when abstract commands are unsupported).
    ///
    /// Writes `value` into S0 then executes `csrw addr, s0` in the program buffer. Width is
    /// selected automatically based on the XLEN mode of the interface.
    pub fn write_csr_progbuf(&mut self, address: u16, value: u64) -> Result<(), RiscvError> {
        self.halted_access(|core| {
            if address > RISCV_MAX_CSR_ADDR {
                return Err(RiscvError::UnsupportedCsrAddress(address));
            }
            let csrw_cmd = assembly::csrw(address, 8);
            core.schedule_setup_program_buffer(&[csrw_cmd])?;
            let postexec_cmd = core.postexec_command();
            core.save_gpr(registers::S0)?;
            core.write_register_xlen(registers::S0, value)?;
            core.execute_abstract_command(postexec_cmd.0)
        })
    }

    /// Runs a cache maintenance operation of the target, if it has one.
    fn sync_caches(
        &mut self,
        range: Range<u64>,
        operation: impl FnOnce(&Arc<dyn CacheSync>, &mut Self, Range<u64>) -> Result<(), crate::Error>,
    ) -> Result<(), crate::Error> {
        if self.state.syncing_caches {
            return Ok(());
        }
        let Some(cache_sync) = self.state.memory_access_config.cache_sync.clone() else {
            return Ok(());
        };

        self.state.syncing_caches = true;
        let result = operation(&cache_sync, self, range);
        self.state.syncing_caches = false;

        result
    }

    fn writeback_caches(&mut self, range: Range<u64>) -> Result<(), crate::Error> {
        self.sync_caches(range, |cache_sync, interface, range| {
            cache_sync.writeback(interface, range)
        })
    }

    fn invalidate_caches(&mut self, range: Range<u64>) -> Result<(), crate::Error> {
        self.sync_caches(range, |cache_sync, interface, range| {
            cache_sync.invalidate(interface, range)
        })
    }

    fn read_word<V: RiscvValue32>(&mut self, address: u64) -> Result<V, crate::Error> {
        check_alignment::<V>(address)?;
        if !self.state.xlen_64 {
            valid_32bit_address(address)?;
        }
        let result = match self.state.memory_access_method(V::WIDTH, address) {
            MemoryAccessMethod::ProgramBuffer => self.perform_memory_read_progbuf(address)?,
            MemoryAccessMethod::SystemBus => {
                self.writeback_caches(address..address + V::WIDTH.byte_width() as u64)?;

                self.perform_memory_read_sysbus(address)?
            }
            MemoryAccessMethod::AbstractCommand => {
                self.perform_memory_read_abstract_cmd(address, false)?
            }
        };

        Ok(result)
    }

    fn read_multiple<V: RiscvValue32>(
        &mut self,
        address: u64,
        data: &mut [V],
    ) -> Result<(), crate::Error> {
        check_alignment::<V>(address)?;
        if !self.state.xlen_64 {
            valid_32bit_address(address)?;
        }
        let address_range = address..(address + (data.len() * V::WIDTH.byte_width()) as u64);
        let access_method = self
            .state
            .memory_range_access_method(V::WIDTH, address_range.clone());
        tracing::debug!(
            "read_multiple({:?}) from {:#08x} using {:?}",
            V::WIDTH,
            address,
            access_method
        );

        match access_method {
            MemoryAccessMethod::ProgramBuffer => {
                self.perform_memory_read_multiple_progbuf(address, data)?;
            }
            MemoryAccessMethod::SystemBus => {
                self.writeback_caches(address_range)?;

                self.perform_memory_read_multiple_sysbus(address, data)?;
            }
            MemoryAccessMethod::AbstractCommand => {
                self.perform_memory_read_multiple_abstract_cmd(address, data, false)?;
            }
        };

        Ok(())
    }

    fn write_word<V: RiscvValue32>(&mut self, address: u64, data: V) -> Result<(), crate::Error> {
        check_alignment::<V>(address)?;
        if !self.state.xlen_64 {
            valid_32bit_address(address)?;
        }
        match self.state.memory_access_method(V::WIDTH, address) {
            MemoryAccessMethod::ProgramBuffer => {
                self.perform_memory_write_progbuf(address, data)?
            }
            MemoryAccessMethod::SystemBus => {
                let range = address..address + V::WIDTH.byte_width() as u64;

                self.writeback_caches(range.clone())?;
                self.perform_memory_write_sysbus(address, &[data])?;
                self.invalidate_caches(range)?;
            }
            MemoryAccessMethod::AbstractCommand => {
                self.perform_memory_write_abstract_cmd(address, &[data], false)?
            }
        };

        Ok(())
    }

    fn write_multiple<V: RiscvValue32>(
        &mut self,
        address: u64,
        data: &[V],
    ) -> Result<(), crate::Error> {
        check_alignment::<V>(address)?;
        if !self.state.xlen_64 {
            valid_32bit_address(address)?;
        }
        let address_range = address..(address + (data.len() * V::WIDTH.byte_width()) as u64);
        let access_method = self
            .state
            .memory_range_access_method(V::WIDTH, address_range.clone());
        match access_method {
            MemoryAccessMethod::SystemBus => {
                self.writeback_caches(address_range.clone())?;
                self.perform_memory_write_sysbus(address, data)?;
                self.invalidate_caches(address_range)?;
            }
            MemoryAccessMethod::ProgramBuffer => {
                self.perform_memory_write_multiple_progbuf(address, data)?
            }
            MemoryAccessMethod::AbstractCommand => {
                self.perform_memory_write_abstract_cmd(address, data, false)?
            }
        }

        Ok(())
    }

    pub(crate) fn schedule_write_dm_register<R: MemoryMappedRegister<u32>>(
        &mut self,
        register: R,
    ) -> Result<(), RiscvError> {
        // write write command to dmi register

        tracing::debug!(
            "Write DM register '{}' at {:#010x} = {:x?}",
            R::NAME,
            R::get_mmio_address(),
            register
        );

        self.schedule_write_dm_register_untyped(R::get_mmio_address(), register.into())?;
        Ok(())
    }

    /// Write to a DM register
    ///
    /// Use the [`Self::schedule_write_dm_register()`] function if possible.
    fn schedule_write_dm_register_untyped(
        &mut self,
        address: u64,
        value: u32,
    ) -> Result<Option<Handle<CommandResult>>, RiscvError> {
        self.cache_write(address, value);
        self.dtm.schedule_write(address, value)
    }

    pub(super) fn schedule_read_dm_register<R: MemoryMappedRegister<u32>>(
        &mut self,
    ) -> Result<Handle<CommandResult>, RiscvError> {
        tracing::debug!(
            "Reading DM register '{}' at {:#010x}",
            R::NAME,
            R::get_mmio_address()
        );

        self.schedule_read_dm_register_untyped(R::get_mmio_address())
    }

    /// Read from a DM register
    ///
    /// Use the [`Self::schedule_read_dm_register()`] function if possible.
    fn schedule_read_dm_register_untyped(
        &mut self,
        address: u64,
    ) -> Result<Handle<CommandResult>, RiscvError> {
        // Prepare the read by sending a read request with the register address
        self.dtm.schedule_read(address)
    }

    fn schedule_read_large_dtm_register<V, R>(
        &mut self,
        results: &mut Vec<Handle<CommandResult>>,
    ) -> Result<(), RiscvError>
    where
        V: RiscvValue,
        R: LargeRegister,
    {
        V::schedule_read_from_register::<R>(self, results)
    }

    fn schedule_write_large_dtm_register<V, R>(
        &mut self,
        value: V,
    ) -> Result<Option<Handle<CommandResult>>, RiscvError>
    where
        V: RiscvValue,
        R: LargeRegister,
    {
        V::schedule_write_to_register::<R>(self, value)
    }

    /// Check if the connected device supports halt after reset.
    ///
    /// Returns a cached value if available, otherwise queries the
    /// `hasresethaltreq` bit in the `dmstatus` register.
    pub(crate) fn supports_reset_halt_req(&mut self) -> Result<bool, RiscvError> {
        if let Some(has_reset_halt_req) = self.state.hasresethaltreq {
            Ok(has_reset_halt_req)
        } else {
            let dmstatus: Dmstatus = self.read_dm_register()?;

            self.state.hasresethaltreq = Some(dmstatus.hasresethaltreq());

            Ok(dmstatus.hasresethaltreq())
        }
    }

    /// Resume the core.
    pub fn resume_core(&mut self) -> Result<(), RiscvError> {
        self.write_back_gprs()?;
        self.core.set_not_halted();

        self.state.is_halted = false; // `false` will re-query the DM, so it's safe to write

        // set resume request.
        let mut dmcontrol = self.state.current_dmcontrol;
        dmcontrol.set_dmactive(true);
        dmcontrol.set_resumereq(true);
        self.schedule_write_dm_register(dmcontrol)?;

        // check if request has been acknowledge.
        let status_idx = self.schedule_read_dm_register::<Dmstatus>()?;

        // clear resume request.
        dmcontrol.set_resumereq(false);
        self.schedule_write_dm_register(dmcontrol)?;

        let status = Dmstatus(self.dtm.read_deferred_result(status_idx)?.into_u32());
        if status.allresumeack() || status.allrunning() {
            return Ok(());
        }
        self.wait_for_resume_ack(Duration::from_millis(50))
    }

    /// Some cores (WCH Qingke) update dmstatus only after a brief delay; poll
    /// for the ack bit or for the hart actually running.
    fn wait_for_resume_ack(&mut self, timeout: Duration) -> Result<(), RiscvError> {
        let start = Instant::now();
        loop {
            let dmstatus: Dmstatus = self.read_dm_register()?;
            if dmstatus.allresumeack() || dmstatus.allrunning() {
                return Ok(());
            }
            if start.elapsed() >= timeout {
                return Err(RiscvError::RequestNotAcknowledged);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Perform a reset of all harts on the target and halt them at the first instruction.
    pub fn reset_hart_and_halt(&mut self, timeout: Duration) -> Result<(), RiscvError> {
        tracing::debug!("Resetting core, setting hartreset bit");

        let mut dmcontrol = self.state.current_dmcontrol;
        dmcontrol.set_dmactive(true);
        dmcontrol.set_hartreset(true);
        dmcontrol.set_haltreq(true);

        self.write_dm_register(dmcontrol)?;
        self.core.registers.discard();

        // Read back register to verify reset is supported
        let readback: Dmcontrol = self.read_dm_register()?;

        if readback.hartreset() {
            tracing::debug!("Clearing hartreset bit");
            // Reset is performed by setting the bit high, and then low again
            dmcontrol = readback;
            dmcontrol.set_dmactive(true);
            dmcontrol.set_haltreq(true);
            dmcontrol.set_hartreset(false);

            self.write_dm_register(dmcontrol)?;
        } else {
            // Hartreset is not supported, whole core needs to be reset
            //
            // TODO: Cache this
            tracing::debug!("Hartreset bit not supported, using ndmreset");
            dmcontrol.set_hartreset(false);
            dmcontrol.set_ndmreset(true);
            dmcontrol.set_haltreq(true);

            self.write_dm_register(dmcontrol)?;

            tracing::debug!("Clearing ndmreset bit");
            dmcontrol.set_ndmreset(false);
            dmcontrol.set_haltreq(true);

            self.write_dm_register(dmcontrol)?;
        }

        let start = Instant::now();

        loop {
            // check that cores have reset
            let readback: Dmstatus = self.read_dm_register()?;

            // Spec 1.0: poll ndmresetpending until the system finishes resetting.
            if self.state.debug_version == DebugModuleVersion::Version1_0
                && readback.ndmresetpending()
            {
                if start.elapsed() > timeout {
                    return Err(RiscvError::RequestNotAcknowledged);
                }
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }

            if readback.allhavereset() && readback.allhalted() {
                break;
            }

            if start.elapsed() > timeout {
                return Err(RiscvError::RequestNotAcknowledged);
            }

            // Request the halt again. `dmcontrol` must no longer assert a reset here, or the
            // hart returns to reset on every iteration and never reports itself as halted.
            self.write_dm_register(dmcontrol)?;
            std::thread::sleep(Duration::from_millis(1));
        }

        // clear the reset request
        dmcontrol.set_haltreq(false);
        dmcontrol.set_ackhavereset(true);
        dmcontrol.set_hartreset(false);
        dmcontrol.set_ndmreset(false);

        self.write_dm_register(dmcontrol)?;

        // Reenable halt on breakpoint because this gets disabled if we reset the core
        self.debug_on_sw_breakpoint(true)?;

        Ok(())
    }

    fn debug_on_sw_breakpoint(&mut self, enabled: bool) -> Result<(), RiscvError> {
        let raw = self.read_csr(0x7b0)?;
        let mut dcsr = Dcsr(raw as u32);
        tracing::debug!(
            "debug_on_sw_breakpoint({}): DCSR before = {:#010x}",
            enabled,
            raw
        );

        dcsr.set_ebreakm(enabled);
        dcsr.set_ebreaks(enabled);
        dcsr.set_ebreaku(enabled);

        tracing::debug!(
            "debug_on_sw_breakpoint({}): DCSR to write = {:#010x}",
            enabled,
            dcsr.0
        );

        self.write_csr(0x7b0, u64::from(dcsr.0))?;
        let hart = self.state.last_selected_hart;
        if enabled {
            self.state.sw_breakpoint_debug_enabled.insert(hart);
        } else {
            self.state.sw_breakpoint_debug_enabled.remove(&hart);
        }
        Ok(())
    }

    /// Enable halt-on-`ebreak` for the selected hart if it is not enabled yet.
    ///
    /// `dcsr` is per-hart. A shared flag would skip this on a second hart after
    /// the first hart was configured. A running hart is halted, configured, and
    /// resumed. A hart that is already halted is left halted.
    pub(crate) fn ensure_debug_on_sw_breakpoint(&mut self) -> Result<(), RiscvError> {
        if self
            .state
            .sw_breakpoint_debug_enabled
            .contains(&self.state.last_selected_hart)
        {
            return Ok(());
        }

        self.state.is_halted = false;
        let was_running = self.halt_with_previous(Duration::from_millis(100))?;
        self.debug_on_sw_breakpoint(true)?;
        if was_running {
            self.resume_core()?;
        }

        Ok(())
    }

    /// Returns a mutable reference to the memory access configuration.
    pub fn memory_access_config(&mut self) -> &mut MemoryAccessConfig {
        &mut self.state.memory_access_config
    }

    /// Clear the abstractauto register to disable any auto-execution,
    /// clear cmderr, and invalidate the progbuf cache.
    ///
    /// This should be called during session setup to prevent stale autoexec
    /// state from a previous crashed session from interfering.
    pub fn clear_abstractauto(&mut self) {
        if let Err(e) = self.write_dm_register(Abstractauto(0)) {
            tracing::debug!("Failed to clear abstractauto: {:?}", e);
        }
        // Clear any cmderr that may have been caused by stale autoexec.
        let mut abstractcs_clear = Abstractcs(0);
        abstractcs_clear.set_cmderr(0x7);
        if let Err(e) = self.write_dm_register(abstractcs_clear) {
            tracing::debug!("Failed to clear abstractcs cmderr: {:?}", e);
        }
        // Invalidate the progbuf cache so the next operation fully rewrites it.
        self.state.invalidate_progbuf_cache();
    }
}

pub(crate) trait LargeRegister {
    const R0_ADDRESS: u8;
    const R1_ADDRESS: u8;
    const R2_ADDRESS: u8;
    const R3_ADDRESS: u8;
}

struct Sbdata {}

impl LargeRegister for Sbdata {
    const R0_ADDRESS: u8 = Sbdata0::ADDRESS_OFFSET as u8;
    const R1_ADDRESS: u8 = Sbdata1::ADDRESS_OFFSET as u8;
    const R2_ADDRESS: u8 = Sbdata2::ADDRESS_OFFSET as u8;
    const R3_ADDRESS: u8 = Sbdata3::ADDRESS_OFFSET as u8;
}

struct Arg0 {}

impl LargeRegister for Arg0 {
    const R0_ADDRESS: u8 = Data0::ADDRESS_OFFSET as u8;
    const R1_ADDRESS: u8 = Data1::ADDRESS_OFFSET as u8;
    const R2_ADDRESS: u8 = Data2::ADDRESS_OFFSET as u8;
    const R3_ADDRESS: u8 = Data3::ADDRESS_OFFSET as u8;
}

/// Helper trait, limited to RiscvValue no larger than 32 bits
pub(crate) trait RiscvValue32: RiscvValue + Into<u32> {
    fn from_register_value(value: u32) -> Self;
}

impl RiscvValue32 for u8 {
    fn from_register_value(value: u32) -> Self {
        value as u8
    }
}
impl RiscvValue32 for u16 {
    fn from_register_value(value: u32) -> Self {
        value as u16
    }
}
impl RiscvValue32 for u32 {
    fn from_register_value(value: u32) -> Self {
        value
    }
}

/// Marker trait for different values which
/// can be read / written using the debug module.
pub(crate) trait RiscvValue: std::fmt::Debug + Copy + Sized {
    const WIDTH: RiscvBusAccess;

    fn schedule_read_from_register<R>(
        interface: &mut RiscvCommunicationInterface,
        results: &mut Vec<Handle<CommandResult>>,
    ) -> Result<(), RiscvError>
    where
        R: LargeRegister;

    fn read_scheduled_result(
        interface: &mut RiscvCommunicationInterface,
        results: &mut impl Iterator<Item = Handle<CommandResult>>,
    ) -> Result<Self, RiscvError>;

    fn schedule_write_to_register<R>(
        interface: &mut RiscvCommunicationInterface,
        value: Self,
    ) -> Result<Option<Handle<CommandResult>>, RiscvError>
    where
        R: LargeRegister;
}

impl RiscvValue for u8 {
    const WIDTH: RiscvBusAccess = RiscvBusAccess::A8;

    fn schedule_read_from_register<R>(
        interface: &mut RiscvCommunicationInterface,
        results: &mut Vec<Handle<CommandResult>>,
    ) -> Result<(), RiscvError>
    where
        R: LargeRegister,
    {
        results.push(interface.schedule_read_dm_register_untyped(R::R0_ADDRESS as u64)?);
        Ok(())
    }

    fn read_scheduled_result(
        interface: &mut RiscvCommunicationInterface,
        results: &mut impl Iterator<Item = Handle<CommandResult>>,
    ) -> Result<Self, RiscvError> {
        let result = interface.dtm.read_deferred_result(
            results
                .next()
                .ok_or(RiscvError::BatchedResultNotAvailable)?,
        )?;

        Ok(result.into_u32() as u8)
    }

    fn schedule_write_to_register<R>(
        interface: &mut RiscvCommunicationInterface,
        value: Self,
    ) -> Result<Option<Handle<CommandResult>>, RiscvError>
    where
        R: LargeRegister,
    {
        interface.schedule_write_dm_register_untyped(R::R0_ADDRESS as u64, value as u32)
    }
}

impl RiscvValue for u16 {
    const WIDTH: RiscvBusAccess = RiscvBusAccess::A16;

    fn schedule_read_from_register<R>(
        interface: &mut RiscvCommunicationInterface,
        results: &mut Vec<Handle<CommandResult>>,
    ) -> Result<(), RiscvError>
    where
        R: LargeRegister,
    {
        results.push(interface.schedule_read_dm_register_untyped(R::R0_ADDRESS as u64)?);
        Ok(())
    }

    fn read_scheduled_result(
        interface: &mut RiscvCommunicationInterface,
        results: &mut impl Iterator<Item = Handle<CommandResult>>,
    ) -> Result<Self, RiscvError> {
        let result = interface.dtm.read_deferred_result(
            results
                .next()
                .ok_or(RiscvError::BatchedResultNotAvailable)?,
        )?;

        Ok(result.into_u32() as u16)
    }

    fn schedule_write_to_register<R>(
        interface: &mut RiscvCommunicationInterface,
        value: Self,
    ) -> Result<Option<Handle<CommandResult>>, RiscvError>
    where
        R: LargeRegister,
    {
        interface.schedule_write_dm_register_untyped(R::R0_ADDRESS as u64, value as u32)
    }
}

impl RiscvValue for u32 {
    const WIDTH: RiscvBusAccess = RiscvBusAccess::A32;

    fn schedule_read_from_register<R>(
        interface: &mut RiscvCommunicationInterface,
        results: &mut Vec<Handle<CommandResult>>,
    ) -> Result<(), RiscvError>
    where
        R: LargeRegister,
    {
        results.push(interface.schedule_read_dm_register_untyped(R::R0_ADDRESS as u64)?);
        Ok(())
    }

    fn read_scheduled_result(
        interface: &mut RiscvCommunicationInterface,
        results: &mut impl Iterator<Item = Handle<CommandResult>>,
    ) -> Result<Self, RiscvError> {
        let result = interface.dtm.read_deferred_result(
            results
                .next()
                .ok_or(RiscvError::BatchedResultNotAvailable)?,
        )?;

        Ok(result.into_u32())
    }

    fn schedule_write_to_register<R>(
        interface: &mut RiscvCommunicationInterface,
        value: Self,
    ) -> Result<Option<Handle<CommandResult>>, RiscvError>
    where
        R: LargeRegister,
    {
        interface.schedule_write_dm_register_untyped(R::R0_ADDRESS as u64, value)
    }
}

impl RiscvValue for u64 {
    const WIDTH: RiscvBusAccess = RiscvBusAccess::A64;

    fn schedule_read_from_register<R>(
        interface: &mut RiscvCommunicationInterface,
        results: &mut Vec<Handle<CommandResult>>,
    ) -> Result<(), RiscvError>
    where
        R: LargeRegister,
    {
        results.push(interface.schedule_read_dm_register_untyped(R::R1_ADDRESS as u64)?);
        results.push(interface.schedule_read_dm_register_untyped(R::R0_ADDRESS as u64)?);
        Ok(())
    }

    fn read_scheduled_result(
        interface: &mut RiscvCommunicationInterface,
        results: &mut impl Iterator<Item = Handle<CommandResult>>,
    ) -> Result<Self, RiscvError> {
        let r1 = interface.dtm.read_deferred_result(
            results
                .next()
                .ok_or(RiscvError::BatchedResultNotAvailable)?,
        )?;
        let r0 = interface.dtm.read_deferred_result(
            results
                .next()
                .ok_or(RiscvError::BatchedResultNotAvailable)?,
        )?;

        Ok(((r1.into_u32() as u64) << 32) | (r0.into_u32() as u64))
    }

    fn schedule_write_to_register<R>(
        interface: &mut RiscvCommunicationInterface,
        value: Self,
    ) -> Result<Option<Handle<CommandResult>>, RiscvError>
    where
        R: LargeRegister,
    {
        let upper_bits = (value >> 32) as u32;
        let lower_bits = (value & 0xffff_ffff) as u32;

        // R0 has to be written last, side effects are triggered by writes from
        // this register.

        interface.schedule_write_dm_register_untyped(R::R1_ADDRESS as u64, upper_bits)?;
        interface.schedule_write_dm_register_untyped(R::R0_ADDRESS as u64, lower_bits)
    }
}

impl RiscvValue for u128 {
    const WIDTH: RiscvBusAccess = RiscvBusAccess::A128;

    fn schedule_read_from_register<R>(
        interface: &mut RiscvCommunicationInterface,
        results: &mut Vec<Handle<CommandResult>>,
    ) -> Result<(), RiscvError>
    where
        R: LargeRegister,
    {
        results.push(interface.schedule_read_dm_register_untyped(R::R3_ADDRESS as u64)?);
        results.push(interface.schedule_read_dm_register_untyped(R::R2_ADDRESS as u64)?);
        results.push(interface.schedule_read_dm_register_untyped(R::R1_ADDRESS as u64)?);
        results.push(interface.schedule_read_dm_register_untyped(R::R0_ADDRESS as u64)?);
        Ok(())
    }

    fn read_scheduled_result(
        interface: &mut RiscvCommunicationInterface,
        results: &mut impl Iterator<Item = Handle<CommandResult>>,
    ) -> Result<Self, RiscvError> {
        let r3 = interface.dtm.read_deferred_result(
            results
                .next()
                .ok_or(RiscvError::BatchedResultNotAvailable)?,
        )?;
        let r2 = interface.dtm.read_deferred_result(
            results
                .next()
                .ok_or(RiscvError::BatchedResultNotAvailable)?,
        )?;
        let r1 = interface.dtm.read_deferred_result(
            results
                .next()
                .ok_or(RiscvError::BatchedResultNotAvailable)?,
        )?;
        let r0 = interface.dtm.read_deferred_result(
            results
                .next()
                .ok_or(RiscvError::BatchedResultNotAvailable)?,
        )?;

        Ok(((r3.into_u32() as u128) << 96)
            | ((r2.into_u32() as u128) << 64)
            | ((r1.into_u32() as u128) << 32)
            | (r0.into_u32() as u128))
    }

    fn schedule_write_to_register<R>(
        interface: &mut RiscvCommunicationInterface,
        value: Self,
    ) -> Result<Option<Handle<CommandResult>>, RiscvError>
    where
        R: LargeRegister,
    {
        let bits_3 = (value >> 96) as u32;
        let bits_2 = (value >> 64) as u32;
        let bits_1 = (value >> 32) as u32;
        let bits_0 = (value & 0xffff_ffff) as u32;

        // R0 has to be written last, side effects are triggered by writes from
        // this register.

        interface.schedule_write_dm_register_untyped(R::R3_ADDRESS as u64, bits_3)?;
        interface.schedule_write_dm_register_untyped(R::R2_ADDRESS as u64, bits_2)?;
        interface.schedule_write_dm_register_untyped(R::R1_ADDRESS as u64, bits_1)?;
        interface.schedule_write_dm_register_untyped(R::R0_ADDRESS as u64, bits_0)
    }
}

/// Fails if `address` is not a multiple of the size of `V`, as [`MemoryInterface`] requires. The
/// debug module would otherwise access the aligned word below `address` without an error.
fn check_alignment<V>(address: u64) -> Result<(), crate::Error> {
    let alignment = std::mem::size_of::<V>();
    if address.is_multiple_of(alignment as u64) {
        Ok(())
    } else {
        Err(MemoryNotAlignedError { address, alignment }.into())
    }
}

impl MemoryInterface for RiscvCommunicationInterface<'_> {
    fn supports_native_64bit_access(&mut self) -> bool {
        self.state.xlen_64
    }

    fn read_word_64(&mut self, address: u64) -> Result<u64, crate::error::Error> {
        check_alignment::<u64>(address)?;
        let mut ret = self.read_word::<u32>(address)? as u64;
        ret |= (self.read_word::<u32>(address + 4)? as u64) << 32;

        Ok(ret)
    }

    fn read_word_32(&mut self, address: u64) -> Result<u32, crate::Error> {
        tracing::debug!("read_word_32 from {:#08x}", address);
        self.read_word(address)
    }

    fn read_word_16(&mut self, address: u64) -> Result<u16, crate::Error> {
        tracing::debug!("read_word_16 from {:#08x}", address);
        self.read_word(address)
    }

    fn read_word_8(&mut self, address: u64) -> Result<u8, crate::Error> {
        tracing::debug!("read_word_8 from {:#08x}", address);
        self.read_word(address)
    }

    fn read_64(&mut self, address: u64, data: &mut [u64]) -> Result<(), crate::error::Error> {
        check_alignment::<u64>(address)?;
        tracing::debug!("read_64 from {:#08x}", address);

        for (i, d) in data.iter_mut().enumerate() {
            *d = self.read_word_64(address + i as u64 * 8)?;
        }

        Ok(())
    }

    fn read_32(&mut self, address: u64, data: &mut [u32]) -> Result<(), crate::Error> {
        tracing::debug!("read_32 from {:#08x}", address);
        self.read_multiple(address, data)
    }

    fn read_16(&mut self, address: u64, data: &mut [u16]) -> Result<(), crate::Error> {
        tracing::debug!("read_16 from {:#08x}", address);
        self.read_multiple(address, data)
    }

    fn read_8(&mut self, address: u64, data: &mut [u8]) -> Result<(), crate::Error> {
        tracing::debug!("read_8 from {:#08x}", address);
        self.read_multiple(address, data)
    }

    fn write_word_64(&mut self, address: u64, data: u64) -> Result<(), crate::error::Error> {
        check_alignment::<u64>(address)?;
        self.write_word(address, data as u32)?;
        self.write_word(address + 4, (data >> 32) as u32)
    }

    fn write_word_32(&mut self, address: u64, data: u32) -> Result<(), crate::Error> {
        self.write_word(address, data)
    }

    fn write_word_16(&mut self, address: u64, data: u16) -> Result<(), crate::Error> {
        self.write_word(address, data)
    }

    fn write_word_8(&mut self, address: u64, data: u8) -> Result<(), crate::Error> {
        self.write_word(address, data)
    }

    fn write_64(&mut self, address: u64, data: &[u64]) -> Result<(), crate::error::Error> {
        check_alignment::<u64>(address)?;
        tracing::debug!("write_64 to {:#08x}", address);

        for (i, d) in data.iter().enumerate() {
            self.write_word_64(address + i as u64 * 8, *d)?;
        }

        Ok(())
    }

    fn write_32(&mut self, address: u64, data: &[u32]) -> Result<(), crate::Error> {
        tracing::debug!("write_32 to {:#08x}", address);
        self.write_multiple(address, data)
    }

    fn write_16(&mut self, address: u64, data: &[u16]) -> Result<(), crate::Error> {
        tracing::debug!("write_16 to {:#08x}", address);
        self.write_multiple(address, data)
    }

    fn write_8(&mut self, address: u64, data: &[u8]) -> Result<(), crate::Error> {
        tracing::debug!("write_8 to {:#08x}", address);
        self.write_multiple(address, data)
    }

    fn supports_8bit_transfers(&self) -> Result<bool, crate::Error> {
        Ok(true)
    }

    fn flush(&mut self) -> Result<(), crate::Error> {
        Ok(())
    }
}

/// Access width for bus access.
/// This is used both for system bus access (`sbcs` register),
/// as well for abstract commands.
#[derive(Copy, Clone, PartialEq, PartialOrd, Hash, Eq, Debug)]
pub enum RiscvBusAccess {
    /// 1 byte
    A8 = 0,
    /// 2 bytes
    A16 = 1,
    /// 4 bytes
    A32 = 2,
    /// 8 bytes
    A64 = 3,
    /// 16 bytes.
    A128 = 4,
}

impl RiscvBusAccess {
    /// Width of an access in bytes
    const fn byte_width(&self) -> usize {
        match self {
            RiscvBusAccess::A8 => 1,
            RiscvBusAccess::A16 => 2,
            RiscvBusAccess::A32 => 4,
            RiscvBusAccess::A64 => 8,
            RiscvBusAccess::A128 => 16,
        }
    }
}

impl From<RiscvBusAccess> for u8 {
    fn from(value: RiscvBusAccess) -> Self {
        value as u8
    }
}

/// Different methods of memory access,
/// which can be supported by a debug module.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum MemoryAccessMethod {
    /// Memory access using an abstract command is supported
    AbstractCommand,
    /// Memory access using the program buffer is supported
    ProgramBuffer,
    /// Memory access using system bus access supported
    SystemBus,
}

impl From<RiscvMemoryAccessMethod> for MemoryAccessMethod {
    fn from(method: RiscvMemoryAccessMethod) -> Self {
        match method {
            RiscvMemoryAccessMethod::AbstractCommand => MemoryAccessMethod::AbstractCommand,
            RiscvMemoryAccessMethod::ProgramBuffer => MemoryAccessMethod::ProgramBuffer,
        }
    }
}

/// Timeout for the execution of the program buffer.
const PROGBUF_TIMEOUT: Duration = Duration::from_millis(100);

memory_mapped_bitfield_register! {
    /// Abstract command register, located at address 0x17
    /// This is not for all commands, only for the ones
    /// from the debug spec.
    pub struct AccessRegisterCommand(pub u32);
    0x17, "command",
    impl From;
    /// This is 0 to indicate Access Register Command.
    pub _, set_cmd_type: 31, 24;
    /// 2: Access the lowest 32 bits of the register.\
    /// 3: Access the lowest 64 bits of the register.\
    /// 4: Access the lowest 128 bits of the register.
    ///
    /// If `aarsize` specifies a size larger than the register’s
    /// actual size, then the access must fail. If a register is accessible, then reads of `aarsize` less than
    /// or equal to the register’s actual size must be supported.
    ///
    /// This field controls the Argument Width as referenced in Table 3.1.
    pub u8, from into RiscvBusAccess, _, set_aarsize: 22, 20;
    /// 0: No effect. This variant must be supported.\
    /// 1: After a successful register access, `regno` is incremented (wrapping around to 0). Supporting
    /// this variant is optional.
    pub _, set_aarpostincrement: 19;
    /// 0: No effect. This variant must be supported, and
    /// is the only supported one if `progbufsize` is 0.\
    /// 1: Execute the program in the Program Buffer
    /// exactly once after performing the transfer, if any.
    /// Supporting this variant is optional.
    pub _, set_postexec: 18;
    /// 0: Don’t do the operation specified by write.\
    /// 1: Do the operation specified by write.
    /// This bit can be used to just execute the Program Buffer without having to worry about placing valid values into `aarsize` or `regno`
    pub _, set_transfer: 17;
    /// When transfer is set: 0: Copy data from the specified register into arg0 portion of data.
    /// 1: Copy data from arg0 portion of data into the
    /// specified register.
    pub _, set_write: 16;
    /// Number of the register to access, as described in
    /// Table 3.3. dpc may be used as an alias for PC if
    /// this command is supported on a non-halted hart.
    pub _, set_regno: 15, 0;
}

memory_mapped_bitfield_register! {
    /// System Bus Access Control and Status (see 3.12.18)
    pub struct Sbcs(pub u32);
    0x38, "sbcs",
    impl From;
    /// 0: The System Bus interface conforms to mainline
    /// drafts of this spec older than 1 January, 2018.\
    /// 1: The System Bus interface conforms to this version of the spec.
    ///
    /// Other values are reserved for future versions
    sbversion, _: 31, 29;
    /// Set when the debugger attempts to read data
    /// while a read is in progress, or when the debugger initiates a new access while one is already in
    /// progress (while `sbbusy` is set). It remains set until
    /// it’s explicitly cleared by the debugger.
    /// While this field is set, no more system bus accesses
    /// can be initiated by the Debug Module.
    sbbusyerror, set_sbbusyerror: 22;
    /// When 1, indicates the system bus master is busy.
    /// (Whether the system bus itself is busy is related,
    /// but not the same thing.) This bit goes high immediately when a read or write is requested for
    /// any reason, and does not go low until the access
    /// is fully completed.
    ///
    /// Writes to `sbcs` while `sbbusy` is high result in undefined behavior. A debugger must not write to
    /// sbcs until it reads `sbbusy` as 0.
    sbbusy, _: 21;
    /// When 1, every write to `sbaddress0` automatically
    /// triggers a system bus read at the new address.
    sbreadonaddr, set_sbreadonaddr: 20;
    /// Select the access size to use for system bus accesses.
    ///
    /// 0: 8-bit\
    /// 1: 16-bit\
    /// 2: 32-bit\
    /// 3: 64-bit\
    /// 4: 128-bit
    ///
    /// If `sbaccess` has an unsupported value when the
    /// DM starts a bus access, the access is not performed and `sberror` is set to 4.
    sbaccess, set_sbaccess: 19, 17;
    /// When 1, `sbaddress` is incremented by the access
    /// size (in bytes) selected in `sbaccess` after every system bus access.
    sbautoincrement, set_sbautoincrement: 16;
    /// When 1, every read from `sbdata0` automatically
    /// triggers a system bus read at the (possibly autoincremented) address.
    sbreadondata, set_sbreadondata: 15;
    /// When the Debug Module’s system bus master encounters an error, this field gets set. The bits in
    /// this field remain set until they are cleared by writing 1 to them. While this field is non-zero, no
    /// more system bus accesses can be initiated by the
    /// Debug Module.
    /// An implementation may report “Other” (7) for any error condition.
    ///
    /// 0: There was no bus error.\
    /// 1: There was a timeout.\
    /// 2: A bad address was accessed.\
    /// 3: There was an alignment error.\
    /// 4: An access of unsupported size was requested.\
    /// 7: Other.
    sberror, set_sberror: 14, 12;
    /// Width of system bus addresses in bits. (0 indicates there is no bus access support.)
    sbasize, _: 11, 5;
    /// 1 when 128-bit system bus accesses are supported.
    sbaccess128, _: 4;
    /// 1 when 64-bit system bus accesses are supported.
    sbaccess64, _: 3;
    /// 1 when 32-bit system bus accesses are supported.
    sbaccess32, _: 2;
    /// 1 when 16-bit system bus accesses are supported.
    sbaccess16, _: 1;
    /// 1 when 8-bit system bus accesses are supported.
    sbaccess8, _: 0;
}

memory_mapped_bitfield_register! {
    /// Abstract Command Autoexec (see 3.12.8)
    #[derive(Eq, PartialEq)]
    pub struct Abstractauto(pub u32);
    0x18, "abstractauto",
    impl From;
    /// When a bit in this field is 1, read or write accesses to the corresponding `progbuf` word cause
    /// the command in command to be executed again.
    autoexecprogbuf, set_autoexecprogbuf: 31, 16;
    /// When a bit in this field is 1, read or write accesses to the corresponding data word cause the
    /// command in command to be executed again.
    autoexecdata, set_autoexecdata: 11, 0;
}

memory_mapped_bitfield_register! {
    /// Abstract command register, located at address 0x17
    /// This is not for all commands, only for the ones
    /// from the debug spec. (see 3.6.1.3)
    pub struct AccessMemoryCommand(pub u32);
    0x17, "command",
    /// This is 2 to indicate Access Memory Command.
    _, set_cmd_type: 31, 24;
    /// An implementation does not have to implement
    /// both virtual and physical accesses, but it must
    /// fail accesses that it doesn’t support.
    ///
    /// 0: Addresses are physical (to the hart they are
    /// performed on).\
    /// 1: Addresses are virtual, and translated the way
    /// they would be from M-mode, with `MPRV` set.
    pub _, set_aamvirtual: 23;
    /// 0: Access the lowest 8 bits of the memory location.\
    /// 1: Access the lowest 16 bits of the memory location.\
    /// 2: Access the lowest 32 bits of the memory location.\
    /// 3: Access the lowest 64 bits of the memory location.\
    /// 4: Access the lowest 128 bits of the memory location.
    pub u8, from into RiscvBusAccess, _, set_aamsize: 22,20;
    /// After a memory access has completed, if this bit
    /// is 1, increment arg1 (which contains the address
    /// used) by the number of bytes encoded in `aamsize`.
    pub _, set_aampostincrement: 19;
    /// 0: Copy data from the memory location specified
    /// in arg1 into arg0 portion of data.\
    /// 1: Copy data from arg0 portion of data into the
    /// memory location specified in arg1.
    pub _, set_write: 16;
    /// These bits are reserved for target-specific uses.
    pub _, set_target_specific: 15, 14;
}

impl From<AccessMemoryCommand> for u32 {
    fn from(register: AccessMemoryCommand) -> Self {
        let mut reg = register;
        reg.set_cmd_type(2);
        reg.0
    }
}

impl From<u32> for AccessMemoryCommand {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

memory_mapped_bitfield_register! { pub struct Sbaddress0(pub u32); 0x39, "sbaddress0", impl From; }
memory_mapped_bitfield_register! { pub struct Sbaddress1(pub u32); 0x3a, "sbaddress1", impl From; }
memory_mapped_bitfield_register! { pub struct Sbaddress2(pub u32); 0x3b, "sbaddress2", impl From; }
memory_mapped_bitfield_register! { pub struct Sbaddress3(pub u32); 0x37, "sbaddress3", impl From; }

memory_mapped_bitfield_register! { pub struct Sbdata0(pub u32); 0x3c, "sbdata0", impl From; }
memory_mapped_bitfield_register! { pub struct Sbdata1(pub u32); 0x3d, "sbdata1", impl From; }
memory_mapped_bitfield_register! { pub struct Sbdata2(pub u32); 0x3e, "sbdata2", impl From; }
memory_mapped_bitfield_register! { pub struct Sbdata3(pub u32); 0x3f, "sbdata3", impl From; }

memory_mapped_bitfield_register! { pub struct Confstrptr0(pub u32); 0x19, "confstrptr0", impl From; }
memory_mapped_bitfield_register! { pub struct Confstrptr1(pub u32); 0x1a, "confstrptr1", impl From; }
memory_mapped_bitfield_register! { pub struct Confstrptr2(pub u32); 0x1b, "confstrptr2", impl From; }
memory_mapped_bitfield_register! { pub struct Confstrptr3(pub u32); 0x1c, "confstrptr3", impl From; }

#[cfg(test)]
mod tests {
    use super::{
        HartIsa, MemoryAccessConfig, MemoryAccessMethod, RiscvBusAccess,
        RiscvCommunicationInterface, RiscvCommunicationInterfaceState,
    };
    use crate::architecture::riscv::dtm::fake_dtm::FakeDebugModule;
    use crate::core::CommonCoreState;
    use probe_rs_target::{RiscvMemoryAccessMethod, RiscvMemoryAccessOverride};

    fn count_harts(debug_module: FakeDebugModule) -> u32 {
        let mut state = RiscvCommunicationInterfaceState::new();
        let mut core = CommonCoreState::default();
        let mut interface =
            RiscvCommunicationInterface::new(Box::new(debug_module), &mut state, &mut core);
        interface.enter_debug_mode().unwrap();
        interface.num_harts()
    }

    #[test]
    fn counts_harts_that_fill_hartsel() {
        assert_eq!(count_harts(FakeDebugModule::new(1, 2, true)), 2);
    }

    #[test]
    fn search_stops_at_the_first_nonexistent_hart() {
        assert_eq!(count_harts(FakeDebugModule::new(20, 3, true)), 3);
    }

    #[test]
    fn wide_hartsel_without_anynonexistent_has_one_hart() {
        assert_eq!(count_harts(FakeDebugModule::new(20, 1, false)), 1);
    }

    #[test]
    fn target_override_selects_method_in_range() {
        let mut config = MemoryAccessConfig::default();
        config.set_default_method(RiscvBusAccess::A8, MemoryAccessMethod::SystemBus);
        config.set_default_method(RiscvBusAccess::A32, MemoryAccessMethod::SystemBus);
        config.set_target_overrides(&[RiscvMemoryAccessOverride {
            range: 0x0..0x10000,
            method: RiscvMemoryAccessMethod::ProgramBuffer,
        }]);

        for access in [RiscvBusAccess::A8, RiscvBusAccess::A32] {
            assert_eq!(
                config.method(0x1000, access),
                MemoryAccessMethod::ProgramBuffer
            );
            assert_eq!(
                config.method(0x10000, access),
                MemoryAccessMethod::SystemBus
            );
            assert_eq!(
                config.range_method(0xfff0..0x10010, access),
                MemoryAccessMethod::ProgramBuffer
            );
            assert_eq!(
                config.range_method(0x2000_0000..0x2000_0100, access),
                MemoryAccessMethod::SystemBus
            );
        }
    }

    #[test]
    fn target_overrides_survive_reset() {
        let mut config = MemoryAccessConfig::default();
        config.set_target_overrides(&[RiscvMemoryAccessOverride {
            range: 0x4000_0000..0x4000_1000,
            method: RiscvMemoryAccessMethod::ProgramBuffer,
        }]);
        config.set_region_override(
            RiscvBusAccess::A32,
            0x5000_0000..0x5000_1000,
            MemoryAccessMethod::AbstractCommand,
        );
        config.reset();
        config.set_default_method(RiscvBusAccess::A32, MemoryAccessMethod::SystemBus);

        assert_eq!(
            config.method(0x4000_0010, RiscvBusAccess::A32),
            MemoryAccessMethod::ProgramBuffer
        );
        // Overrides that did not come from the target description are dropped.
        assert_eq!(
            config.method(0x5000_0010, RiscvBusAccess::A32),
            MemoryAccessMethod::SystemBus
        );
    }

    #[test]
    fn hart_isa_from_rv32_misa() {
        // RV32IMAC
        let isa = HartIsa::from_misa(0x4000_1105).unwrap();
        assert_eq!(isa.xlen, Some(32));
        for extension in ['I', 'M', 'A', 'C'] {
            assert!(isa.has_extension(extension));
        }
        assert!(!isa.has_extension('F'));
    }

    #[test]
    fn hart_isa_from_rv64_misa() {
        // RV64IMAFDC with S and U modes
        let isa = HartIsa::from_misa(0x8000_0000_0014_112d).unwrap();
        assert_eq!(isa.xlen, Some(64));
        assert!(isa.has_extension('d'));
        assert!(isa.has_extension('S'));
    }

    #[test]
    fn hart_isa_from_rv64_misa_low_word() {
        let isa = HartIsa::from_misa(0x0014_112d).unwrap();
        assert_eq!(isa.xlen, None);
        assert!(isa.has_extension('F'));
    }

    #[test]
    fn hart_isa_prefers_rv32_mxl_over_upper_bits() {
        let isa = HartIsa::from_misa(0xdead_beef_4000_1105).unwrap();
        assert_eq!(isa.xlen, Some(32));
        assert_eq!(isa.extensions, 0x1105);
    }

    #[test]
    fn hart_isa_without_misa() {
        assert_eq!(HartIsa::from_misa(0), None);
    }
}
