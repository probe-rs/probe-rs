//! Implement chip-specific dual-core reset for RP2040

use std::sync::Arc;

use crate::{
    CoreType, MemoryMappedRegister, Target,
    architecture::arm::{
        ArmCoreInterface, ArmDebugInterface, ArmError, DebugPortWire, FullyQualifiedApAddress,
        armv6m::{Aircr, Demcr},
        dp::{Ctrl, DpAddress, DpRegister},
        sequences::{ArmDebugSequence, CoreContext, DefaultArmSequence, cortex_m_wait_for_reset},
    },
};

const SIO_CPUID_OFFSET: u64 = 0xd000_0000;
const RESCUE_DP: DpAddress = DpAddress::Multidrop(0xf100_2927);

// Performing a reset causes all cores to reset their SWD connections. The reset
// takes place on core 0, however we still need to restore the core 1 protocol
// characteristics such as overrun detection. To do this, we need to manually
// specify the core 1 DP address.
const CORE_1_DP: DpAddress = DpAddress::Multidrop(0x1100_2927);

const CORE_0_DP: DpAddress = DpAddress::Multidrop(0x0100_2927);

/// Power-on state machine: which subsystems are out of reset.
const PSM_DONE: u64 = 0x4001_000c;
const PSM_DONE_PROC1: u32 = 1 << 16;

/// Whether core 1 is held in reset. Its debug port does not answer then.
fn core_1_in_reset(interface: &mut dyn ArmDebugInterface) -> Result<bool, ArmError> {
    let core_0 = FullyQualifiedApAddress::v1_with_dp(CORE_0_DP, 0);
    let mut memory = interface.memory_interface(&core_0)?;
    let done = memory.read_word_32(PSM_DONE)?;
    Ok(done & PSM_DONE_PROC1 == 0)
}

/// Debug implementation for RP2040
#[derive(Debug)]
pub struct Rp2040 {}

impl Rp2040 {
    /// Create a debug sequencer for a Raspberry Pi RP2040
    pub fn create() -> Arc<Self> {
        Arc::new(Rp2040 {})
    }
}

impl ArmDebugSequence for Rp2040 {
    fn debug_port_setup(
        &self,
        interface: &mut dyn DebugPortWire,
        dp: DpAddress,
    ) -> Result<(), ArmError> {
        let result = self.debug_port_setup_default(interface, dp);
        if result.is_err() && dp == CORE_0_DP {
            // A power-up request on the rescue DP holds the chip in reset. An interrupted
            // reset sequence can leave the request set, so clear it and try again.
            tracing::warn!("Debug port {dp:x?} does not respond, clearing the rescue DP");
            if self.debug_port_connect(interface, RESCUE_DP).is_ok()
                && self.debug_port_stop(interface, RESCUE_DP).is_ok()
            {
                return self.debug_port_setup_default(interface, dp);
            }
        }
        result
    }

    fn debug_core_start(
        &self,
        interface: &mut dyn ArmDebugInterface,
        core_ap: &FullyQualifiedApAddress,
        core_type: CoreType,
        debug_base: Option<u64>,
        cti_base: Option<u64>,
    ) -> Result<(), ArmError> {
        if core_ap.dp() == CORE_1_DP && core_1_in_reset(interface)? {
            tracing::debug!("RP2040: core 1 is held in reset");
            return Ok(());
        }

        DefaultArmSequence(()).debug_core_start(interface, core_ap, core_type, debug_base, cti_base)
    }

    fn on_attach(
        &self,
        interface: &mut dyn ArmDebugInterface,
        core_ap: &FullyQualifiedApAddress,
        core_type: CoreType,
        target: &mut Target,
    ) -> Result<CoreContext, ArmError> {
        if core_ap.dp() == CORE_1_DP && core_1_in_reset(interface)? {
            return Err(ArmError::CoreDisabled);
        }

        DefaultArmSequence(()).on_attach(interface, core_ap, core_type, target)
    }

    fn reset_system(
        &self,
        core: &mut ArmCoreInterface<'_>,
        core_type: CoreType,
        debug_base: Option<u64>,
    ) -> Result<(), ArmError> {
        let memory = core.memory();
        tracing::trace!("Starting reset of RP2040");
        // Only perform a system reset from core 0
        let core_id = memory.read_word_32(SIO_CPUID_OFFSET)?;
        if core_id != 0 {
            tracing::warn!("Skipping reset of core {core_id}");
            return Ok(());
        }

        // Since we're resetting the core, the catch_reset flag will get lost.
        // Note whether we should re-set it after entering Rescue Mode.
        let should_catch_reset =
            Demcr(memory.read_word_32(Demcr::get_mmio_address())?).vc_corereset();

        // Put the core into Rescue Mode. Do this by poking the Rescue Core on the
        // SWD multidrop bus and then clearing the DBGPWRUPREQ flag in the
        // VREG_AND_POR_CHIP_RESET register. This will reset both cores
        // and leave core 0 in a state where it can run debug code.
        // For more information, see 2.3.4.2 in the RP2040 Datasheet:
        // <https://datasheets.raspberrypi.com/rp2040/rp2040-datasheet.pdf>

        let ap = memory.fully_qualified_address();
        let arm_interface = memory.get_arm_debug_interface()?;

        // Take note of the existing values for CTRL. We will need to restore these after entering
        // rescue mode.
        let existing_core_0 = arm_interface.read_raw_dp_register(ap.dp(), Ctrl::ADDRESS)?;
        // A core 1 that is held in reset has no values to restore.
        let existing_core_1 = if core_1_in_reset(arm_interface)? {
            None
        } else {
            let ctrl = arm_interface.read_raw_dp_register(CORE_1_DP, Ctrl::ADDRESS)?;
            Some(ctrl)
        };

        // Perform the reset by poking the rescue DP
        arm_interface.write_raw_dp_register(RESCUE_DP, Ctrl::ADDRESS, 0)?;
        tracing::trace!(
            "Existing values core0: {existing_core_0:08x}  core1: {existing_core_1:08x?}"
        );
        // We need to read the value back to work around an issue where the WCH-Link probe
        // stops working otherwise (#3480).
        let _val = arm_interface.read_raw_dp_register(RESCUE_DP, Ctrl::ADDRESS)?;

        // The debug port is reset as well. Set it up again by sending the attention sequence again
        arm_interface
            .debug_port_reconnect_with(&mut |wire| self.debug_port_setup(wire, ap.dp()))?;

        // Start the debug core back up which brings it out of Rescue Mode
        self.debug_core_start(arm_interface, &ap, core_type, debug_base, None)?;

        // Restore the ctrl values
        tracing::trace!("Restoring ctrl values");
        arm_interface.write_raw_dp_register(ap.dp(), Ctrl::ADDRESS, existing_core_0)?;
        if let Some(ctrl) = existing_core_1 {
            arm_interface.write_raw_dp_register(CORE_1_DP, Ctrl::ADDRESS, ctrl)?;
        }

        // If we were set to catch the reset before, set it up again
        if should_catch_reset {
            tracing::trace!("Re-setting reset catch");
            self.reset_catch_set(core, core_type, debug_base)?
        }
        let memory = core.memory();

        // Perform a reset to get out of Rescue Mode by poking AIRCR.
        let mut aircr = Aircr(0);
        aircr.vectkey();
        aircr.set_sysresetreq(true);
        memory.write_word_32(Aircr::get_mmio_address(), aircr.into())?;

        // Wait for the core to finish resetting
        cortex_m_wait_for_reset(memory)?;

        tracing::trace!("Finished RP2040 reset sequence");
        Ok(())
    }
}
