//! The devices of the configuration file, and the virtual devices: each listed selector of a connected
//! probe with default settings, named after that selector.

use std::{collections::BTreeMap, iter, sync::Arc};

use probe_rs::probe::{
    DebugProbeError, DebugProbeInfo, DebugProbeSelector, Probe,
    list::{ProbeListItem, ProbeLister, group_by_target},
};
use serde::{Deserialize, Serialize};

use crate::rpc::functions::ProbeAccess;
use crate::util::common_options::OperationError;
use crate::util::device_config::DeviceConfig;

/// The devices of the configuration file, keyed by name. A device with the name of a virtual device
/// replaces it.
///
/// ```toml
/// [devices.nucleo-f429zi]
/// probe = "0483:374b:0670FF495254707867252236"
///
/// [devices.microbit-shelf-2]
/// probe = "0d28:0204"
/// speed = 4000
///
/// [devices.esp-prog]
/// probe = "0403:6010"
///
/// [devices.esp-prog.driver]
/// type = "ftdi"
/// uart = "b"
/// uart_reset = "esp"
///
/// [devices.custom-ft232h]
/// probe = "0403:6014"
///
/// [devices.custom-ft232h.driver]
/// type = "ftdi"
/// swd = { wiring = "direct" }
/// reset = { pin = "c6", active = "low" }
/// ```
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Devices(BTreeMap<String, DeviceConfig>);

#[cfg(feature = "remote")]
impl Devices {
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
}

/// Selects devices, see [`DeviceFinder::find`].
#[derive(Debug, Default, Clone)]
pub struct DeviceQuery {
    /// As `--probe` takes it: the [`Device::device_name`], or a selector if no device has the name.
    pub name: Option<String>,
    /// Limits the query to this probe. `name` is then no selector.
    pub probe: Option<DebugProbeSelector>,
}

/// A device with a connected probe.
#[derive(Debug, Clone)]
pub struct Device {
    /// The name in the configuration file. `None` for a virtual device.
    pub name: Option<String>,
    /// Its `probe` can match several probes. [`probe`](Self::probe) is the connected one.
    pub config: DeviceConfig,
    /// The ways to reach the target, the preferred one first. Never empty.
    entries: Vec<ProbeListItem>,
}

impl Device {
    fn new(named: Option<(&String, &DeviceConfig)>, entries: Vec<ProbeListItem>) -> Self {
        let (name, config) = named.unzip();
        let default = || DeviceConfig::new(DebugProbeSelector::from(&entries[0].info));
        Self {
            name: name.cloned(),
            config: config.cloned().unwrap_or_else(default),
            entries,
        }
    }

    pub fn entries(&self) -> &[ProbeListItem] {
        &self.entries
    }

    /// The probe as its preferred driver lists it.
    pub fn probe(&self) -> &DebugProbeInfo {
        &self.entries[0].info
    }

    /// The name of the device. A virtual device has its exact selector as its name.
    pub fn device_name(&self) -> String {
        let name = self.name.clone();
        name.unwrap_or_else(|| self.probe().transport.to_string())
    }

    /// Whether the name of the device is its exact selector.
    fn is_bare_probe(&self) -> bool {
        self.device_name() == self.probe().transport.to_string()
    }

    /// Selects this device and no other.
    pub fn query(&self) -> DeviceQuery {
        DeviceQuery {
            name: Some(self.device_name()),
            probe: Some(DebugProbeSelector::from(self.probe())),
        }
    }
}

/// Returns one device for each driver that lists a probe, so that the user can choose the driver.
pub fn list_entries(devices: Vec<Device>) -> Vec<Device> {
    let mut list = Vec::new();
    for mut device in devices {
        let others = device.entries.split_off(1);
        let others = others.into_iter().map(|entry| Device {
            name: device.name.clone(),
            config: device.config.clone(),
            entries: vec![entry],
        });
        let others = others.collect::<Vec<_>>();
        list.push(device);
        list.extend(others);
    }
    list
}

/// Finds and opens the devices that `access` allows.
#[derive(Clone, Debug)]
pub struct DeviceFinder {
    lister: Arc<dyn ProbeLister + Send + Sync>,
    devices: Arc<Devices>,
    access: ProbeAccess,
}

