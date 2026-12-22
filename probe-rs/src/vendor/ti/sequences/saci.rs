//! SACI (Secure API for CC devices) protocol support.
//!
//! Contains register definitions, command IDs, result codes, and transport
//! functions for communicating with the ROM SACI handler via the SEC-AP.
//! All transport functions are stateless free functions; callers supply the
//! DapAccess interface on every call.
use bitfield::bitfield;
use std::thread;
use std::time::{Duration, Instant};

use crate::architecture::arm::{ArmDebugInterface, DapAccess};
use crate::architecture::arm::{ArmError, FullyQualifiedApAddress};

// ---- Access port selection --------------------------------------------------

/// Access Port Select values for CC23xx/CC27xx devices.
#[derive(Debug, Clone, Copy)]
pub enum ApSel {
    /// Config-AP: read device type and status information.
    CfgAp = 1,
    /// Sec-AP: send and receive SACI commands.
    SecAp = 2,
}

impl From<ApSel> for FullyQualifiedApAddress {
    fn from(apsel: ApSel) -> Self {
        FullyQualifiedApAddress::v1_with_default_dp(apsel as u8)
    }
}

// ---- Register definitions ---------------------------------------------------

bitfield! {
    /// Device Status Register, part of CFG-AP.
    ///
    /// Reflects the current device and boot state.
    #[derive(Copy, Clone)]
    pub struct DeviceStatusRegister(pub u32);
    impl Debug;
    /// Indicates whether the AHB-AP is accessible.
    ///
    /// 0: device is in SACI mode, AHB-AP not accessible.
    /// 1: device is not in SACI mode, AHB-AP accessible.
    pub ahb_ap_available, _: 24;
    /// Boot status field.
    pub u8, boot_status, _: 15, 8;
}

// Address of the device status register within the CFG-AP.
const DEVICE_STATUS_ADDRESS: u64 = 0x0C;

/// Boot status value indicating the device is halted waiting for a debugger.
pub const BOOT_STATUS_APP_WAITLOOP_DBGPROBE: u8 = 0xC1;
/// Boot status value indicating the bootloader is halted waiting for a debugger.
pub const BOOT_STATUS_BLDR_WAITLOOP_DBGPROBE: u8 = 0x81;
/// Boot status value indicating the ROM is in SACI. Lower values are earlier boot steps.
pub const BOOT_STATUS_BOOT_ENTERED_SACI: u8 = 0x20;

impl DeviceStatusRegister {
    /// Whether the ROM has booted far enough that the status is meaningful.
    ///
    /// True once the AHB-AP is available or the ROM has reached SACI.
    pub fn has_reached_saci(&self) -> bool {
        self.ahb_ap_available() || self.boot_status() >= BOOT_STATUS_BOOT_ENTERED_SACI
    }

    /// Whether the ROM is halted in a wait loop for the debugger.
    pub fn in_wait_loop(&self) -> bool {
        matches!(
            self.boot_status(),
            BOOT_STATUS_BLDR_WAITLOOP_DBGPROBE | BOOT_STATUS_APP_WAITLOOP_DBGPROBE
        )
    }
}

bitfield! {
    /// TX_CTRL Register, part of SEC-AP.
    ///
    /// Controls transmission of SACI command words to the device.
    #[derive(Copy, Clone)]
    struct TxCtrlRegister(pub u32);
    impl Debug;
    /// TX data register is full. A word written now replaces the waiting word.
    ///
    /// 0: TXD ready for a new word.
    /// 1: TXD full.
    pub txd_full, _: 0;
    /// Command Start bit. Must be set before the first word of each new command.
    pub cmd_start, set_cmd_start: 1;
}

impl TxCtrlRegister {
    fn read(interface: &mut dyn DapAccess) -> Result<Self, ArmError> {
        let sec_ap: FullyQualifiedApAddress = ApSel::SecAp.into();
        let val = interface.read_raw_ap_register(&sec_ap, regs::TX_CTRL)?;
        Ok(Self(val))
    }

    fn write(&self, interface: &mut dyn DapAccess) -> Result<(), ArmError> {
        let sec_ap: FullyQualifiedApAddress = ApSel::SecAp.into();
        interface.write_raw_ap_register(&sec_ap, regs::TX_CTRL, self.0)
    }
}

