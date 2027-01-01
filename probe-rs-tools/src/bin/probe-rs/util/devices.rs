//! The devices of the configuration file, and the unknown devices: probes that no entry matches.

use std::{collections::BTreeMap, fmt, str::FromStr, sync::Arc};

use probe_rs::probe::{
    DebugProbeError, DebugProbeInfo, DebugProbeSelector, Probe, ProbeTransport,
    list::{ProbeListItem, ProbeLister, group_by_target},
    usb_util::DeviceSnapshot,
};
use serde::{Deserialize, Deserializer, Serialize};

use crate::rpc::functions::ProbeAccess;
use crate::util::common_options::OperationError;
use crate::util::device_settings::DeviceSettings;

/// The devices of the configuration file, keyed by name.
///
/// ```toml
/// [devices.nucleo-f429zi]
/// probe = "0483:374b:0670FF495254707867252236"
///
/// [devices.microbit-shelf-2]
/// probe = "0d28:0204"
/// usb_port = "1-1.4.2"
/// settings.speed = 4000
///
/// [devices.esp-prog]
/// probe = "0403:6010"
///
/// [devices.esp-prog.settings.driver]
/// type = "ftdi"
/// uart = "b"
/// uart_reset = "esp"
///
/// [devices.custom-ft232h]
/// probe = "0403:6014"
///
/// [devices.custom-ft232h.settings.driver]
/// type = "ftdi"
/// swd = { wiring = "direct" }
/// reset = { pin = "c6", active = "low" }
/// ```
#[derive(Debug, Default, Clone, Serialize)]
#[serde(transparent)]
pub struct Devices(BTreeMap<String, DeviceConfig>);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceConfig {
    /// The probe of the device. Each field that the selector leaves out matches every probe.
    pub probe: DebugProbeSelector,
    /// The USB port of the probe, as `probe-rs list` shows it for probes that look the same.
    ///
    /// The value is valid on one machine only. Linux can number its buses differently after a boot
    /// or a hardware change, and a USB 3 probe is on another bus when it connects at USB 2 speed.
    #[serde(default)]
    pub usb_port: Option<String>,
    #[serde(default)]
    pub settings: DeviceSettings,
}

impl DeviceConfig {
    fn list_probes(&self, lister: &dyn ProbeLister) -> Vec<ProbeListItem> {
        let mut probes = lister.list_with_access(Some(&self.probe));
        if let Some(usb_port) = &self.usb_port {
            probes.retain(|item| usb_port_of(&item.info).as_ref() == Some(usb_port));
        }
        probes
    }

    /// Whether the device names one USB probe, and not every probe of a type.
    fn is_specific(&self) -> bool {
        let DebugProbeSelector::Usb(usb) = &self.probe else {
            return false;
        };
        let has_serial_number = usb.serial_number.as_ref().is_some_and(|s| !s.is_empty());
        has_serial_number || self.usb_port.is_some()
    }
}

fn usb_port_of(probe: &DebugProbeInfo) -> Option<String> {
    let ProbeTransport::Usb(usb) = &probe.transport else {
        return None;
    };
    usb.usb_location.as_ref().map(ToString::to_string)
}

impl<'de> Deserialize<'de> for Devices {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let devices = BTreeMap::<String, DeviceConfig>::deserialize(deserializer)?;
        if let Some(name) = devices.keys().find(|name| !is_device_name(name)) {
            return Err(serde::de::Error::custom(InvalidDeviceName(name.clone())));
        }
        let is_usb = |device: &DeviceConfig| matches!(device.probe, DebugProbeSelector::Usb(_));
        let mut not_usb = devices.iter().filter(|(_, device)| !is_usb(device));
        if let Some((name, _)) = not_usb.find(|(_, device)| device.usb_port.is_some()) {
            return Err(serde::de::Error::custom(format!(
                "the device `{name}` has a `usb_port`, but its `probe` is not a USB probe"
            )));
        }
        Ok(Self(devices))
    }
}

/// Names have no colon and selectors always have one, so that `--probe` can take both.
fn is_device_name(name: &str) -> bool {
    let is_name_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    !name.is_empty() && name.chars().all(is_name_char)
}