impl DeviceFinder {
    pub fn new(
        lister: Arc<dyn ProbeLister + Send + Sync>,
        devices: Arc<Devices>,
        access: ProbeAccess,
    ) -> Self {
        Self {
            lister,
            devices,
            access,
        }
    }

    pub fn with_access(self, access: ProbeAccess) -> Self {
        Self { access, ..self }
    }

    /// Returns all configured and virtual devices with a connected probe.
    pub fn list(&self) -> Vec<Device> {
        self.candidates(None)
    }

    /// Returns the devices that `query` selects: a configured device once for each target that it
    /// matches, and each virtual device once. A selector with a serial number selects the bare probe,
    /// unless it leaves several targets. An empty query leaves out the virtual devices on the
    /// targets of configured devices.
    pub fn find(&self, query: &DeviceQuery) -> Vec<Device> {
        let Some(name) = &query.name else {
            let mut found = self.candidates(query.probe.as_ref());
            if query.probe.is_none() {
                let configured = found.iter().filter(|device| device.name.is_some());
                let configured = configured.cloned().collect::<Vec<_>>();
                found.retain(|device| {
                    let is_same = |other: &Device| is_same_target(&other.entries, &device.entries);
                    device.name.is_some() || !configured.iter().any(is_same)
                });
            }
            return found;
        };
        let configured = self.devices.0.get(name);
        let is_allowed = |device: &DeviceConfig| self.access.allows(Some(name), &device.probe);
        let is_exact = query.probe.is_some() || configured.is_some_and(is_allowed);
        let selector = name.parse().ok().filter(|_| !is_exact);

        let mut found = self.candidates(query.probe.as_ref().or(selector.as_ref()));
        let is_named = |device: &Device| device.device_name() == *name;
        if selector.is_none() || found.iter().any(is_named) {
            found.retain(is_named);
        } else if selector.as_ref().is_some_and(names_probe) {
            let bare = found.iter().filter(|device| device.is_bare_probe());
            let bare = bare.cloned().collect::<Vec<_>>();
            let is_first_target = |d: &Device| is_same_target(&bare[0].entries, &d.entries);
            if !bare.is_empty() && bare.iter().all(is_first_target) {
                found = bare;
            }
        }
        found
    }

    /// The name and the selector of each device that `access` allows but that has no connected
    /// probe. `found` is the result of [`list`](Self::list).
    pub fn not_connected(&self, found: &[Device]) -> Vec<(&String, &DebugProbeSelector)> {
        let is_found = |name: &String| {
            found
                .iter()
                .any(|device| device.name.as_ref() == Some(name))
        };
        let devices = self.devices.0.iter().map(|(name, d)| (name, &d.probe));
        devices
            .filter(|(name, probe)| !is_found(name) && self.access.allows(Some(name), probe))
            .collect()
    }

    /// The reason why `query` selects no device. A device that `access` does not allow is unknown, so
    /// that a client cannot learn its name.
    pub fn not_found(&self, query: &DeviceQuery) -> OperationError {
        let Some(name) = query.name.clone() else {
            return OperationError::NoProbesFound;
        };
        let device = self.devices.0.get(&name);
        if device.is_some_and(|device| self.access.allows(Some(&name), &device.probe)) {
            OperationError::DeviceNotConnected { name }
        } else if name.parse::<DebugProbeSelector>().is_ok() {
            OperationError::NoProbesFound
        } else {
            OperationError::UnknownDevice { name }
        }
    }

    /// Returns the configured and the virtual devices on the probes that `selector` selects.
    fn candidates(&self, selector: Option<&DebugProbeSelector>) -> Vec<Device> {
        // Drivers list some probes only for a selector, for example a probe reached over TCP.
        let of_devices = self.devices.0.values().map(|device| Some(&device.probe));
        let selectors = iter::once(selector).chain(of_devices).collect::<Vec<_>>();
        let mut lists = self.lister.list_many_with_access(&selectors).into_iter();
        let selected = group_by_target(lists.next().unwrap_or_default());

        let mut found = Vec::new();
        for (named, mut list) in self.devices.0.iter().zip(lists) {
            let is_allowed = |entry: &ProbeListItem| self.allows(Some(named.0.as_str()), entry);
            list.retain(is_allowed);
            for mut entries in group_by_target(list) {
                let same_target = selected
                    .iter()
                    .find(|other| is_same_target(other, &entries))
                    .cloned();
                entries.retain(|entry| selector.is_none_or(|s| s.matches_probe(&entry.info)));
                // A driver can list the probe without its interface if the device does not name one.
                if entries.is_empty() && !names_interface(&named.1.probe) {
                    entries = same_target.unwrap_or_default();
                    entries.retain(is_allowed);
                }
                if !entries.is_empty() {
                    found.push(Device::new(Some(named), entries));
                }
            }
        }
        // Each driver of a probe has its own selector, and so its own virtual device.
        let virtual_devices = selected
            .into_iter()
            .flatten()
            .filter(|entry| self.allows(None, entry))
            .map(|entry| Device::new(None, vec![entry]));
        found.extend(
            virtual_devices.filter(|device| !self.devices.0.contains_key(&device.device_name())),
        );
        found
    }

