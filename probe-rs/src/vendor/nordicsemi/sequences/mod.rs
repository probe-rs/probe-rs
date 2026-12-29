//! Nordic Semiconductor debug sequences.

use crate::architecture::arm::{
    ArmDebugInterface, ArmError, FullyQualifiedApAddress, Pins, sequences::cortex_m_reset_system,
};

mod nrf;

pub mod nrf51;
pub mod nrf52;
pub mod nrf53;
pub mod nrf54l;
pub mod nrf91;

/// Ends an attach under reset with a software reset, for chips that are attached to while they run.
fn deassert_with_system_reset(
    interface: &mut dyn ArmDebugInterface,
    default_ap: &FullyQualifiedApAddress,
) -> Result<(), ArmError> {
    // A probe without raw SWD access asserts nRESET with its own command, not through the sequence.
    let mut n_reset = Pins(0);
    n_reset.set_nreset(true);
    let n_reset = u32::from(n_reset.0);
    interface.swj_pins(n_reset, n_reset, 0)?;

    let mut memory = interface.memory_interface(default_ap)?;
    cortex_m_reset_system(&mut *memory)
}
