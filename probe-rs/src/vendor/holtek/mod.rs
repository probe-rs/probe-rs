//! Holtek vendor support (HT32 series)

use probe_rs_target::Chip;

use crate::{config::DebugSequence, vendor::Vendor};

/// Holtek
#[derive(docsplay::Display)]
pub struct Holtek;

impl Vendor for Holtek {
    fn try_create_debug_sequence(&self, _chip: &Chip) -> Option<DebugSequence> {
        // No special debug sequence for Holtek targets for now.
        None
    }
}
