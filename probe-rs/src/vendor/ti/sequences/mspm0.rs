//! Sequences for TI MSPM0 devices.
//!
//! Documentation of the debug subsystem is available in "Hardware Programming and Debugger Guide for
//! MSPM0" (<https://www.ti.com/lit/an/slaaeo5/slaaeo5.pdf>)
//!
//! The MSPM0's AHB-AP lives in power domain PD1. Entering DEEPSLEEP (STOP or STANDBY) disables
//! PD1, which makes the AHB-AP undiscoverable and drops the debug session. This is not limited to
//! applications that sleep deliberately: a blank device parks itself in STANDBY0 after roughly ten
//! seconds of bootcode, which revokes the AHB-AP the same way.
//!
//! The override is the PWR-AP (APSEL 4). Setting `INHIBITSLEEP` and `FORCEACTIVE` in its `DPREC0`
//! register forces the device out of low-power mode and keeps it out for as long as the debugger
//! is attached. TI documents this as mandatory when adding MSPM0 support ("Hardware Programming
//! and Debugger Guide for MSPM0", SLAAEO5 section 3.1).
//!
//! The values here are transcribed from TI's own low-power-mode patches shipped in the MSPM0 SDK
//! (`tools/keil/low_power_mode_patch/*.pdsc` `DebugPortStart` sequences, cross-checked against
//! `tools/iar/low_power_mode_patch/*.dmac` `_InhibitSleepForceActive()`).

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::MemoryMappedRegister;
use crate::architecture::arm::ap::{AddressIncrement, ApRegister, CSW, DRW, DataSize, IDR, TAR};
use crate::architecture::arm::core::armv6m::{Demcr, Dhcsr};
use crate::architecture::arm::core::registers::cortex_m::PC;
use crate::architecture::arm::dp::DpAddress;
use crate::architecture::arm::memory::ArmMemoryInterface;
use crate::architecture::arm::sequences::{
    ArmDebugSequence, ArmDebugSequenceError, cortex_m_wait_for_reset,
};
use crate::architecture::arm::{
    ArmCoreInterface, ArmDebugInterface, ArmError, DapAccess, DapError, FullyQualifiedApAddress,
    Pins,
};
use crate::session::MissingPermissions;
use probe_rs_target::CoreType;

/// Access Port Select values used by this sequence.
#[derive(Debug, Clone, Copy)]
enum ApSel {
    /// AHB-AP: memory access to the core. It lives in power domain PD1, so it is missing while
    /// the device is in a low-power state.
    Ahb = 0,
    /// SEC-AP: the mailbox the boot ROM services, used to recover an inaccessible device.
    Sec = 2,
    /// PWR-AP: controls the power and reset state of the CPU for debug purposes.
    Pwr = 4,
}

impl From<ApSel> for FullyQualifiedApAddress {
    fn from(apsel: ApSel) -> Self {
        FullyQualifiedApAddress::v1_with_default_dp(apsel as u8)
    }
}

/// Debug power and reset control register, PWR-AP register bank 0.
const DPREC0: u64 = 0x00;
/// System power and reset control register, PWR-AP register bank 15.
///
/// The AP bank is derived from the register address by the communication interface, so this can be
/// addressed as a plain offset.
const SPREC: u64 = 0xF0;

/// `DPREC0.FORCEACTIVE` — force the device out of a low-power state.
const DPREC0_FORCEACTIVE: u32 = 1 << 3;
/// `DPREC0.DEBUGPOWER`.
///
/// Documented as Reserved in SLAAEO5 table 3-3, but set by both of TI's toolchain patches.
const DPREC0_DEBUGPOWER: u32 = 1 << 19;
/// `DPREC0.INHIBITSLEEP` — refuse requests to enter DEEPSLEEP.
const DPREC0_INHIBITSLEEP: u32 = 1 << 20;

/// Bits 23:21 of `DPREC0`.
///
/// Undocumented. TI's patches call these the "sticky" bits and take a recovery path when any of
/// them is set, so we do the same.
const DPREC0_STICKY: u32 = 0x00E0_0000;

/// The steady-state value written to `DPREC0`.
///
/// TI's patches also set `RST CTL` (bits 16:14) to `100b`, halt on reset, which stops the core at
/// every reset while the debugger is attached, the application's own included (SLAAEO5 section
/// 3.2.2). `RST CTL` stays `000b` here: a reset catch comes from `DEMCR` instead.
const DPREC0_DEBUG_ENABLE: u32 = DPREC0_FORCEACTIVE | DPREC0_DEBUGPOWER | DPREC0_INHIBITSLEEP;

/// `SPREC.SYS RST`.
const SPREC_SYS_RST: u32 = 1 << 0;

/// How long an AHB-AP write is left alone before it is read back: longer than a write takes while
/// the bus runs from LFCLK.
const AHB_AP_WRITE_SETTLE: Duration = Duration::from_millis(2);

/// Whether `csw` selects the 32-bit accesses without address increment that DHCSR needs.
fn word_no_increment(csw: CSW) -> bool {
    csw.SIZE() == DataSize::U32 && csw.AddrInc() == AddressIncrement::Off
}

/// SEC-AP `TXDATA`, the word passed alongside a mailbox command.
const TXDATA: u64 = 0x00;
/// SEC-AP `TXCTL`, which takes the command.
const TXCTL: u64 = 0x04;
/// SEC-AP `RXDATA`, the boot ROM's answer. Reading it clears `RXCTL.RXVLD`.
const RXDATA: u64 = 0x08;
/// SEC-AP `RXCTL`. Bit 0 is `RXVLD`, and bits 7:1 echo the command the boot ROM answered.
const RXCTL: u64 = 0x0C;

/// `RXCTL.RXVLD`.
const RXCTL_RX_VALID: u32 = 1 << 0;
/// The bits of `RXCTL` that echo the command, TI's `SECAP_CMD_MASK`.
const RXCTL_COMMAND: u32 = 0xFE;

/// DSSM "Mass Erase": erases MAIN and leaves NONMAIN, and so the debug access policy, alone
/// (SLAAEO5 section 4.1.2).
const DSSM_MASS_ERASE: u32 = 0x020C;
/// DSSM "Factory Reset": erases MAIN and rewrites NONMAIN with TI's defaults, which open debug
/// access (SLAAEO5 section 4.1.1). The boot code serves it even when NONMAIN fails its CRC check
/// (SLAU847 section 1.4.1.1).
const DSSM_FACTORY_RESET: u32 = 0x020A;
/// `RXDATA` bits 31:8 once the boot ROM has accepted a command, TI's `DSSM_CMD_RECEIVED`.
const DSSM_CMD_RECEIVED: u32 = 0x0100;

