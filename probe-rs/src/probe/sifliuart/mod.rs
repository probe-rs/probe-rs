//! SiFli UART Debug Probe, Only support SiFli chip.
//!
//! `dev://sifli@SERIAL` selects a board by the serial number of its USB to UART bridge, and
//! `dev://sifli@PORT` by its serial port, for example `dev://sifli@COM5`. Use the selector that
//! the probe list shows in an access list or a probe config: these compare selectors as text.
//!
//! Refer to <https://webfile.lovemcu.cn/file/user%20manual/UM5201-SF32LB52x-%E7%94%A8%E6%88%B7%E6%89%8B%E5%86%8C%20V0p81.pdf#153> for specific communication formats

mod arm;

use crate::Error;
use crate::architecture::arm::sequences::ArmDebugSequence;
use crate::architecture::arm::{ArmDebugInterface, ArmError};
use crate::probe::sifliuart::arm::SifliUartArmDebug;
use crate::probe::usb_util::{UsbSerialPort, list_usb_devices, usb_serial_ports};
use crate::probe::{
    DebugProbe, DebugProbeError, DebugProbeInfo, DebugProbeSelector, DeviceAddress,
    ProbeCreationError, ProbeFactory, ProbeTransport, WireProtocol,
    list::{ProbeListItem, device_node_accessibility},
};
use serialport::SerialPort;
use std::io::{BufReader, BufWriter, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, fmt};

const START_WORD: [u8; 2] = [0x7E, 0x79];

const DEFAULT_RECV_TIMEOUT: Duration = Duration::from_secs(3);

const DEFAULT_UART_BAUD: u32 = 1000000;

/// The driver name in a `dev://` selector.
const DRIVER: &str = "sifli";

#[derive(Debug)]
pub(crate) enum SifliUartCommand<'a> {
    Enter,
    Exit,
    MEMRead { addr: u32, len: u16 },
    MEMWrite { addr: u32, data: &'a [u32] },
}

enum SifliUartResponse {
    Enter,
    Exit,
    MEMRead { data: Vec<u8> },
    MEMWrite,
}

impl fmt::Display for SifliUartCommand<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SifliUartCommand::Enter => write!(f, "Enter"),
            SifliUartCommand::Exit => write!(f, "Exit"),
            SifliUartCommand::MEMRead { addr, len } => {
                write!(f, "MEMRead {{ addr: {addr:#X}, len: {len:#X} }}")
            }
            SifliUartCommand::MEMWrite { addr, data } => {
                write!(f, "MEMWrite {{ addr: {addr:#X}, data: [")?;
                for (i, d) in data.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{d:#X}")?;
                }
                write!(f, "] }}")
            }
        }
    }
}

impl fmt::Display for SifliUartResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SifliUartResponse::Enter => write!(f, "Enter"),
            SifliUartResponse::Exit => write!(f, "Exit"),
            SifliUartResponse::MEMRead { data } => {
                write!(f, "MEMRead {{ data: [")?;
                for (i, byte) in data.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{byte:#04X}")?;
                }
                write!(f, "] }}")
            }
            SifliUartResponse::MEMWrite => write!(f, "MEMWrite"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum CommandError {
    ParameterError(std::io::Error),
    // Error(u64),
    // Unsupported(u64),
    ProbeError(std::io::Error),
    // UnsupportedVersion(u64),
}

impl fmt::Display for CommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommandError::ParameterError(e) => write!(f, "ParameterError({e})"),
            // CommandError::Error(e) => write!(f, "Error({})", e),
            // CommandError::Unsupported(e) => write!(f, "Unsupported({})", e),
            CommandError::ProbeError(e) => write!(f, "ProbeError({e})"),
            // CommandError::UnsupportedVersion(e) => write!(f, "UnsupportedVersion({})", e),
        }
    }
}

