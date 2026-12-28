//! FTDI-based debug probes.
use crate::{
    architecture::{
        arm::{
            ArmCommunicationInterface, ArmDebugInterface, ArmError, sequences::ArmDebugSequence,
        },
        riscv::{
            communication_interface::{RiscvError, RiscvInterfaceBuilder},
            dtm::jtag_dtm::JtagDtmBuilder,
        },
        xtensa::communication_interface::{
            XtensaCommunicationInterface, XtensaDebugInterfaceState, XtensaError,
        },
    },
    probe::{
        BitbangSwd, DebugProbe, DebugProbeError, DebugProbeInfo, DebugProbeSelector,
        IoSequenceItem, JtagChain, JtagChainAccess, JtagChainState, JtagOp, JtagProbe, Pins,
        ProbeCreationError, ProbeFactory, ProbeTransport, ResetLine, SwdProbe, SwdSettings,
        UsbProbeInfo, UsbSelector, WireProtocol,
        jtag::{Step, TapState, distribute_captures, walk_batch},
        list::{ProbeListItem, usb_probe_accessibility},
        queue::{BatchExecutionError, Results},
        swd::output_levels,
        target_serial::{HostSerialPort, SerialSettings, TargetSerial},
        usb_util::UsbSerialFilter,
    },
};
use bitvec::prelude::*;
use nusb::DeviceInfo;
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    sync::Arc,
    time::{Duration, Instant},
};

mod command_compacter;
mod ftdaye;
mod swd;

use crate::probe::Batch;

use command_compacter::Command;
use ftdaye::{ChipType, error::FtdiError};
use swd::{PinState, SwdPins, align_response};

pub use swd::{FtdiPin, FtdiSwdConfig, PinLevel, SwdNotConfigured, SwdioWiring};

/// Markers Digilent stores in the EEPROM user data area of JTAG-HS2 adapters.
const DIGILENT_HS2_EEPROM_MARKER: &[u8] = b"JtagHS2";

/// FTDI's EEPROM layout for FT232H starts the string descriptor area at 0xA0; the fixed
/// configuration header occupies 0x00..0x20.
const FT232H_EEPROM_USER_DATA_START: usize = 0x20;
const FT232H_EEPROM_STRING_START: usize = 0xA0;

/// Returns whether the EEPROM user data identifies a Digilent JTAG-HS2.
fn eeprom_indicates_digilent_hs2(eeprom: &[u8]) -> bool {
    let Some(user_eeprom) = eeprom.get(FT232H_EEPROM_USER_DATA_START..FT232H_EEPROM_STRING_START)
    else {
        return false;
    };

    user_eeprom
        .windows(DIGILENT_HS2_EEPROM_MARKER.len())
        .any(|window| window.eq_ignore_ascii_case(DIGILENT_HS2_EEPROM_MARKER))
}

fn is_digilent_hs2(device: &ftdaye::Device) -> bool {
    match device.read_eeprom() {
        Ok(eeprom) => eeprom_indicates_digilent_hs2(&eeprom),
        Err(error) => {
            tracing::warn!("Failed to read the FTDI EEPROM, assuming a Digilent HS3: {error}");
            false
        }
    }
}

/// Returns the pin states for JTAG.
fn jtag_pin_layout(device: &ftdaye::Device) -> PinState {
    const DIGILENT_HS1: (u16, u16) = (0x0088, 0x008b);
    const DIGILENT_HS2: (u16, u16) = (0x00e8, 0x60eb);
    const DIGILENT_HS3: (u16, u16) = (0x2088, 0x308b);

    let (level, direction) = match (
        device.vendor_id(),
        device.product_id(),
        device.product_string().unwrap_or(""),
    ) {
        // The HS3 and some HS2 share these IDs. Only the EEPROM tells them apart.
        (0x0403, 0x6014, "Digilent USB Device") => {
            if is_digilent_hs2(device) {
                DIGILENT_HS2
            } else {
                DIGILENT_HS3
            }
        }
        (0x0403, 0x6014, "Digilent Adept USB Device") => DIGILENT_HS2,
        (0x0403, 0x6010, "Digilent Adept USB Device") => DIGILENT_HS1,
        // Built-in Digilent HS1 (on-board)
        (0x0403, 0x6010, "Digilent USB Device") => DIGILENT_HS1,
        // TinCanTools Flyswatter2
        (0x0403, 0x6010, "Flyswatter2") => (0x0538, 0x057b),
        // Other devices:
        // TMS starts high
        // TMS, TDI and TCK are outputs
        _ => (0x0008, 0x000b),
    };
    PinState { level, direction }
}

#[derive(Debug)]
struct JtagAdapter {
    device: ftdaye::Device,
    speed_khz: u32,

    commands: Vec<u8>,

    /// For each command that captures bits, stores how many bits are captured.
    in_bit_counts: Vec<usize>,
    in_bits: BitVec,
    ftdi: FtdiProperties,

    /// The pin states for JTAG.
    jtag_pins: PinState,
}

impl JtagAdapter {
    /// Map a USB interface number from `--probe VID:PID-INTERFACE` to an FTDI channel.
    ///
    /// Multi-channel FTDI chips (FT2232H, FT4232H) expose each channel as a
    /// separate USB interface. The mapping is: 0 = Channel A, 1 = Channel B,
    /// 2 = Channel C, 3 = Channel D. Defaults to Channel A when no interface
    /// is specified.
    fn map_interface(usb_interface: Option<u8>) -> ftdaye::Interface {
        match usb_interface {
            Some(0) | None => ftdaye::Interface::A,
            Some(1) => ftdaye::Interface::B,
            Some(2) => ftdaye::Interface::C,
            Some(3) => ftdaye::Interface::D,
            Some(n) => {
                tracing::warn!(
                    "FTDI interface number {n} is out of range (0..=3), defaulting to Channel A"
                );
                ftdaye::Interface::A
            }
        }
    }

    fn open(
        ftdi: FtdiDevice,
        usb_device: DeviceInfo,
        usb_interface: Option<u8>,
    ) -> Result<Self, DebugProbeError> {
        let interface = Self::map_interface(usb_interface);
        let device = ftdaye::Builder::new()
            .with_interface(interface)
            .with_read_timeout(Duration::from_secs(5))
            .with_write_timeout(Duration::from_secs(5))
            .usb_open(usb_device)?;

        let ftdi = FtdiProperties::try_from((ftdi, device.chip_type()))?;
        let jtag_pins = jtag_pin_layout(&device);

        Ok(Self {
            device,
            speed_khz: 1000,
            commands: vec![],
            in_bit_counts: vec![],
            in_bits: BitVec::new(),
            ftdi,
            jtag_pins,
        })
    }