/// How long the staged command is left before the reset. TI's CCS script waits a second here.
const DSSM_STAGE_WAIT: Duration = Duration::from_millis(500);
/// How long nRESET is held low. Any pulse shorter than a second is a BOOTRST, which runs the boot
/// code that services the mailbox; held longer, it becomes a POR, which wipes the mailbox.
const BOOT_RESET_PULSE: Duration = Duration::from_millis(50);
/// How long the boot ROM has to answer after the reset.
const DSSM_ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the boot code has to open the AHB-AP once the device is out of reset.
const BOOT_OPEN_TIMEOUT: Duration = Duration::from_millis(100);
/// How long the AHB-AP has to open after a factory reset.
const FACTORY_RESET_OPEN_TIMEOUT: Duration = Duration::from_secs(1);

/// MAIN's reset vector, the second word of its vector table.
const MAIN_RESET_VECTOR: u64 = 0x4;
/// How long the core has to stop at the first instruction once a reset is over.
const RESET_HALT_TIMEOUT: Duration = Duration::from_millis(10);
/// `SYSCTL.RESETLEVEL`, the reset a `RESETCMD` issues. The same address on every MSPM0 family in
/// TI's SDK.
const SYSCTL_RESETLEVEL: u64 = 0x400B_0300;
/// `SYSCTL.RESETCMD`.
const SYSCTL_RESETCMD: u64 = 0x400B_0304;
/// A SYSRST that leaves the bootstrap loader and starts the application, how TI's own bootstrap
/// loader starts it. TI's SDK calls it `BOOTLOADEREXIT`; the TRM's table 2-8 lists levels 0 to 3
/// only.
const RESETLEVEL_BOOTLOADER_EXIT: u32 = 4;
/// `RESETCMD.KEY` and `RESETCMD.GO`.
const RESETCMD_GO: u32 = 0xE400_0001;

/// How the AHB-AP answers a read of its IDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AhbAccess {
    Open,
    /// The IDR reads as zero.
    Shut,
    /// The AP answers FAULT, because the core has locked up.
    Faults,
}

/// Why an MSPM0 refuses debug access.
#[derive(Debug, thiserror::Error, docsplay::Display)]
#[non_exhaustive]
pub enum Mspm0Error {
    /// Debug access is shut by the device's NONMAIN configuration, or because nRESET is held. With
    /// the 'erase_all' permission, probe-rs can factory-reset a device that NONMAIN shuts.
    DebugAccessShut,
}

/// Marker struct indicating initialization sequencing for MSPM0 family parts.
#[derive(Debug)]
pub struct MSPM0 {
    /// Chip name, used to select the recovery variant.
    name: String,
    /// Whether this part needs the longer sticky-bit recovery sequence.
    long_recovery: bool,
    /// Whether the boot ROM can mass erase through the mailbox. The MSPM0C and MSPS families
    /// cannot (SLAAEO5 section 4.1).
    mailbox_mass_erase: bool,
}

impl MSPM0 {
    /// Create the sequencer for the MSPM0 family of parts.
    pub fn create(name: String) -> Arc<Self> {
        // TI ships two flavours of the recovery path. The MSPM0C110X and MSPS003FX packs use a
        // longer variant; every other family uses the short one.
        let long_recovery = name.starts_with("MSPM0C110") || name.starts_with("MSPS003F");
        let mailbox_mass_erase = !name.starts_with("MSPM0C") && !name.starts_with("MSPS");

        Arc::new(Self {
            name,
            long_recovery,
            mailbox_mass_erase,
        })
    }

    /// Read `DPREC0` and log it, mirroring the `Message()` calls in TI's debug sequences.
    fn read_dprec0(&self, interface: &mut dyn DapAccess) -> Result<u32, ArmError> {
        let pwr_ap: FullyQualifiedApAddress = ApSel::Pwr.into();
        let value = interface.read_raw_ap_register(&pwr_ap, DPREC0)?;
        tracing::debug!("{}: DPREC0 is {:#010x}", self.name, value);
        Ok(value)
    }

    fn write_dprec0(&self, interface: &mut dyn DapAccess, value: u32) -> Result<(), ArmError> {
        let pwr_ap: FullyQualifiedApAddress = ApSel::Pwr.into();
        interface.write_raw_ap_register(&pwr_ap, DPREC0, value)
    }

    fn write_sprec(&self, interface: &mut dyn DapAccess, value: u32) -> Result<(), ArmError> {
        let pwr_ap: FullyQualifiedApAddress = ApSel::Pwr.into();
        interface.write_raw_ap_register(&pwr_ap, SPREC, value)
    }

