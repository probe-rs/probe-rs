//! Bouffalo Lab vendor support.

use probe_rs_target::Chip;

use crate::{config::DebugSequence, vendor::Vendor};

mod sequences;

/// Bouffalo Lab.
#[derive(docsplay::Display)]
pub struct BouffaloLab;

impl Vendor for BouffaloLab {
    fn try_create_debug_sequence(&self, chip: &Chip) -> Option<DebugSequence> {
        matches!(chip.name.as_str(), "BL702" | "BL704" | "BL706")
            .then(|| DebugSequence::Riscv(sequences::Bl70x::create()))
    }
}

#[cfg(test)]
mod tests {
    use crate::{config::Registry, vendor::id_register::identify_jtag};

    const TAP_ID: u32 = 0x2000_0e05;
    const DEVICE_INFO: u64 = 0x4000_7074;

    fn detect(registry: &Registry, device_info: u32) -> Option<String> {
        identify_jtag(registry, TAP_ID, |address| {
            (address == DEVICE_INFO).then_some(device_info)
        })
    }

    #[test]
    fn detects_packages_without_using_flash_configuration_bits() {
        let registry = Registry::from_builtin_families();
        for (package, expected) in [(0, "BL702"), (1, "BL704"), (2, "BL706")] {
            let name = detect(&registry, (package << 30) | 0x3fff_ffff).unwrap();
            assert_eq!(name, expected);
            let target = registry.get_target_by_name(&name).unwrap();
            assert_eq!(target.cores.len(), 1);
            if expected == "BL706" {
                assert_eq!(target.flash_algorithms.len(), 1);
                let raw = &target.flash_algorithms[0];
                assert_eq!(raw.flash_properties.address_range, 0x2300_0000..0x2310_0000);
                assert!(raw.pc_read.is_some());
                assert!(raw.pc_erase_all.is_none());
                crate::flashing::FlashAlgorithm::assemble_from_raw_with_core(raw, "main", &target)
                    .unwrap();
            } else {
                assert!(target.flash_algorithms.is_empty());
            }
        }
        assert_eq!(detect(&registry, u32::MAX), None);
    }
}
