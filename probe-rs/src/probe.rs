//! Probe drivers
mod bits;
pub(crate) mod common;
mod held_reset;
pub mod usb_util;

pub mod blackmagic;
pub mod ch347;
pub mod cmsisdap;
#[cfg(any(test, feature = "test"))]
pub mod fake_probe;
pub mod ftdi;
pub mod glasgow;
pub mod jlink;
pub mod jtag;
pub mod list;
pub(crate) mod queue;
mod selector;
pub mod sifliuart;
pub mod stlink;
pub mod swd;
pub mod target_serial;
pub mod ti_icdi;
pub mod wlink;
pub mod xds110;
pub mod xvc;

use crate::CoreStatus;
use crate::architecture::arm::sequences::{ArmDebugSequence, DefaultArmSequence};
use crate::architecture::arm::{
    ArmDebugInterface, ArmError, SwoAccess,
    communication_interface::{ArmCommunicationInterface, probe_debug_port_wire},
    traits::DebugPortWire,
};
use crate::architecture::riscv::communication_interface::{RiscvError, RiscvInterfaceBuilder};
use crate::architecture::xtensa::communication_interface::{
    XtensaCommunicationInterface, XtensaDebugInterfaceState, XtensaError,
};
use crate::config::TargetSelector;
use crate::config::registry::Registry;
use crate::{Error, Permissions, Session};
use bitvec::slice::BitSlice;
use common::ScanChainError;
use parking_lot::RecursiveRwLock;
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::fmt;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use target_serial::TargetSerial;

pub use bits::BitSequence;
pub use jtag::chain::ChainParams;
pub use jtag::{
    BitbangJtag, JtagBatch, JtagChain, JtagChainAccess, JtagChainState, JtagOp, JtagProbe, TapState,
};
pub use queue::{
    Batch, BatchError, BatchExecutionError, ErasedBatch, Handle, HandleId, JtagQueue, Results,
};
#[allow(deprecated)]
pub use queue::{DeferredResultIndex, DeferredResultSet, ErasedQueue, Queue};
pub use selector::{
    DebugProbeSelector, DeviceAddress, TcpAddress, UnixAddress, UsbLocation, UsbSelector,
};

pub(crate) use held_reset::{HeldReset, ResetAssertion};
pub use swd::{
    BitbangSwd, Direction, IoSequenceItem, Pins, Port, SwdBatch, SwdOp, SwdPort, SwdProbe,
    SwdSettings, SwdTransferError,
};

/// Used to log warnings when the measured target voltage is
/// lower than 1.4V, if at all measurable.
const LOW_TARGET_VOLTAGE_WARNING_THRESHOLD: f32 = 1.4;

// Recursive: a driver compares selectors, which needs all drivers, while a lister holds the lock.
static DRIVERS: LazyLock<RecursiveRwLock<Vec<&'static dyn ProbeFactory>>> = LazyLock::new(|| {
    let probes: Vec<&'static dyn ProbeFactory> = vec![
        &blackmagic::BlackMagicProbeFactory,
        // Before CMSIS-DAP, which also opens the XDS110.
        &xds110::Xds110Factory,
        &cmsisdap::CmsisDapFactory,
        &ftdi::FtdiProbeFactory,
        &stlink::StLinkFactory,
        &jlink::JLinkFactory,
        &wlink::WchLinkFactory,
        &sifliuart::SifliUartFactory,
        &glasgow::GlasgowFactory,
        &ch347::Ch347Factory,
        &xvc::XvcFactory,
        &ti_icdi::IcdiFactory,
    ];

    RecursiveRwLock::new(probes)
});

pub(crate) fn register_probe_factory(factory: &'static dyn ProbeFactory) {
    DRIVERS.write().push(factory);
}

/// Which  selection sequence to use when cJTAG is selected.
#[derive(Copy, Clone, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum CjtagActivation {
    /// Long-form sequence
    Long,
    /// Short-form sequence
    Short,
}

/// The protocol that is to be used by the probe when communicating with the target.
///
/// For ARM select `Swd` or `Jtag`, for RISC-V select `Jtag`. `CJtag` is JTAG over the two
/// wires of IEEE 1149.7 (OScan1), for probes that translate it.
#[derive(Copy, Clone, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum WireProtocol {
    /// Serial Wire Debug is ARMs proprietary standard for communicating with ARM cores.
    /// You can find specifics in the [`ARM Debug Interface v5.2`](https://developer.arm.com/documentation/ihi0031/f/?lang=en) specification.
    Swd,
    /// JTAG is a standard which is supported by many chips independent of architecture.
    /// See [`Wikipedia`](https://en.wikipedia.org/wiki/JTAG) for more info.
    Jtag,
    /// Compact JTAG (IEEE 1149.7) on two wires, TMSC and TCKC, in the OScan1 format. The probe
    /// translates the JTAG operations, so the target sees JTAG.
    CJtag(CjtagActivation),
}

impl WireProtocol {
    /// Whether the protocol carries JTAG operations: JTAG or cJTAG.
    pub fn is_jtag(self) -> bool {
        matches!(self, WireProtocol::Jtag | WireProtocol::CJtag(_))
    }

    /// Whether the protocol is cJTAG specifically.
    pub fn is_cjtag(self) -> bool {
        matches!(self, WireProtocol::CJtag(_))
    }
}

impl fmt::Display for WireProtocol {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            WireProtocol::Swd => f.write_str("SWD"),
            WireProtocol::Jtag => f.write_str("JTAG"),
            WireProtocol::CJtag(selection_sequence) => {
                if selection_sequence == &CjtagActivation::Long {
                    f.write_str("cJTAG")
                } else {
                    f.write_str("cJTAG (Short OAC)")
                }
            }
        }
    }
}

impl std::str::FromStr for WireProtocol {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match &s.to_ascii_lowercase()[..] {
            "swd" => Ok(WireProtocol::Swd),
            "jtag" => Ok(WireProtocol::Jtag),
            "cjtag" => Ok(WireProtocol::CJtag(CjtagActivation::Long)),
            "cjtag-short" => Ok(WireProtocol::CJtag(CjtagActivation::Short)),
            _ => Err(format!(
                "'{s}' is not a valid protocol. Choose 'swd', 'jtag', 'cjtag', or 'cjtag-short'."
            )),
        }
    }
}

