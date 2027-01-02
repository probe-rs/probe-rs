use std::fmt::Display;

use std::time::Duration;

use postcard_schema::Schema;
use serde::{Deserialize, Serialize};

use crate::file::ServerPath;
use crate::{Key, RpcResult, Session};

// Separate from DebugProbeInfo because we can't serialize a &dyn ProbeFactory
#[derive(Debug, Serialize, Deserialize, Clone, Schema, PartialEq)]
pub struct DebugProbeEntry {
    /// The name of the device in the configuration file of the server. `None` for a virtual device,
    /// which is the probe with default settings.
    pub name: Option<String>,
    /// The name of the debug probe.
    pub identifier: String,
    /// How the probe is reached.
    pub transport: ProbeTransport,

    pub probe_type: String,

    /// The probe was found but the current user cannot access its device
    /// (e.g. a missing udev rule on Linux).
    pub inaccessible: bool,
}

/// How a debug probe is reached. See `probe_rs::probe::ProbeTransport`.
#[derive(Debug, Serialize, Deserialize, Clone, Schema, PartialEq)]
pub enum ProbeTransport {
    /// A USB probe.
    Usb(UsbProbeEntry),
    /// A probe reached over TCP.
    Tcp(TcpAddress),
    /// A probe reached over a Unix socket.
    Unix(UnixAddress),
    /// A device of the host that is not a USB probe.
    Device(DeviceAddress),
}

/// A probe reached over TCP. See `probe_rs::probe::TcpAddress`.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Schema)]
pub struct TcpAddress {
    pub driver: String,
    pub address: String,
}

impl Display for TcpAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tcp://{}@{}", self.driver, self.address)
    }
}

/// A probe reached over a Unix socket. See `probe_rs::probe::UnixAddress`.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Schema)]
pub struct UnixAddress {
    pub driver: String,
    pub path: String,
}

impl Display for UnixAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unix://{}@{}", self.driver, self.path)
    }
}

/// A device of the host that is not a USB probe. See `probe_rs::probe::DeviceAddress`.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Schema)]
pub struct DeviceAddress {
    pub driver: String,
    pub address: String,
}

impl Display for DeviceAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "dev://{}@{}", self.driver, self.address)
    }
}

/// A USB debug probe. See `probe_rs::probe::UsbProbeInfo`.
#[derive(Debug, Serialize, Deserialize, Clone, Schema, PartialEq)]
pub struct UsbProbeEntry {
    /// The USB vendor ID of the debug probe.
    pub vendor_id: u16,
    /// The USB product ID of the debug probe.
    pub product_id: u16,
    /// The interface of the debug probe.
    pub interface: Option<u8>,
    /// The serial number of the debug probe.
    pub serial_number: String,

    /// The USB port, if known.
    /// See `probe_rs::probe::UsbProbeInfo::usb_location`.
    pub usb_location: Option<UsbLocation>,
}

/// A physical USB port of the server. See `probe_rs::probe::UsbLocation`.
#[derive(Debug, Serialize, Deserialize, Clone, Schema, PartialEq)]
pub struct UsbLocation {
    pub bus: String,
    pub ports: Vec<u8>,
}

/// As Linux names the port: `1-1.4.2` is port 2 of the hub on port 4 of the hub on port 1 of bus 1.
impl Display for UsbLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bus = match self.bus.trim_start_matches('0') {
            // macOS has a bus `00`.
            "" => "0",
            bus => bus,
        };
        write!(f, "{bus}-")?;
        for (i, port) in self.ports.iter().enumerate() {
            let separator = if i == 0 { "" } else { "." };
            write!(f, "{separator}{port}")?;
        }
        Ok(())
    }
}

impl Display for ProbeTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeTransport::Usb(usb) => {
                write!(f, "{:04x}:{:04x}", usb.vendor_id, usb.product_id)?;
                if let Some(interface) = usb.interface {
                    write!(f, "-{interface}")?;
                }
                write!(f, ":{}", usb.serial_number)
            }
            ProbeTransport::Tcp(address) => address.fmt(f),
            ProbeTransport::Unix(address) => address.fmt(f),
            ProbeTransport::Device(address) => address.fmt(f),
        }
    }
}

impl Display for DebugProbeEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} -- {} ({})",
            self.identifier, self.transport, self.probe_type
        )
    }
}

impl DebugProbeEntry {
    /// The name of the device. A virtual device has its exact selector as its name.
    pub fn device_name(&self) -> String {
        let name = self.name.clone();
        name.unwrap_or_else(|| self.transport.to_string())
    }

    /// Selects this entry and no other.
    pub fn query(&self) -> DeviceQuery {
        DeviceQuery {
            name: Some(self.device_name()),
            probe: Some(self.selector()),
        }
    }

