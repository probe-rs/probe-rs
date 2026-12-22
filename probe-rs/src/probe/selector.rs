use std::fmt;
use std::net::{IpAddr, Ipv6Addr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::probe::{DebugProbeInfo, ProbeTransport, cmsisdap, usb_util::to_hex, xvc};

use nusb::DeviceInfo;

/// Describes the way a probe should be selected.
///
/// Construct this from a set of info or from a string. The
/// string has to be in the format "VID:PID-INTERFACE:SERIALNUMBER".
///
/// The interface number and serial number are optional, and VID and PID are
/// parsed as hexadecimal numbers. The string may start with `usb://`.
///
/// `tcp://DRIVER@ADDRESS` selects a probe reached over TCP, as in `tcp://cmsis-dap@192.168.1.50`.
/// `unix://DRIVER@PATH` selects a probe reached over a Unix socket, as in
/// `unix://glasgow@/run/glasgow.sock`. `dev://DRIVER@ADDRESS` selects a device of the host that is
/// not a USB probe, as in `dev://spidev@/dev/spidev0.0`. See [`TcpAddress`], [`UnixAddress`] and
/// [`DeviceAddress`].
///
/// If SERIALNUMBER exists (i.e. the selector contains a second color) and is empty,
/// probe-rs will select probes that have no serial number, or where the serial number is empty.
///
/// ## Example:
///
/// ```
/// use std::str::FromStr;
/// use probe_rs::probe::DebugProbeSelector;
/// let Ok(DebugProbeSelector::Usb(selector)) = "1942:1337:SERIAL".parse() else {
///     unreachable!()
/// };
///
/// assert_eq!(selector.vendor_id, 0x1942);
/// assert_eq!(selector.product_id, 0x1337);
/// ```
///
/// With interface number:
/// ```
/// use std::str::FromStr;
/// use probe_rs::probe::DebugProbeSelector;
/// let Ok(DebugProbeSelector::Usb(selector)) = "1942:1337-3".parse() else {
///     unreachable!()
/// };
///
/// assert_eq!(selector.vendor_id, 0x1942);
/// assert_eq!(selector.product_id, 0x1337);
/// assert_eq!(selector.interface, Some(3));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DebugProbeSelector {
    /// A USB probe, selected by its VID and PID.
    Usb(UsbSelector),
    /// A probe reached over TCP.
    Tcp(TcpAddress),
    /// A probe reached over a Unix socket.
    Unix(UnixAddress),
    /// A device of the host that is not a USB probe.
    Device(DeviceAddress),
}

impl DebugProbeSelector {
    /// Check if the given probe info matches this selector.
    pub fn matches_probe(&self, info: &DebugProbeInfo) -> bool {
        match self {
            DebugProbeSelector::Usb(selector) => selector.matches_probe(info),
            DebugProbeSelector::Tcp(address) => {
                matches!(&info.transport, ProbeTransport::Tcp(info) if info.is_same_endpoint(address))
            }
            DebugProbeSelector::Unix(address) => {
                matches!(&info.transport, ProbeTransport::Unix(info) if info == address)
            }
            DebugProbeSelector::Device(address) => {
                matches!(&info.transport, ProbeTransport::Device(info) if info == address)
            }
        }
    }

    /// Returns whether every probe that `probe` selects matches this selector.
    pub fn matches_selector(&self, probe: &DebugProbeSelector) -> bool {
        match (self, probe) {
            (DebugProbeSelector::Usb(selector), DebugProbeSelector::Usb(probe)) => {
                selector.matches_selector(probe)
            }
            (DebugProbeSelector::Tcp(address), DebugProbeSelector::Tcp(probe)) => {
                address.is_same_endpoint(probe)
            }
            (DebugProbeSelector::Unix(address), DebugProbeSelector::Unix(probe)) => {
                address == probe
            }
            (DebugProbeSelector::Device(address), DebugProbeSelector::Device(probe)) => {
                address == probe
            }
            _ => false,
        }
    }
}

/// A probe reached over TCP: the driver that speaks its protocol, and its address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TcpAddress {
    /// The name of the driver, as in `cmsis-dap`.
    pub driver: String,
    /// The address as the driver takes it, such as `host` or `host:port`.
    pub address: String,
}

impl fmt::Display for TcpAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tcp://{}@{}", self.driver, self.address)
    }
}

