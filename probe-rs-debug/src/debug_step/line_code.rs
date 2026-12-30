//! The instructions of a source line, and the addresses where execution can leave them.
//!
//! A step through a line single-steps only where it has to: it runs the core to the instructions
//! that can go anywhere, such as calls and returns, and to the addresses outside the line that
//! the other instructions go to. The decoders find these from the program in the ELF file. They
//! know only the control flow of an instruction and its length, not what it computes.

use crate::DebugInfo;
use probe_rs::InstructionSet;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

mod riscv;
mod thumb;
mod xtensa;

/// The longest instruction that the decoders know, in bytes.
const MAX_INSTRUCTION_LENGTH: u64 = 4;

/// Where execution goes after an instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    /// To the next instruction. An exception can interrupt the instruction, and returns to it or
    /// to the next one.
    Next,
    /// To `target`, and to the next instruction too if the jump is `conditional`.
    Jump { target: u64, conditional: bool },
    /// To the next instruction, or to `end`: an Xtensa zero-overhead loop, which ends at `end`.
    /// The jump back from the end of the loop body has no instruction, but it goes to the next
    /// instruction after this one.
    Loop { end: u64 },
    /// To the next instruction, and the `count` instructions after this one are conditional: a
    /// Thumb `it` block.
    Condition { count: u8 },
    /// Anywhere: a call, a return, an indirect jump, or a trap.
    Other,
}

impl Flow {
    /// A jump to `base` plus `offset`.
    fn jump(base: u64, offset: i64, conditional: bool) -> Self {
        Self::Jump {
            target: base.wrapping_add_signed(offset),
            conditional,
        }
    }
}

/// `value`, a `width`-bit two's complement number, in the low bits.
fn sign_extend(value: u32, width: u32) -> i64 {
    let shift = 32 - width;
    i64::from(((value << shift) as i32) >> shift)
}

/// An instruction: its length in bytes and its control flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Decoded {
    length: u64,
    flow: Flow,
}

/// A decoded instruction of a line.
#[derive(Debug)]
struct Instruction {
    length: u64,
    flow: Flow,
    /// The instruction is in a Thumb `it` block, so it can also go on to the next instruction.
    conditional: bool,
}

impl Instruction {
    /// Whether the instruction always goes on to the next one.
    fn goes_straight_on(&self) -> bool {
        self.flow == Flow::Next && !self.conditional
    }
}

/// Where the decoding of a line is.
#[derive(Debug, Clone, Copy)]
struct Cursor {
    /// The address of the next instruction.
    address: u64,
    /// The instructions left in a Thumb `it` block.
    conditional: u8,
}

/// The decoded instructions of the address ranges of a line.
#[derive(Debug, Default)]
pub(crate) struct LineCode {
    /// The address ranges of the line.
    ranges: Vec<Range<u64>>,
    instructions: BTreeMap<u64, Instruction>,
    /// The instructions and the ends of the Thumb `it` blocks that go on past the line. A
    /// breakpoint on an instruction whose condition fails does not need to halt the core, so a run
    /// stops at each of them, and after the block.
    block_stops: BTreeSet<u64>,
}

impl LineCode {
    /// Decodes the instructions in `ranges`, from the start of each range up to where the decoder
    /// does not know an instruction. Without a decoder for `instruction_set` it has none.
    pub(crate) fn scan(
        debug_info: &DebugInfo,
        instruction_set: Option<InstructionSet>,
        ranges: &[Range<u64>],
    ) -> Self {
        Self::scan_with(ranges, |address| {
            decode(debug_info, instruction_set, address)
        })
    }

    /// Decodes the instructions in `ranges` with `decode`, like [`Self::scan`].
    fn scan_with(ranges: &[Range<u64>], decode: impl Fn(u64) -> Option<Decoded>) -> Self {
        let mut ranges = ranges.to_vec();
        ranges.sort_by_key(|range| range.start);

        let mut code = Self::default();
        let mut position: Option<Cursor> = None;
        for range in &ranges {
            let start = resume_position(position.map(|cursor| cursor.address), range);
            let cursor = match position {
                Some(cursor) if cursor.address == start => cursor,
                _ => Cursor {
                    address: start,
                    conditional: 0,
                },
            };
            let end = code.scan_range(range, cursor, &decode);
            if end.address >= range.end && end.conditional > 0 {
                code.block_stops
                    .extend(block_rest(&decode, end.address, end.conditional));
            }
            position = Some(end);
        }
        code.ranges = ranges;
        code
    }