bitfield! {
    /// RX_CTRL Register, part of SEC-AP.
    ///
    /// Indicates whether a response word is available from the device.
    #[derive(Copy, Clone)]
    struct RxCtrlRegister(pub u32);
    impl Debug;
    /// Response word is ready.
    ///
    /// 0: RXD empty.
    /// 1: RXD has a word ready to read.
    pub rxd_ready, _: 0;
    /// The ROM is still processing the command.
    pub cmd_working, _: 2;
}

impl RxCtrlRegister {
    fn read(interface: &mut dyn DapAccess) -> Result<Self, ArmError> {
        let sec_ap: FullyQualifiedApAddress = ApSel::SecAp.into();
        let val = interface.read_raw_ap_register(&sec_ap, regs::RX_CTRL)?;
        Ok(Self(val))
    }
}

// ---- Command IDs ------------------------------------------------------------

/// SACI command IDs for flash and debug operations.
///
/// Values verified against the CC23xx/CC27xx TRM and the OpenOCD reference
/// implementation (cc_lpf3_flash.h).
#[allow(dead_code)]
pub mod cmd {
    /// Magic key required as the second word of every flash command.
    pub const FLASH_KEY: u32 = 0xB7E3A08F;
    /// Exit SACI mode and halt at the first instruction.
    pub const DEBUG_EXIT_SACI_HALT: u32 = 0x07;
    /// Exit SACI mode and resume application execution.
    pub const BLDR_APP_EXIT_SACI_RUN: u32 = 0x15;
    /// Erase the entire chip (MAIN + CCFG + SCFG for CC27xx).
    pub const FLASH_ERASE_CHIP: u32 = 0x09;
    /// Program a single MAIN sector (non-pipelined, within one sector).
    pub const FLASH_PROG_MAIN_SECTOR: u32 = 0x0E;
    /// Program MAIN flash sectors using the pipelined protocol.
    pub const FLASH_PROG_MAIN_PIPELINED: u32 = 0x0F;
    /// Program the CCFG sector (always a full 512 words).
    pub const FLASH_PROG_CCFG_SECTOR: u32 = 0x0C;
    /// Verify MAIN flash sectors using CRC32.
    pub const FLASH_VERIFY_MAIN_SECTORS: u32 = 0x10;
    /// Verify the CCFG sector.
    pub const FLASH_VERIFY_CCFG_SECTOR: u32 = 0x11;
    /// Program the SCFG sector (CC27xx only).
    pub const FLASH_PROG_SCFG_SECTOR: u32 = 0x1A;
    /// Verify the SCFG sector (CC27xx only).
    pub const FLASH_VERIFY_SCFG_SECTOR: u32 = 0x1B;
    /// Erase the application's MAIN sectors, never the HSM firmware
    pub const FLASH_ERASE_MAIN_APP: u32 = 0x1C;
    /// No operation.
    pub const MISC_NO_OPERATION: u32 = 0x01;
    /// Provision or reprogram the HSM firmware (CC27xx only).
    pub const HSM_FW_PROVISION: u32 = 0x21;
    /// Read the HSM firmware's system information.
    pub const HSM_GET_SYS_INFO: u32 = 0x22;
}

// ---- SEC-AP register offsets ------------------------------------------------

/// SEC-AP register offsets used by the SACI transport layer.
#[allow(dead_code)]
pub mod regs {
    /// TX_DATA: write command/data words here.
    pub const TX_DATA: u64 = 0x00;
    /// TX_CTRL: control command transmission.
    pub const TX_CTRL: u64 = 0x04;
    /// RX_DATA: read response words from here.
    pub const RX_DATA: u64 = 0x08;
    /// RX_CTRL: check whether a response word is ready.
    pub const RX_CTRL: u64 = 0x0C;
    /// RSTCTL: writing RSTCTL_RESET resets the device.
    pub const RSTCTL: u64 = 0x18;
    /// Value that requests a system reset from the debug probe.
    pub const RSTCTL_RESET: u32 = 0x5C;
}

// ---- Result codes -----------------------------------------------------------

