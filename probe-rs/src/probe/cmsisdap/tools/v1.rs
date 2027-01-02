//! CMSIS-DAP v1 probes, which use HID.

use super::{USB_CLASS_HID, is_cmsis_dap, reject_probe_by_version};
use crate::probe::{
    DebugProbeInfo, ProbeCreationError, ProbeTransport, UsbLocation, UsbProbeInfo, UsbSelector,
    cmsisdap::{
        CmsisDapDevice, CmsisDapFactory,
        commands::{CmsisDapError, DEFAULT_USB_TIMEOUT},
    },
    list::ProbeListItem,
    usb_util::{hid_devices, list_usb_devices},
};
use hidapi::HidApi;

/// Adds the HID probes that are not in `probes` already.
pub(super) fn list_hid_only_devices(probes: &mut Vec<ProbeListItem>) {
    tracing::debug!(
        "Found {} CMSIS-DAP probes using nusb, searching HID",
        probes.len()
    );

    let Ok(hid_devices) = hid_devices() else {
        return;
    };

    let usb_devices = usb_devices();
    let candidates = hid_devices.iter().filter_map(|device| {
        get_cmsisdap_hid_info(device).filter(|_| hid_interface_qualifies(device, &usb_devices))
    });
    for info in candidates {
        let ProbeTransport::Usb(hid) = &info.transport else {
            continue;
        };
        let duplicate = probes.iter().any(|p| {
            let ProbeTransport::Usb(usb) = &p.info.transport else {
                return false;
            };
            usb.vendor_id == hid.vendor_id
                && usb.product_id == hid.product_id
                && usb.serial_number.as_deref().unwrap_or("")
                    == hid.serial_number.as_deref().unwrap_or("")
        });
        if duplicate {
            tracing::trace!("Ignoring duplicate {:?}", info);
        } else {
            tracing::trace!("Adding new HID-only probe {:?}", info);
            // The other drivers list the same probe with its USB port.
            let mut same_probe = usb_devices.iter().filter(|device| {
                device.vendor_id() == hid.vendor_id
                    && device.product_id() == hid.product_id
                    && device.serial_number().unwrap_or("")
                        == hid.serial_number.as_deref().unwrap_or("")
            });
            let info = match (same_probe.next(), same_probe.next()) {
                (Some(device), None) => info.with_usb_location(UsbLocation::of(device)),
                _ => info,
            };
            // HID-only probes are not opened over usbfs, so the access check doesn't apply.
            probes.push(ProbeListItem::accessible(info));
        }
    }
}

/// Checks if a given HID device is a CMSIS-DAP v1 probe, returning Some(DebugProbeInfo) if so.
fn get_cmsisdap_hid_info(device: &hidapi::DeviceInfo) -> Option<DebugProbeInfo> {
    let prod_str = device.product_string().unwrap_or("");
    let path = device.path().to_str().unwrap_or("");
    if is_cmsis_dap(prod_str) || is_cmsis_dap(path) {
        tracing::trace!("CMSIS-DAP device with USB path: {:?}", device.path());
        tracing::trace!("                product_string: {:?}", prod_str);
        tracing::trace!(
            "                     interface: {}",
            device.interface_number()
        );

        Some(DebugProbeInfo::new(
            prod_str.to_owned(),
            device.vendor_id(),
            device.product_id(),
            device.serial_number().map(|s| s.to_owned()),
            &CmsisDapFactory,
            Some(interface_number(device)),
            true,
        ))
    } else {
        None
    }
}

/// The number of the USB interface of `device`.
///
/// hidapi has no number for the only interface of a device on Windows. That is interface 0.
fn interface_number(device: &hidapi::DeviceInfo) -> u8 {
    u8::try_from(device.interface_number()).unwrap_or(0)
}

/// The HID interface to open after `chosen` did not open in v2 mode. `interfaces` are the
/// CMSIS-DAP interfaces of the device. `None` stands for any HID interface.
///
/// The v1 and the v2 interface of a probe drive the same target. A probe with several v2
/// interfaces has a target for each of them, so an interface in `selector` is binding there.
pub(super) fn interface_for(
    selector: &UsbSelector,
    chosen: &UsbProbeInfo,
    interfaces: &[UsbProbeInfo],
) -> Option<u8> {
    let v2_interfaces = interfaces.iter().filter(|info| !info.is_hid_interface);
    if chosen.is_hid_interface || (selector.interface.is_some() && v2_interfaces.count() > 1) {
        return chosen.interface;
    }
    let hid = interfaces.iter().find(|info| info.is_hid_interface)?;
    tracing::warn!(
        "Could not open the CMSIS-DAP v2 interface, trying the v1 interface of the probe"
    );
    hid.interface
}

