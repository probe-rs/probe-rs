//! A device in the configuration file.

use std::any::Any;

use anyhow::Context as _;
use probe_rs::probe::{
    DebugProbeError, DebugProbeSelector, Probe, WireProtocol,
    ch347::{Ch347, Ch347Config},
    ftdi::{FtdiConfig, FtdiProbe},
    target_serial::{HostSerialPort, LineState, PortSelector, SerialSettings, TargetSerial},
    usb_util::UsbSerialFilter,
};
use serde::{Deserialize, Deserializer, Serialize};

/// A device and its settings. A `None` field keeps the default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceConfig {
    /// The probe of the device. Each field that the selector leaves out matches every probe.
    pub probe: DebugProbeSelector,
    /// The protocol speed in kHz, if the command does not set it.
    pub speed: Option<u32>,
    /// The wire protocol, if the command does not set it.
    #[serde(default, deserialize_with = "deserialize_protocol")]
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
    #[serde(default)]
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

impl DeviceConfig {
    /// The device on `probe` with default settings.
    pub fn new(probe: DebugProbeSelector) -> Self {
        Self {
            probe,
            speed: None,
            protocol: None,
            reset_line_connected: None,
            driver: None,
            serial: SerialConfig::default(),
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    use figment2::Figment;
    use figment2::providers::{Format as _, Toml};
    use probe_rs::integration::FakeProbe;
    use probe_rs::probe::ftdi::{FtdiSwdConfig, PinLevel, SwdioWiring};
    use std::collections::BTreeMap;

    /// Parses a device with these settings.
    fn parse(settings: &str) -> Option<DeviceConfig> {
        let toml = format!("probe = \"0012:0001\"\n{settings}");
        Figment::from(Toml::string(&toml)).extract().ok()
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