    /// Decodes the instructions of `range` from `cursor` on. Returns where the decoding ended.
    fn scan_range(
        &mut self,
        range: &Range<u64>,
        mut cursor: Cursor,
        decode: &impl Fn(u64) -> Option<Decoded>,
    ) -> Cursor {
        while cursor.address < range.end {
            let Some(decoded) = decode(cursor.address) else {
                break;
            };
            let in_block = cursor.conditional > 0;
            cursor.conditional = match decoded.flow {
                Flow::Condition { count } => count,
                _ => cursor.conditional.saturating_sub(1),
            };
            // The instructions in a gap between two ranges are not in the line.
            if cursor.address >= range.start {
                let instruction = Instruction {
                    length: decoded.length,
                    flow: decoded.flow,
                    conditional: in_block,
                };
                self.instructions.insert(cursor.address, instruction);
            }
            cursor.address += decoded.length;
        }
        cursor
    }

    /// Whether `address` is in the line.
    pub(crate) fn contains(&self, address: u64) -> bool {
        self.ranges.iter().any(|range| range.contains(&address))
    }

    /// The addresses where a run through the line halts: the decoded instructions that can go
    /// anywhere, and the addresses outside the decoded instructions that the others go to. Every
    /// way out of the decoded instructions passes one of them.
    pub(crate) fn stops(&self) -> Vec<u64> {
        let mut stops = BTreeSet::new();
        for (&address, instruction) in &self.instructions {
            if instruction.flow == Flow::Other {
                stops.insert(address);
            }
            stops.extend(successors(address, instruction));
        }
        stops.extend(&self.block_stops);
        stops
            .into_iter()
            .filter(|stop| !self.runs_from(*stop))
            .collect()
    }

    /// Whether the core can run from `address` with breakpoints at the [`Self::stops`]: the
    /// instruction there is decoded, and it does not go anywhere.
    pub(crate) fn runs_from(&self, address: u64) -> bool {
        self.instructions
            .get(&address)
            .is_some_and(|instruction| instruction.flow != Flow::Other)
    }

    /// The first address from `address` on that does not go straight on: an instruction that can
    /// branch, or the end of the decoded instructions. The core runs straight to it. `None` when
    /// `address` is not decoded.
    pub(crate) fn next_branch(&self, address: u64) -> Option<u64> {
        let mut instruction = self.instructions.get(&address)?;
        let mut address = address;
        while instruction.goes_straight_on() {
            address += instruction.length;
            let Some(next) = self.instructions.get(&address) else {
                break;
            };
            instruction = next;
        }
        Some(address)
    }

    /// The code of `ranges` without decoded instructions.
    #[cfg(test)]
    pub(crate) fn undecoded(ranges: &[Range<u64>]) -> Self {
        Self::scan_with(ranges, |_| None)
    }

    /// The code of a line of `instructions`, from the first one to the end of the last one.
    #[cfg(test)]
    pub(crate) fn from_instructions(instructions: &[(u64, u64, Flow)]) -> Self {
        let start = instructions.first().map_or(0, |&(address, _, _)| address);
        let end = instructions
            .last()
            .map_or(0, |&(address, length, _)| address + length);
        Self {
            ranges: std::iter::once(start..end).collect(),
            instructions: instructions
                .iter()
                .map(|&(address, length, flow)| {
                    let instruction = Instruction {
                        length,
                        flow,
                        conditional: false,
                    };
                    (address, instruction)
                })
                .collect(),
            block_stops: BTreeSet::new(),
        }
    }
}