    /// Starts the MPSSE for `protocol`. This releases all pins for a moment.
    fn start_mpsse(&mut self, protocol: WireProtocol, pins: PinState) -> Result<(), FtdiError> {
        self.device.set_latency_timer(1)?;
        self.device.set_bitmode(0, ftdaye::BitMode::Reset)?;
        self.discard_replies();

        self.device.usb_reset()?;
        // The clock and data outputs: TCK, TDI and TMS, or SWCLK and SWDIO.
        let outputs = if protocol.is_jtag() { 0x0b } else { 0x03 };
        self.device.set_bitmode(outputs, ftdaye::BitMode::Mpsse)?;
        self.device.set_latency_timer(1)?;
        self.device.usb_purge_buffers()?;

        let mut junk = vec![];
        let _ = self.device.read_to_end(&mut junk);

        self.configure_mpsse(pins)
    }

    /// Sets the pins and the clock of the running MPSSE.
    fn configure_mpsse(&mut self, pins: PinState) -> Result<(), FtdiError> {
        self.device.set_pins(pins.level, pins.direction)?;

        self.apply_clock_speed(self.speed_khz)?;

        self.device.disable_loopback()?;

        Ok(())
    }

    /// Reads the replies that a previous session left in the chip.
    ///
    /// The MPSSE must be off. Otherwise the chip continues with the commands that it still holds.
    fn discard_replies(&mut self) {
        // A purge does not remove these replies. The chip sends them with gaps, so an empty read is
        // not the end. At a TCK of 1 kHz, a wait of 3 ms is too short.
        const QUIET_TIME: Duration = Duration::from_millis(20);
        // With the MPSSE off, the chip is a UART, so noise on its RX pin can look like replies.
        const TIMEOUT: Duration = Duration::from_millis(200);

        // A read returns only when the slice is full or a packet is empty. A small slice keeps the
        // time between two checks of the timeout short.
        let mut replies = [0; 64];
        let start = Instant::now();
        let mut last_reply = start;
        while last_reply.elapsed() < QUIET_TIME && start.elapsed() < TIMEOUT {
            match self.device.read(&mut replies) {
                Ok(0) => {}
                Ok(_) => last_reply = Instant::now(),
                Err(_) => return,
            }
        }
    }

    fn speed_khz(&self) -> u32 {
        self.speed_khz
    }

    fn set_speed_khz(&mut self, speed_khz: u32) -> u32 {
        self.speed_khz = speed_khz;
        self.speed_khz
    }

    fn apply_clock_speed(&mut self, speed_khz: u32) -> Result<u32, FtdiError> {
        // Disable divide-by-5 mode if available
        if self.ftdi.has_divide_by_5 {
            self.device.disable_divide_by_5()?;
        } else {
            // Force enable divide-by-5 mode if not available or unknown
            self.device.enable_divide_by_5()?;
        }

        // If `speed_khz` is not a divisor of the maximum supported speed, we need to round up
        let is_exact = self.ftdi.max_clock.is_multiple_of(speed_khz);

        // If `speed_khz` is 0, use the maximum supported speed
        let divisor =
            (self.ftdi.max_clock.checked_div(speed_khz).unwrap_or(1) - is_exact as u32).min(0xFFFF);

        let actual_speed = self.ftdi.max_clock / (divisor + 1);

        tracing::info!(
            "Setting speed to {} kHz (divisor: {}, actual speed: {} kHz)",
            speed_khz,
            divisor,
            actual_speed
        );

        self.device.configure_clock_divider(divisor as u16)?;

        self.speed_khz = actual_speed;
        Ok(actual_speed)
    }

    fn read_response(&mut self) -> Result<(), DebugProbeError> {
        if self.in_bit_counts.is_empty() {
            return Ok(());
        }

        let mut t0 = Instant::now();
        let timeout = Duration::from_millis(100);

        let expected_bits = std::mem::take(&mut self.in_bit_counts);
        let reply_slots = expected_bits.len();

        // Read the exact number of bytes that the commands make. A read of more bytes gets only a
        // status message from the device, and the device sends a status message only one time in
        // each period of the latency timer. Such a read is therefore very slow.
        let mut reply = vec![0; reply_slots];
        let mut received = 0;
        while received < reply_slots {
            let read = self
                .device
                .read(&mut reply[received..])
                .map_err(FtdiError::from)?;

            received += read;

            if read > 0 {
                t0 = Instant::now();
            }

            if t0.elapsed() > timeout {
                tracing::warn!("Read {} bytes, expected {}", received, reply_slots);
                return Err(DebugProbeError::Timeout);
            }
        }

        for (byte, count) in reply.into_iter().zip(expected_bits) {
            let bits = byte >> (8 - count);
            self.in_bits
                .extend_from_bitslice(&bits.view_bits::<Lsb0>()[..count]);
        }

        Ok(())
    }

    fn flush(&mut self) -> Result<(), DebugProbeError> {
        self.send_buffer()?;
        self.read_response()?;

        Ok(())
    }

    fn append_command(&mut self, command: Command) -> Result<(), DebugProbeError> {
        tracing::trace!("Appending {:?}", command);
        // 1 byte is reserved for the send immediate command
        if self.commands.len() + command.len() + 1 >= self.ftdi.buffer_size {
            self.send_buffer()?;
            self.read_response()?;
        }

        command.add_captured_bits(&mut self.in_bit_counts);
        command.encode(&mut self.commands);

        Ok(())
    }

    fn append_commands(&mut self, commands: &[Command]) -> Result<(), DebugProbeError> {
        // The chip stops when its reply buffer is full, and the host reads the replies only after
        // the write. A write that captures data must therefore fit in the buffer of the chip.
        // `append_command` adds the send immediate command and keeps one byte free.
        let max_len = self.ftdi.buffer_size - 2;
        for command in commands {
            for part in command.clone().split(max_len) {
                self.append_command(part)?;
            }
        }
        Ok(())
    }

    fn send_buffer(&mut self) -> Result<(), DebugProbeError> {
        if self.commands.is_empty() {
            return Ok(());
        }

        // Send Immediate: This will make the FTDI chip flush its buffer back to the PC.
        // See https://www.ftdichip.com/Support/Documents/AppNotes/AN_108_Command_Processor_for_MPSSE_and_MCU_Host_Bus_Emulation_Modes.pdf
        // section 5.1
        self.commands.push(0x87);

        tracing::trace!("Sending buffer: {:X?}", self.commands);

        self.device
            .write_all(&self.commands)
            .map_err(FtdiError::from)?;

        self.commands.clear();

        Ok(())
    }