    fn allows(&self, name: Option<&str>, entry: &ProbeListItem) -> bool {
        let selector = DebugProbeSelector::from(&entry.info);
        self.access.allows(name, &selector)
    }

    /// Opens `device` with its settings. Set the command line options after this.
    pub fn open(&self, device: &Device) -> Result<Probe, DebugProbeError> {
        let selector = DebugProbeSelector::from(device.probe());
        let mut probe = self.lister.open(&selector)?;
        if let Some(name) = &device.name {
            tracing::info!(
                "Using the settings of the device '{name}': {:?}",
                device.config
            );
        } else {
            let configured = self.devices.0.iter();
            for (name, _) in configured.filter(|(_, d)| d.probe.matches_probe(device.probe())) {
                tracing::info!(
                    "Using default settings, not the settings of the device '{name}', which has \
                     the same probe"
                );
            }
        }
        device.config.apply(&mut probe)?;
        Ok(probe)
    }

    /// Whether the probe of `device` is still in the probe list.
    pub fn is_listed(&self, device: &Device) -> bool {
        let selector = DebugProbeSelector::from(device.probe());
        !self.lister.list(Some(&selector)).is_empty()
    }
}

/// Whether `selector` selects one probe, and not every probe of a type.
fn names_probe(selector: &DebugProbeSelector) -> bool {
    !matches!(selector, DebugProbeSelector::Usb(usb) if usb.serial_number.is_none())
}

fn names_interface(selector: &DebugProbeSelector) -> bool {
    matches!(selector, DebugProbeSelector::Usb(usb) if usb.interface.is_some())
}