/// Where the decoding of `range` starts, after the decoding of the ranges before it ended at
/// `position`. It goes on from `position` when that is in `range`, or in a gap before it that is
/// shorter than an instruction: a step leaves the instruction at a return address out of the
/// line's ranges, and the ranges after it start inside that instruction.
fn resume_position(position: Option<u64>, range: &Range<u64>) -> u64 {
    match position {
        Some(position)
            if position < range.end && position + MAX_INSTRUCTION_LENGTH > range.start =>
        {
            position
        }
        _ => range.start,
    }
}

/// The addresses where execution goes on after the instruction at `address`.
fn successors(address: u64, instruction: &Instruction) -> impl Iterator<Item = u64> {
    let next = address + instruction.length;
    let (first, second) = match instruction.flow {
        Flow::Next | Flow::Condition { .. } => (Some(next), None),
        Flow::Jump {
            target,
            conditional,
        } => (Some(target), conditional.then_some(next)),
        Flow::Loop { end } => (Some(next), Some(end)),
        Flow::Other => (None, None),
    };
    let skipped = instruction.conditional.then_some(next);
    first.into_iter().chain(second).chain(skipped)
}

/// The addresses of the last `count` instructions of a Thumb `it` block from `address` on, and
/// the address after the block. Without a decoded instruction, the addresses up to it.
fn block_rest(decode: impl Fn(u64) -> Option<Decoded>, address: u64, count: u8) -> Vec<u64> {
    let mut addresses = vec![address];
    let mut address = address;
    for _ in 0..count {
        let Some(decoded) = decode(address) else {
            break;
        };
        address += decoded.length;
        addresses.push(address);
    }
    addresses
}

/// Decodes the instruction at `address` in the program.
fn decode(
    debug_info: &DebugInfo,
    instruction_set: Option<InstructionSet>,
    address: u64,
) -> Option<Decoded> {
    // The code can end with a short instruction.
    let code = (2..=MAX_INSTRUCTION_LENGTH)
        .rev()
        .find_map(|length| debug_info.code(address..address + length))?;
    match instruction_set? {
        InstructionSet::Riscv { xlen, .. } => riscv::decode(code, address, xlen),
        InstructionSet::Thumb2 => thumb::decode(code, address),
        InstructionSet::Xtensa => xtensa::decode(code, address),
        InstructionSet::A32 | InstructionSet::A64 => None,
    }
}

#[cfg(test)]
mod test {
    use super::{Decoded, Flow, LineCode, resume_position};
    use std::collections::BTreeMap;

    /// Scans the ranges `(start, end)` of a program with the instructions `program`.
    fn scan(program: &[(u64, u64, Flow)], ranges: &[(u64, u64)]) -> LineCode {
        let ranges: Vec<_> = ranges.iter().map(|&(start, end)| start..end).collect();
        let program: BTreeMap<_, _> = program
            .iter()
            .map(|&(address, length, flow)| (address, Decoded { length, flow }))
            .collect();
        LineCode::scan_with(&ranges, |address| program.get(&address).copied())
    }

    /// `it eq; bxeq lr` at 0x10, then the next line.
    const RETURN_IN_IT_BLOCK: &[(u64, u64, Flow)] = &[
        (0x10, 2, Flow::Condition { count: 1 }),
        (0x12, 2, Flow::Other),
        (0x14, 2, Flow::Next),
    ];

    #[test]
    fn a_conditional_instruction_can_go_on() {
        let code = scan(RETURN_IN_IT_BLOCK, &[(0x10, 0x14)]);

        assert_eq!(code.stops(), [0x12, 0x14]);
    }

    #[test]
    fn stops_after_an_it_block_that_goes_on_past_the_line() {
        // `ite eq; moveq r0, #1` is the line, `movne r0, #2` the next one.
        let program = [
            (0x10, 2, Flow::Condition { count: 2 }),
            (0x12, 2, Flow::Next),
            (0x14, 2, Flow::Next),
            (0x16, 2, Flow::Next),
        ];

        let code = scan(&program, &[(0x10, 0x14)]);

        assert_eq!(code.stops(), [0x14, 0x16]);
    }