/// The USB devices as nusb lists them, to read the interface strings that hidapi cannot.
///
/// Empty if listing fails.
fn usb_devices() -> Vec<nusb::DeviceInfo> {
    list_usb_devices()
        .map(|devices| devices.collect())
        .unwrap_or_default()
}

/// Whether nusb's view of the device behind `hid` leaves `hid` a candidate CMSIS-DAP interface.
///
/// hidapi cannot read interface strings, so without that view the product string decides alone.
fn hid_interface_qualifies(hid: &hidapi::DeviceInfo, usb_devices: &[nusb::DeviceInfo]) -> bool {
    let Ok(number) = u8::try_from(hid.interface_number()) else {
        return true;
    };
    let Some(device) = usb_devices.iter().find(|device| {
        device.vendor_id() == hid.vendor_id()
            && device.product_id() == hid.product_id()
            // hidapi gives a missing serial as "", nusb as None.
            && device.serial_number().unwrap_or("") == hid.serial_number().unwrap_or("")
    }) else {
        return true;
    };
    let interfaces: Vec<_> = device
        .interfaces()
        .map(|i| (i.interface_number(), i.class(), i.interface_string()))
        .collect();
    let qualifies = hid_may_be_cmsis_dap(&interfaces, number);
    if !qualifies {
        tracing::trace!(
            "HID interface {number} is not named CMSIS-DAP and is not the only candidate"
        );
    }
    qualifies
}

/// Whether HID interface `hid` may be the CMSIS-DAP interface of a device whose interfaces are
/// `interfaces`, each given as its number, class and string.
///
/// The spec has a composite device name its CMSIS-DAP interface. A HID named anything else is
/// taken on the product string alone only while nothing else on the device could be the probe:
/// no second HID, and no interface named CMSIS-DAP. NXP's MCU-Link firmware, for one, has trace,
/// power and serial-bridge HIDs and a product string that says CMSIS-DAP.
fn hid_may_be_cmsis_dap(interfaces: &[(u8, u8, Option<&str>)], hid: u8) -> bool {
    let Some(&(_, _, name)) = interfaces.iter().find(|(number, ..)| *number == hid) else {
        return true;
    };
    match name {
        Some(name) if !is_cmsis_dap(name) => !interfaces.iter().any(|&(number, class, name)| {
            number != hid && (class == USB_CLASS_HID || name.is_some_and(is_cmsis_dap))
        }),
        _ => true,
    }
}

/// Whether hidapi may find the device that `selector` selects: unless nusb lists a matching
/// device, and none of the matching devices has a HID interface. hidapi does not know the USB
/// port, so only a device that nusb lists can match a selector with a USB port.
pub(super) fn may_find_device(selector: &UsbSelector, devices: &[nusb::DeviceInfo]) -> bool {
    // A device for which nusb lists no interfaces matches no interface number.
    let any_interface = UsbSelector {
        interface: None,
        ..selector.clone()
    };
    let mut matching = devices
        .iter()
        .filter(|device| match device.interfaces().next() {
            Some(_) => selector.matches(device),
            None => any_interface.matches(device),
        })
        .peekable();
    match matching.peek() {
        Some(_) => matching.any(may_have_hid_interface),
        None => selector.usb_location.is_none(),
    }
}

/// Whether `device` can have a HID interface. A device for which nusb lists no interfaces can.
fn may_have_hid_interface(device: &nusb::DeviceInfo) -> bool {
    let mut interfaces = device.interfaces().peekable();
    interfaces.peek().is_none() || interfaces.any(|interface| interface.class() == USB_CLASS_HID)
}