/// SACI command result codes.
///
/// Success is 0x00; all error codes occupy the 0x80-0xFF range.
/// Values verified against the CC23xx/CC27xx TRM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SaciResult {
    /// Command completed successfully.
    Success = 0x00,
    /// Unknown or unsupported command ID.
    InvalidCmdId = 0x80,
    /// Invalid address parameter.
    InvalidAddressParam = 0x81,
    /// Invalid size parameter.
    InvalidSizeParam = 0x82,
    /// Invalid or missing flash key (FLASH_KEY mismatch).
    InvalidKeyParam = 0x83,
    /// Flash FSM hardware error.
    FlashFsmError = 0x84,
    /// Too many parameter words (buffer overflow).
    ParamBufferOverflow = 0x85,
    /// Command not allowed in the current device state.
    NotAllowed = 0x86,
    /// CRC32 mismatch during verification.
    Crc32Mismatch = 0x87,
    /// Blank check failed (flash not erased).
    BlankCheckFailed = 0x89,
    /// The HSM failed to boot.
    HsmBootFailed = 0x8E,
    /// HSM firmware update failed: invalid header.
    HsmFwHeaderInvalid = 0x8F,
    /// HSM firmware update failed: invalid version (anti-rollback).
    HsmFwVersionInvalid = 0x90,
    /// HSM firmware update failed: signature verification or decryption.
    HsmFwCryptoFail = 0x91,
    /// Unrecognised result code.
    Unknown = 0xFF,
}

impl From<u8> for SaciResult {
    fn from(value: u8) -> Self {
        match value {
            0x00 => SaciResult::Success,
            0x80 => SaciResult::InvalidCmdId,
            0x81 => SaciResult::InvalidAddressParam,
            0x82 => SaciResult::InvalidSizeParam,
            0x83 => SaciResult::InvalidKeyParam,
            0x84 => SaciResult::FlashFsmError,
            0x85 => SaciResult::ParamBufferOverflow,
            0x86 => SaciResult::NotAllowed,
            0x87 => SaciResult::Crc32Mismatch,
            0x89 => SaciResult::BlankCheckFailed,
            0x8E => SaciResult::HsmBootFailed,
            0x8F => SaciResult::HsmFwHeaderInvalid,
            0x90 => SaciResult::HsmFwVersionInvalid,
            0x91 => SaciResult::HsmFwCryptoFail,
            _ => SaciResult::Unknown,
        }
    }
}

// ---- Transport functions ----------------------------------------------------

/// Poll TX_CTRL until the TX buffer is ready or the timeout elapses.
pub fn poll_tx_ctrl(interface: &mut dyn DapAccess, timeout: Duration) -> Result<(), ArmError> {
    let start = Instant::now();
    loop {
        if !TxCtrlRegister::read(interface)?.txd_full() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            return Err(ArmError::Timeout);
        }
    }
}

/// Poll RX_CTRL until a response word is available or the timeout elapses.
pub fn poll_rx_ctrl(interface: &mut dyn DapAccess, timeout: Duration) -> Result<(), ArmError> {
    let start = Instant::now();
    loop {
        if RxCtrlRegister::read(interface)?.rxd_ready() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            return Err(ArmError::Timeout);
        }
        thread::sleep(Duration::from_micros(5));
    }
}

