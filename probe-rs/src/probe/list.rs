//! Listing probes of various types.

use crate::probe::{
    DebugProbeError, DebugProbeInfo, DebugProbeSelector, Probe, ProbeCreationError,
};

use super::DRIVERS;
use super::usb_util::DeviceSnapshot;

/// Whether the current process can access a listed probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Accessibility {
    /// The probe can be accessed.
    #[default]
    Accessible,
    /// The probe was found but the current user is not allowed to access it.
    PermissionDenied,
}

/// A probe found during listing, together with whether it can be accessed.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeListItem {
    /// The probe that was found.
    pub info: DebugProbeInfo,
    /// Whether the current process can access the probe's underlying device.
    pub accessibility: Accessibility,
}

impl ProbeListItem {
    /// Creates a list item for a probe that is accessible.
    pub fn accessible(info: DebugProbeInfo) -> Self {
        Self {
            info,
            accessibility: Accessibility::Accessible,
        }
    }

    /// Whether both entries are certain to be the same target.
    ///
    /// Identical probes that cannot be told apart have the same
    /// [`target_selector`](DebugProbeInfo::target_selector), but this returns `false` for them.
    pub fn is_same_target(&self, other: &Self) -> bool {
        is_same_target_selector(&self.info.target_selector(), &other.info.target_selector())
    }
}

