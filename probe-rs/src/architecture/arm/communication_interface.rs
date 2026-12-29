use crate::{
    CoreStatus,
    architecture::arm::{
        ApAddress, ArmError, DapAccess, FullyQualifiedApAddress, RegisterAddress, SwoAccess,
        SwoConfig,
        ap::{self, AccessPortType},
        dp::{
            Ctrl, DPIDR, DebugPortId, DebugPortVersion, DpAccess, DpAddress, DpRegister,
            DpRegisterAddress, Select1, SelectV1, SelectV3,
        },
        memory::{ADIMemoryInterface, ProbeMemoryInterface, romtable::ComponentInformationReader},
        sequences::ArmDebugSequence,
        traits::DebugPortWire,
    },
    probe::{
        BitSequence, DebugProbe, DebugProbeError, JtagChainAccess, Probe, Results, SwdProbe,
        SwdSettings, WireProtocol,
        jtag::dap::{
            jtag_output_sequence, jtag_read_block, jtag_read_register, jtag_write_block,
            jtag_write_register,
        },
        swd::{Port, SwdBatch, SwdPort, SwdPortError, SwdTransferError},
    },
};
use jep106::JEP106Code;

use crate::probe::jtag::{FullTapState, chain::JtagChain};
use crate::probe::swd::Pins;

use std::{
    collections::{BTreeSet, HashMap, hash_map},
    fmt::Debug,
    sync::Arc,
    time::Duration,
};

/// An error in the communication with an access port or
/// debug port.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq, Copy)]
pub enum DapError {
    /// A protocol error occurred during communication.
    #[error("A protocol error occurred in the {0} communication between probe and device.")]
    Protocol(WireProtocol),
    /// The target device did not respond to the request.
    #[error("Target device did not respond to request.")]
    NoAcknowledge,
    /// The target device responded with a FAULT response to the request.
    #[error("Target device responded with a FAULT response to the request.")]
    FaultResponse,
    /// Target device responded with a WAIT response to the request.
    #[error("Target device responded with a WAIT response to the request.")]
    WaitResponse,
    /// The parity bit on the read request was incorrect.
    #[error("Incorrect parity on READ request.")]
    IncorrectParity,
}

/// To be implemented by debug probe drivers that support the ARM debug interface.
pub trait ArmDebugInterface: DapAccess + SwdSequence + SwoAccess + Send {
    /// Reinitialize the communication interface (in place).
    ///
    /// Some chip-specific reset sequences may disable the debug port. `reinitialize` allows
    /// a debug sequence to re-initialize the debug port.
    ///
    /// If you're invoking this from a debug sequence, know that `reinitialize` will likely
    /// call back onto you! Specifically, it will invoke some sequence of `debug_port_*`
    /// sequences with varying internal state. If you're not prepared for this, you might recurse.
    ///
    /// `reinitialize` does handle `debug_core_start` to re-initialize any core's debugging.
    /// If you're a chip-specific debug sequence, you're expected to handle this yourself.
    fn reinitialize(&mut self) -> Result<(), ArmError>;

    /// Returns a vector of all the access ports the current debug port has.
    ///
    /// If the target device has multiple debug ports, this will switch the active debug port
    /// if necessary.
    fn access_ports(
        &mut self,
        dp: DpAddress,
    ) -> Result<BTreeSet<FullyQualifiedApAddress>, ArmError>;

    /// Closes the interface and returns back the generic probe it consumed.
    fn close(self: Box<Self>) -> Probe;

    /// Explicitly select a debug port.
    ///
    /// It is required that implementations connect to a debug port automatically,
    /// but this method can be used to select a DP manually, to have control
    /// over the point in time where the DP is selected.
    fn select_debug_port(&mut self, dp: DpAddress) -> Result<(), ArmError>;

    /// Return the currently connected debug port.
    ///
    /// None if the interface is not connected to a DP.
    fn current_debug_port(&self) -> Option<DpAddress>;

    /// Opens the memory behind an access port. This memory does not know about cores:
    /// [`ArmCoreInterface::memory_interface`](super::ArmCoreInterface::memory_interface) adds the
    /// state of a core to it, and `detached` uses it without one.
    fn probe_memory(
        &mut self,
        access_port: &FullyQualifiedApAddress,
    ) -> Result<Box<dyn ProbeMemoryInterface + '_>, ArmError>;

    /// Inform the probe driver of the attached core status.
    fn core_status_notification(&mut self, _state: CoreStatus) {}

    /// Returns the transport protocol in use when known.
    fn active_wire_protocol(&self) -> Option<WireProtocol> {
        None
    }

    /// Returns the current wire speed in kHz when supported.
    fn wire_speed_khz(&self) -> Option<u32> {
        None
    }

    /// Sets the wire speed in kHz when supported.
    fn set_wire_speed(&mut self, _speed_khz: u32) -> Result<u32, ArmError> {
        Err(ArmError::NotImplemented("set_wire_speed"))
    }

    /// Returns the probe driver, for its own API.
    ///
    /// An interface that queues accesses across calls must send them before lending the driver,
    /// so that the probe sees everything the interface did before.
    fn driver_mut(&mut self) -> Option<&mut dyn DebugProbe> {
        None
    }
}

/// Read chip information from the ROM tables
pub fn read_chip_info_from_rom_table(
    probe: &mut dyn ArmDebugInterface,
    dp: DpAddress,
) -> Result<Option<ArmChipInfo>, ArmError> {
    for ap in probe.access_ports(dp)? {
        if let Ok(mut memory) = probe.probe_memory(&ap).map(|memory| memory.detached()) {
            let base_address = memory.base_address()?;

            // Some devices reset in a loop while their boot ROM finds no application to start,
            // and reads during a reset, which lasts a few milliseconds, return 0. Only trust a
            // component ID that reads the same twice, some time apart.
            let mut read_id = || {
                ComponentInformationReader::new(base_address, &mut *memory)
                    .read_all()
                    .inspect_err(|_| {
                        tracing::error!(
                            "\tFailed to read component information at {base_address:#x}."
                        )
                    })
                    .ok()
            };
            let mut id = read_id();
            for attempt in 1..=10 {
                std::thread::sleep(std::time::Duration::from_millis(10));
                let again = read_id();
                if again == id {
                    break;
                }
                tracing::debug!(
                    "The component at {base_address:#010x} changed while reading it, attempt \
                     {attempt}"
                );
                id = again;
            }

            if let Some(id) = id
                && id.is_rom_table()
                && let Some(jep106) = id.peripheral_id().jep106()
            {
                return Ok(Some(ArmChipInfo {
                    manufacturer: jep106,
                    part: id.peripheral_id().part(),
                    access_port: ap,
                }));
            }
        }
    }

    Ok(None)
}

// TODO: Rename trait!
/// Support for sending raw sequences via the probe.
pub trait SwdSequence {
    /// Corresponds to the DAP_SWJ_Sequence function from the ARM Debug sequences
    fn swj_sequence(&mut self, bits: &BitSequence) -> Result<(), DebugProbeError>;

    /// Corresponds to the DAP_SWJ_Pins function from the ARM Debug sequences
    ///
    /// Returns the pin levels that the probe reads back, or `0xFFFF_FFFF` when the probe cannot
    /// read the pins.
    fn swj_pins(
        &mut self,
        pin_out: u32,
        pin_select: u32,
        pin_wait: u32,
    ) -> Result<u32, DebugProbeError>;
}

