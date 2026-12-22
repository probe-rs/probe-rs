//! SiFive vendor support.

use probe_rs_target::Chip;

use crate::{config::DebugSequence, vendor::Vendor};

pub mod sequences;

/// SiFive vendor.
#[derive(docsplay::Display)]
pub struct Sifive;

impl Vendor for Sifive {
    fn try_create_debug_sequence(&self, chip: &Chip) -> Option<DebugSequence> {
        if chip.name.starts_with("FU740") {
            Some(DebugSequence::Riscv(sequences::SifiveSequence::create()))
        } else {
            None
        }
    }
}
