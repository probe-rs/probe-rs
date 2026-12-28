//! SWD on the MPSSE.
//!
//! The MPSSE clocks SWCLK on D0. It sends on D1 (DO) and samples on D2 (DI), so the adapter joins
//! the two into SWDIO. The circuit for this differs between adapters.

use std::{collections::BTreeMap, str::FromStr};

use bitvec::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::probe::{BitSequence, IoSequenceItem, ProbeError};

use super::command_compacter::{Command, PinBank};

const DO: u16 = 1 << 1;

/// SWD needs the wiring of the adapter: set `swd` in the `ftdi` driver settings of the probe.
#[derive(Debug, thiserror::Error, docsplay::Display)]
pub struct SwdNotConfigured;

impl ProbeError for SwdNotConfigured {}

/// How an FTDI adapter connects the pins of the chip to SWDIO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FtdiSwdConfig {
    /// The circuit that joins DO and DI into SWDIO.
    pub wiring: SwdioWiring,
    /// Pins that keep a fixed level in SWD mode, for example to select SWD or to release the reset
    /// line. All other GPIOs are inputs.
    #[serde(default)]
    pub pins: BTreeMap<FtdiPin, PinLevel>,
}

/// The circuit that joins DO (D1) and DI (D2) into SWDIO.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
pub enum SwdioWiring {
    /// DO and DI both connect to SWDIO. DO is an input while the target drives SWDIO.
    Direct,
    /// DO connects to SWDIO through a series resistor, and DI connects directly. The target
    /// overrides DO through the resistor.
    Resistor,
    /// DO drives SWDIO through a buffer, which is off while the target drives SWDIO.
    Buffer {
        /// The pin that enables the buffer.
        enable: FtdiPin,
        /// The level of `enable` that turns the buffer on.
        active: PinLevel,
    },
}

/// The level of a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PinLevel {
    /// Low.
    Low,
    /// High.
    High,
}

/// A GPIO of an MPSSE channel: `d3` to `d7` (ADBUS3 to ADBUS7 on channel A), or `c0` to `c7`
/// (ACBUS0 to ACBUS7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FtdiPin {
    /// The bit of the pin in the 16-bit pin state. The C pins are the high byte.
    bit: u8,
}

impl FtdiPin {
    pub(super) fn mask(self) -> u16 {
        1 << self.bit
    }
}

impl FromStr for FtdiPin {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bit = match s.to_ascii_lowercase().as_bytes() {
            [b'd', digit @ b'3'..=b'7'] => digit - b'0',
            [b'c', digit @ b'0'..=b'7'] => digit - b'0' + 8,
            _ => {
                return Err(format!(
                    "invalid pin `{s}`, expected `d3` to `d7` or `c0` to `c7`"
                ));
            }
        };
        Ok(Self { bit })
    }
}

impl std::fmt::Display for FtdiPin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bank = if self.bit < 8 { 'd' } else { 'c' };
        write!(f, "{bank}{}", self.bit % 8)
    }
}

impl Serialize for FtdiPin {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for FtdiPin {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl FtdiSwdConfig {
    /// The pin that enables the SWDIO buffer.
    fn enable(&self) -> Option<FtdiPin> {
        match self.wiring {
            SwdioWiring::Buffer { enable, .. } => Some(enable),
            SwdioWiring::Direct | SwdioWiring::Resistor => None,
        }
    }

    pub(super) fn uses(&self, pin: FtdiPin) -> bool {
        self.enable() == Some(pin) || self.pins.contains_key(&pin)
    }

    /// Checks the pins against `available`, the mask of the pins that the chip has.
    pub(super) fn check(&self, available: u16) -> Result<(), String> {
        let enable = self.enable();
        if let Some(enable) = enable
            && self.pins.contains_key(&enable)
        {
            return Err(format!(
                "The pin {enable} enables the SWDIO buffer, so `pins` cannot set it"
            ));
        }
        for pin in self.pins.keys().copied().chain(enable) {
            if pin.mask() & available == 0 {
                return Err(format!("The FTDI chip has no pin {pin}"));
            }
        }
        Ok(())
    }
}

/// The levels and directions of the 16 pins of a channel. A set direction bit is an output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PinState {
    pub level: u16,
    pub direction: u16,
}

impl PinState {
    pub fn drive(&mut self, pin: FtdiPin, high: bool) {
        self.direction |= pin.mask();
        if high {
            self.level |= pin.mask();
        } else {
            self.level &= !pin.mask();
        }
    }