impl TcpAddress {
    /// Parses `DRIVER@ADDRESS`, without the scheme.
    fn parse(s: &str) -> Result<Self, DebugProbeSelectorParseError> {
        let (driver, address) = split_driver(s)?;
        Ok(TcpAddress {
            driver: driver.to_string(),
            address: address.to_string(),
        })
    }

    /// Returns whether both addresses are the same host and port, also if only one of them names
    /// the default port of the driver. Does not look up host names.
    pub fn is_same_endpoint(&self, other: &TcpAddress) -> bool {
        self.endpoint() == other.endpoint()
    }

    fn endpoint(&self) -> TcpEndpoint {
        let (host, port) = split_port(&self.address);
        let host = host.trim_start_matches('[').trim_end_matches(']');
        TcpEndpoint {
            driver: self.driver.clone(),
            host: normalize_host(host),
            port: port.or_else(|| default_tcp_port(&self.driver)),
        }
    }
}

/// A [`TcpAddress`] with one spelling for each host and port.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TcpEndpoint {
    driver: String,
    host: String,
    /// `None` if the address has no port and the driver has no default.
    port: Option<u16>,
}

/// Returns the one spelling of a host name or IP address without brackets.
fn normalize_host(host: &str) -> String {
    // The zone is the name of a network interface, which can be case-sensitive.
    let (address, zone) = split_zone(host);
    match address.parse::<IpAddr>() {
        Ok(address) => format!("{address}{zone}"),
        Err(_) => host.to_ascii_lowercase(),
    }
}

/// Splits `fe80::1%eth0` into the address and `%eth0`.
fn split_zone(host: &str) -> (&str, &str) {
    host.split_at(host.find('%').unwrap_or(host.len()))
}

/// Splits the port off `HOST`, `HOST:PORT`, `IPV6` or `[IPV6]:PORT`.
fn split_port(address: &str) -> (&str, Option<u16>) {
    // `::1` has no port, but its last group looks like one.
    let is_host = |host: &str| {
        !host.contains(':') || host.ends_with(']') || split_zone(host).0.parse::<Ipv6Addr>().is_ok()
    };
    let split = address.rsplit_once(':').filter(|(host, _)| is_host(host));
    match split.and_then(|(host, port)| Some((host, port.parse().ok()?))) {
        Some((host, port)) => (host, Some(port)),
        None => (address, None),
    }
}

fn default_tcp_port(driver: &str) -> Option<u16> {
    match driver {
        cmsisdap::tcp::DRIVER => Some(cmsisdap::tcp::DEFAULT_PORT),
        xvc::DRIVER => Some(xvc::DEFAULT_PORT),
        _ => None,
    }
}

/// A probe reached over a Unix socket: the driver that speaks its protocol, and the socket's path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnixAddress {
    /// The name of the driver, as in `glasgow`.
    pub driver: String,
    /// The path of the socket.
    pub path: String,
}

impl fmt::Display for UnixAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unix://{}@{}", self.driver, self.path)
    }
}

impl UnixAddress {
    /// Parses `DRIVER@PATH`, without the scheme.
    fn parse(s: &str) -> Result<Self, DebugProbeSelectorParseError> {
        let (driver, path) = split_driver(s)?;
        Ok(UnixAddress {
            driver: driver.to_string(),
            path: path.to_string(),
        })
    }
}

/// A device of the host that is not a USB probe: the driver that uses it, and the device's address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceAddress {
    /// The name of the driver, as in `spidev`.
    pub driver: String,
    /// The address as the driver takes it, such as a device path.
    pub address: String,
}

impl fmt::Display for DeviceAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "dev://{}@{}", self.driver, self.address)
    }
}

impl DeviceAddress {
    /// Parses `DRIVER@ADDRESS`, without the scheme.
    fn parse(s: &str) -> Result<Self, DebugProbeSelectorParseError> {
        let (driver, address) = split_driver(s)?;
        Ok(DeviceAddress {
            driver: driver.to_string(),
            address: address.to_string(),
        })
    }
}

/// Splits `DRIVER@REST`. Both parts must be present.
fn split_driver(s: &str) -> Result<(&str, &str), DebugProbeSelectorParseError> {
    s.split_once('@')
        .filter(|(driver, rest)| !driver.is_empty() && !rest.is_empty())
        .ok_or(DebugProbeSelectorParseError::Format)
}

