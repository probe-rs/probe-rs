//! The probe table of the configuration file: settings for each probe.

use std::{any::Any, collections::HashMap};

use anyhow::Context as _;
use probe_rs::probe::{
    DebugProbeError, DebugProbeSelector, Probe, ProbeTransport, WireProtocol,
    ch347::{Ch347, Ch347Config},
    ftdi::{FtdiConfig, FtdiProbe},
    list::{ProbeListItem, ProbeLister},
    target_serial::{HostSerialPort, LineState, PortSelector, SerialSettings, TargetSerial},
    usb_util::UsbSerialFilter,
};
use serde::{Deserialize, Deserializer, Serialize};

/// Settings for each probe, keyed by probe selector (`VID:PID`, `VID:PID:serial` or
/// `VID:PID-interface`).
///
/// ```toml
/// [probes."0403:6010-1"]
/// speed = 4000
/// protocol = "swd"
///
/// [probes."1a86:55dd"]
/// protocol = "swd"
/// reset_line_connected = true
///
/// [probes."1a86:55dd".driver]
/// type = "ch347"
/// reset_pin = "trst"
///
/// [probes."0403:6010".driver]
/// type = "ftdi"
/// uart = "b"
/// uart_reset = "esp"
///
/// [probes."0403:6014".driver]
/// type = "ftdi"
/// swd = { wiring = "direct" }
/// reset = { pin = "c6", active = "low" }
///
/// [probes."0403:6010-1".serial]
/// usb = "1a86:7523"
/// baud = 921600
/// ```
#[derive(Debug, Default, Clone, Serialize)]
#[serde(transparent)]
pub struct ProbeConfigs(HashMap<DebugProbeSelector, DeviceSettings>);

impl<'de> Deserialize<'de> for ProbeConfigs {
    /// Parses the selectors. Two keys must not select the same probes.
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let mut keys = HashMap::new();
        let mut configs = HashMap::new();
        for (key, config) in HashMap::<String, DeviceSettings>::deserialize(deserializer)? {
            let selector = key.parse::<DebugProbeSelector>().map_err(|error| {
                serde::de::Error::custom(format!(
                    "Invalid probe selector `{key}` in `probes`: {error}"
                ))
            })?;
            if let Some(other) = keys.insert(selector.normalized(), key.clone()) {
                return Err(serde::de::Error::custom(format!(
                    "`probes` has two entries for the same probes: `{other}` and `{key}`. Use the same spelling in all configuration files."
                )));
            }
            configs.insert(selector, config);
        }
        Ok(Self(configs))
    }
}

/// Settings of a device. A `None` field keeps the default.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceSettings {
    /// The protocol speed in kHz, if the command does not set it.
    pub speed: Option<u32>,
    /// The wire protocol, if the command does not set it.
    #[serde(deserialize_with = "deserialize_protocol")]
    pub protocol: Option<WireProtocol>,
    /// The reset line of the probe is connected to the target's nRESET. `probe-rs reset` then uses a
    /// pin reset. The other commands use a pin reset only on request, for example for connect under
    /// reset. If `false`, probe-rs does not assert the reset line, and operations that need a pin
    /// reset fail.
    /// A WCH-LinkE or WCH-LinkW resets with its RST pin only if this is `true`.
    pub reset_line_connected: Option<bool>,
    /// Settings of the probe driver.
    pub driver: Option<DriverConfig>,
    /// The serial port to the target.
    pub serial: SerialConfig,
}

/// Settings of one probe driver. `type` selects the driver.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DriverConfig {
    Ch347(Ch347Config),
    Ftdi(FtdiConfig),
}

