//! FTDI-based debug probes.
//!
//! JTAG is the default. Select SWD for adapters with SK (DBUS0) wired to
//! SWCLK and both DO (DBUS1) and DI (DBUS2) wired to SWDIO, e.g. a TUMPA
//! with its SWD jumper fitted. DO becomes an input while the target drives
//! SWDIO. The other GPIOs remain inputs. Adapters which need a separate
//! buffer enable signal require additional support.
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
        BitSequence, BitbangSwd, DebugProbe, DebugProbeError, DebugProbeInfo, DebugProbeSelector,
        IoSequenceItem, JtagChain, JtagChainAccess, JtagChainState, JtagOp, JtagProbe,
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

use crate::probe::Batch;

use command_compacter::Command;
use ftdaye::{ChipType, error::FtdiError};

#[derive(Debug)]
struct JtagAdapter {
    device: ftdaye::Device,
    speed_khz: u32,

    commands: Vec<u8>,

    /// For each command that captures bits, stores how many bits are captured.
    in_bit_counts: Vec<usize>,
    in_bits: BitVec,
    ftdi: FtdiProperties,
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

        Ok(Self {
            device,
            speed_khz: 1000,
            commands: vec![],
            in_bit_counts: vec![],
            in_bits: BitVec::new(),
            ftdi,
        })
    }

    pub fn attach(&mut self, protocol: WireProtocol) -> Result<(), FtdiError> {
        self.device.usb_reset()?;
        let pins = if protocol.is_jtag() { 0x0b } else { 0x03 };
        self.device.set_bitmode(pins, ftdaye::BitMode::Mpsse)?;
        self.device.set_latency_timer(1)?;
        self.device.usb_purge_buffers()?;

        let mut junk = vec![];
        let _ = self.device.read_to_end(&mut junk);

        let (output, direction) = if protocol.is_jtag() {
            self.pin_layout()
        } else {
            (0x02, 0x03) // SK low, DO high
        };
        self.device.set_pins(output, direction)?;

        self.apply_clock_speed(self.speed_khz)?;

        self.device.disable_loopback()?;

        Ok(())
    }

    fn pin_layout(&self) -> (u16, u16) {
        let (output, direction) = match (
            self.device.vendor_id(),
            self.device.product_id(),
            self.device.product_string().unwrap_or(""),
        ) {
            // Digilent HS3
            (0x0403, 0x6014, "Digilent USB Device") => (0x2088, 0x308b),
            // Digilent HS2
            (0x0403, 0x6014, "Digilent Adept USB Device") => (0x00e8, 0x60eb),
            // Digilent HS1
            (0x0403, 0x6010, "Digilent Adept USB Device") => (0x0088, 0x008b),
            // Built-in Digilent HS1 (on-board)
            (0x0403, 0x6010, "Digilent USB Device") => (0x0088, 0x008b),
            // TinCanTools Flyswatter2
            (0x0403, 0x6010, "Flyswatter2") => (0x0538, 0x057b),
            // Other devices:
            // TMS starts high
            // TMS, TDO and TCK are outputs
            _ => (0x0008, 0x000b),
        };
        (output, direction)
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
        for command in commands {
            self.append_command(command.clone())?;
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

    fn run_jtag_batch(
        &mut self,
        start: TapState,
        batch: &Batch<JtagOp, DebugProbeError>,
    ) -> Result<(TapState, Results), BatchExecutionError<DebugProbeError>> {
        let (state, commands) = collect_ftdi_commands(start, batch)?;
        if let Err(error) = self.append_commands(&commands) {
            return Err(BatchExecutionError::new_from_debug_probe(
                error,
                Results::new(),
            ));
        }

        if let Err(error) = self.flush() {
            return Err(BatchExecutionError::new_from_debug_probe(
                error,
                Results::new(),
            ));
        }

        let captured = match self.read_captured_bits() {
            Ok(bits) => bits,
            Err(error) => {
                return Err(BatchExecutionError::new_from_debug_probe(
                    error,
                    Results::new(),
                ));
            }
        };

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

/// How long [`FtdiProbe::target_reset`] holds the target in reset.
const UART_RESET_PULSE: Duration = Duration::from_millis(100);

/// An FTDI-based debug probe.
#[derive(Debug)]
pub struct FtdiProbe {
    adapter: JtagAdapter,
    protocol: WireProtocol,
    jtag_state: JtagChainState,
    swd_settings: SwdSettings,
    config: FtdiConfig,
    reset_line: ResetLine,
}

impl FtdiProbe {
    /// Applies the driver settings. Call this before attach.
    pub fn configure(&mut self, config: &FtdiConfig) -> Result<(), DebugProbeError> {
        if let Some(uart) = config.uart
            && ftdaye::Interface::from(uart) == self.adapter.device.interface()
        {
            return Err(DebugProbeError::Other(format!(
                "The UART channel {uart:?} is the JTAG channel"
            )));
        }
        if config.uart_reset.is_some() && config.uart.is_none() {
            return Err(DebugProbeError::Other(
                "`uart_reset` needs the `uart` channel".to_string(),
            ));
        }
        self.config = config.clone();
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

        self.adapter.attach(self.protocol)?;
        Ok(())
    }

    fn detach(&mut self) -> Result<(), crate::Error> {
        Ok(())
    }

    fn target_reset(&mut self) -> Result<(), DebugProbeError> {
        self.set_uart_reset(true)?;
        std::thread::sleep(UART_RESET_PULSE);
        self.set_uart_reset(false)
    }

    fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
        self.set_uart_reset(true)
    }

    fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
        self.set_uart_reset(false)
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
        if protocol.is_cjtag() {
            return Err(DebugProbeError::UnsupportedProtocol(protocol));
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
        if !self.protocol.is_jtag() {
            return Err(DebugProbeError::InterfaceNotAvailable {
                interface_name: "JTAG",
            }
            .into());
        }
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
        Ok(if self.protocol.is_jtag() {
            ArmCommunicationInterface::create_jtag(self, settings, sequence, true)
        } else {
            ArmCommunicationInterface::create_swd(self, settings, sequence, true)
        })
    }

    fn has_arm_interface(&self) -> bool {
        true
    }

    fn try_get_xtensa_interface<'probe>(
        &'probe mut self,
        state: &'probe mut XtensaDebugInterfaceState,
    ) -> Result<XtensaCommunicationInterface<'probe>, XtensaError> {
        if !self.protocol.is_jtag() {
            return Err(DebugProbeError::InterfaceNotAvailable {
                interface_name: "JTAG",
            }
            .into());
        }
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

fn swd_commands(items: &[IoSequenceItem]) -> Vec<Command> {
    let mut commands = Vec::new();
    for run in items.chunk_by(|a, b| (*a == IoSequenceItem::Input) == (*b == IoSequenceItem::Input))
    {
        if run[0] == IoSequenceItem::Input {
            // Five clocks for a write ACK or 38 for a read including data.
            commands.push(Command::SwdRead(run.len()));
        } else {
            // Leave room for the header and tail in the smallest (128-byte) FIFO.
            for chunk in run.chunks(512) {
                let mut bits = BitSequence::with_capacity(chunk.len());
                for item in chunk {
                    bits.push(*item == IoSequenceItem::Output(true));
                }
                commands.extend(Command::encode_tdi_exchange(&bits, false, false));
            }
        }
    }
    commands
}

// MPSSE samples on the rising edge, including the first turnaround clock.
// BitbangSwd expects the ACK at the first input position of each transfer.
fn swd_response(items: &[IoSequenceItem], captured: &BitSlice) -> Vec<bool> {
    let mut response = vec![false; items.len()];
    let mut bits = captured.iter().by_vals();
    let mut turnaround = true;
    for (i, item) in items.iter().enumerate() {
        if *item == IoSequenceItem::Input {
            let bit = bits.next().unwrap();
            if !turnaround {
                response[i - 1] = bit;
            }
            turnaround = false;
        } else {
            turnaround = true;
        }
    }
    response
}

impl BitbangSwd for FtdiProbe {
    fn swd_io<S>(&mut self, swdio: S) -> Result<Vec<bool>, DebugProbeError>
    where
        S: IntoIterator<Item = IoSequenceItem>,
    {
        if self.protocol == WireProtocol::Swd {
            let items: Vec<_> = swdio.into_iter().collect();
            self.adapter.append_commands(&swd_commands(&items))?;
            let captured = self.adapter.read_captured_bits()?;
            return Ok(swd_response(&items, &captured));
        }

        let levels = output_levels(swdio)?;
        self.adapter
            .append_commands(&Command::encode_tms_path(&levels, false))?;
        self.adapter.flush()?;
        Ok(vec![false; levels.len()])
    }

    fn swd_settings(&self) -> &SwdSettings {
        &self.swd_settings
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
            ChipType::FT2232H
            | ChipType::FT4232H
            | ChipType::FT2233HP
            | ChipType::FT4233HP
            | ChipType::FT2232HP
            | ChipType::FT4232HP
            | ChipType::FT4232HA => Self {
                buffer_size: 4096,
                max_clock: 30_000,
                has_divide_by_5: true,
            },
            ChipType::FT232H | ChipType::FT233HP | ChipType::FT232HP => Self {
                buffer_size: 1024,
                max_clock: 30_000,
                has_divide_by_5: true,
            },
            ChipType::FT2232C => Self {
                buffer_size: 128,
                max_clock: 6_000,
                has_divide_by_5: false,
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
mod swd_tests {
    use super::*;
    use crate::probe::swd::{
        Direction, Port, SwdTransferError, parse_transfer_response, transfer_io_sequence,
    };

    #[test]
    fn read_idcode_releases_do_and_samples_38_clocks() {
        let items = transfer_io_sequence(Port::Dp, 0, Direction::Read, 0);
        let mut bytes = Vec::new();
        let mut counts = Vec::new();
        for cmd in swd_commands(&items) {
            cmd.encode(&mut bytes);
            cmd.add_captured_bits(&mut counts);
        }
        assert_eq!(
            bytes,
            [
                0x19, 0, 0, 0xa5, // IDCODE request
                0x80, 0, 1, // DO high impedance
                0x28, 3, 0, // four bytes in
                0x2a, 5, // six bits in
                0x80, 2, 3, // DO driven again
            ]
        );
        assert_eq!(counts, [8, 8, 8, 8, 6]);
    }

    #[test]
    fn each_ack_skips_its_own_turnaround_in_a_batch() {
        let mut items = transfer_io_sequence(Port::Dp, 0, Direction::Read, 0);
        let next = items.len();
        items.extend(transfer_io_sequence(Port::Ap, 4, Direction::Write, 0));
        let id = 0x1ba01477u32;
        // First turnaround high, OK, IDCODE, parity and final turnaround.
        let mut captured = bitvec![1, 1, 0, 0];
        captured.extend_from_bitslice(id.view_bits::<Lsb0>());
        captured.push(id.count_ones() % 2 == 1);
        captured.push(false);
        // Second turnaround low, WAIT and final turnaround.
        captured.extend(bits![0, 0, 1, 0, 1].iter().by_vals());
        let reply = swd_response(&items, &captured);
        assert_eq!(
            parse_transfer_response(&reply[8..], Direction::Read),
            Ok(id)
        );
        assert_eq!(
            parse_transfer_response(&reply[next + 8..], Direction::Write),
            Err(SwdTransferError::WaitResponse)
        );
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
