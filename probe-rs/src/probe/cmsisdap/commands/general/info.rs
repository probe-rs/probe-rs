#![allow(dead_code)]
use super::super::{CommandId, Request, SendError};

use scroll::{LE, Pread};

macro_rules! info_command {
    ($id:expr, $name:ident, $response_type:ty) => {
        #[derive(Clone, Default, Debug)]
        pub struct $name {}

        impl Request for $name {
            fn command(&self) -> CommandId {
                CommandId::Info
            }

            type Response = $response_type;

            fn to_bytes(&self, buffer: &mut [u8]) -> Result<usize, SendError> {
                buffer[0] = $id;
                Ok(1)
            }

            fn parse_response(&self, buffer: &[u8]) -> Result<Self::Response, SendError> {
                ParseFromResponse::from_response(buffer)
            }
        }
    };
}

info_command!(0x01, VendorCommand, Option<String>);

info_command!(0x02, ProductIdCommand, Option<String>);

info_command!(0x03, SerialNumberCommand, Option<String>);

info_command!(0x04, FirmwareVersionCommand, Option<String>);

info_command!(0x05, TargetDeviceVendorCommand, Option<String>);

info_command!(0x06, TargetDeviceNameCommand, Option<String>);

info_command!(0x07, TargetBoardVendorCommand, Option<String>);

info_command!(0x08, TargetBoardNameCommand, Option<String>);

info_command!(0x09, ProductFirmwareVersionCommand, Option<String>);

info_command!(0xF0, CapabilitiesCommand, Capabilities);

#[derive(Copy, Clone, Debug)]
pub struct TestDomainTimeCommand {}

impl Request for TestDomainTimeCommand {
    fn command(&self) -> CommandId {
        CommandId::Info
    }

    type Response = u32;

    fn to_bytes(&self, buffer: &mut [u8]) -> Result<usize, SendError> {
        buffer[0] = 0xF1;
        Ok(1)
    }
    fn parse_response(&self, buffer: &[u8]) -> Result<Self::Response, SendError> {
        if buffer[0] == 0x08 {
            let res = buffer
                .pread_with::<u32>(1, LE)
                .map_err(|_| SendError::NotEnoughData)?;
            Ok(res)
        } else {
            Err(SendError::UnexpectedAnswer)
        }
    }
}

/// Asks whether `DAP_Connect` takes the cJTAG port, which is not part of CMSIS-DAP.
///
/// The CherryDAP firmware says so in bit 1 of the second Capabilities byte. CMSIS-DAP reserves
/// that bit, so the answer holds only for a probe that is known to run CherryDAP.
#[derive(Copy, Clone, Debug)]
pub struct CherryDapCjtagCommand {}

impl Request for CherryDapCjtagCommand {
    fn command(&self) -> CommandId {
        CommandId::Info
    }

    type Response = bool;

    fn to_bytes(&self, buffer: &mut [u8]) -> Result<usize, SendError> {
        buffer[0] = 0xF0;
        Ok(1)
    }

    fn parse_response(&self, buffer: &[u8]) -> Result<Self::Response, SendError> {
        Ok(matches!(buffer, [length, _, info1, ..] if *length >= 2 && info1 & 0x02 != 0))
    }
}

info_command!(0xFB, UartReceiveBufferSizeCommand, u32);
info_command!(0xFC, UartTransmitBufferSizeCommand, u32);
info_command!(0xFD, SWOTraceBufferSizeCommand, u32);
info_command!(0xFE, PacketCountCommand, u8);
info_command!(0xFF, PacketSizeCommand, u16);

trait ParseFromResponse: Sized {
    fn from_response(buffer: &[u8]) -> Result<Self, SendError>;
}

impl ParseFromResponse for Option<String> {
    /// The string after the length byte. The length counts the zero terminator, which is dropped.
    /// A length of zero means the probe has no such information, which is not an empty string: that
    /// has a length of one.
    fn from_response(mut buffer: &[u8]) -> Result<Self, SendError> {
        let len = usize::from(*buffer.split_off_first().ok_or(SendError::NotEnoughData)?);
        if len == 0 {
            return Ok(None);
        }
        let bytes = buffer.get(..len).ok_or(SendError::NotEnoughData)?;
        let string = std::str::from_utf8(bytes)?.trim_end_matches('\0');
        Ok(Some(string.to_owned()))
    }
}

