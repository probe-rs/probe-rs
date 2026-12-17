//! Implement chip-specific dual-core reset for RP235x

use crate::architecture::arm::armv6m::Demcr;
use crate::architecture::arm::dp::{Ctrl, DpAddress, DpRegister};
use crate::architecture::arm::memory::ArmMemoryInterface;
use crate::architecture::arm::sequences::{ArmDebugSequence, cortex_m_reset_system};
use crate::architecture::arm::{ApV2Address, ArmError, FullyQualifiedApAddress};
use crate::{Error, MemoryInterface, MemoryMappedRegister};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SIO_CPUID_OFFSET: u64 = 0xd000_0000;
const RP_AP: FullyQualifiedApAddress =
    FullyQualifiedApAddress::v2_with_dp(DpAddress::Default, ApV2Address(Some(0x80000)));

/// An address in RAM, used for validating that the core is working.
const RAM_ADDRESS: u64 = 0x2000_0000;

/// Speed to use during the rescue reset sequence. The RP2350's debug
/// subsystem needs time to reinitialize after RESCUE_RESTART; running
/// at a low speed naturally spaces out the transactions enough that we
/// don't race the chip's internal reset sequencer.
const RESET_SPEED_KHZ: u32 = 1_000;

/// Debug implementation for RP235x
#[derive(Debug)]
pub struct Rp235x {}

impl Rp235x {
    /// Create a debug sequencer for a Raspberry Pi RP235x
    pub fn create() -> Arc<Self> {
        Arc::new(Rp235x {})
    }
}

impl ArmDebugSequence for Rp235x {
    fn reset_system(
        &self,
        core: &mut dyn ArmMemoryInterface,
        core_type: crate::CoreType,
        debug_base: Option<u64>,
    ) -> Result<(), ArmError> {
        tracing::trace!("reset_system(interface, {core_type:?}, {debug_base:x?})");
        // Only perform a system reset from core 0
        let core_id = core.read_word_32(SIO_CPUID_OFFSET)?;
        if core_id != 0 {
            tracing::warn!("Skipping reset of core {core_id}");
            return Ok(());
        }

        // Since we're resetting the core, the catch_reset flag will get lost.
        // Note whether we should re-set it after entering Rescue Mode.
        let should_catch_reset =
            Demcr(core.read_word_32(Demcr::get_mmio_address())?).vc_corereset();

        let ap = core.fully_qualified_address();
        let arm_interface = core.get_arm_debug_interface()?;

        // Take note of the existing values for CTRL. We will need to restore these after entering
        // rescue mode.
        let existing_core_0 = arm_interface.read_raw_dp_register(ap.dp(), Ctrl::ADDRESS)?;
        tracing::trace!("Core 0 DP_CTRL: {existing_core_0:08x}");

        // Drop to a safe speed for the rescue reset sequence. At high speeds
        // the AP transactions after RESCUE_RESTART arrive before the RP2350's
        // debug subsystem has reinitialized, causing FAULT on DRW. Running at
        // a low speed naturally spaces transactions far enough apart that the
        // chip always has time to recover.
        let probe_speed = arm_interface.wire_speed_khz();
        if probe_speed.is_some() {
            tracing::debug!("Lowering SWD speed to {RESET_SPEED_KHZ} kHz for reset sequence");
            let _ = arm_interface.set_wire_speed(RESET_SPEED_KHZ);
        }

        // Put the SoC in rescue reset as the datasheet.
        //
        // This process consists of setting a flag in the CTRL register of
        // the RP-AP, which causes a flag to be set in POWMAN CHIP_RESET
        // (RESCUE) and the SoC to reset. The BootROM checks for the RESCUE
        // flag, and if set, halts the system. We then attach as usual.
        //
        // See: 'RP2350 Datasheet', sections:
        //   3.5.8: Rescue Reset
        //   3.5.10.1: RP-AP list of registers

        // CTRL register offset within RP-AP.
        const CTRL: u64 = 0;
        const RESCUE_RESTART: u32 = 0x8000_0000;

        // Poke 1 to CTRL.RESCUE_RESTART.
        let ctrl = arm_interface.read_raw_ap_register(&RP_AP, CTRL)?;
        arm_interface.write_raw_ap_register(&RP_AP, CTRL, ctrl | RESCUE_RESTART)?;
        // Poke 0 to CTRL.RESCUE_RESTART.
        let ctrl = arm_interface.read_raw_ap_register(&RP_AP, CTRL)?;
        arm_interface.write_raw_ap_register(&RP_AP, CTRL, ctrl & !RESCUE_RESTART)?;

        let new_core_0 = arm_interface.read_raw_dp_register(ap.dp(), Ctrl::ADDRESS)?;
        tracing::trace!("new core 0 CTRL: {new_core_0:08x}");

        // Start the debug core back up which brings it out of Rescue Mode.
        self.debug_core_start(arm_interface, &ap, core_type, debug_base, None)?;

        // Restore the ctrl values
        tracing::trace!("Restoring ctrl values");
        arm_interface.write_raw_dp_register(ap.dp(), Ctrl::ADDRESS, existing_core_0)?;

        // If we were set to catch the reset before, set it up again.
        if should_catch_reset {
            tracing::trace!("Re-setting reset catch");
            self.reset_catch_set(core, core_type, debug_base)?
        }

        cortex_m_reset_system(core)?;

        // Restore speed before handing back to core-level operations.
        let arm_interface = core.get_arm_debug_interface()?;
        if let Some(speed) = probe_speed {
            tracing::debug!("Restoring SWD speed to {speed} kHz");
            let _ = arm_interface.set_wire_speed(speed);
        }

        // As a final check, make sure we can read from RAM.
        core.read_word_32(RAM_ADDRESS).map(|_| ())
    }