/// Whether two groups of [`group_by_target`] are the same target. Identical probes cannot be told
/// apart, so their groups are the same target only if they share an entry.
fn is_same_target(a: &[ProbeListItem], b: &[ProbeListItem]) -> bool {
    a[0].is_same_target(&b[0]) || a.iter().any(|entry| b.contains(entry))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use probe_rs::probe::ProbeCreationError;

    use figment2::Figment;
    use figment2::providers::{Format as _, Toml};
    use probe_rs::integration::{FakeProbe, FakeProbeFactory};
    use probe_rs::probe::{ProbeTransport, UsbLocation};

    /// Lists these probes, but interface 9 only for a selector with an interface. Opens those that do
    /// not have interface 2.
    #[derive(Debug)]
    struct ListLister(Vec<DebugProbeInfo>);

    impl ProbeLister for ListLister {
        fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
            if matches!(selector, DebugProbeSelector::Usb(usb) if usb.interface == Some(2)) {
                return Err(ProbeCreationError::CouldNotOpen.into());
            }
            Ok(FakeProbe::new().into_probe())
        }

        fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
            let is_selected = |probe: &&DebugProbeInfo| match selector {
                Some(selector) if names_interface(selector) => selector.matches_probe(probe),
                _ => {
                    let is_match = selector.is_none_or(|s| s.matches_probe(probe));
                    is_match && interface_of(probe) != Some(9)
                }
            };
            let selected = self.0.iter().filter(is_selected).cloned();
            selected.map(ProbeListItem::accessible).collect()
        }
    }

    /// A probe with the serial number `serial_number` on port `usb_port` of bus 1.
    pub(crate) fn probe(product_id: u16, serial_number: &str, usb_port: u8) -> DebugProbeInfo {
        let location = UsbLocation {
            bus: "001".to_owned(),
            ports: vec![usb_port],
        };
        DebugProbeInfo::new(
            "Mock probe",
            0x12,
            product_id,
            Some(serial_number.to_owned()),
            &FakeProbeFactory,
            None,
            false,
        )
        .with_usb_location(Some(location))
    }

    pub(crate) fn with_interface(mut probe: DebugProbeInfo, interface: u8) -> DebugProbeInfo {
        let ProbeTransport::Usb(usb) = &mut probe.transport else {
            unreachable!()
        };
        usb.interface = Some(interface);
        probe
    }

    fn interface_of(probe: &DebugProbeInfo) -> Option<u8> {
        let ProbeTransport::Usb(usb) = &probe.transport else {
            unreachable!()
        };
        usb.interface
    }

    fn parse(devices: &str) -> Result<Devices, Box<figment2::Error>> {
        Figment::from(Toml::string(devices))
            .extract()
            .map_err(Box::new)
    }

    pub(crate) fn finder(probes: Vec<DebugProbeInfo>, devices: &str) -> DeviceFinder {
        let devices = Arc::new(parse(devices).unwrap());
        DeviceFinder::new(Arc::new(ListLister(probes)), devices, ProbeAccess::All)
    }

    /// The query of `--probe text`.
    fn query(text: &str) -> DeviceQuery {
        DeviceQuery {
            name: (!text.is_empty()).then(|| text.to_owned()),
            probe: None,
        }
    }

    /// The names of the devices that `--probe text` selects, `-` for a virtual device.
    fn find(finder: &DeviceFinder, text: &str) -> Vec<String> {
        let found = finder.find(&query(text)).into_iter();
        found
            .map(|device| device.name.unwrap_or("-".to_owned()))
            .collect()
    }

    #[test]
    fn each_matching_device_and_the_bare_probe_are_found() {
        let probes = vec![probe(1, "A", 1), probe(1, "B", 2), probe(2, "C", 3)];
        let devices = "one.probe = \"0012:0001:A\"\nany.probe = \"0012:0001\"";
        let finder = finder(probes, devices);

        assert_eq!(find(&finder, ""), ["any", "any", "one", "-"]);
        assert_eq!(find(&finder, "0012:0001"), ["any", "any", "one", "-", "-"]);
        assert_eq!(find(&finder, "0012:0002"), ["-"]);
        assert_eq!(find(&finder, "one"), ["one"]);
        assert_eq!(find(&finder, "any"), ["any", "any"]);
        assert!(find(&finder, "other").is_empty());
    }

    #[test]
    fn a_selector_with_a_serial_number_selects_the_bare_probe() {
        let board = with_interface(probe(1, "AB", 1), 5);
        let finder = finder(vec![board], "board.probe = \"0012:0001\"");

        // "AB" in hex.
        for exact in ["0012:0001-5:AB", "0012:0001:AB", "0012:0001:4142"] {
            assert_eq!(find(&finder, exact), ["-"], "{exact}");
        }
        for short in ["0012:0001", "0012:0001-5"] {
            assert_eq!(find(&finder, short), ["board", "-"], "{short}");
        }
    }

    #[test]
    fn a_serial_number_selects_the_replacement_of_a_virtual_device() {
        let board = with_interface(probe(1, "A", 1), 5);
        let devices = "\"0012:0001-5:A\".probe = \"0012:0001-5:A\"\nany.probe = \"0012:0001\"";
        let finder = finder(vec![board], devices);

        assert_eq!(find(&finder, "0012:0001:A"), ["0012:0001-5:A"]);
    }

    #[test]
    fn a_serial_number_with_several_targets_selects_every_device() {
        let targets = [5, 7].map(|interface| {
            let mut probe = with_interface(probe(1, "A", 1), interface);
            let ProbeTransport::Usb(usb) = &mut probe.transport else {
                unreachable!()
            };
            usb.target_interface = Some(interface);
            probe
        });
        let finder = finder(targets.to_vec(), "five.probe = \"0012:0001-5\"");

        assert_eq!(find(&finder, "0012:0001:A"), ["five", "-", "-"]);
        assert_eq!(find(&finder, "0012:0001-7:A"), ["-"]);
    }

    #[test]
    fn only_an_allowed_name_of_the_configuration_file_is_not_connected() {
        let devices = "one.probe = \"0012:0001\"\ntwo.probe = \"0012:0002\"";
        let allow = "0012:0001".to_owned().try_into().unwrap();
        let finder = finder(vec![], devices).with_access(ProbeAccess::Allow(vec![allow]));

        let reason = |text| finder.not_found(&query(text));
        assert!(matches!(
            reason("one"),
            OperationError::DeviceNotConnected { .. }
        ));
        for name in ["two", "other"] {
            assert!(matches!(reason(name), OperationError::UnknownDevice { .. }));
        }
        assert!(matches!(reason("0012:0002"), OperationError::NoProbesFound));
    }

    #[test]
    fn a_device_with_the_name_of_a_virtual_device_replaces_it() {
        let probes = vec![probe(1, "A", 1), probe(1, "B", 2)];
        let exact = "\"0012:0001:A\" = { probe = \"0012:0001:A\", speed = 1234 }";
        let devices = format!("{exact}\nany.probe = \"0012:0001\"");

        assert_eq!(
            find(&finder(probes.clone(), exact), "0012:0001"),
            ["0012:0001:A", "-"]
        );
        assert_eq!(
            find(&finder(probes, &devices), "0012:0001:A"),
            ["0012:0001:A"]
        );
    }

    #[test]
    fn a_found_device_can_be_found_again() {
        let [first, second] = [2, 5].map(|interface| with_interface(probe(1, "A", 1), interface));
        let probes = vec![first, second, probe(1, "B", 2)];
        let any = "any.probe = \"0012:0001\"";
        let replace_first = "\"0012:0001-2:A\".probe = \"0012:0001-2:A\"";
        let replace_second = "\"0012:0001-5:A\".probe = \"0012:0001-5:A\"";

        for (devices, count) in [(any, 6), (replace_first, 3), (replace_second, 3)] {
            let finder = finder(probes.clone(), devices);
            let choices = list_entries(finder.list());
            assert_eq!(choices.len(), count, "{devices}");
            for choice in choices {
                let found = finder.find(&choice.query());
                assert_eq!(found.len(), 1, "{devices}");
                assert_eq!(found[0].name, choice.name);
                assert_eq!(found[0].entries(), choice.entries());
            }
        }
    }

    #[test]
    fn identical_probes_are_several_devices() {
        let identical = || probe(1, "", 1).with_usb_location(None);
        let named = finder(vec![identical(), identical()], "any.probe = \"0012:0001\"");
        let unknown = finder(vec![identical(), identical()], "");

        assert_eq!(find(&named, ""), ["any", "any"]);
        assert_eq!(find(&named, "0012:0001"), ["any", "any", "-", "-"]);
        for text in ["", "0012:0001"] {
            assert_eq!(find(&unknown, text), ["-", "-"], "{text}");
        }
    }

    #[test]
    fn a_name_without_a_probe_is_not_connected() {
        let devices = "here.probe = \"0012:0001\"\ngone.probe = \"0012:0002\"";
        let finder = finder(vec![probe(1, "A", 1)], devices);

        let found = finder.list();
        let missing = finder.not_connected(&found);
        let missing = missing
            .iter()
            .map(|(name, probe)| format!("{name} {probe}"));
        assert_eq!(missing.collect::<Vec<_>>(), ["gone 0012:0002"]);

        let access = ProbeAccess::Allow(vec!["here".to_owned().try_into().unwrap()]);
        let limited = finder.with_access(access);
        assert!(limited.not_connected(&found).is_empty());
    }

    #[test]
    fn access_covers_names_and_probes() {
        let probes = vec![probe(1, "A", 1), probe(2, "B", 2)];
        let devices = "red.probe = \"0012:0001\"\nblue.probe = \"0012:0001\"";
        let finder = finder(probes, devices);
        let find_with = |access, text| find(&finder.clone().with_access(access), text);
        let allow = |entry: &str| ProbeAccess::Allow(vec![entry.to_owned().try_into().unwrap()]);

        assert_eq!(find_with(ProbeAccess::All, ""), ["blue", "red", "-"]);
        assert_eq!(find_with(ProbeAccess::Devices, ""), ["blue", "red"]);
        assert_eq!(find_with(allow("red"), ""), ["red"]);
        assert_eq!(find_with(allow("0012:0001"), ""), ["blue", "red"]);
        assert_eq!(find_with(allow("0012:0002"), ""), ["-"]);
        // A name does not give access to the bare probe.
        assert_eq!(find_with(allow("red"), "0012:0001:A"), ["red"]);
    }

    #[test]
    fn a_forbidden_name_is_still_a_selector() {
        let devices = "red.probe = \"0012:0001\"\n\"0012:0001:A\".probe = \"0012:0001:A\"";
        let allow = ProbeAccess::Allow(vec!["red".to_owned().try_into().unwrap()]);
        let finder = finder(vec![probe(1, "A", 1)], devices).with_access(allow);

        assert_eq!(find(&finder, "0012:0001:A"), ["red"]);
    }

    #[test]
    fn a_device_with_a_forbidden_probe_is_not_found() {
        let probes = vec![probe(1, "A", 1), probe(2, "B", 2)];
        let devices = "mine.probe = \"0012:0001\"\nother.probe = \"0012:0002\"";
        let access = ProbeAccess::Allow(vec!["0012:0001".to_owned().try_into().unwrap()]);
        let finder = finder(probes, devices).with_access(access);

        assert_eq!(find(&finder, ""), ["mine"]);
        assert_eq!(finder.list().len(), 2);
        assert!(find(&finder, "other").is_empty());
        assert!(find(&finder, "0012:0002").is_empty());
    }

    #[test]
    fn a_configured_device_opens_only_through_its_first_entry() {
        let entries = [2, 5].map(|interface| with_interface(probe(1, "A", 1), interface));
        let finder = finder(entries.to_vec(), "board.probe = \"0012:0001\"");

        let found = finder.find(&DeviceQuery::default());
        assert_eq!(found[0].name.as_deref(), Some("board"));
        assert!(finder.open(&found[0]).is_err());

        let found = finder.find(&query("0012:0001-5"));
        assert!(finder.open(&found[0]).is_ok());
    }

    #[test]
    fn each_driver_of_a_probe_has_its_own_virtual_device() {
        let entries = [2, 5].map(|interface| with_interface(probe(1, "A", 1), interface));
        for interface in [2, 5] {
            let name = format!("0012:0001-{interface}:A");
            let replacement = format!("\"{name}\".probe = \"{name}\"");
            assert_eq!(find(&finder(entries.to_vec(), ""), ""), ["-", "-"]);
            assert_eq!(
                find(&finder(entries.to_vec(), &replacement), "0012:0001"),
                [&name, "-"]
            );
            // The entry of one driver is enough for a run without `--probe`.
            assert_eq!(
                find(&finder(entries.to_vec(), &replacement), ""),
                [name.as_str()]
            );
        }
    }

    #[test]
    fn a_device_has_its_interface() {
        let entries = [5, 9].map(|interface| with_interface(probe(1, "A", 1), interface));
        let finder = finder(entries.to_vec(), "board.probe = \"0012:0001-9\"");

        for text in ["", "0012:0001"] {
            let found = finder.find(&query(text));
            let board = found.iter().find(|device| device.name.is_some()).unwrap();
            assert_eq!(interface_of(board.probe()), Some(9), "{text}");
        }
        assert_eq!(find(&finder, "0012:0001-5"), ["-"]);
    }

    #[test]
    fn the_selector_chooses_the_interface_of_a_device_without_one() {
        let entries = [5, 9].map(|interface| with_interface(probe(1, "A", 1), interface));
        let finder = finder(entries.to_vec(), "board.probe = \"0012:0001:A\"");

        for interface in [5, 9] {
            let found = finder.find(&query(&format!("0012:0001-{interface}")));
            assert_eq!(found[0].name.as_deref(), Some("board"));
            assert_eq!(interface_of(found[0].probe()), Some(interface));
        }
    }

    #[test]
    fn the_settings_of_the_device_apply() {
        let devices = "board = { probe = \"0012:0001\", speed = 1234 }";
        let finder = finder(vec![probe(1, "A", 1)], devices);

        let found = finder.list();
        assert_eq!(finder.open(&found[0]).unwrap().speed_khz(), 1234);
        assert_ne!(finder.open(&found[1]).unwrap().speed_khz(), 1234);
    }

    #[test]
    fn invalid_devices_are_rejected() {
        for devices in ["board.speed = 4000", "board.probe = \"not a selector\""] {
            assert!(parse(devices).is_err(), "{devices}");
        }
    }
}