/// The connection of a probe to one target. Only one user at a time can use it.
///
/// Several entries of the probe list can have the same debug port, for example when two drivers
/// can open the probe. A probe that connects to several targets has a debug port for each.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DebugPort {
    probe: PhysicalProbe,
    target_interface: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PhysicalProbe {
    UsbPort(UsbLocation),
    /// A USB probe on an unknown USB port.
    UsbDevice {
        vendor_id: u16,
        product_id: u16,
        serial_number: Option<String>,
    },
    Tcp(TcpEndpoint),
    Unix(UnixAddress),
    Device(DeviceAddress),
}

impl DebugPort {
    pub(super) fn new(transport: &ProbeTransport) -> Self {
        let mut target_interface = None;
        let probe = match transport {
            ProbeTransport::Usb(usb) => {
                target_interface = usb.target_interface;
                match &usb.usb_location {
                    Some(location) => PhysicalProbe::UsbPort(location.clone()),
                    None => PhysicalProbe::UsbDevice {
                        vendor_id: usb.vendor_id,
                        product_id: usb.product_id,
                        serial_number: usb.serial_number.clone(),
                    },
                }
            }
            ProbeTransport::Tcp(address) => PhysicalProbe::Tcp(address.endpoint()),
            ProbeTransport::Unix(address) => PhysicalProbe::Unix(address.clone()),
            ProbeTransport::Device(address) => PhysicalProbe::Device(address.clone()),
        };
        Self {
            probe,
            target_interface,
        }
    }

    /// Returns whether both debug ports are on the same probe.
    ///
    /// Two probes are the same if neither the USB port nor the serial number tells them apart.
    pub fn same_probe(&self, other: &DebugPort) -> bool {
        self.probe == other.probe
    }
}

/// Selects a USB probe by its vendor and product ID, and optionally its interface, serial number
/// and USB location.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UsbSelector {
    /// The USB vendor id of the debug probe to be used.
    pub vendor_id: u16,
    /// The USB product id of the debug probe to be used.
    pub product_id: u16,
    /// The USB interface of the debug probe to be used.
    pub interface: Option<u8>,
    /// The serial number of the debug probe to be used.
    pub serial_number: Option<String>,
    /// The USB port that the probe is plugged into, if known. Parsing a string never sets it.
    ///
    /// See [`UsbProbeInfo::usb_location`](crate::probe::UsbProbeInfo::usb_location).
    pub usb_location: Option<UsbLocation>,
}

/// A physical USB port of the host. A device keeps it when it resets or is plugged in again.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UsbLocation {
    /// The bus, as the operating system names it.
    pub bus: String,
    /// The port on the root hub, followed by the port on each hub on the way to the device.
    pub ports: Vec<u8>,
}

impl UsbLocation {
    /// Returns the USB port of `device`. Windows does not know the port of every device.
    pub fn of(device: &DeviceInfo) -> Option<Self> {
        let ports = device.port_chain().to_vec();
        (!ports.is_empty()).then(|| UsbLocation {
            bus: device.bus_id().to_string(),
            ports,
        })
    }
}

/// As Linux names the port: `1-1.4.2` is port 2 of the hub on port 4 of the hub on port 1 of bus 1.
impl fmt::Display for UsbLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-", self.bus.trim_start_matches('0'))?;
        for (i, port) in self.ports.iter().enumerate() {
            let separator = if i == 0 { "" } else { "." };
            write!(f, "{separator}{port}")?;
        }
        Ok(())
    }
}

impl UsbSelector {
    /// Returns whether the given USB device info matches this selector.
    pub fn matches(&self, info: &DeviceInfo) -> bool {
        fn matches_with_interface(
            selector: &UsbSelector,
            info: &DeviceInfo,
            interface: Option<u8>,
        ) -> bool {
            selector.match_probe_selector(
                info.vendor_id(),
                info.product_id(),
                interface,
                info.serial_number(),
            )
        }

        if let Some(location) = &self.usb_location
            && (location.bus.as_str(), location.ports.as_slice())
                != (info.bus_id(), info.port_chain())
        {
            return false;
        }

        if self.interface.is_some() {
            info.interfaces()
                .any(|iface| matches_with_interface(self, info, Some(iface.interface_number())))
        } else {
            matches_with_interface(self, info, None)
        }
    }