/// SiFli UART Debug Probe, Only support SiFli chip.
pub struct SifliUart {
    reader: BufReader<Box<dyn Read + Send>>,
    writer: BufWriter<Box<dyn Write + Send>>,
    _serial_port: Box<dyn SerialPort>,
    baud: u32,
}

impl fmt::Debug for SifliUart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SifliUart")
            .field("baud", &self.baud)
            .finish()
    }
}

impl fmt::Display for SifliUart {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "Sifli UART Debug Probe")
    }
}

impl SifliUart {
    /// Create a new SiFli UART Debug Probe.
    pub fn new(
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        port: Box<dyn SerialPort>,
    ) -> Result<Self, DebugProbeError> {
        let reader = BufReader::new(reader);
        let writer = BufWriter::new(writer);

        let probe = SifliUart {
            reader,
            writer,
            baud: DEFAULT_UART_BAUD,
            _serial_port: port,
        };
        Ok(probe)
    }

    fn create_header(len: u16) -> Vec<u8> {
        let mut header = vec![];
        header.extend_from_slice(&START_WORD);
        header.extend_from_slice(&len.to_le_bytes());
        header.push(0x10);
        header.push(0x00);
        header
    }

    fn send(
        writer: &mut BufWriter<Box<dyn Write + Send>>,
        command: &SifliUartCommand,
    ) -> Result<(), CommandError> {
        let mut send_data = vec![];
        match command {
            SifliUartCommand::Enter => {
                let temp = [0x41, 0x54, 0x53, 0x46, 0x33, 0x32, 0x05, 0x21];
                send_data.extend_from_slice(&temp);
            }
            SifliUartCommand::Exit => {
                let temp = [0x41, 0x54, 0x53, 0x46, 0x33, 0x32, 0x18, 0x21];
                send_data.extend_from_slice(&temp);
            }
            SifliUartCommand::MEMRead { addr, len } => {
                send_data.push(0x40);
                send_data.push(0x72);
                send_data.extend_from_slice(&addr.to_le_bytes());
                send_data.extend_from_slice(&len.to_le_bytes());
            }
            SifliUartCommand::MEMWrite { addr, data } => {
                send_data.push(0x40);
                send_data.push(0x77);
                send_data.extend_from_slice(&addr.to_le_bytes());
                send_data.extend_from_slice(&(data.len() as u16).to_le_bytes());
                for d in data.iter() {
                    send_data.extend_from_slice(&d.to_le_bytes());
                }
            }
        }

        let header = Self::create_header(send_data.len() as u16);
        writer
            .write_all(&header)
            .map_err(CommandError::ProbeError)?;
        writer
            .write_all(&send_data)
            .map_err(CommandError::ProbeError)?;
        writer.flush().map_err(CommandError::ProbeError)?;

        Ok(())
    }