    pub fn selector(&self) -> DebugProbeSelector {
        let this = self.clone();
        match this.transport {
            ProbeTransport::Usb(usb) => DebugProbeSelector::Usb(UsbSelector {
                vendor_id: usb.vendor_id,
                product_id: usb.product_id,
                serial_number: Some(usb.serial_number),
                interface: usb.interface,
                usb_location: usb.usb_location,
            }),
            ProbeTransport::Tcp(address) => DebugProbeSelector::Tcp(address),
            ProbeTransport::Unix(address) => DebugProbeSelector::Unix(address),
            ProbeTransport::Device(address) => DebugProbeSelector::Device(address),
        }
    }
}

/// The devices that the client may use.
#[derive(Debug, Default, Serialize, Deserialize, Clone, Schema, PartialEq)]
pub struct ProbeList {
    pub probes: Vec<DebugProbeEntry>,
    pub not_connected: Vec<MissingDevice>,
}

/// A device of the configuration file without a connected probe.
#[derive(Debug, Serialize, Deserialize, Clone, Schema, PartialEq)]
pub struct MissingDevice {
    pub name: String,
    /// The probe selector in the configuration file.
    pub selector: String,
}

pub type ListProbesResponse = RpcResult<ProbeList>;

/// Selects devices of the server. An empty query selects the devices of the configuration file, and
/// the probes without one.
#[derive(Debug, Default, Serialize, Deserialize, Clone, Schema)]
pub struct DeviceQuery {
    /// The name of a device of the server, or a probe selector.
    pub name: Option<String>,
    /// Limits the query to this probe.
    pub probe: Option<DebugProbeSelector>,
}

#[derive(Debug, Serialize, Deserialize, Schema)]
pub struct SelectProbeRequest {
    pub query: DeviceQuery,
}

#[derive(Debug, Serialize, Deserialize, Schema)]
pub enum SelectProbeResult {
    Success(DebugProbeEntry),
    MultipleProbes(Vec<DebugProbeEntry>),
}

pub type SelectProbeResponse = RpcResult<SelectProbeResult>;

#[derive(Serialize, Deserialize, Schema)]
pub enum AttachResult<T = Key<Session>> {
    Success(T),
    ProbeNotFound,
    FailedToOpenProbe(String),
    ProbeInUse,
    /// The probe opened, but attaching to the chip failed.
    TargetAttachFailed {
        message: String,
        connect_under_reset: bool,
    },
}

/// Which  selection sequence to use when cJTAG is selected.
#[derive(Debug, docsplay::Display, PartialEq, Eq, Clone, Copy, Serialize, Deserialize, Schema)]
pub enum CJtagActivation {
    /// Long-form sequence
    Long,
    /// Short-form sequence
    Short,
}

#[derive(Debug, docsplay::Display, PartialEq, Eq, Clone, Copy, Serialize, Deserialize, Schema)]
pub enum WireProtocol {
    /// JTAG
    Jtag,
    /// SWD
    Swd,
    /// cJTAG (IEEE 1149.7 OScan1)
    CJtag(CJtagActivation),
}

/// Describes the way a probe should be selected. See `probe_rs::probe::DebugProbeSelector`.
#[derive(Clone, Debug, Serialize, Deserialize, Schema)]
pub enum DebugProbeSelector {
    /// A USB probe.
    Usb(UsbSelector),
    /// A probe reached over TCP.
    Tcp(TcpAddress),
    /// A probe reached over a Unix socket.
    Unix(UnixAddress),
    /// A device of the host that is not a USB probe.
    Device(DeviceAddress),
}

/// Selects a USB probe. See `probe_rs::probe::UsbSelector`.
#[derive(Clone, Debug, Serialize, Deserialize, Schema)]
pub struct UsbSelector {
    /// The the USB vendor id of the debug probe to be used.
    pub vendor_id: u16,
    /// The the USB product id of the debug probe to be used.
    pub product_id: u16,
    /// The the interface of the debug probe to be used.
    pub interface: Option<u8>,
    /// The the serial number of the debug probe to be used.
    pub serial_number: Option<String>,
    /// The USB port, if known.
    /// See `probe_rs::probe::UsbProbeInfo::usb_location`.
    pub usb_location: Option<UsbLocation>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Schema)]
pub struct AttachRequest {
    pub chip: Option<String>,
    /// The image to run or flash. Attach falls back to its chip when it detects none, and fails if
    /// the image is built for a different chip than the target.
    pub image: Option<ServerPath>,
    pub protocol: Option<WireProtocol>,
    pub probe: DeviceQuery,
    pub speed: Option<u32>,
    pub connect_under_reset: bool,
    pub allow_erase_all: bool,
    pub resume_target: bool,
    pub wait_for_probe: Option<Duration>,
    /// Cycle the USB power of the probe before the attach.
    pub cycle_power: bool,
    /// Open the serial port to the target.
    pub target_serial: bool,
}

pub type AttachResponse = RpcResult<AttachResult>;