    /// Check if the given probe info matches this selector.
    pub fn matches_probe(&self, info: &DebugProbeInfo) -> bool {
        let ProbeTransport::Usb(info) = &info.transport else {
            return false;
        };
        if self.usb_location.is_some() && info.usb_location != self.usb_location {
            return false;
        }

        self.match_probe_selector(
            info.vendor_id,
            info.product_id,
            info.interface,
            info.serial_number.as_deref(),
        )
    }

    /// Returns whether every probe that `probe` selects matches this selector.
    pub fn matches_selector(&self, probe: &UsbSelector) -> bool {
        // `VID:PID` selects probes with any serial number, also when this selector is `VID:PID:`.
        if self.serial_number.is_some() && probe.serial_number.is_none() {
            return false;
        }
        self.match_probe_selector(
            probe.vendor_id,
            probe.product_id,
            probe.interface,
            probe.serial_number.as_deref(),
        )
    }

    fn match_probe_selector(
        &self,
        vendor_id: u16,
        product_id: u16,
        interface: Option<u8>,
        serial_number: Option<&str>,
    ) -> bool {
        tracing::trace!(
            "Matching probe selector:\nVendor ID: {vendor_id:04x} == {:04x}\nProduct ID: {product_id:04x} = {:04x}\nInterface: {interface:?} == {:?}\nSerial Number: {serial_number:?} == {:?}",
            self.vendor_id,
            self.product_id,
            self.interface,
            self.serial_number
        );

        vendor_id == self.vendor_id
            && product_id == self.product_id
            && self
                .interface
                .map(|iface| interface == Some(iface))
                .unwrap_or(true) // USB interface not specified by user
            && self
                .serial_number
                .as_ref()
                .map(|s| {
                    if let Some(serial_number) = serial_number {
                        serial_number == s || to_hex(serial_number).as_str() == s
                    } else {
                        // Match probes without serial number when the
                        // selector has a third, empty part ("VID:PID:")
                        s.is_empty()
                    }
                })
                .unwrap_or(true)
    }

    /// Parses `VID:PID[-INTERFACE][:SERIAL]`, without a scheme.
    fn parse(s: &str) -> Result<Self, DebugProbeSelectorParseError> {
        // Split into at most 3 parts: VID, PID, Serial.
        // We limit the number of splits to allow for colons in the
        // serial number (EspJtag uses MAC address)
        let mut split = s.splitn(3, ':');

        let vendor_id = split.next().unwrap(); // First split is always successful
        let mut product_id = split.next().ok_or(DebugProbeSelectorParseError::Format)?;
        let interface = if let Some((id, iface)) = product_id.split_once("-") {
            product_id = id;
            // Matches probes without interface where the selector has minus but no interface number ("VID:PID-")
            if iface.is_empty() {
                Ok(None)
            } else {
                iface.parse::<u8>().map(Some)
            }
        } else {
            Ok(None)
        }?;
        let serial_number = split.next().map(|s| s.to_string());

        Ok(UsbSelector {
            vendor_id: u16::from_str_radix(vendor_id, 16)?,
            product_id: u16::from_str_radix(product_id, 16)?,
            serial_number,
            interface,
            usb_location: None,
        })
    }
}

/// Splits a leading `scheme://` off `s`, if it has one.
///
/// A scheme is a letter followed by letters, digits, `+`, `-` and `.`, as in a URI. So a `://` in
/// the serial number of `VID:PID:SERIAL` does not start a scheme: its prefix contains colons.
fn split_scheme(s: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = s.split_once("://")?;
    let mut chars = scheme.chars();
    let is_scheme = chars.next()?.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    is_scheme.then_some((scheme, rest))
}

impl std::str::FromStr for DebugProbeSelector {
    type Err = DebugProbeSelectorParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match split_scheme(s) {
            None => Ok(DebugProbeSelector::Usb(UsbSelector::parse(s)?)),
            Some(("usb", rest)) => Ok(DebugProbeSelector::Usb(UsbSelector::parse(rest)?)),
            Some(("tcp", rest)) => Ok(DebugProbeSelector::Tcp(TcpAddress::parse(rest)?)),
            Some(("unix", rest)) => Ok(DebugProbeSelector::Unix(UnixAddress::parse(rest)?)),
            Some(("dev", rest)) => Ok(DebugProbeSelector::Device(DeviceAddress::parse(rest)?)),
            Some((scheme, _)) => Err(DebugProbeSelectorParseError::UnknownScheme(
                scheme.to_string(),
            )),
        }
    }
}

