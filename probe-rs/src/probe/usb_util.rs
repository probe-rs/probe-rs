//! USB bulk transfer and USB serial port utilities.

use nusb::{
    Endpoint, Interface, MaybeFuture,
    transfer::{Buffer, Bulk, In, Out},
};
use serialport::{SerialPortType, UsbPortInfo};
use std::cell::RefCell;
use std::fmt::Write;
use std::{io, time::Duration};

use crate::probe::UsbLocation;

thread_local! {
    /// The USB devices that the [`DeviceSnapshot`] of this thread holds.
    static USB_DEVICES: RefCell<Option<Vec<nusb::DeviceInfo>>> = const { RefCell::new(None) };

    /// The USB serial ports that the [`DeviceSnapshot`] of this thread holds.
    static USB_SERIAL_PORTS: RefCell<Option<Vec<UsbSerialPort>>> = const { RefCell::new(None) };

    /// The HID devices that the [`DeviceSnapshot`] of this thread holds.
    #[cfg(feature = "cmsisdap_v1")]
    static HID_DEVICES: RefCell<Option<Vec<hidapi::DeviceInfo>>> = const { RefCell::new(None) };
}

/// A snapshot of the USB devices, USB serial ports and HID devices on the system.
///
/// Until it is dropped, [`list_usb_devices`], [`usb_serial_ports`] and `hid_devices` return the
/// same devices to every caller on this thread.
pub(crate) struct DeviceSnapshot(());

impl DeviceSnapshot {
    /// Lists the USB devices. The first call to [`usb_serial_ports`] lists the serial ports, and
    /// the first call to `hid_devices` the HID devices.
    pub(crate) fn take() -> Self {
        // If listing fails, each caller of `list_usb_devices` lists again and reports the error.
        if let Ok(devices) = nusb::list_devices().wait() {
            USB_DEVICES.set(Some(devices.collect()));
        }
        Self(())
    }
}

impl Drop for DeviceSnapshot {
    fn drop(&mut self) {
        USB_DEVICES.set(None);
        USB_SERIAL_PORTS.set(None);
        #[cfg(feature = "cmsisdap_v1")]
        HID_DEVICES.set(None);
    }
}

/// Lists the USB devices on the system.
///
/// While the probe lister lists or opens a probe, returns the devices that the lister found.
pub fn list_usb_devices() -> Result<impl Iterator<Item = nusb::DeviceInfo>, nusb::Error> {
    let devices = match USB_DEVICES.with_borrow(Clone::clone) {
        Some(devices) => devices,
        None => nusb::list_devices().wait()?.collect(),
    };
    Ok(devices.into_iter())
}

/// Encode a usb serial number as a hex
pub(crate) fn to_hex(s: &str) -> String {
    s.as_bytes().iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02X}"); // Writing a String never fails
        s
    })
}

/// An extension to write bulk transfers
pub trait BulkWriteExt {
    /// Writes data to the given bulk endpoint from the provided buffer.
    fn write_bulk(&mut self, buf: &[u8], timeout: Duration) -> io::Result<usize>;
}

/// An extension to read bulk transfers
pub trait BulkReadExt {
    /// Reads data from the given bulk endpoint into the provided buffer.
    fn read_bulk(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
}

impl BulkWriteExt for Endpoint<Bulk, Out> {
    /// Submit a single buffer to a bulk OUT endpoint and wait for it to complete.
    ///
    /// On timeout, the pending transfer is cancelled and drained so the endpoint is
    /// left with no outstanding transfers, and a `TimedOut` error is returned.
    fn write_bulk(&mut self, buf: &[u8], timeout: Duration) -> io::Result<usize> {
        let mut transfer_buffer = Buffer::new(buf.len());
        transfer_buffer.extend_from_slice(buf);

        self.submit(transfer_buffer);

        let Some(completion) = self.wait_next_complete(timeout) else {
            // Request cancellation...
            self.cancel_all();

            // ...and then immediately drain the completion. Whether the response is the
            // result of the original write, the cancellation, or a timeout of the cancellation, we
            // drop it and return a timeout.
            let _ = self.wait_next_complete(Duration::from_millis(100));

            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "bulk write timed out",
            ));
        };

        completion.status.map_err(io::Error::from)?;

        Ok(completion.actual_len)
    }
}