/// Sends a line reset, the SWJ-DP SWD to JTAG switch sequence and a TAP reset.
fn switch_swd_to_jtag(wire: &mut dyn DebugPortWire) -> Result<(), ArmError> {
    wire.swj_sequence(&BitSequence::from_u64(51, (1 << 51) - 1))?;
    wire.swj_sequence(&BitSequence::from_u64(16, 0xE73C))?;
    wire.swj_sequence(&BitSequence::from_u64(6, 0x3F))
}

/// Marker trait for all probe errors.
pub trait ProbeError: std::error::Error + Send + Sync + std::any::Any {}

impl std::error::Error for Box<dyn ProbeError> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.as_ref().source()
    }
}

/// A probe-specific error.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct BoxedProbeError(#[from] Box<dyn ProbeError>);

impl BoxedProbeError {
    fn as_any(&self) -> &dyn std::any::Any {
        self.0.as_ref()
    }

    /// Returns true if the underlying error is of type `T`.
    pub fn is<T: ProbeError>(&self) -> bool {
        self.as_any().is::<T>()
    }

    /// Attempts to downcast the error to a specific error type.
    pub fn downcast_ref<T: ProbeError>(&self) -> Option<&T> {
        self.as_any().downcast_ref()
    }

    /// Attempts to downcast the error to a specific error type.
    pub fn downcast_mut<T: ProbeError>(&mut self) -> Option<&mut T> {
        let any: &mut dyn std::any::Any = self.0.as_mut();
        any.downcast_mut()
    }
}

impl<T> From<T> for BoxedProbeError
where
    T: ProbeError,
{
    fn from(e: T) -> Self {
        BoxedProbeError(Box::new(e))
    }
}