impl From<DebugProbeInfo> for DebugProbeSelector {
    fn from(selector: DebugProbeInfo) -> Self {
        match selector.transport {
            ProbeTransport::Usb(selector) => DebugProbeSelector::Usb(UsbSelector {
                vendor_id: selector.vendor_id,
                product_id: selector.product_id,
                // `VID:PID:` selects the probe without a serial number, `VID:PID` any probe.
                serial_number: Some(selector.serial_number.unwrap_or_default()),
                interface: selector.interface,
                usb_location: selector.usb_location,
            }),
            ProbeTransport::Tcp(address) => DebugProbeSelector::Tcp(address),
            ProbeTransport::Unix(address) => DebugProbeSelector::Unix(address),
            ProbeTransport::Device(address) => DebugProbeSelector::Device(address),
        }
    }
}

impl From<&DebugProbeInfo> for DebugProbeSelector {
    fn from(selector: &DebugProbeInfo) -> Self {
        match &selector.transport {
            ProbeTransport::Usb(selector) => DebugProbeSelector::Usb(UsbSelector {
                vendor_id: selector.vendor_id,
                product_id: selector.product_id,
                serial_number: Some(selector.serial_number.clone().unwrap_or_default()),
                interface: selector.interface,
                usb_location: selector.usb_location.clone(),
            }),
            ProbeTransport::Tcp(address) => DebugProbeSelector::Tcp(address.clone()),
            ProbeTransport::Unix(address) => DebugProbeSelector::Unix(address.clone()),
            ProbeTransport::Device(address) => DebugProbeSelector::Device(address.clone()),
        }
    }
}

impl From<UsbSelector> for DebugProbeSelector {
    fn from(selector: UsbSelector) -> Self {
        DebugProbeSelector::Usb(selector)
    }
}

impl fmt::Display for DebugProbeSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DebugProbeSelector::Usb(selector) => selector.fmt(f),
            DebugProbeSelector::Tcp(address) => address.fmt(f),
            DebugProbeSelector::Unix(address) => address.fmt(f),
            DebugProbeSelector::Device(address) => address.fmt(f),
        }
    }
}

impl fmt::Display for UsbSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vendor_id, self.product_id)?;
        if let Some(interface) = self.interface {
            write!(f, "-{interface}")?;
        }
        if let Some(ref sn) = self.serial_number {
            write!(f, ":{sn}")?;
        }
        Ok(())
    }
}

impl Serialize for DebugProbeSelector {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'a> Deserialize<'a> for DebugProbeSelector {
    fn deserialize<D>(deserializer: D) -> Result<DebugProbeSelector, D::Error>
    where
        D: Deserializer<'a>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// An error which can occur while parsing a [`DebugProbeSelector`].
#[derive(thiserror::Error, Debug, docsplay::Display)]
pub enum DebugProbeSelectorParseError {
    /// Could not parse VID or PID: {0}
    ParseInt(#[from] std::num::ParseIntError),

    /// The format of the selector is invalid. Please use a string in the form `VID:PID<-Interface>:<Serial>`, where Serial  and Interface are optional.
    Format,

    /// Unknown probe selector scheme `{0}://`. The schemes are `usb://`, `tcp://`, `unix://` and `dev://`.
    UnknownScheme(String),
}

#[cfg(test)]
mod test {
    use crate::probe::{DebugProbeSelector, DeviceAddress, TcpAddress, UnixAddress, UsbSelector};

    fn usb(selector: &str) -> UsbSelector {
        let Ok(DebugProbeSelector::Usb(selector)) = selector.parse() else {
            panic!("{selector} is not a USB selector");
        };
        selector
    }

    #[test]
    fn test_parsing_many_colons() {
        let selector = usb("303a:1001:DC:DA:0C:D3:FE:D8");

        assert_eq!(selector.vendor_id, 0x303a);
        assert_eq!(selector.product_id, 0x1001);
        assert_eq!(
            selector.serial_number,
            Some("DC:DA:0C:D3:FE:D8".to_string())
        );
    }

