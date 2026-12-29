//! Debug sequences for PSOC Edge devices.
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use bitfield::bitfield;
use probe_rs_target::{Chip, CoreType};

use crate::{
    architecture::arm::{
        ApV2Address, ArmCoreInterface, ArmDebugInterface, ArmError, DapAccess,
        FullyQualifiedApAddress,
        armv8m::Dhcsr,
        dp::{Ctrl, DpAddress, DpRegister},
        memory::ArmMemoryInterface,
        sequences::{ArmDebugSequence, CoreContext, DefaultArmSequence},
        traits::DebugPortWire,
    },
    config::MemoryApExt,
    core::memory_mapped_registers::MemoryMappedRegister,
    probe::WireProtocol,
};

use super::common::{
    self, AP_CSW, AP_DRW, AP_TAR, cortex_m_reset_system_with_recovery,
    cortex_m_wait_for_reset_with_recovery,
};

bitfield! {
    /// CM55 control register.
    #[derive(Clone, Copy)]
    struct MxCm55Ctl(pub u32);
    impl Debug;

    /// Holds CM55 until CM33 has initialized its system and vector table.
    pub cm55_wait, set_cm55_wait: 4;
}
impl MxCm55Ctl {
    /// Address of the CM55 control register, the PPC picks the alias.
    const ADDRESS: u32 = 0x4416_0000;
}

/// Address of the CM55 local command register, the PPC picks the alias.
const CM55_CMD_ADDRESS: u32 = 0x4416_0004;
/// `CM55_CMD` reset command with the required key.
const CM55_CMD_RESET: u32 = 0x05FA_0001;

bitfield! {
    /// Application CPU subsystem AP control register.
    #[derive(Clone, Copy)]
    struct AppCpussApCtl(pub u32);
    impl Debug;

    /// Enables the CM55 debug access port.
    pub cm55_enable, set_cm55_enable: 0;

    /// Enables invasive CM55 debug access.
    pub cm55_dbg_enable, set_cm55_dbg_enable: 4;

    /// Enables non-invasive CM55 debug access.
    pub cm55_nid_enable, set_cm55_nid_enable: 5;
}
impl AppCpussApCtl {
    /// Address of the application CPU subsystem AP control register, the PPC picks the alias.
    const ADDRESS: u32 = 0x441C_1000;
}

bitfield! {
    /// CM55 power-domain sense register.
    #[derive(Clone, Copy)]
    struct PwrmodePd6PdSense(pub u32);
    impl Debug;

    /// Powers on the CM55 domain.
    pub pd_on_cm55, set_pd_on_cm55: 4;
}
impl PwrmodePd6PdSense {
    /// Address of the CM55 power-domain sense register, the PPC picks the alias.
    const ADDRESS: u32 = 0x4241_0060;
}

const SECURE_ALIAS_MSK: u32 = 0x1000_0000;
const PPC0_BASE: u64 = 0x5202_0000;
const PPC0_MAX_REGIONS: u32 = 0x13F;
const PPC1_BASE: u64 = 0x5402_0000;
const PPC1_MAX_REGIONS: u32 = 0xA4;
const PPC_PC_MASK_OFF: u64 = 0x1000;
const PPC_NS_ATT_OFF: u64 = 0x2000;
const PPC_R_ADDR_OFF: u64 = 0x5000;
const PPC_R_ATT_OFF: u64 = 0x6000;
/// Protection context of the CM33 AP, as checked against `PC_MASK`.
const M33_AP_PC: u32 = 2;

/// A PPC's `R_ADDR` and `R_ATT` tables, `None` if they couldn't be read.
type PpcRegions = Option<(Vec<u32>, Vec<u32>)>;

/// SYS AP CSW for secure 32-bit word accesses.
const SYS_AP_CSW_WORD: u32 = 0xAB00_0012;

pub(super) const CM55_AP_BASE: u64 = 0xF000_6000;

/// CM33 AP CSW for secure 32-bit word accesses (`HNONSEC = 0`).
/// Used for raw transfers because the running AP can report `IDR == 0`.
const CM33_AP_CSW_WORD: u32 = 0xBB00_0012;
const CM33_AP_IDR: u32 = 0x3477_0008;

/// CM55 AP CSW for secure 32-bit word accesses (`HNONSEC = 0`).
/// Used for raw transfers because the running AP can report `IDR == 0`.
const CM55_AP_CSW_WORD: u32 = 0xFB00_0012;

/// Test Mode Control Register (`SRSS->TST_MODE`).
const TST_MODE_ADDRESS: u32 = 0x5240_0400;

/// `TST_MODE.TEST_MODE` (bit 31): request the boot ROM to stay in its Listen Window.
const TEST_MODE_MSK: u32 = 0x8000_0000;

/// Maximum time to wait for the boot ROM to reach its idle Listen Window.
const TIMEOUT_BOOT_COMPLETE_MS: u64 = 5000;

/// How long to hold XRES (nRESET) low during a reset-acquire.
const XRES_HOLD_MS: u64 = 10;

/// Extra time for the boot ROM to re-enable SWJ after XRES release.
const RESET_HANDSHAKE_MS: u64 = 100;

/// Time secure boot needs after a system reset before the CM33 is used again.
const SECURE_BOOT_SETTLE_MS: u64 = 500;
/// Time the CM55 domain needs to leave reset after it is powered on or enabled.
const POST_CM55_ENABLE_SETTLE_MS: u64 = 10;

/// PSOC Edge debug sequences.
#[derive(Debug)]
pub struct PsocEdge {
    /// The access port for the system CPU (CM33).
    cm33_ap: FullyQualifiedApAddress,

    /// The access port for the application CPU (CM55).
    cm55_ap: FullyQualifiedApAddress,

    /// Set once the CM55 is enabled, so a re-attach only checks it is still debuggable.
    cm55_enabled: AtomicBool,

    /// Set in `debug_port_setup`.
    is_jtag: AtomicBool,