/// This error occurs whenever the debug probe logic encounters an error while operating the relevant debug probe.
#[derive(thiserror::Error, Debug, docsplay::Display)]
pub enum DebugProbeError {
    /// USB Communication Error
    Usb(#[source] std::io::Error),

    /// An error which is specific to the debug probe in use occurred.
    ProbeSpecific(#[source] BoxedProbeError),

    /// The debug probe could not be created.
    ProbeCouldNotBeCreated(#[from] ProbeCreationError),

    /// The probe does not support the {0} protocol.
    UnsupportedProtocol(WireProtocol),

    /// The selected probe does not support the '{interface_name}' interface.
    ///
    /// This happens if a probe does not support certain functionality, such as:
    /// - ARM debugging
    /// - RISC-V debugging
    /// - SWO
    #[ignore_extra_doc_attributes]
    InterfaceNotAvailable {
        /// The name of the unsupported interface.
        interface_name: &'static str,
    },

    /// The probe does not support the requested speed setting ({0} kHz).
    UnsupportedSpeed(u32),

    /// You need to be attached to the target to perform this action.
    ///
    /// The debug probe did not yet perform the init sequence.
    /// Try calling [`DebugProbe::attach`] before trying again.
    #[ignore_extra_doc_attributes]
    NotAttached,

    /// You need to be detached from the target to perform this action.
    ///
    /// The debug probe already performed the init sequence.
    /// Try running the failing command before [`DebugProbe::attach`].
    #[ignore_extra_doc_attributes]
    Attached,

    /// Failed to find or attach to the target. Please check the wiring before retrying.
    TargetNotFound,

    /// The reset line of the probe cannot be used: `reset_line_connected` is false for this probe.
    ResetLineNotConnected,

    /// The '{function_name}' functionality is not implemented yet.
    ///
    /// The variant of the function you called is not yet implemented.
    /// This can happen if some debug probe has some unimplemented functionality for a specific protocol or architecture.
    #[ignore_extra_doc_attributes]
    NotImplemented {
        /// The name of the unsupported functionality.
        function_name: &'static str,
    },

    /// The '{command_name}' functionality is not supported by the selected probe.
    /// This can happen when a probe does not allow for setting speed manually for example.
    CommandNotSupportedByProbe {
        /// The name of the unsupported command.
        command_name: &'static str,
    },

    /// An error occurred handling the JTAG scan chain.
    JtagScanChain(#[from] ScanChainError),

    /// An SWD transfer received an error response from the target.
    SwdTransfer(#[from] swd::SwdTransferError),

    /// Some other error occurred
    #[display("{0}")]
    Other(String),

    /// A timeout occurred during probe operation.
    Timeout,
}

impl<T: ProbeError> From<T> for DebugProbeError {
    fn from(e: T) -> Self {
        Self::ProbeSpecific(BoxedProbeError::from(e))
    }
}

/// An error during probe creation occurred.
/// This is almost always a sign of a bad USB setup.
/// Check UDEV rules if you are on Linux and try installing Zadig
/// (This will disable vendor specific drivers for your probe!) if you are on Windows.
#[derive(thiserror::Error, Debug, docsplay::Display)]
pub enum ProbeCreationError {
    /// The selected debug probe was not found.
    /// This can be due to permissions.
    NotFound,

    /// The selected USB device could not be opened.
    CouldNotOpen,

    /// An HID API occurred.
    #[cfg(feature = "cmsisdap_v1")]
    HidApi(#[from] hidapi::HidError),

    /// A USB error occurred.
    Usb(#[source] std::io::Error),

    /// An error specific with the selected probe occurred.
    ProbeSpecific(#[source] BoxedProbeError),

    /// Something else happened.
    #[display("{0}")]
    Other(&'static str),
}

impl<T: ProbeError> From<T> for ProbeCreationError {
    fn from(e: T) -> Self {
        Self::ProbeSpecific(BoxedProbeError::from(e))
    }
}

/// The `reset_line_connected` setting of a probe.
///
/// A probe driver keeps one, and checks it before it asserts the reset line. Release and read
/// of the reset line stay possible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetLine {
    connected: bool,
}

impl Default for ResetLine {
    fn default() -> Self {
        Self { connected: true }
    }
}

impl ResetLine {
    /// Sets whether the reset line is connected to the target.
    pub fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
    }

    /// Fails if the reset line is not connected.
    pub fn check_assert(&self) -> Result<(), DebugProbeError> {
        if self.connected {
            Ok(())
        } else {
            Err(DebugProbeError::ResetLineNotConnected)
        }
    }

    /// Fails if the reset line is not connected and the pins drive nRESET low.
    pub fn check_pins(&self, out: swd::Pins, select: swd::Pins) -> Result<(), DebugProbeError> {
        if select.nreset() && !out.nreset() {
            self.check_assert()
        } else {
            Ok(())
        }
    }
}

/// The Probe struct is a generic wrapper over the different
/// probes supported.
///
/// # Examples
///
/// ## Open the first probe found
///
/// The `list_all` and `from_probe_info` functions can be used
/// to create a new `Probe`:
///
/// ```no_run
/// use probe_rs::probe::{Probe, list::Lister};
///
/// let lister = Lister::new();
///
/// let probe_list = lister.list_all();
/// let probe = probe_list[0].open();
/// ```
#[derive(Debug)]
pub struct Probe {
    inner: Box<dyn DebugProbe>,
    attached: bool,
}

impl Probe {
    /// Create a new probe from a more specific probe driver.
    pub fn new(probe: impl DebugProbe + 'static) -> Self {
        Self::from_specific_probe(Box::new(probe))
    }

    pub(crate) fn from_attached_probe(probe: Box<dyn DebugProbe>) -> Self {
        Self {
            inner: probe,
            attached: true,
        }
    }

    /// Same as [`Probe::new`] but without automatic boxing in case you already have a box.
    pub fn from_specific_probe(probe: Box<dyn DebugProbe>) -> Self {
        Probe {
            inner: probe,
            attached: false,
        }
    }

    /// Sets whether the reset line of the probe is connected to the target. If it is not,
    /// all operations that assert the reset line fail. See
    /// [`DebugProbe::set_reset_line_connected`].
    pub fn set_reset_line_connected(&mut self, connected: bool) {
        self.inner.set_reset_line_connected(connected);
    }

    /// Get the human readable name for the probe.
    pub fn get_name(&self) -> String {
        self.inner.get_name().to_string()
    }

    /// Attach to the chip.
    ///
    /// This runs all the necessary protocol init routines.
    ///
    /// The target is loaded from the builtin list of targets.
    /// If this doesn't work, you might want to try [`Probe::attach_under_reset`].
    pub fn attach(
        self,
        target: impl Into<TargetSelector>,
        permissions: Permissions,
    ) -> Result<Session, Error> {
        let registry = Registry::from_builtin_families();
        self.attach_with_registry(target, permissions, &registry)
    }

    /// Attach to the chip.
    ///
    /// This runs all the necessary protocol init routines.
    ///
    /// The target is loaded from a custom registry.
    /// If this doesn't work, you might want to try [`Probe::attach_under_reset`].
    pub fn attach_with_registry(
        self,
        target: impl Into<TargetSelector>,
        permissions: Permissions,
        registry: &Registry,
    ) -> Result<Session, Error> {
        Session::new(
            self,
            target.into(),
            AttachMethod::Normal,
            permissions,
            registry,
        )
    }

    /// Attach to a target without knowing what target you have at hand.
    /// This can be used for automatic device discovery or performing operations on an unspecified target.
    pub fn attach_to_unspecified(&mut self) -> Result<(), Error> {
        self.inner.attach()?;
        self.attached = true;

        // A debug port with SWJ pin switching that an earlier session left in SWD mode keeps
        // its JTAG TAPs off TDO, so the scan below would find an empty chain. The switch
        // sequence never enters a Capture or Update state, so JTAG-only TAPs ignore it.
        if self.protocol().is_some_and(WireProtocol::is_jtag)
            && self.inner.try_as_jtag_chain_access_mut().is_some()
            && let Err(error) = self.with_debug_port_wire(switch_swd_to_jtag)
        {
            tracing::debug!("Unable to send the SWD to JTAG switch sequence: {error}");
        }

        // A JTAG consumer needs the padding parameters of a TAP. Select the first one, so that a
        // caller that does not know the chain can access the target. A chain that is not visible
        // yet is not an error here: a debug sequence may route the TAP later.
        if self.protocol().is_some_and(WireProtocol::is_jtag)
            && let Some(mut chain) = self.try_as_jtag_chain()
            && let Err(error) = chain.select(0)
        {
            tracing::debug!("Unable to select JTAG TAP 0: {error}");
        }

        Ok(())
    }

    /// Run a debug-port wire operation before the ARM interface is created.
    pub fn with_debug_port_wire<R>(
        &mut self,
        f: impl FnOnce(&mut dyn DebugPortWire) -> Result<R, ArmError>,
    ) -> Result<R, ArmError> {
        probe_debug_port_wire(self.inner.as_mut(), f)
    }

    /// A combination of [`Probe::attach_to_unspecified`] and [`Probe::attach_under_reset`].
    pub fn attach_to_unspecified_under_reset(&mut self) -> Result<(), Error> {
        let assertion = self.assert_reset(&DefaultArmSequence(()))?;
        let mut probe = HeldReset::new(self, Some(assertion));
        probe.attach_to_unspecified()?;
        // Attached: nRESET stays asserted for the caller to release.
        probe.into_inner();
        Ok(())
    }

    /// Asserts nRESET: with `sequence`'s hardware reset where the probe drives the debug port's
    /// pins, with the probe's own reset command where it doesn't.
    pub(crate) fn assert_reset(
        &mut self,
        sequence: &dyn ArmDebugSequence,
    ) -> Result<ResetAssertion, Error> {
        if self.try_as_swd_probe_mut().is_some() || self.try_as_jtag_chain_access_mut().is_some() {
            self.with_debug_port_wire(|wire| sequence.reset_hardware_assert(wire))?;
            Ok(ResetAssertion::Pins)
        } else {
            tracing::info!(
                "Custom reset sequences are not supported on {}.",
                self.get_name()
            );
            tracing::info!("Falling back to standard probe reset.");
            self.target_reset_assert()?;
            Ok(ResetAssertion::Command)
        }
    }

    /// Attach to the chip under hard-reset.
    ///
    /// This asserts the reset pin via the probe, plays the protocol init routines and deasserts the pin.
    /// This is necessary if the chip is not responding to the SWD reset sequence.
    /// For example this can happen if the chip has the SWDIO pin remapped.
    ///
    /// The target is loaded from the builtin list of targets.
    pub fn attach_under_reset(
        self,
        target: impl Into<TargetSelector>,
        permissions: Permissions,
    ) -> Result<Session, Error> {
        let registry = Registry::from_builtin_families();
        self.attach_under_reset_with_registry(target, permissions, &registry)
    }

    /// Attach to the chip under hard-reset.
    ///
    /// This asserts the reset pin via the probe, plays the protocol init routines and deasserts the pin.
    /// This is necessary if the chip is not responding to the SWD reset sequence.
    /// For example this can happen if the chip has the SWDIO pin remapped.
    ///
    /// The target is loaded from a custom registry.
    pub fn attach_under_reset_with_registry(
        self,
        target: impl Into<TargetSelector>,
        permissions: Permissions,
        registry: &Registry,
    ) -> Result<Session, Error> {
        // The session will de-assert reset after connecting to the debug interface.
        Session::new(
            self,
            target.into(),
            AttachMethod::UnderReset,
            permissions,
            registry,
        )
        .map_err(|e| match e {
            Error::Arm(ArmError::Timeout)
            | Error::Riscv(RiscvError::Timeout)
            | Error::Xtensa(XtensaError::Timeout) => Error::Other(
                "Timeout while attaching to target under reset. \
                    This can happen if the target is not responding to the reset sequence. \
                    Ensure the chip's reset pin is connected, or try attaching without reset \
                    (`connectUnderReset = false` for DAP Clients, or remove `connect-under-reset` \
                        option from CLI options.)."
                    .to_string(),
            ),
            e => e,
        })
    }

    /// Selects the transport protocol to be used by the debug probe.
    pub fn select_protocol(&mut self, protocol: WireProtocol) -> Result<(), DebugProbeError> {
        if !self.attached {
            self.inner.select_protocol(protocol)
        } else {
            Err(DebugProbeError::Attached)
        }
    }

    /// Get the currently selected protocol
    ///
    /// Depending on the probe, this might not be available.
    pub fn protocol(&self) -> Option<WireProtocol> {
        self.inner.active_protocol()
    }

    /// Leave debug mode
    pub fn detach(&mut self) -> Result<(), crate::Error> {
        self.attached = false;
        self.inner.detach()?;
        Ok(())
    }

    /// Resets the target device.
    pub fn target_reset(&mut self) -> Result<(), DebugProbeError> {
        self.inner.target_reset()
    }

    /// Asserts the reset of the target.
    /// This is always the hard reset which means the reset wire has to be connected to work.
    ///
    /// This is not supported on all probes.
    pub fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
        tracing::debug!("Asserting target reset");
        self.inner.target_reset_assert()
    }

    /// Deasserts the reset of the target.
    /// This is always the hard reset which means the reset wire has to be connected to work.
    ///
    /// This is not supported on all probes.
    pub fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
        tracing::debug!("Deasserting target reset");
        self.inner.target_reset_deassert()
    }

    /// Configure protocol speed to use in kHz
    pub fn set_speed(&mut self, speed_khz: u32) -> Result<u32, DebugProbeError> {
        if !self.attached {
            self.inner.set_speed(speed_khz)
        } else {
            Err(DebugProbeError::Attached)
        }
    }

    /// Get the currently used maximum speed for the debug protocol in kHz.
    ///
    /// Not all probes report which speed is used, meaning this value is not
    /// always the actual speed used. However, the speed should not be any
    /// higher than this value.
    pub fn speed_khz(&self) -> u32 {
        self.inner.speed_khz()
    }

    /// Check if the probe has an interface to
    /// debug Xtensa chips.
    pub fn has_xtensa_interface(&self) -> bool {
        self.inner.has_xtensa_interface()
    }

    /// Try to get a [`XtensaCommunicationInterface`], which can
    /// can be used to communicate with chips using the Xtensa
    /// architecture.
    ///
    /// The user is responsible for creating and managing the [`XtensaDebugInterfaceState`] state
    /// object.
    ///
    /// If an error occurs while trying to connect, the probe is returned.
    pub fn try_get_xtensa_interface<'probe>(
        &'probe mut self,
        state: &'probe mut XtensaDebugInterfaceState,
    ) -> Result<XtensaCommunicationInterface<'probe>, XtensaError> {
        if !self.attached {
            Err(DebugProbeError::NotAttached.into())
        } else {
            Ok(self.inner.try_get_xtensa_interface(state)?)
        }
    }

    /// Checks if the probe supports connecting to chips
    /// using the Arm Debug Interface.
    pub fn has_arm_debug_interface(&self) -> bool {
        self.inner.has_arm_interface()
    }

    /// Try to get a trait object implementing [`ArmDebugInterface`], which can
    /// can be used to communicate with chips using the ARM debug interface.
    ///
    /// If an error occurs while trying to connect, the probe is returned.
    pub fn try_into_arm_debug_interface<'probe>(
        self,
        sequence: Arc<dyn ArmDebugSequence>,
    ) -> Result<Box<dyn ArmDebugInterface + 'probe>, (Self, ArmError)> {
        if !self.attached {
            return Err((self, DebugProbeError::NotAttached.into()));
        }

        let interface = match self.inner.try_get_arm_debug_interface(sequence.clone()) {
            Ok(interface) => interface,
            Err((probe, err)) => match probe.try_as_swd_probe() {
                Ok(swd_probe) => {
                    let settings = swd_probe.swd_settings();
                    // A probe that answers WAIT itself paces the transfers, the
                    // others need overrun detection for stable communication.
                    let use_overrun_detect = !swd_probe.handles_wait();
                    ArmCommunicationInterface::create_swd(
                        swd_probe,
                        settings,
                        sequence,
                        use_overrun_detect,
                    )
                }
                Err(probe) => return Err((Probe::from_attached_probe(probe), err)),
            },
        };
        Ok(interface)
    }

    /// Check if the probe has an interface to debug RISC-V chips.
    pub fn has_riscv_interface(&self) -> bool {
        self.inner.has_riscv_interface()
    }

    /// Try to get a [`RiscvInterfaceBuilder`] object, which can be used to set up a communication
    /// interface with chips using the RISC-V architecture.
    ///
    /// The returned object can be used to create the interface state, which is required to
    /// attach to the RISC-V target. The user is responsible for managing this state object.
    ///
    /// If an error occurs while trying to connect, the probe is returned.
    pub fn try_get_riscv_interface_builder<'probe>(
        &'probe mut self,
    ) -> Result<Box<dyn RiscvInterfaceBuilder<'probe> + 'probe>, RiscvError> {
        if !self.attached {
            Err(DebugProbeError::NotAttached.into())
        } else {
            self.inner.try_get_riscv_interface_builder()
        }
    }