    fn prepare_for_flashing(&self, core: &mut crate::Core<'_>) -> Result<(), Error> {
        if core.id() != 0 {
            return Ok(());
        }
        configure_rosc(core, Duration::from_millis(50))
    }
}

// Ring oscillator registers.
//
// See: 'RP2350 Datasheet', section 8.3.11.
const ROSC_BASE: u64 = 0x400e_8000;
const ROSC_CTRL: u64 = ROSC_BASE; // offset 0
const ROSC_FREQ_A: u64 = ROSC_BASE + 0x004;
const ROSC_FREQ_B: u64 = ROSC_BASE + 0x008;
const ROSC_DIV: u64 = ROSC_BASE + 0x14;
const ROSC_ENABLED: u32 = 4011 << 12;
const ROSC_DIV_KEY: u32 = 0xaa00;
const ROSC_STOCK_DIV: u32 = ROSC_DIV_KEY + 8;
const ROSC_FAST_DIV: u32 = ROSC_DIV_KEY + 2;

// Clock registers.
//
// See: 'RP2350 Datasheet', section 8.1.7.
const CLOCKS_BASE: u64 = 0x4001_0000;
const CLK_REF_CTRL: u64 = CLOCKS_BASE + 0x030;
const CLK_REF_DIV: u64 = CLOCKS_BASE + 0x034;
const REF_STOCK_DIV: u32 = 1 << 16;
const REF_FAST_DIV: u32 = 4 << 16;
const CLK_SYS_CTRL: u64 = CLOCKS_BASE + 0x03c;
const CLK_SYS_DIV: u64 = CLOCKS_BASE + 0x040;
const CLK_SYS_SELECTED: u64 = CLOCKS_BASE + 0x044;
const CLK_REF_SELECTED: u64 = CLOCKS_BASE + 0x038;
const CLK_SYS_STOCK_DIV: u32 = 1 << 16;
const ROSC_CLKSRC: u32 = 2 << 5;
const AUX_CLKSRC_MASK: u32 = 0b111 << 5; // bits 7:5
const SYS_AUX: u32 = 1;
const SYS_ROSC: u32 = ROSC_CLKSRC | SYS_AUX;
const REF_SRC_MASK: u32 = 0b11;
const REF_SRC_ROSC: u32 = 0;