    fn read_captured_bits(&mut self) -> Result<BitVec, DebugProbeError> {
        self.flush()?;

        Ok(std::mem::take(&mut self.in_bits))
    }

    /// Runs `commands` and returns the bits that they capture.
    fn run_commands(&mut self, commands: &[Command]) -> Result<BitVec, DebugProbeError> {
        let result = self
            .append_commands(commands)
            .and_then(|()| self.read_captured_bits());
        if result.is_err() {
            // The next call must not send or return a part of this one.
            self.commands.clear();
            self.in_bit_counts.clear();
            self.in_bits.clear();
        }
        result
    }

    fn run_jtag_batch(
        &mut self,
        start: TapState,
        batch: &Batch<JtagOp, DebugProbeError>,
    ) -> Result<(TapState, Results), BatchExecutionError<DebugProbeError>> {
        let (state, commands) = collect_ftdi_commands(start, batch)?;
        let captured = self
            .run_commands(&commands)
            .map_err(|error| BatchExecutionError::new_from_debug_probe(error, Results::new()))?;

        let ops: Vec<_> = batch.iter().collect();
        let results = distribute_captures(ops, &captured, Results::new())?;

        Ok((state, results))
    }
}

fn collect_ftdi_commands(
    start: TapState,
    batch: &Batch<JtagOp, DebugProbeError>,
) -> Result<(TapState, Vec<Command>), BatchExecutionError<DebugProbeError>> {
    let mut state = start;
    let mut commands = Vec::new();
    walk_batch(&mut state, batch, |step| {
        commands.extend(match step {
            Step::Tms { path, tdi } => Command::encode_tms_path(path, tdi),
            Step::Shift {
                data,
                exit,
                capture,
            } => Command::encode_tdi_exchange(data, exit, capture),
            Step::Clock { count, tms: true } => {
                Command::encode_tms_path(&vec![true; count as usize], false)
            }
            Step::Clock { count, tms: false } => Command::encode_clock_tck(count),
        });
        Ok(())
    })
    .map_err(|error| BatchExecutionError::new_from_debug_probe(error, Results::new()))?;

    Ok((state, commands))
}

/// A factory for creating [`FtdiProbe`] instances.
#[derive(Debug)]
pub struct FtdiProbeFactory;

impl std::fmt::Display for FtdiProbeFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FTDI")
    }
}

impl ProbeFactory for FtdiProbeFactory {
    fn open(&self, selector: &DebugProbeSelector) -> Result<Box<dyn DebugProbe>, DebugProbeError> {
        // Probes of this driver are selected by VID:PID; other selectors are for other drivers.
        let DebugProbeSelector::Usb(selector) = selector else {
            return Err(DebugProbeError::ProbeCouldNotBeCreated(
                ProbeCreationError::NotFound,
            ));
        };
        // Only open FTDI-compatible probes
        let Some(ftdi) = FTDI_COMPAT_DEVICES
            .iter()
            .find(|ftdi| ftdi.id == (selector.vendor_id, selector.product_id))
            .copied()
        else {
            return Err(DebugProbeError::ProbeCouldNotBeCreated(
                ProbeCreationError::NotFound,
            ));
        };

        let devices = crate::probe::usb_util::list_usb_devices()
            .map_err(|e| DebugProbeError::from(FtdiError::Usb(e.into())))?;

        let mut probes = devices
            .filter(|usb_info| selector.matches(usb_info))
            .collect::<Vec<_>>();

        if probes.is_empty() {
            return Err(DebugProbeError::ProbeCouldNotBeCreated(
                ProbeCreationError::NotFound,
            ));
        } else if probes.len() > 1 {
            tracing::warn!("More than one matching FTDI probe was found. Opening the first one.");
        }

        let probe = FtdiProbe {
            adapter: JtagAdapter::open(ftdi, probes.pop().unwrap(), selector.interface)?,
            protocol: WireProtocol::Jtag,
            jtag_state: JtagChainState::default(),
            swd_settings: SwdSettings::default(),
            config: FtdiConfig::default(),
            reset_line: ResetLine::default(),
            reset_pin_asserted: false,
        };
        tracing::debug!("opened probe: {:?}", probe);
        Ok(Box::new(probe))
    }

    fn list_probes(&self) -> Vec<ProbeListItem> {
        list_ftdi_devices()
    }

    fn list_probes_filtered(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
        match selector {
            Some(selector) => select_channel(self.list_probes(), selector),
            None => self.list_probes(),
        }
    }
}

/// Returns the `probes` that `selector` selects, with the interface of the selector.
///
/// The probes have one entry for each USB device, without an interface. The interface selects the
/// channel (A/B/C/D) when the probe opens.
fn select_channel(
    mut probes: Vec<ProbeListItem>,
    selector: &DebugProbeSelector,
) -> Vec<ProbeListItem> {
    let DebugProbeSelector::Usb(selector) = selector else {
        return vec![];
    };
    let any_channel = UsbSelector {
        interface: None,
        ..selector.clone()
    };
    probes.retain(|probe| any_channel.matches_probe(&probe.info));
    for probe in &mut probes {
        if let ProbeTransport::Usb(usb) = &mut probe.info.transport {
            usb.interface = selector.interface;
        }
    }
    probes
}

/// Driver settings of an FTDI probe.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FtdiConfig {
    /// The channel wired to the UART of the target, for example `b` on ESP32 boards with an
    /// FT2232H. The driver gives it as the serial port to the target.
    pub uart: Option<FtdiChannel>,
    /// The reset circuit on the DTR and RTS lines of the UART channel. The driver resets the
    /// target with it.
    pub uart_reset: Option<UartReset>,
    /// The pin that connects to nRESET of the target. It cannot be used together with `uart_reset`.
    pub reset: Option<FtdiResetPin>,
    /// The SWD wiring of the adapter. The driver supports SWD only if this is set.
    pub swd: Option<FtdiSwdConfig>,
}

