//! Chip detection by identification registers, for the
//! [`IdRegister`](ChipDetectionMethod::IdRegister) method.

use std::collections::HashMap;

use probe_rs_target::{
    ApAddress,
    chip_detection::{ChipDetectionMethod, IdArchitecture},
};

use crate::{
    architecture::arm::{
        ApV2Address, ArmChipInfo, ArmDebugInterface, ArmError, FullyQualifiedApAddress,
        dp::DpAddress,
    },
    config::Registry,
};

/// Identifies the chip by its JEP106 code combined with identification registers. Returns the
/// target name.
pub(crate) fn identify(
    registry: &Registry,
    interface: &mut dyn ArmDebugInterface,
    chip_info: &ArmChipInfo,
) -> Option<String> {
    let methods = registry.families().iter().flat_map(|family| {
        family
            .chip_detection
            .iter()
            .filter_map(ChipDetectionMethod::as_id_register)
            .filter_map(move |method| {
                let IdArchitecture::Arm(arm) = &method.architecture;
                let matches = arm.rom_table_manufacturer.or(family.manufacturer)
                    == Some(chip_info.manufacturer)
                    && arm.rom_table_part.is_none_or(|part| part == chip_info.part);
                matches.then_some((method, arm))
            })
    });

    let mut reader = Reader {
        interface,
        values: HashMap::new(),
        accessible: HashMap::new(),
    };

    for (method, arm) in methods {
        let ap = match &arm.ap {
            Some(ap) => fully_qualified_ap(chip_info.access_port.dp(), ap),
            None => chip_info.access_port.clone(),
        };

        let matches = method.fingerprint.iter().all(|register| {
            reader
                .read(&ap, register.address)
                .is_some_and(|value| register.matches(value))
        });
        if !matches {
            continue;
        }
        let selector = &method.selector;
        let Some(value) = reader.read(&ap, selector.address) else {
            continue;
        };
        if let Some(target) = selector.variant(value) {
            return Some(target.to_owned());
        }
    }

    None
}

fn fully_qualified_ap(dp: DpAddress, ap: &ApAddress) -> FullyQualifiedApAddress {
    match ap {
        ApAddress::V1(ap) => FullyQualifiedApAddress::v1_with_dp(dp, *ap),
        ApAddress::V2(ap) => FullyQualifiedApAddress::v2_with_dp(dp, ApV2Address::new(*ap)),
    }
}

/// Reads identification registers. Families share registers, so each is read once, and failures
/// are cached too.
struct Reader<'a> {
    interface: &'a mut dyn ArmDebugInterface,
    values: HashMap<(FullyQualifiedApAddress, u64), Option<u32>>,
    accessible: HashMap<FullyQualifiedApAddress, bool>,
}

impl Reader<'_> {
    fn read(&mut self, ap: &FullyQualifiedApAddress, address: u64) -> Option<u32> {
        if !self.is_accessible(ap) {
            return None;
        }

        let key = (ap.clone(), address);
        if let Some(value) = self.values.get(&key) {
            return *value;
        }

        let value = match self.read_memory(ap, address) {
            Ok(value) => {
                tracing::debug!(?ap, "ID register {address:#010x}: {value:#010x}");
                Some(value)
            }
            Err(error) => {
                tracing::debug!(
                    ?ap,
                    "Failed to read the ID register {address:#010x}: {error}"
                );
                None
            }
        };
        self.values.insert(key, value);
        value
    }

    fn is_accessible(&mut self, ap: &FullyQualifiedApAddress) -> bool {
        if let Some(accessible) = self.accessible.get(ap) {
            return *accessible;
        }

        let status = self
            .interface
            .memory_interface(ap)
            .and_then(|mut memory| memory.generic_status());
        let accessible = matches!(status, Ok(status) if status.DeviceEn());
        if !accessible {
            tracing::debug!(?ap, ?status, "Cannot read the ID registers");
        }
        self.accessible.insert(ap.clone(), accessible);
        accessible
    }

    fn read_memory(&mut self, ap: &FullyQualifiedApAddress, address: u64) -> Result<u32, ArmError> {
        self.interface.memory_interface(ap)?.read_word_32(address)
    }
}