/// Attempt to open the device matching `selector` in CMSIS-DAP v1 mode.
///
/// `interface` picks the HID interface when the probe has several.
pub(super) fn open_device(
    selector: &UsbSelector,
    interface: Option<u8>,
) -> Result<(CmsisDapDevice, Option<String>), ProbeCreationError> {
    // If nusb failed or the device didn't support v2, try using hidapi to open in v1 mode.
    let vid = selector.vendor_id;
    let pid = selector.product_id;
    let sn = selector.serial_number.as_deref();

    tracing::debug!(
        "Attempting to open {:04x}:{:04x} in CMSIS-DAP v1 mode",
        vid,
        pid
    );

    // Attempt to open provided VID/PID/SN with hidapi

    let Ok(hid_api) = HidApi::new() else {
        return Err(ProbeCreationError::NotFound);
    };

    let mut device_list = hid_api.device_list();
    let usb_devices = usb_devices();

    // An entry of the probe list always has a serial number, which can be empty.
    if selector.usb_location.is_some() || selector.serial_number.is_some() {
        let any_port = UsbSelector {
            usb_location: None,
            ..selector.clone()
        };
        let identical = usb_devices.iter().filter(|device| any_port.matches(device));
        if identical.count() > 1 {
            return Err(CmsisDapError::IdenticalV1Probes.into());
        }
    }

    // We have to filter manually so that we can check the correct HID interface number.
    // Using HidApi::open() will return the first device which matches PID and VID,
    // which is not always what we want.
    let device_info = device_list
        .find(|info| {
            let mut device_match = info.vendor_id() == vid && info.product_id() == pid;

            if let Some(sn) = sn {
                // `VID:PID:` selects the probe without a serial number.
                device_match &= sn == info.serial_number().unwrap_or("");
            }

            if let Some(interface) = interface {
                device_match &= interface_number(info) == interface;
            }

            device_match && hid_interface_qualifies(info, &usb_devices)
        })
        .ok_or(ProbeCreationError::NotFound)?;

    let Ok(device) = device_info.open_device(&hid_api) else {
        return Err(ProbeCreationError::NotFound);
    };

    match device.get_product_string() {
        Ok(Some(s)) if is_cmsis_dap(&s) => {
            reject_probe_by_version(
                device_info.vendor_id(),
                device_info.product_id(),
                device_info.release_number(),
            )?;
            let report_size = descriptor_report_size(&device)
                .map_or_else(|| hid_report_size(device_info), usize::from);
            Ok((
                CmsisDapDevice::V1 {
                    handle: device,
                    report_size,
                    usb_timeout: DEFAULT_USB_TIMEOUT,
                },
                Some(s),
            ))
        }
        _ => {
            // Return NotFound if this VID:PID was not a valid CMSIS-DAP probe,
            // or if it couldn't be opened, so that other probe modules can
            // attempt to open it instead.
            Err(ProbeCreationError::NotFound)
        }
    }
}

/// The size of the output report in the HID interface's report descriptor.
///
/// Every write has to be exactly this size. On Linux a shorter one reaches the probe as it is,
/// and a probe whose reports span several USB packets gathers several writes into one report.
///
/// Returns `None` if the descriptor cannot be read, or [`output_report_size`] finds no size in it.
fn descriptor_report_size(device: &hidapi::HidDevice) -> Option<u16> {
    let mut descriptor = [0; hidapi::MAX_REPORT_DESCRIPTOR_SIZE];
    let len = device.get_report_descriptor(&mut descriptor).ok()?;
    let size = output_report_size(&descriptor[..len]);
    tracing::debug!("HID report size from the report descriptor: {size:?}");
    size
}

/// The size in bytes of the output report a HID report descriptor describes: the Report Size
/// times the Report Count of every Output item, added up.
///
/// Returns `None` for a descriptor with report IDs or long items, which CMSIS-DAP does not use,
/// and for one that is malformed or gives a size no DAP packet can have.
fn output_report_size(descriptor: &[u8]) -> Option<u16> {
    // Item tags and types: the prefix without its size bits (HID 1.11, 6.2.2).
    const OUTPUT: u8 = 0x90;
    const REPORT_SIZE: u8 = 0x74;
    const REPORT_ID: u8 = 0x84;
    const REPORT_COUNT: u8 = 0x94;
    const PUSH: u8 = 0xA4;
    const POP: u8 = 0xB4;
    const LONG_ITEM: u8 = 0xFE;

    let (mut report_size, mut report_count) = (0u32, 0u32);
    let mut pushed = Vec::new();
    let mut bits = 0u32;
    let mut items = descriptor;
    while let Some((&prefix, rest)) = items.split_first() {
        if prefix == LONG_ITEM {
            return None;
        }
        let (data, rest) = rest.split_at_checked([0, 1, 2, 4][usize::from(prefix & 0x03)])?;
        let mut bytes = [0; 4];
        bytes[..data.len()].copy_from_slice(data);
        let value = u32::from_le_bytes(bytes);
        match prefix & !0x03 {
            REPORT_SIZE => report_size = value,
            REPORT_COUNT => report_count = value,
            REPORT_ID => return None,
            PUSH => pushed.push((report_size, report_count)),
            POP => (report_size, report_count) = pushed.pop()?,
            OUTPUT => bits = bits.checked_add(report_size.checked_mul(report_count)?)?,
            _ => {}
        }
        items = rest;
    }

    u16::try_from(bits.div_ceil(8))
        .ok()
        .filter(|&size| size > 0)
}