/// Converts the result of [`DebugPortWire::swj_pins`] to the value that
/// [`SwdSequence::swj_pins`] returns.
pub(crate) fn raw_pin_levels(levels: Option<Pins>) -> u32 {
    levels.map_or(0xFFFF_FFFF, |levels| levels.0.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SelectCache {
    DPv1(SelectV1),
    DPv3(SelectV3, Select1),
}
impl SelectCache {
    pub fn dp_bank_sel(&self) -> u8 {
        match self {
            SelectCache::DPv1(s) => s.dp_bank_sel(),
            SelectCache::DPv3(s, _) => s.dp_bank_sel(),
        }
    }
    pub fn set_dp_bank_sel(&mut self, bank: u8) {
        match self {
            SelectCache::DPv1(s) => s.set_dp_bank_sel(bank),
            SelectCache::DPv3(s, _) => s.set_dp_bank_sel(bank),
        }
    }
}
#[derive(Debug)]
pub(crate) struct DpState {
    pub debug_port_version: DebugPortVersion,

    pub(crate) current_select: SelectCache,

    /// Whether `current_select` is known to describe the debug port's actual selection.
    ///
    /// Cleared when a SELECT write fails, because the selection is then genuinely unknown
    /// and the cached value must not be used to skip the next write.
    pub(crate) select_valid: bool,

    /// Memory APs set up by earlier memory interfaces, so the next one can skip that.
    memory_aps: HashMap<ApAddress, ap::MemoryAp>,
}

impl DpState {
    pub fn new() -> Self {
        Self {
            debug_port_version: DebugPortVersion::Unsupported(0xFF),
            current_select: SelectCache::DPv1(SelectV1(0)),
            select_valid: false,
            memory_aps: HashMap::new(),
        }
    }
}

/// Runs the DP and AP register accesses of an [`ArmCommunicationInterface`].
///
/// The interface selects the DP, the AP and the register bank before each access.
pub(crate) trait DapTransport: Send + Debug {
    /// The probe that the transport uses.
    fn probe(&mut self) -> &mut dyn DebugProbe;

    /// The probe that the transport uses.
    fn probe_ref(&self) -> &dyn DebugProbe;

    /// Returns the probe.
    fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe>;

    /// The wire protocol of the accesses.
    fn protocol(&self) -> Option<WireProtocol>;

    /// The wire that the debug sequences use.
    fn wire(&mut self) -> Box<dyn DebugPortWire + '_>;

    /// Read one register.
    fn read(&mut self, register: RegisterAddress) -> Result<u32, ArmError>;

    /// Write one register.
    fn write(&mut self, register: RegisterAddress, value: u32) -> Result<(), ArmError>;

    /// Read one AP register `values.len()` times.
    fn read_ap_repeated(&mut self, address: u8, values: &mut [u32]) -> Result<(), ArmError>;

    /// Write one AP register once for each of `values`.
    fn write_ap_repeated(&mut self, address: u8, values: &[u32]) -> Result<(), ArmError>;

    /// The batch for a mix of AP accesses, if the transport has one.
    fn ap_batch(&mut self) -> Option<&mut dyn ApBatch> {
        None
    }

    /// Sets the version of the selected DP, `None` until DPIDR is read.
    fn set_debug_port_version(&mut self, _version: Option<DebugPortVersion>) {}
}

/// Runs a mix of AP reads and writes as one batch.
pub(crate) trait ApBatch {
    /// Run AP reads and writes in order. Each read writes one word to `values`.
    ///
    /// Only the low byte of each address is used.
    fn access_ap(
        &mut self,
        accesses: &[(u64, Option<u32>)],
        values: &mut [u32],
    ) -> Result<(), ArmError>;
}

/// Runs the accesses on an SWD probe, with [`SwdPort`].
#[derive(Debug)]
struct SwdTransport {
    probe: Box<dyn SwdProbe>,
    settings: SwdSettings,
}

impl SwdTransport {
    fn with_port<R>(
        &mut self,
        f: impl FnOnce(&mut SwdPort<'_>) -> Result<R, SwdPortError>,
    ) -> Result<R, ArmError> {
        let mut port = SwdPort::new(self.probe.as_mut(), self.settings.clone());
        f(&mut port).map_err(ArmCommunicationInterface::swd_port_error)
    }
}

impl DapTransport for SwdTransport {
    fn probe(&mut self) -> &mut dyn DebugProbe {
        self.probe.as_mut()
    }

    fn probe_ref(&self) -> &dyn DebugProbe {
        self.probe.as_ref()
    }

    fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe> {
        self.probe.into_probe()
    }

    fn protocol(&self) -> Option<WireProtocol> {
        Some(WireProtocol::Swd)
    }

    fn wire(&mut self) -> Box<dyn DebugPortWire + '_> {
        Box::new(SwdDebugPortWire {
            probe: self.probe.as_mut(),
            settings: self.settings.clone(),
        })
    }

    fn read(&mut self, register: RegisterAddress) -> Result<u32, ArmError> {
        let addr = register.a2_and_3();
        if register.is_ap() {
            return self.with_port(|port| {
                let mut batch = SwdBatch::new();
                let handle = port.read_ap_block(&mut batch, addr, 1);
                let mut results = port.run(batch)?;
                Ok(results.take(handle).unwrap()[0])
            });
        }
        self.with_port(|port| {
            let mut batch = SwdBatch::new();
            let handle = batch.read(Port::Dp, addr);
            let mut results = port.run(batch)?;
            Ok(results.take(handle).unwrap())
        })
    }

    fn write(&mut self, register: RegisterAddress, value: u32) -> Result<(), ArmError> {
        let port_type = if register.is_ap() { Port::Ap } else { Port::Dp };
        let addr = register.a2_and_3();
        self.with_port(|port| {
            let mut batch = SwdBatch::new();
            batch.write(port_type, addr, value);
            port.run(batch)?;
            Ok(())
        })
    }

    fn read_ap_repeated(&mut self, address: u8, values: &mut [u32]) -> Result<(), ArmError> {
        let addr = RegisterAddress::ApRegister(address).a2_and_3();
        let count = values.len();
        self.with_port(|port| {
            let mut batch = SwdBatch::new();
            let handle = port.read_ap_block(&mut batch, addr, count);
            let mut results = port.run(batch)?;
            let read_values = results.take(handle).unwrap();
            values.copy_from_slice(&read_values);
            Ok(())
        })
    }

    fn write_ap_repeated(&mut self, address: u8, values: &[u32]) -> Result<(), ArmError> {
        let addr = RegisterAddress::ApRegister(address).a2_and_3();
        self.with_port(|port| {
            let mut batch = SwdBatch::new();
            port.write_ap_block(&mut batch, addr, values);
            port.run(batch)?;
            Ok(())
        })
    }

    fn ap_batch(&mut self) -> Option<&mut dyn ApBatch> {
        Some(self)
    }
}

impl ApBatch for SwdTransport {
    fn access_ap(
        &mut self,
        accesses: &[(u64, Option<u32>)],
        values: &mut [u32],
    ) -> Result<(), ArmError> {
        self.with_port(|port| {
            let mut batch = SwdBatch::new();
            let mut handles = Vec::new();
            for &(address, value) in accesses {
                let addr = RegisterAddress::ApRegister((address & 0xFF) as u8).a2_and_3();
                match value {
                    Some(value) => batch.write(Port::Ap, addr, value),
                    None => handles.push(batch.read(Port::Ap, addr)),
                }
            }

            let mut results = port.run(batch)?;
            for (read, handle) in handles.into_iter().enumerate() {
                values[read] = results.take(handle).unwrap();
            }
            Ok(())
        })
    }
}

/// Runs the accesses on a JTAG probe, as DPACC and APACC scans.
#[derive(Debug)]
struct JtagTransport {
    probe: Box<dyn JtagChainAccess>,
    settings: SwdSettings,
    dp_version: Option<DebugPortVersion>,
}

impl JtagTransport {
    fn with_chain<R>(
        &mut self,
        f: impl FnOnce(
            &mut JtagChain<'_>,
            &SwdSettings,
            Option<DebugPortVersion>,
        ) -> Result<R, ArmError>,
    ) -> Result<R, ArmError> {
        let mut chain = JtagChain::new(self.probe.as_mut());
        f(&mut chain, &self.settings, self.dp_version)
    }
}

impl DapTransport for JtagTransport {
    fn probe(&mut self) -> &mut dyn DebugProbe {
        self.probe.as_mut()
    }

    fn probe_ref(&self) -> &dyn DebugProbe {
        self.probe.as_ref()
    }

    fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe> {
        self.probe.into_probe()
    }

    fn protocol(&self) -> Option<WireProtocol> {
        self.probe.active_protocol()
    }

    fn wire(&mut self) -> Box<dyn DebugPortWire + '_> {
        Box::new(JtagDebugPortWire {
            probe: self.probe.as_mut(),
            settings: self.settings.clone(),
            dp_version: self.dp_version,
        })
    }

    fn read(&mut self, register: RegisterAddress) -> Result<u32, ArmError> {
        self.with_chain(|chain, settings, dp_version| {
            jtag_read_register(chain, register, settings, dp_version)
        })
    }

    fn write(&mut self, register: RegisterAddress, value: u32) -> Result<(), ArmError> {
        self.with_chain(|chain, settings, dp_version| {
            jtag_write_register(chain, register, value, settings, dp_version)
        })
    }

    fn read_ap_repeated(&mut self, address: u8, values: &mut [u32]) -> Result<(), ArmError> {
        let register = RegisterAddress::ApRegister(address);
        self.with_chain(|chain, settings, dp_version| {
            jtag_read_block(chain, register, values, settings, dp_version)
        })
    }

    fn write_ap_repeated(&mut self, address: u8, values: &[u32]) -> Result<(), ArmError> {
        let register = RegisterAddress::ApRegister(address);
        self.with_chain(|chain, settings, dp_version| {
            jtag_write_block(chain, register, values, settings, dp_version)
        })
    }

    fn set_debug_port_version(&mut self, version: Option<DebugPortVersion>) {
        self.dp_version = version;
    }
}

struct SwdDebugPortWire<'a> {
    probe: &'a mut dyn SwdProbe,
    settings: SwdSettings,
}

impl SwdDebugPortWire<'_> {
    fn with_port<R>(
        &mut self,
        f: impl FnOnce(&mut SwdPort<'_>) -> Result<R, SwdPortError>,
    ) -> Result<R, ArmError> {
        let mut port = SwdPort::new(self.probe, self.settings.clone());
        f(&mut port).map_err(ArmCommunicationInterface::swd_port_error)
    }

    fn run_probe_batch(&mut self, batch: &SwdBatch) -> Result<Results, ArmError> {
        self.probe
            .run_batch(batch)
            .map_err(|error| ArmError::Probe(batch_probe_error(error)))
    }
}

impl DebugPortWire for SwdDebugPortWire<'_> {
    fn active_protocol(&self) -> Option<WireProtocol> {
        Some(WireProtocol::Swd)
    }

    fn swj_sequence(&mut self, bits: &BitSequence) -> Result<(), ArmError> {
        let mut batch = SwdBatch::new();
        batch.sequence(bits.clone());
        self.run_probe_batch(&batch)?;
        Ok(())
    }

    fn jtag_sequence(&mut self, _tms: bool, _tdi: &BitSequence) -> Result<(), ArmError> {
        Err(ArmError::Probe(
            DebugProbeError::CommandNotSupportedByProbe {
                command_name: "jtag_sequence",
            },
        ))
    }

    fn configure_jtag(&mut self, _skip_scan: bool) -> Result<(), ArmError> {
        Err(ArmError::Probe(
            DebugProbeError::CommandNotSupportedByProbe {
                command_name: "configure_jtag",
            },
        ))
    }

    fn swj_pins(
        &mut self,
        out: Pins,
        select: Pins,
        wait: Duration,
    ) -> Result<Option<Pins>, ArmError> {
        let mut batch = SwdBatch::new();
        let levels = batch.pins(out, select, wait);
        let mut results = self.run_probe_batch(&batch)?;
        Ok(results.take(levels).ok())
    }

    fn target_reset(&mut self) -> Result<(), ArmError> {
        self.probe.target_reset().map_err(ArmError::Probe)
    }

    fn target_reset_assert(&mut self) -> Result<(), ArmError> {
        self.probe.target_reset_assert().map_err(ArmError::Probe)
    }

    fn target_reset_deassert(&mut self) -> Result<(), ArmError> {
        self.probe.target_reset_deassert().map_err(ArmError::Probe)
    }

    fn raw_flush(&mut self) -> Result<(), ArmError> {
        Ok(())
    }

    fn raw_read_register(&mut self, port: Port, addr: u8) -> Result<u32, ArmError> {
        self.with_port(|swd_port| {
            let mut batch = SwdBatch::new();
            let handle = batch.read(port, addr);
            let mut results = swd_port.run(batch)?;
            Ok(results.take(handle).unwrap())
        })
    }

    fn raw_write_register(&mut self, port: Port, addr: u8, value: u32) -> Result<(), ArmError> {
        self.with_port(|swd_port| {
            let mut batch = SwdBatch::new();
            batch.write(port, addr, value);
            swd_port.run(batch)?;
            Ok(())
        })
    }

    fn try_jtag_chain(&mut self) -> Option<JtagChain<'_>> {
        None
    }
}