/// Collects the entries of each target, which several drivers can list. Targets keep the order of
/// their first entry.
///
/// Identical probes that cannot be told apart are a group each, so that a single group is always a
/// single target. See [`ProbeListItem::is_same_target`].
pub fn group_by_target(list: Vec<ProbeListItem>) -> Vec<Vec<ProbeListItem>> {
    let mut groups: Vec<(DebugProbeSelector, Vec<ProbeListItem>)> = Vec::new();
    for item in list {
        let target = item.info.target_selector();
        let group = groups
            .iter_mut()
            .find(|(other, _)| is_same_target_selector(other, &target));
        match group {
            Some((_, group)) => group.push(item),
            None => groups.push((target, vec![item])),
        }
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

/// Whether two [`target_selector`](DebugProbeInfo::target_selector)s are certain to be the same
/// target.
fn is_same_target_selector(a: &DebugProbeSelector, b: &DebugProbeSelector) -> bool {
    is_one_probe(a) && a == b
}

/// Whether only one listed probe can have the target `target`.
fn is_one_probe(target: &DebugProbeSelector) -> bool {
    let DebugProbeSelector::Usb(usb) = target else {
        return true;
    };
    usb.usb_location.is_some() || usb.serial_number.as_ref().is_some_and(|s| !s.is_empty())
}

/// Returns whether the current process can access the USB probe backed by the given device.
///
/// On platforms other than Linux this always returns [`Accessibility::Accessible`].
pub fn usb_probe_accessibility(device: &nusb::DeviceInfo) -> Accessibility {
    #[cfg(target_os = "linux")]
    let accessibility = {
        let path = linux::usbfs_node_path(device.busnum(), device.device_address());
        device_node_accessibility(&path)
    };
    #[cfg(not(target_os = "linux"))]
    let accessibility = {
        let _ = device;
        Accessibility::Accessible
    };
    accessibility
}

/// Returns whether the current process can access the probe reached through the given device node.
///
/// Use this for probes opened through a filesystem path, such as a serial port.
/// On platforms other than Linux this always returns [`Accessibility::Accessible`].
pub fn device_node_accessibility(path: &str) -> Accessibility {
    #[cfg(target_os = "linux")]
    {
        if !linux::can_access(path) {
            return Accessibility::PermissionDenied;
        }
    }
    let _ = path;
    Accessibility::Accessible
}

/// Struct to list all attached debug probes
#[derive(Debug)]
pub struct Lister {
    lister: Box<dyn ProbeLister>,
}

impl Lister {
    /// Create a new lister with the default lister implementation.
    pub fn new() -> Self {
        Self {
            lister: Box::new(AllProbesLister::new()),
        }
    }

    /// Create a new lister with a custom lister implementation.
    pub fn with_lister(lister: Box<dyn ProbeLister>) -> Self {
        Self { lister }
    }

    /// Try to open a probe using the given selector
    pub fn open(&self, selector: impl Into<DebugProbeSelector>) -> Result<Probe, DebugProbeError> {
        self.lister.open(&selector.into())
    }

    /// List all available debug probes
    pub fn list_all(&self) -> Vec<DebugProbeInfo> {
        self.list(None)
    }

    /// List probes found by the lister, with optional filtering.
    pub fn list(&self, selector: Option<&DebugProbeSelector>) -> Vec<DebugProbeInfo> {
        self.lister.list(selector)
    }

    /// List all available debug probes, annotating each with whether it can be accessed.
    pub fn list_all_with_access(&self) -> Vec<ProbeListItem> {
        self.list_with_access(None)
    }

    /// List probes with optional filtering, annotating each with whether it can be accessed.
    ///
    /// Probes that cannot be accessed are still included, marked
    /// [`Accessibility::PermissionDenied`].
    pub fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
        self.lister.list_with_access(selector)
    }
}

impl Default for Lister {
    fn default() -> Self {
        Self::new()
    }
}

/// Trait for a probe lister implementation.
///
/// This trait can be used to implement custom probe listers.
pub trait ProbeLister: std::fmt::Debug {
    /// Try to open a probe using the given selector
    fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError>;

    /// List probes found by the lister, annotating each with whether it can be accessed.
    fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem>;

    /// Lists the probes of each selector, like [`list_with_access`](Self::list_with_access), and
    /// returns one list for each selector, in the same order.
    fn list_many_with_access(
        &self,
        selectors: &[Option<&DebugProbeSelector>],
    ) -> Vec<Vec<ProbeListItem>> {
        let list = |selector: &Option<_>| self.list_with_access(*selector);
        selectors.iter().map(list).collect()
    }

    /// List probes found by the lister, with optional filtering.
    fn list(&self, selector: Option<&DebugProbeSelector>) -> Vec<DebugProbeInfo> {
        self.list_with_access(selector)
            .into_iter()
            .map(|item| item.info)
            .collect()
    }

    /// List all probes found by the lister.
    fn list_all(&self) -> Vec<DebugProbeInfo> {
        self.list(None)
    }
}

/// Default lister implementation that includes all built-in probe drivers.
#[derive(Debug, PartialEq, Eq)]
pub struct AllProbesLister;

impl ProbeLister for AllProbesLister {
    fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
        let mut open_error = None;
        let mut fallback_error = ProbeCreationError::NotFound;
        let _snapshot = DeviceSnapshot::take();

        for probe_ctor in DRIVERS.read().iter() {
            match probe_ctor.open(selector) {
                Ok(link) => return Ok(Probe::from_specific_probe(link)),
                Err(DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::NotFound)) => {}
                Err(DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::CouldNotOpen)) => {
                    fallback_error = ProbeCreationError::CouldNotOpen;
                }
                Err(e) => open_error = Some(e),
            };
        }

        Err(open_error.unwrap_or(DebugProbeError::ProbeCouldNotBeCreated(fallback_error)))
    }

    fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
        let _snapshot = DeviceSnapshot::take();
        list_with_drivers(selector)
    }

    /// Scans the USB devices once, so all lists show the same devices.
    fn list_many_with_access(
        &self,
        selectors: &[Option<&DebugProbeSelector>],
    ) -> Vec<Vec<ProbeListItem>> {
        let _snapshot = DeviceSnapshot::take();
        let list = |selector: &Option<_>| list_with_drivers(*selector);
        selectors.iter().map(list).collect()
    }
}

fn list_with_drivers(selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
    let mut list = vec![];
    for driver in DRIVERS.read().iter() {
        list.extend(driver.list_probes_filtered(selector));
    }
    group_by_target(list).into_iter().flatten().collect()
}

impl Default for AllProbesLister {
    fn default() -> Self {
        Self::new()
    }
}

impl AllProbesLister {
    /// Create a new lister with all built-in probe drivers.
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "linux")]
mod linux {
    /// Builds the usbfs device node path for a bus/device number pair.
    pub(super) fn usbfs_node_path(busnum: u8, device_address: u8) -> String {
        format!("/dev/bus/usb/{busnum:03}/{device_address:03}")
    }