impl DriverConfig {
    /// Applies the settings to `probe`. Call this before attach.
    pub fn apply(&self, probe: &mut Probe) -> Result<(), DebugProbeError> {
        let probe_name = probe.get_name();
        let mismatch = || {
            DebugProbeError::Other(format!(
                "The driver settings are for a {}, but the probe is a {probe_name}",
                self.driver_name(),
            ))
        };
        match self {
            DriverConfig::Ch347(config) => (probe.driver_mut() as &mut dyn Any)
                .downcast_mut::<Ch347>()
                .ok_or_else(mismatch)?
                .configure(config),
            DriverConfig::Ftdi(config) => (probe.driver_mut() as &mut dyn Any)
                .downcast_mut::<FtdiProbe>()
                .ok_or_else(mismatch)?
                .configure(config),
        }
    }

    fn driver_name(&self) -> &'static str {
        match self {
            DriverConfig::Ch347(_) => "CH347",
            DriverConfig::Ftdi(_) => "FTDI",
        }
    }
}

/// Settings of the serial port to the target. A `None` field keeps the driver default.
///
/// The machine with the probe owns these settings. In remote mode, the client can only ask for
/// the port.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SerialConfig {
    /// `false` never opens the port.
    pub enabled: Option<bool>,
    pub baud: Option<u32>,
    pub dtr: Option<LineState>,
    pub rts: Option<LineState>,
    /// Use this USB serial port instead of the port of the probe: `VID:PID[:serial]`.
    pub usb: Option<String>,
    /// Use the serial port with this OS name instead of the port of the probe, for example `COM7`
    /// or `/dev/ttyAMA0`.
    pub port: Option<String>,
}

impl SerialConfig {
    fn apply(&self, settings: &mut SerialSettings) {
        if let Some(baud) = self.baud {
            settings.baud = baud;
        }
        if let Some(dtr) = self.dtr {
            settings.dtr = dtr;
        }
        if let Some(rts) = self.rts {
            settings.rts = rts;
        }
    }

    /// The replacement port, if the config names one.
    fn replacement(&self) -> anyhow::Result<Option<PortSelector>> {
        if let Some(port) = &self.port {
            return Ok(Some(PortSelector::Name(port.clone())));
        }
        let Some(usb) = &self.usb else {
            return Ok(None);
        };
        let DebugProbeSelector::Usb(selector) = usb
            .parse::<DebugProbeSelector>()
            .with_context(|| format!("Invalid serial port `{usb}`"))?
        else {
            anyhow::bail!("Invalid serial port `{usb}`: not a USB device");
        };
        Ok(Some(PortSelector::Usb(UsbSerialFilter {
            vendor_id: Some(selector.vendor_id),
            product_id: Some(selector.product_id),
            serial_number: selector.serial_number,
            interface: selector.interface,
        })))
    }

    /// Takes the serial port to the target from `probe`, or the replacement port, and returns it
    /// with its settings. Returns `None` if there is no port or the config disables it.
    pub fn target_serial(
        &self,
        probe: &mut Probe,
    ) -> anyhow::Result<Option<(Box<dyn TargetSerial>, SerialSettings)>> {
        if self.enabled == Some(false) {
            return Ok(None);
        }

        let serial: Box<dyn TargetSerial> = match self.replacement()? {
            Some(port) => Box::new(HostSerialPort::new(port, SerialSettings::default())),
            None => match probe.target_serial() {
                Some(serial) => serial,
                None => return Ok(None),
            },
        };

        let mut settings = serial.default_settings();
        self.apply(&mut settings);
        Ok(Some((serial, settings)))
    }
}

fn deserialize_protocol<'de, D>(deserializer: D) -> Result<Option<WireProtocol>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|protocol| protocol.parse().map_err(serde::de::Error::custom))
        .transpose()
}

impl DeviceSettings {
    /// Applies the settings to `probe`. Call this before attach.
    pub fn apply(&self, probe: &mut Probe) -> Result<(), DebugProbeError> {
        if let Some(driver) = &self.driver {
            driver.apply(probe)?;
        }
        if let Some(connected) = self.reset_line_connected {
            probe.set_reset_line_connected(connected);
        }
        if let Some(protocol) = self.protocol {
            probe.select_protocol(protocol)?;
        }
        if let Some(speed) = self.speed {
            probe.set_speed(speed)?;
            let actual_speed = probe.speed_khz();
            if actual_speed < speed {
                tracing::warn!(
                    "Unable to use the speed of {speed} kHz from the configuration file, actual speed used is {actual_speed} kHz"
                );
            }
        }
        Ok(())
    }
}