struct JtagDebugPortWire<'a> {
    probe: &'a mut dyn JtagChainAccess,
    settings: SwdSettings,
    dp_version: Option<DebugPortVersion>,
}

impl JtagDebugPortWire<'_> {
    /// Try to run a batch of SWJ operations through SWD.
    fn run_swj_batch(&mut self, batch: &SwdBatch) -> Result<Results, ArmError> {
        let Some(swd) = self.probe.try_as_swd_probe_mut() else {
            return Err(ArmError::Probe(
                DebugProbeError::CommandNotSupportedByProbe {
                    command_name: "swj",
                },
            ));
        };
        swd.run_batch(batch)
            .map_err(|error| ArmError::Probe(batch_probe_error(error)))
    }
}

impl DebugPortWire for JtagDebugPortWire<'_> {
    fn active_protocol(&self) -> Option<WireProtocol> {
        self.probe.active_protocol()
    }

    fn swj_sequence(&mut self, bits: &BitSequence) -> Result<(), ArmError> {
        let mut batch = SwdBatch::new();
        batch.sequence(bits.clone());
        self.run_swj_batch(&batch)?;

        // The bits clock the TAP with TMS. If they end in a state that is not stable, the
        // tracked state stays, and the caller must reset the TAP with five clocks with TMS
        // high.
        let chain_state = self.probe.chain_state();
        let end = bits.iter().fold(
            FullTapState::from(chain_state.tap_state),
            FullTapState::step,
        );
        if let Some(end) = end.stable() {
            chain_state.tap_state = end;
        }
        // The bits can pass Test-Logic-Reset or Update-IR and still end in the same state.
        chain_state.loaded_ir = None;
        Ok(())
    }

    fn jtag_sequence(&mut self, tms: bool, tdi: &BitSequence) -> Result<(), ArmError> {
        jtag_output_sequence(self.probe, tms, tdi).map_err(ArmError::Probe)
    }

    fn configure_jtag(&mut self, skip_scan: bool) -> Result<(), ArmError> {
        self.probe
            .configure_jtag(skip_scan)
            .map_err(ArmError::Probe)
    }

    fn swj_pins(
        &mut self,
        out: Pins,
        select: Pins,
        wait: Duration,
    ) -> Result<Option<Pins>, ArmError> {
        let mut batch = SwdBatch::new();
        let levels = batch.pins(out, select, wait);
        let mut results = self.run_swj_batch(&batch)?;
        Ok(results.take(levels).ok())
    }

    fn target_reset(&mut self) -> Result<(), ArmError> {
        self.probe.target_reset().map_err(ArmError::Probe)
    }

    fn target_reset_assert(&mut self) -> Result<(), ArmError> {
        self.probe.target_reset_assert().map_err(ArmError::Probe)
    }

    fn target_reset_deassert(&mut self) -> Result<(), ArmError> {
        self.probe.target_reset_deassert().map_err(ArmError::Probe)
    }

    fn raw_flush(&mut self) -> Result<(), ArmError> {
        Ok(())
    }

    fn raw_read_register(&mut self, port: Port, addr: u8) -> Result<u32, ArmError> {
        let register = dp_wire_register(port, addr);
        let settings = self.settings.clone();
        let mut chain = JtagChain::new(self.probe);
        jtag_read_register(&mut chain, register, &settings, self.dp_version)
    }

    fn raw_write_register(&mut self, port: Port, addr: u8, value: u32) -> Result<(), ArmError> {
        let register = dp_wire_register(port, addr);
        let settings = self.settings.clone();
        let mut chain = JtagChain::new(self.probe);
        jtag_write_register(&mut chain, register, value, &settings, self.dp_version)
    }

    fn try_jtag_chain(&mut self) -> Option<JtagChain<'_>> {
        Some(JtagChain::new(self.probe))
    }
}

fn dp_wire_register(port: Port, addr: u8) -> RegisterAddress {
    match port {
        Port::Dp => RegisterAddress::DpRegister(DpRegisterAddress {
            address: addr,
            bank: None,
        }),
        Port::Ap => RegisterAddress::ApRegister(addr),
    }
}

pub(crate) fn probe_debug_port_wire<R>(
    probe: &mut dyn DebugProbe,
    f: impl FnOnce(&mut dyn DebugPortWire) -> Result<R, ArmError>,
) -> Result<R, ArmError> {
    let settings = probe
        .try_as_swd_probe_mut()
        .map(|swd| swd.swd_settings())
        .unwrap_or_default();

    if probe.active_protocol().is_some_and(WireProtocol::is_jtag)
        && let Some(jtag) = probe.try_as_jtag_chain_access_mut()
    {
        let mut wire = JtagDebugPortWire {
            probe: jtag,
            settings,
            dp_version: None,
        };
        return f(&mut wire);
    }
    if let Some(swd) = probe.try_as_swd_probe_mut() {
        let mut wire = SwdDebugPortWire {
            probe: swd,
            settings,
        };
        return f(&mut wire);
    }
    if let Some(jtag) = probe.try_as_jtag_chain_access_mut() {
        let mut wire = JtagDebugPortWire {
            probe: jtag,
            settings,
            dp_version: None,
        };
        return f(&mut wire);
    }
    Err(ArmError::NotImplemented("debug_port_wire"))
}

/// An implementation of the communication protocol between probe and target.
/// Can be used to perform all sorts of generic debug access on ARM targets with probes that support low level access.
/// (E.g. CMSIS-DAP and J-Link support this, ST-Link does not)
#[derive(Debug)]
pub struct ArmCommunicationInterface {
    transport: Option<Box<dyn DapTransport>>,

    /// Currently selected debug port. For targets without multidrop,
    /// this will always be the single, default debug port in the system.
    ///
    /// If this is None, the interface is in an uninitialized state.
    current_dp: Option<DpAddress>,
    dps: HashMap<DpAddress, DpState>,
    use_overrun_detect: bool,
    sequence: Arc<dyn ArmDebugSequence>,
    /// Bumped when the debug ports are reset, so memory AP state from before is not kept.
    memory_ap_epoch: u64,
}

impl Drop for ArmCommunicationInterface {
    fn drop(&mut self) {
        if self.transport.is_some() {
            self.disconnect();

            // Ensure we don't disconnect twice
            self.transport = None;
        }
    }
}

impl ArmCommunicationInterface {
    /// Forgets the state of all memory APs, also of those in use by a memory interface.
    fn forget_memory_aps(&mut self) {
        self.memory_ap_epoch += 1;
        for state in self.dps.values_mut() {
            state.memory_aps.clear();
        }
    }

    /// Forgets a memory AP's state after a write to its registers.
    fn forget_memory_ap(&mut self, ap: &FullyQualifiedApAddress) {
        if let Some(state) = self.dps.get_mut(&ap.dp()) {
            state.memory_aps.remove(ap.ap());
        }
    }

    fn transport(&mut self) -> &mut dyn DapTransport {
        self.transport.as_deref_mut().expect(
            "ArmCommunicationInterface is in an inconsistent state. This is a bug, please report it.",
        )
    }

    fn close(mut self) -> Probe {
        self.disconnect();

        let transport = self.transport.take().unwrap();
        Probe::from_attached_probe(transport.into_probe())
    }

    /// Disconnect from all debug ports, by calling `debug_port_stop` on all DPs which we
    /// are connected to.
    fn disconnect(&mut self) {
        if self.transport.is_none() {
            return;
        }

        let sequence = self.sequence.clone();

        // `current_dp` is `None` if the last DP switch failed. Then the wire selects no
        // known DP, and all DPs need a connection before they can be stopped.
        let current_dp = self.current_dp.take();
        let others: Vec<DpAddress> = self
            .dps
            .keys()
            .copied()
            .filter(|dp| Some(*dp) != current_dp)
            .collect();

        if current_dp.is_some() || !others.is_empty() {
            let _ = self.with_debug_port_wire(|wire| {
                let _stop_span = tracing::debug_span!("debug_port_stop").entered();

                // Stop the current DP, which may not be one of the known ones (i.e. RP2040 rescue DP).
                if let Some(current_dp) = current_dp {
                    sequence.debug_port_stop(&mut *wire, current_dp).ok();
                }

                drop(_stop_span);

                // Stop all intentionally-connected DPs.
                for dp in others {
                    // Try to select the debug port we want to shut down.
                    if sequence.debug_port_connect(&mut *wire, dp).is_ok() {
                        sequence.debug_port_stop(&mut *wire, dp).ok();
                    } else {
                        tracing::warn!("Failed to stop DP {:x?}", dp);
                    }
                }

                Ok(())
            });
        }

        self.dps.clear();
        self.forget_memory_aps();
        let _ = self.with_debug_port_wire(|wire| {
            wire.raw_flush().ok();
            Ok(())
        });
    }

    fn swd_port_error(error: SwdPortError) -> ArmError {
        match error {
            SwdPortError::Transfer(error) => {
                ArmError::Dap(transfer_error_to_dap(error, WireProtocol::Swd))
            }
            SwdPortError::Probe(error) => ArmError::Probe(error),
        }
    }

    /// Whether an error means the target stopped answering, rather than answering with a fault.
    ///
    /// A target that resets mid-session drops off the wire like this. The debug mailbox of the
    /// NXP MCX parts resets the chip on purpose, so this is a normal step of attaching to one
    /// held in ISP mode, not only a sign of broken wiring.
    fn is_link_lost(error: &ArmError) -> bool {
        matches!(
            error,
            ArmError::Dap(DapError::NoAcknowledge) | ArmError::Dap(DapError::Protocol(_))
        )
    }