    #[test]
    fn missing_serial_is_none() {
        let selector = usb("303a:1001");

        assert_eq!(selector.vendor_id, 0x303a);
        assert_eq!(selector.product_id, 0x1001);
        assert_eq!(selector.serial_number, None);

        let matches = selector.match_probe_selector(0x303a, 0x1001, None, None);
        let matches_with_serial =
            selector.match_probe_selector(0x303a, 0x1001, None, Some("serial"));
        assert!(matches);
        assert!(matches_with_serial);
    }

    #[test]
    fn empty_serial_is_some() {
        let selector = usb("303a:1001:");

        assert_eq!(selector.vendor_id, 0x303a);
        assert_eq!(selector.product_id, 0x1001);
        assert_eq!(selector.serial_number, Some(String::new()));

        let matches = selector.match_probe_selector(0x303a, 0x1001, None, None);
        let matches_with_serial =
            selector.match_probe_selector(0x303a, 0x1001, None, Some("serial"));
        assert!(matches);
        assert!(!matches_with_serial);
    }

    #[test]
    fn missing_interface_is_none() {
        let selector = usb("303a:1001");

        assert_eq!(selector.vendor_id, 0x303a);
        assert_eq!(selector.product_id, 0x1001);
        assert_eq!(selector.interface, None);

        let matches = selector.match_probe_selector(0x303a, 0x1001, None, None);
        let matches_with_interface = selector.match_probe_selector(0x303a, 0x1001, Some(0), None);
        assert!(matches);
        assert!(matches_with_interface);
    }

    #[test]
    fn empty_interface_is_none() {
        let selector = usb("303a:1001-");

        assert_eq!(selector.vendor_id, 0x303a);
        assert_eq!(selector.product_id, 0x1001);
        assert_eq!(selector.interface, None);

        let matches = selector.match_probe_selector(0x303a, 0x1001, None, None);
        let matches_with_interface = selector.match_probe_selector(0x303a, 0x1001, Some(0), None);
        assert!(matches);
        assert!(matches_with_interface);
    }

    #[test]
    fn set_interface_matches() {
        let selector = usb("303a:1001-0");

        assert_eq!(selector.vendor_id, 0x303a);
        assert_eq!(selector.product_id, 0x1001);
        assert_eq!(selector.interface, Some(0));

        let no_match = selector.match_probe_selector(0x303a, 0x1001, None, None);
        let matches_with_interface = selector.match_probe_selector(0x303a, 0x1001, Some(0), None);
        let no_match_with_wrong_interface =
            selector.match_probe_selector(0x303a, 0x1001, Some(1), None);
        assert!(!no_match);
        assert!(matches_with_interface);
        assert!(!no_match_with_wrong_interface);
    }

    #[test]
    fn display_round_trips_with_interface() {
        let selector = usb("0403:6010-1");
        assert_eq!(selector.interface, Some(1));
        assert_eq!(selector.to_string(), "0403:6010-1");

        // Display output must parse back to an equivalent selector.
        let reparsed = usb(&selector.to_string());
        assert_eq!(reparsed.vendor_id, selector.vendor_id);
        assert_eq!(reparsed.product_id, selector.product_id);
        assert_eq!(reparsed.interface, selector.interface);
        assert_eq!(reparsed.serial_number, selector.serial_number);
    }

    #[test]
    fn display_round_trips_with_interface_and_serial() {
        let selector = usb("0403:6010-1:ABCD1234");
        assert_eq!(selector.interface, Some(1));
        assert_eq!(selector.serial_number, Some("ABCD1234".to_string()));
        assert_eq!(selector.to_string(), "0403:6010-1:ABCD1234");

        let reparsed = usb(&selector.to_string());
        assert_eq!(reparsed.vendor_id, selector.vendor_id);
        assert_eq!(reparsed.product_id, selector.product_id);
        assert_eq!(reparsed.interface, selector.interface);
        assert_eq!(reparsed.serial_number, selector.serial_number);
    }