/// Check that the clock configuration matches the reset
/// early boot values.
fn has_reset_clocks(core: &mut dyn MemoryInterface, sys_ctrl: u32) -> Result<bool, Error> {
    // Measured value of ROSC CTRL register after reset,
    // does not quite match any documented value
    const ROSC_FREQ_RANGE_RESET: u32 = 0xaa0;
    const ROSC_CTRL_RESET_VALUE: u32 = ROSC_ENABLED | ROSC_FREQ_RANGE_RESET;
    // Ignore FREQ{A,B} randomisation bits and reserved bits
    const ROSC_FREQ_MASK: u32 = 0x7777;

    let mut read_reg = |reg| core.read_word_32(reg);

    // A2 uses clk_ref, A3+ uses ROSC already
    let src = sys_ctrl & SYS_AUX;
    let aux_source = sys_ctrl & AUX_CLKSRC_MASK;
    if src == SYS_AUX && aux_source != ROSC_CLKSRC {
        // not reset value: aux source set different than ROSC
        return Ok(false);
    }
    // Check that mux is done switching and clk_sys divider
    if read_reg(CLK_SYS_SELECTED)? != (1 << src) || read_reg(CLK_SYS_DIV)? != CLK_SYS_STOCK_DIV {
        return Ok(false);
    }
    // Confirm clk_ref has switched to ROSC_PH at /1.
    if (read_reg(CLK_REF_CTRL)? & REF_SRC_MASK) != REF_SRC_ROSC
        || read_reg(CLK_REF_SELECTED)? != 1
        || read_reg(CLK_REF_DIV)? != REF_STOCK_DIV
    {
        return Ok(false);
    }
    // ROSC must be running at the reset range and divider.
    if read_reg(ROSC_CTRL)? != ROSC_CTRL_RESET_VALUE || read_reg(ROSC_DIV)? != ROSC_STOCK_DIV {
        return Ok(false);
    }
    // Check the drive strengths on all eight stages.
    if (read_reg(ROSC_FREQ_A)? & ROSC_FREQ_MASK) != 0
        || (read_reg(ROSC_FREQ_B)? & ROSC_FREQ_MASK) != 0
    {
        return Ok(false);
    }
    Ok(true)
}

/// Run RP235x's clk_sys at 4 times the reset speed from ROSC.
/// Gives approximately 48MHz.
/// Does not change anything unless encounters the expected
/// early boot values.
fn configure_rosc(core: &mut dyn MemoryInterface, timeout: Duration) -> Result<(), Error> {
    let sys_ctrl = core.read_word_32(CLK_SYS_CTRL)?;
    if !has_reset_clocks(core, sys_ctrl)? {
        tracing::debug!(
            "RP235X clock setup does not match reset; skipping increasing ROSC frequency"
        );
        return Ok(());
    }

    if (sys_ctrl & SYS_AUX) == 0 {
        // A2 starts on clk_ref.
        // First select AUX = ROSC, then glitchlessly switch.
        // A3+ already runs on ROSC directly.
        core.write_word_32(CLK_SYS_CTRL, ROSC_CLKSRC)?;
        if core.read_word_32(CLK_SYS_CTRL)? != ROSC_CLKSRC {
            return Err(Error::Other("RP235x could not select ROSC for AUX".into()));
        }
        core.write_word_32(CLK_SYS_CTRL, SYS_ROSC)?;

        // Wait for the glitchless mux to switch with timeout
        let begin = Instant::now();
        while core.read_word_32(CLK_SYS_SELECTED)? != (1 << SYS_AUX) {
            if begin.elapsed() >= timeout {
                return Err(Error::Timeout);
            }
        }
    }
    // first increase clk_ref divider
    core.write_word_32(CLK_REF_DIV, REF_FAST_DIV)?;
    if core.read_word_32(CLK_REF_DIV)? != REF_FAST_DIV {
        return Err(Error::Other("RP235x could not set clk_ref divider".into()));
    }
    core.write_word_32(ROSC_DIV, ROSC_FAST_DIV)?;
    if core.read_word_32(ROSC_DIV)? != ROSC_FAST_DIV {
        return Err(Error::Other("RP235x could not set ROSC divider".into()));
    }
    Ok(())
}