    /// Resynchronize the wire after the target stopped answering, then retry `op` once.
    ///
    /// ADIv5 (IHI0031G B4.2.5) says that a host which does not receive an expected response
    /// must stop driving the line and attempt a line reset; that is what `debug_port_connect`
    /// does. Without it a target that resets during a debug sequence never comes back, because
    /// every later transfer is issued into a link that is still out of step.
    fn retry_after_link_loss<T>(
        &mut self,
        dp: DpAddress,
        mut op: impl FnMut(&mut Self) -> Result<T, ArmError>,
    ) -> Result<T, ArmError> {
        let first = op(self);
        let Err(error) = first else {
            return first;
        };
        if !Self::is_link_lost(&error) {
            return Err(error);
        }

        tracing::debug!("target stopped answering ({error}), resynchronizing the wire");
        let sequence = self.sequence.clone();
        self.with_debug_port_wire(|wire| {
            // The line is already out of step, so a failure to flush it says nothing new.
            let _ = wire.raw_flush();
            sequence.debug_port_connect(wire, dp)
        })
        .map_err(|reconnect| {
            tracing::debug!("resynchronizing failed: {reconnect}");
            error
        })?;

        // The reset took the selection with it.
        if let Some(state) = self.dps.get_mut(&dp) {
            state.select_valid = false;
        }
        self.forget_memory_aps();

        op(self)
    }

    fn with_debug_port_wire<R>(
        &mut self,
        f: impl FnOnce(&mut dyn DebugPortWire) -> Result<R, ArmError>,
    ) -> Result<R, ArmError> {
        f(self.transport().wire().as_mut())
    }
}

impl ArmDebugInterface for ArmCommunicationInterface {
    fn driver_mut(&mut self) -> Option<&mut dyn DebugProbe> {
        Some(self.transport().probe())
    }

    fn reinitialize(&mut self) -> Result<(), ArmError> {
        let current_dp = self.current_dp;

        // Simulate the drop / close of the initialized communication interface.
        self.disconnect();

        // This should be set to None by the disconnect call above.
        assert!(self.current_dp.is_none());
        assert!(self.dps.is_empty());

        // Reconnect to the DP again
        if let Some(dp) = current_dp {
            self.select_dp(dp)?;
        }

        Ok(())
    }

    fn probe_memory(
        &mut self,
        access_port_address: &FullyQualifiedApAddress,
    ) -> Result<Box<dyn ProbeMemoryInterface + '_>, ArmError> {
        match access_port_address.ap() {
            ApAddress::V1(_) => {
                let memory = ADIMemoryInterface::new(self, access_port_address)?;
                Ok(Box::new(memory))
            }
            ApAddress::V2(_) => ap::v2::new_memory_interface(self, access_port_address),
        }
    }

    fn current_debug_port(&self) -> Option<DpAddress> {
        self.current_dp
    }

    fn close(self: Box<Self>) -> Probe {
        ArmCommunicationInterface::close(*self)
    }

    fn access_ports(
        &mut self,
        dp: DpAddress,
    ) -> Result<BTreeSet<FullyQualifiedApAddress>, ArmError> {
        match self.select_dp(dp).map(|state| state.debug_port_version)? {
            DebugPortVersion::DPv0 | DebugPortVersion::DPv1 | DebugPortVersion::DPv2 => {
                Ok(ap::v1::valid_access_ports(self, dp).into_iter().collect())
            }
            DebugPortVersion::DPv3 => ap::v2::enumerate_access_ports(self, dp),
            DebugPortVersion::Unsupported(_) => unreachable!(),
        }
    }

    fn select_debug_port(&mut self, dp: DpAddress) -> Result<(), ArmError> {
        let _ = self.select_dp(dp)?;
        Ok(())
    }

    fn core_status_notification(&mut self, state: CoreStatus) {
        if let Some(transport) = self.transport.as_mut() {
            transport.probe().core_status_notification(state).ok();
        }
    }

    fn active_wire_protocol(&self) -> Option<WireProtocol> {
        self.transport.as_ref()?.protocol()
    }

    fn wire_speed_khz(&self) -> Option<u32> {
        Some(self.transport.as_ref()?.probe_ref().speed_khz())
    }

    fn set_wire_speed(&mut self, speed_khz: u32) -> Result<u32, ArmError> {
        let transport = self
            .transport
            .as_mut()
            .ok_or(ArmError::NotImplemented("set_wire_speed"))?;
        transport
            .probe()
            .set_speed(speed_khz)
            .map_err(ArmError::Probe)
    }
}

impl SwdSequence for ArmCommunicationInterface {
    fn swj_sequence(&mut self, bits: &BitSequence) -> Result<(), DebugProbeError> {
        self.with_debug_port_wire(|wire| wire.swj_sequence(bits))
            .map_err(wire_probe_error)
    }

    fn swj_pins(
        &mut self,
        pin_out: u32,
        pin_select: u32,
        pin_wait: u32,
    ) -> Result<u32, DebugProbeError> {
        let levels = self
            .with_debug_port_wire(|wire| {
                wire.swj_pins(
                    Pins(pin_out as u8),
                    Pins(pin_select as u8),
                    Duration::from_micros(pin_wait.into()),
                )
            })
            .map_err(wire_probe_error)?;
        Ok(raw_pin_levels(levels))
    }
}

/// Converts the error of a DP or AP transfer over `protocol`.
pub(crate) fn transfer_error_to_dap(error: SwdTransferError, protocol: WireProtocol) -> DapError {
    match error {
        SwdTransferError::NoAcknowledge => DapError::NoAcknowledge,
        SwdTransferError::WaitResponse => DapError::WaitResponse,
        SwdTransferError::FaultResponse => DapError::FaultResponse,
        SwdTransferError::IncorrectParity => DapError::IncorrectParity,
        SwdTransferError::Protocol => DapError::Protocol(protocol),
    }
}

fn wire_probe_error(error: ArmError) -> DebugProbeError {
    match error {
        ArmError::Probe(error) => error,
        error => DebugProbeError::Other(error.to_string()),
    }
}

fn batch_probe_error(error: crate::probe::BatchExecutionError<DebugProbeError>) -> DebugProbeError {
    match error.error {
        crate::probe::BatchError::Probe(error) => error,
        crate::probe::BatchError::Specific(error) => error,
    }
}

impl ArmCommunicationInterface {
    /// Create a new SWD interface over a layer-0 probe.
    pub fn create_swd(
        probe: Box<dyn SwdProbe>,
        settings: SwdSettings,
        sequence: Arc<dyn ArmDebugSequence>,
        use_overrun_detect: bool,
    ) -> Box<dyn ArmDebugInterface> {
        Self::create(
            Box::new(SwdTransport { probe, settings }),
            sequence,
            use_overrun_detect,
        )
    }

    /// Create a new JTAG interface over a layer-0 probe.
    pub fn create_jtag(
        probe: Box<dyn JtagChainAccess>,
        settings: SwdSettings,
        sequence: Arc<dyn ArmDebugSequence>,
        use_overrun_detect: bool,
    ) -> Box<dyn ArmDebugInterface> {
        Self::create(
            Box::new(JtagTransport {
                probe,
                settings,
                dp_version: None,
            }),
            sequence,
            use_overrun_detect,
        )
    }

    /// Create a new interface that runs the register accesses with `transport`.
    pub(crate) fn create(
        transport: Box<dyn DapTransport>,
        sequence: Arc<dyn ArmDebugSequence>,
        use_overrun_detect: bool,
    ) -> Box<dyn ArmDebugInterface> {
        let interface = ArmCommunicationInterface {
            transport: Some(transport),
            current_dp: None,
            dps: Default::default(),
            use_overrun_detect,
            sequence,
            memory_ap_epoch: 0,
        };

        Box::new(interface)
    }

    fn select_dp(&mut self, dp: DpAddress) -> Result<&mut DpState, ArmError> {
        let mut switched_dp = false;

        let sequence = self.sequence.clone();

        if self.current_dp != Some(dp) {
            tracing::debug!("Selecting DP {:x?}", dp);

            switched_dp = true;
            // If the switch fails, the wire does not select any known DP.
            let previous_dp = self.current_dp.take();

            let version = self.dps.get(&dp).map(|state| state.debug_port_version);
            self.transport().set_debug_port_version(version);

            self.with_debug_port_wire(|wire| {
                wire.raw_flush()?;

                if previous_dp.is_none() {
                    sequence.debug_port_setup(wire, dp)?;
                } else if let Err(e) = sequence.debug_port_connect(wire, dp) {
                    tracing::debug!(
                        "Quick connect to DP {:x?} failed ({e}), running full setup",
                        dp
                    );
                    sequence.debug_port_setup(wire, dp)?;
                }

                Ok(())
            })?;

            self.current_dp = Some(dp);
        }

        // If we don't have  a state for this DP, this means that we haven't run the necessary init sequence yet.
        if let hash_map::Entry::Vacant(entry) = self.dps.entry(dp) {
            let sequence = self.sequence.clone();

            entry.insert(DpState::new());
            self.transport().set_debug_port_version(None);

            self.forget_memory_aps();
            let start_span = tracing::debug_span!("debug_port_start").entered();
            sequence.debug_port_start(self, dp)?;
            drop(start_span);

            // Make sure we enable the overrun detect mode when requested.
            // For "bit-banging" probes, such as JLink or FTDI, we rely on it for good, stable communication.
            // This is required as the default sequence (and most special implementations) does not do this.
            let mut ctrl_reg: Ctrl = self.read_dp_register(dp)?;
            // ERRMODE (DPv3 only) clears STICKYERR on a FAULT, which JTAG finds through STICKYERR.
            if ctrl_reg.orun_detect() != self.use_overrun_detect || ctrl_reg.errmode() {
                tracing::debug!(
                    "Setting orun_detect to {} and ERRMODE to 0",
                    self.use_overrun_detect
                );
                // only write if there’s a need for it.
                ctrl_reg.set_orun_detect(self.use_overrun_detect);
                ctrl_reg.set_errmode(false);
                self.write_dp_register(dp, ctrl_reg)?;
            }

            let idr: DebugPortId = self.read_dp_register::<DPIDR>(dp)?.into();
            tracing::info!(
                "Debug Port version: {} MinDP: {:?}",
                idr.version,
                idr.min_dp_support
            );
            self.transport().set_debug_port_version(Some(idr.version));

            let state = self
                .dps
                .get_mut(&dp)
                .expect("This DP State was inserted earlier in this function");
            state.debug_port_version = idr.version;
            if idr.version == DebugPortVersion::DPv3 {
                state.current_select = SelectCache::DPv3(SelectV3(0), Select1(0));
            }
        } else if switched_dp {
            let sequence = self.sequence.clone();

            self.forget_memory_aps();
            let start_span = tracing::debug_span!("debug_port_start").entered();
            sequence.debug_port_start(self, dp)?;
            drop(start_span);
        }

        // note(unwrap): Entry gets inserted above
        Ok(self.dps.get_mut(&dp).unwrap())
    }

