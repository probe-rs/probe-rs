use crate::probe::list::{ProbeListItem, usb_probe_accessibility};
use crate::probe::stlink::StLinkFactory;
use crate::probe::usb_util::to_hex;
use crate::probe::{DebugProbeInfo, ProbeTransport, UsbLocation, UsbProbeInfo};

use super::usb_interface::USB_PID_EP_MAP;
use super::usb_interface::USB_VID;

pub(super) fn is_stlink_device(device: &nusb::DeviceInfo) -> bool {
    // Check the VID/PID.
    (device.vendor_id() == USB_VID) && (USB_PID_EP_MAP.contains_key(&device.product_id()))
}

#[tracing::instrument(skip_all)]
pub(super) fn list_stlink_devices() -> Vec<ProbeListItem> {
    let devices = match crate::probe::usb_util::list_usb_devices() {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("listing stlink devices failed: {e}");
            return vec![];
        }
    };

    devices
        .filter(is_stlink_device)
        .map(|device| {
            let info = DebugProbeInfo {
                identifier: format!(
                    "STLink {}",
                    USB_PID_EP_MAP[&device.product_id()].version_name
                ),
                transport: ProbeTransport::Usb(UsbProbeInfo {
                    vendor_id: device.vendor_id(),
                    product_id: device.product_id(),
                    serial_number: read_serial_number(&device),
                    is_hid_interface: false,
                    interface: None,
                    usb_location: UsbLocation::of(&device),
                    target_interface: None,
                }),
                probe_factory: &StLinkFactory,
            };
            ProbeListItem {
                info,
                accessibility: usb_probe_accessibility(&device),
            }
        })
        .collect()
}

/// Try to read the serial number of a USB device.
pub(super) fn read_serial_number(device: &nusb::DeviceInfo) -> Option<String> {
    device.serial_number().map(|s| {
        if s.len() < 24 {
            // Some STLink (especially V2) have their serial number stored as a 12 bytes binary string
            // containing non printable characters, so convert to a hex string to make them printable.
            to_hex(s)
        } else {
            // Other STlink (especially V2-1) have their serial number already stored as a 24 characters
            // hex string so they don't need to be converted
            s.to_string()
        }
    })
}