impl ParseFromResponse for u8 {
    fn from_response(buffer: &[u8]) -> Result<Self, SendError> {
        if buffer.first() != Some(&1) {
            Err(SendError::UnexpectedAnswer)
        } else {
            buffer
                .pread_with(1, LE)
                .map_err(|_| SendError::NotEnoughData)
        }
    }
}

impl ParseFromResponse for u16 {
    fn from_response(buffer: &[u8]) -> Result<Self, SendError> {
        if buffer.first() != Some(&2) {
            Err(SendError::UnexpectedAnswer)
        } else {
            buffer
                .pread_with(1, LE)
                .map_err(|_| SendError::NotEnoughData)
        }
    }
}

impl ParseFromResponse for u32 {
    fn from_response(buffer: &[u8]) -> Result<Self, SendError> {
        if buffer.first() != Some(&4) {
            Err(SendError::UnexpectedAnswer)
        } else {
            buffer
                .pread_with(1, LE)
                .map_err(|_| SendError::NotEnoughData)
        }
    }
}

/// What the probe implements, from `DAP_Info` Capabilities (0xF0).
#[derive(Copy, Clone, Debug, Default)]
pub struct Capabilities {
    /// The Serial Wire Debug commands.
    pub swd_implemented: bool,
    /// The JTAG commands.
    pub jtag_implemented: bool,
    /// SWO capture in UART mode.
    pub swo_uart_implemented: bool,
    /// SWO capture in Manchester mode.
    pub swo_manchester_implemented: bool,
    /// `DAP_ExecuteCommands` and `DAP_QueueCommands`.
    pub atomic_commands_implemented: bool,
    /// The test domain timer.
    pub test_domain_timer_implemented: bool,
    /// SWO streaming trace.
    pub swo_streaming_trace_implemented: bool,
    /// A UART communication port, through the `DAP_UART_*` commands.
    pub uart_communication_port_implemented: bool,
    /// A UART communication port as a USB COM port.
    pub usb_com_port_implemented: bool,
}

impl ParseFromResponse for Capabilities {
    fn from_response(buffer: &[u8]) -> Result<Self, SendError> {
        // This response can contain two info bytes.
        // As described by https://arm-software.github.io/CMSIS-DAP/latest/group__DAP__Info.html
        if buffer[0] > 0 {
            let capabilities = Capabilities {
                swd_implemented: buffer[1] & 0x01 > 0,
                jtag_implemented: buffer[1] & 0x02 > 0,
                swo_uart_implemented: buffer[1] & 0x04 > 0,
                swo_manchester_implemented: buffer[1] & 0x08 > 0,
                atomic_commands_implemented: buffer[1] & 0x10 > 0,
                test_domain_timer_implemented: buffer[1] & 0x20 > 0,
                swo_streaming_trace_implemented: buffer[1] & 0x40 > 0,
                uart_communication_port_implemented: buffer[1] & 0x80 > 0,
                usb_com_port_implemented: if buffer[0] >= 2 {
                    buffer[2] & (1 << 0) != 0
                } else {
                    false
                },
            };

            Ok(capabilities)
        } else {
            Err(SendError::UnexpectedAnswer)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_string_loses_its_terminator() {
        let vendor = VendorCommand {};
        assert_eq!(
            vendor.parse_response(b"\x04ARM\0").unwrap().as_deref(),
            Some("ARM")
        );
        assert_eq!(vendor.parse_response(&[0]).unwrap(), None);
        assert_eq!(vendor.parse_response(&[1, 0]).unwrap().as_deref(), Some(""));
        assert!(matches!(
            vendor.parse_response(b"\x09ARM\0"),
            Err(SendError::NotEnoughData)
        ));
        assert!(matches!(
            vendor.parse_response(&[]),
            Err(SendError::NotEnoughData)
        ));
    }

    #[test]
    fn the_cherrydap_cjtag_bit_is_in_the_second_info_byte() {
        let cjtag = CherryDapCjtagCommand {};
        assert!(cjtag.parse_response(&[0x02, 0x13, 0x02]).unwrap());
        // With one info byte, what follows it is not part of the answer.
        assert!(!cjtag.parse_response(&[0x01, 0x13, 0x02]).unwrap());
    }

    #[test]
    fn a_short_reply_is_an_error() {
        let packet_size = PacketSizeCommand {};
        assert!(matches!(
            packet_size.parse_response(&[]),
            Err(SendError::UnexpectedAnswer)
        ));
        assert!(matches!(
            packet_size.parse_response(&[0x02, 0x40]),
            Err(SendError::NotEnoughData)
        ));
    }
}
