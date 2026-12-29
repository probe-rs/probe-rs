//! Support for the Vorago VA416xx device family.
use std::{sync::Arc, thread, time::Duration};

use probe_rs_target::CoreType;

use crate::{
    MemoryMappedRegister,
    architecture::arm::{
        ArmCoreInterface, ArmDebugInterface, ArmError, FullyQualifiedApAddress,
        armv7m::Demcr,
        memory::ArmMemoryInterface,
        sequences::{ArmDebugSequence, cortex_m_core_start},
    },
};

/// Marker structure for the VA416xx device
#[derive(Debug)]
pub struct Va416xx;

impl Va416xx {
    /// Create the sequencer
    pub fn create() -> Arc<Self> {
        Arc::new(Self)
    }
}

impl ArmDebugSequence for Va416xx {
    /// Custom VA416xx core debug start sequence.
    ///
    /// This function performs the regular Cortex-M debug core start sequence in addition to
    /// disabling the ROM protection and the watchdog.
    fn debug_core_start(
        &self,
        interface: &mut ArmCoreInterface<'_>,
        core_ap: &FullyQualifiedApAddress,
        _core_type: CoreType,
        _debug_base: Option<u64>,
        _cti_base: Option<u64>,
    ) -> Result<(), ArmError> {
        let mut core = interface.memory_interface(core_ap)?;
        cortex_m_core_start(&mut *core)?;
        // Disable ROM protection
        core.write_32(0x4001_0010, &[0x000_0001])?;
        // Disable watchdog
        // WDOGLOCK = 0x1ACCE551
        core.write_32(0x400210C0, &[0x1ACCE551])?;
        // WDOGCONTROL = 0x0 (disable)
        core.write_32(0x40021008, &[0])?;
        Ok(())
    }

    /// Resets the system and re-initializes the debug connection, which the reset breaks.
    ///
    /// This is similar to
    /// [crate::vendor::ti::sequences::cc13xx_cc26xx::CC13xxCC26xx::reset_system].
    ///
    /// On a system reset, the ROM copies the NVM into the code RAM and the core starts to run
    /// that code. If a halt after reset was requested, the core can only be halted once the debug
    /// connection is back, so the code from the NVM already ran for a few milliseconds. A core
    /// reset (VECTRESET) then drops the core state that code left behind, like an active
    /// HardFault, and the reset vector catch halts the core before it runs any instruction.
    ///
    /// The core reset keeps the memory, so the NVM is not copied again. Peripherals also keep
    /// the changes the code from the NVM made.
    fn reset_system(
        &self,
        interface: &mut dyn ArmMemoryInterface,
        core_type: CoreType,
        debug_base: Option<u64>,
    ) -> Result<(), ArmError> {
        use crate::architecture::arm::core::armv7m::{Aircr, Dhcsr};
        // Check if the previous code requested a halt before reset
        let demcr = Demcr(interface.read_word_32(Demcr::get_mmio_address())?);

        let mut aircr = Aircr(0);
        aircr.vectkey();
        aircr.set_sysresetreq(true);

        // Ignore errors directly after the reset, the debug connection goes down for unknown
        // reasons.
        interface
            .write_word_32(Aircr::get_mmio_address(), aircr.into())
            .ok();

        // Since the system went down, including the debug, we should flush any pending operations
        interface.flush().ok();

        // Re-initializing the core(s) is on us.
        let ap = interface.fully_qualified_address();

        let arm_interface = &mut interface.get_arm_debug_interface()?;
        const NUM_RETRIES: u32 = 10;
        for i in 0..NUM_RETRIES {
            match arm_interface.reinitialize() {
                Ok(_) => break,
                Err(e) => {
                    if i == NUM_RETRIES - 1 {
                        return Err(e);
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }

        assert!(debug_base.is_none());
        self.debug_core_start(arm_interface, &ap, core_type, None, None)?;

        if demcr.vc_corereset() {
            // TODO! Find a way to call the `CortexM::halt` function instead
            let mut value = Dhcsr(0);
            value.set_c_halt(true);
            value.set_c_debugen(true);
            value.enable_write();

            const NUM_HALT_RETRIES: u32 = 10;
            for i in 0..NUM_HALT_RETRIES {
                interface.write_word_32(Dhcsr::get_mmio_address(), value.into())?;
                let dhcsr = Dhcsr(interface.read_word_32(Dhcsr::get_mmio_address())?);
                if dhcsr.s_halt() {
                    break;
                }
                if i >= NUM_HALT_RETRIES - 1 {
                    return Err(ArmError::Timeout);
                }
                thread::sleep(Duration::from_millis(50));
            }

            // Core reset to drop the state of the code which ran before the halt above, see the
            // method docs. Restore the reset vector catch first, so the core halts again.
            interface.write_word_32(Demcr::get_mmio_address(), demcr.into())?;
            let mut aircr = Aircr(0);
            aircr.vectkey();
            aircr.set_vectreset(true);
            interface.write_word_32(Aircr::get_mmio_address(), aircr.into())?;
            for i in 0..NUM_HALT_RETRIES {
                let dhcsr = Dhcsr(interface.read_word_32(Dhcsr::get_mmio_address())?);
                if dhcsr.s_halt() {
                    break;
                }
                if i >= NUM_HALT_RETRIES - 1 {
                    return Err(ArmError::Timeout);
                }
                thread::sleep(Duration::from_millis(50));
            }
        }

        Ok(())
    }
}
