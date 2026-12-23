//! How adapters connect the pins of the FTDI chip.

use serde::{Deserialize, Serialize};

/// The state of the 16 MPSSE pins. The low byte is ADBUS, the high byte is ACBUS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PinState {
    pub level: u16,
    /// A set bit makes the pin an output.
    pub direction: u16,
}

/// The pins of an adapter in SWD mode: SWCLK on ADBUS0, the SWDIO output on ADBUS1 and the SWDIO
/// input on ADBUS2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SwdPins {
    /// The pins while the host drives SWDIO, with SWCLK low.
    pub drive: PinState,
    /// The ADBUS pin that disconnects the SWDIO output from the target while it is high.
    pub swdio_noe: u8,
}

/// The pin connections of an adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PinLayout {
    /// The pins in JTAG mode, with TCK low.
    pub jtag: PinState,
    /// The pins in SWD mode, if the adapter supports it.
    pub swd: Option<SwdPins>,
    /// The ACBUS pin that drives nRESET of the target low while it is low.
    pub nreset_noe: Option<u8>,
}

impl PinLayout {
    /// An adapter that only supports JTAG.
    const fn jtag_only(level: u16, direction: u16) -> Self {
        Self {
            jtag: PinState { level, direction },
            swd: None,
            nreset_noe: None,
        }
    }

    /// Finds the layout of an adapter from its USB descriptors.
    pub fn detect(vendor_id: u16, product_id: u16, product: &str) -> Self {
        match (vendor_id, product_id, product) {
            // Digilent HS3
            (0x0403, 0x6014, "Digilent USB Device") => Self::jtag_only(0x2088, 0x308b),
            // Digilent HS2
            (0x0403, 0x6014, "Digilent Adept USB Device") => Self::jtag_only(0x00e8, 0x60eb),
            // Digilent HS1
            (0x0403, 0x6010, "Digilent Adept USB Device") => Self::jtag_only(0x0088, 0x008b),
            // Built-in Digilent HS1 (on-board)
            (0x0403, 0x6010, "Digilent USB Device") => Self::jtag_only(0x0088, 0x008b),
            // TinCanTools Flyswatter2
            (0x0403, 0x6010, "Flyswatter2") => Self::jtag_only(0x0538, 0x057b),
            // Other devices:
            // TMS starts high
            // TMS, TDO and TCK are outputs
            _ => Self::jtag_only(0x0008, 0x000b),
        }
    }
}

/// The adapters that the driver cannot detect, because they use the USB IDs of the FTDI chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FtdiLayout {
    /// Channel A of the 3CTE debuggerEX with an FT2232H, on the J3 header.
    DebuggerexJ3,
    /// Channel A of the 3CTE debuggerEX with an FT2232H, on the J6/J7 edge connector.
    DebuggerexEdge,
}

// A CPLD on the debuggerEX connects the FT2232H to the target:
//
// ADBUS3     TMS, not connected in SWD mode
// ADBUS4     output buffers, active low
// ADBUS5     SWD mode, 0: the host drives SWDIO, 1: the target drives SWDIO
// ADBUS6     edge connector in JTAG mode: BOOT_PIN, active low. Otherwise the nRESET level, which
//            the CPLD drives.
// ACBUS1, 3  nRESET is low while both are low
// ACBUS0, 2  TRST level, and its output buffer, active low
// ACBUS4     0: SWD, 1: JTAG
// ACBUS5..7  0: J3, 1: edge connector, 7: UART
impl From<FtdiLayout> for PinLayout {
    fn from(layout: FtdiLayout) -> Self {
        let (jtag, swd_drive) = match layout {
            FtdiLayout::DebuggerexJ3 => ((0x1c08, 0xff3b), (0x0c08, 0xff3b)),
            FtdiLayout::DebuggerexEdge => ((0x3c48, 0xff7b), (0x2c08, 0xff3b)),
        };
        let pins = |(level, direction)| PinState { level, direction };
        Self {
            jtag: pins(jtag),
            swd: Some(SwdPins {
                drive: pins(swd_drive),
                swdio_noe: 1 << 5,
            }),
            nreset_noe: Some(1 << 3),
        }
    }
}