impl FtdiConfig {
    /// Checks the settings against `available`, the mask of the pins that the chip has.
    fn check(&self, available: u16) -> Result<(), String> {
        if self.uart_reset.is_some() && self.uart.is_none() {
            return Err("`uart_reset` needs the `uart` channel".to_string());
        }
        if let Some(swd) = &self.swd {
            swd.check(available)?;
        }
        let Some(FtdiResetPin { pin, .. }) = self.reset else {
            return Ok(());
        };
        if self.uart_reset.is_some() {
            return Err("Set only one of `reset` and `uart_reset`".to_string());
        }
        if pin.mask() & available == 0 {
            return Err(format!("The FTDI chip has no pin {pin}"));
        }
        if self.swd.as_ref().is_some_and(|swd| swd.uses(pin)) {
            return Err(format!(
                "`swd` uses the pin {pin}, so `reset` cannot use it"
            ));
        }
        Ok(())
    }

    /// Returns the pin states for SWD, or an error if there is no SWD wiring.
    fn swd_pins(&self, reset_asserted: bool) -> Result<SwdPins, SwdNotConfigured> {
        let swd = self.swd.as_ref().ok_or(SwdNotConfigured)?;
        let mut pins = SwdPins::from(swd);
        if let Some(reset) = self.reset {
            reset.apply(&mut pins.drive, reset_asserted);
            reset.apply(&mut pins.release, reset_asserted);
        }
        Ok(pins)
    }

    /// Returns the pin states for JTAG on an adapter with the pin `layout`.
    fn jtag_pins(
        &self,
        layout: PinState,
        tap_state: TapState,
        reset_asserted: bool,
    ) -> Result<PinState, DebugProbeError> {
        const TMS: u16 = 1 << 3;

        let mut pins = layout;
        // A clock without a TMS command must keep the TAP in its state.
        if tap_state != TapState::TestLogicReset {
            pins.level &= !TMS;
        }
        if let Some(reset) = self.reset {
            if reset.pin.mask() == TMS {
                return Err(DebugProbeError::Other(format!(
                    "The pin {} is TMS in JTAG mode, so `reset` cannot use it",
                    reset.pin
                )));
            }
            reset.apply(&mut pins, reset_asserted);
        }
        Ok(pins)
    }
}

/// The pin that connects to nRESET of the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FtdiResetPin {
    /// The pin.
    pub pin: FtdiPin,
    /// The level of `pin` that resets the target. Use `low` for a direct connection: the driver
    /// then never drives the pin high. Use `high` for a transistor or an inverting buffer.
    pub active: PinLevel,
}

impl FtdiResetPin {
    fn apply(self, pins: &mut PinState, asserted: bool) {
        match (self.active, asserted) {
            (active, true) => pins.drive(self.pin, active == PinLevel::High),
            // The target can also pull nRESET low. The chip has a pull-up on its inputs.
            (PinLevel::Low, false) => pins.release(self.pin),
            (PinLevel::High, false) => pins.drive(self.pin, false),
        }
    }
}

/// A channel of an FTDI chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FtdiChannel {
    /// Channel A, USB interface 0.
    A,
    /// Channel B, USB interface 1.
    B,
    /// Channel C, USB interface 2.
    C,
    /// Channel D, USB interface 3.
    D,
}

impl From<FtdiChannel> for ftdaye::Interface {
    fn from(channel: FtdiChannel) -> Self {
        match channel {
            FtdiChannel::A => Self::A,
            FtdiChannel::B => Self::B,
            FtdiChannel::C => Self::C,
            FtdiChannel::D => Self::D,
        }
    }
}

/// A reset circuit on the DTR and RTS lines of a UART.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UartReset {
    /// The auto-reset circuit of ESP32 boards. RTS pulls EN low and DTR pulls GPIO0 low, only
    /// while the two lines are different.
    Esp,
}

/// An FTDI-based debug probe.
#[derive(Debug)]
pub struct FtdiProbe {
    adapter: JtagAdapter,
    protocol: WireProtocol,
    jtag_state: JtagChainState,
    swd_settings: SwdSettings,
    config: FtdiConfig,
    reset_line: ResetLine,
    /// The `reset` pin holds the target in reset. The MPSSE then runs.
    reset_pin_asserted: bool,
}

impl FtdiProbe {
    /// Applies the driver settings. Call this before attach.
    pub fn configure(&mut self, config: &FtdiConfig) -> Result<(), DebugProbeError> {
        if let Some(uart) = config.uart
            && ftdaye::Interface::from(uart) == self.adapter.device.interface()
        {
            return Err(DebugProbeError::Other(format!(
                "The UART channel {uart:?} is the debug channel"
            )));
        }
        config
            .check(self.adapter.ftdi.pins)
            .map_err(DebugProbeError::Other)?;
        self.config = config.clone();
        Ok(())
    }

    /// Returns the pin states between two transfers.
    fn idle_pins(&self, reset_asserted: bool) -> Result<PinState, DebugProbeError> {
        if self.protocol == WireProtocol::Swd {
            return Ok(self.config.swd_pins(reset_asserted)?.drive);
        }
        let tap_state = self.jtag_state.tap_state;
        self.config
            .jtag_pins(self.adapter.jtag_pins, tap_state, reset_asserted)
    }

    /// Fails if the interface needs JTAG and the probe uses SWD.
    fn require_jtag(&self) -> Result<(), DebugProbeError> {
        if self.protocol.is_jtag() {
            Ok(())
        } else {
            Err(DebugProbeError::InterfaceNotAvailable {
                interface_name: "JTAG",
            })
        }
    }

    fn set_reset(&mut self, asserted: bool) -> Result<(), DebugProbeError> {
        if self.config.reset.is_some() {
            self.set_pin_reset(asserted)
        } else {
            self.set_uart_reset(asserted)
        }
    }

    /// Sets the reset line of the target through the `reset` pin.
    fn set_pin_reset(&mut self, asserted: bool) -> Result<(), DebugProbeError> {
        if asserted {
            self.reset_line.check_assert()?;
        }
        let pins = self.idle_pins(asserted)?;
        if self.adapter.device.mpsse_enabled() {
            self.adapter.device.set_pins(pins.level, pins.direction)?;
        } else {
            self.adapter.start_mpsse(self.protocol, pins)?;
        }
        self.reset_pin_asserted = asserted;
        Ok(())
    }

    /// Sets the reset line of the target through the UART reset circuit.
    fn set_uart_reset(&mut self, asserted: bool) -> Result<(), DebugProbeError> {
        let (Some(uart), Some(UartReset::Esp)) = (self.config.uart, self.config.uart_reset) else {
            return Err(DebugProbeError::NotImplemented {
                function_name: "target_reset",
            });
        };
        if asserted {
            self.reset_line.check_assert()?;
        }
        // RTS alone pulls EN low. DTR stays low, so that GPIO0 does not select the boot mode.
        self.adapter
            .device
            .set_modem_lines(uart.into(), false, asserted)?;
        Ok(())
    }
}