impl BulkReadExt for Endpoint<Bulk, In> {
    /// Submit a read to a bulk IN endpoint and wait for it to complete, copying the
    /// received bytes into `buf`.
    ///
    /// On timeout, the pending transfer is cancelled and drained so the endpoint is
    /// left with no outstanding transfers, and a `TimedOut` error is returned.
    fn read_bulk(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let max_packet_size = self.max_packet_size().max(1);
        let requested_len = buf.len().div_ceil(max_packet_size) * max_packet_size;

        let transfer_buffer = Buffer::new(requested_len);
        self.submit(transfer_buffer);

        let Some(completion) = self.wait_next_complete(timeout) else {
            // Request cancellation...
            self.cancel_all();

            // ...and then immediately drain the completion. Whether the response is the
            // result of the original read, the cancellation, or a timeout of the cancellation, we
            // drop it and return a timeout.
            let _ = self.wait_next_complete(Duration::from_millis(100));

            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "bulk read timed out",
            ));
        };

        completion.status.map_err(io::Error::from)?;

        let actual_len = completion.actual_len;
        let data = completion.buffer;

        if actual_len > buf.len() || data.len() > buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "device returned {actual_len} bytes, buffer length is {}",
                    buf.len()
                ),
            ));
        }

        buf[..actual_len].copy_from_slice(&data[..actual_len]);

        Ok(actual_len)
    }
}

/// USB bulk transfer utility functions.
///
/// These claim a fresh endpoint for every transfer. For hot paths where the
/// same endpoint is used repeatedly, claim an [`Endpoint`] once and use
/// [`BulkWriteExt::write_bulk`] / [`BulkReadExt::read_bulk`] instead to avoid the
/// per-transfer endpoint setup/teardown cost.
pub trait InterfaceExt {
    /// Reads data from the given bulk endpoint into the provided buffer.
    fn read_bulk(&self, endpoint: u8, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;

    /// Writes data to the given bulk endpoint from the provided buffer.
    fn write_bulk(&self, endpoint: u8, buf: &[u8], timeout: Duration) -> io::Result<usize>;
}

impl InterfaceExt for Interface {
    fn write_bulk(&self, endpoint: u8, buf: &[u8], timeout: Duration) -> io::Result<usize> {
        let mut endpoint = self
            .endpoint::<Bulk, Out>(endpoint)
            .map_err(io::Error::from)?;

        endpoint.write_bulk(buf, timeout)
    }

    fn read_bulk(&self, endpoint: u8, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        let mut endpoint = self
            .endpoint::<Bulk, In>(endpoint)
            .map_err(io::Error::from)?;

        endpoint.read_bulk(buf, timeout)
    }
}

/// A USB serial port.
#[derive(Debug, Clone)]
pub(crate) struct UsbSerialPort {
    /// The OS name of the port, for example `COM3` or `/dev/ttyACM0`.
    pub port_name: String,
    /// The USB information of the port.
    pub info: UsbPortInfo,
}

impl UsbSerialPort {
    /// Returns the USB interface number of the port.
    ///
    /// On macOS, the interface number is sometimes `None`. Then this function takes the number
    /// from the last character of the port name.
    pub fn interface(&self) -> Option<u8> {
        if cfg!(target_os = "macos") && self.info.interface.is_none() {
            return interface_from_port_name(&self.port_name);
        }
        if let Some((_, interface)) = self.ftdi_channel() {
            return Some(interface);
        }
        self.info.interface
    }

    /// Returns the USB serial number of the device.
    pub fn serial_number(&self) -> Option<&str> {
        if let Some((serial_number, _)) = self.ftdi_channel() {
            return Some(serial_number);
        }
        self.info.serial_number.as_deref()
    }

    /// Returns the serial number of the one of `devices` that this port belongs to.
    ///
    /// Unlike [`serial_number`](Self::serial_number), returns `None` for a device without a
    /// serial number on Windows too.
    pub fn device_serial_number(&self, devices: &[nusb::DeviceInfo]) -> Option<String> {
        let serial_numbers = devices
            .iter()
            .filter(|device| {
                (device.vendor_id(), device.product_id()) == (self.info.vid, self.info.pid)
            })
            .filter_map(|device| device.serial_number());
        self.find_serial_number(serial_numbers).map(str::to_string)
    }

    /// Returns the USB port that the device of this serial port is plugged into. Returns `None` if
    /// several devices look the same.
    pub(crate) fn usb_location(&self) -> Option<UsbLocation> {
        let mut devices = list_usb_devices().ok()?.collect::<Vec<_>>();
        devices.retain(|device| {
            (device.vendor_id(), device.product_id()) == (self.info.vid, self.info.pid)
        });
        if devices.len() > 1 {
            let serial_number = self.device_serial_number(&devices)?;
            devices.retain(|device| device.serial_number() == Some(&serial_number));
        }
        let [device] = devices.as_slice() else {
            return None;
        };
        UsbLocation::of(device)
    }