    /// Returns a [`JtagChain`] from the debug probe, if implemented.
    pub fn try_as_jtag_chain(&mut self) -> Option<JtagChain<'_>> {
        self.inner.try_as_jtag_chain()
    }

    pub(crate) fn try_as_swd_probe_mut(&mut self) -> Option<&mut dyn SwdProbe> {
        self.inner.try_as_swd_probe_mut()
    }

    pub(crate) fn try_as_jtag_chain_access_mut(&mut self) -> Option<&mut dyn JtagChainAccess> {
        self.inner.try_as_jtag_chain_access_mut()
    }

    /// Gets a SWO interface from the debug probe.
    ///
    /// This does not work on all probes.
    pub fn get_swo_interface(&self) -> Option<&dyn SwoAccess> {
        self.inner.get_swo_interface()
    }

    /// Gets a mutable SWO interface from the debug probe.
    ///
    /// This does not work on all probes.
    pub fn get_swo_interface_mut(&mut self) -> Option<&mut dyn SwoAccess> {
        self.inner.get_swo_interface_mut()
    }

    /// Takes the serial port to the target, if the probe has one.
    ///
    /// Call this before attach. The port is not open yet.
    pub fn target_serial(&mut self) -> Option<Box<dyn TargetSerial>> {
        self.inner.target_serial()
    }

    /// Try reading the target voltage of via the connected voltage pin.
    ///
    /// This does not work on all probes.
    pub fn get_target_voltage(&mut self) -> Result<Option<f32>, DebugProbeError> {
        self.inner.get_target_voltage()
    }

    /// Returns the probe driver. Downcast it through [`Any`] to use a specific driver's own API.
    pub fn driver_mut(&mut self) -> &mut dyn DebugProbe {
        self.inner.as_mut()
    }
}

