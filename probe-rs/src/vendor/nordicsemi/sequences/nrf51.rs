//! Sequences for nRF51 devices

use std::sync::Arc;

use super::deassert_with_system_reset;
use crate::architecture::arm::{
    ArmDebugInterface, ArmError, FullyQualifiedApAddress, sequences::ArmDebugSequence,
    traits::DebugPortWire,
};

/// Marker struct indicating initialization sequencing for nRF51 family parts.
#[derive(Debug)]
pub struct Nrf51 {}

impl Nrf51 {
    /// Create the sequencer for the nRF51 family of parts.
    pub fn create() -> Arc<Self> {
        Arc::new(Self {})
    }
}

impl ArmDebugSequence for Nrf51 {
    fn reset_hardware_assert(&self, _interface: &mut dyn DebugPortWire) -> Result<(), ArmError> {
        // nRESET shares its pin with SWDIO, and the pin does not reset the chip in debug
        // interface mode.
        Ok(())
    }

    fn reset_hardware_deassert(
        &self,
        interface: &mut dyn ArmDebugInterface,
        default_ap: &FullyQualifiedApAddress,
    ) -> Result<(), ArmError> {
        deassert_with_system_reset(interface, default_ap)
    }
}