/// Manual override of HID report size, for when the report descriptor gives none.
///
/// This is only needed for devices which don't use the default 64 bytes. They don't answer
/// until they have received a whole report, so one that is not on this list can't be opened
/// unless its report descriptor can be read. OpenOCD keeps a list like this too.
fn hid_report_size(device: &hidapi::DeviceInfo) -> usize {
    // EDBG are 512-bytes and don't respond until you give them 512 bytes.
    // The nEDBG on the Curiosity Nano boards also says "EDBG" in its
    // product string ("nEDBG CMSIS-DAP"), but its reports are the usual
    // 64 bytes.
    if device.vendor_id() == 0x03eb
        && let Some(s) = device.product_string()
        && s.starts_with("EDBG")
    {
        tracing::debug!("Overriding packet size to 512 bytes for EDBG device");
        return 512;
    }

    // Default for almost all CMSIS-DAPv1 devices.
    64
}

#[cfg(test)]
mod tests {
    use super::super::USB_CMSIS_DAP_CLASS;
    use super::{USB_CLASS_HID, hid_may_be_cmsis_dap, interface_for, output_report_size};
    use crate::probe::{UsbProbeInfo, UsbSelector};

    const CDC: u8 = 0x02;
    const CDC_DATA: u8 = 0x0A;