/// An abstraction over a probe driver type.
///
/// This trait has to be implemented by ever debug probe driver.
///
/// The `std::fmt::Display` implementation will be used to display the probe in the list of available probes,
/// and should return a human-readable name for the probe type.
pub trait ProbeFactory: std::any::Any + std::fmt::Display + std::fmt::Debug + Sync {
    /// Creates a new boxed [`DebugProbe`] from a given [`DebugProbeSelector`].
    /// This will be called for all available debug drivers when discovering probes.
    /// When opening, it will open the first probe which succeeds during this call.
    fn open(&self, selector: &DebugProbeSelector) -> Result<Box<dyn DebugProbe>, DebugProbeError>;

    /// Returns a list of all available debug probes of the current type, each annotated with
    /// whether the current process can access it.
    fn list_probes(&self) -> Vec<list::ProbeListItem>;

    /// Returns a list of probes that match the optional selector.
    ///
    /// If the selector is `None`, all available probes are returned.
    fn list_probes_filtered(
        &self,
        selector: Option<&DebugProbeSelector>,
    ) -> Vec<list::ProbeListItem> {
        // The default implementation falls back to listing all probes so that drivers don't need
        // to deal with the common filtering logic.
        self.list_probes()
            .into_iter()
            .filter(|probe| {
                selector
                    .as_ref()
                    .is_none_or(|s| s.matches_probe(&probe.info))
            })
            .collect()
    }

    /// Returns the one spelling that stands for all spellings of `selector`, for example with the
    /// default port of a TCP address. Returns `None` if the selector is for another driver, or if
    /// it has only one spelling.
    ///
    /// The result leaves out the parts that a USB `selector` leaves out. The other parts are as the
    /// driver lists them.
    ///
    /// probe-rs compares selectors with this spelling, but opens a probe with the original one.
    /// This does not access the probe or the network.
    fn normalize_selector(&self, _selector: &DebugProbeSelector) -> Option<DebugProbeSelector> {
        None
    }
}

/// An abstraction over a general debug probe.
///
/// This trait has to be implemented by ever debug probe driver.
pub trait DebugProbe: Any + Send + fmt::Debug {
    /// Get human readable name for the probe.
    fn get_name(&self) -> &str;

    /// Get the currently used maximum speed for the debug protocol in kHz.
    ///
    /// Not all probes report which speed is used, meaning this value is not
    /// always the actual speed used. However, the speed should not be any
    /// higher than this value.
    fn speed_khz(&self) -> u32;

    /// Set the speed in kHz used for communication with the target device.
    ///
    /// The desired speed might not be supported by the probe. If the desired
    /// speed is not directly supported, a lower speed will be selected if possible.
    ///
    /// If possible, the actual speed used is returned by the function. Some probes
    /// cannot report this, so the value may be inaccurate.
    ///
    /// If the requested speed is not supported,
    /// `DebugProbeError::UnsupportedSpeed` will be returned.
    ///
    fn set_speed(&mut self, speed_khz: u32) -> Result<u32, DebugProbeError>;