    #[test]
    fn stops_at_each_instruction_of_an_it_block_past_the_line() {
        // `itte eq; moveq r0, #0` is the line, `moveq r1, #0; popne {r4, pc}` the next one.
        let program = [
            (0x10, 2, Flow::Condition { count: 3 }),
            (0x12, 2, Flow::Next),
            (0x14, 2, Flow::Next),
            (0x16, 2, Flow::Other),
        ];

        let code = scan(&program, &[(0x10, 0x14)]);

        assert_eq!(code.stops(), [0x14, 0x16, 0x18]);
    }

    #[test]
    fn next_branch_stops_at_a_conditional_instruction() {
        // `itt eq; moveq r0, #0; bxeq lr`
        let program = [
            (0x0e, 2, Flow::Next),
            (0x10, 2, Flow::Condition { count: 2 }),
            (0x12, 2, Flow::Next),
            (0x14, 2, Flow::Other),
            (0x16, 2, Flow::Next),
        ];

        let code = scan(&program, &[(0x0e, 0x18)]);

        assert_eq!(code.next_branch(0x0e), Some(0x10));
        assert_eq!(code.next_branch(0x12), Some(0x12));
    }

    #[test]
    fn an_it_block_goes_on_into_the_next_range() {
        // The `bxeq lr` is in a range of its own after a gap shorter than an instruction.
        let code = scan(RETURN_IN_IT_BLOCK, &[(0x10, 0x12), (0x12, 0x14)]);

        assert_eq!(code.stops(), [0x12, 0x14]);
    }

    const fn jump(target: u64, conditional: bool) -> Flow {
        Flow::Jump {
            target,
            conditional,
        }
    }

    /// A loop over a call: 0x10 calls, 0x14 counts, 0x16 branches back to 0x10 or falls through
    /// out of the line, which ends at 0x18.
    const LOOP_WITH_CALL: &[(u64, u64, Flow)] = &[
        (0x0c, 4, Flow::Next),
        (0x10, 4, Flow::Other),
        (0x14, 2, Flow::Next),
        (0x16, 2, jump(0x10, true)),
    ];

    #[test]
    fn stops_at_calls_and_where_the_line_falls_through() {
        let code = LineCode::from_instructions(LOOP_WITH_CALL);

        assert_eq!(code.stops(), [0x10, 0x18]);
    }

    #[test]
    fn stops_at_jumps_out_of_the_line_but_not_inside_it() {
        let code = LineCode::from_instructions(&[
            (0x10, 2, Flow::Next),
            (0x12, 2, jump(0x10, true)),
            (0x14, 2, jump(0x40, false)),
        ]);

        assert_eq!(code.stops(), [0x40]);
    }

    #[test]
    fn stops_at_both_ends_of_a_loop_that_ends_outside_the_line() {
        let code = LineCode::from_instructions(&[(0x10, 3, Flow::Loop { end: 0x30 })]);

        assert_eq!(code.stops(), [0x13, 0x30]);
    }

    #[test]
    fn runs_from_decoded_instructions_that_do_not_go_anywhere() {
        let code = LineCode::from_instructions(LOOP_WITH_CALL);

        assert!(code.runs_from(0x0c));
        assert!(!code.runs_from(0x10));
        assert!(!code.runs_from(0x0e));
        assert!(!code.runs_from(0x18));
    }

    #[test]
    fn next_branch_is_the_end_of_the_straight_code() {
        let code = LineCode::from_instructions(LOOP_WITH_CALL);

        assert_eq!(code.next_branch(0x0c), Some(0x10));
        assert_eq!(code.next_branch(0x14), Some(0x16));
        assert_eq!(code.next_branch(0x18), None);
    }

    #[test]
    fn decoding_goes_on_over_a_gap_shorter_than_an_instruction() {
        // The step left the 4-byte instruction at 0x20 out of the ranges.
        assert_eq!(resume_position(Some(0x20), &(0x21..0x30)), 0x20);
        assert_eq!(resume_position(Some(0x20), &(0x28..0x30)), 0x28);
        assert_eq!(resume_position(Some(0x24), &(0x20..0x30)), 0x24);
        assert_eq!(resume_position(None, &(0x20..0x30)), 0x20);
    }
}