    /// An interface's number, class and string.
    type Interface = (u8, u8, Option<&'static str>);

    #[test]
    fn hid_may_be_cmsis_dap_by_interface_names() {
        // NXP's MCU-Link Pro firmware with its SWD jumper fitted.
        let mcu_link_pro = [
            (0, USB_CLASS_HID, Some("MCU-LINK NXP POWER")),
            (1, CDC, Some("VCOM")),
            (2, CDC_DATA, Some("VCOM")),
            (3, CDC, Some("VCOM2")),
            (4, CDC_DATA, Some("VCOM2")),
            (5, USB_CLASS_HID, Some("LPCSIO")),
        ];
        // NXP's MCU-Link firmware: a v2 interface and a trace HID.
        let mcu_link = [
            (
                0,
                USB_CMSIS_DAP_CLASS,
                Some("MCU-LINK (r0FB) CMSIS-DAP V3.172"),
            ),
            (1, USB_CLASS_HID, Some("MCU-LINK NXP TRACE")),
            (2, CDC, Some("VCOM")),
            (3, CDC_DATA, Some("VCOM")),
        ];
        // The LPC-Link2's HIDs, as OpenOCD's interface-zero quirk for it lists them.
        let lpc_link2 = [
            (0, USB_CLASS_HID, Some("LPC-LINK2 CMSIS-DAP V5.224")),
            (1, CDC, None),
            (2, CDC_DATA, None),
            (3, USB_CLASS_HID, Some("LPCSIO")),
            (4, USB_CLASS_HID, Some("LPC-LINK2 DATA PORT")),
        ];
        let lone_hid = [
            (0, USB_CLASS_HID, Some("HID Interface")),
            (1, CDC, Some("VCOM")),
            (2, CDC_DATA, None),
        ];
        let unnamed_hid = [(0, USB_CLASS_HID, None), (1, USB_CLASS_HID, Some("LPCSIO"))];

        let cases: &[(&str, &[Interface], u8, bool)] = &[
            ("MCU-Link Pro power HID", &mcu_link_pro, 0, false),
            ("MCU-Link Pro serial-bridge HID", &mcu_link_pro, 5, false),
            ("MCU-Link trace HID", &mcu_link, 1, false),
            ("LPC-Link2 CMSIS-DAP HID", &lpc_link2, 0, true),
            ("LPC-Link2 serial-bridge HID", &lpc_link2, 3, false),
            ("LPC-Link2 data-port HID", &lpc_link2, 4, false),
            ("lone HID", &lone_hid, 0, true),
            ("unnamed HID", &unnamed_hid, 0, true),
        ];
        for (name, interfaces, hid, expected) in cases {
            assert_eq!(hid_may_be_cmsis_dap(interfaces, *hid), *expected, "{name}");
        }
    }

    #[test]
    fn v1_replaces_only_the_v2_interface_of_the_same_target() {
        let interface = |number, is_hid_interface| UsbProbeInfo {
            vendor_id: 0x0d28,
            product_id: 0x0204,
            serial_number: None,
            interface: Some(number),
            is_hid_interface,
            usb_location: None,
            target_interface: None,
        };
        let (v2_a, v2_b, v1) = (interface(0, false), interface(1, false), interface(4, true));

        let selector = |interface| UsbSelector {
            vendor_id: 0x0d28,
            product_id: 0x0204,
            interface,
            serial_number: None,
            usb_location: None,
        };
        let (any, first, second) = (selector(None), selector(Some(0)), selector(Some(1)));

        let one_target = [v2_a.clone(), v1.clone()];
        assert_eq!(interface_for(&first, &v2_a, &one_target), Some(4));
        assert_eq!(interface_for(&selector(Some(4)), &v1, &one_target), Some(4));

        let two_targets = [v2_a.clone(), v2_b.clone(), v1];
        assert_eq!(interface_for(&first, &v2_a, &two_targets), Some(0));
        assert_eq!(interface_for(&second, &v2_b, &two_targets), Some(1));
        assert_eq!(interface_for(&any, &v2_a, &two_targets), Some(4));
    }

    /// A vendor-defined descriptor in the shape of TinyUSB's `TUD_HID_REPORT_DESC_GENERIC_INOUT`,
    /// with `items` inside its application collection.
    fn generic(items: &[&[u8]]) -> Vec<u8> {
        let mut descriptor = vec![0x06, 0x00, 0xff, 0x09, 0x01, 0xa1, 0x01];
        descriptor.extend(items.concat());
        descriptor.push(0xc0);
        descriptor
    }

    const IN_64: &[u8] = &[
        0x09, 0x02, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x40, 0x81, 0x02,
    ];
    const OUT_64: &[u8] = &[
        0x09, 0x03, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x40, 0x91, 0x02,
    ];
    /// The Report Count of 512 takes a two-byte item.
    const OUT_512: &[u8] = &[
        0x09, 0x03, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x96, 0x00, 0x02, 0x91, 0x02,
    ];
    const REPORT_ID_1: &[u8] = &[0x85, 0x01];
    /// Output after a Pop uses the Report Count from before the Push.
    const PUSH_POP: &[u8] = &[
        0x75, 0x08, 0x95, 0x40, 0xa4, 0x96, 0x00, 0x02, 0x09, 0x02, 0x81, 0x02, 0xb4, 0x09, 0x03,
        0x91, 0x02,
    ];
    const LONG_ITEM: &[u8] = &[0xfe, 0x01, 0x10, 0x00];
    /// One byte more than a DAP packet can hold.
    const OUT_HUGE: &[u8] = &[0x75, 0x08, 0x97, 0x00, 0x00, 0x01, 0x00, 0x91, 0x02];
    /// An Output item of nearly 2^64 bits.
    const OUT_MUL_OVERFLOW: &[u8] = &[
        0x77, 0xff, 0xff, 0xff, 0xff, 0x97, 0xff, 0xff, 0xff, 0xff, 0x91, 0x02,
    ];
    /// Two Output items of nearly 2^32 bits each.
    const OUT_ADD_OVERFLOW: &[u8] = &[0x76, 0xff, 0xff, 0x96, 0xff, 0xff, 0x91, 0x02, 0x91, 0x02];

    #[test]
    fn output_report_size_of_descriptors() {
        // Ends inside the Output item, which is missing its data byte.
        let truncated = generic(&[IN_64, OUT_64]);
        let truncated = truncated[..truncated.len() - 2].to_vec();
        let cases: &[(&str, Vec<u8>, Option<u16>)] = &[
            ("64-byte reports", generic(&[IN_64, OUT_64]), Some(64)),
            ("bigger output", generic(&[IN_64, OUT_512]), Some(512)),
            ("report ID", generic(&[REPORT_ID_1, IN_64, OUT_64]), None),
            ("no output report", generic(&[IN_64]), None),
            ("truncated item", truncated, None),
            ("push and pop", generic(&[PUSH_POP]), Some(64)),
            ("long item", generic(&[LONG_ITEM, IN_64, OUT_64]), None),
            ("too big for a packet", generic(&[OUT_HUGE]), None),
            ("product overflow", generic(&[OUT_MUL_OVERFLOW]), None),
            ("sum overflow", generic(&[OUT_ADD_OVERFLOW]), None),
        ];
        for (name, descriptor, expected) in cases {
            assert_eq!(output_report_size(descriptor), *expected, "{name}");
        }
    }
}