    fn select_dp_and_dp_bank(
        &mut self,
        dp: DpAddress,
        dp_register_address: &DpRegisterAddress,
    ) -> Result<(), ArmError> {
        let dp_state = self.select_dp(dp)?;

        // DP register addresses are 4 bank bits, 4 address bits. Lowest 2 address bits are
        // always 0, so this leaves only 4 possible addresses: 0x0, 0x4, 0x8, 0xC.
        // On ADIv5, only address 0x4 is banked, the rest are don't care.
        // On ADIv6, address 0x0 and 0x4 are banked, the rest are don't care.

        let &DpRegisterAddress {
            bank,
            address: addr,
        } = dp_register_address;

        if addr != 0 && addr != 4 {
            return Ok(());
        }

        let bank = bank.unwrap_or(0);

        if !dp_state.select_valid || bank != dp_state.current_select.dp_bank_sel() {
            dp_state.current_select.set_dp_bank_sel(bank);

            tracing::debug!("Changing DP_BANK_SEL to {:x?}", dp_state.current_select);

            match dp_state.current_select {
                SelectCache::DPv1(select) => self.write_dp_register(dp, select)?,
                SelectCache::DPv3(select, _) => self.write_dp_register(dp, select)?,
            }
        }

        Ok(())
    }

    /// Fold a direct SELECT/SELECT1 write into the cached selection.
    ///
    /// SELECT holds the current AP and the active register banks (IHI0031G B2.2.9). The cache
    /// exists to skip redundant SELECT writes, so anything writing SELECT without going
    /// through [`Self::select_ap_and_ap_bank`] has to be folded in, or the cache keeps
    /// describing a selection the debug port no longer has. Debug sequences do exactly that:
    /// the MCX sequence opens with SELECT=0.
    ///
    /// A failed write leaves the selection genuinely unknown, so the cache is marked invalid
    /// and the next access writes SELECT again rather than trusting a value that may never
    /// have reached the target.
    fn sync_select_cache(
        &mut self,
        dp: DpAddress,
        address: DpRegisterAddress,
        value: u32,
        wrote: bool,
    ) {
        let is_select = address.address == 0x8 && address.bank.unwrap_or(0) == 0;
        let is_select1 = address.address == 0x4 && address.bank == Some(0x5);
        if !is_select && !is_select1 {
            return;
        }

        let Some(state) = self.dps.get_mut(&dp) else {
            return;
        };

        if !wrote {
            state.select_valid = false;
            return;
        }

        state.current_select = match (state.current_select, is_select) {
            (SelectCache::DPv1(_), true) => SelectCache::DPv1(SelectV1(value)),
            (SelectCache::DPv3(_, s1), true) => SelectCache::DPv3(SelectV3(value), s1),
            (SelectCache::DPv3(s, _), false) => SelectCache::DPv3(s, Select1(value)),
            (current, false) => current,
        };
        state.select_valid = true;
    }

    fn select_ap_and_ap_bank(
        &mut self,
        ap: &FullyQualifiedApAddress,
        ap_register_address: u64,
    ) -> Result<(), ArmError> {
        let dp_state = self.select_dp(ap.dp())?;

        let previous_select = dp_state.current_select;
        let was_valid = dp_state.select_valid;
        match (ap.ap(), &mut dp_state.current_select) {
            (ApAddress::V1(port), SelectCache::DPv1(s)) => {
                let ap_register_address = (ap_register_address & 0xFF) as u8;
                let ap_bank = ap_register_address >> 4;
                s.set_ap_sel(*port);
                s.set_ap_bank_sel(ap_bank);
            }
            (ApAddress::V2(base), SelectCache::DPv3(s, s1)) => {
                let address = base.0.unwrap_or(0) + ap_register_address;
                s.set_addr(((address >> 4) & 0xFFFF_FFFF) as u32);
                s1.set_addr((address >> 32) as u32);
            }
            (ApAddress::V1(port), SelectCache::DPv3(s, s1)) if *port == 0 => {
                // Some externally generated target descriptions still model the root APv2
                // memory interface as legacy AP index 0. Treat that as base address 0x0
                // so DPv3/MINDP targets remain usable.
                tracing::warn!(
                    "DPv3 target was configured with legacy AP index 0; treating it as APv2 base 0x0"
                );
                let address = ap_register_address;
                s.set_addr(((address >> 4) & 0xFFFF_FFFF) as u32);
                s1.set_addr((address >> 32) as u32);
            }
            (ApAddress::V1(port), SelectCache::DPv3(_, _)) => {
                return Err(ArmError::Other(format!(
                    "DPv3 targets require APv2 addresses in target descriptions; got legacy AP index {port}. Use `ap: !v2 0x...`."
                )));
            }
            (ApAddress::V2(_), SelectCache::DPv1(_)) => {
                return Err(ArmError::Other(format!(
                    "The selected target uses an APv2 address ({ap:x?}), but the connected debug port only supports the ADIv5 SELECT register. This usually means the wrong chip was selected for the attached target."
                )));
            }
        }

        // Leave DP bank 0 selected, so that address 0x4 is CTRL/STAT. The JTAG transfers read it
        // after the AP accesses to find a failed access.
        dp_state.current_select.set_dp_bank_sel(0);

        if !was_valid || previous_select != dp_state.current_select {
            tracing::debug!("Changing SELECT to {:x?}", dp_state.current_select);

            match (previous_select, dp_state.current_select) {
                (_, SelectCache::DPv1(select)) => {
                    self.write_dp_register(ap.dp(), select)?;
                }
                (previous, SelectCache::DPv3(select, select1)) => {
                    // SELECT1 is in DP bank 5, so it goes first, and SELECT selects bank 0 again.
                    let select1_changed = !matches!(
                        previous,
                        SelectCache::DPv3(_, previous_select1) if previous_select1 == select1
                    );
                    if !was_valid || select1_changed {
                        self.write_dp_register(ap.dp(), select1)?;
                    }
                    self.write_dp_register(ap.dp(), select)?;
                }
            }
        }

        Ok(())
    }
}

impl SwoAccess for ArmCommunicationInterface {
    fn enable_swo(&mut self, config: &SwoConfig) -> Result<(), ArmError> {
        match self.transport().probe().get_swo_interface_mut() {
            Some(interface) => interface.enable_swo(config),
            None => Err(ArmError::ArchitectureRequired(&["ARMv7", "ARMv8"])),
        }
    }

    fn disable_swo(&mut self) -> Result<(), ArmError> {
        match self.transport().probe().get_swo_interface_mut() {
            Some(interface) => interface.disable_swo(),
            None => Err(ArmError::ArchitectureRequired(&["ARMv7", "ARMv8"])),
        }
    }

    fn read_swo_timeout(&mut self, timeout: Duration) -> Result<Vec<u8>, ArmError> {
        match self.transport().probe().get_swo_interface_mut() {
            Some(interface) => interface.read_swo_timeout(timeout),
            None => Err(ArmError::ArchitectureRequired(&["ARMv7", "ARMv8"])),
        }
    }
}

/// Whether two accesses belong to the same run: one register, in one direction.
///
/// A transport with no batch replays runs with its repeated-access commands -- its block
/// transfers -- so a run must not span a change of register or of direction.
fn same_run(a: &(u64, Option<u32>), b: &(u64, Option<u32>)) -> bool {
    a.0 == b.0 && a.1.is_some() == b.1.is_some()
}

impl DapAccess for ArmCommunicationInterface {
    fn read_raw_dp_register(
        &mut self,
        dp: DpAddress,
        address: DpRegisterAddress,
    ) -> Result<u32, ArmError> {
        self.select_dp_and_dp_bank(dp, &address)?;
        self.transport().read(RegisterAddress::DpRegister(address))
    }

    fn write_raw_dp_register(
        &mut self,
        dp: DpAddress,
        address: DpRegisterAddress,
        mut value: u32,
    ) -> Result<(), ArmError> {
        // Bit-banging probes clock a data phase after a WAIT, which is only legal with overrun
        // detection on. A debug sequence can reach an AP inside `debug_port_start`, before
        // `select_dp` sets the bit, so every CTRL/STAT write keeps it set.
        if self.use_overrun_detect
            && address.address == Ctrl::ADDRESS.address
            && address.bank.unwrap_or(0) == 0
        {
            let mut ctrl = Ctrl(value);
            ctrl.set_orun_detect(true);
            value = ctrl.0;
        }

        self.select_dp_and_dp_bank(dp, &address)?;
        let result = self
            .transport()
            .write(RegisterAddress::DpRegister(address), value);

        self.sync_select_cache(dp, address, value, result.is_ok());

        result
    }

    fn read_raw_ap_register(
        &mut self,
        ap: &FullyQualifiedApAddress,
        address: u64,
    ) -> Result<u32, ArmError> {
        self.retry_after_link_loss(ap.dp(), |this| {
            this.select_ap_and_ap_bank(ap, address)?;
            let register = RegisterAddress::ApRegister((address & 0xFF) as u8);
            this.transport().read(register)
        })
    }

    fn read_raw_ap_register_repeated(
        &mut self,
        ap: &FullyQualifiedApAddress,
        address: u64,
        values: &mut [u32],
    ) -> Result<(), ArmError> {
        self.select_ap_and_ap_bank(ap, address)?;
        self.transport()
            .read_ap_repeated((address & 0xFF) as u8, values)
    }

