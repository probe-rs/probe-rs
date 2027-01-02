//! The connected probes that a client may use, with their settings from the configuration file.

use std::sync::Arc;

use probe_rs::probe::{
    DebugProbeError, DebugProbeInfo, DebugProbeSelector, Probe,
    list::{ProbeListItem, ProbeLister, group_by_target},
};

use crate::rpc::functions::ProbeAccess;
use crate::util::device_config::DeviceConfig;

pub use crate::util::probe_config::Devices;

/// One target of a connected probe.
#[derive(Debug, Clone)]
pub struct Device {
    pub config: DeviceConfig,
    /// The ways to reach the target, the preferred one first. Never empty.
    entries: Vec<ProbeListItem>,
}

impl Device {
    pub fn entries(&self) -> &[ProbeListItem] {
        &self.entries
    }

    /// The probe as its preferred driver lists it.
    pub fn probe(&self) -> &DebugProbeInfo {
        &self.entries[0].info
    }
}

/// Returns one device for each driver that lists a probe, so that the user can choose the driver.
pub fn list_entries(devices: Vec<Device>) -> Vec<Device> {
    let mut list = Vec::new();
    for mut device in devices {
        let others = device.entries.split_off(1);
        let others = others.into_iter().map(|entry| Device {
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

    /// Returns one device for each target that `selector` selects. Without a selector, returns
    /// every device.
    pub fn find(&self, selector: Option<&DebugProbeSelector>) -> Vec<Device> {
        let mut list = self.lister.list_with_access(selector);
        list.retain(|entry| self.access.allows(&DebugProbeSelector::from(&entry.info)));

        let targets = group_by_target(list).into_iter();
        targets
            .map(|entries| {
                let selector = DebugProbeSelector::from(&entries[0].info);
                let config = self.devices.resolve(&selector);
                Device { config, entries }
            })
            .collect()
    }

    /// Opens `device` with its settings. Set the command line options after this.
    pub fn open(&self, device: &Device) -> Result<Probe, DebugProbeError> {
        let selector = DebugProbeSelector::from(device.probe());
        let mut probe = self.lister.open(&selector)?;
        device.config.apply(&mut probe)?;
        Ok(probe)
    }

    /// Whether the probe of `device` is still in the probe list.
    pub fn is_listed(&self, device: &Device) -> bool {
        let selector = DebugProbeSelector::from(device.probe());
        !self.lister.list(Some(&selector)).is_empty()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    use figment2::Figment;
    use figment2::providers::{Format as _, Toml};
    use probe_rs::integration::{FakeProbe, FakeProbeFactory};
    use probe_rs::probe::ProbeCreationError;

    /// Lists these probes. Opens those that do not have interface 2.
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
            let is_selected =
                |probe: &&DebugProbeInfo| selector.is_none_or(|s| s.matches_probe(probe));
            let selected = self.0.iter().filter(is_selected).cloned();
            selected.map(ProbeListItem::accessible).collect()
        }
    }

    pub(crate) fn probe(
        product_id: u16,
        serial_number: &str,
        interface: Option<u8>,
    ) -> DebugProbeInfo {
        DebugProbeInfo::new(
            "Mock probe",
            0x12,
            product_id,
            Some(serial_number.to_owned()),
            &FakeProbeFactory,
            interface,
            false,
        )
    }

    pub(crate) fn finder(probes: Vec<DebugProbeInfo>, configs: &str) -> DeviceFinder {
        let configs = Figment::from(Toml::string(configs)).extract().unwrap();
        DeviceFinder::new(
            Arc::new(ListLister(probes)),
            Arc::new(configs),
            ProbeAccess::All,
        )
    }

    #[test]
    fn the_settings_of_the_probe_apply() {
        let finder = finder(
            vec![probe(1, "A", None), probe(1, "B", None)],
            "[\"0012:0001:A\"]\nspeed = 1234",
        );

        // The selector does not need the serial number.
        let found = finder.find(Some(&"0012:0001".parse().unwrap()));
        assert_eq!(found.len(), 2);
        assert_eq!(finder.open(&found[0]).unwrap().speed_khz(), 1234);
        assert_ne!(finder.open(&found[1]).unwrap().speed_khz(), 1234);
    }

    #[test]
    fn a_forbidden_probe_is_not_found() {
        let access = ProbeAccess::Allow(vec!["0012:0001".to_owned().try_into().unwrap()]);
        let probes = vec![probe(1, "A", None), probe(2, "B", None)];
        let finder = finder(probes, "").with_access(access);

        assert_eq!(finder.find(None).len(), 1);
        assert!(finder.find(Some(&"0012:0002".parse().unwrap())).is_empty());
    }

    #[test]
    fn a_device_opens_only_through_its_first_entry() {
        let finder = finder(vec![probe(1, "A", Some(2)), probe(1, "A", Some(5))], "");

        let found = finder.find(None);
        assert_eq!(found.len(), 1);
        assert!(finder.open(&found[0]).is_err());

        let found = finder.find(Some(&"0012:0001-5".parse().unwrap()));
        assert!(finder.open(&found[0]).is_ok());
    }
}
