//! NXP debug sequences.

use crate::{
    MemoryMappedRegister,
    architecture::arm::{
        ArmError,
        core::{
            Dfsr,
            cortex_m::{Demcr, clear_dfsr},
        },
        memory::ArmMemoryInterface,
    },
};

pub mod mcx;
pub mod mcx_verify;
pub mod mimxrt7xx;
pub mod mkl82;
pub mod nxp_armv6m;
pub mod nxp_armv7m;
pub mod nxp_armv8m;

/// Turns the DWT on for a watchpoint that halts the core during a reset. Returns the DEMCR value
/// from before, for [`restore_dwt_after_reset`].
fn enable_dwt_for_reset(memory: &mut dyn ArmMemoryInterface) -> Result<Demcr, ArmError> {
    // The DFSR bits are sticky. A trap from before the reset must not count as the watchpoint.
    clear_dfsr(memory)?;

    let previous = memory.read_word_32(Demcr::get_mmio_address())?;
    let mut demcr = Demcr(previous);
    demcr.set_trcena(true);
    memory.write_word_32(Demcr::get_mmio_address(), demcr.into())?;
    memory.flush()?;
    Ok(Demcr(previous))
}

/// Turns the DWT off again if it was off before the reset.
///
/// If the watchpoint did not halt the core, the application can already run and use the DWT, so
/// the DWT stays on.
fn restore_dwt_after_reset(
    memory: &mut dyn ArmMemoryInterface,
    previous: Demcr,
) -> Result<(), ArmError> {
    if previous.trcena() {
        return Ok(());
    }
    let dfsr = Dfsr(memory.read_word_32(Dfsr::get_mmio_address())?);
    if !dfsr.dwttrap() {
        return Ok(());
    }

    let mut demcr = Demcr(memory.read_word_32(Demcr::get_mmio_address())?);
    demcr.set_trcena(false);
    memory.write_word_32(Demcr::get_mmio_address(), demcr.into())?;
    memory.flush()
}
