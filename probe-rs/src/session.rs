use probe_rs_target::ScanMode;

use crate::{
    Core, CoreType, Error,
    architecture::{
        arm::{
            ArmError, DapAccess, FullyQualifiedApAddress, SwoAccess, SwoConfig, SwoReader,
            communication_interface::{ArmDebugInterface, SwdSequence},
            component::{TraceSink, get_arm_components},
            dp::{DpAddress, DpRegisterAddress},
            memory::{ArmMemoryInterface, CoresightComponent},
            sequences::{ArmDebugSequence, DefaultArmSequence},
        },
        riscv::{
            communication_interface::{
                RiscvCommunicationInterface, RiscvDebugInterfaceState, RiscvError,
            },
            dtm::mem_ap_dtm::MemApDtm,
        },
        xtensa::communication_interface::{
            XtensaCommunicationInterface, XtensaDebugInterfaceState, XtensaError,
        },
    },
    config::{
        DebugSequence, MemoryApExt, RegistryError, Target, TargetSelector, registry::Registry,
    },
    core::{Architecture, CombinedCoreState, CommonCoreState},
    flashing::FlashError,
    memory_port::MemoryAccessPort,
    probe::{
        AttachMethod, BitSequence, CjtagActivation, DebugProbe, DebugProbeError, HeldReset, Probe,
        ProbeCreationError, ResetAssertion, WireProtocol, list::Lister,
    },
};
use std::collections::BTreeSet;
use std::ops::DerefMut;
use std::{fmt, sync::Arc, time::Duration};

/// The `Session` struct represents an active debug session.
///
/// ## Creating a session
/// The session can be created by calling the [Session::auto_attach()] function,
/// which tries to automatically select a probe, and then connect to the target.
///
/// For more control, the [Probe::attach()] and [Probe::attach_under_reset()]
/// methods can be used to open a `Session` from a specific [Probe].
///
/// # Usage
/// The Session is the common handle that gives a user exclusive access to an active probe.
/// You can create and share a session between threads to enable multiple stakeholders (e.g. GDB and RTT) to access the target taking turns, by using `Arc<FairMutex<Session>>`.
///
/// If you do so, make sure that both threads sleep in between tasks such that other stakeholders may take their turn.
///
/// To get access to a single [Core] from the `Session`, the [Session::core()] method can be used.
/// Please see the [Session::core()] method for more usage guidelines.
///
#[derive(Debug)]
pub struct Session {
    target: Target,
    interfaces: ArchitectureInterface,
    cores: Vec<CombinedCoreState>,
    configured_trace_sink: Option<TraceSink>,
    memory_map_detected: bool,
}

/// The `SessionConfig` struct is used to configure a new `Session` during auto-attach.
///
/// ## Configuring auto attach
/// The SessionConfig can be used to control the behavior of the auto-attach function.
/// It should be used in the [Session::auto_attach()] method.
/// This includes setting the speed of the probe and the protocol to use, as well as the permissions.
///
#[derive(Default, Debug)]
pub struct SessionConfig {
    /// Debug permissions
    pub permissions: Permissions,
    /// Speed of the WireProtocol in kHz
    pub speed: Option<u32>,
    /// WireProtocol to use
    pub protocol: Option<WireProtocol>,
}

enum JtagInterface {
    // The states are boxed, because they are much larger than the `Unknown` variant.
    Riscv(Box<RiscvDebugInterfaceState>),
    Xtensa(Box<XtensaDebugInterfaceState>),
    Unknown,
}

impl JtagInterface {
    /// Returns the debug module's intended architecture.
    fn architecture(&self) -> Option<Architecture> {
        match self {
            JtagInterface::Riscv(_) => Some(Architecture::Riscv),
            JtagInterface::Xtensa(_) => Some(Architecture::Xtensa),
            JtagInterface::Unknown => None,
        }
    }
}

impl fmt::Debug for JtagInterface {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            JtagInterface::Riscv(_) => f.write_str("Riscv(..)"),
            JtagInterface::Xtensa(_) => f.write_str("Xtensa(..)"),
            JtagInterface::Unknown => f.write_str("Unknown"),
        }
    }
}

// TODO: this is somewhat messy because I omitted separating the Probe out of the ARM interface.
enum ArchitectureInterface {
    Arm(Box<dyn ArmDebugInterface + 'static>),
    /// ARM DAP with RISC-V cores reachable via mem-AP (e.g. RP2350).
    ArmWithRiscv {
        arm: Box<dyn ArmDebugInterface + 'static>,
        /// Per core_id: Some((ap, state)) for RISC-V cores over mem-AP, None otherwise.
        riscv_mem_ap_cores: Vec<Option<(FullyQualifiedApAddress, RiscvDebugInterfaceState)>>,
    },
    Jtag(Probe, Vec<JtagInterface>),
}

impl fmt::Debug for ArchitectureInterface {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ArchitectureInterface::Arm(_) => f.write_str("ArchitectureInterface::Arm(..)"),
            ArchitectureInterface::ArmWithRiscv { .. } => {
                f.write_str("ArchitectureInterface::ArmWithRiscv { .. }")
            }
            ArchitectureInterface::Jtag(_, ifaces) => f
                .debug_tuple("ArchitectureInterface::Jtag(..)")
                .field(ifaces)
                .finish(),
        }
    }
}

impl ArchitectureInterface {
    fn attach<'probe, 'target: 'probe>(
        &'probe mut self,
        target: &'probe mut Target,
        combined_state: &'probe mut CombinedCoreState,
    ) -> Result<Core<'probe>, Error> {
        match self {
            ArchitectureInterface::Arm(interface) => combined_state.attach_arm(target, interface),
            ArchitectureInterface::ArmWithRiscv {
                arm,
                riscv_mem_ap_cores,
            } => {
                let core_id = combined_state.id();
                if let Some(Some((ap, state))) = riscv_mem_ap_cores.get_mut(core_id) {
                    let memory = arm.memory_interface(ap).map_err(Error::Arm)?;
                    let dtm = Box::new(MemApDtm::new(memory));
                    let state = &mut state.interface_state;
                    combined_state.attach_riscv(target, |core| {
                        let interface = RiscvCommunicationInterface::new(dtm, state, core);
                        Ok(interface)
                    })
                } else {
                    combined_state.attach_arm(target, arm)
                }
            }
            ArchitectureInterface::Jtag(probe, ifaces) => {
                let idx = combined_state.jtag_tap_index();
                if let Some(mut chain) = probe.try_as_jtag_chain() {
                    chain.select(idx)?;
                }
                match &mut ifaces[idx] {
                    JtagInterface::Riscv(state) => {
                        let factory = probe.try_get_riscv_interface_builder()?;
                        let target: &Target = target;
                        combined_state.attach_riscv(target, move |core| {
                            let interface = factory.attach_auto(target, state, core)?;
                            Ok(interface)
                        })
                    }
                    JtagInterface::Xtensa(state) => {
                        combined_state.attach_xtensa(target, move |core| {
                            let interface = probe.try_get_xtensa_interface(state, core)?;
                            Ok(interface)
                        })
                    }
                    JtagInterface::Unknown => {
                        unreachable!(
                            "Tried to attach to unknown interface {idx}. This should never happen."
                        )
                    }
                }
            }
        }
    }
}

