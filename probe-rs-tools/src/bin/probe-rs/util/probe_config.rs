//! The probe table of the configuration file: settings for each probe.

use std::collections::HashMap;

use probe_rs::probe::DebugProbeSelector;
use serde::{Deserialize, Deserializer, Serialize};

use crate::util::device_settings::{DeviceSettings, SerialConfig};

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
}

#[cfg(test)]
mod tests {
    use super::*;
    use figment2::Figment;
    use figment2::providers::{Format as _, Toml};
    use probe_rs::probe::{WireProtocol, ch347::Ch347Config, target_serial::LineState};

    use crate::util::device_settings::DriverConfig;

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
}