impl DebugProbe for FtdiProbe {
    fn get_name(&self) -> &str {
        "FTDI"
    }

    fn speed_khz(&self) -> u32 {
        self.adapter.speed_khz()
    }

    fn set_speed(&mut self, speed_khz: u32) -> Result<u32, DebugProbeError> {
        Ok(self.adapter.set_speed_khz(speed_khz))
    }

    fn attach(&mut self) -> Result<(), DebugProbeError> {
        tracing::debug!("Attaching...");

        let pins = self.idle_pins(self.reset_pin_asserted)?;
        if self.reset_pin_asserted {
            // A restart of the MPSSE would release the reset line.
            self.adapter.configure_mpsse(pins)?;
        } else {
            self.adapter.start_mpsse(self.protocol, pins)?;
        }
        Ok(())
    }

    fn detach(&mut self) -> Result<(), crate::Error> {
        Ok(())
    }

    fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
        self.set_reset(true)
    }

    fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
        self.set_reset(false)
    }

    fn set_reset_line_connected(&mut self, connected: bool) {
        self.reset_line.set_connected(connected);
    }

    fn target_serial(&mut self) -> Option<Box<dyn TargetSerial>> {
        let uart = self.config.uart?;
        let device = &self.adapter.device;
        let filter = UsbSerialFilter {
            vendor_id: Some(device.vendor_id()),
            product_id: Some(device.product_id()),
            serial_number: device.serial_number().map(str::to_string),
            interface: Some(ftdaye::Interface::from(uart).usb_interface()),
        };
        // The default line states cannot reset the target: DTR and RTS are equal after open.
        Some(Box::new(HostSerialPort::new(
            filter,
            SerialSettings::default(),
        )))
    }

    fn select_protocol(&mut self, protocol: WireProtocol) -> Result<(), DebugProbeError> {
        match protocol {
            WireProtocol::Jtag => {
                let tap_state = self.jtag_state.tap_state;
                self.config.jtag_pins(
                    self.adapter.jtag_pins,
                    tap_state,
                    self.reset_pin_asserted,
                )?;
            }
            WireProtocol::Swd => {
                self.config.swd_pins(self.reset_pin_asserted)?;
            }
            WireProtocol::CJtag(_) => return Err(DebugProbeError::UnsupportedProtocol(protocol)),
        }
        self.protocol = protocol;
        Ok(())
    }

    fn active_protocol(&self) -> Option<WireProtocol> {
        Some(self.protocol)
    }

    fn try_as_jtag_chain(&mut self) -> Option<JtagChain<'_>> {
        self.protocol.is_jtag().then(|| JtagChain::new(self))
    }

    fn try_as_swd_probe(self: Box<Self>) -> Result<Box<dyn SwdProbe>, Box<dyn DebugProbe>> {
        if self.protocol.is_jtag() {
            Err(self)
        } else {
            Ok(self)
        }
    }

    fn try_as_swd_probe_mut(&mut self) -> Option<&mut dyn SwdProbe> {
        Some(self)
    }

    fn try_as_jtag_chain_access_mut(&mut self) -> Option<&mut dyn JtagChainAccess> {
        self.protocol.is_jtag().then_some(self)
    }

    fn try_get_riscv_interface_builder<'probe>(
        &'probe mut self,
    ) -> Result<Box<dyn RiscvInterfaceBuilder<'probe> + 'probe>, RiscvError> {
        self.require_jtag()?;
        Ok(Box::new(JtagDtmBuilder::new(self)))
    }

    fn has_riscv_interface(&self) -> bool {
        self.protocol.is_jtag()
    }

    fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe> {
        self
    }

    fn try_get_arm_debug_interface<'probe>(
        self: Box<Self>,
        sequence: Arc<dyn ArmDebugSequence>,
    ) -> Result<Box<dyn ArmDebugInterface + 'probe>, (Box<dyn DebugProbe>, ArmError)> {
        let settings = SwdProbe::swd_settings(self.as_ref());
        let interface = if self.protocol.is_jtag() {
            ArmCommunicationInterface::create_jtag(self, settings, sequence, true)
        } else {
            ArmCommunicationInterface::create_swd(self, settings, sequence, true)
        };
        Ok(interface)
    }

    fn has_arm_interface(&self) -> bool {
        true
    }

    fn try_get_xtensa_interface<'probe>(
        &'probe mut self,
        state: &'probe mut XtensaDebugInterfaceState,
    ) -> Result<XtensaCommunicationInterface<'probe>, XtensaError> {
        self.require_jtag()?;
        Ok(XtensaCommunicationInterface::new(self, state))
    }

    fn has_xtensa_interface(&self) -> bool {
        self.protocol.is_jtag()
    }
}

impl JtagChainAccess for FtdiProbe {
    fn chain_state(&mut self) -> &mut JtagChainState {
        &mut self.jtag_state
    }

    fn chain_state_ref(&self) -> &JtagChainState {
        &self.jtag_state
    }
}

impl JtagProbe for FtdiProbe {
    fn run_batch(
        &mut self,
        batch: &Batch<JtagOp, DebugProbeError>,
    ) -> Result<Results, BatchExecutionError<DebugProbeError>> {
        let start = self.jtag_state.tap_state;
        let (state, results) = self.adapter.run_jtag_batch(start, batch)?;
        self.jtag_state.tap_state = state;
        Ok(results)
    }
}

impl BitbangSwd for FtdiProbe {
    fn swd_io<S>(&mut self, swdio: S) -> Result<Vec<bool>, DebugProbeError>
    where
        S: IntoIterator<Item = IoSequenceItem>,
    {
        if self.protocol == WireProtocol::Swd {
            let items = swdio.into_iter().collect::<Vec<_>>();
            let pins = self.config.swd_pins(self.reset_pin_asserted)?;
            let commands = pins.encode(&items);
            let captured = self.adapter.run_commands(&commands)?;
            return Ok(align_response(&items, &captured));
        }

        let levels = output_levels(swdio)?;
        self.adapter
            .run_commands(&Command::encode_tms_path(&levels, false))?;
        Ok(vec![false; levels.len()])
    }

    fn swd_settings(&self) -> &SwdSettings {
        &self.swd_settings
    }