    /// `DEMCR` before `reset_catch_set`, restored by `reset_catch_clear`.
    cm33_demcr_saved: AtomicU32,
    /// `DEMCR` before `reset_catch_set`, restored by `reset_catch_clear`.
    cm55_demcr_saved: AtomicU32,
    /// Whether `cm33_demcr_saved` holds a value to restore.
    cm33_demcr_valid: AtomicBool,
    /// Whether `cm55_demcr_saved` holds a value to restore.
    cm55_demcr_valid: AtomicBool,

    /// Set by an XRES reset-acquire, so it isn't repeated, cleared once the CM33 AP reads healthy.
    xres_recovery_used: AtomicBool,

    /// Set when a reset-acquire left the boot ROM in Test Mode, cleared on the next CM33 attach.
    test_mode_latched: AtomicBool,
}

impl PsocEdge {
    /// Creates debug sequences for a PSOC Edge chip.
    pub fn create(chip: &Chip) -> Arc<Self> {
        let [cm33, cm55] = &*chip.cores else {
            unreachable!("PSOC Edge E84 devices have two cores");
        };
        let [cm33_ap, cm55_ap] = [cm33, cm55].map(|core| {
            core.memory_ap()
                .expect("PSOC Edge core must have a memory AP")
        });

        Arc::new(PsocEdge {
            cm33_ap,
            cm55_ap,
            cm55_enabled: AtomicBool::new(false),
            is_jtag: AtomicBool::new(false),
            cm33_demcr_saved: AtomicU32::new(0),
            cm55_demcr_saved: AtomicU32::new(0),
            cm33_demcr_valid: AtomicBool::new(false),
            cm55_demcr_valid: AtomicBool::new(false),
            xres_recovery_used: AtomicBool::new(false),
            test_mode_latched: AtomicBool::new(false),
        })
    }
}

impl ArmDebugSequence for PsocEdge {
    fn on_attach(
        &self,
        interface: &mut dyn ArmDebugInterface,
        core_ap: &FullyQualifiedApAddress,
        _core_type: CoreType,
        _target: &mut crate::Target,
    ) -> Result<CoreContext, ArmError> {
        let mut context = CoreContext::Kept;

        if core_ap == &self.cm33_ap {
            tracing::debug!("PSOC Edge: attaching to CM33 core");
            context = self.ensure_jtag_cm33_ap_ready(interface, core_ap.dp())?;
            if self.test_mode_latched.swap(false, Ordering::Relaxed) {
                Self::clear_test_mode(interface, core_ap.dp());
                context = CoreContext::Lost;
            }
            tracing::debug!("PSOC Edge: done CM33 attach");
        }

        if core_ap == &self.cm55_ap {
            tracing::debug!("PSOC Edge: attaching to CM55 core");

            let dp = core_ap.dp();

            // Runs on every `session.core(1)`, so once enabled only check debug is still live.
            if self.cm55_enabled.load(Ordering::Relaxed) {
                match self.check_cm55_debug_enabled(interface) {
                    Ok(()) => return Ok(CoreContext::Kept),
                    Err(e) => {
                        // Interface no longer responding - fall back to a full re-enable.
                        tracing::debug!("CM55 re-attach debug check failed: {:?}", e);
                        common::recover_dp(interface, dp);
                        self.cm55_enabled.store(false, Ordering::Relaxed);
                    }
                }
            }

            // Must run after the CM33 AP recovery in `debug_device_unlock`, or the power-up is lost.
            if let Err(e) = self.try_enable_cm55(interface) {
                // E.g. firmware locked the secure APPSS space, recovering the shared DP can disrupt the CM33.
                tracing::debug!("CM55 enable failed during attach: {:?}", e);
                return Err(ArmError::CoreDisabled);
            }
            context = CoreContext::Lost;
            tracing::debug!("PSOC Edge: done CM55 attach");
        }

        Ok(context)
    }

    fn debug_port_setup(
        &self,
        interface: &mut dyn DebugPortWire,
        dp: DpAddress,
    ) -> Result<(), ArmError> {
        let is_jtag = interface.active_protocol() == Some(WireProtocol::Jtag);
        self.is_jtag.store(is_jtag, Ordering::Relaxed);
        if !is_jtag {
            // Retry after XRES because the first boot-ROM debug window may have closed.
            tracing::debug!("PSOC Edge: SWD dormant connect phase 1 (400ms)");
            if common::try_swd_dormant_connect(interface, std::time::Duration::from_millis(400))? {
                return DefaultArmSequence(()).debug_port_connect(interface, dp);
            }

            match interface.target_reset() {
                Ok(()) => tracing::warn!("PSOC Edge: XRES pulsed for SWD reconnect"),
                Err(e) => tracing::debug!("PSOC Edge: XRES unavailable for SWD reconnect: {e}"),
            }
            std::thread::sleep(std::time::Duration::from_millis(10));

            tracing::debug!("PSOC Edge: SWD dormant connect phase 2 (1200ms)");
            if common::try_swd_dormant_connect(interface, std::time::Duration::from_millis(1200))? {
                return DefaultArmSequence(()).debug_port_connect(interface, dp);
            }

            tracing::warn!("PSOC Edge: SWD dormant reconnect failed after XRES");
            return DefaultArmSequence(()).debug_port_setup(interface, dp);
        }

        common::jtag_dormant_wake_or_default(interface, dp, None)
    }