    pub fn release(&mut self, pin: FtdiPin) {
        self.direction &= !pin.mask();
    }

    /// The commands that change the pins from `self` to `to`.
    fn change_to(self, to: Self) -> impl Iterator<Item = Command> {
        let [d_from, c_from] = self.banks();
        let [d_to, c_to] = to.banks();
        [(PinBank::D, d_from, d_to), (PinBank::C, c_from, c_to)]
            .into_iter()
            .filter(|(_, from, to)| from != to)
            .map(|(bank, _, (level, direction))| Command::SetPins {
                bank,
                level,
                direction,
            })
    }

    fn banks(self) -> [(u8, u8); 2] {
        let [d_level, c_level] = self.level.to_le_bytes();
        let [d_direction, c_direction] = self.direction.to_le_bytes();
        [(d_level, d_direction), (c_level, c_direction)]
    }
}

/// The pin states of an SWD session.
#[derive(Debug, Clone, Copy)]
pub(super) struct SwdPins {
    /// The adapter drives SWDIO. SWCLK is low.
    pub drive: PinState,
    /// The target drives SWDIO. SWCLK is low.
    pub release: PinState,
}

impl From<&FtdiSwdConfig> for SwdPins {
    fn from(config: &FtdiSwdConfig) -> Self {
        let mut drive = PinState {
            level: DO,
            // SWCLK is D0.
            direction: 1 | DO,
        };
        for (pin, level) in &config.pins {
            drive.drive(*pin, *level == PinLevel::High);
        }

        let mut release = drive;
        match config.wiring {
            SwdioWiring::Direct => release.direction &= !DO,
            SwdioWiring::Resistor => {}
            SwdioWiring::Buffer { enable, active } => {
                drive.drive(enable, active == PinLevel::High);
                release.drive(enable, active == PinLevel::Low);
            }
        }

        Self { drive, release }
    }
}

impl SwdPins {
    /// Encodes `items`. The pins are in the `drive` state after the commands.
    pub fn encode(&self, items: &[IoSequenceItem]) -> Vec<Command> {
        // A transfer that failed can leave SWDIO released.
        let mut commands: Vec<_> = self.release.change_to(self.drive).collect();
        for run in items.chunk_by(|a, b| is_input(a) == is_input(b)) {
            if is_input(&run[0]) {
                commands.extend(self.drive.change_to(self.release));
                commands.push(Command::ClockIn {
                    bit_count: run.len(),
                });
                commands.extend(self.release.change_to(self.drive));
            } else {
                let mut bits = BitSequence::with_capacity(run.len());
                for item in run {
                    bits.push(*item == IoSequenceItem::Output(true));
                }
                commands.extend(Command::encode_tdi_exchange(&bits, false, false));
            }
        }
        commands
    }
}

fn is_input(item: &IoSequenceItem) -> bool {
    *item == IoSequenceItem::Input
}

/// Returns one level for each item, from the `captured` levels of the inputs.
pub(super) fn align_response(items: &[IoSequenceItem], captured: &BitSlice) -> Vec<bool> {
    // The MPSSE samples on the rising edge, and the target changes SWDIO after it. The level that
    // the target sets in one clock is therefore in the sample of the next clock. The first sample
    // of a run is the turnaround, with no driver on the line.
    let mut response = vec![false; items.len()];
    let inputs = items
        .iter()
        .enumerate()
        .filter(|(_, item)| is_input(item))
        .map(|(index, _)| index);
    for (index, level) in inputs.zip(captured.iter().by_vals()) {
        if index > 0 && is_input(&items[index - 1]) {
            response[index - 1] = level;
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::swd::{
        Direction, Port, SwdTransferError, parse_transfer_response, transfer_io_sequence,
    };

    const KT_LINK: &str = r#"{
        "wiring": { "buffer": { "enable": "c4", "active": "low" } },
        "pins": {
            "d3": "high", "d4": "low", "d5": "low",
            "c0": "low", "c1": "low", "c2": "high", "c3": "high",
            "c5": "high", "c6": "low", "c7": "high"
        }
    }"#;

    fn config(json: &str) -> FtdiSwdConfig {
        serde_json::from_str(json).unwrap()
    }

    fn encode(json: &str, items: &[IoSequenceItem]) -> (Vec<u8>, Vec<usize>) {
        let mut bytes = Vec::new();
        let mut counts = Vec::new();
        for command in SwdPins::from(&config(json)).encode(items) {
            let start = bytes.len();
            command.encode(&mut bytes);
            assert_eq!(bytes.len() - start, command.len());
            command.add_captured_bits(&mut counts);
        }
        (bytes, counts)
    }

    #[test]
    fn each_wiring_releases_swdio_for_a_read() {
        let read = transfer_io_sequence(Port::Dp, 0, Direction::Read, 0);
        let request = [0x19, 0, 0, 0xa5];
        // Four bytes and six bits.
        let clock_in = [0x28, 3, 0, 0x2a, 5];

        let cases: [(&str, &[u8], &[u8]); 3] = [
            // DO changes to an input and back.
            (
                r#"{ "wiring": "direct" }"#,
                &[0x80, 0x02, 0x01],
                &[0x80, 0x02, 0x03],
            ),
            (r#"{ "wiring": "resistor" }"#, &[], &[]),
            // Only C4 changes.
            (KT_LINK, &[0x82, 0xbc, 0xff], &[0x82, 0xac, 0xff]),
        ];
        for (json, release, drive) in cases {
            let (bytes, counts) = encode(json, &read);
            assert_eq!(
                bytes,
                [drive, &request, release, &clock_in, drive].concat(),
                "{json}"
            );
            assert_eq!(counts, [8, 8, 8, 8, 6], "{json}");
        }
    }

    #[test]
    fn a_write_drives_swdio_again_for_the_data() {
        let write = transfer_io_sequence(Port::Dp, 0, Direction::Write, 0x8000_0001);
        let (bytes, counts) = encode(r#"{ "wiring": "direct" }"#, &write);
        assert_eq!(
            bytes,
            [
                0x80, 0x02, 0x03, // drive
                0x19, 0, 0, 0x81, // request
                0x80, 0x02, 0x01, // release
                0x2a, 4, // turnaround, ACK, turnaround
                0x80, 0x02, 0x03, // drive
                0x19, 3, 0, 0x01, 0, 0, 0x80, // data
                0x1b, 0, 0, // parity
            ]
        );
        assert_eq!(counts, [5]);
    }

    #[test]
    fn fixed_pins_are_outputs_from_the_start() {
        let drive = SwdPins::from(&config(KT_LINK)).drive;
        // The OpenOCD layout of this adapter, with SWD_EN and SWDIO_OE set and DO high.
        assert_eq!(
            drive,
            PinState {
                level: 0xac0a,
                direction: 0xff3b
            }
        );
    }

    #[test]
    fn each_ack_skips_its_own_turnaround_in_a_batch() {
        let mut items = transfer_io_sequence(Port::Dp, 0, Direction::Read, 0);
        let next = items.len();
        items.extend(transfer_io_sequence(Port::Ap, 4, Direction::Write, 0));

        let id = 0x1ba0_1477u32;
        // Turnaround, OK, data, parity, turnaround.
        let mut captured = bitvec![1, 1, 0, 0];
        captured.extend_from_bitslice(id.view_bits::<Lsb0>());
        captured.push(id.count_ones() % 2 == 1);
        captured.push(false);
        // Turnaround, WAIT, turnaround.
        captured.extend_from_bitslice(bits![0, 0, 1, 0, 1]);

        let response = align_response(&items, &captured);
        assert_eq!(
            parse_transfer_response(&response[8..], Direction::Read),
            Ok(id)
        );
        assert_eq!(
            parse_transfer_response(&response[next + 8..], Direction::Write),
            Err(SwdTransferError::WaitResponse)
        );
    }

    #[test]
    fn pins_that_the_config_cannot_use_are_rejected() {
        const NO_C_PINS: u16 = 0x00ff;

        assert!(config(KT_LINK).check(0xffff).is_ok());
        assert!(config(KT_LINK).check(NO_C_PINS).is_err());
        let enable_is_fixed = r#"{
            "wiring": { "buffer": { "enable": "d3", "active": "high" } },
            "pins": { "d3": "low" }
        }"#;
        assert!(config(enable_is_fixed).check(0xffff).is_err());
    }
}
