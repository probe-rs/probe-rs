//! The devices of the configuration file, and the unknown devices: probes that no entry matches.

use std::{collections::BTreeMap, fmt, str::FromStr, sync::Arc};

use probe_rs::probe::{
    DebugPort, DebugProbeError, DebugProbeInfo, DebugProbeSelector, Probe, ProbeCreationError,
    ProbeTransport,
    list::{ProbeListItem, ProbeLister},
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
/// chip = "STM32F429ZITx"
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
    #[serde(default)]
    pub usb_port: Option<String>,
    /// The chip, if the command does not set it.
    #[serde(default)]
    pub chip: Option<String>,
    #[serde(default)]
    pub settings: DeviceSettings,
}

impl DeviceConfig {
    /// Whether `probe` and `usb_port` describe one probe, so that a second match is a mistake.
    fn names_one_probe(&self) -> bool {
        match &self.probe {
            DebugProbeSelector::Usb(usb) => usb.serial_number.is_some() || self.usb_port.is_some(),
            DebugProbeSelector::Tcp(_)
            | DebugProbeSelector::Unix(_)
            | DebugProbeSelector::Device(_) => true,
        }
    }

    fn list_probes(&self, lister: &dyn ProbeLister) -> Vec<ProbeListItem> {
        let mut probes = lister.list_with_access(Some(&self.probe));
        if let Some(usb_port) = &self.usb_port {
            probes.retain(|item| usb_port_of(&item.info).as_ref() == Some(usb_port));
        }
        probes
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

impl Devices {
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
}

/// Names have no colon and selectors always have one, so that `--probe` can take both.
pub fn is_device_name(name: &str) -> bool {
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
            Ok(ProbeQuery::Selector(query.parse()?))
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
    pub chip: Option<String>,
    pub settings: DeviceSettings,
    /// The ways to open the debug port, the preferred one first. Never empty.
    entries: Vec<ProbeListItem>,
}

impl Device {
    fn new(named: Option<(&String, &DeviceConfig)>, entries: Vec<ProbeListItem>) -> Self {
        let (name, config) = named.unzip();
        Self {
            name: name.cloned(),
            chip: config.and_then(|config| config.chip.clone()),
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

    pub fn debug_port(&self) -> DebugPort {
        self.probe().debug_port()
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

    /// Returns one device for each name and debug port that `query` selects.
    pub fn find(&self, query: &DeviceQuery) -> Vec<Device> {
        let _snapshot = DeviceSnapshot::take();

        let selected = self.lister.list_with_access(query.probe.as_ref());
        let selected = group_by_debug_port(selected);
        let named = self
            .devices
            .0
            .iter()
            .map(|device| {
                (
                    device,
                    group_by_debug_port(device.1.list_probes(&*self.lister)),
                )
            })
            .collect::<Vec<_>>();

        let mut found = Vec::new();
        for (port, entries) in &selected {
            let mut is_named = false;
            for (device, ports) in &named {
                let Some((_, of_device)) = ports.iter().find(|(other, _)| other == port) else {
                    continue;
                };
                is_named = true;
                let mut common = of_device.clone();
                common.retain(|entry| entries.contains(entry));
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
            for (device, ports) in named {
                let unlisted = ports
                    .into_iter()
                    .filter(|(port, _)| selected.iter().all(|(other, _)| other != port));
                found.extend(unlisted.map(|(_, entries)| Device::new(Some(device), entries)));
            }
        }

        found.retain_mut(|device| {
            let name = device.name.as_deref();
            device.entries.retain(|entry| {
                self.access
                    .allows(name, &DebugProbeSelector::from(&entry.info))
            });
            !device.entries.is_empty() && (query.name.is_none() || query.name.as_deref() == name)
        });
        found
    }

    /// Finds the one device of `query`. Returns several only if `query` is the name of a device
    /// whose `probe` leaves the choice to probe-rs, and none if no probe is connected.
    pub fn resolve(&self, query: &DeviceQuery) -> Result<Vec<Device>, OperationError> {
        let found = self.find(query);
        let [first, _, ..] = found.as_slice() else {
            return Ok(found);
        };
        let (Some(name), None) = (&query.name, &query.probe) else {
            return Err(OperationError::MultipleProbesFound { list: found });
        };

        let port = first.debug_port();
        let is_one_probe = |device: &Device| device.debug_port().same_probe(&port);
        let config = self.devices.0.get(name);
        if config.is_some_and(DeviceConfig::names_one_probe) && !found.iter().all(is_one_probe) {
            return Err(OperationError::AmbiguousDevice {
                name: name.clone(),
                usb_ports: found
                    .iter()
                    .filter_map(|device| usb_port_of(device.probe()))
                    .collect(),
            });
        }
        Ok(found)
    }

    /// The error for a `query` that finds no device.
    pub fn not_found(&self, query: &DeviceQuery) -> OperationError {
        let Some(name) = query.name.clone() else {
            return OperationError::NoProbesFound;
        };
        match self.with_unknown_usb_port(&name) {
            Some(probe) => OperationError::UnknownUsbPort {
                name,
                probe: probe.to_string(),
            },
            None => OperationError::DeviceNotConnected { name },
        }
    }

    /// Returns a connected probe that can be the one of the device `name`, but whose USB port is
    /// not known.
    fn with_unknown_usb_port(&self, name: &str) -> Option<DebugProbeInfo> {
        let config = self.devices.0.get(name)?;
        config.usb_port.as_ref()?;
        let probes = self.lister.list_with_access(Some(&config.probe));
        probes.into_iter().map(|item| item.info).find(|probe| {
            let selector = DebugProbeSelector::from(probe);
            usb_port_of(probe).is_none() && self.access.allows(Some(name), &selector)
        })
    }

    /// The names that `access` allows but that are not among `found`, the devices of an empty
    /// query.
    pub fn not_connected(&self, found: &[Device]) -> Vec<String> {
        let is_found = |name: &String| {
            found
                .iter()
                .any(|device| device.name.as_ref() == Some(name))
        };
        self.devices
            .0
            .iter()
            .filter(|(name, device)| {
                !is_found(name) && self.access.allows(Some(name), &device.probe)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Opens `device` with its settings. Set the command line options after this.
    pub fn open(&self, device: &Device) -> Result<Probe, DebugProbeError> {
        let mut entries = device.entries.iter().peekable();
        loop {
            let Some(entry) = entries.next() else {
                return Err(ProbeCreationError::NotFound.into());
            };
            let error = match self.lister.open(&DebugProbeSelector::from(&entry.info)) {
                Ok(mut probe) => {
                    device.settings.apply(&mut probe)?;
                    return Ok(probe);
                }
                Err(error) => error,
            };
            match entries.peek() {
                // Through its other interface, a probe in use can look free.
                Some(next) if !is_busy(&error) => tracing::warn!(
                    "Failed to open {}: {error}. Trying {} instead.",
                    entry.info,
                    next.info
                ),
                _ => return Err(error),
            }
        }
    }

    /// Whether the probe of `device` is still in the probe list.
    pub fn is_listed(&self, device: &Device) -> bool {
        let selector = DebugProbeSelector::from(device.probe());
        !self.lister.list(Some(&selector)).is_empty()
    }
}

fn is_busy(error: &DebugProbeError) -> bool {
    matches!(
        error,
        DebugProbeError::Usb(error)
        | DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::Usb(error))
            if error.kind() == std::io::ErrorKind::ResourceBusy
    )
}

/// Collects the entries of each debug port. Debug ports keep the order of their first entry.
fn group_by_debug_port(probes: Vec<ProbeListItem>) -> Vec<(DebugPort, Vec<ProbeListItem>)> {
    let mut groups: Vec<(DebugPort, Vec<ProbeListItem>)> = Vec::new();
    for item in probes {
        let port = item.info.debug_port();
        match groups.iter_mut().find(|(other, _)| *other == port) {
            Some((_, entries)) => entries.push(item),
            None => groups.push((port, vec![item])),
        }
    }
    groups
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::util::common_options::probe_may_become_available;

    use figment2::Figment;
    use figment2::providers::{Format as _, Toml};
    use probe_rs::integration::{FakeProbe, FakeProbeFactory};
    use probe_rs::probe::UsbLocation;

    /// Lists these probes, and opens those that do not have interface 2.
    #[derive(Debug)]
    pub(crate) struct ListLister(pub Vec<DebugProbeInfo>);

    impl ProbeLister for ListLister {
        fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
            if matches!(selector, DebugProbeSelector::Usb(usb) if usb.interface == Some(2)) {
                return Err(ProbeCreationError::CouldNotOpen.into());
            }
            Ok(FakeProbe::new().into_probe())
        }

        fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
            let is_selected = |probe: &&DebugProbeInfo| {
                selector.is_none_or(|selector| selector.matches_probe(probe))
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

        assert_eq!(find(&finder, ""), ["any", "one", "any", "-"]);
        assert_eq!(find(&finder, "one"), ["one"]);
        assert_eq!(find(&finder, "any"), ["any", "any"]);
        assert_eq!(find(&finder, "0012:0001:B"), ["any"]);
        assert_eq!(find(&finder, "0012:0002"), ["-"]);
        assert!(find(&finder, "other").is_empty());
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
    fn the_error_names_a_probe_with_an_unknown_usb_port() {
        let devices = "shelf = { probe = \"0012:0001\", usb_port = \"1-2\" }";
        let unknown = probe(1, "", 1).with_usb_location(None);

        let finder = finder(vec![unknown], devices);
        // Not an error of `resolve`, so that `--attach-timeout` still waits for the probe.
        assert!(finder.resolve(&query("shelf")).unwrap().is_empty());
        let error = finder.not_found(&query("shelf"));
        assert!(matches!(error, OperationError::UnknownUsbPort { .. }));
        assert!(probe_may_become_available(&error));

        let no_access = finder.with_access(ProbeAccess::Allow(Vec::new()));
        let error = no_access.not_found(&query("shelf"));
        assert!(matches!(error, OperationError::DeviceNotConnected { .. }));
    }

    #[test]
    fn only_a_name_with_an_open_selector_is_a_pool() {
        let probes = vec![probe(1, "A", 1), probe(1, "A", 2)];
        let devices = "any.probe = \"0012:0001\"\none.probe = \"0012:0001:A\"";
        let finder = finder(probes, devices);

        assert_eq!(finder.resolve(&query("any")).unwrap().len(), 2);
        let Err(OperationError::AmbiguousDevice { usb_ports, .. }) = finder.resolve(&query("one"))
        else {
            panic!("expected an ambiguous device");
        };
        assert_eq!(usb_ports, ["1-1", "1-2"]);

        for text in ["", "0012:0001"] {
            let result = finder.resolve(&query(text));
            assert!(
                matches!(result, Err(OperationError::MultipleProbesFound { .. })),
                "{text}"
            );
        }
        assert!(finder.resolve(&query("other")).unwrap().is_empty());
    }

    #[test]
    fn the_targets_of_one_probe_are_a_pool() {
        let target = |interface| {
            let mut probe = with_interface(probe(1, "A", 1), interface);
            let ProbeTransport::Usb(usb) = &mut probe.transport else {
                unreachable!()
            };
            usb.target_interface = usb.interface;
            probe
        };
        let finder = finder(vec![target(0), target(1)], "board.probe = \"0012:0001:A\"");

        assert_eq!(finder.resolve(&query("board")).unwrap().len(), 2);
    }

    #[test]
    fn a_name_without_a_probe_is_not_connected() {
        let devices = "here.probe = \"0012:0001\"\ngone.probe = \"0012:0002\"";
        let finder = finder(vec![probe(1, "A", 1)], devices);

        let found = finder.find(&DeviceQuery::default());
        assert_eq!(finder.not_connected(&found), ["gone"]);

        let access = ProbeAccess::Allow(vec!["here".to_owned().try_into().unwrap()]);
        let limited = finder.with_access(access);
        assert!(limited.not_connected(&found).is_empty());
    }

    #[test]
    fn access_covers_names_and_probes() {
        let probes = vec![probe(1, "A", 1), probe(2, "B", 2)];
        let devices = "red.probe = \"0012:0001\"\nblue.probe = \"0012:0001\"";
        let finder = finder(probes, devices);
        let find_with = |access| find(&finder.clone().with_access(access), "");
        let allow = |entry: &str| ProbeAccess::Allow(vec![entry.to_owned().try_into().unwrap()]);

        assert_eq!(find_with(ProbeAccess::All), ["blue", "red", "-"]);
        assert_eq!(find_with(ProbeAccess::Devices), ["blue", "red"]);
        assert_eq!(find_with(allow("red")), ["red"]);
        assert_eq!(find_with(allow("0012:0001")), ["blue", "red"]);
        assert_eq!(find_with(allow("0012:0002")), ["-"]);
    }

    #[test]
    fn a_device_opens_through_its_next_entry_if_the_first_one_fails() {
        let entries = [2, 5].map(|interface| with_interface(probe(1, "A", 1), interface));
        let finder = finder(entries.to_vec(), "board.probe = \"0012:0001\"");

        let found = finder.find(&query("board"));
        assert_eq!(found.len(), 1);
        assert!(finder.open(&found[0]).is_ok());

        // A chosen interface is binding, and the device still has its name.
        let found = finder.find(&query("0012:0001-2"));
        assert_eq!(found[0].name.as_deref(), Some("board"));
        assert!(finder.open(&found[0]).is_err());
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
            "board.chip = \"esp32c3\"",
            "board.probe = \"not a selector\"",
            "board = { probe = \"tcp://cmsis-dap@host\", usb_port = \"1-2\" }",
            "board = { probe = \"0012:0001\", speed = 4000 }",
        ] {
            assert!(parse(devices).is_err(), "{devices}");
        }
        assert!("two words".parse::<ProbeQuery>().is_err());
    }
}