    /// Whether the AHB-AP answers.
    ///
    /// `FORCEACTIVE` needs a moment to bring PD1 back up, so this polls rather than reading once.
    /// Treating a slow wake as an absent AP would put us straight back into resetting a device
    /// that was only asleep.
    fn ahb_ap_responds(&self, interface: &mut dyn DapAccess) -> bool {
        let ahb_ap: FullyQualifiedApAddress = ApSel::Ahb.into();

        let start = Instant::now();
        loop {
            if matches!(interface.read_raw_ap_register(&ahb_ap, IDR::ADDRESS), Ok(idr) if idr != 0)
            {
                return true;
            }
            if start.elapsed() > Duration::from_millis(10) {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Write an AHB-AP register on its own, give the write time to finish, and check that `done`
    /// accepts what the register reads back.
    ///
    /// While the core sleeps in STANDBY the bus runs from LFCLK, and a write the DP has accepted
    /// can be lost, without WDATAERR, when the next transfer gets WAIT at the wrong moment. So each
    /// write goes out on its own, after the one before has finished, and is read back.
    fn write_ahb_ap_checked(
        &self,
        interface: &mut dyn DapAccess,
        what: &str,
        addr: u64,
        value: u32,
        done: impl Fn(u32) -> bool,
    ) -> bool {
        let ahb_ap: FullyQualifiedApAddress = ApSel::Ahb.into();

        if let Err(error) = interface.write_raw_ap_register(&ahb_ap, addr, value) {
            tracing::debug!("{}: writing {what} failed: {error}", self.name);
            return false;
        }
        thread::sleep(AHB_AP_WRITE_SETTLE);
        match interface.read_raw_ap_register(&ahb_ap, addr) {
            Ok(read) if done(read) => true,
            Ok(read) => {
                tracing::debug!("{}: {what} did not take, read back {read:#010x}", self.name);
                false
            }
            Err(error) => {
                tracing::debug!("{}: reading {what} back failed: {error}", self.name);
                false
            }
        }
    }

    /// Take a core that sleeps in STANDBY out of `WFI` with a halt, then resume it.
    ///
    /// `FORCEACTIVE` makes the AHB-AP answer but leaves the core in `WFI` and the bus slow. Once
    /// the core has left `WFI`, `INHIBITSLEEP` keeps it out of STANDBY for the rest of the session.
    /// A debug halt is a wakeup the application has to tolerate (ARMv6-M B1.5.17). Returns false
    /// if an access failed, or if a sleeping core could not be woken.
    fn wake_core(&self, interface: &mut dyn DapAccess) -> bool {
        let ahb_ap: FullyQualifiedApAddress = ApSel::Ahb.into();

        let mut csw = match interface.read_raw_ap_register(&ahb_ap, CSW::ADDRESS) {
            Ok(csw) => CSW::from_raw(csw),
            Err(error) => {
                tracing::debug!("{}: reading the AHB-AP CSW failed: {error}", self.name);
                return false;
            }
        };
        if !word_no_increment(csw) {
            csw.set_SIZE(DataSize::U32);
            csw.set_AddrInc(AddressIncrement::Off);
            if !self.write_ahb_ap_checked(interface, "CSW", CSW::ADDRESS, csw.into(), |read| {
                word_no_increment(CSW::from_raw(read))
            }) {
                return false;
            }
        }

        let dhcsr_address = Dhcsr::get_mmio_address() as u32;
        if !self.write_ahb_ap_checked(interface, "TAR", TAR::ADDRESS, dhcsr_address, |read| {
            read == dhcsr_address
        }) {
            return false;
        }

        let dhcsr = match interface.read_raw_ap_register(&ahb_ap, DRW::ADDRESS) {
            Ok(dhcsr) => Dhcsr(dhcsr),
            Err(error) => {
                tracing::debug!("{}: reading DHCSR failed: {error}", self.name);
                return false;
            }
        };
        if !dhcsr.s_sleep() {
            return true;
        }

        let mut halt = Dhcsr(0);
        halt.set_c_debugen(true);
        halt.set_c_halt(true);
        halt.enable_write();
        if !self.write_ahb_ap_checked(
            interface,
            "the halt request",
            DRW::ADDRESS,
            halt.into(),
            |read| Dhcsr(read).s_halt(),
        ) {
            return false;
        }

        let mut resume = Dhcsr(0);
        resume.set_c_debugen(true);
        resume.enable_write();
        self.write_ahb_ap_checked(
            interface,
            "the resume request",
            DRW::ADDRESS,
            resume.into(),
            |read| !Dhcsr(read).s_halt(),
        )
    }

    /// Recover a device whose `DPREC0` sticky bits are set.
    ///
    /// The meaning of bits 23:21 is undocumented; this reproduces what TI's packs do.
    fn recover_sticky(&self, interface: &mut dyn DapAccess) -> Result<(), ArmError> {
        tracing::warn!(
            "{}: DPREC0 sticky bits are set, running the PWR-AP recovery sequence",
            self.name
        );

        self.write_sprec(interface, SPREC_SYS_RST)?;

        if self.long_recovery {
            self.read_dprec0(interface)?;
            self.write_dprec0(interface, DPREC0_FORCEACTIVE)?;

            self.read_dprec0(interface)?;
            self.write_dprec0(interface, DPREC0_DEBUG_ENABLE | DPREC0_STICKY)?;

            self.read_dprec0(interface)?;
            self.write_sprec(interface, SPREC_SYS_RST)?;
            self.write_dprec0(interface, DPREC0_DEBUG_ENABLE)?;
        } else {
            // Writing the sticky bits back preserves them, as TI's packs do.
            self.write_dprec0(interface, DPREC0_DEBUG_ENABLE | DPREC0_STICKY)?;
        }

        self.read_dprec0(interface)?;

        Ok(())
    }

    /// Have the boot ROM run a mailbox command, named `what` in errors.
    ///
    /// The boot code reads the mailbox only out of a BOOTRST, so the command is staged before the
    /// reset rather than issued after it. A system reset through the PWR-AP is a lower reset level
    /// and does not run the boot code, which leaves the reset pin as the only way in from here
    /// (SLAAEO5 section 4.1).
    fn dssm_command(
        &self,
        interface: &mut dyn ArmDebugInterface,
        command: u32,
        what: &str,
    ) -> Result<(), ArmError> {
        let sec_ap: FullyQualifiedApAddress = ApSel::Sec.into();

        interface.write_raw_ap_register(&sec_ap, TXCTL, command)?;
        interface.write_raw_ap_register(&sec_ap, TXDATA, 0)?;

        // Drain anything an earlier command left in the receive side, or its answer will be
        // mistaken for this one's.
        let _ = interface.read_raw_ap_register(&sec_ap, RXDATA);
        let _ = interface.read_raw_ap_register(&sec_ap, RXCTL);
        let _ = interface.flush();
        thread::sleep(DSSM_STAGE_WAIT);

        Self::boot_reset(interface)?;

        // An access can fail while the device comes out of reset, so a failed read counts as no
        // answer yet.
        let start = Instant::now();
        let rxctl = loop {
            let rxctl = interface.read_raw_ap_register(&sec_ap, RXCTL).unwrap_or(0);
            if rxctl & RXCTL_RX_VALID != 0 {
                break rxctl;
            }
            if start.elapsed() > DSSM_ANSWER_TIMEOUT {
                return Err(ArmDebugSequenceError::custom(format!(
                    "MSPM0: the boot ROM did not answer the {what} command"
                ))
                .into());
            }
            thread::sleep(Duration::from_millis(1));
        };
        let response = interface.read_raw_ap_register(&sec_ap, RXDATA)?;
        tracing::debug!(
            "{}: boot ROM answered RXCTL {rxctl:#010x} RXDATA {response:#010x}",
            self.name
        );

        if (rxctl & RXCTL_COMMAND) != (command & RXCTL_COMMAND)
            || response >> 8 != DSSM_CMD_RECEIVED
        {
            return Err(ArmDebugSequenceError::custom(format!(
                "MSPM0: {what} rejected, RXCTL {rxctl:#010x} RXDATA {response:#010x}"
            ))
            .into());
        }

        Ok(())
    }

    /// Reset NONMAIN to TI's defaults through the boot ROM's mailbox, which also erases MAIN.
    fn dssm_factory_reset(
        &self,
        interface: &mut dyn ArmDebugInterface,
        default_ap: &FullyQualifiedApAddress,
    ) -> Result<(), ArmError> {
        self.dssm_command(interface, DSSM_FACTORY_RESET, "factory reset")?;

        // A command that NONMAIN puts behind a password does nothing until the password follows
        // (SLAAEO5 section 4.1). TI's defaults open debug access in the same boot, so the AHB-AP
        // answering is what shows the reset happened.
        if Self::wait_while_shut(interface, default_ap, FACTORY_RESET_OPEN_TIMEOUT)?
            != AhbAccess::Open
        {
            return Err(ArmDebugSequenceError::custom(
                "MSPM0: debug access stayed shut after the factory reset; NONMAIN may require a \
                 password for it",
            )
            .into());
        }

        tracing::warn!(
            "{}: NONMAIN reset to TI's defaults and main flash erased.",
            self.name
        );

        Ok(())
    }

    /// Whether the core has stopped at the reset catch.
    fn stopped_at_reset(interface: &mut dyn ArmMemoryInterface) -> Result<bool, ArmError> {
        let start = Instant::now();
        while !Dhcsr(interface.read_word_32(Dhcsr::get_mmio_address())?).s_halt() {
            if start.elapsed() > RESET_HALT_TIMEOUT {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether a SYSRST left the core in the boot ROM rather than at MAIN's reset vector.
    ///
    /// A boot that finds MAIN's stack pointer and reset vector unprogrammed starts the bootstrap
    /// loader (datasheet SLASEX0 section 8.27), and the resets after it go back to the boot ROM,
    /// even once an image has been programmed. With the reset catch set, the core's PC shows where
    /// the reset went. A core that did not stop is left alone.
    fn boot_rom_kept_core(&self, core: &mut ArmCoreInterface<'_>) -> Result<bool, ArmError> {
        let interface = core.memory();
        if !Self::stopped_at_reset(interface)? {
            return Ok(false);
        }

        let reset_vector = interface.read_word_32(MAIN_RESET_VECTOR)?;
        if reset_vector == 0xFFFF_FFFF {
            return Ok(false);
        }
        let pc = core.read_core_reg(PC.id())?;
        Ok(pc != reset_vector & !1)
    }

    /// Pulse nRESET for a BOOTRST, which runs the boot code. This also releases a reset that an
    /// attach under reset holds.
    fn boot_reset(interface: &mut dyn ArmDebugInterface) -> Result<(), ArmError> {
        let mut pins = Pins(0);
        pins.set_nreset(true);
        interface.swj_pins(0, pins.0 as u32, 0)?;
        thread::sleep(BOOT_RESET_PULSE);
        interface.swj_pins(pins.0 as u32, pins.0 as u32, 0)?;
        Ok(())
    }

    /// Read the AHB-AP's IDR. Any error other than FAULT is the wire's.
    fn ahb_ap_access(
        interface: &mut dyn DapAccess,
        ap: &FullyQualifiedApAddress,
    ) -> Result<AhbAccess, ArmError> {
        match interface.read_raw_ap_register(ap, IDR::ADDRESS) {
            Ok(0) => Ok(AhbAccess::Shut),
            Ok(_) => Ok(AhbAccess::Open),
            Err(ArmError::Dap(DapError::FaultResponse)) => Ok(AhbAccess::Faults),
            Err(error) => Err(error),
        }
    }

    /// Read the AHB-AP until it stops reading as shut, for up to `timeout`.
    fn wait_while_shut(
        interface: &mut dyn DapAccess,
        ap: &FullyQualifiedApAddress,
        timeout: Duration,
    ) -> Result<AhbAccess, ArmError> {
        let start = Instant::now();
        loop {
            let access = Self::ahb_ap_access(interface, ap)?;
            if access != AhbAccess::Shut || start.elapsed() > timeout {
                return Ok(access);
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl ArmDebugSequence for MSPM0 {
    fn debug_port_start(
        &self,
        interface: &mut dyn DapAccess,
        dp: DpAddress,
    ) -> Result<(), ArmError> {
        self.debug_port_start_default(interface, dp)?;

        // Everything below is specific to MSPM0: keep the device out of DEEPSLEEP for as long as
        // we are attached, otherwise the AHB-AP disappears along with power domain PD1.
        //
        // A failure here is not recoverable by us: if `DEBUGSS.SPECIAL_AUTH.PWRAPEN` is deasserted
        // in NONMAIN, a DAPBUS firewall isolates the PWR-AP entirely. Let the error propagate
        // rather than continuing into a session that will drop a few seconds later.
        let dprec0 = self.read_dprec0(interface)?;

        if dprec0 & DPREC0_STICKY == 0 {
            self.write_dprec0(interface, DPREC0_DEBUG_ENABLE)?;
            return Ok(());
        }

        // The sticky bits are set on any device that has been in a low-power state, not only on
        // one that needs recovering, so finding them set is not on its own a reason to reset the
        // device. Write what the recovery would write and see whether the AHB-AP comes back:
        // `FORCEACTIVE` is what makes it discoverable again (SLAAEO5 section 3.1). Only when it
        // stays missing, or the core cannot be woken, is there something wrong, and only then is a
        // system reset worth its cost.
        self.write_dprec0(interface, DPREC0_DEBUG_ENABLE | DPREC0_STICKY)?;

        if self.ahb_ap_responds(interface) && self.wake_core(interface) {
            return Ok(());
        }

        self.recover_sticky(interface)
    }

    fn debug_core_stop(
        &self,
        interface: &mut dyn ArmMemoryInterface,
        core_type: CoreType,
    ) -> Result<(), ArmError> {
        // Let the core be torn down normally first; the PWR-AP write below is what lets the device
        // sleep again, so it has to come last.
        self.debug_core_stop_default(interface, core_type)?;

        let interface = interface.get_arm_debug_interface()?;

        // Hand low-power control back to the application. Leaving INHIBITSLEEP set would keep the
        // part awake and burning current until its next reset.
        let dprec0 = self.read_dprec0(interface)?;
        self.write_dprec0(
            interface,
            dprec0 & !(DPREC0_INHIBITSLEEP | DPREC0_FORCEACTIVE),
        )?;

        Ok(())
    }

    fn debug_device_unlock(
        &self,
        interface: &mut dyn ArmDebugInterface,
        default_ap: &FullyQualifiedApAddress,
        permissions: &crate::Permissions,
    ) -> Result<(), ArmError> {
        // Everything past this point needs the AHB-AP, and erasing the device does not fix a
        // wire error.
        let mut access = Self::ahb_ap_access(interface, default_ap)?;
        if access == AhbAccess::Open {
            return Ok(());
        }

        if access == AhbAccess::Shut {
            // The AHB-AP also reads as shut while nRESET is held and while the boot code runs. The
            // DPREC0 write in debug_port_start does not take then, so a device that opens is
            // attached again.
            access = Self::wait_while_shut(interface, default_ap, BOOT_OPEN_TIMEOUT)?;
        }

        if access == AhbAccess::Shut {
            if permissions.erase_all().is_err() {
                return Err(ArmDebugSequenceError::SequenceSpecific(Box::new(
                    Mspm0Error::DebugAccessShut,
                ))
                .into());
            }

            // A factory reset rewrites NONMAIN, so first release any reset an attach under reset
            // holds. Only a device that NONMAIN shuts stays shut after it boots.
            Self::boot_reset(interface)?;
            access = Self::wait_while_shut(interface, default_ap, BOOT_OPEN_TIMEOUT)?;
            if access == AhbAccess::Shut {
                self.dssm_factory_reset(interface, default_ap)?;
                return Err(ArmError::ReAttachRequired);
            }
        }

        if access == AhbAccess::Open {
            return Err(ArmError::ReAttachRequired);
        }

        tracing::warn!(
            "{}: the AHB-AP answers with FAULT, so the core has most likely locked up: main flash \
             holds an image that faults it as soon as it runs.",
            self.name
        );

        if !self.mailbox_mass_erase {
            tracing::warn!(
                "{}: this family's boot ROM cannot mass erase, so probe-rs cannot recover it.",
                self.name
            );
            return Ok(());
        }

        // The only way back is to erase what the core is running, so this needs saying out loud
        // rather than happening quietly on an ordinary attach.
        permissions
            .erase_all()
            .map_err(|MissingPermissions(desc)| ArmError::MissingPermissions(desc))?;

        self.dssm_command(interface, DSSM_MASS_ERASE, "mass erase")?;

        // Warn rather than inform: the default stderr filter is `WARN`, so an `info!` here is
        // invisible next to the warnings before it and the recovery reads as a failure.
        tracing::warn!("{}: main flash erased, device recovered.", self.name);

        Err(ArmError::ReAttachRequired)
    }

    fn reset_system(
        &self,
        core: &mut ArmCoreInterface<'_>,
        core_type: CoreType,
        debug_base: Option<u64>,
    ) -> Result<(), ArmError> {
        let interface = core.memory();
        // Where the reset goes only shows once the core stops at its first instruction. A caller
        // that wants the core halted has set the catch already.
        let caller_catches =
            Demcr(interface.read_word_32(Demcr::get_mmio_address())?).vc_corereset();
        if !caller_catches {
            self.reset_catch_set(core, core_type, debug_base)?;
        }
        let interface = core.memory();

        // SLAAE05 generally suggests one of two methods to perform a SYSRST:
        // 1. Write SYSCTL.RESETLEVEL and SYSCTL.RESETCMD.
        // 2. Write to SPREC.RST_CTL.
        //
        // We do not do the first option because it will fault when trying to write to SYSCTL
        // and it makes the reset cause a "Software-triggered SYSRST".
        //
        // The second option always works and has a reset cause of "Debug-triggered SYSRST"
        let dap_interface = interface
            .get_arm_debug_interface()
            .expect("MSPM0 is always ARM");

        // Write SPREC.SYS_RST to do a SYSRST.
        self.write_sprec(dap_interface, SPREC_SYS_RST)?;

        // SYSRST resets both the peripherals and CPU.
        // Need to wait for the CPU to reset.
        cortex_m_wait_for_reset(interface)?;

        // Leaving the bootstrap loader starts the image without the BOOTRST that would shut a
        // device unlocked with its password again.
        if self.boot_rom_kept_core(core)? {
            tracing::debug!(
                "{}: the reset went to the boot ROM, not to MAIN's reset vector; leaving the \
                 bootstrap loader",
                self.name
            );
            let interface = core.memory();
            interface.write_word_32(SYSCTL_RESETLEVEL, RESETLEVEL_BOOTLOADER_EXIT)?;
            // The device resets before the write completes, so the access fails.
            let _ = interface.write_word_32(SYSCTL_RESETCMD, RESETCMD_GO);
            cortex_m_wait_for_reset(interface)?;
        }

        if !caller_catches {
            self.reset_catch_clear(core, core_type, debug_base)?;
            let interface = core.memory();
            if Self::stopped_at_reset(interface)? {
                let mut run = Dhcsr(0);
                run.set_c_debugen(true);
                run.enable_write();
                interface.write_word_32(Dhcsr::get_mmio_address(), run.into())?;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::architecture::arm::dp::{Ctrl, DPIDR, DpRegister, DpRegisterAddress};
    use crate::core::CommonCoreState;

    /// TI's Keil packs and IAR macros write 0x0019_0008 and 0x00F9_0008, which add halt on reset;
    /// pinned so a change to the bit definitions above cannot silently alter what goes on the wire.
    #[test]
    fn dprec0_values_match_ti_patches_without_halt_on_reset() {
        assert_eq!(DPREC0_DEBUG_ENABLE, 0x0018_0008);
        assert_eq!(DPREC0_DEBUG_ENABLE | DPREC0_STICKY, 0x00F8_0008);
        assert_eq!(DPREC0_FORCEACTIVE, 0x0000_0008);
    }

    #[test]
    fn long_recovery_is_limited_to_c110x_and_msps003fx() {
        for name in ["MSPM0C1103", "MSPM0C1104", "MSPS003F3", "MSPS003F4"] {
            assert!(
                MSPM0::create(name.to_string()).long_recovery,
                "{name} should use the long recovery sequence"
            );
        }

        for name in ["MSPM0L1306", "MSPM0L2228", "MSPM0G3507", "MSPM0G3519"] {
            assert!(
                !MSPM0::create(name.to_string()).long_recovery,
                "{name} should use the short recovery sequence"
            );
        }
    }

    /// Guards the chip-name prefix matching in `vendor/ti/mod.rs`: every built-in MSPM0 target must
    /// resolve to this sequence rather than falling through to the generic ARM default.
    #[test]
    fn all_builtin_mspm0_targets_get_the_mspm0_sequence() {
        let registry = crate::config::Registry::from_builtin_families();

        let names = [
            "MSPM0C1104",
            "MSPM0L1306",
            "MSPM0L2228",
            "MSPM0G3507",
            "MSPM0G5187",
            "MSPM0G3519",
        ];

        for name in names {
            let target = registry
                .get_target_by_name(name)
                .unwrap_or_else(|e| panic!("{name} is not a built-in target: {e}"));

            let debug_sequence = format!("{:?}", target.debug_sequence);
            assert!(
                debug_sequence.contains("MSPM0"),
                "{name} resolved to {debug_sequence}, expected the MSPM0 sequence"
            );
        }
    }

    /// An MSPM0 seen through its debug ports.
    ///
    /// Its AHB-AP reads as zero while nRESET is low and for the first `booting` reads after. Past
    /// that, it answers once `FORCEACTIVE` is set if `ap_returns`, and answers FAULT if
    /// `locked_up` or fails on the wire if `wire_error`. Its core sleeps in `WFI` if `asleep`, and
    /// its halt requests are lost if `halt_lost`, as a write the next transfer's WAIT catches can
    /// be while the bus is slow. When nRESET is pulsed with a command staged in the mailbox, its
    /// boot ROM answers it, refusing it if `rom_refuses`, and a factory reset it serves opens the
    /// AHB-AP if `factory_reset_opens`.
    ///
    /// Through its memory interface, a SYSRST sends the core to the boot ROM if `blank_boot`, and
    /// otherwise to MAIN's reset vector, `reset_vector`; the core stops there if `DEMCR` sets the
    /// reset catch, unless `ignores_catch`. Leaving the bootstrap loader clears `blank_boot` unless
    /// MAIN is still blank.
    #[derive(Default)]
    struct SleepingMspm0 {
        blank_boot: bool,
        reset_vector: u32,
        demcr: u32,
        ignores_catch: bool,
        pc: u32,
        dcrsr: u32,
        reset_level: u32,
        bootloader_exits: usize,
        ap_returns: bool,
        locked_up: bool,
        wire_error: bool,
        asleep: bool,
        halt_lost: bool,
        dprec0: u32,
        sprec_writes: Vec<u32>,
        csw: u32,
        tar: u32,
        halted: bool,
        halts: usize,
        rom_refuses: bool,
        sec_ap_writes: Vec<(u64, u32)>,
        reset_low: bool,
        resets: usize,
        serviced: bool,
        factory_reset_opens: bool,
        booting: usize,
    }

    /// Where a SYSRST that went to the boot ROM leaves the core.
    const BOOT_ROM_ENTRY: u32 = 0x0100_0004;

    impl SleepingMspm0 {
        fn system_reset(&mut self) {
            self.pc = if self.blank_boot {
                BOOT_ROM_ENTRY
            } else {
                self.reset_vector & !1
            };
            self.halted = self.demcr & 1 != 0 && !self.ignores_catch;
        }

        fn read_memory(&mut self, address: u64) -> u32 {
            const C_DEBUGEN: u32 = 1 << 0;
            const S_REGRDY: u32 = 1 << 16;
            const S_HALT: u32 = 1 << 17;
            match address {
                MAIN_RESET_VECTOR => self.reset_vector,
                0xE000_EDF0 => C_DEBUGEN | S_REGRDY | if self.halted { S_HALT } else { 0 },
                0xE000_EDFC => self.demcr,
                0xE000_EDF8 if self.dcrsr & 0x7F == 15 => self.pc,
                _ => 0,
            }
        }

        fn write_memory(&mut self, address: u64, value: u32) -> Result<(), ArmError> {
            match address {
                0xE000_EDF0 if value >> 16 == 0xA05F => self.halted = Dhcsr(value).c_halt(),
                0xE000_EDF4 => self.dcrsr = value,
                0xE000_EDFC => self.demcr = value,
                SYSCTL_RESETLEVEL => self.reset_level = value,
                SYSCTL_RESETCMD if value == RESETCMD_GO => {
                    if self.reset_level == RESETLEVEL_BOOTLOADER_EXIT {
                        self.bootloader_exits += 1;
                        self.blank_boot = self.reset_vector == 0xFFFF_FFFF;
                    }
                    self.system_reset();
                    return Err(ArmError::Dap(DapError::FaultResponse));
                }
                _ => {}
            }
            Ok(())
        }

        fn ahb_ap_idr(&mut self) -> Result<u32, ArmError> {
            if self.reset_low {
                return Ok(0);
            }
            if self.booting > 0 {
                self.booting -= 1;
                return Ok(0);
            }
            if self.locked_up {
                return Err(ArmError::Dap(DapError::FaultResponse));
            }
            if self.wire_error {
                return Err(ArmError::Dap(DapError::NoAcknowledge));
            }
            let open = self.ap_returns && self.dprec0 & DPREC0_FORCEACTIVE != 0;
            Ok(if open { 0x0477_0031 } else { 0 })
        }

        /// The command staged in the mailbox, if any.
        fn staged(&self) -> Option<u32> {
            self.sec_ap_writes
                .iter()
                .find(|&&(addr, _)| addr == TXCTL)
                .map(|&(_, command)| command)
        }

        /// Whether a DRW access reaches DHCSR: TAR points at it and CSW selects word accesses.
        fn dhcsr_selected(&self) -> bool {
            u64::from(self.tar) == Dhcsr::get_mmio_address() && self.csw & 0b111 == 0b010
        }
    }

    impl DapAccess for SleepingMspm0 {
        fn read_raw_dp_register(
            &mut self,
            _dp: DpAddress,
            addr: DpRegisterAddress,
        ) -> Result<u32, ArmError> {
            // A DPv2 SW-DP that is already powered up.
            Ok(match addr {
                DPIDR::ADDRESS => 0x6BA0_2477,
                Ctrl::ADDRESS => 0xF000_0000,
                _ => 0,
            })
        }

        fn write_raw_dp_register(
            &mut self,
            _dp: DpAddress,
            _addr: DpRegisterAddress,
            _value: u32,
        ) -> Result<(), ArmError> {
            Ok(())
        }

        fn read_raw_ap_register(
            &mut self,
            ap: &FullyQualifiedApAddress,
            addr: u64,
        ) -> Result<u32, ArmError> {
            let answered = self.serviced && !self.reset_low;
            Ok(match (ap.ap_v1()?, addr) {
                (0, IDR::ADDRESS) => return self.ahb_ap_idr(),
                (4, DPREC0) => self.dprec0,
                (2, RXCTL) if answered => {
                    self.staged().unwrap_or_default() & RXCTL_COMMAND | RXCTL_RX_VALID
                }
                (2, RXDATA) if answered && self.rom_refuses => 0x0001_0203,
                (2, RXDATA) if answered => 0x0001_0003,
                (0, CSW::ADDRESS) => self.csw,
                (0, TAR::ADDRESS) => self.tar,
                // S_HALT is bit 17, S_SLEEP bit 18.
                (0, DRW::ADDRESS) if self.dhcsr_selected() => {
                    (u32::from(self.halted) << 17) | (u32::from(self.asleep && !self.halted) << 18)
                }
                _ => 0,
            })
        }

        fn write_raw_ap_register(
            &mut self,
            ap: &FullyQualifiedApAddress,
            addr: u64,
            value: u32,
        ) -> Result<(), ArmError> {
            match (ap.ap_v1()?, addr) {
                (4, DPREC0) => self.dprec0 = value,
                (4, SPREC) => {
                    self.sprec_writes.push(value);
                    if value & SPREC_SYS_RST != 0 {
                        self.system_reset();
                    }
                }
                (2, _) => self.sec_ap_writes.push((addr, value)),
                (0, CSW::ADDRESS) => self.csw = value,
                (0, TAR::ADDRESS) => self.tar = value,
                (0, DRW::ADDRESS) if self.dhcsr_selected() && value >> 16 == 0xA05F => {
                    if !Dhcsr(value).c_halt() {
                        self.halted = false;
                    } else if !self.halt_lost {
                        self.halted = true;
                        self.halts += 1;
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    #[test]
    fn sticky_bits_reset_the_part_only_if_it_cannot_be_woken() {
        // (AHB-AP comes back, core asleep, halt lost) -> (reset, halts that landed)
        for (ap_returns, asleep, halt_lost, resets, halts) in [
            (true, true, false, false, 1),
            (true, true, true, true, 0),
            (true, false, false, false, 0),
            (false, true, false, true, 0),
        ] {
            let sequence = MSPM0::create("MSPM0L1306".to_string());
            let mut part = SleepingMspm0 {
                ap_returns,
                asleep,
                halt_lost,
                dprec0: DPREC0_STICKY,
                ..SleepingMspm0::default()
            };

            sequence
                .debug_port_start(&mut part, DpAddress::Default)
                .expect("debug_port_start should succeed");

            let case = format!("ap_returns {ap_returns}, asleep {asleep}, halt_lost {halt_lost}");
            assert_eq!(
                part.sprec_writes.contains(&SPREC_SYS_RST),
                resets,
                "{case}: SPREC writes {:x?}",
                part.sprec_writes
            );
            assert_eq!(part.halts, halts, "{case}: halts that landed");
            assert!(!part.halted, "{case}: the core was left halted");
        }
    }

    impl crate::architecture::arm::communication_interface::SwdSequence for SleepingMspm0 {
        fn swj_sequence(
            &mut self,
            _bits: &crate::probe::BitSequence,
        ) -> Result<(), crate::probe::DebugProbeError> {
            Ok(())
        }

        fn swj_pins(
            &mut self,
            pin_out: u32,
            pin_select: u32,
            _pin_wait: u32,
        ) -> Result<u32, crate::probe::DebugProbeError> {
            let mut nreset = Pins(0);
            nreset.set_nreset(true);
            let nreset = u32::from(nreset.0);
            if pin_select & nreset != 0 {
                if pin_out & nreset == 0 {
                    self.reset_low = true;
                } else if self.reset_low {
                    self.reset_low = false;
                    self.resets += 1;
                    self.serviced = self.staged().is_some();
                    if self.factory_reset_opens && self.staged() == Some(DSSM_FACTORY_RESET) {
                        self.ap_returns = true;
                    }
                }
            }
            Ok(pin_out)
        }
    }

    impl crate::architecture::arm::SwoAccess for SleepingMspm0 {
        fn enable_swo(
            &mut self,
            _config: &crate::architecture::arm::SwoConfig,
        ) -> Result<(), ArmError> {
            unimplemented!()
        }

        fn disable_swo(&mut self) -> Result<(), ArmError> {
            unimplemented!()
        }

        fn read_swo_timeout(&mut self, _timeout: Duration) -> Result<Vec<u8>, ArmError> {
            unimplemented!()
        }
    }

    impl ArmDebugInterface for SleepingMspm0 {
        fn reinitialize(&mut self) -> Result<(), ArmError> {
            Ok(())
        }

        fn access_ports(
            &mut self,
            _dp: DpAddress,
        ) -> Result<std::collections::BTreeSet<FullyQualifiedApAddress>, ArmError> {
            unimplemented!()
        }

        fn close(self: Box<Self>) -> crate::probe::Probe {
            unimplemented!()
        }

        fn select_debug_port(&mut self, _dp: DpAddress) -> Result<(), ArmError> {
            Ok(())
        }

        fn current_debug_port(&self) -> Option<DpAddress> {
            None
        }

        fn memory_interface(
            &mut self,
            _access_port_address: &FullyQualifiedApAddress,
        ) -> Result<Box<dyn ArmMemoryInterface + '_>, ArmError> {
            unimplemented!()
        }
    }

    impl crate::MemoryInterface<ArmError> for SleepingMspm0 {
        fn supports_native_64bit_access(&mut self) -> bool {
            false
        }

        fn read_64(&mut self, _address: u64, _data: &mut [u64]) -> Result<(), ArmError> {
            unimplemented!()
        }

        fn read_32(&mut self, address: u64, data: &mut [u32]) -> Result<(), ArmError> {
            for (word, address) in data.iter_mut().zip((address..).step_by(4)) {
                *word = self.read_memory(address);
            }
            Ok(())
        }

        fn read_16(&mut self, _address: u64, _data: &mut [u16]) -> Result<(), ArmError> {
            unimplemented!()
        }

        fn read_8(&mut self, _address: u64, _data: &mut [u8]) -> Result<(), ArmError> {
            unimplemented!()
        }

        fn write_64(&mut self, _address: u64, _data: &[u64]) -> Result<(), ArmError> {
            unimplemented!()
        }

        fn write_32(&mut self, address: u64, data: &[u32]) -> Result<(), ArmError> {
            for (&word, address) in data.iter().zip((address..).step_by(4)) {
                self.write_memory(address, word)?;
            }
            Ok(())
        }

        fn write_16(&mut self, _address: u64, _data: &[u16]) -> Result<(), ArmError> {
            unimplemented!()
        }

        fn write_8(&mut self, _address: u64, _data: &[u8]) -> Result<(), ArmError> {
            unimplemented!()
        }

        fn supports_8bit_transfers(&self) -> Result<bool, ArmError> {
            Ok(true)
        }

        fn flush(&mut self) -> Result<(), ArmError> {
            Ok(())
        }
    }

    impl ArmMemoryInterface for SleepingMspm0 {
        fn fully_qualified_address(&self) -> FullyQualifiedApAddress {
            ApSel::Ahb.into()
        }

        fn base_address(&mut self) -> Result<u64, ArmError> {
            unimplemented!()
        }

        fn get_arm_debug_interface(
            &mut self,
        ) -> Result<&mut dyn ArmDebugInterface, crate::probe::DebugProbeError> {
            Ok(self)
        }

        fn generic_status(&mut self) -> Result<CSW, ArmError> {
            unimplemented!()
        }
    }

    #[test]
    fn reset_runs_or_stops_the_image_after_a_blank_boot() {
        // (last boot saw MAIN blank, MAIN's reset vector, caller sets the catch, core ignores it)
        //     -> (bootloader exits, PC after the reset, core left stopped)
        for (blank_boot, reset_vector, caller_catches, ignores_catch, exits, pc, stopped) in [
            (true, 0x10d, true, false, 1, 0x10c, true),
            (true, 0x10d, false, false, 1, 0x10c, false),
            (false, 0x10d, true, false, 0, 0x10c, true),
            (true, 0xFFFF_FFFF, false, false, 0, BOOT_ROM_ENTRY, false),
            (true, 0x10d, false, true, 0, BOOT_ROM_ENTRY, false),
        ] {
            let sequence = MSPM0::create("MSPM0L1306".to_string());
            let mut part = SleepingMspm0 {
                blank_boot,
                reset_vector,
                demcr: if caller_catches { 1 } else { 0 },
                ignores_catch,
                ..SleepingMspm0::default()
            };

            sequence
                .reset_system(
                    &mut ArmCoreInterface::new(&mut part, &mut CommonCoreState::new(0)),
                    CoreType::Armv6m,
                    None,
                )
                .expect("reset_system should succeed");

            let case = format!(
                "blank boot {blank_boot}, reset vector {reset_vector:#x}, caller catches \
                 {caller_catches}, ignores catch {ignores_catch}"
            );
            assert_eq!(part.bootloader_exits, exits, "{case}: bootloader exits");
            assert_eq!(part.pc, pc, "{case}: PC after the reset");
            assert_eq!(part.halted, stopped, "{case}: core left stopped");
            assert_eq!(
                part.demcr & 1 != 0,
                caller_catches,
                "{case}: catch left set"
            );
        }
    }

    /// What `debug_device_unlock` finds.
    #[derive(Clone, Copy, Debug)]
    enum Found {
        Open,
        /// NONMAIN shuts debug access, and a factory reset opens it.
        Shut,
        /// NONMAIN shuts debug access, and puts the factory reset behind a password.
        ShutForGood,
        HeldInReset,
        Booting,
        LockedUp,
        /// Locked up, and the boot ROM refuses the mass erase.
        LockedUpRefused,
        WireError,
    }

    #[test]
    fn unlock_erases_only_a_part_that_needs_it() {
        const ERASE: Option<u32> = Some(DSSM_MASS_ERASE);
        const RESET: Option<u32> = Some(DSSM_FACTORY_RESET);

        // (part, found, erase permitted) -> (outcome, mailbox command, nRESET pulses)
        for (name, found, permitted, outcome, command, resets) in [
            ("MSPM0L1306", Found::Open, true, "Ok", None, 0),
            ("MSPM0L1306", Found::WireError, true, "wire", None, 0),
            ("MSPM0L1306", Found::Shut, false, "shut", None, 0),
            ("MSPM0L1306", Found::Booting, false, "reattach", None, 0),
            ("MSPM0L1306", Found::HeldInReset, true, "reattach", None, 1),
            ("MSPM0C1104", Found::Shut, true, "reattach", RESET, 2),
            ("MSPM0L1306", Found::ShutForGood, true, "failed", RESET, 2),
            ("MSPM0L1306", Found::LockedUp, false, "permission", None, 0),
            ("MSPM0C1104", Found::LockedUp, true, "Ok", None, 0),
            ("MSPM0L1306", Found::LockedUp, true, "reattach", ERASE, 1),
            (
                "MSPM0L1306",
                Found::LockedUpRefused,
                true,
                "failed",
                ERASE,
                1,
            ),
        ] {
            let sequence = MSPM0::create(name.to_string());
            let mut part = SleepingMspm0 {
                ap_returns: matches!(found, Found::Open | Found::HeldInReset | Found::Booting),
                locked_up: matches!(found, Found::LockedUp | Found::LockedUpRefused),
                wire_error: matches!(found, Found::WireError),
                reset_low: matches!(found, Found::HeldInReset),
                booting: if matches!(found, Found::Booting) {
                    3
                } else {
                    0
                },
                factory_reset_opens: matches!(found, Found::Shut),
                rom_refuses: matches!(found, Found::LockedUpRefused),
                dprec0: DPREC0_DEBUG_ENABLE,
                ..SleepingMspm0::default()
            };
            let permissions = if permitted {
                crate::Permissions::new().allow_erase_all()
            } else {
                crate::Permissions::new()
            };

            let result = sequence.debug_device_unlock(&mut part, &ApSel::Ahb.into(), &permissions);

            let case = format!("{name}, {found:?}, permitted {permitted}");
            let got = match &result {
                Ok(()) => "Ok",
                Err(ArmError::MissingPermissions(_)) => "permission",
                Err(ArmError::Dap(DapError::NoAcknowledge)) => "wire",
                Err(ArmError::ReAttachRequired) => "reattach",
                Err(ArmError::DebugSequence(ArmDebugSequenceError::SequenceSpecific(error)))
                    if matches!(
                        error.downcast_ref::<Mspm0Error>(),
                        Some(Mspm0Error::DebugAccessShut)
                    ) =>
                {
                    "shut"
                }
                Err(ArmError::DebugSequence(_)) => "failed",
                Err(error) => panic!("{case}: unexpected error {error:?}"),
            };
            assert_eq!(got, outcome, "{case}");
            let writes = command.map_or(vec![], |command| vec![(TXCTL, command), (TXDATA, 0)]);
            assert_eq!(part.sec_ap_writes, writes, "{case}: SEC-AP writes");
            assert_eq!(part.resets, resets, "{case}: nRESET pulses");
        }
    }
}