    fn recv(
        reader: &mut BufReader<Box<dyn Read + Send>>,
    ) -> Result<SifliUartResponse, CommandError> {
        let start_time = Instant::now();
        let mut buffer = vec![];
        let mut recv_data = vec![];

        loop {
            if start_time.elapsed() >= DEFAULT_RECV_TIMEOUT {
                return Err(CommandError::ParameterError(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Timeout",
                )));
            }

            let mut byte = [0; 1];
            if reader.read_exact(&mut byte).is_err() {
                continue;
            }

            if (byte[0] == START_WORD[0]) || (buffer.len() == 1 && byte[0] == START_WORD[1]) {
                buffer.push(byte[0]);
            } else {
                buffer.clear();
            }
            tracing::info!("Recv buffer: {:?}", buffer);

            if buffer.ends_with(&START_WORD) {
                let err = Err(CommandError::ParameterError(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Invalid frame size",
                )));
                recv_data.clear();
                // Header Length
                let mut temp = [0; 2];
                if reader.read_exact(&mut temp).is_err() {
                    return err;
                }
                let size = u16::from_le_bytes(temp);
                tracing::info!("Recv size: {}", size);

                // Header channel and crc
                if reader.read_exact(&mut temp).is_err() {
                    return err;
                }

                while recv_data.len() < size as usize {
                    if reader.read_exact(&mut byte).is_err() {
                        return err;
                    }
                    recv_data.push(byte[0]);
                    tracing::info!("Recv data: {:?}", recv_data);
                }
                break;
            } else if buffer.len() == 2 {
                buffer.clear();
            }
        }

        if recv_data[recv_data.len() - 1] != 0x06 {
            return Err(CommandError::ParameterError(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Invalid end of frame",
            )));
        }

        match recv_data[0] {
            0xD1 => Ok(SifliUartResponse::Enter),
            0xD0 => Ok(SifliUartResponse::Exit),
            0xD2 => {
                let data = recv_data[1..recv_data.len() - 1].to_vec();
                Ok(SifliUartResponse::MEMRead { data })
            }
            0xD3 => Ok(SifliUartResponse::MEMWrite),
            _ => Err(CommandError::ParameterError(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Invalid frame type",
            ))),
        }
    }

    fn command(&mut self, command: SifliUartCommand) -> Result<SifliUartResponse, CommandError> {
        tracing::info!("Command: {}", command);
        let ret = Self::send(&mut self.writer, &command);
        if let Err(e) = ret {
            tracing::error!("Command send error: {:?}", e);
            return Err(e);
        }

        match command {
            SifliUartCommand::Exit => Ok(SifliUartResponse::Exit),
            _ => Self::recv(&mut self.reader),
        }
    }
}

impl DebugProbe for SifliUart {
    fn get_name(&self) -> &str {
        "Sifli UART Debug Probe"
    }

    fn speed_khz(&self) -> u32 {
        self.baud / 1000
    }

    fn set_speed(&mut self, speed_khz: u32) -> Result<u32, DebugProbeError> {
        self.baud = speed_khz * 1000;

        Ok(speed_khz)
    }

    fn attach(&mut self) -> Result<(), DebugProbeError> {
        let ret = self.command(SifliUartCommand::Enter);
        if let Err(e) = ret {
            tracing::error!("Enter command error: {:?}", e);
            return Err(DebugProbeError::NotAttached);
        }
        Ok(())
    }

    fn detach(&mut self) -> Result<(), Error> {
        let ret = self.command(SifliUartCommand::Exit);
        if let Err(e) = ret {
            tracing::error!("Exit command error: {:?}", e);
            return Err(Error::from(DebugProbeError::Other(
                "Exit command error".to_string(),
            )));
        }
        Ok(())
    }

    fn target_reset(&mut self) -> Result<(), DebugProbeError> {
        todo!()
    }

    fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
        todo!()
    }

    fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
        todo!()
    }

    fn set_reset_line_connected(&mut self, _connected: bool) {
        // The probe has no reset line.
    }

    fn select_protocol(&mut self, protocol: WireProtocol) -> Result<(), DebugProbeError> {
        match protocol {
            WireProtocol::Swd => Ok(()),
            _ => Err(DebugProbeError::UnsupportedProtocol(protocol)),
        }
    }

    fn active_protocol(&self) -> Option<WireProtocol> {
        Some(WireProtocol::Swd)
    }

    fn has_arm_interface(&self) -> bool {
        true
    }

    fn try_get_arm_debug_interface<'probe>(
        self: Box<Self>,
        sequence: Arc<dyn ArmDebugSequence>,
    ) -> Result<Box<dyn ArmDebugInterface + 'probe>, (Box<dyn DebugProbe>, ArmError)> {
        Ok(Box::new(SifliUartArmDebug::new(self, sequence)))
    }

    fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe> {
        self
    }
}

/// A SiFli board, behind a USB to UART bridge.
#[derive(Debug)]
struct Board {
    /// The OS name of the serial port, for example `COM5` or `/dev/ttyUSB0`.
    port_name: String,
    /// The serial number of the USB to UART bridge. Not every bridge has one.
    serial_number: Option<String>,
}