    /// Firmware can gate the DP, the fallback reset-acquires it in the boot ROM's Listen Window.
    fn debug_port_start(
        &self,
        interface: &mut dyn DapAccess,
        dp: DpAddress,
    ) -> Result<(), ArmError> {
        // Only the DP, an unresponsive CM33 AP is handled in `debug_device_unlock`.
        let start_result = common::dp_start_with_powerup(interface, dp, false);
        match start_result {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::debug!(
                    "PSOC Edge: debug port power-up failed ({:?}), attempting XRES reset-acquire",
                    e
                );
                self.reset_acquire_debug_port(interface, dp, e)
            }
        }
    }

    fn debug_port_stop(
        &self,
        interface: &mut dyn DebugPortWire,
        dp: DpAddress,
    ) -> Result<(), ArmError> {
        let result = DefaultArmSequence(()).debug_port_stop(interface, dp);
        common::enter_dormant(interface);
        result
    }

    fn debug_device_unlock(
        &self,
        interface: &mut dyn ArmDebugInterface,
        default_ap: &FullyQualifiedApAddress,
        _permissions: &crate::Permissions,
    ) -> Result<(), ArmError> {
        let dp = default_ap.dp();

        self.ensure_jtag_cm33_ap_ready(interface, dp)?;

        let sys_ap = common::sys_ap(dp);
        if let Err(e) = interface.write_raw_ap_register(&sys_ap, AP_CSW, SYS_AP_CSW_WORD) {
            tracing::debug!("PSOC Edge: SYS AP init failed: {:?}", e);
            common::recover_dp(interface, dp);
        }

        let cm33 = common::cm33(dp);
        if let Err(e) = interface.write_raw_ap_register(&cm33, AP_CSW, CM33_AP_CSW_WORD) {
            tracing::debug!("PSOC Edge: CM33 AP init failed: {:?}", e);
            common::recover_dp(interface, dp);
        }

        let cm55 = FullyQualifiedApAddress::v2_with_dp(dp, ApV2Address(Some(CM55_AP_BASE)));
        if let Err(e) = interface.write_raw_ap_register(&cm55, AP_CSW, CM55_AP_CSW_WORD) {
            tracing::debug!("PSOC Edge: CM55 AP init failed: {:?}", e);
            common::recover_dp(interface, dp);
        }

        Ok(())
    }

    fn reset_system(
        &self,
        core: &mut ArmCoreInterface<'_>,
        _core_type: CoreType,
        _debug_base: Option<u64>,
    ) -> Result<(), ArmError> {
        let interface = core.memory();
        let ap = interface.fully_qualified_address();

        if ap == self.cm55_ap {
            // Local CM55 reset: write CM55_CMD reset value via the CM33 AP so that only
            // the CM55 is reset, leaving CM33 and the rest of the system untouched.
            // The CMD register lives in the APPSS secure address space, CM55 AHB can
            // also reach it but the CM33 AP is the safer path since CM55 may be halted.
            tracing::debug!("PSOC Edge: local CM55 reset via CM33 AP");

            let local_reset_result = (|| -> Result<(), ArmError> {
                {
                    let arm = interface
                        .get_arm_debug_interface()
                        .map_err(ArmError::Probe)?;
                    let cmd_addr = Self::ppc_resolve_addr(arm, &self.cm33_ap, CM55_CMD_ADDRESS)
                        .map(u64::from)
                        .ok_or(ArmError::CoreDisabled)?;
                    let mut cm33_ap = arm.memory_interface(&self.cm33_ap)?;
                    cm33_ap.write_word_32(cmd_addr, CM55_CMD_RESET)?;
                }

                // Wait for CM55 to come back up by polling DHCSR via the CM55 AP.
                cortex_m_wait_for_reset_with_recovery(interface, |interface| {
                    self.reconnect_after_reset(interface)
                })?;
                Ok(())
            })();

            if let Err(e) = local_reset_result {
                tracing::warn!(
                    "PSOC Edge: local CM55 reset failed ({:?}), falling back to SYSRESETREQ",
                    e
                );
                let dp = self.cm33_ap.dp();
                match interface.get_arm_debug_interface() {
                    Ok(arm) => common::recover_dp(arm, dp),
                    Err(err) => tracing::warn!(
                        "PSOC Edge: could not obtain ARM debug interface to recover DP: {:?}",
                        err
                    ),
                }
                cortex_m_reset_system_with_recovery(interface, |interface| {
                    self.reconnect_after_reset(interface)
                })?;
            }

            // Re-enable CM55 debug AP access (local reset and system reset both clear AppCpussApCtl).
            self.cm55_enabled.store(false, Ordering::Relaxed);
            let enable_result = {
                let arm = interface
                    .get_arm_debug_interface()
                    .map_err(ArmError::Probe)?;
                self.try_enable_cm55(arm)
            };
            match enable_result {
                Ok(()) => {}
                Err(ArmError::CoreDisabled) => {
                    tracing::debug!("PSOC Edge: CM55 not ready after reset");
                }
                Err(e) => {
                    let dp = self.cm33_ap.dp();
                    match interface.get_arm_debug_interface() {
                        Ok(arm) => common::recover_dp(arm, dp),
                        Err(err) => tracing::warn!(
                            "PSOC Edge: could not obtain ARM debug interface to recover DP: {:?}",
                            err
                        ),
                    }
                    return Err(e);
                }
            }
            return Ok(());
        }

        // Reading DHCSR clears S_RESET_ST, so the upcoming reset can be observed.
        let _ = interface.read_word_32(Dhcsr::get_mmio_address());

        tracing::debug!("PSOC Edge: system reset via AIRCR.SYSRESETREQ");
        if let Err(reset_error) = cortex_m_reset_system_with_recovery(interface, |interface| {
            self.reconnect_after_reset(interface)
        }) {
            tracing::warn!(
                "PSOC Edge: AIRCR reset interrupted the AP transaction, reconnecting: {:?}",
                reset_error
            );
            let arm = interface
                .get_arm_debug_interface()
                .map_err(ArmError::Probe)?;
            arm.reinitialize()?;
            self.reconnect_after_reset(interface)
                .map_err(|_| reset_error)?;
        }

        // Give secure boot time to re-run before continuing with the CM33 algorithm.
        std::thread::sleep(std::time::Duration::from_millis(SECURE_BOOT_SETTLE_MS));

        // A system reset clears the CM55 AP enable, even if CM55 was never attached.
        self.cm55_enabled.store(false, Ordering::Relaxed);
        tracing::debug!("PSOC Edge: re-enabling CM55 debug access after system reset");
        let arm = interface
            .get_arm_debug_interface()
            .map_err(ArmError::Probe)?;
        match self.try_enable_cm55(arm) {
            Ok(()) => {}
            Err(ArmError::CoreDisabled) => {
                tracing::debug!("PSOC Edge: CM55 not ready after system reset");
            }
            Err(error) => {
                // The CM33 reset already succeeded, a CM55 rejecting debug access must not fail it.
                tracing::debug!("PSOC Edge: CM55 re-enable after system reset failed: {error:?}");
                common::recover_dp(arm, self.cm33_ap.dp());
            }
        }
        // The CM55 enable writes are posted, let the domain leave reset before IRAM2 is used.
        std::thread::sleep(std::time::Duration::from_millis(POST_CM55_ENABLE_SETTLE_MS));

        Ok(())
    }

    fn debug_core_start(
        &self,
        interface: &mut dyn ArmDebugInterface,
        core_ap: &FullyQualifiedApAddress,
        core_type: CoreType,
        debug_base: Option<u64>,
        cti_base: Option<u64>,
    ) -> Result<(), ArmError> {
        if core_ap == &self.cm55_ap {
            // CM55 enablement is deferred to on_attach() which has proper error recovery
            // for the AHB stall that can occur when accessing CM55 registers in boot ROM state.
            return Ok(());
        }
        DefaultArmSequence(()).debug_core_start(interface, core_ap, core_type, debug_base, cti_base)
    }

    fn reset_catch_set(
        &self,
        core: &mut ArmCoreInterface<'_>,
        _core_type: CoreType,
        _debug_base: Option<u64>,
    ) -> Result<(), ArmError> {
        let core = core.memory();
        use crate::architecture::arm::armv8m::Demcr;

        let ap = core.fully_qualified_address();
        let current_demcr = core.read_word_32(Demcr::get_mmio_address())?;

        if ap == self.cm33_ap {
            self.cm33_demcr_saved
                .store(current_demcr, Ordering::Relaxed);
            self.cm33_demcr_valid.store(true, Ordering::Relaxed);
        } else if ap == self.cm55_ap {
            self.cm55_demcr_saved
                .store(current_demcr, Ordering::Relaxed);
            self.cm55_demcr_valid.store(true, Ordering::Relaxed);
        }

        let mut demcr = Demcr(current_demcr);
        demcr.set_vc_corereset(true);
        core.write_word_32(Demcr::get_mmio_address(), demcr.into())?;

        // Reading DHCSR clears S_RESET_ST.
        core.read_word_32(Dhcsr::get_mmio_address())?;

        Ok(())
    }

    fn reset_catch_clear(
        &self,
        core: &mut ArmCoreInterface<'_>,
        _core_type: CoreType,
        _debug_base: Option<u64>,
    ) -> Result<(), ArmError> {
        let core = core.memory();
        use crate::architecture::arm::armv8m::Demcr;

        let ap = core.fully_qualified_address();
        let restored = if ap == self.cm33_ap && self.cm33_demcr_valid.load(Ordering::Relaxed) {
            self.cm33_demcr_valid.store(false, Ordering::Relaxed);
            Some(self.cm33_demcr_saved.load(Ordering::Relaxed))
        } else if ap == self.cm55_ap && self.cm55_demcr_valid.load(Ordering::Relaxed) {
            self.cm55_demcr_valid.store(false, Ordering::Relaxed);
            Some(self.cm55_demcr_saved.load(Ordering::Relaxed))
        } else {
            None
        };

        if let Some(previous_demcr) = restored {
            core.write_word_32(Demcr::get_mmio_address(), previous_demcr)?;
            return Ok(());
        }

        // Fallback: no saved state for this core, so clear reset-catch bit only.
        let mut demcr = Demcr(core.read_word_32(Demcr::get_mmio_address())?);
        demcr.set_vc_corereset(false);
        core.write_word_32(Demcr::get_mmio_address(), demcr.into())?;
        Ok(())
    }
}