impl Session {
    /// Open a new session with a given debug target.
    pub(crate) fn new(
        probe: Probe,
        target: TargetSelector,
        attach_method: AttachMethod,
        permissions: Permissions,
        registry: &Registry,
    ) -> Result<Self, Error> {
        let (probe, target) = get_target_from_selector(target, attach_method, probe, registry)?;

        let cores = target
            .cores
            .iter()
            .enumerate()
            .map(|(id, core)| {
                CombinedCoreState::new(
                    id,
                    core.core_access_options.clone(),
                    &target,
                    core.core_type,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Use ARM DAP path when the target connects via SWD/DAP: either ARM cores or RISC-V cores
        // over mem-AP (e.g. RP235x_riscv).
        let mut session = if target.uses_arm_debug_interface() {
            Self::attach_arm_debug_interface(probe, target, attach_method, permissions, cores)?
        } else {
            Self::attach_jtag(probe, target, attach_method, permissions, cores)?
        };

        session.clear_all_hw_breakpoints()?;

        Ok(session)
    }

    fn attach_arm_debug_interface(
        mut probe: Probe,
        target: Target,
        attach_method: AttachMethod,
        permissions: Permissions,
        cores: Vec<CombinedCoreState>,
    ) -> Result<Self, Error> {
        let default_core = target.default_core();

        let default_memory_ap = default_core.memory_ap().ok_or_else(|| {
            Error::Other(format!(
                "Unable to connect to core {default_core:?}, no memory AP configured"
            ))
        })?;

        let default_dp = default_memory_ap.dp();

        // Use ARM sequence for DAP operations (unlock, reset). For RISC-V-over-mem-AP targets
        // (e.g. RP235x_riscv) the target's debug_sequence is Riscv; use default ARM sequence.
        let sequence_handle = match &target.debug_sequence {
            DebugSequence::Arm(sequence) => sequence.clone(),
            DebugSequence::Riscv(_) => DefaultArmSequence::create(),
            _ => unreachable!("DAP path only used for ARM or RISC-V-over-mem-AP targets"),
        };

        if probe.protocol().is_some_and(WireProtocol::is_jtag) && !target.jtag_reaches_any_core() {
            return Err(Error::NoCoreOnJtagScanChain(target.name.clone()));
        }

        let assertion = if AttachMethod::UnderReset == attach_method {
            let _span = tracing::debug_span!("Asserting hardware reset").entered();
            Some(probe.assert_reset(&*sequence_handle)?)
        } else {
            None
        };
        // An error before `reset_hardware_deassert` below drops the guard, which releases nRESET.
        let mut probe = HeldReset::new(probe, assertion);

        if let Some(jtag) = target.jtag.as_ref()
            && let Some(scan_chain) = jtag.scan_chain.clone()
            && let Some(mut chain) = probe.try_as_jtag_chain()
        {
            // CMSIS-DAP's `configure_jtag` reads only the expected chain, forced or not.
            chain.set_expected(&scan_chain);
            if jtag.force_scan_chain {
                chain.set_chain(&scan_chain);
            }
        }

        probe.attach_to_unspecified()?;
        if probe.protocol().is_some_and(WireProtocol::is_jtag)
            && let Some(mut chain) = probe.try_as_jtag_chain()
            && let Ok(_) = chain.scan_chain()
            && !chain.chain().is_empty()
        {
            for core in &cores {
                chain.select(core.jtag_tap_index())?;
            }
        }

        let mut interface =
            probe.try_map(|probe| probe.try_into_arm_debug_interface(sequence_handle.clone()))?;

        interface.select_debug_port(default_dp)?;

        let unlock_span = tracing::debug_span!("debug_device_unlock").entered();

        // Enable debug mode
        let unlock_res =
            sequence_handle.debug_device_unlock(&mut **interface, &default_memory_ap, &permissions);
        drop(unlock_span);

        match unlock_res {
            Ok(()) => (),
            // In case this happens after unlock. Try to re-attach the probe once.
            Err(ArmError::ReAttachRequired) => {
                Self::reattach_arm_interface(&mut interface, &sequence_handle)?;
            }
            Err(e) => return Err(Error::Arm(e)),
        }

        if attach_method == AttachMethod::UnderReset {
            {
                for core in &cores {
                    if core.is_arm_core() {
                        match core.arm_reset_catch_set(&mut **interface) {
                            // A core without an AP, for example one that is not powered or
                            // booted yet, cannot catch the reset. Attach reports it disabled.
                            Err(Error::Arm(ArmError::ApDoesNotExist(_))) => {}
                            result => result?,
                        }
                    }
                }

                let reset_hardware_deassert =
                    tracing::debug_span!("reset_hardware_deassert").entered();

                // A timeout here indicates that the reset pin is probably not properly connected.
                if let Err(e) =
                    sequence_handle.reset_hardware_deassert(&mut **interface, &default_memory_ap)
                {
                    if matches!(e, ArmError::Timeout) {
                        tracing::warn!(
                            "Timeout while deasserting hardware reset pin. This indicates that the reset pin is not properly connected. Please check your hardware setup."
                        );
                    }

                    return Err(e.into());
                }
                drop(reset_hardware_deassert);
            }
            let mut interface = interface.into_inner();

            // Now that hardware reset is de-asserted, for each core, setup debugging.
            // (Some chips keep cores in power-down under hardware-reset.)
            for core in &cores {
                if core.is_arm_core() {
                    core.enable_arm_debug(&mut *interface)?;
                }
            }

            let interfaces = Self::build_arm_interfaces(&target, interface)?;
            let mut session = Session {
                target,
                interfaces,
                cores,
                configured_trace_sink: None,
                memory_map_detected: false,
            };

            {
                // Wait for the core to be halted. The core should be
                // halted because we set the `reset_catch` earlier, which
                // means that the core should stop when coming out of reset.
                // Non-ARM cores (e.g. RISC-V over mem-AP) did not use reset catch; skip this path.

                for core_id in 0..session.cores.len() {
                    if !session.cores[core_id].is_arm_core() {
                        continue;
                    }
                    let mut core = match session.core(core_id) {
                        Err(Error::CoreDisabled(_)) => continue,
                        result => result.inspect_err(|e| {
                            tracing::error!("Unable to get core {core_id}: {e}")
                        })?,
                    };

                    core.wait_for_core_halted(Duration::from_millis(100))
                        .inspect_err(|e| {
                            tracing::error!("Unable to wait for {core_id} halted: {e}")
                        })?;

                    core.reset_catch_clear().inspect_err(|e| {
                        tracing::error!("Unable to clear catch for {core_id} : {e}")
                    })?;
                }
            }

            Ok(session)
        } else {
            let mut interface = interface.into_inner();
            // For each core, setup debugging
            for core in &cores {
                if core.is_arm_core() {
                    core.enable_arm_debug(&mut *interface)?;
                }
            }

            let interfaces = Self::build_arm_interfaces(&target, interface)?;
            Ok(Session {
                target,
                interfaces,
                cores,
                configured_trace_sink: None,
                memory_map_detected: false,
            })
        }
    }

    /// Returns `Arm(interface)` for a normal Arm system, or `ArmWithRiscv { .. }` if the target has
    /// RISC-V cores reachable via mem-AP (like on RP235x).
    fn build_arm_interfaces(
        target: &Target,
        interface: Box<dyn ArmDebugInterface + 'static>,
    ) -> Result<ArchitectureInterface, Error> {
        use probe_rs_target::Architecture;
        let mut riscv_mem_ap_cores: Vec<
            Option<(FullyQualifiedApAddress, RiscvDebugInterfaceState)>,
        > = target
            .cores
            .iter()
            .map(|core| {
                if core.core_type.architecture() == Architecture::Riscv {
                    core.memory_ap()
                        .map(|ap| (ap, RiscvDebugInterfaceState::new(Box::new(()))))
                } else {
                    None
                }
            })
            .collect();
        let has_riscv_mem_ap = riscv_mem_ap_cores.iter().any(Option::is_some);
        if has_riscv_mem_ap {
            let mut arm = interface;
            for (ap, state) in riscv_mem_ap_cores.iter_mut().flatten() {
                let memory = arm.memory_interface(ap).map_err(Error::Arm)?;
                let dtm = MemApDtm::new(memory);
                let mut core = CommonCoreState::default();
                let mut iface = RiscvCommunicationInterface::new(
                    Box::new(dtm),
                    &mut state.interface_state,
                    &mut core,
                );
                iface.enter_debug_mode().map_err(Error::Riscv)?;
            }
            Ok(ArchitectureInterface::ArmWithRiscv {
                arm,
                riscv_mem_ap_cores,
            })
        } else {
            Ok(ArchitectureInterface::Arm(interface))
        }
    }

    fn attach_jtag(
        mut probe: Probe,
        target: Target,
        _attach_method: AttachMethod,
        _permissions: Permissions,
        cores: Vec<CombinedCoreState>,
    ) -> Result<Self, Error> {
        // While we still don't support mixed architectures
        // (they'd need per-core debug sequences), we can at least
        // handle most of the setup in the same way.
        if let Some(jtag) = target.jtag.as_ref() {
            if let Some(scan_chain) = jtag.scan_chain.clone()
                && let Some(mut chain) = probe.try_as_jtag_chain()
            {
                if jtag.force_scan_chain {
                    // Bypass JTAG auto-detection entirely; use the scan chain from the target YAML.
                    // This is required for targets whose TAP does not respond to the standard IDCODE
                    // DR scan (e.g., some RISC-V cores during early power-up).
                    chain.set_chain(&scan_chain);
                } else {
                    chain.set_expected(&scan_chain);
                }
            }

            match jtag.scan_mode {
                ScanMode::Oscan1 => {
                    probe.select_protocol(WireProtocol::CJtag(CjtagActivation::Long))?;
                }
                ScanMode::Oscan1Short => {
                    probe.select_protocol(WireProtocol::CJtag(CjtagActivation::Short))?;
                }
                _ => {}
            }
        }

        probe.attach_to_unspecified()?;
        if let Some(mut chain) = probe.try_as_jtag_chain()
            && let Ok(_) = chain.scan_chain()
            && !chain.chain().is_empty()
        {
            for core in &cores {
                chain.select(core.jtag_tap_index())?;
            }
        }

        // We try to guess the TAP number. Normally we trust the scan chain, but some probes are
        // only quasi-JTAG (wch-link), so we'll have to work with at least 1, but if we're guessing
        // we can also use the highest number specified in the target YAML.

        // FIXME: This is terribly JTAG-specific. Since we don't really support anything else yet,
        // it should be fine for now.
        let highest_idx = cores.iter().map(|c| c.jtag_tap_index()).max().unwrap_or(0);
        let tap_count = if let Some(mut chain) = probe.try_as_jtag_chain() {
            match chain.scan_chain() {
                Ok(_) => chain.chain().len().max(highest_idx + 1),
                Err(_) => highest_idx + 1,
            }
        } else {
            highest_idx + 1
        };
        let mut interfaces = std::iter::repeat_with(|| JtagInterface::Unknown)
            .take(tap_count)
            .collect::<Vec<_>>();

        // Create a new interface by walking through the cores and initialising the TAPs that
        // we find mentioned.
        for core in cores.iter() {
            let iface_idx = core.jtag_tap_index();

            let core_arch = core.core_type().architecture();

            if let Some(debug_arch) = interfaces[iface_idx].architecture() {
                if core_arch == debug_arch {
                    // Already initialised.
                    continue;
                }
                return Err(Error::Probe(DebugProbeError::Other(format!(
                    "{core_arch:?} core can not be mixed with a {debug_arch:?} debug module.",
                ))));
            }

            interfaces[iface_idx] = match core_arch {
                Architecture::Riscv => {
                    let state = Self::riscv_interface_state(&mut probe, &target, iface_idx)?;
                    JtagInterface::Riscv(Box::new(state))
                }
                Architecture::Xtensa => {
                    JtagInterface::Xtensa(Box::new(core.xtensa_interface_state()?))
                }
                _ => {
                    return Err(Error::Probe(DebugProbeError::Other(format!(
                        "Unsupported core architecture {core_arch:?}",
                    ))));
                }
            };
        }

        let interfaces = ArchitectureInterface::Jtag(probe, interfaces);

        let mut session = Session {
            target,
            interfaces,
            cores,
            configured_trace_sink: None,
            memory_map_detected: false,
        };

        // Connect to the cores
        match session.target.debug_sequence.clone() {
            DebugSequence::Xtensa(_) => {}

            DebugSequence::Riscv(sequence) => {
                for core_id in 0..session.cores.len() {
                    sequence.on_connect(&mut session.get_riscv_interface(core_id)?)?;
                }
            }
            _ => unreachable!("Other architectures should have already been handled"),
        };

        Ok(session)
    }

    /// Connects to the RISC-V debug module behind JTAG TAP `tap`.
    fn riscv_interface_state(
        probe: &mut Probe,
        target: &Target,
        tap: usize,
    ) -> Result<RiscvDebugInterfaceState, Error> {
        // The interface talks to the selected TAP.
        if let Some(mut chain) = probe.try_as_jtag_chain() {
            chain.select(tap)?;
        }
        let factory = probe.try_get_riscv_interface_builder()?;
        let mut state = factory.create_state();
        let mut core = CommonCoreState::default();
        factory
            .attach_auto(target, &mut state, &mut core)?
            .enter_debug_mode()?;
        Ok(state)
    }

    /// Automatically open a probe with the given session config.
    fn auto_probe(session_config: &SessionConfig) -> Result<Probe, Error> {
        // Get a list of all available debug probes.
        let lister = Lister::new();

        let probes = lister.list_all();

        // Use the first probe found.
        let mut probe = probes
            .first()
            .ok_or(Error::Probe(DebugProbeError::ProbeCouldNotBeCreated(
                ProbeCreationError::NotFound,
            )))?
            .open()?;

        // If the caller has specified speed or protocol in SessionConfig, set them
        if let Some(speed) = session_config.speed {
            probe.set_speed(speed)?;
        }

        if let Some(protocol) = session_config.protocol {
            probe.select_protocol(protocol)?;
        }
        Ok(probe)
    }

    /// Automatically creates a session with the first connected probe found.
    #[tracing::instrument(skip(target))]
    pub fn auto_attach(
        target: impl Into<TargetSelector>,
        session_config: SessionConfig,
    ) -> Result<Session, Error> {
        // Attach to a chip.
        Self::auto_probe(&session_config)?.attach(target, session_config.permissions)
    }

    /// Automatically creates a session with the first connected probe found
    /// using the registry that was provided.
    #[tracing::instrument(skip(target, registry))]
    pub fn auto_attach_with_registry(
        target: impl Into<TargetSelector>,
        session_config: SessionConfig,
        registry: &Registry,
    ) -> Result<Session, Error> {
        // Attach to a chip.
        Self::auto_probe(&session_config)?.attach_with_registry(
            target,
            session_config.permissions,
            registry,
        )
    }

    /// Lists the available cores with their number and their type.
    pub fn list_cores(&self) -> Vec<(usize, CoreType)> {
        self.cores.iter().map(|t| (t.id(), t.core_type())).collect()
    }

    /// Get access to the session when all cores are halted.
    ///
    /// Any previously running cores will be resumed once the closure is executed.
    pub fn halted_access<R>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<R, Error>,
    ) -> Result<R, Error> {
        let mut resume_state = vec![];
        for (core, _) in self.list_cores() {
            let mut c = match self.core(core) {
                Err(Error::CoreDisabled(_)) => continue,
                other => other?,
            };
            if c.core_halted()? {
                tracing::info!("Core {core} already halted");
            } else {
                tracing::info!("Halting core {core}...");
                resume_state.push(core);
                c.halt(Duration::from_millis(100))?;
            }
        }

        let r = f(self);

        for core in resume_state {
            tracing::debug!("Resuming core...");
            self.core(core)?.run()?;
        }

        r
    }

    fn interface_idx(&self, core: usize) -> Result<usize, Error> {
        self.cores
            .get(core)
            .map(|c| c.jtag_tap_index())
            .ok_or(Error::CoreNotFound(core))
    }

    /// Attaches to a memory access port with the given index number.
    pub fn memory_access_port(&mut self, index: usize) -> Result<MemoryAccessPort<'_>, Error> {
        let memory_port = self
            .target
            .memory_ports
            .get(index)
            .ok_or(Error::MemoryAccessPortNotFound(index))?;
        match &mut self.interfaces {
            ArchitectureInterface::Arm(arm_debug_interface) => {
                let memory_ap = memory_port
                    .memory_ap()
                    .ok_or(Error::MemoryAccessPortNotFound(index))?;
                let memory_interface = arm_debug_interface.memory_interface(&memory_ap)?;
                Ok(MemoryAccessPort::new_for_arm_memory_interface(
                    index,
                    &memory_port.name,
                    memory_interface,
                ))
            }
            ArchitectureInterface::Jtag(_, _) => Err(Error::NotImplemented(
                "Memory port access on RISC-V and Xtensa",
            )),
            ArchitectureInterface::ArmWithRiscv {
                arm: _,
                riscv_mem_ap_cores: _,
            } => Err(Error::NotImplemented(
                "Memory port access on ARM with RiscV",
            )),
        }
    }

    /// Attaches to the core with the given number.
    ///
    /// ## Usage
    /// Every time you want to perform an operation on the chip, you need to get the Core handle with the [Session::core()] method. This [Core] handle is merely a view into the core and provides a convenient API surface.
    ///
    /// All the state is stored in the [Session] handle.
    ///
    /// The first time you call [Session::core()] for a specific core, it will run the attach/init sequences and return a handle to the [Core].
    ///
    /// Every subsequent call is a no-op. It simply returns the handle for the user to use in further operations without calling any int sequences again.
    ///
    /// It is strongly advised to never store the [Core] handle for any significant duration! Free it as fast as possible such that other stakeholders can have access to the [Core] too.
    ///
    /// The idea behind this is: You need the smallest common denominator which you can share between threads. Since you sometimes need the [Core], sometimes the [Probe] or sometimes the [Target], the [Session] is the only common ground and the only handle you should actively store in your code.
    //
    // By design, this is called frequently in a session, therefore we limit tracing level to "trace" to avoid spamming the logs.
    #[tracing::instrument(level = "trace", skip(self), name = "attach_to_core")]
    pub fn core(&mut self, core_index: usize) -> Result<Core<'_>, Error> {
        let combined_state = self
            .cores
            .get_mut(core_index)
            .ok_or(Error::CoreNotFound(core_index))?;

        self.interfaces
            .attach(&mut self.target, combined_state)
            .map_err(|e| {
                if matches!(
                    e,
                    Error::Arm(ArmError::CoreDisabled)
                        | Error::Xtensa(XtensaError::CoreDisabled)
                        | Error::Riscv(RiscvError::HartUnavailable),
                ) {
                    // If the core is disabled, we can't attach to it.
                    // We can't do anything about it, so we just translate
                    // and return the error.
                    // We'll retry at the next call.
                    Error::CoreDisabled(core_index)
                } else {
                    e
                }
            })
    }