    /// Attach to the chip.
    ///
    /// This should run all the necessary protocol init routines.
    fn attach(&mut self) -> Result<(), DebugProbeError>;

    /// Detach from the chip.
    ///
    /// This should run all the necessary protocol deinit routines.
    ///
    /// If the probe uses batched commands, this will also cause all
    /// remaining commands to be executed. If an error occurs during
    /// this execution, the probe might remain in the attached state.
    fn detach(&mut self) -> Result<(), crate::Error>;

    /// This should hard reset the target device.
    ///
    /// By default, this asserts the reset pin for 100 ms. Override it if the probe has its own
    /// reset command.
    fn target_reset(&mut self) -> Result<(), DebugProbeError> {
        self.target_reset_assert()?;
        std::thread::sleep(Duration::from_millis(100));
        self.target_reset_deassert()
    }

    /// This should assert the reset pin of the target via debug probe.
    fn target_reset_assert(&mut self) -> Result<(), DebugProbeError>;

    /// This should deassert the reset pin of the target via debug probe.
    fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError>;

    /// Tells the probe that its reset line is connected to the target, or not.
    ///
    /// If `connected` is false, the probe must not assert its reset line:
    /// [`DebugProbe::target_reset`], [`DebugProbe::target_reset_assert`] and pin operations that
    /// drive nRESET low fail with [`DebugProbeError::ResetLineNotConnected`]. Use [`ResetLine`]
    /// for these checks. A probe that does not use its reset line by default can use it after
    /// this is called with `true`.
    fn set_reset_line_connected(&mut self, connected: bool);

    /// Selects the transport protocol to be used by the debug probe.
    fn select_protocol(&mut self, protocol: WireProtocol) -> Result<(), DebugProbeError>;

    /// Get the transport protocol currently in active use by the debug probe.
    fn active_protocol(&self) -> Option<WireProtocol>;

    /// Check if the probe offers an interface to debug ARM chips.
    fn has_arm_interface(&self) -> bool {
        false
    }

    /// Returns a [`JtagChain`] from the debug probe, if implemented.
    fn try_as_jtag_chain(&mut self) -> Option<JtagChain<'_>> {
        None
    }

    /// Get the dedicated interface to debug ARM chips. To check that the
    /// probe actually supports this, call [DebugProbe::has_arm_interface] first.
    fn try_get_arm_debug_interface<'probe>(
        self: Box<Self>,
        _sequence: Arc<dyn ArmDebugSequence>,
    ) -> Result<Box<dyn ArmDebugInterface + 'probe>, (Box<dyn DebugProbe>, ArmError)> {
        Err((
            self.into_probe(),
            DebugProbeError::InterfaceNotAvailable {
                interface_name: "ARM",
            }
            .into(),
        ))
    }

    /// Try to get a [`RiscvInterfaceBuilder`] object, which can be used to set up a communication
    /// interface with chips using the RISC-V architecture.
    ///
    /// Ensure that the probe actually supports this by calling
    /// [DebugProbe::has_riscv_interface] first.
    fn try_get_riscv_interface_builder<'probe>(
        &'probe mut self,
    ) -> Result<Box<dyn RiscvInterfaceBuilder<'probe> + 'probe>, RiscvError> {
        Err(DebugProbeError::InterfaceNotAvailable {
            interface_name: "RISC-V",
        }
        .into())
    }

    /// Check if the probe offers an interface to debug RISC-V chips.
    fn has_riscv_interface(&self) -> bool {
        false
    }

    /// Get the dedicated interface to debug Xtensa chips. Ensure that the
    /// probe actually supports this by calling [DebugProbe::has_xtensa_interface] first.
    fn try_get_xtensa_interface<'probe>(
        &'probe mut self,
        _state: &'probe mut XtensaDebugInterfaceState,
    ) -> Result<XtensaCommunicationInterface<'probe>, XtensaError> {
        Err(DebugProbeError::InterfaceNotAvailable {
            interface_name: "Xtensa",
        }
        .into())
    }

    /// Check if the probe offers an interface to debug Xtensa chips.
    fn has_xtensa_interface(&self) -> bool {
        false
    }

    /// Get a SWO interface from the debug probe.
    ///
    /// This is not available on all debug probes.
    fn get_swo_interface(&self) -> Option<&dyn SwoAccess> {
        None
    }

    /// Get a mutable SWO interface from the debug probe.
    ///
    /// This is not available on all debug probes.
    fn get_swo_interface_mut(&mut self) -> Option<&mut dyn SwoAccess> {
        None
    }

    /// Creates a handle to the serial port to the target, if the probe has one.
    ///
    /// The handle is not open, and it does not depend on the probe.
    fn target_serial(&mut self) -> Option<Box<dyn TargetSerial>> {
        None
    }

    /// Boxes itself.
    fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe>;

    /// Inform the probe of the [`CoreStatus`] of the chip attached to the probe.
    fn core_status_notification(&mut self, _state: CoreStatus) -> Result<(), DebugProbeError> {
        Ok(())
    }

    /// Convert this probe into a layer-0 SWD probe, if it implements [`SwdProbe`].
    ///
    /// A probe in JTAG mode refuses, so that the caller uses the JTAG transport.
    fn try_as_swd_probe(self: Box<Self>) -> Result<Box<dyn SwdProbe>, Box<dyn DebugProbe>> {
        Err(self.into_probe())
    }

    /// Borrow this probe as a layer-0 SWD probe, if it implements [`SwdProbe`].
    ///
    /// A probe in JTAG mode may return itself, to run SWJ sequences and pin operations on the
    /// JTAG pins.
    fn try_as_swd_probe_mut(&mut self) -> Option<&mut dyn SwdProbe> {
        None
    }

    /// Borrow this probe as a layer-0 JTAG chain driver, if it implements [`JtagChainAccess`].
    fn try_as_jtag_chain_access_mut(&mut self) -> Option<&mut dyn JtagChainAccess> {
        None
    }

    /// Reads the target voltage in Volts, if possible. Returns `Ok(None)`
    /// if the probe doesn’t support reading the target voltage.
    fn get_target_voltage(&mut self) -> Result<Option<f32>, DebugProbeError> {
        Ok(None)
    }
}

