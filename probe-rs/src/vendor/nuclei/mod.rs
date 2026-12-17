//! Nuclei vendor support for RISC-V cores.

use probe_rs_target::Chip;

use crate::{config::DebugSequence, vendor::Vendor};

pub mod sequences;

/// Nuclei Technology Corporation
#[derive(docsplay::Display)]
pub struct Nuclei;

impl Vendor for Nuclei {
    fn try_create_debug_sequence(&self, chip: &Chip) -> Option<DebugSequence> {
        if chip.name.starts_with("Nuclei") {
            Some(DebugSequence::Riscv(sequences::NucleiSequence::create()))
        } else {
            None
        }
    }
}