    fn access_raw_ap_registers(
        &mut self,
        ap: &FullyQualifiedApAddress,
        accesses: &[(u64, Option<u32>)],
        values: &mut [u32],
    ) -> Result<(), ArmError> {
        let Some(&(first, _)) = accesses.first() else {
            return Ok(());
        };

        // The bank is selected once, from the first address, so an access from another bank would
        // reach a different register and report success. Checked in release builds too.
        assert!(
            accesses
                .iter()
                .all(|&(address, _)| address >> 4 == first >> 4),
            "every access has to be in the same AP register bank"
        );
        debug_assert!(
            values.len() >= accesses.iter().filter(|(_, value)| value.is_none()).count(),
            "every read needs a word to land in"
        );

        if self.transport().ap_batch().is_none() {
            // Without a batch to pack, the list is replayed. A repeat of one register is still a
            // block transfer here, and one access at a time would undo it.
            let mut read = 0;
            for run in accesses.chunk_by(same_run) {
                match run {
                    [(address, Some(value))] => self.write_raw_ap_register(ap, *address, *value)?,
                    [(address, Some(_)), ..] => {
                        let data: Vec<u32> = run
                            .iter()
                            .map(|(_, value)| value.expect("a run of writes holds only writes"))
                            .collect();
                        self.write_raw_ap_register_repeated(ap, *address, &data)?;
                    }
                    [(address, None)] => {
                        values[read] = self.read_raw_ap_register(ap, *address)?;
                        read += 1;
                    }
                    [(address, None), ..] => {
                        self.read_raw_ap_register_repeated(
                            ap,
                            *address,
                            &mut values[read..read + run.len()],
                        )?;
                        read += run.len();
                    }
                    [] => unreachable!("a run holds at least one access"),
                }
            }
            return Ok(());
        }

        if accesses.iter().any(|(_, value)| value.is_some()) {
            self.forget_memory_ap(ap);
        }
        self.select_ap_and_ap_bank(ap, first)?;

        self.transport()
            .ap_batch()
            .expect("the transport has an AP batch, checked above")
            .access_ap(accesses, values)
    }

    fn write_raw_ap_register(
        &mut self,
        ap: &FullyQualifiedApAddress,
        address: u64,
        value: u32,
    ) -> Result<(), ArmError> {
        self.forget_memory_ap(ap);
        self.retry_after_link_loss(ap.dp(), |this| {
            this.select_ap_and_ap_bank(ap, address)?;
            let register = RegisterAddress::ApRegister((address & 0xFF) as u8);
            this.transport().write(register, value)
        })
    }

    fn write_raw_ap_register_repeated(
        &mut self,
        ap: &FullyQualifiedApAddress,
        address: u64,
        values: &[u32],
    ) -> Result<(), ArmError> {
        self.forget_memory_ap(ap);
        self.select_ap_and_ap_bank(ap, address)?;
        self.transport()
            .write_ap_repeated((address & 0xFF) as u8, values)
    }

    fn flush(&mut self) -> Result<(), ArmError> {
        Ok(())
    }

    fn active_wire_protocol(&self) -> Option<WireProtocol> {
        self.transport.as_ref()?.protocol()
    }

    fn debug_port_reconnect_with(
        &mut self,
        connect: &mut dyn FnMut(&mut dyn DebugPortWire) -> Result<(), ArmError>,
    ) -> Result<(), ArmError> {
        self.forget_memory_aps();
        self.with_debug_port_wire(|wire| connect(wire))
    }

    fn memory_ap_epoch(&self) -> u64 {
        self.memory_ap_epoch
    }

    fn take_memory_ap(&mut self, ap: &FullyQualifiedApAddress) -> Option<ap::MemoryAp> {
        self.dps.get_mut(&ap.dp())?.memory_aps.remove(ap.ap())
    }

    fn store_memory_ap(&mut self, memory_ap: ap::MemoryAp) {
        let address = memory_ap.ap_address().clone();
        if let Some(state) = self.dps.get_mut(&address.dp()) {
            // Another interface stored this AP while ours was in use, so neither state is trusted.
            if state.memory_aps.remove(address.ap()).is_none() {
                state.memory_aps.insert(address.ap().clone(), memory_ap);
            }
        }
    }
}

/// Information about the chip target we are currently attached to.
/// This can be used for discovery, tho, for now it does not work optimally,
/// as some manufacturers (e.g. ST Microelectronics) violate the spec and thus need special discovery procedures.
#[derive(Debug, Clone)]
pub struct ArmChipInfo {
    /// The JEP106 code of the manufacturer of this chip target.
    pub manufacturer: JEP106Code,
    /// The unique part number of the chip target. Unfortunately this only unique in the spec.
    /// In practice some manufacturers violate the spec and assign a part number to an entire family.
    ///
    /// Consider this not unique when working with targets!
    pub part: u16,
    /// The access port whose ROM table identified the chip.
    pub access_port: FullyQualifiedApAddress,
}