    fn swj_pins_op(
        &mut self,
        out: Pins,
        select: Pins,
        wait: Duration,
    ) -> Result<(), DebugProbeError> {
        let mut nreset = Pins(0);
        nreset.set_nreset(true);
        if self.config.reset.is_none() || select.0 != nreset.0 {
            return Err(DebugProbeError::CommandNotSupportedByProbe {
                command_name: "swj_pins",
            });
        }
        self.set_pin_reset(!out.nreset())?;
        std::thread::sleep(wait);
        Ok(())
    }
}

/// Known properties associated to particular FTDI chip types.
#[derive(Debug)]
struct FtdiProperties {
    /// The size of the device's RX buffer.
    ///
    /// We can push down this many bytes to the device in one batch.
    buffer_size: usize,

    /// The maximum TCK clock speed supported by the device, in kHz.
    max_clock: u32,

    /// Whether the device supports the divide-by-5 clock mode for "FT2232D compatibility".
    ///
    /// Newer devices have 60MHz internal clocks, instead of 12MHz, however, they still
    /// fall back to 12MHz by default. This flag indicates whether we can disable the clock divider.
    has_divide_by_5: bool,

    /// The pins of an MPSSE channel. The low byte is D0 to D7, and the high byte is C0 to C7.
    pins: u16,
}

impl TryFrom<(FtdiDevice, Option<ChipType>)> for FtdiProperties {
    type Error = FtdiError;

    fn try_from((ftdi, chip_type): (FtdiDevice, Option<ChipType>)) -> Result<Self, Self::Error> {
        let chip_type = match chip_type {
            Some(ty) => ty,
            None => {
                tracing::warn!("Unknown FTDI chip. Assuming {:?}", ftdi.fallback_chip_type);
                ftdi.fallback_chip_type
            }
        };

        let properties = match chip_type {
            ChipType::FT2232H | ChipType::FT2233HP | ChipType::FT2232HP => Self {
                buffer_size: 4096,
                max_clock: 30_000,
                has_divide_by_5: true,
                pins: 0xffff,
            },
            ChipType::FT4232H | ChipType::FT4233HP | ChipType::FT4232HP | ChipType::FT4232HA => {
                Self {
                    buffer_size: 2048,
                    max_clock: 30_000,
                    has_divide_by_5: true,
                    pins: 0x00ff,
                }
            }
            ChipType::FT232H | ChipType::FT233HP | ChipType::FT232HP => Self {
                buffer_size: 1024,
                max_clock: 30_000,
                has_divide_by_5: true,
                pins: 0xffff,
            },
            ChipType::FT2232C => Self {
                buffer_size: 128,
                max_clock: 6_000,
                has_divide_by_5: false,
                pins: 0x0fff,
            },
            not_mpsse => {
                tracing::warn!("Unsupported FTDI chip: {:?}", not_mpsse);
                return Err(FtdiError::UnsupportedChipType(not_mpsse));
            }
        };

        Ok(properties)
    }
}

#[derive(Debug, Clone, Copy)]
struct FtdiDevice {
    /// The (VID, PID) pair of this device.
    id: (u16, u16),

    /// FTDI chip type to use if the device is not recognized.
    ///
    /// "FTDI compatible" devices may use the same VID/PID pair as an FTDI device, but
    /// they may be implemented by a completely third party solution. In this case,
    /// we still try the same `bcdDevice` based detection, but if it fails, we fall back
    /// to this chip type.
    fallback_chip_type: ChipType,
}

impl FtdiDevice {
    fn matches(&self, device: &DeviceInfo) -> bool {
        self.id == (device.vendor_id(), device.product_id())
    }
}

/// Known FTDI device variants.
static FTDI_COMPAT_DEVICES: &[FtdiDevice] = &[
    //
    // --- FTDI VID/PID pairs ---
    //
    // FTDI Ltd. FT2232C/D/H Dual UART/FIFO IC
    FtdiDevice {
        id: (0x0403, 0x6010),
        fallback_chip_type: ChipType::FT2232C,
    },
    // FTDI Ltd. FT4232H Quad HS USB-UART/FIFO IC
    FtdiDevice {
        id: (0x0403, 0x6011),
        fallback_chip_type: ChipType::FT4232H,
    },
    // FTDI Ltd. FT232H Single HS USB-UART/FIFO IC
    FtdiDevice {
        id: (0x0403, 0x6014),
        fallback_chip_type: ChipType::FT232H,
    },
    // FTDI Ltd. FT2233HP Dual HS USB-UART/MPSSE IC with Type-C/PD
    FtdiDevice {
        id: (0x0403, 0x6040),
        fallback_chip_type: ChipType::FT2233HP,
    },
    // FTDI Ltd. FT4233HP Quad HS USB-UART/MPSSE IC with Type-C/PD
    FtdiDevice {
        id: (0x0403, 0x6041),
        fallback_chip_type: ChipType::FT4233HP,
    },
    // FTDI Ltd. FT2232HP Dual HS USB-UART/MPSSE IC with Type-C/PD
    FtdiDevice {
        id: (0x0403, 0x6042),
        fallback_chip_type: ChipType::FT2232HP,
    },
    // FTDI Ltd. FT4232HP Quad HS USB-UART/MPSSE IC with Type-C/PD
    FtdiDevice {
        id: (0x0403, 0x6043),
        fallback_chip_type: ChipType::FT4232HP,
    },
    // FTDI Ltd. FT233HP Single HS USB-UART/MPSSE IC with Type-C/PD
    FtdiDevice {
        id: (0x0403, 0x6044),
        fallback_chip_type: ChipType::FT233HP,
    },
    // FTDI Ltd. FT232HP Single HS USB-UART/MPSSE IC with Type-C/PD
    FtdiDevice {
        id: (0x0403, 0x6045),
        fallback_chip_type: ChipType::FT232HP,
    },
    // FTDI Ltd. FT4232HA Quad HS USB-UART/MPSSE IC (automotive)
    FtdiDevice {
        id: (0x0403, 0x6048),
        fallback_chip_type: ChipType::FT4232HA,
    },
    //
    // --- Third-party VID/PID pairs ---
    //
    // Olimex Ltd. ARM-USB-OCD
    FtdiDevice {
        id: (0x15ba, 0x0003),
        fallback_chip_type: ChipType::FT2232C,
    },
    // Olimex Ltd. ARM-USB-TINY
    FtdiDevice {
        id: (0x15ba, 0x0004),
        fallback_chip_type: ChipType::FT2232C,
    },
    // Olimex Ltd. ARM-USB-TINY-H
    FtdiDevice {
        id: (0x15ba, 0x002a),
        fallback_chip_type: ChipType::FT2232H,
    },
    // Olimex Ltd. ARM-USB-OCD-H
    FtdiDevice {
        id: (0x15ba, 0x002b),
        fallback_chip_type: ChipType::FT2232H,
    },
];