    /// Returns the one of `serial_numbers`, read from USB devices, that this port reports.
    fn find_serial_number<'a>(
        &self,
        mut serial_numbers: impl Iterator<Item = &'a str>,
    ) -> Option<&'a str> {
        // On Windows, the reported number comes from the instance ID. For a device without a
        // serial number, it is a number that Windows made up.
        let reported = self.serial_number().filter(|number| !number.is_empty())?;
        // Windows can change the case of the number in the instance ID.
        serial_numbers.find(|number| number.eq_ignore_ascii_case(reported))
    }

    /// The FTDI driver on Windows does not report the interface. It adds the channel letter to
    /// the serial number, for example `FT1234B` for channel B of `FT1234`. Returns the serial
    /// number without the letter, and the interface number of the channel.
    fn ftdi_channel(&self) -> Option<(&str, u8)> {
        const FTDI_VID: u16 = 0x0403;

        if self.info.vid != FTDI_VID || self.info.interface.is_some() {
            return None;
        }
        let serial_number = self.info.serial_number.as_deref()?;
        let (base, letter) = serial_number.split_at(serial_number.len().checked_sub(1)?);
        let interface = match letter {
            "A" => 0,
            "B" => 1,
            "C" => 2,
            "D" => 3,
            _ => return None,
        };
        Some((base, interface))
    }
}

fn interface_from_port_name(port_name: &str) -> Option<u8> {
    let digit = port_name.chars().last()?.to_digit(10)?;
    Some(digit as u8)
}

/// Lists the USB serial ports.
///
/// On macOS, lists only `/dev/cu.*` ports, because each port also has a `/dev/tty.*` copy.
pub(crate) fn usb_serial_ports() -> Result<Vec<UsbSerialPort>, serialport::Error> {
    if let Some(ports) = USB_SERIAL_PORTS.with_borrow(Clone::clone) {
        return Ok(ports);
    }

    let ports: Vec<_> = serialport::available_ports()?
        .into_iter()
        .filter(|port| !cfg!(target_os = "macos") || port.port_name.contains("/cu."))
        .filter_map(|port| match port.port_type {
            SerialPortType::UsbPort(info) => Some(UsbSerialPort {
                port_name: port.port_name,
                info,
            }),
            _ => {
                tracing::trace!("{}: serial port is not USB -- skipping", port.port_name);
                None
            }
        })
        .collect();

    // Keep the ports only while there is a snapshot to clear them.
    if USB_DEVICES.with_borrow(Option::is_some) {
        USB_SERIAL_PORTS.set(Some(ports.clone()));
    }

    Ok(ports)
}

/// Lists the HID devices.
#[cfg(feature = "cmsisdap_v1")]
pub(crate) fn hid_devices() -> hidapi::HidResult<Vec<hidapi::DeviceInfo>> {
    if let Some(devices) = HID_DEVICES.with_borrow(Clone::clone) {
        return Ok(devices);
    }

    let api = hidapi::HidApi::new()?;
    let devices: Vec<_> = api.device_list().cloned().collect();

    // Keep the devices only while there is a snapshot to clear them.
    if USB_DEVICES.with_borrow(Option::is_some) {
        HID_DEVICES.set(Some(devices.clone()));
    }

    Ok(devices)
}

/// Selects USB serial ports. A `None` field matches all ports.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UsbSerialFilter {
    /// The USB vendor ID.
    pub vendor_id: Option<u16>,
    /// The USB product ID.
    pub product_id: Option<u16>,
    /// The USB serial number.
    pub serial_number: Option<String>,
    /// The number of the CDC communication interface.
    ///
    /// On macOS, the CDC data interface (this number + 1) also matches, because macOS reports the
    /// data interface.
    pub interface: Option<u8>,
}

impl std::fmt::Display for UsbSerialFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = |id: Option<u16>| id.map_or("*".to_string(), |id| format!("{id:04x}"));
        write!(f, "{}:{}", id(self.vendor_id), id(self.product_id))?;
        if let Some(serial_number) = &self.serial_number {
            write!(f, ":{serial_number}")?;
        }
        if let Some(interface) = self.interface {
            write!(f, " interface {interface}")?;
        }
        Ok(())
    }
}