impl std::fmt::Display for ArmChipInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let manu = match self.manufacturer.get() {
            Some(name) => name.to_string(),
            None => format!(
                "<unknown manufacturer (cc={:2x}, id={:2x})>",
                self.manufacturer.cc, self.manufacturer.id
            ),
        };
        write!(f, "{} 0x{:04x}", manu, self.part)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::architecture::arm::sequences::DefaultArmSequence;
    use crate::probe::swd::mock::{MockSwdProbe, RecordedOp, RecordedPins, RecordedSequence};
    use crate::probe::swd::{Direction, Port, output_levels};
    use crate::probe::{
        BitSequence, BitbangJtag, BitbangSwd, IoSequenceItem, JtagChainState, TapState,
    };
    use bitvec::vec::BitVec;

    const DP_RDBUFF_ADDR: u8 = 0b1100;
    const DP_SELECT_ADDR: u8 = 0b1000;
    const DP_CTRL_ADDR: u8 = 0b0100;

    fn swd_interface(
        probe: MockSwdProbe,
    ) -> (
        Box<dyn ArmDebugInterface>,
        Arc<std::sync::Mutex<Vec<RecordedOp>>>,
    ) {
        let operations = probe.shared_operations();
        let interface = ArmCommunicationInterface::create_swd(
            Box::new(probe),
            SwdSettings::default(),
            DefaultArmSequence::create(),
            false,
        );
        (interface, operations)
    }

    fn read_ops(ops: &[RecordedOp]) -> Vec<(Port, u8)> {
        ops.iter()
            .filter(|op| op.direction == Direction::Read)
            .map(|op| (op.port, op.addr))
            .collect()
    }

    fn write_ops(ops: &[RecordedOp]) -> Vec<(Port, u8, u32)> {
        ops.iter()
            .filter(|op| op.direction == Direction::Write)
            .map(|op| (op.port, op.addr, op.data))
            .collect()
    }

    fn attach_ctrl_reads(probe: &mut MockSwdProbe, trailing: u32) {
        probe.set_read_sequence(
            Port::Dp,
            DP_CTRL_ADDR,
            std::iter::repeat_n(0xA000_0000, 3)
                .chain(std::iter::repeat_n(trailing, 100))
                .collect(),
        );
    }

    fn finish_attach(
        interface: &mut Box<dyn ArmDebugInterface>,
        operations: &Arc<std::sync::Mutex<Vec<RecordedOp>>>,
    ) {
        interface
            .select_debug_port(DpAddress::Default)
            .expect("attach should succeed");
        operations.lock().unwrap().clear();
    }

    fn prepare_swd_probe(probe: &mut MockSwdProbe) {
        push_attach_responses(probe);
        attach_ctrl_reads(probe, 0);
    }

    #[test]
    fn swj_pins_is_passed_to_the_swd_probe() {
        // The reset release of connect-under-reset drives nRESET through swj_pins.
        let probe = MockSwdProbe::new();
        let pins = probe.shared_pins();
        let (mut interface, _) = swd_interface(probe);
        let nreset = 1 << 7;
        assert_eq!(interface.swj_pins(nreset, nreset, 10).unwrap(), 0xFFFF_FFFF);
        assert_eq!(
            *pins.lock().unwrap(),
            [RecordedPins {
                out: nreset as u8,
                select: nreset as u8,
                wait: Duration::from_micros(10),
            }]
        );
    }

    #[test]
    fn swj_pins_returns_the_levels_that_the_probe_reads() {
        let (mut interface, _) = swd_interface(MockSwdProbe::new().reads_pins(0x01));
        let nreset = 1 << 7;
        assert_eq!(interface.swj_pins(nreset, nreset, 0).unwrap(), 0x01);
    }

    #[test]
    fn reset_hardware_deassert_polls_nreset_when_the_probe_reads_pins() {
        let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
        let nreset = 1 << 7;

        let (mut interface, _) = swd_interface(MockSwdProbe::new().reads_pins(nreset));
        DefaultArmSequence(())
            .reset_hardware_deassert(interface.as_mut(), &ap)
            .unwrap();

        let (mut interface, _) = swd_interface(MockSwdProbe::new().reads_pins(0));
        assert!(matches!(
            DefaultArmSequence(()).reset_hardware_deassert(interface.as_mut(), &ap),
            Err(ArmError::Timeout)
        ));
    }

    #[test]
    fn swd_dp_read_writes_select_for_bank_switch() {
        let mut probe = MockSwdProbe::new();
        prepare_swd_probe(&mut probe);
        let (mut interface, operations) = swd_interface(probe);
        finish_attach(&mut interface, &operations);

        let value = interface
            .read_raw_dp_register(
                DpAddress::Default,
                DpRegisterAddress {
                    address: DP_CTRL_ADDR,
                    bank: Some(1),
                },
            )
            .expect("read should succeed");
        assert_eq!(value, 0);

        let ops = operations.lock().unwrap();
        assert_eq!(write_ops(&ops), vec![(Port::Dp, DP_SELECT_ADDR, 1)]);
        assert_eq!(
            read_ops(&ops),
            vec![(Port::Dp, DP_RDBUFF_ADDR), (Port::Dp, DP_CTRL_ADDR)]
        );
    }

    #[test]
    fn swd_dp_write_writes_select_for_bank_switch() {
        // Overrun detection must leave the other registers at this address, such as DLCR and
        // SELECT1, as written: bit 0 means something else there.
        for use_overrun_detect in [false, true] {
            let mut probe = MockSwdProbe::new();
            prepare_swd_probe(&mut probe);
            let (mut interface, operations, _) =
                swd_interface_with_overrun(probe, use_overrun_detect);
            finish_attach(&mut interface, &operations);

            interface
                .write_raw_dp_register(
                    DpAddress::Default,
                    DpRegisterAddress {
                        address: DP_CTRL_ADDR,
                        bank: Some(1),
                    },
                    0x1234,
                )
                .expect("write should succeed");

            let ops = operations.lock().unwrap();
            assert_eq!(
                write_ops(&ops),
                vec![
                    (Port::Dp, DP_SELECT_ADDR, 1),
                    (Port::Dp, DP_CTRL_ADDR, 0x1234),
                ],
                "use_overrun_detect: {use_overrun_detect}"
            );
        }
    }

    #[test]
    fn an_access_list_groups_into_runs_of_one_register() {
        // The shape a block read reaches the probe as: the address, then the data register again
        // and again. A transport without a batch has to see that repeat to keep using its block
        // command.
        let accesses = [
            (0xD04, Some(0x2000_0000)),
            (0xD0C, None),
            (0xD0C, None),
            (0xD0C, None),
            (0xD04, Some(0x2000_1000)),
            (0xD0C, Some(1)),
            (0xD0C, Some(2)),
        ];

        let runs: Vec<usize> = accesses.chunk_by(same_run).map(<[_]>::len).collect();
        assert_eq!(runs, vec![1, 3, 1, 2]);
    }

    #[test]
    fn a_run_ends_where_the_direction_turns_around() {
        // A read and a write of one register are different commands, so they are different runs.
        let accesses = [
            (0xD0C, None),
            (0xD0C, None),
            (0xD0C, Some(7)),
            (0xD0C, None),
        ];

        let runs: Vec<usize> = accesses.chunk_by(same_run).map(<[_]>::len).collect();
        assert_eq!(runs, vec![2, 1, 1]);
    }

    #[test]
    fn an_empty_access_list_has_no_runs() {
        let empty: [(u64, Option<u32>); 0] = [];
        assert_eq!(empty.chunk_by(same_run).count(), 0);
    }

    #[test]
    fn swd_ap_read_includes_rdbuff() {
        let mut probe = MockSwdProbe::new();
        prepare_swd_probe(&mut probe);
        probe.set_read_sequence(Port::Ap, 0b1100, vec![99]);
        probe.set_read_value(Port::Dp, DP_RDBUFF_ADDR, 42);
        let (mut interface, operations) = swd_interface(probe);
        finish_attach(&mut interface, &operations);

        let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
        let value = interface
            .read_raw_ap_register(&ap, 0x0C)
            .expect("read should succeed");
        assert_eq!(value, 42);

        let ops = operations.lock().unwrap();
        assert_eq!(
            read_ops(&ops),
            vec![(Port::Ap, 0b1100), (Port::Dp, DP_RDBUFF_ADDR)]
        );
    }

    #[test]
    fn swd_ap_read_repeated_returns_16_values() {
        let mut probe = MockSwdProbe::new();
        prepare_swd_probe(&mut probe);
        probe.set_read_sequence(Port::Ap, 0b1100, std::iter::once(0).chain(1..=15).collect());
        probe.set_read_value(Port::Dp, DP_RDBUFF_ADDR, 16);
        let (mut interface, operations) = swd_interface(probe);
        finish_attach(&mut interface, &operations);

        let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
        let mut values = vec![0; 16];
        interface
            .read_raw_ap_register_repeated(&ap, 0x0C, &mut values)
            .expect("read should succeed");
        assert_eq!(values, (1..=16).collect::<Vec<_>>());

        let ops = operations.lock().unwrap();
        assert_eq!(read_ops(&ops).len(), 17);
    }

    #[test]
    fn swd_ap_write_repeated_posts_16_values() {
        let mut probe = MockSwdProbe::new();
        prepare_swd_probe(&mut probe);
        let (mut interface, operations) = swd_interface(probe);
        finish_attach(&mut interface, &operations);

        let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
        let values: Vec<u32> = (0..16).map(|i| 0xABCD_0000 | i as u32).collect();
        interface
            .write_raw_ap_register_repeated(&ap, 0x0C, &values)
            .expect("write should succeed");

        let ops = operations.lock().unwrap();
        assert_eq!(
            ops.iter()
                .filter(|op| op.direction == Direction::Write && op.port == Port::Ap)
                .count(),
            16
        );
        assert_eq!(read_ops(&ops).last(), Some(&(Port::Dp, DP_RDBUFF_ADDR)));
    }

    #[test]
    fn swd_direct_select_write_invalidates_the_cached_selection() {
        // SELECT holds APSEL and the active register banks (IHI0031G B2.2.9). Debug sequences
        // write it directly - the MCX sequence opens with SELECT=0 - so the cache has to
        // follow. Otherwise the next access to the previously selected AP skips its SELECT
        // write and the transfer lands on whichever AP the direct write left selected.
        let mut probe = MockSwdProbe::new();
        prepare_swd_probe(&mut probe);
        probe.set_read_value(Port::Dp, DP_RDBUFF_ADDR, 42);
        let (mut interface, operations) = swd_interface(probe);
        finish_attach(&mut interface, &operations);

        let ap1 = FullyQualifiedApAddress::v1_with_default_dp(1);
        interface
            .read_raw_ap_register(&ap1, 0x0C)
            .expect("read should succeed");

        interface
            .write_raw_dp_register(
                DpAddress::Default,
                DpRegisterAddress {
                    address: DP_SELECT_ADDR,
                    bank: None,
                },
                0,
            )
            .expect("write should succeed");

        operations.lock().unwrap().clear();
        interface
            .read_raw_ap_register(&ap1, 0x0C)
            .expect("read should succeed");

        let ops = operations.lock().unwrap();
        assert_eq!(
            write_ops(&ops),
            vec![(Port::Dp, DP_SELECT_ADDR, 1 << 24)],
            "AP1 must be reselected after a direct SELECT write"
        );
    }

    #[test]
    fn an_ap_access_selects_dp_bank_0_again() {
        // The JTAG transfers of CMSIS-DAP read CTRL/STAT at address 0x4 after the AP accesses.
        let mut probe = MockSwdProbe::new();
        prepare_swd_probe(&mut probe);
        let (mut interface, operations) = swd_interface(probe);
        finish_attach(&mut interface, &operations);

        let dlcr = DpRegisterAddress {
            address: DP_CTRL_ADDR,
            bank: Some(1),
        };
        interface
            .read_raw_dp_register(DpAddress::Default, dlcr)
            .expect("read should succeed");

        operations.lock().unwrap().clear();
        let ap = FullyQualifiedApAddress::v1_with_default_dp(0);
        interface
            .read_raw_ap_register(&ap, 0x0C)
            .expect("read should succeed");

        let ops = operations.lock().unwrap();
        assert_eq!(write_ops(&ops), vec![(Port::Dp, DP_SELECT_ADDR, 0)]);
    }

    #[test]
    fn a_dpv3_ap_select_writes_select1_before_select() {
        // SELECT1 is in DP bank 5, so SELECT has to come last to select bank 0 again.
        let mut probe = MockSwdProbe::new();
        probe.set_read_value(Port::Dp, 0, 0x2BA0_3477);
        probe.set_read_value(Port::Dp, DP_RDBUFF_ADDR, 0);
        attach_ctrl_reads(&mut probe, 0);
        let (mut interface, operations) = swd_interface(probe);
        finish_attach(&mut interface, &operations);

        let ap = FullyQualifiedApAddress::v2_with_default_dp(
            crate::architecture::arm::ApV2Address::new(0x1_0000_2000),
        );
        interface
            .read_raw_ap_register(&ap, 0x0C)
            .expect("read should succeed");

        let ops = operations.lock().unwrap();
        assert_eq!(
            write_ops(&ops),
            vec![
                (Port::Dp, DP_SELECT_ADDR, 0x2005),
                (Port::Dp, DP_CTRL_ADDR, 1),
                (Port::Dp, DP_SELECT_ADDR, 0x2000),
            ]
        );
    }

    type SwdTestInterface = (
        Box<dyn ArmDebugInterface>,
        Arc<std::sync::Mutex<Vec<RecordedOp>>>,
        Arc<std::sync::Mutex<Vec<RecordedSequence>>>,
    );

    fn swd_interface_with_overrun(
        probe: MockSwdProbe,
        use_overrun_detect: bool,
    ) -> SwdTestInterface {
        let operations = probe.shared_operations();
        let sequences = probe.shared_sequences();
        let interface = ArmCommunicationInterface::create_swd(
            Box::new(probe),
            SwdSettings::default(),
            DefaultArmSequence::create(),
            use_overrun_detect,
        );
        (interface, operations, sequences)
    }

    fn sequence_contains(sequences: &[RecordedSequence], expected: BitSequence) -> bool {
        sequences.iter().any(|recorded| recorded.bits == expected)
    }

    fn push_attach_responses(probe: &mut MockSwdProbe) {
        const DPIDR: u32 = 0x2BA0_1477;

        probe.set_read_value(Port::Dp, 0, DPIDR);
        probe.set_read_value(Port::Dp, DP_RDBUFF_ADDR, 0);
    }

    fn push_multidrop_attach_responses(probe: &mut MockSwdProbe, targetsel: u32) {
        push_attach_responses(probe);
        probe.set_read_sequence(
            Port::Dp,
            DP_CTRL_ADDR,
            [targetsel, targetsel, 0xA000_0000, 0xA000_0000, 0xA000_0000]
                .into_iter()
                .collect(),
        );
    }

    #[test]
    fn swd_select_dp_runs_port_setup_with_jtag_to_swd_switch() {
        let mut probe = MockSwdProbe::new();
        prepare_swd_probe(&mut probe);
        let (mut interface, _, sequences) = swd_interface_with_overrun(probe, false);

        interface
            .select_debug_port(DpAddress::Default)
            .expect("select should succeed");

        let sequences = sequences.lock().unwrap();
        assert!(sequence_contains(
            &sequences,
            BitSequence::from_u64(16, 0xE79E),
        ));
    }

    #[test]
    fn swd_multidrop_select_dp_runs_dormant_entry() {
        let mut probe = MockSwdProbe::new();
        push_multidrop_attach_responses(&mut probe, 0x1234_5678);
        let (mut interface, _, sequences) = swd_interface_with_overrun(probe, false);

        interface
            .select_debug_port(DpAddress::Multidrop(0x1234_5678))
            .expect("select should succeed");

        let sequences = sequences.lock().unwrap();
        assert!(sequence_contains(
            &sequences,
            BitSequence::from_u64(31, 0x33BB_BBBA),
        ));
    }

    /// A JTAG probe that drives SWJ output on TMS and records every TMS level and pin request.
    #[derive(Debug, Default)]
    struct TmsRecorder {
        tms: Vec<bool>,
        tdi: Vec<bool>,
        pins: Arc<std::sync::Mutex<Vec<(u8, u8)>>>,
        jtag_state: JtagChainState,
        swd_settings: SwdSettings,
    }

    impl DebugProbe for TmsRecorder {
        fn get_name(&self) -> &str {
            "TMS recorder"
        }

        fn speed_khz(&self) -> u32 {
            0
        }

        fn set_speed(&mut self, speed_khz: u32) -> Result<u32, DebugProbeError> {
            Ok(speed_khz)
        }

        fn attach(&mut self) -> Result<(), DebugProbeError> {
            Ok(())
        }

        fn detach(&mut self) -> Result<(), crate::Error> {
            Ok(())
        }

        fn target_reset(&mut self) -> Result<(), DebugProbeError> {
            Ok(())
        }

        fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
            Ok(())
        }

        fn set_reset_line_connected(&mut self, _connected: bool) {}

        fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
            Ok(())
        }

        fn select_protocol(&mut self, _protocol: WireProtocol) -> Result<(), DebugProbeError> {
            Ok(())
        }

        fn active_protocol(&self) -> Option<WireProtocol> {
            Some(WireProtocol::Jtag)
        }

        fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe> {
            self
        }

        fn try_as_swd_probe_mut(&mut self) -> Option<&mut dyn SwdProbe> {
            Some(self)
        }

        fn try_as_jtag_chain_access_mut(&mut self) -> Option<&mut dyn JtagChainAccess> {
            Some(self)
        }
    }

    impl BitbangJtag for TmsRecorder {
        fn tap_state(&mut self) -> &mut TapState {
            &mut self.jtag_state.tap_state
        }

        fn shift(&mut self, tms: bool, tdi: bool, _capture: bool) -> Result<(), DebugProbeError> {
            self.tms.push(tms);
            self.tdi.push(tdi);
            Ok(())
        }

        fn flush(&mut self) -> Result<(), DebugProbeError> {
            Ok(())
        }

        fn captured(&mut self) -> Result<BitVec, DebugProbeError> {
            Ok(BitVec::new())
        }
    }

    impl JtagChainAccess for TmsRecorder {
        fn chain_state(&mut self) -> &mut JtagChainState {
            &mut self.jtag_state
        }

        fn chain_state_ref(&self) -> &JtagChainState {
            &self.jtag_state
        }
    }

    impl BitbangSwd for TmsRecorder {
        fn swd_io<S>(&mut self, swdio: S) -> Result<Vec<bool>, DebugProbeError>
        where
            S: IntoIterator<Item = IoSequenceItem>,
        {
            let levels = output_levels(swdio)?;
            self.tms.extend(&levels);
            Ok(vec![false; levels.len()])
        }

        fn swd_settings(&self) -> &SwdSettings {
            &self.swd_settings
        }

        fn swj_pins_op(
            &mut self,
            out: Pins,
            select: Pins,
            _wait: Duration,
        ) -> Result<(), DebugProbeError> {
            self.pins.lock().unwrap().push((out.0, select.0));
            Ok(())
        }
    }

    #[test]
    fn jtag_swj_sequence_drives_tms_and_resets_the_tap_state() {
        let mut probe = TmsRecorder::default();
        probe.jtag_state.tap_state = TapState::RunTestIdle;
        let mut wire = JtagDebugPortWire {
            probe: &mut probe,
            settings: SwdSettings::default(),
            dp_version: None,
        };

        let switch = BitSequence::from_u64(16, 0xE73C);
        wire.swj_sequence(&BitSequence::repeat(true, 51)).unwrap();
        wire.swj_sequence(&switch).unwrap();
        wire.swj_sequence(&BitSequence::from_u64(6, 0x3F)).unwrap();
        wire.jtag_sequence(false, &BitSequence::from_u64(1, 0x01))
            .unwrap();

        let mut expected = vec![true; 51];
        expected.extend(switch.iter());
        expected.extend([true; 6]);
        expected.push(false);
        assert_eq!(probe.tms, expected);
        assert_eq!(probe.jtag_state.tap_state, TapState::RunTestIdle);
    }

    #[test]
    fn jtag_swj_sequence_tracks_the_tap_through_the_bits() {
        // The bits go out from the least significant one.
        let cases = [
            (TapState::ShiftDr, 6, 0b01_1111, TapState::RunTestIdle),
            (TapState::RunTestIdle, 3, 0b001, TapState::ShiftDr),
            (TapState::PauseDr, 6, 0x3F, TapState::TestLogicReset),
            (TapState::ShiftIr, 54, (1 << 51) - 1, TapState::RunTestIdle),
            // Exit2-DR is not stable, so the state stays.
            (TapState::PauseDr, 1, 0b1, TapState::PauseDr),
        ];
        for (start, len, bits, end) in cases {
            let mut probe = TmsRecorder::default();
            probe.jtag_state.tap_state = start;
            JtagDebugPortWire {
                probe: &mut probe,
                settings: SwdSettings::default(),
                dp_version: None,
            }
            .swj_sequence(&BitSequence::from_u64(len, bits))
            .unwrap();
            assert_eq!(
                probe.jtag_state.tap_state, end,
                "{len} bits {bits:#b} from {start:?}"
            );
        }
    }

    #[test]
    fn jtag_sequence_ends_where_a_raw_sequence_ends() {
        use crate::probe::jtag::FullTapState;

        let states = [
            TapState::TestLogicReset,
            TapState::RunTestIdle,
            TapState::ShiftIr,
            TapState::ShiftDr,
            TapState::PauseIr,
            TapState::PauseDr,
        ];
        for start in states {
            for bits in 1..=8 {
                for tms in [false, true] {
                    let mut probe = TmsRecorder::default();
                    probe.jtag_state.tap_state = start;
                    let tdi = BitSequence::from_u64(bits, 0b1011_0010);
                    let result = JtagDebugPortWire {
                        probe: &mut probe,
                        settings: SwdSettings::default(),
                        dp_version: None,
                    }
                    .jtag_sequence(tms, &tdi);

                    let case = format!("{bits} bits of TMS {tms} from {start:?}");
                    let raw = (0..bits).fold(FullTapState::from(start), |state, _| state.step(tms));
                    let Some(end) = raw.stable() else {
                        assert!(result.is_err(), "{case}");
                        assert!(probe.tms.is_empty(), "{case}");
                        continue;
                    };
                    result.unwrap();
                    let walked = probe
                        .tms
                        .iter()
                        .fold(FullTapState::from(start), |state, &tms| state.step(tms));
                    assert_eq!(walked, raw, "{case}");
                    assert_eq!(probe.jtag_state.tap_state, end, "{case}");
                    if !tms {
                        assert_eq!(probe.tms, vec![false; bits], "{case}");
                    }
                    // A TAP in Shift samples TDI on every clock until it leaves.
                    if matches!(start, TapState::ShiftIr | TapState::ShiftDr) {
                        let sampled = if tms { 1 } else { bits };
                        let sent: Vec<bool> = tdi.iter().take(sampled).collect();
                        assert_eq!(probe.tdi[..sampled], sent[..], "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn jtag_swd_transfer_is_refused() {
        let mut probe = TmsRecorder::default();
        let mut batch = SwdBatch::new();
        let _ = batch.read(Port::Dp, 0);
        let error = SwdProbe::run_batch(&mut probe, &batch).unwrap_err();
        assert!(matches!(
            batch_probe_error(error),
            DebugProbeError::CommandNotSupportedByProbe { .. }
        ));
        assert!(probe.tms.is_empty());
    }

    #[test]
    fn jtag_interface_passes_swj_pins_to_the_probe() {
        // The reset release of connect-under-reset drives nRESET through swj_pins.
        let probe = TmsRecorder::default();
        let pins = probe.pins.clone();
        let mut interface = ArmCommunicationInterface::create_jtag(
            Box::new(probe),
            SwdSettings::default(),
            DefaultArmSequence::create(),
            false,
        );
        let nreset = 1 << 7;
        assert_eq!(interface.swj_pins(nreset, nreset, 10).unwrap(), 0xFFFF_FFFF);
        assert_eq!(*pins.lock().unwrap(), [(nreset as u8, nreset as u8)]);
        interface
            .swj_sequence(&BitSequence::repeat(true, 51))
            .unwrap();
    }

    #[test]
    fn swd_select_dp_reads_dpidr_and_sets_orun_detect() {
        let mut probe = MockSwdProbe::new();
        prepare_swd_probe(&mut probe);
        let (mut interface, operations, _) = swd_interface_with_overrun(probe, true);

        interface
            .select_debug_port(DpAddress::Default)
            .expect("select should succeed");

        let ops = operations.lock().unwrap();
        assert!(
            ops.iter()
                .any(|op| op.port == Port::Dp && op.addr == 0 && op.direction == Direction::Read),
            "expected a DPIDR read during attach"
        );
        assert!(
            ops.iter().any(|op| {
                op.port == Port::Dp
                    && op.addr == DP_CTRL_ADDR
                    && op.direction == Direction::Write
                    && (op.data & 1) == 1
            }),
            "expected overrun detect to be enabled in CTRL/STAT"
        );
    }

    #[test]
    fn swd_power_up_request_sets_orun_detect() {
        // A debug sequence may access an AP right after powering up, so detection has to be on
        // from the power-up write rather than from the check after `debug_port_start`.
        let mut probe = MockSwdProbe::new();
        push_attach_responses(&mut probe);
        probe.set_read_sequence(
            Port::Dp,
            DP_CTRL_ADDR,
            // Powered down when the port connects and when `debug_port_start` checks it.
            std::iter::repeat_n(0, 2)
                .chain(std::iter::repeat_n(0xA000_0000, 100))
                .collect(),
        );
        let (mut interface, operations, _) = swd_interface_with_overrun(probe, true);

        interface
            .select_debug_port(DpAddress::Default)
            .expect("select should succeed");

        let ctrl_writes: Vec<u32> = operations
            .lock()
            .unwrap()
            .iter()
            .filter(|op| {
                op.port == Port::Dp && op.addr == DP_CTRL_ADDR && op.direction == Direction::Write
            })
            .map(|op| op.data)
            .collect();
        assert!(
            ctrl_writes
                .first()
                .is_some_and(|&ctrl| Ctrl(ctrl).orun_detect()),
            "expected overrun detect in the first CTRL/STAT write, got {ctrl_writes:x?}"
        );
    }
}