#[derive(Debug, thiserror::Error)]
#[error("`{0}` is not a device name: use only letters, digits, `-`, `_` and `.`")]
pub struct InvalidDeviceName(String);

/// The value of `--probe`: the name of a device, or a probe selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ProbeQuery {
    Name(String),
    Selector(DebugProbeSelector),
}

impl FromStr for ProbeQuery {
    type Err = anyhow::Error;

    fn from_str(query: &str) -> Result<Self, Self::Err> {
        if query.contains(':') {
            let selector = query.parse()?;
            Ok(ProbeQuery::Selector(selector))
        } else if is_device_name(query) {
            Ok(ProbeQuery::Name(query.to_owned()))
        } else {
            Err(InvalidDeviceName(query.to_owned()).into())
        }
    }
}

impl TryFrom<String> for ProbeQuery {
    type Error = anyhow::Error;

    fn try_from(query: String) -> Result<Self, Self::Error> {
        query.parse()
    }
}

impl From<ProbeQuery> for String {
    fn from(query: ProbeQuery) -> Self {
        match query {
            ProbeQuery::Name(name) => name,
            ProbeQuery::Selector(selector) => selector.to_string(),
        }
    }
}

/// Selects devices. An empty query selects every device.
#[derive(Debug, Default, Clone)]
pub struct DeviceQuery {
    pub name: Option<String>,
    pub probe: Option<DebugProbeSelector>,
}

impl From<Option<ProbeQuery>> for DeviceQuery {
    fn from(query: Option<ProbeQuery>) -> Self {
        let (name, probe) = match query {
            None => (None, None),
            Some(ProbeQuery::Name(name)) => (Some(name), None),
            Some(ProbeQuery::Selector(selector)) => (None, Some(selector)),
        };
        Self { name, probe }
    }
}

/// A device with a connected probe.
#[derive(Debug, Clone)]
pub struct Device {
    /// `None` for an unknown device.
    pub name: Option<String>,
    pub settings: DeviceSettings,
    /// The ways to reach the target, the preferred one first. Never empty.
    entries: Vec<ProbeListItem>,
}

