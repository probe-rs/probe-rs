//! Chip detection by identification registers, for the
//! [`IdRegister`](ChipDetectionMethod::IdRegister) method.

use std::collections::HashMap;

use probe_rs_target::chip_detection::{ChipDetectionMethod, RegisterWidth};

use crate::{
    architecture::arm::{ArmChipInfo, ArmDebugInterface},
    config::Registry,
};

/// Identifies the chip by its JEP106 code combined with an identification register. Returns the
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
                .map(move |method| (family, method))
        })
        .filter(|(family, method)| {
            method.rom_table_manufacturer.or(family.manufacturer) == Some(chip_info.manufacturer)
                && method
                    .rom_table_part
                    .is_none_or(|part| part == chip_info.part)
        })
        .map(|(_, method)| method)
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
    let mut read = |address: u64, width: Option<RegisterWidth>| {
        let width = width.unwrap_or(RegisterWidth::U32);
        *values.entry((address, width)).or_insert_with(|| {
            let value = match width {
                RegisterWidth::U8 => memory.read_word_8(address).map(u32::from),
                RegisterWidth::U16 => memory.read_word_16(address).map(u32::from),
                RegisterWidth::U32 => memory.read_word_32(address),
            };
            match value {
                Ok(value) => {
                    tracing::debug!("ID register {address:#010x}: {value:#010x}");
                    Some(value)
                }
                Err(error) => {
                    tracing::debug!("Failed to read the ID register {address:#010x}: {error}");
                    None
                }
            }
        })
    };

    for method in methods {
        let matches = method.matches().all(|(register, field, expected)| {
            read(register.address, register.width)
                .is_some_and(|value| field.extract(value) == expected)
        });
        if !matches {
            continue;
        }
        let Some((register, field, targets)) = method.selector() else {
            continue;
        };
        let Some(value) = read(register.address, register.width) else {
            continue;
        };
        if let Some(target) = targets.get(&field.extract(value)) {
            return Some(target.clone());
        }
    }

    None
}