/// Returns the address of `board` in a selector: its serial number, which stays the same after a
/// replug, or the port name if no serial number tells the board apart from the others in `boards`.
fn board_address<'a>(board: &'a Board, boards: &[Board]) -> &'a str {
    let same_serial_number = boards
        .iter()
        .filter(|other| other.serial_number == board.serial_number)
        .count();
    match &board.serial_number {
        Some(serial_number) if same_serial_number == 1 => serial_number,
        _ => &board.port_name,
    }
}

/// Returns the boards that `address` selects, by the port name or the serial number.
fn select_boards<'a>(boards: &'a [Board], address: &str) -> Vec<&'a Board> {
    boards
        .iter()
        .filter(|board| {
            board.port_name == address || board.serial_number.as_deref() == Some(address)
        })
        .collect()
}

/// Returns the address that `selector` gives to this driver.
fn selected_address(selector: &DebugProbeSelector) -> Option<&str> {
    match selector {
        DebugProbeSelector::Device(device) if device.driver == DRIVER => Some(&device.address),
        _ => None,
    }
}

fn list_item(board: &Board, address: &str) -> ProbeListItem {
    ProbeListItem {
        info: DebugProbeInfo::with_transport(
            "Sifli uart debug probe",
            ProbeTransport::Device(DeviceAddress {
                driver: DRIVER.to_string(),
                address: address.to_string(),
            }),
            &SifliUartFactory,
        ),
        // The SiFli probe is accessed over a serial port; check that node, not usbfs.
        accessibility: device_node_accessibility(&board.port_name),
    }
}

/// Lists the boards that `address` selects.
fn selected_items(boards: &[Board], address: &str) -> Vec<ProbeListItem> {
    match select_boards(boards, address).as_slice() {
        // Keep the address of the selector, because access lists compare it.
        [board] => vec![list_item(board, address)],
        selected => selected
            .iter()
            .map(|board| list_item(board, &board.port_name))
            .collect(),
    }
}

/// Factory for creating [`SifliUart`] probes.
#[derive(Debug)]
pub struct SifliUartFactory;

impl SifliUartFactory {
    fn is_sifli_uart(port: &UsbSerialPort) -> bool {
        env::var("SIFLI_UART_DEBUG").is_ok()
            || port
                .info
                .product
                .as_ref()
                .is_some_and(|product| product.to_lowercase().contains("sifli"))
    }

    /// Lists the serial ports of the SiFli boards.
    fn boards() -> Result<Vec<Board>, serialport::Error> {
        let mut ports = usb_serial_ports()?;
        ports.retain(Self::is_sifli_uart);

        // Without the devices, the port names still select the boards.
        let devices: Vec<_> = list_usb_devices()
            .map(Iterator::collect)
            .unwrap_or_default();
        let boards = ports
            .into_iter()
            .map(|port| Board {
                serial_number: port.device_serial_number(&devices),
                port_name: port.port_name,
            })
            .collect();
        Ok(boards)
    }

    fn open_port(&self, port_name: &str) -> Result<Box<dyn DebugProbe>, DebugProbeError> {
        let mut port = serialport::new(port_name, DEFAULT_UART_BAUD)
            .dtr_on_open(false)
            .timeout(Duration::from_secs(3))
            .open()
            .map_err(|_| {
                DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::CouldNotOpen)
            })?;
        port.write_data_terminal_ready(false).map_err(|_| {
            DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::CouldNotOpen)
        })?;
        port.write_request_to_send(false).map_err(|_| {
            DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::CouldNotOpen)
        })?;

        let reader = port.try_clone().map_err(|_| {
            DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::CouldNotOpen)
        })?;
        let writer = reader.try_clone().map_err(|_| {
            DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::CouldNotOpen)
        })?;

        SifliUart::new(Box::new(reader), Box::new(writer), port)
            .map(|probe| Box::new(probe) as Box<dyn DebugProbe>)
    }
}

