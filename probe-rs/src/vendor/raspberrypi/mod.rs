//! RaspberryPi microcontroller support
use probe_rs_target::Chip;
use sequences::rp235x::Rp235x;
use sequences::rp2040::Rp2040;

use crate::{
    architecture::arm::{ArmChipInfo, ArmDebugInterface, FullyQualifiedApAddress, dp::DpAddress},
    config::{DebugSequence, Registry},
    error::Error,
    vendor::Vendor,
};

pub mod sequences;

/// Raspberry Pi
#[derive(docsplay::Display)]
pub struct RaspberryPi;

impl Vendor for RaspberryPi {
    fn try_create_debug_sequence(&self, chip: &Chip) -> Option<DebugSequence> {
        let sequence = if chip.name.starts_with("RP2040") {
            DebugSequence::Arm(Rp2040::create())
        } else if chip.name.starts_with("RP235") {
            DebugSequence::Arm(Rp235x::create())
        } else {
            return None;
        };
        Some(sequence)
    }

    fn try_detect_arm_chip(
        &self,
        _registry: &Registry,
        interface: &mut dyn ArmDebugInterface,
        _chip_info: &ArmChipInfo,
    ) -> Result<Option<String>, Error> {
        const CHIPID_RP2040: u32 = 0x0000_2927;

        // Check for RP2040. We can immediately rule out RP2040 existing if we aren't probing via multidrop.
        if let Some(DpAddress::Multidrop(dp)) = interface.current_debug_port() {
            let ap = FullyQualifiedApAddress::v1_with_dp(DpAddress::Multidrop(dp), 0);
            // Read SYSINFO.CHIP_ID and compare against RP2040 chip_id
            if let Ok(mut memory) = interface.memory_interface(&ap)
                && let Ok(chip_id) = memory.read_word_32(0x4000_0000)
                && (chip_id & 0x0fff_ffff) == CHIPID_RP2040
            {
                return Ok(Some("RP2040".to_string()));
            }
        }

        Ok(None)
    }
}
