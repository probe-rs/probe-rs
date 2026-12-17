//! Espressif device support for probe-rs

use probe_rs::{Error, config::DebugSequence, plugin, vendor::Vendor};
use probe_rs_target::{Chip, ChipFamily};
use sequences::{
    esp32::ESP32, esp32c2::ESP32C2, esp32c3::ESP32C3, esp32c5::ESP32C5, esp32c6::ESP32C6,
    esp32c61::ESP32C61, esp32h2::ESP32H2, esp32h4::ESP32H4, esp32p4::ESP32P4, esp32s2::ESP32S2,
    esp32s3::ESP32S3, esp32s31::ESP32S31,
};

use crate::{espusbjtag::EspUsbJtagFactory, image_format::IdfLoaderFactory};

pub mod espusbjtag;
pub mod image_format;
pub mod sequences;

pub fn register_plugin() {
    let targets = targets();
    plugin::register_plugin(plugin::Plugin {
        vendors: &[&Espressif],
        image_formats: &[&IdfLoaderFactory],
        targets: &targets,
        probe_drivers: &[&EspUsbJtagFactory],
    });
}

fn targets() -> Vec<ChipFamily> {
    const ESPRESSIF_TARGETS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/targets.postcard"));

    postcard::from_bytes(ESPRESSIF_TARGETS)
        .expect("Failed to deserialize builtin targets. This is a bug")
}

/// Espressif
#[derive(docsplay::Display)]
struct Espressif;

impl Vendor for Espressif {
    fn try_create_debug_sequence(&self, chip: &Chip) -> Option<DebugSequence> {
        let sequence = if chip.name.eq_ignore_ascii_case("esp32s2") {
            DebugSequence::Xtensa(ESP32S2::create())
        } else if chip.name.eq_ignore_ascii_case("esp32s3") {
            DebugSequence::Xtensa(ESP32S3::create())
        } else if chip.name.eq_ignore_ascii_case("esp32c2") {
            DebugSequence::Riscv(ESP32C2::create())
        } else if chip.name.eq_ignore_ascii_case("esp32c3") {
            DebugSequence::Riscv(ESP32C3::create())
        } else if chip.name.eq_ignore_ascii_case("esp32c5") {
            DebugSequence::Riscv(ESP32C5::create())
        } else if chip.name.eq_ignore_ascii_case("esp32c61") {
            DebugSequence::Riscv(ESP32C61::create())
        } else if chip.name.eq_ignore_ascii_case("esp32c6") {
            DebugSequence::Riscv(ESP32C6::create())
        } else if chip.name.eq_ignore_ascii_case("esp32h2") {
            DebugSequence::Riscv(ESP32H2::create())
        } else if chip.name.eq_ignore_ascii_case("esp32h4") {
            DebugSequence::Riscv(ESP32H4::create())
        } else if chip.name.eq_ignore_ascii_case("esp32p4") {
            DebugSequence::Riscv(ESP32P4::create())
        } else if chip.name.eq_ignore_ascii_case("esp32s31") {
            DebugSequence::Riscv(ESP32S31::create())
        } else if chip.name.eq_ignore_ascii_case("esp32") {
            DebugSequence::Xtensa(ESP32::create())
        } else {
            return None;
        };

        Some(sequence)
    }
}

#[cfg(test)]
mod tests {
    use probe_rs::{
        config::{Registry, RegistryError},
        flashing::FlashAlgorithm,
    };

    #[test]
    fn validate_builtin() {
        crate::register_plugin();

        // We can't just disable the builtin targets, because of the workspace. Let's build
        // up the registry manually.
        let mut registry = Registry::new();

        // Register our targets, this validates them.
        for target in crate::targets() {
            match registry.add_target_family(target.clone()) {
                Ok(_) => {}
                Err(RegistryError::InvalidChipFamilyDefinition(_, error)) => {
                    panic!("{}: Invalid chip family definition: {}", target.name, error)
                }
                Err(other) => {
                    panic!("Unexpected error: {:?}", other)
                }
            }
        }

        for family in registry.families() {
            for target in family.variants() {
                let target = registry.get_target_by_name(&target.name).unwrap();

                for raw_flash_algo in target.flash_algorithms.iter() {
                    for core in raw_flash_algo.cores.iter() {
                        if let Err(error) = FlashAlgorithm::assemble_from_raw_with_core(
                            raw_flash_algo,
                            core,
                            &target,
                        ) {
                            panic!(
                                "Failed to initialize flash algorithm ({}, {}, {core}): {error}",
                                target.name, raw_flash_algo.name
                            )
                        }
                    }
                }
            }
        }
    }
}