/// Poll RX_CTRL until the ROM is done with the words it has received, or the timeout elapses.
fn poll_cmd_working(interface: &mut dyn DapAccess, timeout: Duration) -> Result<(), ArmError> {
    let start = Instant::now();
    loop {
        if !RxCtrlRegister::read(interface)?.cmd_working() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            return Err(ArmError::Timeout);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Send a single-word SACI command (e.g. DEBUG_EXIT_SACI_HALT).
pub fn send_command(interface: &mut dyn DapAccess, command: u32) -> Result<(), ArmError> {
    let sec_ap: FullyQualifiedApAddress = ApSel::SecAp.into();

    poll_tx_ctrl(interface, Duration::from_millis(100))?;

    let mut tx_ctrl = TxCtrlRegister(0);
    tx_ctrl.set_cmd_start(true);
    tx_ctrl.write(interface)?;

    interface.write_raw_ap_register(&sec_ap, regs::TX_DATA, command)?;

    poll_tx_ctrl(interface, Duration::from_millis(100))?;

    Ok(())
}

/// Send a multi-word SACI command sequence.
///
/// Follows the host protocol in the TRM:
///   1. Poll TXD_FULL clear.
///   2. Set CMD_START in TX_CTRL, write words\[0\].
///   3. Poll TXD_FULL clear, clear CMD_START.
///   4. Write words\[1\], and poll TXD_FULL clear.
///   5. Write the other words in one block, without a poll between them.
///   6. Final poll to confirm the last word was consumed.
pub fn send_words(
    interface: &mut dyn DapAccess,
    words: &[u32],
    timeout: Duration,
) -> Result<(), ArmError> {
    let sec_ap: FullyQualifiedApAddress = ApSel::SecAp.into();

    if words.is_empty() {
        return Ok(());
    }

    // Poll until the TX buffer is ready for a new command.
    poll_tx_ctrl(interface, timeout)?;

    // Set CMD_START to open a new command frame, then send the first word.
    let mut tx_ctrl = TxCtrlRegister(0);
    tx_ctrl.set_cmd_start(true);
    tx_ctrl.write(interface)?;
    interface.write_raw_ap_register(&sec_ap, regs::TX_DATA, words[0])?;

    if words.len() > 1 {
        // Wait for the first word to be consumed, then clear CMD_START before
        // sending continuation words.
        poll_tx_ctrl(interface, timeout)?;
        interface.write_raw_ap_register(&sec_ap, regs::TX_CTRL, 0)?;
    }

    send_more_words(interface, &words[1..], timeout)
}

/// Send more words of the current SACI command, after [`send_words`] started it.
///
/// Writes the first word, polls TXD_FULL clear, then writes the other words in one block, without
/// a poll between them. The caller must have seen TXD_FULL clear: only the host sets it.
pub fn send_more_words(
    interface: &mut dyn DapAccess,
    words: &[u32],
    timeout: Duration,
) -> Result<(), ArmError> {
    let sec_ap: FullyQualifiedApAddress = ApSel::SecAp.into();

    if let Some((&first, rest)) = words.split_first() {
        interface.write_raw_ap_register(&sec_ap, regs::TX_DATA, first)?;

        if !rest.is_empty() {
            // The ROM reads each later word before the next one arrives, so the TRM needs no poll
            // between them. A word written while TXD is full replaces the waiting word. The ROM
            // then gets too few words and does not respond.
            poll_tx_ctrl(interface, timeout)?;
            interface.write_raw_ap_register_repeated(&sec_ap, regs::TX_DATA, rest)?;
        }
    }

    // Final poll to confirm the last word has been consumed.
    poll_tx_ctrl(interface, timeout)
}

/// Read one response word from the device.
pub fn read_response(interface: &mut dyn DapAccess, timeout: Duration) -> Result<u32, ArmError> {
    let sec_ap: FullyQualifiedApAddress = ApSel::SecAp.into();
    poll_rx_ctrl(interface, timeout)?;
    let response = interface.read_raw_ap_register(&sec_ap, regs::RX_DATA)?;
    Ok(response)
}

/// Decode a SACI response word and return an error if the result code is not Success.
pub fn check_result(response: u32, context: &str) -> Result<(), ArmError> {
    let result = SaciResult::from(((response >> 16) & 0xFF) as u8);

    if result != SaciResult::Success {
        tracing::error!(
            "SACI {} failed: {:?} (raw response: 0x{:08X})",
            context,
            result,
            response
        );

        return Err(ArmError::Other(format!(
            "SACI {} failed: {:?}",
            context, result
        )));
    }

    Ok(())
}

/// Read the Device Status Register from the CFG-AP.
pub fn read_device_status(interface: &mut dyn DapAccess) -> Result<DeviceStatusRegister, ArmError> {
    let cfg_ap: FullyQualifiedApAddress = ApSel::CfgAp.into();
    let val = interface.read_raw_ap_register(&cfg_ap, DEVICE_STATUS_ADDRESS)?;
    Ok(DeviceStatusRegister(val))
}

/// Reset the device from the SEC-AP.
///
/// The reset takes the debug port down before the write is acknowledged, so
/// the result is ignored. It is sent as a batch so it is never retried.
pub fn reset_device(interface: &mut dyn DapAccess) {
    let sec_ap: FullyQualifiedApAddress = ApSel::SecAp.into();
    let reset = [(regs::RSTCTL, Some(regs::RSTCTL_RESET))];
    let _ = interface.access_raw_ap_registers(&sec_ap, &reset, &mut []);
    let _ = interface.flush();
}

/// Poll the Device Status Register until the device reaches a wanted state.
///
/// The ROM changes state on its own schedule after a reset or a SACI command,
/// so the status is read repeatedly (about once per millisecond) instead of
/// sleeping a fixed time and reading once.
///
/// `is_wanted_state` is called with each status read and returns true once the
/// device is in the state the caller is waiting for, for example
/// `|status| status.ahb_ap_available()`.
///
/// Returns the status that satisfied `is_wanted_state`. Returns
/// `ArmError::Timeout` if the state is not reached within `timeout`, and any
/// error from reading the register immediately.
pub fn wait_for_device_status(
    interface: &mut dyn DapAccess,
    timeout: Duration,
    is_wanted_state: impl Fn(&DeviceStatusRegister) -> bool,
) -> Result<DeviceStatusRegister, ArmError> {
    let start = Instant::now();
    loop {
        let status = read_device_status(interface)?;
        if is_wanted_state(&status) {
            return Ok(status);
        }
        if start.elapsed() >= timeout {
            tracing::debug!(
                "CC23xx/CC27xx: timeout waiting for wanted device status. Current device status {:#010x}",
                status.0
            );
            return Err(ArmError::Timeout);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

// ---- Flash commands ---------------------------------------------------------

/// FLASH_ERASE_CHIP, FLASH_ERASE_MAIN_APP: keep the sectors that the CCFG retains.
const RETAIN_SECTORS: u32 = 1 << 0;
/// FLASH_VERIFY_CCFG_SECTOR: skip the CRC check of the user record.
const SKIP_USER_RECORD: u32 = 1 << 1;
/// FLASH_VERIFY_CCFG_SECTOR: check that the sector is blank.
const BLANK_CHECK: u32 = 1 << 15;

/// The answer to a SACI erase command.
#[derive(Debug)]
pub struct Erased {
    /// The result code.
    pub result: SaciResult,
    /// The chipEraseRetain masks of the sectors that the erase kept.
    pub retained: Vec<u32>,
}

/// Sends a SACI erase command and returns its result.
pub fn erase_command(
    interface: &mut dyn DapAccess,
    command: u32,
    parameters: u32,
) -> Result<Erased, ArmError> {
    let words = [make_header(command, parameters), cmd::FLASH_KEY];
    send_words(interface, &words, Duration::from_millis(200))?;

    // An erase answers within about 35 ms, or never: see `erase_chip`.
    let response = read_response(interface, Duration::from_millis(500))?;
    // The retained sector masks follow.
    let mut retained = Vec::new();
    for _ in 0..response >> 24 {
        let mask = read_response(interface, Duration::from_millis(100))?;
        tracing::debug!("CC23xx/CC27xx: retained sectors {mask:#010x}");
        retained.push(mask);
    }
    Ok(Erased {
        result: SaciResult::from(((response >> 16) & 0xFF) as u8),
        retained,
    })
}

/// Erases the chip as the SACI download path does, keeping the sectors that the CCFG retains
/// when possible.
pub fn erase_chip(interface: &mut dyn ArmDebugInterface) -> Result<Erased, ArmError> {
    // Retaining sectors needs a valid CCFG. With an invalid one, the ROM doesn't refuse the
    // option: it erases the sectors too.
    if ccfg_is_valid(interface)? {
        tracing::info!(
            "CC23xx/CC27xx: erasing the chip, keeping the sectors that the CCFG retains"
        );
        match erase_command(interface, cmd::FLASH_ERASE_CHIP, RETAIN_SECTORS) {
            // The CC23x0 ROM never answers when CCFG chipEraseRetain.mainSectors32_255 has a bit
            // clear that the flash does not have (31:28 on CC23x0R5, 31:12 on CC23x0R2). It finds
            // this before it erases anything.
            Err(ArmError::Timeout) => {
                tracing::warn!(
                    "CC23xx/CC27xx: no answer to the chip erase with retain (on CC23x0, CCFG \
                     chipEraseRetain.mainSectors32_255 has reserved bits clear), erasing the \
                     application sectors"
                );
                reset_device(interface);
                interface.reinitialize()?;
                erase_main_app(interface)
            }
            result => result,
        }
    } else if ccfg_is_blank(interface)? {
        tracing::info!("CC23xx/CC27xx: no CCFG, erasing the application sectors");
        erase_main_app(interface)
    } else {
        tracing::warn!("CC23xx/CC27xx: invalid CCFG, erasing the retained sectors too");
        erase_command(interface, cmd::FLASH_ERASE_CHIP, 0)
    }
}

/// Erases the application sectors, which never erases the HSM firmware. Parts without an HSM don't
/// have the command: erases the chip there.
fn erase_main_app(interface: &mut dyn DapAccess) -> Result<Erased, ArmError> {
    match erase_command(interface, cmd::FLASH_ERASE_MAIN_APP, 0)? {
        Erased {
            result: SaciResult::InvalidCmdId,
            ..
        } => {
            tracing::info!("CC23xx/CC27xx: no FLASH_ERASE_MAIN_APP, erasing the chip");
            erase_command(interface, cmd::FLASH_ERASE_CHIP, 0)
        }
        erased => Ok(erased),
    }
}

/// The result of a FLASH_VERIFY_CCFG_SECTOR check with `parameters`.
fn verify_ccfg(interface: &mut dyn DapAccess, parameters: u32) -> Result<SaciResult, ArmError> {
    let header = make_header(cmd::FLASH_VERIFY_CCFG_SECTOR, parameters);
    send_words(interface, &[header, 0, 0, 0, 0], Duration::from_millis(200))?;
    let response = read_response(interface, Duration::from_secs(5))?;
    Ok(SaciResult::from(((response >> 16) & 0xFF) as u8))
}

/// Whether the CCFG sector is blank.
fn ccfg_is_blank(interface: &mut dyn DapAccess) -> Result<bool, ArmError> {
    Ok(verify_ccfg(interface, BLANK_CHECK)? == SaciResult::Success)
}

/// Whether the CCFG is valid: its embedded CRCs match, apart from the user record's.
///
/// NOT_ALLOWED means that the FCFG, the SCFG or a valid CCFG forbids flash verify, so the check
/// can't tell. That counts as valid: with an invalid CCFG, the ROM ignores the retain option.
fn ccfg_is_valid(interface: &mut dyn DapAccess) -> Result<bool, ArmError> {
    Ok(matches!(
        verify_ccfg(interface, SKIP_USER_RECORD)?,
        SaciResult::Success | SaciResult::NotAllowed
    ))
}

/// Provisions the HSM firmware with HSM_FW_PROVISION: the command word and the image size in
/// words, then the image once the ROM has processed them. It must run before the HSM boots, so as
/// the first command of the SACI session.
pub fn provision_hsm(interface: &mut dyn DapAccess, image: &[u8]) -> Result<(), ArmError> {
    tracing::info!(
        "CC23xx/CC27xx: provisioning {} bytes of HSM firmware",
        image.len()
    );
    let header = [cmd::HSM_FW_PROVISION, (image.len() / 4) as u32];
    send_words(interface, &header, Duration::from_millis(500))?;
    poll_cmd_working(interface, Duration::from_secs(10))?;
    send_more_words(
        interface,
        &pack_words(image, 0xFF),
        Duration::from_millis(500),
    )?;
    let response = read_response(interface, Duration::from_secs(30))?;
    check_result(response, "HSM_FW_PROVISION")
}

/// Whether the HSM firmware runs, from HSM_GET_SYS_INFO.
pub fn hsm_runs(interface: &mut dyn DapAccess) -> Result<bool, ArmError> {
    send_words(
        interface,
        &[cmd::HSM_GET_SYS_INFO],
        Duration::from_millis(200),
    )?;
    let response = read_response(interface, Duration::from_secs(5))?;
    let mut info = Vec::new();
    for _ in 0..response >> 24 {
        info.push(read_response(interface, Duration::from_millis(100))?);
    }
    match SaciResult::from(((response >> 16) & 0xFF) as u8) {
        SaciResult::Success => {
            tracing::info!("CC23xx/CC27xx: HSM system information {info:08x?}");
            Ok(true)
        }
        SaciResult::HsmBootFailed => Ok(false),
        result => Err(ArmError::Other(format!(
            "SACI HSM_GET_SYS_INFO failed: {result:?}"
        ))),
    }
}

// ---- Utility functions ------------------------------------------------------

/// Build the first parameter word (header) for a SACI command.
///
/// Layout per ROM source: bits\[7:0\] = cmd_id, bits\[15:8\] = resp_seq_num (0),
/// bits\[31:16\] = cmd_specific.
pub fn make_header(cmd_id: u32, cmd_specific: u32) -> u32 {
    (cmd_specific << 16) | cmd_id
}

/// Pack a byte slice into little-endian u32 words, padding the final word with pad.
pub fn pack_words(data: &[u8], pad: u8) -> Vec<u32> {
    data.chunks(4)
        .map(|chunk| {
            let mut word = 0u32;
            for (i, &byte) in chunk.iter().enumerate() {
                word |= (byte as u32) << (i * 8);
            }
            for i in chunk.len()..4 {
                word |= (pad as u32) << (i * 8);
            }
            word
        })
        .collect()
}

/// Calculate CRC32 using the ISO-HDLC (CRC-32) polynomial.
///
/// Parameters from TI documentation:
///   CRC32_INIT  = 0xFFFFFFFF
///   CRC32_POLY  = 0x04C11DB7
///   CRC32_RPOLY = 0xEDB88320 (reflected)
///   CRC32_FINAL = 0xFFFFFFFF (XOR output)
pub fn crc32_iso_hdlc(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;

    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }

    crc ^ 0xFFFF_FFFF
}
