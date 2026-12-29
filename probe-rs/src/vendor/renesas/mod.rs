//! Renesas vendor support.

use std::borrow::Cow;

use jep106::JEP106Code;
use probe_rs_target::{Chip, chip_detection::ChipDetectionMethod};

use crate::{
    Error,
    architecture::arm::{
        ArmChipInfo, ArmDebugInterface,
        dp::{DpRegister as _, TARGETID},
    },
    config::{DebugSequence, Registry},
    vendor::Vendor,
};

/// Renesas
#[derive(docsplay::Display)]
pub struct Renesas;

const JEP_RENESAS: JEP106Code = JEP106Code::new(0x4, 0x23);

impl Vendor for Renesas {
    fn try_create_debug_sequence(&self, _chip: &Chip) -> Option<DebugSequence> {
        None
    }

    fn try_detect_arm_chip(
        &self,
        registry: &Registry,
        interface: &mut dyn ArmDebugInterface,
        chip_info: &ArmChipInfo,
    ) -> Result<Option<String>, Error> {
        // Renesas provides part number registers (PNRn) for most of the RA variants.  However
        // where the registers live depends on the actual chip itself, often in areas that other
        // variants consider "reserved, do not touch". There should be four registers for a total
        // of 16 bytes with the data being zero padded.
        //
        // To narrow down the location of the PNR registers the reference manuals define PIDR 0 and
        // PIDR 1 for the CoreSight™ ROM table, and this will provide the TARGETID value.
        // Typically: ((PIDR0 << 4) | (PIDR1 & 0x0F))
        //
        // For future variants: ensure that if the TARGETID is shared with another variant that
        // the PNR registers are at the same location. If there is a conflict, this logic needs to
        // be reworked.

        if chip_info.manufacturer != JEP_RENESAS {
            return Ok(None);
        }

        let access_port = &chip_info.access_port;

        let target_id =
            TARGETID(interface.read_raw_dp_register(access_port.dp(), TARGETID::ADDRESS)?);
        let target_pn = target_id.tpartno();

        let mut part_number = [0_u8; 16];

        for family in registry.families() {
            for info in family
                .chip_detection
                .iter()
                .filter_map(ChipDetectionMethod::as_renesas_pnr)
            {
                if target_pn != info.target_id {
                    continue;
                }

                interface
                    .probe_memory(access_port)?
                    .detached()
                    .read_8(info.mcu_pn_base as _, &mut part_number)?;

                let Ok(part_number) = std::str::from_utf8(&part_number) else {
                    continue;
                };

                let part_number: Cow<str> = match info.reverse_string {
                    true => Cow::Owned(part_number.chars().rev().collect()),
                    false => Cow::Borrowed(part_number),
                };
                let part_number = part_number.trim();

                for variant in family.variants.iter() {
                    if part_number.starts_with(&variant.name) {
                        tracing::info!("Variant match: {}", variant.name);
                        return Ok(Some(variant.name.clone()));
                    }
                }
            }
        }

        Ok(None)
    }
}