    /// Returns whether the current process can read and write the given device node.
    ///
    /// This reflects the permissions and ACLs actually applied to the node, so it is
    /// agnostic to how they got there (udev rule, group mode, `uaccess`, ...).
    pub(super) fn can_access(path: &str) -> bool {
        use nix::unistd::{AccessFlags, access};
        // access(2) with R_OK|W_OK checks the real uid/gid against the node's perms and ACLs.
        access(path, AccessFlags::R_OK | AccessFlags::W_OK).is_ok()
    }

    #[cfg(test)]
    mod tests {
        use super::usbfs_node_path;

        #[test]
        fn node_path_is_zero_padded() {
            assert_eq!(usbfs_node_path(1, 5), "/dev/bus/usb/001/005");
            assert_eq!(usbfs_node_path(12, 127), "/dev/bus/usb/012/127");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{io::ErrorKind, net::TcpListener};

    use super::{AllProbesLister, ProbeListItem, ProbeLister, group_by_target};
    use crate::probe::{DebugProbeInfo, ProbeTransport, UsbLocation, fake_probe::FakeProbeFactory};

    #[test]
    fn a_serial_number_never_names_an_address() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();

        for prefix in [
            "0000:0000:",
            "0000:0001:",
            "1d50:6018:",
            "20b7:9db1:tcp:",
            "0483:3748:tcp:",
        ] {
            let selector = format!("{prefix}{address}").parse().unwrap();

            assert!(AllProbesLister::new().open(&selector).is_err());
            let connection = listener.accept().map_err(|error| error.kind());
            assert!(
                matches!(connection, Err(ErrorKind::WouldBlock)),
                "{selector} connected"
            );

            let listed = AllProbesLister::new().list(Some(&selector));
            assert!(
                listed
                    .iter()
                    .all(|probe| matches!(probe.transport, ProbeTransport::Usb(_))),
                "{selector} listed {listed:?}"
            );
        }
    }

    fn probe(serial: Option<&str>, interface: Option<u8>) -> DebugProbeInfo {
        let serial = serial.map(str::to_string);
        DebugProbeInfo::new(
            "probe",
            0x0451,
            0xbef3,
            serial,
            &FakeProbeFactory,
            interface,
            false,
        )
    }

    /// The serial number and the interface of each entry, by target.
    fn grouped<const N: usize>(probes: [DebugProbeInfo; N]) -> Vec<Vec<(String, Option<u8>)>> {
        let list = probes.map(ProbeListItem::accessible).to_vec();
        let entry = |item: ProbeListItem| {
            let ProbeTransport::Usb(usb) = item.info.transport else {
                unreachable!()
            };
            (usb.serial_number.unwrap_or_default(), usb.interface)
        };
        group_by_target(list)
            .into_iter()
            .map(|group| group.into_iter().map(entry).collect())
            .collect()
    }

    #[test]
    fn entries_of_one_target_are_a_group() {
        let grouped = grouped([
            probe(Some("A"), Some(2)),
            probe(Some("B"), Some(2)),
            probe(Some("A"), Some(5)),
        ]);
        let entry = |serial: &str, interface| (serial.to_owned(), Some(interface));
        assert_eq!(
            grouped,
            [vec![entry("A", 2), entry("A", 5)], vec![entry("B", 2)]]
        );
    }

    #[test]
    fn probes_that_look_the_same_are_not_a_group() {
        // Without a serial number or a USB location, two probes can't be told apart.
        assert_eq!(grouped([probe(None, None), probe(None, None)]).len(), 2);

        let on_port = |serial, port| {
            let location = UsbLocation {
                bus: "1".to_string(),
                ports: vec![port],
            };
            probe(serial, None).with_usb_location(Some(location))
        };
        let (a, unread) = (Some("A"), None);
        assert_eq!(grouped([on_port(a, 1), on_port(a, 2)]).len(), 2);
        assert_eq!(grouped([on_port(a, 1), on_port(a, 1)]).len(), 1);
        assert_eq!(grouped([on_port(a, 1), on_port(unread, 1)]).len(), 1);
    }

    #[test]
    fn each_target_of_a_probe_is_a_group() {
        let target = |interface| {
            let mut probe = probe(Some("A"), Some(interface));
            let ProbeTransport::Usb(usb) = &mut probe.transport else {
                unreachable!()
            };
            usb.target_interface = Some(interface);
            probe
        };
        assert_eq!(grouped([target(0), target(1)]).len(), 2);
    }
}