impl PartialEq for dyn ProbeFactory {
    fn eq(&self, other: &Self) -> bool {
        // Consider ProbeFactory objects equal when their types and data pointers are equal.
        // Pointer equality is insufficient, because ZST objects may have the same dangling pointer
        // as their address.
        self.type_id() == other.type_id()
            && std::ptr::eq(
                self as *const _ as *const (),
                other as *const _ as *const (),
            )
    }
}

/// Gathers some information about a debug probe which was found during a scan.
#[derive(Debug, Clone, PartialEq)]
pub struct DebugProbeInfo {
    /// The name of the debug probe.
    pub identifier: String,
    /// How the probe is reached.
    pub transport: ProbeTransport,

    /// A reference to the [`ProbeFactory`] that created this info object.
    probe_factory: &'static dyn ProbeFactory,
}

/// How a debug probe is reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeTransport {
    /// A USB probe.
    Usb(UsbProbeInfo),
    /// A probe reached over TCP.
    Tcp(TcpAddress),
    /// A probe reached over a Unix socket.
    Unix(UnixAddress),
    /// A device of the host that is not a USB probe.
    Device(DeviceAddress),
}

/// A USB debug probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbProbeInfo {
    /// The USB vendor ID of the debug probe.
    pub vendor_id: u16,
    /// The USB product ID of the debug probe.
    pub product_id: u16,
    /// The serial number of the debug probe.
    pub serial_number: Option<String>,
    /// The interface index of the debug probe
    pub interface: Option<u8>,

    /// This is a composite HID device.
    pub is_hid_interface: bool,

    /// The USB port that the probe is plugged into, if known.
    ///
    /// Tells identical probes (same VID/PID, no serial number) apart. It is not part of the
    /// string form of a [`DebugProbeSelector`].
    pub usb_location: Option<UsbLocation>,

    /// The interface that connects to the target, if the probe can connect to other targets
    /// through other interfaces. `None` if all interfaces of the probe share one target.
    pub target_interface: Option<u8>,
}

impl std::fmt::Display for ProbeTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            ProbeTransport::Usb(usb) => {
                write!(f, "{:04x}:{:04x}", usb.vendor_id, usb.product_id)?;
                if let Some(interface) = usb.interface {
                    write!(f, "-{interface}")?;
                }
                write!(f, ":{}", usb.serial_number.as_deref().unwrap_or(""))
            }
            ProbeTransport::Tcp(address) => address.fmt(f),
            ProbeTransport::Unix(address) => address.fmt(f),
            ProbeTransport::Device(address) => address.fmt(f),
        }
    }
}

impl std::fmt::Display for DebugProbeInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{} -- {} ({})",
            self.identifier, self.transport, self.probe_factory
        )
    }
}

impl DebugProbeInfo {
    /// Creates a new info struct that uniquely identifies a USB probe.
    pub fn new<S: Into<String>>(
        identifier: S,
        vendor_id: u16,
        product_id: u16,
        serial_number: Option<String>,
        probe_factory: &'static dyn ProbeFactory,
        interface: Option<u8>,
        is_hid_interface: bool,
    ) -> Self {
        let transport = ProbeTransport::Usb(UsbProbeInfo {
            vendor_id,
            product_id,
            serial_number,
            interface,
            is_hid_interface,
            usb_location: None,
            target_interface: None,
        });
        Self::with_transport(identifier, transport, probe_factory)
    }

    /// Creates a new info struct for the probe that `transport` reaches.
    pub fn with_transport(
        identifier: impl Into<String>,
        transport: ProbeTransport,
        probe_factory: &'static dyn ProbeFactory,
    ) -> Self {
        Self {
            identifier: identifier.into(),
            transport,
            probe_factory,
        }
    }

    /// Sets the USB port that the probe is plugged into, if known. Has no effect on a probe that is
    /// not a USB probe.
    pub fn with_usb_location(mut self, location: Option<UsbLocation>) -> Self {
        if let ProbeTransport::Usb(usb) = &mut self.transport {
            usb.usb_location = location;
        }
        self
    }

    /// Open the probe described by this `DebugProbeInfo`.
    pub fn open(&self) -> Result<Probe, DebugProbeError> {
        let selector = DebugProbeSelector::from(self);
        self.probe_factory
            .open(&selector)
            .map(Probe::from_specific_probe)
    }

    /// Returns the selector of the target that this probe reaches. Listed probes that reach the same
    /// target have the same one, for example when two drivers can open the probe.
    ///
    /// Identical probes without a serial number and a known USB port also have the same one.
    pub fn target_selector(&self) -> DebugProbeSelector {
        let mut selector = DebugProbeSelector::from(self).normalized();
        if let DebugProbeSelector::Usb(selector) = &mut selector
            && let ProbeTransport::Usb(probe) = &self.transport
        {
            selector.interface = probe.target_interface;
            // The port is enough, and a listing cannot always read the serial number.
            if selector.usb_location.is_some() {
                selector.serial_number = None;
            }
        }
        selector
    }

    /// Returns whether this info was returned by a particular probe factory.
    pub fn is_probe_type<F: ProbeFactory>(&self) -> bool {
        self.probe_factory.type_id() == std::any::TypeId::of::<F>()
    }

    /// Returns a human-readable string describing the probe type.
    ///
    /// The exact contents of the string are unstable, this is intended for human consumption only.
    pub fn probe_type(&self) -> String {
        self.probe_factory.to_string()
    }
}

/// Data for a JTAG register write
#[derive(Debug, Clone)]
pub struct JtagWriteData {
    /// The IR register to write to.
    pub address: u32,

    /// The data to be written to DR.
    pub data: BitSequence,