impl SerialConfig {
    /// Sets the fields of `self` that `other` sets.
    fn merge(&mut self, other: &SerialConfig) {
        let other = other.clone();
        self.enabled = other.enabled.or(self.enabled);
        self.baud = other.baud.or(self.baud);
        self.dtr = other.dtr.or(self.dtr);
        self.rts = other.rts.or(self.rts);
        // A replacement port is one setting: `usb` and `port` replace each other.
        if other.usb.is_some() || other.port.is_some() {
            self.usb = other.usb;
            self.port = other.port;
        }
    }
}

impl DeviceSettings {
    /// Sets the fields of `self` that `other` sets.
    fn merge(&mut self, other: &DeviceSettings) {
        self.speed = other.speed.or(self.speed);
        self.protocol = other.protocol.or(self.protocol);
        self.reset_line_connected = other.reset_line_connected.or(self.reset_line_connected);
        // Driver settings are one setting.
        if other.driver.is_some() {
            self.driver = other.driver.clone();
        }
        self.serial.merge(&other.serial);
    }
}

impl ProbeConfigs {
    /// Returns the settings for `probe`. An entry with a serial number overrides an entry with an
    /// interface, which overrides an entry with neither: `VID:PID:serial` overrides `VID:PID-1`,
    /// which overrides `VID:PID`.
    pub fn resolve(&self, probe: &DebugProbeSelector) -> DeviceSettings {
        let mut matching = self
            .0
            .iter()
            .filter(|(selector, _)| selector.matches_selector(probe))
            .collect::<Vec<_>>();
        matching.sort_by_key(|(selector, _)| match selector {
            DebugProbeSelector::Usb(selector) => (
                selector.serial_number.is_some(),
                selector.interface.is_some(),
            ),
            // These entries name one probe, like an entry with a serial number.
            DebugProbeSelector::Tcp(_)
            | DebugProbeSelector::Unix(_)
            | DebugProbeSelector::Device(_) => (true, false),
        });

        let mut resolved = DeviceSettings::default();
        for (_, config) in matching {
            resolved.merge(config);
        }
        resolved
    }

    /// Returns whether an entry with a serial number can match `probe`. Only these entries need
    /// the serial number of the probe.
    fn needs_serial_number(&self, probe: &DebugProbeSelector) -> bool {
        let DebugProbeSelector::Usb(probe) = probe else {
            return false;
        };
        probe.serial_number.is_none()
            && self.0.keys().any(|selector| {
                matches!(selector, DebugProbeSelector::Usb(selector)
                    if selector.serial_number.is_some()
                        && (selector.vendor_id, selector.product_id)
                            == (probe.vendor_id, probe.product_id))
            })
    }
}

/// Opens probes with the settings of the probe table. Set the command line options after this.
#[derive(Debug)]
pub struct ConfiguredLister<L> {
    inner: L,
    configs: ProbeConfigs,
}

impl<L: ProbeLister> ConfiguredLister<L> {
    pub fn new(inner: L, configs: ProbeConfigs) -> Self {
        Self { inner, configs }
    }

    /// Adds the serial number, if all probes that match `selector` have the same one, so that the
    /// entries with a serial number match.
    fn complete_selector(&self, selector: &DebugProbeSelector) -> DebugProbeSelector {
        let mut selector = selector.clone();
        if self.configs.needs_serial_number(&selector) {
            let list = self.inner.list(Some(&selector));
            let mut serial_numbers = list.iter().filter_map(|probe| match &probe.transport {
                ProbeTransport::Usb(usb) => Some(usb.serial_number.as_deref().unwrap_or_default()),
                _ => None,
            });
            if let Some(first) = serial_numbers.next()
                && serial_numbers.all(|serial_number| serial_number == first)
                && let DebugProbeSelector::Usb(usb) = &mut selector
            {
                usb.serial_number = Some(first.to_owned());
            }
        }
        selector
    }
}