    #[test]
    fn spellings_of_one_tcp_endpoint_are_the_same_probe() {
        let selector = |s: &str| s.parse::<DebugProbeSelector>().unwrap();
        for (a, b) in [
            ("tcp://cmsis-dap@Host", "tcp://cmsis-dap@host:4441"),
            ("tcp://xvc@host", "tcp://xvc@host:2542"),
            ("tcp://cmsis-dap@::1", "tcp://cmsis-dap@[0:0::1]:4441"),
            ("tcp://cmsis-dap@[::1]", "tcp://cmsis-dap@[::1]:04441"),
            ("tcp://blackmagic@HOST:2022", "tcp://blackmagic@host:2022"),
            (
                "tcp://cmsis-dap@FE80::1%lab",
                "tcp://cmsis-dap@fe80::1%lab:4441",
            ),
        ] {
            assert!(selector(a).matches_selector(&selector(b)), "{a} and {b}");
        }
        for (a, b) in [
            ("tcp://cmsis-dap@host", "tcp://cmsis-dap@host:2542"),
            ("tcp://cmsis-dap@host:4441", "tcp://xvc@host:4441"),
            ("tcp://cmsis-dap@host", "tcp://cmsis-dap@other"),
            ("tcp://cmsis-dap@fe80::1%lab", "tcp://cmsis-dap@fe80::1%LAB"),
            ("tcp://blackmagic@host", "tcp://blackmagic@host:2022"),
        ] {
            assert!(!selector(a).matches_selector(&selector(b)), "{a} and {b}");
        }
    }

    #[test]
    fn usb_scheme_is_optional() {
        assert_eq!(usb("usb://0403:6010-1:A://B"), usb("0403:6010-1:A://B"));
    }

    #[test]
    fn unknown_scheme_is_rejected() {
        assert!(matches!(
            "serial:///dev/ttyACM0".parse::<DebugProbeSelector>(),
            Err(super::DebugProbeSelectorParseError::UnknownScheme(scheme)) if scheme == "serial"
        ));
    }

    #[test]
    fn tcp_names_the_driver_and_the_address() {
        let selector: DebugProbeSelector = "tcp://cmsis-dap@[::1]:4441".parse().unwrap();
        let address = TcpAddress {
            driver: "cmsis-dap".to_string(),
            address: "[::1]:4441".to_string(),
        };
        assert_eq!(selector, DebugProbeSelector::Tcp(address));
        assert_eq!(selector.to_string(), "tcp://cmsis-dap@[::1]:4441");
        assert!(
            "tcp://localhost:4441"
                .parse::<DebugProbeSelector>()
                .is_err()
        );
    }

    #[test]
    fn unix_names_the_driver_and_the_path() {
        let selector: DebugProbeSelector = "unix://glasgow@/run/a@b.sock".parse().unwrap();
        let address = UnixAddress {
            driver: "glasgow".to_string(),
            path: "/run/a@b.sock".to_string(),
        };
        assert_eq!(selector, DebugProbeSelector::Unix(address));
        assert_eq!(selector.to_string(), "unix://glasgow@/run/a@b.sock");
        assert!(
            "unix:///run/glasgow.sock"
                .parse::<DebugProbeSelector>()
                .is_err()
        );
    }

    #[test]
    fn dev_names_the_driver_and_the_device() {
        let selector: DebugProbeSelector = "dev://spidev@/dev/spidev0.0".parse().unwrap();
        let address = DeviceAddress {
            driver: "spidev".to_string(),
            address: "/dev/spidev0.0".to_string(),
        };
        assert_eq!(selector, DebugProbeSelector::Device(address));
        assert_eq!(selector.to_string(), "dev://spidev@/dev/spidev0.0");
        assert!(
            "dev:///dev/spidev0.0"
                .parse::<DebugProbeSelector>()
                .is_err()
        );
    }

    #[test]
    fn selector_must_match_every_probe_of_the_other() {
        let matches = |selector: &str, probe: &str| usb(selector).matches_selector(&usb(probe));

        assert!(matches("1234:5678", "1234:5678"));
        assert!(matches("1234:5678", "1234:5678:"));
        assert!(matches("1234:5678", "1234:5678:B"));
        assert!(matches("1234:5678:", "1234:5678:"));
        assert!(!matches("1234:5678:", "1234:5678"));
        assert!(!matches("1234:5678:", "1234:5678:B"));
        assert!(!matches("1234:5678:B", "1234:5678"));
    }

    #[test]
    fn display_without_interface_unchanged() {
        // Selectors without interface must continue to display without a dash.
        let selector = usb("0403:6010:ABCD1234");
        assert_eq!(selector.interface, None);
        assert_eq!(selector.to_string(), "0403:6010:ABCD1234");
    }
}