    /// TCK cycles in Run-Test/Idle after the DR exchange.
    pub idle_cycles: u32,
}

/// Data for a DR shift - no transform, just the payload.
#[derive(Debug, Clone)]
pub struct ShiftDrData {
    /// The data to be written to DR.
    pub data: BitSequence,

    /// TCK cycles in Run-Test/Idle after the DR exchange.
    pub idle_cycles: u32,
}

/// A typed JTAG register write command with compile-time error type.
#[derive(Debug, Clone)]
pub struct JtagWriteCommand<E> {
    /// The inner data for the write command.
    pub data: JtagWriteData,

    /// A function to transform the raw response into a [`CommandResult`]
    pub transform: fn(&JtagWriteData, &BitSlice) -> Result<CommandResult, E>,
}

impl<E: std::error::Error + Send + Sync + 'static> From<JtagWriteCommand<E>> for JtagCommand {
    fn from(value: JtagWriteCommand<E>) -> Self {
        let typed_transform = value.transform;

        let erased_command = ErasedCommand {
            inner: value.data,
            transform: Box::new(move |data, bits| {
                (typed_transform)(data, bits)
                    .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
            }),
        };

        JtagCommand::WriteRegister(erased_command)
    }
}

/// A DR shift command
#[derive(Debug, Clone)]
pub struct ShiftDrCommand<E> {
    /// The inner data for the shift command.
    pub inner: ShiftDrData,

    /// A function to transform the raw response into a [`CommandResult`]
    pub transform: fn(&ShiftDrData, &BitSlice) -> Result<CommandResult, E>,
}

impl<E: std::error::Error + Send + Sync + 'static> From<ShiftDrCommand<E>> for JtagCommand {
    fn from(value: ShiftDrCommand<E>) -> Self {
        let typed_transform = value.transform;

        let erased_command = ErasedCommand {
            inner: value.inner,
            transform: Box::new(move |data, bits| {
                (typed_transform)(data, bits)
                    .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
            }),
        };

        JtagCommand::ShiftDr(erased_command)
    }
}

/// Type alias for the erased transform function used in batched JTAG commands.
pub type ErasedTransformFn<T> = Box<
    dyn Fn(&T, &BitSlice) -> Result<CommandResult, Box<dyn std::error::Error + Send + Sync>>
        + Send
        + Sync,
>;

/// An erased JTAG register write command.
pub struct ErasedCommand<T> {
    /// The inner data for the write command.
    pub inner: T,

    /// A function to transform the raw response into a [`CommandResult`]
    pub transform: ErasedTransformFn<T>,
}

impl<T: std::fmt::Debug> std::fmt::Debug for ErasedCommand<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ErasedCommand")
            .field("inner", &self.inner)
            .field("transform", &"<fn>")
            .finish()
    }
}

/// A low-level JTAG command (uses type-erased commands internally).
#[derive(Debug)]
pub enum JtagCommand {
    /// Write a register.
    WriteRegister(ErasedCommand<JtagWriteData>),
    /// Shift a value into the DR register.
    ShiftDr(ErasedCommand<ShiftDrData>),
}

impl From<ErasedCommand<JtagWriteData>> for JtagCommand {
    fn from(cmd: ErasedCommand<JtagWriteData>) -> Self {
        JtagCommand::WriteRegister(cmd)
    }
}

impl From<ErasedCommand<ShiftDrData>> for JtagCommand {
    fn from(cmd: ErasedCommand<ShiftDrData>) -> Self {
        JtagCommand::ShiftDr(cmd)
    }
}

/// Results generated by `JtagCommand`s
#[derive(Debug, Clone)]
pub enum CommandResult {
    /// No result
    None,

    /// A single byte
    U8(u8),

    /// A single 16-bit word
    U16(u16),

    /// A single 32-bit word
    U32(u32),

    /// Multiple bytes
    VecU8(Vec<u8>),
}

impl CommandResult {
    /// Returns the result as a `u32` if possible.
    ///
    /// # Panics
    ///
    /// Panics if the result is not a `u32`.
    pub fn into_u32(self) -> u32 {
        match self {
            CommandResult::U32(val) => val,
            _ => panic!("CommandResult is not a u32"),
        }
    }

    /// Returns the result as a `u8` if possible.
    ///
    /// # Panics
    ///
    /// Panics if the result is not a `u8`.
    pub fn into_u8(self) -> u8 {
        match self {
            CommandResult::U8(val) => val,
            _ => panic!("CommandResult is not a u8"),
        }
    }
}

/// The method that should be used for attaching.
#[derive(PartialEq, Eq, Debug, Copy, Clone, Default, Serialize, Deserialize)]
pub enum AttachMethod {
    /// Attach normally with no special behavior.
    #[default]
    Normal,
    /// Attach to the target while it is in reset.
    ///
    /// This is required on targets that can remap SWD pins or disable the SWD interface in sleep.
    UnderReset,
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_is_probe_factory() {
        let probe_info = DebugProbeInfo::new(
            "Mock probe",
            0x12,
            0x23,
            Some("mock_serial".to_owned()),
            &ftdi::FtdiProbeFactory,
            None,
            false,
        );

        assert!(probe_info.is_probe_type::<ftdi::FtdiProbeFactory>());
        assert!(!probe_info.is_probe_type::<jlink::JLinkFactory>());
    }

    #[test]
    fn reset_line_blocks_only_asserts() {
        let mut nreset = swd::Pins(0);
        nreset.set_nreset(true);
        let low = swd::Pins(0);
        let mut line = ResetLine::default();
        line.check_assert().unwrap();
        line.check_pins(low, nreset).unwrap();

        line.set_connected(false);
        assert!(matches!(
            line.check_assert(),
            Err(DebugProbeError::ResetLineNotConnected)
        ));
        assert!(matches!(
            line.check_pins(low, nreset),
            Err(DebugProbeError::ResetLineNotConnected)
        ));
        // Release, and pins without nRESET, stay possible.
        line.check_pins(nreset, nreset).unwrap();
        line.check_pins(low, low).unwrap();
    }
}