    /// Read available trace data from the specified data sink.
    ///
    /// This method is only supported for ARM-based targets, and will
    /// return [ArmError::ArchitectureRequired] otherwise.
    #[tracing::instrument(skip(self))]
    pub fn read_trace_data(&mut self) -> Result<Vec<u8>, ArmError> {
        let sink = self
            .configured_trace_sink
            .as_ref()
            .ok_or(ArmError::TracingUnconfigured)?;

        match sink {
            TraceSink::Swo(_) => {
                let interface = self.get_arm_interface()?;
                interface.read_swo()
            }

            TraceSink::Tpiu(_) => {
                panic!("Probe-rs does not yet support reading parallel trace ports");
            }

            TraceSink::TraceMemory => {
                let components = self.get_arm_components(DpAddress::Default)?;
                let interface = self.get_arm_interface()?;
                crate::architecture::arm::component::read_trace_memory(interface, &components)
            }
        }
    }

    /// Returns an implementation of [std::io::Read] that wraps [SwoAccess::read_swo].
    ///
    /// The implementation buffers all available bytes from
    /// [SwoAccess::read_swo] on each [std::io::Read::read],
    /// minimizing the chance of a target-side overflow event on which
    /// trace packets are lost.
    ///
    /// [SwoAccess::read_swo]: crate::architecture::arm::swo::SwoAccess
    pub fn swo_reader(&mut self) -> Result<SwoReader<'_>, Error> {
        let interface = self.get_arm_interface()?;
        Ok(SwoReader::new(interface))
    }

    /// Get the Arm probe interface.
    pub fn get_arm_interface(&mut self) -> Result<&mut dyn ArmDebugInterface, ArmError> {
        let interface = match &mut self.interfaces {
            ArchitectureInterface::Arm(state) => state.deref_mut(),
            ArchitectureInterface::ArmWithRiscv { arm, .. } => arm.deref_mut(),
            ArchitectureInterface::Jtag(..) => return Err(ArmError::NoArmTarget),
        };

        Ok(interface)
    }

    /// Get the RISC-V probe interface.
    ///
    /// Selects the hart of the core. If the hart is not available, access can fail or reach the hart
    /// that is still selected.
    pub fn get_riscv_interface(
        &mut self,
        core_id: usize,
    ) -> Result<RiscvCommunicationInterface<'_>, Error> {
        // Get tap_idx first so its borrow of self ends before we borrow self.interfaces.
        let tap_idx = self.interface_idx(core_id)?;
        let core = &mut self.cores[core_id];
        let hart = core.hart_id().ok_or(RiscvError::NoRiscvTarget)?;
        let core = core.common_mut();
        let mut interface = match &mut self.interfaces {
            ArchitectureInterface::ArmWithRiscv {
                arm,
                riscv_mem_ap_cores,
            } => {
                if let Some(Some((ap, state))) = riscv_mem_ap_cores.get_mut(core_id) {
                    let memory = arm.memory_interface(ap).map_err(Error::Arm)?;
                    let dtm = MemApDtm::new(memory);
                    let state = &mut state.interface_state;
                    RiscvCommunicationInterface::new(Box::new(dtm), state, core)
                } else {
                    return Err(RiscvError::NoRiscvTarget.into());
                }
            }
            ArchitectureInterface::Jtag(probe, ifaces) => {
                if let Some(mut chain) = probe.try_as_jtag_chain() {
                    chain.select(tap_idx)?;
                }
                if let JtagInterface::Riscv(state) = &mut ifaces[tap_idx] {
                    let factory = probe.try_get_riscv_interface_builder()?;
                    factory.attach_auto(&self.target, state, core)?
                } else {
                    return Err(RiscvError::NoRiscvTarget.into());
                }
            }
            ArchitectureInterface::Arm(_) => return Err(RiscvError::NoRiscvTarget.into()),
        };

        match interface.select_own_hart(hart) {
            Ok(()) => {}
            Err(RiscvError::HartUnavailable) => tracing::debug!("Hart {hart} is not available"),
            Err(error) => return Err(error.into()),
        }
        Ok(interface)
    }

    /// Get the Xtensa probe interface.
    pub fn get_xtensa_interface(
        &mut self,
        core_id: usize,
    ) -> Result<XtensaCommunicationInterface<'_>, Error> {
        let tap_idx = self.interface_idx(core_id)?;
        if let ArchitectureInterface::Jtag(probe, ifaces) = &mut self.interfaces {
            if let Some(mut chain) = probe.try_as_jtag_chain() {
                chain.select(tap_idx)?;
            }
            if let JtagInterface::Xtensa(state) = &mut ifaces[tap_idx] {
                let core = self.cores[core_id].common_mut();
                let interface = probe.try_get_xtensa_interface(state, core)?;
                return Ok(interface);
            }
        }
        Err(XtensaError::NoXtensaTarget.into())
    }

    #[tracing::instrument(skip_all)]
    fn reattach_arm_interface(
        interface: &mut Box<dyn ArmDebugInterface>,
        debug_sequence: &Arc<dyn ArmDebugSequence>,
    ) -> Result<(), Error> {
        let current_dp = interface.current_debug_port();

        // In order to re-attach we need an owned instance to the interface
        // but we only have &mut. We can work around that by first creating
        // an instance of a Dummy and then swapping it out for the real one.
        // perform the re-attach and then swap it back.
        let mut tmp_interface: Box<dyn ArmDebugInterface> = Box::new(PlaceholderArmInterface);

        std::mem::swap(interface, &mut tmp_interface);

        tracing::debug!("Re-attaching Probe");
        let mut probe = tmp_interface.close();
        probe.detach()?;
        probe.attach_to_unspecified()?;

        let mut new_interface = probe
            .try_into_arm_debug_interface(debug_sequence.clone())
            .map_err(|(_, err)| err)?;

        if let Some(current_dp) = current_dp {
            new_interface.select_debug_port(current_dp)?;
        }
        // swap it back
        std::mem::swap(interface, &mut new_interface);

        tracing::debug!("Probe re-attached");
        Ok(())
    }

    /// This function can be used to set up an application which was flashed to RAM.
    pub fn prepare_running_on_ram(
        &mut self,
        vector_table_addr: u64,
        core_id: usize,
    ) -> Result<(), crate::Error> {
        match self.target.debug_sequence.clone() {
            DebugSequence::Arm(arm_debug_sequence) => {
                arm_debug_sequence.prepare_running_on_ram(self, vector_table_addr, core_id)
            }
            DebugSequence::Riscv(riscv_debug_sequence) => {
                riscv_debug_sequence.prepare_running_on_ram(self, vector_table_addr, core_id)
            }
            DebugSequence::Xtensa(xtensa_debug_sequence) => {
                xtensa_debug_sequence.prepare_running_on_ram(self, vector_table_addr, core_id)
            }
        }
    }

    /// Prepares the target before an image that boots from RAM is written.
    pub(crate) fn prepare_loading_to_ram(&mut self) -> Result<(), crate::Error> {
        match self.target.debug_sequence.clone() {
            DebugSequence::Arm(arm_debug_sequence) => {
                arm_debug_sequence.prepare_loading_to_ram(self)
            }
            DebugSequence::Riscv(riscv_debug_sequence) => {
                riscv_debug_sequence.prepare_loading_to_ram(self)
            }
            DebugSequence::Xtensa(xtensa_debug_sequence) => {
                xtensa_debug_sequence.prepare_loading_to_ram(self)
            }
        }
    }

    /// Updates the target's memory map with the regions that the debug sequence detects on
    /// the device. Only the first call in a session runs the detection.
    ///
    /// Call this before you create a flash loader with [`Target::flash_loader`].
    pub fn detect_memory_map(&mut self) -> Result<(), FlashError> {
        if self.memory_map_detected {
            return Ok(());
        }

        let mut memory_map = self.target.memory_map.clone();
        match self.target.debug_sequence.clone() {
            DebugSequence::Arm(sequence) => sequence.detect_memory_map(self, &mut memory_map)?,
            DebugSequence::Riscv(sequence) => sequence.detect_memory_map(self, &mut memory_map)?,
            DebugSequence::Xtensa(sequence) => sequence.detect_memory_map(self, &mut memory_map)?,
        }

        for region in memory_map
            .iter()
            .filter(|region| !self.target.memory_map.contains(region))
        {
            tracing::info!("Detected memory region: {region:#x?}");
        }
        self.target.memory_map = memory_map;
        self.memory_map_detected = true;

        Ok(())
    }

    /// Check if the connected device has a debug erase sequence defined
    pub fn has_sequence_erase_all(&self) -> bool {
        match &self.target.debug_sequence {
            DebugSequence::Arm(seq) => seq.debug_erase_sequence().is_some(),
            // Currently, debug_erase_sequence is ARM (and ATSAM) specific
            _ => false,
        }
    }

    /// Erase all flash memory using the Device's Debug Erase Sequence if any
    ///
    /// # Returns
    /// Ok(()) if the device provides a custom erase sequence and it succeeded.
    ///
    /// # Errors
    /// NotImplemented if no custom erase sequence exists
    /// Err(e) if the custom erase sequence failed
    pub fn sequence_erase_all(&mut self) -> Result<(), Error> {
        let interface_ref = match &mut self.interfaces {
            ArchitectureInterface::Arm(i) => i.deref_mut(),
            ArchitectureInterface::ArmWithRiscv { arm, .. } => arm.deref_mut(),
            ArchitectureInterface::Jtag(..) => {
                return Err(Error::NotImplemented(
                    "Debug Erase Sequence is not implemented for non-ARM targets.",
                ));
            }
        };

        let DebugSequence::Arm(ref debug_sequence) = self.target.debug_sequence else {
            unreachable!("This should never happen. Please file a bug if it does.");
        };

        let erase_sequence = debug_sequence
            .debug_erase_sequence()
            .ok_or(Error::Arm(ArmError::NotImplemented("Debug Erase Sequence")))?;

        tracing::info!("Trying Debug Erase Sequence");
        let erase_result = erase_sequence.erase_all(interface_ref);

        match erase_result {
            Ok(()) => (),
            // In case this happens after unlock. Try to re-attach the probe once.
            Err(ArmError::ReAttachRequired) => match &mut self.interfaces {
                ArchitectureInterface::Arm(interface) => {
                    Self::reattach_arm_interface(interface, debug_sequence)?;
                    for core_state in &self.cores {
                        core_state.enable_arm_debug(interface.deref_mut())?;
                    }
                }
                ArchitectureInterface::ArmWithRiscv { arm, .. } => {
                    Self::reattach_arm_interface(arm, debug_sequence)?;
                    for core_state in &self.cores {
                        core_state.enable_arm_debug(arm.deref_mut())?;
                    }
                }
                ArchitectureInterface::Jtag(..) => {}
            },
            Err(e) => return Err(Error::Arm(e)),
        }
        tracing::info!("Device Erased Successfully");
        Ok(())
    }

    /// Reads all the available ARM CoresightComponents of the currently attached target.
    ///
    /// This will recursively parse the Romtable of the attached target
    /// and create a list of all the contained components.
    pub fn get_arm_components(
        &mut self,
        dp: DpAddress,
    ) -> Result<Vec<CoresightComponent>, ArmError> {
        let interface = self.get_arm_interface()?;

        get_arm_components(interface, dp)
    }

    /// Get the target description of the connected target.
    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Returns the probe driver. Downcast it through [`Any`](std::any::Any) to use a specific
    /// driver's own API.
    ///
    /// Commands sent through it reach the probe after everything the session did before.
    /// Commands that reset or reconfigure the debug interface can invalidate the session's
    /// cached state. Reattach before further target access after such a command.
    pub fn driver_mut(&mut self) -> Option<&mut dyn DebugProbe> {
        match &mut self.interfaces {
            ArchitectureInterface::Arm(interface)
            | ArchitectureInterface::ArmWithRiscv { arm: interface, .. } => interface.driver_mut(),
            ArchitectureInterface::Jtag(probe, _) => Some(probe.driver_mut()),
        }
    }

    /// Configure the target and probe for serial wire view (SWV) tracing.
    pub fn setup_tracing(
        &mut self,
        core_index: usize,
        destination: TraceSink,
    ) -> Result<(), Error> {
        // Enable tracing on the target
        {
            let mut core = self.core(core_index)?;
            crate::architecture::arm::component::enable_tracing(&mut core)?;
        }

        let sequence_handle = match &self.target.debug_sequence {
            DebugSequence::Arm(sequence) => sequence.clone(),
            _ => unreachable!("Mismatch between architecture and sequence type!"),
        };

        let components = self.get_arm_components(DpAddress::Default)?;
        let interface = self.get_arm_interface()?;

        // Configure SWO on the probe when the trace sink is configured for a serial output. Note
        // that on some architectures, the TPIU is configured to drive SWO.
        match destination {
            TraceSink::Swo(ref config) => {
                interface.enable_swo(config)?;
            }
            TraceSink::Tpiu(ref config) => {
                interface.enable_swo(config)?;
            }
            TraceSink::TraceMemory => {}
        }

        sequence_handle.trace_start(interface, &components, &destination)?;
        crate::architecture::arm::component::setup_tracing(interface, &components, &destination)?;

        self.configured_trace_sink.replace(destination);

        Ok(())
    }

    /// Configure the target to stop emitting SWV trace data.
    #[tracing::instrument(skip(self))]
    pub fn disable_swv(&mut self, core_index: usize) -> Result<(), Error> {
        crate::architecture::arm::component::disable_swv(&mut self.core(core_index)?)
    }

    /// Begin tracing a memory address over SWV.
    pub fn add_swv_data_trace(&mut self, unit: usize, address: u32) -> Result<(), ArmError> {
        let components = self.get_arm_components(DpAddress::Default)?;
        let interface = self.get_arm_interface()?;
        crate::architecture::arm::component::add_swv_data_trace(
            interface,
            &components,
            unit,
            address,
        )
    }

    /// Stop tracing from a given SWV unit
    pub fn remove_swv_data_trace(&mut self, unit: usize) -> Result<(), ArmError> {
        let components = self.get_arm_components(DpAddress::Default)?;
        let interface = self.get_arm_interface()?;
        crate::architecture::arm::component::remove_swv_data_trace(interface, &components, unit)
    }

    /// Return the `Architecture` of the currently connected chip.
    /// For ArmWithRiscv (e.g. RP235x_riscv), returns the first core's architecture
    /// so that RISC-V-only targets report Riscv rather than Arm.
    pub fn architecture(&self) -> Architecture {
        match &self.interfaces {
            ArchitectureInterface::Arm(_) => Architecture::Arm,
            ArchitectureInterface::ArmWithRiscv { .. } => {
                self.target.cores[0].core_type.architecture()
            }
            ArchitectureInterface::Jtag(_, ifaces) => {
                if let JtagInterface::Riscv(_) = &ifaces[0] {
                    Architecture::Riscv
                } else {
                    Architecture::Xtensa
                }
            }
        }
    }

    /// Clears all hardware breakpoints on all cores
    pub fn clear_all_hw_breakpoints(&mut self) -> Result<(), Error> {
        self.halted_access(|session| {
            { 0..session.cores.len() }.try_for_each(|core| {
                tracing::info!("Clearing breakpoints for core {core}");

                match session.core(core) {
                    Ok(mut core) => core.clear_all_hw_breakpoints(),
                    Err(Error::CoreDisabled(_)) => Ok(()),
                    Err(Error::Riscv(
                        crate::architecture::riscv::communication_interface::RiscvError::Timeout,
                    )) => {
                        tracing::warn!(
                            "Core {core} attach or breakpoint clear timed out, skipping"
                        );
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            })
        })
    }

    /// Resume all cores
    pub fn resume_all_cores(&mut self) -> Result<(), Error> {
        // Resume cores
        for core_id in 0..self.cores.len() {
            match self.core(core_id) {
                Ok(mut core) => {
                    if core.core_halted()? {
                        core.run()?;
                    }
                }
                Err(Error::CoreDisabled(i)) => tracing::debug!("Core {i} is disabled"),
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }
}

// This test ensures that [Session] is fully [Send] + [Sync].
const _: fn() = || {
    fn assert_impl_all<T: ?Sized + Send>() {}

    assert_impl_all::<Session>();
};

impl Drop for Session {
    #[tracing::instrument(name = "session_drop", skip(self))]
    fn drop(&mut self) {
        if let Err(err) = self.clear_all_hw_breakpoints() {
            tracing::warn!(
                "Could not clear all hardware breakpoints: {:?}",
                anyhow::anyhow!(err)
            );
        }

        // Call any necessary deconfiguration/shutdown hooks.
        if let Err(err) = { 0..self.cores.len() }.try_for_each(|core| match self.core(core) {
            Ok(mut core) => core.debug_core_stop(),
            Err(Error::CoreDisabled(_)) => Ok(()),
            Err(err) => Err(err),
        }) {
            tracing::warn!("Failed to deconfigure device during shutdown: {:?}", err);
        }
    }
}

/// Determine the [Target] from a [TargetSelector].
///
/// If the selector is [TargetSelector::Unspecified], the target will be looked up in the registry.
/// If it its [TargetSelector::Auto], probe-rs will try to determine the target automatically, based on
/// information read from the chip. [TargetSelector::AutoOr] looks up its target in the registry if
/// that fails.
fn get_target_from_selector(
    target: TargetSelector,
    attach_method: AttachMethod,
    mut probe: Probe,
    registry: &Registry,
) -> Result<(Probe, Target), Error> {
    let target = match target {
        TargetSelector::Unspecified(name) => registry.get_target_by_name(name)?,
        TargetSelector::Specified(target) => *target,
        selector @ (TargetSelector::Auto | TargetSelector::AutoOr(_)) => {
            // At this point we do not know what the target is, so we cannot use the chip specific reset sequence.
            // Thus, we try just using a normal reset for target detection if we want to do so under reset.
            // This can of course fail, but target detection is a best effort, not a guarantee!
            let assertion = if AttachMethod::UnderReset == attach_method {
                probe.target_reset_assert()?;
                Some(ResetAssertion::Command)
            } else {
                None
            };
            let mut held = HeldReset::new(probe, assertion);
            held.attach_to_unspecified()?;

            let (returned_probe, found_target) =
                crate::vendor::auto_determine_target(registry, held.into_inner());
            let held = HeldReset::new(returned_probe, assertion);
            let found_target = found_target?;
            probe = held.into_inner();

            if AttachMethod::UnderReset == attach_method {
                // Now we can deassert reset in case we asserted it before.
                probe.target_reset_deassert()?;
            }

            detected_or_fallback(found_target, selector, registry)?
        }
    };

    Ok((probe, target))
}

/// Returns the detected target, else the fallback of [TargetSelector::AutoOr].
fn detected_or_fallback(
    detected: Option<Target>,
    selector: TargetSelector,
    registry: &Registry,
) -> Result<Target, Error> {
    match (detected, selector) {
        (Some(target), _) => Ok(target),
        (None, TargetSelector::AutoOr(name)) => {
            tracing::info!("No target detected, using {name}");
            Ok(registry.get_target_by_name(name)?)
        }
        (None, _) => Err(Error::ChipNotFound(RegistryError::ChipAutodetectFailed)),
    }
}

/// The `Permissions` struct represents what a [Session] is allowed to do with a target.
/// Some operations can be irreversible, so they need to be explicitly allowed by the user.
///
/// # Example
///
/// ```
/// use probe_rs::Permissions;
///
/// let permissions = Permissions::new().allow_erase_all();
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct Permissions {
    /// When set to true, all memory of the chip may be erased or reset to factory default
    erase_all: bool,
}

impl Permissions {
    /// Constructs a new permissions object with the default values
    pub fn new() -> Self {
        Self::default()
    }

    /// Allow the session to erase all memory of the chip or reset it to factory default.
    ///
    /// # Warning
    /// This may irreversibly remove otherwise read-protected data from the device like security keys and 3rd party firmware.
    /// What happens exactly may differ per device and per probe-rs version.
    #[must_use]
    pub fn allow_erase_all(self) -> Self {
        Self {
            erase_all: true,
            ..self
        }
    }

    pub(crate) fn erase_all(&self) -> Result<(), MissingPermissions> {
        if self.erase_all {
            Ok(())
        } else {
            Err(MissingPermissions("erase_all".into()))
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("An operation could not be performed because it lacked the permission to do so: {0}")]
pub struct MissingPermissions(pub String);

/// Takes the place of the ARM interface while the session re-attaches the real one.
///
/// If the re-attach fails, the placeholder stays. Then all operations fail with
/// [`DebugProbeError::NotAttached`], and `close` panics.
struct PlaceholderArmInterface;

const NOT_ATTACHED: ArmError = ArmError::Probe(DebugProbeError::NotAttached);

impl ArmDebugInterface for PlaceholderArmInterface {
    fn reinitialize(&mut self) -> Result<(), ArmError> {
        Err(NOT_ATTACHED)
    }

    fn access_ports(
        &mut self,
        _dp: DpAddress,
    ) -> Result<BTreeSet<FullyQualifiedApAddress>, ArmError> {
        Err(NOT_ATTACHED)
    }

    fn close(self: Box<Self>) -> Probe {
        panic!("the ARM interface was not re-attached")
    }

    fn select_debug_port(&mut self, _dp: DpAddress) -> Result<(), ArmError> {
        Err(NOT_ATTACHED)
    }

    fn current_debug_port(&self) -> Option<DpAddress> {
        None
    }

    fn memory_interface(
        &mut self,
        _access_port_address: &FullyQualifiedApAddress,
    ) -> Result<Box<dyn ArmMemoryInterface + '_>, ArmError> {
        Err(NOT_ATTACHED)
    }
}

impl DapAccess for PlaceholderArmInterface {
    fn read_raw_dp_register(
        &mut self,
        _dp: DpAddress,
        _address: DpRegisterAddress,
    ) -> Result<u32, ArmError> {
        Err(NOT_ATTACHED)
    }

    fn write_raw_dp_register(
        &mut self,
        _dp: DpAddress,
        _address: DpRegisterAddress,
        _value: u32,
    ) -> Result<(), ArmError> {
        Err(NOT_ATTACHED)
    }

    fn read_raw_ap_register(
        &mut self,
        _ap: &FullyQualifiedApAddress,
        _address: u64,
    ) -> Result<u32, ArmError> {
        Err(NOT_ATTACHED)
    }

    fn write_raw_ap_register(
        &mut self,
        _ap: &FullyQualifiedApAddress,
        _address: u64,
        _value: u32,
    ) -> Result<(), ArmError> {
        Err(NOT_ATTACHED)
    }
}

impl SwdSequence for PlaceholderArmInterface {
    fn swj_sequence(&mut self, _bits: &BitSequence) -> Result<(), DebugProbeError> {
        Err(DebugProbeError::NotAttached)
    }

    fn swj_pins(
        &mut self,
        _pin_out: u32,
        _pin_select: u32,
        _pin_wait: u32,
    ) -> Result<u32, DebugProbeError> {
        Err(DebugProbeError::NotAttached)
    }
}

impl SwoAccess for PlaceholderArmInterface {
    fn enable_swo(&mut self, _config: &SwoConfig) -> Result<(), ArmError> {
        Err(NOT_ATTACHED)
    }

    fn disable_swo(&mut self) -> Result<(), ArmError> {
        Err(NOT_ATTACHED)
    }

    fn read_swo_timeout(&mut self, _timeout: Duration) -> Result<Vec<u8>, ArmError> {
        Err(NOT_ATTACHED)
    }
}

#[cfg(all(test, feature = "builtin-targets"))]
mod tests {
    use super::*;
    use std::assert_matches;

    #[test]
    fn detected_target_wins_over_the_fallback() {
        let registry = Registry::from_builtin_families();
        let detected = registry.get_target_by_name("STM32G030C6").unwrap();

        let target = detected_or_fallback(
            Some(detected),
            TargetSelector::AutoOr("STM32G030C8Tx".to_string()),
            &registry,
        )
        .unwrap();

        assert_eq!(target.name, "STM32G030C6");
    }

    #[test]
    fn fallback_is_used_when_nothing_is_detected() {
        let registry = Registry::from_builtin_families();

        let target = detected_or_fallback(
            None,
            TargetSelector::AutoOr("STM32G030C8Tx".to_string()),
            &registry,
        )
        .unwrap();

        assert_eq!(target.name, "STM32G030C8Tx");
    }

    #[test]
    fn auto_fails_when_nothing_is_detected() {
        let registry = Registry::from_builtin_families();

        let result = detected_or_fallback(None, TargetSelector::Auto, &registry);

        assert_matches!(
            result,
            Err(Error::ChipNotFound(RegistryError::ChipAutodetectFailed))
        );
    }
}