impl<L: ProbeLister> ProbeLister for ConfiguredLister<L> {
    fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
        let mut probe = self.inner.open(selector)?;
        if self.configs.0.is_empty() {
            return Ok(probe);
        }

        let config = self.configs.resolve(&self.complete_selector(selector));
        config.apply(&mut probe)?;
        Ok(probe)
    }

    fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
        self.inner.list_with_access(selector)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, collections::BTreeMap};

    use figment2::Figment;
    use figment2::providers::{Format as _, Toml};
    use probe_rs::integration::FakeProbe;
    use probe_rs::probe::{
        DebugProbeInfo,
        cmsisdap::CmsisDapFactory,
        ftdi::{FtdiSwdConfig, PinLevel, SwdioWiring},
    };

    fn configs(toml: &str) -> ProbeConfigs {
        Figment::from(Toml::string(toml)).extract().unwrap()
    }

    fn is_rejected(toml: &str) -> bool {
        Figment::from(Toml::string(toml))
            .extract::<ProbeConfigs>()
            .is_err()
    }

    fn probe(selector: &str) -> DebugProbeSelector {
        selector.parse().unwrap()
    }

    #[test]
    fn specific_entry_overrides_general_entry() {
        let configs = configs(
            r#"
            ["0403:6010"]
            speed = 1000
            protocol = "jtag"

            ["0403:6010:ABC"]
            speed = 4000

            ["0403:6010-1"]
            speed = 2000
            protocol = "swd"

            ["1234:5678"]
            speed = 1
            "#,
        );

        let config = configs.resolve(&probe("0403:6010:ABC"));
        assert_eq!(config.speed, Some(4000));
        assert_eq!(config.protocol, Some(WireProtocol::Jtag));

        let config = configs.resolve(&probe("0403:6010-1:OTHER"));
        assert_eq!(config.speed, Some(2000));
        assert_eq!(config.protocol, Some(WireProtocol::Swd));

        // The serial number overrides the interface.
        let config = configs.resolve(&probe("0403:6010-1:ABC"));
        assert_eq!(config.speed, Some(4000));
        assert_eq!(config.protocol, Some(WireProtocol::Swd));

        assert_eq!(
            configs.resolve(&probe("1111:2222")),
            DeviceSettings::default()
        );
    }

    #[test]
    fn empty_serial_matches_probe_without_serial() {
        let configs = configs("[\"0403:6010:\"]\nspeed = 1000\n");

        assert_eq!(configs.resolve(&probe("0403:6010:")).speed, Some(1000));
        assert_eq!(configs.resolve(&probe("0403:6010:ABC")).speed, None);
    }

    #[test]
    fn hex_serial_matches_raw_serial() {
        // "AB" in hex.
        let configs = configs("[\"0403:6010:4142\"]\nspeed = 1000\n");

        assert_eq!(configs.resolve(&probe("0403:6010:AB")).speed, Some(1000));
    }

    #[test]
    fn duplicate_selectors_are_rejected() {
        assert!(is_rejected(
            r#"
            ["1a86:55dd"]
            speed = 1

            ["1A86:55DD"]
            speed = 2
            "#
        ));
        assert!(is_rejected(
            r#"
            ["tcp://cmsis-dap@host"]
            speed = 1

            ["tcp://cmsis-dap@HOST:4441"]
            speed = 2
            "#
        ));
    }

    #[test]
    fn invalid_selector_is_rejected() {
        assert!(is_rejected(
            r#"
            ["not a selector"]
            speed = 1
            "#
        ));
    }

    #[test]
    fn driver_settings_replace_each_other() {
        let configs = configs(
            r#"
            ["1a86:55dd".driver]
            type = "ch347"
            reset_pin = "trst"

            ["1a86:55dd:ABC".driver]
            type = "ch347"
            "#,
        );

        let config = configs.resolve(&probe("1a86:55dd:ABC"));
        assert_eq!(
            config.driver,
            Some(DriverConfig::Ch347(Ch347Config::default()))
        );
    }

    #[derive(Debug, Default)]
    struct OneProbeLister {
        list_calls: Cell<usize>,
    }

    impl ProbeLister for OneProbeLister {
        fn open(&self, _selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
            Ok(FakeProbe::new().into_probe())
        }

        fn list_with_access(&self, _selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
            self.list_calls.set(self.list_calls.get() + 1);
            let info = DebugProbeInfo::new(
                "Mock probe",
                0x12,
                0x23,
                Some("ABC".to_owned()),
                &CmsisDapFactory,
                None,
                false,
            );
            vec![ProbeListItem::accessible(info)]
        }
    }

    #[test]
    fn lister_applies_the_entry_with_the_serial_number() {
        let configs = configs(
            r#"
            ["0012:0023:ABC"]
            speed = 1234
            "#,
        );
        let lister = ConfiguredLister::new(OneProbeLister::default(), configs);

        let probe = lister.open(&probe("0012:0023")).unwrap();
        assert_eq!(probe.speed_khz(), 1234);
    }

    /// Lists a probe with the target interface and the serial number of each entry.
    #[derive(Debug)]
    struct ProbesLister(&'static [(u8, &'static str)]);

    impl ProbeLister for ProbesLister {
        fn open(&self, _selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
            Ok(FakeProbe::new().into_probe())
        }

        fn list_with_access(&self, _selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
            let probe = |&(interface, serial_number): &(u8, &str)| {
                let mut info = DebugProbeInfo::new(
                    "Mock probe",
                    0x12,
                    0x23,
                    Some(serial_number.to_owned()),
                    &CmsisDapFactory,
                    Some(interface),
                    false,
                );
                if let ProbeTransport::Usb(usb) = &mut info.transport {
                    usb.target_interface = Some(interface);
                }
                ProbeListItem::accessible(info)
            };
            self.0.iter().map(probe).collect()
        }
    }

    #[test]
    fn all_targets_of_a_probe_use_the_entry_with_its_serial_number() {
        let open = |probes| {
            let configs = configs(
                r#"
                ["0012:0023:ABC"]
                speed = 1234
                "#,
            );
            let lister = ConfiguredLister::new(ProbesLister(probes), configs);
            lister.open(&probe("0012:0023")).unwrap().speed_khz()
        };
        assert_eq!(open(&[(0, "ABC"), (1, "ABC")]), 1234);
        assert_ne!(open(&[(0, "ABC"), (0, "DEF")]), 1234);
    }

    #[test]
    fn lister_lists_only_for_entries_with_a_serial_number() {
        let configs = configs(
            r#"
            ["0012:0023"]
            speed = 1234

            ["0012:0024:ABC"]
            speed = 4321
            "#,
        );
        let lister = ConfiguredLister::new(OneProbeLister::default(), configs);

        let probe = lister.open(&probe("0012:0023")).unwrap();
        assert_eq!(probe.speed_khz(), 1234);
        assert_eq!(lister.inner.list_calls.get(), 0);
    }

    #[test]
    fn serial_number_is_needed_for_entries_with_a_serial_number() {
        let configs = configs(
            r#"
            ["0012:0023:ABC"]
            speed = 1

            ["0012:0024"]
            speed = 1
            "#,
        );

        assert!(configs.needs_serial_number(&probe("0012:0023")));
        assert!(!configs.needs_serial_number(&probe("0012:0023:ABC")));
        assert!(!configs.needs_serial_number(&probe("0012:0024")));
    }

    #[test]
    fn serial_settings_merge() {
        let configs = configs(
            r#"
            ["303a:1001".serial]
            baud = 9600
            dtr = "low"
            usb = "1a86:7523"

            ["303a:1001:ABC".serial]
            dtr = "high"
            port = "COM7"
            "#,
        );

        let serial = configs.resolve(&probe("303a:1001:ABC")).serial;
        assert_eq!(serial.baud, Some(9600));
        assert_eq!(serial.dtr, Some(LineState::High));
        // The specific entry replaces the replacement port of the general entry.
        assert_eq!(serial.port.as_deref(), Some("COM7"));
        assert_eq!(serial.usb, None);
    }

    fn parse(toml: &str) -> Option<DeviceSettings> {
        Figment::from(Toml::string(toml)).extract().ok()
    }

    #[test]
    fn invalid_settings_are_rejected() {
        for toml in [
            "sped = 4000",
            "driver = { type = \"jlink\" }",
            "driver = { type = \"ftdi\", uart = \"e\" }",
            "driver = { type = \"ch347\", reset_pin = \"gpio8\" }",
            "driver = { type = \"ch347\", reset = \"trst\" }",
            // SWCLK, DO and DI are fixed, and the wiring has no default.
            "driver = { type = \"ftdi\", swd = { wiring = \"direct\", pins = { d1 = \"high\" } } }",
            "driver = { type = \"ftdi\", swd = { wiring = \"direct\", pins = { c8 = \"high\" } } }",
            "driver = { type = \"ftdi\", swd = { pins = { d3 = \"high\" } } }",
        ] {
            assert!(parse(toml).is_none(), "{toml}");
        }
        let settings = parse("driver = { type = \"ch347\", reset_pin = \"trst\" }").unwrap();
        assert!(matches!(settings.driver, Some(DriverConfig::Ch347(_))));
    }

    #[test]
    fn ftdi_swd_wiring_is_read_from_toml() {
        let settings = parse(
            r#"
            [driver]
            type = "ftdi"

            [driver.swd]
            wiring = { buffer = { enable = "c4", active = "low" } }
            pins = { d5 = "low", c5 = "high" }
            "#,
        );

        let expected = FtdiSwdConfig {
            wiring: SwdioWiring::Buffer {
                enable: "c4".parse().unwrap(),
                active: PinLevel::Low,
            },
            pins: BTreeMap::from([
                ("d5".parse().unwrap(), PinLevel::Low),
                ("c5".parse().unwrap(), PinLevel::High),
            ]),
        };
        let Some(DriverConfig::Ftdi(config)) = settings.unwrap().driver else {
            panic!("expected FTDI driver settings");
        };
        assert_eq!(config.swd, Some(expected));
    }

    #[test]
    fn unconnected_reset_line_refuses_connect_under_reset() {
        let mut probe = FakeProbe::new().into_probe();
        let settings = parse("reset_line_connected = false").unwrap();
        settings.apply(&mut probe).unwrap();

        assert!(matches!(
            probe.attach_to_unspecified_under_reset(),
            Err(probe_rs::Error::Arm(
                probe_rs::architecture::arm::ArmError::Probe(
                    DebugProbeError::ResetLineNotConnected
                )
            ))
        ));
    }

    #[test]
    fn serial_settings_override_the_driver_defaults() {
        let settings = "baud = 9600\ndtr = \"low\"\nusb = \"1a86:7523\"";
        let serial = parse(&format!("[serial]\n{settings}")).unwrap().serial;

        let mut settings = SerialSettings::default();
        serial.apply(&mut settings);
        assert_eq!(settings.baud, 9600);
        assert_eq!(settings.dtr, LineState::Low);
        assert_eq!(settings.rts, LineState::Keep);

        let Some(PortSelector::Usb(filter)) = serial.replacement().unwrap() else {
            panic!("Expected a USB port");
        };
        assert_eq!(filter.vendor_id, Some(0x1a86));
        assert_eq!(filter.product_id, Some(0x7523));

        let serial = parse("serial.port = \"COM7\"").unwrap().serial;
        assert_eq!(
            serial.replacement().unwrap(),
            Some(PortSelector::Name("COM7".to_string()))
        );
    }
}
