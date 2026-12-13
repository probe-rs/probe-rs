//! Chip detection by identification registers, for the
//! [`IdRegister`](ChipDetectionMethod::IdRegister) method.

use std::collections::HashMap;

use probe_rs_target::chip_detection::{ChipDetectionMethod, IdArchitecture};

use crate::{
    architecture::arm::{ArmChipInfo, ArmDebugInterface},
    config::Registry,
};

/// Identifies the chip by its JEP106 code combined with identification registers. Returns the
/// target name.
pub(crate) fn identify(
    registry: &Registry,
    interface: &mut dyn ArmDebugInterface,
    chip_info: &ArmChipInfo,
) -> Option<String> {
    let mut methods = registry
        .families()
        .iter()
        .flat_map(|family| {
            family
                .chip_detection
                .iter()
                .filter_map(ChipDetectionMethod::as_id_register)
                .filter(move |method| {
                    let IdArchitecture::Arm(arm) = &method.architecture;
                    arm.rom_table_manufacturer.or(family.manufacturer)
                        == Some(chip_info.manufacturer)
                        && arm.rom_table_part.is_none_or(|part| part == chip_info.part)
                })
        })
        .peekable();
    methods.peek()?;

    let ap = &chip_info.access_port;
    let mut memory = interface
        .memory_interface(ap)
        .inspect_err(|error| tracing::debug!(?ap, %error, "Cannot read the ID registers"))
        .ok()?;

    // Check if the AP is accessible
    let status = memory.generic_status();
    if !matches!(status, Ok(status) if status.DeviceEn()) {
        tracing::debug!(?ap, ?status, "Cannot read the ID registers");
        return None;
    }

    // Families share registers, so read each once. Failures are cached too.
    let mut values = HashMap::new();
    let mut read = |address: u64| {
        *values
            .entry(address)
            .or_insert_with(|| match memory.read_word_32(address) {
                Ok(value) => {
                    tracing::debug!("ID register {address:#010x}: {value:#010x}");
                    Some(value)
                }
                Err(error) => {
                    tracing::debug!("Failed to read the ID register {address:#010x}: {error}");
                    None
                }
            })
    };

    for method in methods {
        let matches = method
            .fingerprint
            .iter()
            .all(|register| read(register.address).is_some_and(|value| register.matches(value)));
        if !matches {
            continue;
        }
        let selector = &method.selector;
        let Some(value) = read(selector.address) else {
            continue;
        };
        if let Some(target) = selector.variant(value) {
            return Some(target.to_owned());
        }
    }

    None
}
