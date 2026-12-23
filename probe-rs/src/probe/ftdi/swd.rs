//! SWD bit sequences on the MPSSE.

use bitvec::prelude::*;

use super::{command_compacter::Command, layout::SwdPins};
use crate::probe::{BitSequence, IoSequenceItem};

/// Splits `items` where the direction of SWDIO changes.
fn runs(items: &[IoSequenceItem]) -> impl Iterator<Item = &[IoSequenceItem]> {
    items.chunk_by(|a, b| is_input(a) == is_input(b))
}

fn is_input(item: &IoSequenceItem) -> bool {
    matches!(item, IoSequenceItem::Input)
}

/// Encodes an SWDIO sequence. The host drives SWDIO before and after it.
pub(super) fn encode(items: &[IoSequenceItem], pins: &SwdPins) -> Vec<Command> {
    let [level, _] = pins.drive.level.to_le_bytes();
    let [direction, _] = pins.drive.direction.to_le_bytes();

    let mut commands = Vec::new();
    for run in runs(items) {
        if is_input(&run[0]) {
            commands.push(Command::SetLowPins {
                level: level | pins.swdio_noe,
                direction,
            });
            commands.push(Command::ReadBits {
                bit_count: run.len(),
            });
            commands.push(Command::SetLowPins { level, direction });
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

/// Returns the SWDIO level of each item, from the bits that the commands of [`encode`] captured.
///
/// The level of an input is the level after the rising SWCLK edge of its clock, where the target
/// drives the next bit. The MPSSE samples at the edge itself, and gets that level with the next
/// clock. No sample follows the last input, but it is always the turnaround of an SWD transfer.
pub(super) fn decode(items: &[IoSequenceItem], mut captured: &BitSlice) -> Vec<bool> {
    let mut levels = Vec::with_capacity(items.len());
    for run in runs(items) {
        if is_input(&run[0]) {
            let (samples, rest) = captured.split_at(run.len());
            levels.extend(samples[1..].iter().by_vals());
            levels.push(true);
            captured = rest;
        } else {
            levels.extend(run.iter().map(|item| *item == IoSequenceItem::Output(true)));
        }
    }
    levels
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::probe::{
        Port, SwdTransferError,
        ftdi::layout::{FtdiLayout, PinLayout},
        swd::{Direction, parse_transfer_response, transfer_io_sequence},
    };

    const OK: u8 = 0b001;
    const WAIT: u8 = 0b010;
    const READ_DATA: u32 = 0x8765_4321;

    /// An SW-DP. It samples SWDIO on a rising SWCLK edge, and then changes its own output.
    #[derive(Default)]
    struct Target {
        /// The ACK of each transfer. The target does not respond without one.
        acks: VecDeque<u8>,
        /// The clocks since the start bit, with the level of SWDIO.
        transfer: Vec<bool>,
        /// The output levels for the next clocks. `None` does not drive SWDIO.
        output: VecDeque<Option<bool>>,
        drives: Option<bool>,
        written: Vec<u32>,
    }

    impl Target {
        fn rising_edge(&mut self, swdio: bool) {
            if !self.transfer.is_empty() || swdio {
                self.transfer.push(swdio);
            }
            if self.transfer.len() == 8 {
                self.respond();
                // The target drives the ACK after the turnaround clock.
                self.drives = None;
                return;
            }
            self.drives = self.output.pop_front().flatten();

            // Request, turnaround, ACK, turnaround, data, parity
            let is_write = self.transfer.get(2) == Some(&false);
            if self.transfer.len() == 8 + 1 + 3 + 1 + 32 + 1 && is_write {
                let data = self.transfer[13..45].iter().rev();
                self.written
                    .push(data.fold(0, |word, bit| word << 1 | u32::from(*bit)));
            }
            if self.transfer.len() == 8 + 1 + 3 + 32 + 1 + 1 {
                self.transfer.clear();
            }
        }

        fn respond(&mut self) {
            let Some(ack) = self.acks.pop_front() else {
                return;
            };
            let mut bits = |value: u32, count: usize| {
                self.output
                    .extend((0..count).map(|bit| Some(value >> bit & 1 == 1)));
            };
            bits(ack.into(), 3);
            if ack == OK && self.transfer[2] {
                bits(READ_DATA, 32);
                bits(READ_DATA.count_ones() % 2, 1);
            }
        }
    }

    /// Runs the MPSSE commands on the debuggerEX, and returns the bytes that the MPSSE captures.
    fn run_mpsse(commands: &[u8], pins: &SwdPins, target: &mut Target) -> Vec<u8> {
        let mut replies = Vec::new();
        let mut host_drives = true;
        let mut output = false;
        let mut commands = commands.iter().copied();
        let mut next = || commands.next();

        while let Some(opcode) = next() {
            let mut byte = || next().unwrap();
            let (bit_counts, writes): (Vec<u8>, bool) = match opcode {
                0x80 => {
                    let level = byte();
                    assert_eq!(level & 1, 0, "a pin change must not clock SWCLK");
                    assert_eq!(u16::from(byte()), pins.drive.direction & 0xff);
                    host_drives = level & pins.swdio_noe == 0;
                    continue;
                }
                0x19 | 0x28 => {
                    let count = u16::from_le_bytes([byte(), byte()]) as usize + 1;
                    (vec![8; count], opcode == 0x19)
                }
                0x1b | 0x2a => (vec![byte() + 1], opcode == 0x1b),
                _ => panic!("unexpected MPSSE opcode {opcode:#x}"),
            };
            for bit_count in bit_counts {
                let data = if writes { byte() } else { 0 };
                let mut captured = 0;
                for bit in 0..bit_count {
                    if writes {
                        output = data >> bit & 1 == 1;
                    }
                    assert!(
                        !(host_drives && target.drives.is_some()),
                        "the host and the target drive SWDIO"
                    );
                    let swdio = if host_drives {
                        output
                    } else {
                        target.drives.unwrap_or(true)
                    };
                    captured = captured >> 1 | u8::from(swdio) << 7;
                    target.rising_edge(swdio);
                }
                if !writes {
                    replies.push(captured);
                }
            }
        }
        replies
    }

    /// Runs the transfers in one sequence, with idle clocks after each one.
    fn transfer(
        target: &mut Target,
        transfers: &[(Direction, u32)],
    ) -> Vec<Result<u32, SwdTransferError>> {
        let pins = PinLayout::from(FtdiLayout::DebuggerexJ3).swd.unwrap();

        let mut items = Vec::new();
        let mut offsets = Vec::new();
        for (direction, data) in transfers {
            offsets.push(items.len());
            items.extend(transfer_io_sequence(Port::Dp, 0, *direction, *data));
            items.extend([IoSequenceItem::Output(false); 8]);
        }

        let mut bytes = Vec::new();
        let mut bit_counts = Vec::new();
        for command in encode(&items, &pins) {
            command.encode(&mut bytes);
            command.add_captured_bits(&mut bit_counts);
        }
        let replies = run_mpsse(&bytes, &pins, target);
        assert_eq!(replies.len(), bit_counts.len());

        let mut captured = BitVec::new();
        for (reply, count) in replies.into_iter().zip(bit_counts) {
            let bits = reply >> (8 - count);
            captured.extend_from_bitslice(&bits.view_bits::<Lsb0>()[..count]);
        }

        let levels = decode(&items, &captured);
        assert_eq!(levels.len(), items.len());
        offsets
            .into_iter()
            .zip(transfers)
            .map(|(offset, (direction, _))| {
                parse_transfer_response(&levels[offset + 8..], *direction)
            })
            .collect()
    }

    #[test]
    fn transfers_in_one_sequence() {
        let mut target = Target {
            acks: [OK, OK, OK].into(),
            ..Default::default()
        };
        let results = transfer(
            &mut target,
            &[
                (Direction::Read, 0),
                (Direction::Write, 0x9234_5678),
                (Direction::Read, 0),
            ],
        );
        assert_eq!(results, [Ok(READ_DATA), Ok(0), Ok(READ_DATA)]);
        assert_eq!(target.written, [0x9234_5678]);
    }

    #[test]
    fn wait_response() {
        for direction in [Direction::Read, Direction::Write] {
            let mut target = Target {
                acks: [WAIT].into(),
                ..Default::default()
            };
            assert_eq!(
                transfer(&mut target, &[(direction, 0)]),
                [Err(SwdTransferError::WaitResponse)]
            );
        }
    }

    #[test]
    fn no_target() {
        assert_eq!(
            transfer(&mut Target::default(), &[(Direction::Read, 0)]),
            [Err(SwdTransferError::NoAcknowledge)]
        );
    }
}