fn get_device_info(device: &DeviceInfo) -> Option<ProbeListItem> {
    FTDI_COMPAT_DEVICES.iter().find_map(|ftdi| {
        ftdi.matches(device).then(|| ProbeListItem {
            info: DebugProbeInfo {
                identifier: device.product_string().unwrap_or("FTDI").to_string(),
                transport: ProbeTransport::Usb(UsbProbeInfo {
                    vendor_id: device.vendor_id(),
                    product_id: device.product_id(),
                    serial_number: device.serial_number().map(|s| s.to_string()),
                    is_hid_interface: false,
                    interface: None,
                    usb_location: Some((device.bus_id().to_string(), device.device_address())),
                }),
                probe_factory: &FtdiProbeFactory,
            },
            accessibility: usb_probe_accessibility(device),
        })
    })
}

#[tracing::instrument(skip_all)]
fn list_ftdi_devices() -> Vec<ProbeListItem> {
    match crate::probe::usb_util::list_usb_devices() {
        Ok(devices) => devices
            .filter_map(|device| get_device_info(&device))
            .collect(),
        Err(e) => {
            tracing::warn!("error listing FTDI devices: {e}");
            vec![]
        }
    }
}

#[cfg(test)]
mod reset_pin_tests {
    use super::{FtdiConfig, PinState, TapState};

    const ALL_PINS: u16 = 0xffff;

    fn config(json: &str) -> FtdiConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_low_active_pin_is_never_driven_high() {
        let config = config(
            r#"{
                "reset": { "pin": "c6", "active": "low" },
                "swd": { "wiring": "direct", "pins": { "c5": "high" } }
            }"#,
        );

