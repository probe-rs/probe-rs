//! HiSilicon BS2X support.
//!
//! Select the chip explicitly and use SWD. The application core's RISC-V
//! Debug Module is exposed through CoreSight AP1.

use std::sync::Arc;

use probe_rs_target::Chip;

use crate::{config::DebugSequence, vendor::Vendor};
use sequences::bs2x::Bs2x;

pub mod sequences;

/// HiSilicon
#[derive(docsplay::Display)]
pub struct HiSilicon;

impl Vendor for HiSilicon {
    fn try_create_debug_sequence(&self, chip: &Chip) -> Option<DebugSequence> {
        (chip.name == "BS21E").then(|| DebugSequence::Arm(Arc::new(Bs2x)))
    }
}