impl UsbSerialFilter {
    /// Returns `true` if `port` matches all fields of the filter.
    pub(crate) fn matches(&self, port: &UsbSerialPort) -> bool {
        let info = &port.info;

        if self.vendor_id.is_some_and(|vid| vid != info.vid) {
            return false;
        }
        if self.product_id.is_some_and(|pid| pid != info.pid) {
            return false;
        }
        if self
            .serial_number
            .as_deref()
            .is_some_and(|sn| port.serial_number() != Some(sn))
        {
            return false;
        }
        // A port without an interface number matches every interface. The other fields select
        // it, for example on a device without a serial number behind the FTDI driver on Windows.
        if let Some(interface) = self.interface
            && let Some(port_interface) = port.interface()
        {
            let data_interface = interface
                .checked_add(1)
                .filter(|_| cfg!(target_os = "macos"));
            if port_interface != interface && Some(port_interface) != data_interface {
                return false;
            }
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(name: &str, serial_number: Option<&str>, interface: Option<u8>) -> UsbSerialPort {
        UsbSerialPort {
            port_name: name.to_string(),
            info: UsbPortInfo {
                vid: 0x1d50,
                pid: 0x6018,
                serial_number: serial_number.map(str::to_string),
                manufacturer: None,
                product: None,
                interface,
            },
        }
    }

    #[test]
    fn empty_filter_matches_all() {
        assert!(UsbSerialFilter::default().matches(&port("COM3", None, None)));
    }

    #[test]
    fn filter_checks_vid_and_pid() {
        let p = port("COM3", None, Some(0));
        let filter = UsbSerialFilter {
            vendor_id: Some(0x1d50),
            product_id: Some(0x6018),
            ..Default::default()
        };
        assert!(filter.matches(&p));

        let filter = UsbSerialFilter {
            product_id: Some(0x6017),
            ..filter
        };
        assert!(!filter.matches(&p));
    }

    #[test]
    fn filter_checks_serial_number() {
        let filter = UsbSerialFilter {
            serial_number: Some("ABC".to_string()),
            ..Default::default()
        };
        assert!(filter.matches(&port("COM3", Some("ABC"), None)));
        assert!(!filter.matches(&port("COM3", Some("XYZ"), None)));
        assert!(!filter.matches(&port("COM3", None, None)));
    }

    #[test]
    fn serial_number_must_belong_to_a_device() {
        let find = |reported| {
            let port = port("COM3", reported, None);
            port.find_serial_number(["", "5c4c19"].into_iter())
                .map(str::to_string)
        };
        assert_eq!(find(Some("5C4C19")).as_deref(), Some("5c4c19"));
        // Windows reports the start of the instance ID, as in `6&A694CA9&0&2`.
        assert_eq!(find(Some("6")), None);
        assert_eq!(find(Some("")), None);
        assert_eq!(find(None), None);
    }

    #[test]
    fn port_without_interface_matches_every_interface() {
        let filter = UsbSerialFilter {
            interface: Some(1),
            ..Default::default()
        };
        assert!(filter.matches(&port("/dev/ttyX", None, None)));
    }

    // The FTDI driver on Windows. On macOS, the interface of a port without one comes from the
    // port name.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn ftdi_channel_comes_from_the_serial_number() {
        let ftdi = |serial_number: &str| UsbSerialPort {
            port_name: "COMX".to_string(),
            info: UsbPortInfo {
                vid: 0x0403,
                pid: 0x6010,
                serial_number: Some(serial_number.to_string()),
                manufacturer: None,
                product: None,
                interface: None,
            },
        };
        let filter = UsbSerialFilter {
            serial_number: Some("FT1234".to_string()),
            interface: Some(1),
            ..Default::default()
        };
        assert!(filter.matches(&ftdi("FT1234B")));
        assert!(!filter.matches(&ftdi("FT1234A")));
        assert!(!filter.matches(&ftdi("FT9999B")));
    }

    #[test]
    fn filter_checks_interface() {
        let macos = cfg!(target_os = "macos");
        for interface in [0, 2] {
            let filter = UsbSerialFilter {
                interface: Some(interface),
                ..Default::default()
            };
            assert!(filter.matches(&port("COM3", None, Some(interface))));
            // Only macOS reports the CDC data interface.
            assert_eq!(
                filter.matches(&port("COM3", None, Some(interface + 1))),
                macos
            );
            assert!(!filter.matches(&port("COM3", None, Some(interface + 2))));
        }

        let filter = UsbSerialFilter {
            interface: Some(255),
            ..Default::default()
        };
        assert!(filter.matches(&port("COM3", None, Some(255))));
        assert!(!filter.matches(&port("COM3", None, Some(0))));
    }

    #[test]
    fn interface_from_name() {
        assert_eq!(
            interface_from_port_name("/dev/cu.usbmodem98B724951"),
            Some(1)
        );
        assert_eq!(interface_from_port_name("/dev/cu.usbmodemX"), None);
        assert_eq!(interface_from_port_name(""), None);
    }
}