        let asserted = config.swd_pins(true).unwrap();
        for (pins, swdio) in [(asserted.drive, 0b10), (asserted.release, 0)] {
            assert_eq!(
                pins,
                PinState {
                    level: 0x2002,
                    direction: 0x6001 | swdio
                }
            );
        }
        let released = config.swd_pins(false).unwrap();
        assert_eq!(released.drive.direction, 0x2003);
        assert_eq!(released.release.direction, 0x2001);
    }

    const JTAG_LAYOUT: PinState = PinState {
        level: 0x08,
        direction: 0x0b,
    };

    #[test]
    fn a_high_active_pin_is_always_driven() {
        let config = config(r#"{ "reset": { "pin": "d4", "active": "high" } }"#);
        for (asserted, level) in [(true, 0x18), (false, 0x08)] {
            let pins = config
                .jtag_pins(JTAG_LAYOUT, TapState::TestLogicReset, asserted)
                .unwrap();
            let expected = PinState {
                level,
                direction: 0x1b,
            };
            assert_eq!(pins, expected);
        }
    }

    #[test]
    fn a_reset_change_keeps_the_tap_state() {
        let config = config(r#"{ "reset": { "pin": "d4", "active": "high" } }"#);
        let pins = config
            .jtag_pins(JTAG_LAYOUT, TapState::RunTestIdle, true)
            .unwrap();
        assert_eq!(pins.level, 0x10);
    }

    #[test]
    fn tms_can_be_the_reset_pin_only_for_swd() {
        let config = config(
            r#"{ "reset": { "pin": "d3", "active": "low" }, "swd": { "wiring": "direct" } }"#,
        );
        assert!(config.check(ALL_PINS).is_ok());
        let jtag = config.jtag_pins(JTAG_LAYOUT, TapState::TestLogicReset, false);
        assert!(jtag.is_err());
    }

    #[test]
    fn a_reset_pin_with_another_use_is_rejected() {
        let c6 = config(r#"{ "reset": { "pin": "c6", "active": "low" } }"#);
        assert!(c6.check(ALL_PINS).is_ok());
        assert!(c6.check(0x00ff).is_err());

        for other in [
            r#""uart": "b", "uart_reset": "esp""#,
            r#""swd": { "wiring": "direct", "pins": { "c6": "high" } }"#,
            r#""swd": { "wiring": { "buffer": { "enable": "c6", "active": "low" } } }"#,
        ] {
            let json = format!(r#"{{ "reset": {{ "pin": "c6", "active": "low" }}, {other} }}"#);
            assert!(config(&json).check(ALL_PINS).is_err(), "{json}");
        }
    }
}

#[cfg(test)]
mod select_channel_tests {
    use super::{FtdiProbeFactory, select_channel};
    use crate::probe::{DebugProbeInfo, list::ProbeListItem};

    #[test]
    fn listed_probe_has_the_interface_of_the_selector() {
        let select = |selector: &str| -> Vec<String> {
            let probe = |serial_number: &str| {
                ProbeListItem::accessible(DebugProbeInfo::new(
                    "FT2232H",
                    0x0403,
                    0x6010,
                    Some(serial_number.to_string()),
                    &FtdiProbeFactory,
                    None,
                    false,
                ))
            };
            select_channel(vec![probe("A"), probe("B")], &selector.parse().unwrap())
                .iter()
                .map(|item| item.info.transport.to_string())
                .collect()
        };

        assert_eq!(select("0403:6010"), ["0403:6010:A", "0403:6010:B"]);
        assert_eq!(select("0403:6010-1:B"), ["0403:6010-1:B"]);
        assert!(select("0403:6014-1").is_empty());
    }
}

#[cfg(test)]
mod golden_tests {
    use super::collect_ftdi_commands;
    use super::command_compacter::decoder::decode_commands_full;
    use crate::probe::BitSequence;
    use crate::probe::jtag::golden::{
        OldJtagState, REGISTER_WRITE_EIGHT_IDLE, SHIFT_DR_ONE_TAP_FORTY_ONE, SHIFT_DR_ONE_TAP_ONE,
        SHIFT_DR_ONE_TAP_SIXTY_FOUR, SHIFT_DR_ONE_TAP_THIRTY_TWO, SHIFT_DR_THREE_TAP_FORTY_ONE,
        SHIFT_DR_THREE_TAP_ONE, SHIFT_DR_THREE_TAP_SIXTY_FOUR, SHIFT_DR_THREE_TAP_THIRTY_TWO,
        SHIFT_IR_ONE_TAP, SHIFT_IR_THREE_TAP, assert_triples_eq, build_dr_exchange,
        build_ir_exchange, clock_in_every_stable_state, lowering_batch, move_literal,
        one_tap_params, three_tap_params,
    };
    use crate::probe::jtag::{JtagBatch, TapState};

    const STABLE_STATES: [TapState; 6] = [
        TapState::TestLogicReset,
        TapState::RunTestIdle,
        TapState::ShiftIr,
        TapState::ShiftDr,
        TapState::PauseIr,
        TapState::PauseDr,
    ];

    fn triples_for_batch(start: TapState, batch: &JtagBatch) -> Vec<(bool, bool, bool)> {
        let (_, commands) = collect_ftdi_commands(start, batch).unwrap();
        let mut bytes = Vec::new();
        for command in &commands {
            command.encode(&mut bytes);
        }
        decode_commands_full(&bytes)
    }

    #[test]
    fn an_empty_exchange_does_not_shorten_the_next_path() {
        let mut batch = JtagBatch::new();
        batch.enter(TapState::ShiftDr);
        batch.exchange_no_capture(BitSequence::new());
        batch.enter(TapState::RunTestIdle);

        let mut state = OldJtagState::Idle;
        for (tms, _, _) in triples_for_batch(TapState::RunTestIdle, &batch) {
            state.update(tms);
        }
        assert_eq!(state, OldJtagState::Idle);
    }

    #[test]
    fn clocks_match_the_bitbang_lowering() {
        let batch = clock_in_every_stable_state();
        assert_eq!(
            triples_for_batch(TapState::RunTestIdle, &batch),
            lowering_batch(TapState::RunTestIdle, &batch)
        );
    }

    #[test]
    fn move_to_state_matches_golden() {
        for from in STABLE_STATES {
            for to in STABLE_STATES {
                if to == TapState::TestLogicReset {
                    continue;
                }
                let mut batch = JtagBatch::new();
                batch.enter(to);
                let triples = triples_for_batch(from, &batch);
                let (tms, tdi, cap) = move_literal(from, to);
                assert_triples_eq(&triples, tms, tdi, cap);
            }
        }
    }

    #[test]
    fn shift_ir_matches_golden() {
        let cases = [
            (SHIFT_IR_ONE_TAP, one_tap_params()),
            (SHIFT_IR_THREE_TAP, three_tap_params()),
        ];
        for (literal, params) in cases {
            let mut batch = JtagBatch::new();
            batch.enter(TapState::ShiftIr);
            batch.exchange_no_capture(build_ir_exchange(params, 0b10110, 5));
            batch.enter(TapState::RunTestIdle);
            let triples = triples_for_batch(TapState::TestLogicReset, &batch);
            assert_triples_eq(&triples, literal.0, literal.1, literal.2);
        }
    }

    #[test]
    fn shift_dr_matches_golden() {
        let cases = [
            (SHIFT_DR_ONE_TAP_ONE, one_tap_params(), &[0x01u8][..], 1),
            (
                SHIFT_DR_ONE_TAP_THIRTY_TWO,
                one_tap_params(),
                &[0x78, 0x56, 0x34, 0x12],
                32,
            ),
            (
                SHIFT_DR_ONE_TAP_FORTY_ONE,
                one_tap_params(),
                &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
                41,
            ),
            (
                SHIFT_DR_ONE_TAP_SIXTY_FOUR,
                one_tap_params(),
                &[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11],
                64,
            ),
            (SHIFT_DR_THREE_TAP_ONE, three_tap_params(), &[0x01u8][..], 1),
            (
                SHIFT_DR_THREE_TAP_THIRTY_TWO,
                three_tap_params(),
                &[0x78, 0x56, 0x34, 0x12],
                32,
            ),
            (
                SHIFT_DR_THREE_TAP_FORTY_ONE,
                three_tap_params(),
                &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
                41,
            ),
            (
                SHIFT_DR_THREE_TAP_SIXTY_FOUR,
                three_tap_params(),
                &[0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11],
                64,
            ),
        ];
        for (literal, params, bytes, len) in cases {
            let mut batch = JtagBatch::new();
            batch.enter(TapState::ShiftDr);
            batch.exchange_no_capture(build_dr_exchange(params, bytes, len));
            batch.enter(TapState::RunTestIdle);
            let triples = triples_for_batch(TapState::TestLogicReset, &batch);
            assert_triples_eq(&triples, literal.0, literal.1, literal.2);
        }
    }

    #[test]
    fn register_write_with_idle_matches_golden() {
        let bytes = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06];
        let params = one_tap_params();
        let mut batch = JtagBatch::new();
        batch.enter(TapState::ShiftIr);
        batch.exchange_no_capture(build_ir_exchange(params, 0b10110, 5));
        batch.enter(TapState::ShiftDr);
        batch.exchange_no_capture(build_dr_exchange(params, &bytes, 41));
        batch.enter(TapState::RunTestIdle);
        batch.clock(8);
        let triples = triples_for_batch(TapState::TestLogicReset, &batch);
        assert_triples_eq(
            &triples,
            REGISTER_WRITE_EIGHT_IDLE.0,
            REGISTER_WRITE_EIGHT_IDLE.1,
            REGISTER_WRITE_EIGHT_IDLE.2,
        );
    }
}

#[cfg(test)]
mod digilent_eeprom_tests {
    use super::eeprom_indicates_digilent_hs2;

    #[test]
    fn detects_digilent_hs2_eeprom_markers() {
        for marker in [&b"JtagHs2"[..], &b"JtagHS2"[..]] {
            let mut eeprom = vec![0u8; 256];
            eeprom[0x2a..0x2a + marker.len()].copy_from_slice(marker);
            assert!(eeprom_indicates_digilent_hs2(&eeprom));
        }
    }

    #[test]
    fn ignores_markers_outside_the_user_data_area() {
        let mut eeprom = vec![0u8; 256];
        eeprom[0xa2..0xa2 + b"JtagHs2".len()].copy_from_slice(b"JtagHs2");
        assert!(!eeprom_indicates_digilent_hs2(&eeprom));
    }

    #[test]
    fn ignores_smaller_eeproms_with_no_user_data_area() {
        let mut eeprom = vec![0u8; 128];
        eeprom[0x20..0x20 + b"JtagHs2".len()].copy_from_slice(b"JtagHs2");
        assert!(!eeprom_indicates_digilent_hs2(&eeprom));
    }

    #[test]
    fn ignores_eeprom_without_digilent_hs2_marker() {
        let eeprom = vec![0u8; 256];
        assert!(!eeprom_indicates_digilent_hs2(&eeprom));
    }
}