impl Device {
    fn new(named: Option<(&String, &DeviceConfig)>, entries: Vec<ProbeListItem>) -> Self {
        let (name, config) = named.unzip();
        Self {
            name: name.cloned(),
            settings: config.map_or_else(DeviceSettings::default, |config| config.settings.clone()),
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

    /// The target that the probe reaches. Identical probes can have the same one, see
    /// [`DebugProbeInfo::target_selector`].
    pub fn target(&self) -> DebugProbeSelector {
        self.probe().target_selector()
    }
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(name) = &self.name {
            write!(f, "{name}: ")?;
        }
        self.probe().fmt(f)
    }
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

    /// Returns one device for each name and target that `query` selects. Without a name in `query`,
    /// a device with a serial number or a USB port hides the other devices with its target.
    pub fn find(&self, query: &DeviceQuery) -> Vec<Device> {
        let _snapshot = DeviceSnapshot::take();

        let selected = self.lister.list_with_access(query.probe.as_ref());
        let selected = group_by_target(selected);
        let named = self
            .devices
            .0
            .iter()
            .map(|device| (device, group_by_target(device.1.list_probes(&*self.lister))))
            .collect::<Vec<_>>();

        let mut found = Vec::new();
        for entries in &selected {
            let mut is_named = false;
            for (device, groups) in &named {
                let mut groups = groups.iter();
                let Some(of_device) = groups.find(|group| is_same_target(entries, group)) else {
                    continue;
                };
                is_named = true;
                let mut common = of_device.clone();
                // Without a selector, drivers can leave out the interface of the device.
                common.retain(|entry| query.probe.is_none() || entries.contains(entry));
                // The query can choose another interface than the device.
                let entries = if common.is_empty() { entries } else { &common };
                found.push(Device::new(Some(*device), entries.clone()));
            }
            if !is_named {
                found.push(Device::new(None, entries.clone()));
            }
        }
        if query.probe.is_none() {
            // Drivers list some probes only for a selector, for example a probe reached over TCP.
            for (device, groups) in named {
                let unlisted = groups
                    .into_iter()
                    .filter(|group| !selected.iter().any(|other| is_same_target(other, group)));
                found.extend(unlisted.map(|entries| Device::new(Some(device), entries)));
            }
        }

        found.retain_mut(|device| {
            let is_allowed =
                |entry: &ProbeListItem| self.access.allows(&DebugProbeSelector::from(&entry.info));
            device.entries.retain(is_allowed);
            !device.entries.is_empty() && (query.name.is_none() || query.name == device.name)
        });
        // A device that the client may not use hides nothing, so this comes after the access check.
        if query.name.is_none() {
            let is_specific = |device: &Device| {
                let name = device.name.as_ref();
                name.is_some_and(|name| self.devices.0[name].is_specific())
            };
            let specific = found.iter().filter(|device| is_specific(device));
            let targets = specific.map(Device::target).collect::<Vec<_>>();
            found.retain(|device| is_specific(device) || !targets.contains(&device.target()));
        }
        found
    }

    /// The names that `access` allows but that have no connected probe. `found` is the result of an
    /// empty query.
    pub fn not_connected(&self, found: &[Device]) -> Vec<String> {
        let is_found = |name: &String| {
            found
                .iter()
                .any(|device| device.name.as_ref() == Some(name))
        };
        let _snapshot = DeviceSnapshot::take();
        // A more specific device can hide a connected one.
        let is_connected = |device: &DeviceConfig| !device.list_probes(&*self.lister).is_empty();
        self.devices
            .0
            .iter()
            .filter(|(name, device)| !is_found(name) && self.access.allows(&device.probe))
            .filter(|(_, device)| !is_connected(device))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The reason why `query` selects no device. A device that `access` does not allow is unknown, so
    /// that a client cannot learn its name.
    pub fn not_found(&self, query: &DeviceQuery) -> OperationError {
        let Some(name) = query.name.clone() else {
            return OperationError::NoProbesFound;
        };
        let device = self.devices.0.get(&name);
        if device.is_some_and(|device| self.access.allows(&device.probe)) {
            OperationError::DeviceNotConnected { name }
        } else {
            OperationError::UnknownDevice { name }
        }
    }

    /// Opens `device` with its settings. Set the command line options after this.
    pub fn open(&self, device: &Device) -> Result<Probe, DebugProbeError> {
        let selector = DebugProbeSelector::from(device.probe());
        let mut probe = self.lister.open(&selector)?;
        device.settings.apply(&mut probe)?;
        Ok(probe)
    }

    /// Whether the probe of `device` is still in the probe list.
    pub fn is_listed(&self, device: &Device) -> bool {
        let selector = DebugProbeSelector::from(device.probe());
        !self.lister.list(Some(&selector)).is_empty()
    }
}

/// Whether two groups of [`group_by_target`] are the same target. Identical probes cannot be told
/// apart, so their groups are the same target only if they share an entry.
fn is_same_target(a: &[ProbeListItem], b: &[ProbeListItem]) -> bool {
    let first_entries = vec![a[0].clone(), b[0].clone()];
    group_by_target(first_entries).len() == 1 || a.iter().any(|entry| b.contains(entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use probe_rs::probe::ProbeCreationError;

    use figment2::Figment;
    use figment2::providers::{Format as _, Toml};
    use probe_rs::integration::{FakeProbe, FakeProbeFactory};
    use probe_rs::probe::UsbLocation;

    /// Lists these probes, but interface 9 only for a selector. Opens those that do not have
    /// interface 2.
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
                Some(selector) => selector.matches_probe(probe),
                None => interface_of(probe) != Some(9),
            };
            let selected = self.0.iter().filter(is_selected).cloned();
            selected.map(ProbeListItem::accessible).collect()
        }
    }

    /// A probe with the serial number `serial_number` on port `usb_port` of bus 1.
    fn probe(product_id: u16, serial_number: &str, usb_port: u8) -> DebugProbeInfo {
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

    fn with_interface(mut probe: DebugProbeInfo, interface: u8) -> DebugProbeInfo {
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

    fn finder(probes: Vec<DebugProbeInfo>, devices: &str) -> DeviceFinder {
        let devices = Arc::new(parse(devices).unwrap());
        DeviceFinder::new(Arc::new(ListLister(probes)), devices, ProbeAccess::All)
    }

    fn query(query: &str) -> DeviceQuery {
        let query = (!query.is_empty()).then(|| query.parse::<ProbeQuery>().unwrap());
        query.into()
    }

    /// The names of the devices that `text` selects, `-` for an unknown device.
    fn find(finder: &DeviceFinder, text: &str) -> Vec<String> {
        let found = finder.find(&query(text)).into_iter();
        found
            .map(|device| device.name.unwrap_or("-".to_owned()))
            .collect()
    }

    #[test]
    fn a_probe_is_an_unknown_device_only_if_no_name_matches() {
        let probes = vec![probe(1, "A", 1), probe(1, "B", 2), probe(2, "C", 3)];
        let devices = "one.probe = \"0012:0001:A\"\nany.probe = \"0012:0001\"";
        let finder = finder(probes, devices);

        assert_eq!(find(&finder, ""), ["one", "any", "-"]);
        assert_eq!(find(&finder, "one"), ["one"]);
        assert_eq!(find(&finder, "any"), ["any", "any"]);
        assert_eq!(find(&finder, "0012:0001:B"), ["any"]);
        assert_eq!(find(&finder, "0012:0002"), ["-"]);
        assert!(find(&finder, "other").is_empty());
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
    fn the_usb_port_tells_identical_probes_apart() {
        let probes = vec![probe(1, "", 1), probe(1, "", 2)];
        let finder = finder(
            probes,
            "shelf = { probe = \"0012:0001\", usb_port = \"1-2\" }",
        );

        assert_eq!(find(&finder, ""), ["-", "shelf"]);
        let found = finder.find(&query("shelf"));
        assert_eq!(usb_port_of(found[0].probe()).as_deref(), Some("1-2"));
    }

    #[test]
    fn the_most_specific_device_wins() {
        let any = "any.probe = \"0012:0001\"";
        let serial = "serial.probe = \"0012:0001:A\"";
        let port = "port = { probe = \"0012:0001\", usb_port = \"1-1\" }";
        let cases = [
            (vec![any, serial], vec!["serial"]),
            (vec![any, port], vec!["port"]),
            (vec![any, serial, port], vec!["port", "serial"]),
            (
                vec![any, "other.probe = \"0012:0001\""],
                vec!["any", "other"],
            ),
        ];
        for (devices, names) in cases {
            let finder = finder(vec![probe(1, "A", 1)], &devices.join("\n"));
            assert_eq!(find(&finder, ""), names);
            assert_eq!(find(&finder, "0012:0001"), names);
            assert_eq!(find(&finder, "any"), ["any"]);

            let found = finder.find(&DeviceQuery::default());
            assert!(finder.not_connected(&found).is_empty());
        }
    }

    #[test]
    fn a_hidden_device_with_another_interface_is_connected() {
        let entries = [5, 7].map(|interface| with_interface(probe(1, "A", 1), interface));
        let devices = "five.probe = \"0012:0001-5:A\"\nseven.probe = \"0012:0001-7\"";
        let finder = finder(entries.to_vec(), devices);

        let found = finder.find(&DeviceQuery::default());
        assert_eq!(find(&finder, ""), ["five"]);
        assert!(finder.not_connected(&found).is_empty());
    }

    #[test]
    fn identical_probes_are_several_devices() {
        let identical = || probe(1, "", 1).with_usb_location(None);
        let named = finder(vec![identical(), identical()], "any.probe = \"0012:0001\"");
        let unknown = finder(vec![identical(), identical()], "");

        for text in ["", "0012:0001"] {
            assert_eq!(find(&named, text), ["any", "any"], "{text}");
            assert_eq!(find(&unknown, text), ["-", "-"], "{text}");
        }
        assert_eq!(find(&named, "any"), ["any", "any"]);
    }

    #[test]
    fn a_name_selects_one_entry_of_a_probe_without_an_identity() {
        let entries = [5, 7, 9]
            .map(|interface| with_interface(probe(1, "", 1), interface).with_usb_location(None));
        let interfaces = |devices: &str, text: &str| {
            let found = finder(entries.to_vec(), devices).find(&query(text));
            let interfaces = found.iter().map(|device| interface_of(device.probe()));
            interfaces.collect::<Vec<_>>()
        };

        // Interface 9 is listed only for a selector.
        for interface in [5, 7, 9] {
            let device = format!("board.probe = \"0012:0001-{interface}\"");
            assert_eq!(interfaces(&device, "board"), [Some(interface)]);
        }
        let devices = "five.probe = \"0012:0001-5\"\nseven.probe = \"0012:0001-7\"";
        let both = finder(entries.to_vec(), devices);
        assert_eq!(find(&both, "0012:0001-5"), ["five"]);
        assert_eq!(find(&both, "0012:0001-9"), ["-"]);
        let any = "any.probe = \"0012:0001\"";
        assert_eq!(interfaces(any, "any"), [Some(5), Some(7), Some(9)]);
    }

    #[test]
    fn a_name_without_a_probe_is_not_connected() {
        let devices = "here.probe = \"0012:0001\"\ngone.probe = \"0012:0002\"";
        let finder = finder(vec![probe(1, "A", 1)], devices);

        let found = finder.find(&DeviceQuery::default());
        assert_eq!(finder.not_connected(&found), ["gone"]);

        let access = ProbeAccess::Allow(vec!["0012:0001".to_owned().try_into().unwrap()]);
        let limited = finder.with_access(access);
        assert!(limited.not_connected(&found).is_empty());
    }

    #[test]
    fn a_device_with_a_forbidden_probe_is_not_found() {
        let probes = vec![probe(1, "A", 1), probe(2, "B", 2)];
        let devices = "mine.probe = \"0012:0001\"\nother.probe = \"0012:0002\"";
        let access = ProbeAccess::Allow(vec!["0012:0001".to_owned().try_into().unwrap()]);
        let finder = finder(probes, devices).with_access(access);

        assert_eq!(find(&finder, ""), ["mine"]);
        assert!(find(&finder, "other").is_empty());
        assert!(find(&finder, "0012:0002").is_empty());
    }

    #[test]
    fn a_device_opens_only_through_its_first_entry() {
        let entries = [2, 5].map(|interface| with_interface(probe(1, "A", 1), interface));
        let finder = finder(entries.to_vec(), "board.probe = \"0012:0001\"");

        let found = finder.find(&query("board"));
        assert_eq!(found.len(), 1);
        assert!(finder.open(&found[0]).is_err());

        // The user can choose the other entry, and the device still has its name.
        let found = finder.find(&query("0012:0001-5"));
        assert_eq!(found[0].name.as_deref(), Some("board"));
        assert!(finder.open(&found[0]).is_ok());
    }

    #[test]
    fn a_name_selects_the_interface_of_the_device() {
        let entries = [5, 9].map(|interface| with_interface(probe(1, "A", 1), interface));
        let finder = finder(entries.to_vec(), "board.probe = \"0012:0001-9\"");

        for text in ["board", "", "0012:0001-9"] {
            let found = finder.find(&query(text));
            assert_eq!(found.len(), 1, "{text}");
            assert_eq!(interface_of(found[0].probe()), Some(9), "{text}");
        }
    }

    #[test]
    fn the_settings_of_the_device_apply() {
        let devices = "board = { probe = \"0012:0001\", settings.speed = 1234 }";
        let finder = finder(vec![probe(1, "A", 1)], devices);

        let found = finder.find(&DeviceQuery::default());
        assert_eq!(finder.open(&found[0]).unwrap().speed_khz(), 1234);
    }

    #[test]
    fn invalid_devices_are_rejected() {
        for devices in [
            "\"0012:0001\".probe = \"0012:0001\"",
            "board.settings.speed = 4000",
            "board.probe = \"not a selector\"",
            "board = { probe = \"tcp://cmsis-dap@host\", usb_port = \"1-2\" }",
            "board = { probe = \"0012:0001\", speed = 4000 }",
        ] {
            assert!(parse(devices).is_err(), "{devices}");
        }
        assert!("two words".parse::<ProbeQuery>().is_err());
    }
}