impl std::fmt::Display for SifliUartFactory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SifliUart")
    }
}

impl ProbeFactory for SifliUartFactory {
    fn open(&self, selector: &DebugProbeSelector) -> Result<Box<dyn DebugProbe>, DebugProbeError> {
        let Some(address) = selected_address(selector) else {
            return Err(DebugProbeError::ProbeCouldNotBeCreated(
                ProbeCreationError::NotFound,
            ));
        };
        let Ok(boards) = Self::boards() else {
            return Err(DebugProbeError::ProbeCouldNotBeCreated(
                ProbeCreationError::CouldNotOpen,
            ));
        };

        match select_boards(&boards, address).as_slice() {
            [board] => self.open_port(&board.port_name),
            [] => Err(DebugProbeError::ProbeCouldNotBeCreated(
                ProbeCreationError::NotFound,
            )),
            _ => Err(DebugProbeError::ProbeCouldNotBeCreated(
                ProbeCreationError::Other(
                    "Several SiFli boards have this serial number. Select the board by its serial port, as in dev://sifli@COM5.",
                ),
            )),
        }
    }

    fn list_probes(&self) -> Vec<ProbeListItem> {
        let boards = Self::boards().unwrap_or_default();
        boards
            .iter()
            .map(|board| list_item(board, board_address(board, &boards)))
            .collect()
    }

    fn list_probes_filtered(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
        let Some(selector) = selector else {
            return self.list_probes();
        };
        let Some(address) = selected_address(selector) else {
            return vec![];
        };

        let boards = Self::boards().unwrap_or_default();
        selected_items(&boards, address)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board(port_name: &str, serial_number: Option<&str>) -> Board {
        Board {
            port_name: port_name.to_string(),
            serial_number: serial_number.map(str::to_string),
        }
    }

    #[test]
    fn address_is_the_serial_number_if_it_names_one_board() {
        let boards = [
            board("COM1", Some("A")),
            board("COM2", Some("B")),
            board("COM3", Some("B")),
            board("COM4", None),
        ];

        let addresses = boards.each_ref().map(|board| board_address(board, &boards));

        assert_eq!(addresses, ["A", "COM2", "COM3", "COM4"]);
    }

    #[test]
    fn serial_number_and_port_name_select_a_board() {
        let boards = [
            board("COM1", Some("A")),
            board("COM2", Some("B")),
            board("COM3", Some("B")),
            board("COM4", None),
        ];
        let select = |address| -> Vec<&str> {
            select_boards(&boards, address)
                .into_iter()
                .map(|board| board.port_name.as_str())
                .collect()
        };

        assert_eq!(select("A"), ["COM1"]);
        assert_eq!(select("COM1"), ["COM1"]);
        assert_eq!(select("B"), ["COM2", "COM3"]);
        assert_eq!(select("COM4"), ["COM4"]);
        assert!(select("COM5").is_empty());
    }

    #[test]
    fn filtered_list_keeps_the_address_of_the_selector() {
        let boards = [
            board("COM1", Some("A")),
            board("COM2", Some("B")),
            board("COM3", Some("B")),
        ];
        let list = |address| -> Vec<String> {
            selected_items(&boards, address)
                .iter()
                .map(|item| item.info.transport.to_string())
                .collect()
        };

        assert_eq!(list("COM1"), ["dev://sifli@COM1"]);
        assert_eq!(list("A"), ["dev://sifli@A"]);
        assert_eq!(list("B"), ["dev://sifli@COM2", "dev://sifli@COM3"]);
    }

    #[test]
    fn only_a_selector_of_this_driver_gives_an_address() {
        let address = |selector: &str| {
            let selector = selector.parse().unwrap();
            selected_address(&selector).map(str::to_string)
        };

        assert_eq!(address("dev://sifli@COM5").as_deref(), Some("COM5"));
        assert_eq!(address("dev://spidev@COM5"), None);
        assert_eq!(address("1a86:55d3:COM5"), None);
    }
}