impl PsocEdge {
    fn reconnect_after_reset(
        &self,
        interface: &mut dyn ArmMemoryInterface,
    ) -> Result<(), ArmError> {
        let dp = self.cm33_ap.dp();
        let is_jtag = self.is_jtag.load(Ordering::Relaxed);
        let arm = interface
            .get_arm_debug_interface()
            .map_err(ArmError::Probe)?;

        let mut connected = false;
        match arm.debug_port_reconnect_with(&mut |dap| {
            connected = if is_jtag {
                common::try_jtag_dormant_wake(dap, Some(std::time::Duration::from_millis(1200)))?
            } else {
                common::try_swd_dormant_connect(dap, std::time::Duration::from_millis(1200))?
            };
            if connected {
                DefaultArmSequence(()).debug_port_connect(dap, dp)?;
            }
            Ok(())
        }) {
            Ok(()) | Err(ArmError::NotImplemented(_)) => {}
            Err(e) => return Err(e),
        }
        if !connected {
            return Err(ArmError::CoreDisabled);
        }
        common::dp_start_with_powerup(arm, dp, true)?;

        Ok(())
    }

    fn ensure_jtag_cm33_ap_ready(
        &self,
        interface: &mut dyn ArmDebugInterface,
        dp: DpAddress,
    ) -> Result<CoreContext, ArmError> {
        if !self.is_jtag.load(Ordering::Relaxed) {
            return Ok(CoreContext::Kept);
        }

        if self.cm33_ap_is_healthy(interface, dp) {
            self.xres_recovery_used.store(false, Ordering::Relaxed);
            return Ok(CoreContext::Kept);
        }

        tracing::warn!(
            "PSOC Edge: CM33 AP not responding over JTAG, clearing sticky errors and retrying"
        );
        let _ = interface.debug_port_reconnect_with(&mut |probe| {
            if let Err(error) = probe.configure_jtag(false) {
                tracing::debug!("PSOC Edge: JTAG reconfiguration during recovery failed: {error}");
            } else if let Some(mut jtag) = probe.try_jtag_chain() {
                jtag.set_chain(&[]);
                match jtag.scan_chain().map(|c| c.len()) {
                    Ok(n) if n > 0 => {
                        if let Err(error) = jtag.select(0) {
                            tracing::debug!(
                                "PSOC Edge: selecting JTAG TAP 0 during recovery failed: {error}"
                            );
                        }
                    }
                    Ok(_) => tracing::debug!("PSOC Edge: JTAG recovery scan found no TAPs"),
                    Err(error) => tracing::debug!("PSOC Edge: JTAG recovery scan failed: {error}"),
                }
            }
            Ok(())
        });
        let _ = common::dp_start_with_powerup(interface, dp, true);
        common::recover_dp(interface, dp);
        if self.cm33_ap_is_healthy(interface, dp) {
            tracing::debug!("PSOC Edge: CM33 AP reachable again without reset");
            self.xres_recovery_used.store(false, Ordering::Relaxed);
            return Ok(CoreContext::Kept);
        }

        // A reset-acquire leaves the AP looking unreachable again, so repeating it would spin.
        if self.xres_recovery_used.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "PSOC Edge: CM33 AP still unreachable over JTAG after an XRES \
                 reset-acquire, continuing attach"
            );
            return Ok(CoreContext::Kept);
        }

        tracing::warn!(
            "PSOC Edge: CM33 AP unreachable over JTAG, using XRES reset-acquire before attach"
        );
        self.reset_acquire_debug_port(interface, dp, ArmError::CoreDisabled)?;

        let sys_ap = common::sys_ap(dp);
        interface.write_raw_ap_register(&sys_ap, AP_CSW, SYS_AP_CSW_WORD)?;
        interface.write_raw_ap_register(&self.cm33_ap, AP_CSW, CM33_AP_CSW_WORD)?;
        Ok(CoreContext::Lost)
    }

    /// JTAG only: clears latched sticky errors through CTRL/STAT, then checks the CM33 AP IDR.
    fn cm33_ap_is_healthy(&self, interface: &mut dyn ArmDebugInterface, dp: DpAddress) -> bool {
        const AP_IDR: u64 = 0xDFC;

        const STICKY_W1C: u32 = 0x32; // STICKYERR | STICKYCMP | STICKYORUN
        const KEEP_MASK: u32 = 0x5000_0001; // CSYSPWRUPREQ | CDBGPWRUPREQ | ORUNDETECT

        let Ok(ctrl) = interface.read_raw_dp_register(dp, Ctrl::ADDRESS) else {
            return false;
        };
        if ctrl & STICKY_W1C != 0 {
            tracing::debug!(
                "PSOC Edge: clearing latched DP sticky errors (CTRL/STAT={ctrl:#010x})"
            );
            if interface
                .write_raw_dp_register(dp, Ctrl::ADDRESS, (ctrl & KEEP_MASK) | STICKY_W1C)
                .is_err()
            {
                return false;
            }
        }
        let Ok(idr) = interface.read_raw_ap_register(&self.cm33_ap, AP_IDR) else {
            return false;
        };
        let Ok(ctrl) = interface.read_raw_dp_register(dp, Ctrl::ADDRESS) else {
            return false;
        };

        !Ctrl(ctrl).sticky_err() && idr == CM33_AP_IDR
    }

    /// Races the boot ROM's Listen Window after XRES, `original_err` if nRESET can't be driven.
    fn reset_acquire_debug_port(
        &self,
        interface: &mut dyn DapAccess,
        dp: DpAddress,
        original_err: ArmError,
    ) -> Result<(), ArmError> {
        // The generic target-reset command is not reliable on this device.
        {
            let mut pulsed = false;
            if interface
                .debug_port_reconnect_with(&mut |probe| {
                    pulsed = common::pulse_xres_for(probe, XRES_HOLD_MS);
                    Ok(())
                })
                .is_err()
            {
                tracing::warn!(
                    "PSOC Edge: no raw probe available, cannot pulse XRES to recover the debug port"
                );
                return Err(original_err);
            }
            if !pulsed {
                tracing::warn!(
                    "PSOC Edge: probe cannot control nRESET, XRES reset-acquire unavailable"
                );
                return Err(original_err);
            }
        }

        // Otherwise the first scan runs while the TAP is still down and logs an error.
        std::thread::sleep(std::time::Duration::from_millis(RESET_HANDSHAKE_MS));

        let sys_ap = common::sys_ap(dp);
        let timeout =
            std::time::Duration::from_millis(TIMEOUT_BOOT_COMPLETE_MS + RESET_HANDSHAKE_MS);

        // The Listen Window is narrow: poll without delay and re-scan the TAP only when needed.
        const RESCAN_AFTER_FAILURES: u32 = 64;
        let mut need_setup = true;
        let mut failures: u32 = 0;
        let powered = common::retry_until_deadline(timeout, std::time::Duration::ZERO, || {
            if need_setup {
                let setup_succeeded = interface
                    .debug_port_reconnect_with(&mut |probe| self.debug_port_setup(probe, dp))
                    .is_ok();
                if !setup_succeeded {
                    // Without a valid TAP, DP accesses fail with misleading IR-length errors.
                    failures += 1;
                    return Ok(false);
                }
                need_setup = false;
            }

            common::jtag_dp_powerup(interface, dp, false);

            match DefaultArmSequence(()).debug_port_start(&mut *interface, dp) {
                Ok(()) => {
                    // Test Mode keeps the boot ROM in its Listen Window instead of starting firmware.
                    let _ = interface.write_raw_ap_register(&sys_ap, AP_CSW, SYS_AP_CSW_WORD);
                    let _ = interface.write_raw_ap_register(&sys_ap, AP_TAR, TST_MODE_ADDRESS);
                    let _ = interface.write_raw_ap_register(&sys_ap, AP_DRW, TEST_MODE_MSK);
                    self.test_mode_latched.store(true, Ordering::Relaxed);
                    tracing::info!(
                        "PSOC Edge: reset the chip to acquire the debug port, boot ROM held in Test Mode"
                    );
                    Ok(true)
                }
                Err(_) => {
                    common::recover_dp(interface, dp);
                    failures += 1;
                    // The reset may have dropped the TAP.
                    if failures.is_multiple_of(RESCAN_AFTER_FAILURES) {
                        need_setup = true;
                    }
                    Ok(false)
                }
            }
        })?;

        if powered {
            return Ok(());
        }

        tracing::warn!(
            "PSOC Edge: debug port did not power up after XRES reset within {}ms",
            TIMEOUT_BOOT_COMPLETE_MS + RESET_HANDSHAKE_MS
        );
        // Surface the real power-up error from a final attempt.
        DefaultArmSequence(()).debug_port_start(interface, dp)
    }

    /// Lets the boot ROM leave its Listen Window and start the firmware.
    fn clear_test_mode(interface: &mut dyn ArmDebugInterface, dp: DpAddress) {
        let sys_ap = common::sys_ap(dp);
        let result = interface
            .write_raw_ap_register(&sys_ap, AP_CSW, SYS_AP_CSW_WORD)
            .and_then(|()| interface.write_raw_ap_register(&sys_ap, AP_TAR, TST_MODE_ADDRESS))
            .and_then(|()| interface.write_raw_ap_register(&sys_ap, AP_DRW, 0));
        match result {
            Ok(()) => tracing::info!("PSOC Edge: Test Mode cleared, the firmware starts"),
            Err(error) => tracing::warn!(
                "PSOC Edge: could not clear Test Mode, the firmware stays stopped until reset: {error:?}"
            ),
        }
    }

    fn ppc_table(target_addr: u32) -> Option<(u32, u64, u32)> {
        let addr = target_addr & !SECURE_ALIAS_MSK;
        let prefix = (addr >> 24) & 0xFF;
        if (0x42..=0x43).contains(&prefix) {
            Some((addr, PPC0_BASE, PPC0_MAX_REGIONS))
        } else if (0x44..=0x45).contains(&prefix) || (0x48..=0x49).contains(&prefix) {
            Some((addr, PPC1_BASE, PPC1_MAX_REGIONS))
        } else {
            None
        }
    }

    fn ppc_read_table(
        mem: &mut dyn ArmMemoryInterface,
        address: u64,
        len: u32,
    ) -> Option<Vec<u32>> {
        let mut table = vec![0; len as usize];
        match mem.read_32(address, &mut table) {
            Ok(()) => Some(table),
            Err(error) => {
                tracing::debug!("PSOC Edge: PPC table read at {address:#010x} failed: {error:?}");
                None
            }
        }
    }

    fn ppc_find_region(addr: u32, r_addr: &[u32], r_att: &[u32]) -> Option<u64> {
        let addr = u64::from(addr);
        r_addr
            .iter()
            .zip(r_att)
            .position(|(&region_addr, &region_attr)| {
                let region_size = (region_attr >> 24) & 0x1F;
                let start = u64::from(region_addr & 0xFFFF_FFFC);
                region_size > 0 && addr >= start && addr < start + (2u64 << region_size)
            })
            .map(|index| index as u64)
    }

    fn ppc_resolve_addr(
        interface: &mut dyn ArmDebugInterface,
        cm33_ap: &FullyQualifiedApAddress,
        target_addr: u32,
    ) -> Option<u32> {
        let [resolved] = Self::ppc_resolve_addrs(interface, cm33_ap, [target_addr]);
        resolved
    }

    /// `None` when `PC_MASK` denies the CM33 AP or the PPC can't be read: no alias is known to work.
    fn ppc_resolve_addrs<const N: usize>(
        interface: &mut dyn ArmDebugInterface,
        cm33_ap: &FullyQualifiedApAddress,
        targets: [u32; N],
    ) -> [Option<u32>; N] {
        let mut resolved = targets.map(|target| Some(target & !SECURE_ALIAS_MSK));
        if targets
            .iter()
            .all(|&target| Self::ppc_table(target).is_none())
        {
            return resolved;
        }

        // Never cached: reset and firmware boot both reprogram the PPCs.
        let mut mem = interface.memory_interface(cm33_ap).ok();
        let mut tables: Vec<(u64, PpcRegions)> = Vec::new();

        for (&target, out) in targets.iter().zip(resolved.iter_mut()) {
            let Some((addr, ppc_base, max_regions)) = Self::ppc_table(target) else {
                continue;
            };
            let Some(mem) = mem.as_deref_mut() else {
                *out = None;
                continue;
            };

            let table_index = match tables.iter().position(|(base, _)| *base == ppc_base) {
                Some(index) => index,
                None => {
                    let r_addr = Self::ppc_read_table(mem, ppc_base + PPC_R_ADDR_OFF, max_regions);
                    let r_att = Self::ppc_read_table(mem, ppc_base + PPC_R_ATT_OFF, max_regions);
                    tables.push((ppc_base, r_addr.zip(r_att)));
                    tables.len() - 1
                }
            };
            let Some((r_addr, r_att)) = &tables[table_index].1 else {
                *out = None;
                continue;
            };

            let Some(region) = Self::ppc_find_region(addr, r_addr, r_att) else {
                *out = Some(addr | SECURE_ALIAS_MSK);
                continue;
            };
            let Ok(pc_mask) = mem.read_word_32(ppc_base + PPC_PC_MASK_OFF + region * 4) else {
                *out = None;
                continue;
            };
            if pc_mask & (1 << M33_AP_PC) == 0 {
                *out = None;
                continue;
            }

            let Ok(ns_att) = mem.read_word_32(ppc_base + PPC_NS_ATT_OFF + (region / 32) * 4) else {
                *out = None;
                continue;
            };
            *out = if ns_att & (1 << (region % 32)) == 0 {
                Some(addr | SECURE_ALIAS_MSK)
            } else {
                Some(addr)
            };
        }

        resolved
    }

    fn try_enable_cm55(&self, interface: &mut dyn ArmDebugInterface) -> Result<(), ArmError> {
        // An access to the alias the PPC does not allow FAULTs.
        let resolved = Self::ppc_resolve_addrs(
            interface,
            &self.cm33_ap,
            [
                PwrmodePd6PdSense::ADDRESS,
                AppCpussApCtl::ADDRESS,
                MxCm55Ctl::ADDRESS,
            ],
        );
        let [Some(pd_sense_addr), Some(ap_ctl_addr), Some(cm55_ctl_addr)] =
            resolved.map(|address| address.map(u64::from))
        else {
            tracing::debug!(
                "PSOC Edge: no usable alias for the CM55 controls (PPC denies the CM33 AP or can't be read)"
            );
            return Err(ArmError::CoreDisabled);
        };
        tracing::debug!(
            "PSOC Edge: using PPC-resolved CM55 peripheral aliases: PD_SENSE={pd_sense_addr:#010x}, AP_CTL={ap_ctl_addr:#010x}, CM55_CTL={cm55_ctl_addr:#010x}",
        );

        self.power_on_cm55_domain(interface, pd_sense_addr)?;
        self.enable_cm55_ap(interface, ap_ctl_addr)?;
        self.prepare_cm55_core(interface, cm55_ctl_addr)?;
        self.cm55_enabled.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn power_on_cm55_domain(
        &self,
        interface: &mut dyn ArmDebugInterface,
        address: u64,
    ) -> Result<(), ArmError> {
        const MAX_ATTEMPTS: usize = 2;
        let mut read_error = None;
        let mut value = None;

        for attempt in 1..=MAX_ATTEMPTS {
            let read_result = {
                let mut cm33_ap = interface.memory_interface(&self.cm33_ap)?;
                cm33_ap.read_word_32(address)
            };

            match read_result {
                Ok(raw_value) => {
                    let mut sense = PwrmodePd6PdSense(raw_value);
                    if !sense.pd_on_cm55() {
                        tracing::debug!("Powering on CM55 domain (PD6.PD_SENSE @ {address:#010x})");
                        sense.set_pd_on_cm55(true);
                        value = Some(sense.0);
                    }
                    read_error = None;
                    break;
                }
                Err(error) => {
                    tracing::debug!(
                        "PSOC Edge: PD_SENSE read at {address:#010x} failed (attempt {attempt}/{MAX_ATTEMPTS}), recovering DP: {error:?}"
                    );
                    // Also on the last failure, so a disabled CM55 doesn't leave the shared DP degraded.
                    common::recover_dp(interface, self.cm33_ap.dp());
                    read_error = Some(error);
                }
            }
        }

        if let Some(error) = read_error {
            return Err(error);
        }

        if let Some(value) = value {
            interface
                .memory_interface(&self.cm33_ap)?
                .write_word_32(address, value)?;
            std::thread::sleep(std::time::Duration::from_millis(POST_CM55_ENABLE_SETTLE_MS));
        }
        Ok(())
    }

    fn enable_cm55_ap(
        &self,
        interface: &mut dyn ArmDebugInterface,
        address: u64,
    ) -> Result<(), ArmError> {
        let control = {
            let mut cm33_ap = interface.memory_interface(&self.cm33_ap)?;
            AppCpussApCtl(cm33_ap.read_word_32(address)?)
        };

        let value = {
            let mut control = control;
            if control.cm55_enable() && control.cm55_dbg_enable() && control.cm55_nid_enable() {
                None
            } else {
                control.set_cm55_enable(true);
                control.set_cm55_dbg_enable(true);
                control.set_cm55_nid_enable(true);
                Some(control.0)
            }
        };
        if let Some(value) = value {
            interface
                .memory_interface(&self.cm33_ap)?
                .write_word_32(address, value)?;
        }
        Ok(())
    }

    fn prepare_cm55_core(
        &self,
        interface: &mut dyn ArmDebugInterface,
        cm55_ctl_addr: u64,
    ) -> Result<(), ArmError> {
        let mut halted = false;
        {
            let mut cm55_ap = interface.memory_interface(&self.cm55_ap)?;
            let mut dhcsr = Dhcsr(0);
            dhcsr.enable_write();
            dhcsr.set_c_debugen(true);
            dhcsr.set_c_halt(true);
            cm55_ap.write_word_32(Dhcsr::get_mmio_address(), dhcsr.into())?;

            const MAX_RETRIES: usize = 10;
            for attempt in 1..=MAX_RETRIES {
                let dhcsr = Dhcsr(cm55_ap.read_word_32(Dhcsr::get_mmio_address())?);
                if dhcsr.c_debugen() && dhcsr.s_halt() {
                    tracing::debug!(
                        "CM55 debug interface enabled and core halted (attempt {attempt}/{MAX_RETRIES})"
                    );
                    halted = true;
                    break;
                }
                if attempt < MAX_RETRIES {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }

        let mut wait_read_faulted = false;
        let cpu_wait = {
            let mut cm33_ap = interface.memory_interface(&self.cm33_ap)?;
            match cm33_ap.read_word_32(cm55_ctl_addr) {
                Ok(value) => MxCm55Ctl(value).cm55_wait(),
                Err(error) => {
                    tracing::debug!(
                        "CM55 wait-state register not readable ({error:?}), assuming firmware manages the CM55"
                    );
                    wait_read_faulted = true;
                    false
                }
            }
        };
        if wait_read_faulted {
            common::recover_dp(interface, self.cm33_ap.dp());
        }

        if cpu_wait {
            tracing::debug!("CM55 held in CPU_WAIT, releasing it without changing PC/SP");
            self.release_cm55_from_wait(interface, cm55_ctl_addr)?;
        } else if !halted {
            self.ensure_cm55_halted(interface)?;
        }
        Ok(())
    }

    /// Returns `CoreDisabled` if the CM55's halting debug is no longer enabled.
    fn check_cm55_debug_enabled(
        &self,
        interface: &mut dyn ArmDebugInterface,
    ) -> Result<(), ArmError> {
        let mut cm55_ap = interface.memory_interface(&self.cm55_ap)?;
        let dhcsr = Dhcsr(cm55_ap.read_word_32(Dhcsr::get_mmio_address())?);
        if dhcsr.c_debugen() {
            Ok(())
        } else {
            Err(ArmError::CoreDisabled)
        }
    }

    /// Halts the CM55 for the debugger when it is first enabled.
    ///
    /// Returns `Err(ArmError::CoreDisabled)` if the CM55 debug interface is no longer
    /// accessible.
    fn ensure_cm55_halted(&self, interface: &mut dyn ArmDebugInterface) -> Result<(), ArmError> {
        let mut cm55_ap = interface.memory_interface(&self.cm55_ap)?;

        let dhcsr = Dhcsr(cm55_ap.read_word_32(Dhcsr::get_mmio_address())?);
        tracing::debug!("PSOC Edge: DHCSR = 0x{:08X}", dhcsr.0);
        drop(cm55_ap);
        if !dhcsr.c_debugen() {
            return Err(ArmError::CoreDisabled);
        }
        if dhcsr.s_halt() {
            tracing::debug!("PSOC Edge: CM55 core already halted");
            return Ok(());
        }

        // Core is running (e.g. firmware released it after the previous attach), halt
        // it so the debugger can read its state.
        let mut cm55_ap = interface.memory_interface(&self.cm55_ap)?;
        let mut halt = Dhcsr(0);
        halt.enable_write();
        halt.set_c_debugen(true);
        halt.set_c_halt(true);
        cm55_ap.write_word_32(Dhcsr::get_mmio_address(), halt.into())?;

        let mut dhcsr = Dhcsr(0);
        for _ in 0..100 {
            dhcsr = Dhcsr(cm55_ap.read_word_32(Dhcsr::get_mmio_address())?);
            if dhcsr.s_halt() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        if dhcsr.s_halt() {
            tracing::debug!("PSOC Edge: CM55 core halted successfully");
        } else if dhcsr.s_sleep() {
            tracing::warn!(
                "PSOC Edge: CM55 is in deep sleep (DHCSR={:#010x}), its memory is unreachable until it wakes",
                dhcsr.0
            );
        } else {
            tracing::warn!(
                "PSOC Edge: CM55 did not halt within 100ms (DHCSR={:#010x})",
                dhcsr.0
            );
        }
        Ok(())
    }

    /// Releases the CM55 from its post-reset wait halted, the caller's `DEMCR` is restored.
    fn release_cm55_from_wait(
        &self,
        interface: &mut dyn ArmDebugInterface,
        cm55_ctl_addr: u64,
    ) -> Result<(), ArmError> {
        use crate::architecture::arm::armv8m::Demcr;
        tracing::debug!("PSOC Edge: Releasing CM55 from wait state");
        // Enable vector-catch-on-reset so the CM55 halts immediately once released.
        let saved_demcr = {
            let mut cm55_ap = interface.memory_interface(&self.cm55_ap)?;
            let saved = cm55_ap.read_word_32(Demcr::get_mmio_address())?;
            let mut demcr = Demcr(saved);
            demcr.set_vc_corereset(true);
            cm55_ap.write_word_32(Demcr::get_mmio_address(), demcr.into())?;
            saved
        };

        // Clear CPU_WAIT via the CM33 AP so the CM55 leaves its wait state.
        {
            let mut cm33_ap = interface.memory_interface(&self.cm33_ap)?;
            let mut ctl = MxCm55Ctl(cm33_ap.read_word_32(cm55_ctl_addr)?);
            ctl.set_cm55_wait(false);
            cm33_ap.write_word_32(cm55_ctl_addr, ctl.0)?;
        }

        // Halt the CM55 and wait until it reports being in debug state.
        let halted = {
            let mut cm55_ap = interface.memory_interface(&self.cm55_ap)?;
            let mut dhcsr = Dhcsr(0);
            dhcsr.enable_write();
            dhcsr.set_c_debugen(true);
            dhcsr.set_c_halt(true);
            cm55_ap.write_word_32(Dhcsr::get_mmio_address(), dhcsr.into())?;

            let mut halted = false;
            for _ in 0..100 {
                if Dhcsr(cm55_ap.read_word_32(Dhcsr::get_mmio_address())?).s_halt() {
                    halted = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            halted
        };

        // Restore the original DEMCR (removes the temporary vector-catch).
        {
            let mut cm55_ap = interface.memory_interface(&self.cm55_ap)?;
            cm55_ap.write_word_32(Demcr::get_mmio_address(), saved_demcr)?;
        }

        if !halted {
            tracing::warn!("PSOC Edge: CM55 did not halt after clearing CPU_WAIT");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::PsocEdge;
    use crate::config::Registry;

    #[test]
    fn ppc_find_region_matches_first_sized_region() {
        // R_ATT[28:24] = size exponent n, region spans 2 << n bytes.
        let r_addr = [0x4400_0000, 0x441C_0000, 0x4416_0000, 0x441C_1000];
        let r_att = [0, 11 << 24, 15 << 24, 11 << 24];

        assert_eq!(
            PsocEdge::ppc_find_region(0x441C_1000, &r_addr, &r_att),
            Some(3)
        );
        assert_eq!(
            PsocEdge::ppc_find_region(0x4416_0004, &r_addr, &r_att),
            Some(2)
        );
        assert_eq!(
            PsocEdge::ppc_find_region(0x4400_0000, &r_addr, &r_att),
            None
        );
        assert_eq!(
            PsocEdge::ppc_find_region(0x4500_0000, &r_addr, &r_att),
            None
        );
    }

    #[test]
    fn validate_psoc_edge_targets() {
        let registry = Registry::from_builtin_families();
        let family = registry
            .families()
            .iter()
            .find(|family| family.name == "psoc_e84")
            .unwrap();
        for chip in family.variants() {
            _ = PsocEdge::create(chip);
        }
    }
}
