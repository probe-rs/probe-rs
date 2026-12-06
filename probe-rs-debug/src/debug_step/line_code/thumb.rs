//! The control flow of Thumb instructions, as in ARMv6-M, ARMv7-M and ARMv8-M.

use super::{Decoded, Flow, sign_extend};

/// The program counter register.
const PC: u16 = 15;

/// Decodes the instruction at the start of `code`, at `address`. `None` when `code` ends inside
/// the instruction.
pub(super) fn decode(code: &[u8], address: u64) -> Option<Decoded> {
    let (first, rest) = code.split_first_chunk()?;
    let first = u16::from_le_bytes(*first);
    // A first halfword that starts with 0b11101, 0b11110 or 0b11111 starts a 32-bit instruction.
    if first >> 11 < 0b11101 {
        return Some(Decoded {
            length: 2,
            flow: narrow(first, address),
        });
    }
    let second = u16::from_le_bytes(*rest.first_chunk()?);
    Some(Decoded {
        length: 4,
        flow: wide(first, second, address),
    })
}

fn narrow(instruction: u16, address: u64) -> Flow {
    // The register `D:Rd` of `mov` and `add` with high registers.
    let high_destination = ((instruction >> 4) & 0b1000) | (instruction & 0b111);
    match instruction {
        // `udf` and `svc` share the encoding of a conditional branch, with the conditions 0b1110
        // and 0b1111.
        _ if instruction & 0xfe00 == 0xde00 => Flow::Other,
        // `b<c>`
        _ if instruction & 0xf000 == 0xd000 => {
            let offset = sign_extend(u32::from(instruction & 0xff) << 1, 9);
            jump(address, offset, true)
        }
        // `b`
        _ if instruction & 0xf800 == 0xe000 => {
            let offset = sign_extend(u32::from(instruction & 0x7ff) << 1, 12);
            jump(address, offset, false)
        }
        // `cbz` and `cbnz`
        _ if instruction & 0xf500 == 0xb100 => {
            let offset = ((instruction >> 3) & 0x40) | ((instruction >> 2) & 0x3e);
            jump(address, i64::from(offset), true)
        }
        // `pop` with the program counter in the list.
        _ if instruction & 0xff00 == 0xbd00 => Flow::Other,
        // `bkpt`
        _ if instruction & 0xff00 == 0xbe00 => Flow::Other,
        // `it`: the mask holds the number of instructions in the block.
        _ if instruction & 0xff00 == 0xbf00 && instruction & 0xf != 0 => Flow::Condition {
            count: 4 - (instruction & 0xf).trailing_zeros() as u8,
        },
        // `bx` and `blx`
        _ if instruction & 0xff00 == 0x4700 => Flow::Other,
        // `mov` and `add` to the program counter.
        _ if instruction & 0xfd00 == 0x4400 && high_destination == PC => Flow::Other,
        _ => Flow::Next,
    }
}

fn wide(first: u16, second: u16, address: u64) -> Flow {
    // The branches and miscellaneous control instructions.
    if first >> 11 == 0b11110 && second & 0x8000 != 0 {
        return branch_or_control(first, second, address);
    }
    let rt = second >> 12;
    match first {
        // `tbb` and `tbh`
        _ if first & 0xfff0 == 0xe8d0 && second & 0xffe0 == 0xf000 => Flow::Other,
        // `ldm` and `ldmdb` (`pop`) with the program counter in the list.
        _ if (first & 0xffd0 == 0xe890 || first & 0xffd0 == 0xe910) && second & 0x8000 != 0 => {
            Flow::Other
        }
        // `rfe`
        _ if first & 0xffd0 == 0xe810 || first & 0xffd0 == 0xe990 => Flow::Other,
        // `ldr` of a word into the program counter, in all addressing modes.
        _ if first & 0xff70 == 0xf850 && rt == PC => Flow::Other,
        _ => Flow::Next,
    }
}

fn branch_or_control(first: u16, second: u16, address: u64) -> Flow {
    let sign = u32::from((first >> 10) & 1);
    let j1 = u32::from((second >> 13) & 1);
    let j2 = u32::from((second >> 11) & 1);
    let imm11 = u32::from(second & 0x7ff);
    match (second >> 14 & 1, second >> 12 & 1) {
        // `b<c>`, or a miscellaneous control instruction for the conditions 0b111x.
        (0, 0) if (first >> 7) & 0b111 != 0b111 => {
            let imm6 = u32::from(first & 0x3f);
            let offset = sign << 20 | j2 << 19 | j1 << 18 | imm6 << 12 | imm11 << 1;
            jump(address, sign_extend(offset, 21), true)
        }
        (0, 0) => {
            let op = (first >> 4) & 0x7f;
            // `msr`, the hints, `cps`, the barriers and `mrs` go on. `bxj`, `subs pc, lr`
            // (`eret`), `smc` and `udf` do not.
            if op & 0x40 != 0 || op == 0b0111100 || op == 0b0111101 {
                Flow::Other
            } else {
                Flow::Next
            }
        }
        // `b`
        (0, 1) => {
            let i1 = !(j1 ^ sign) & 1;
            let i2 = !(j2 ^ sign) & 1;
            let imm10 = u32::from(first & 0x3ff);
            let offset = sign << 24 | i1 << 23 | i2 << 22 | imm10 << 12 | imm11 << 1;
            jump(address, sign_extend(offset, 25), false)
        }
        // `bl` and `blx`
        _ => Flow::Other,
    }
}

/// A jump by `offset` from the instruction at `address`. Thumb branches count from the address
/// of the instruction plus 4.
fn jump(address: u64, offset: i64, conditional: bool) -> Flow {
    Flow::jump(address.wrapping_add(4), offset, conditional)
}

#[cfg(test)]
mod test {
    use super::{Flow, decode};

    fn flow(code: &[u8], address: u64) -> (u64, Flow) {
        let decoded = decode(code, address).unwrap();
        (decoded.length, decoded.flow)
    }

    fn jump(target: u64, conditional: bool) -> Flow {
        Flow::Jump {
            target,
            conditional,
        }
    }

    // The encodings and addresses are from `llvm-objdump` of the nrf52833 test firmware.

    #[test]
    fn decodes_jumps_and_branches() {
        // `b 0x40a`, backwards
        assert_eq!(flow(&[0xfb, 0xe7], 0x410), (2, jump(0x40a, false)));
        // `bne 0x7dc`
        assert_eq!(flow(&[0x5e, 0xd1], 0x71c), (2, jump(0x7dc, true)));
        // `cbz r0, 0xa1a`
        assert_eq!(flow(&[0x78, 0xb1], 0x9f8), (2, jump(0xa1a, true)));
        // `b.w 0xba04`
        assert_eq!(
            flow(&[0x02, 0xf0, 0x71, 0xbf], 0x8b1e),
            (4, jump(0xba04, false))
        );
        // `bne.w 0x9304`
        assert_eq!(
            flow(&[0x40, 0xf0, 0xf2, 0x80], 0x911c),
            (4, jump(0x9304, true))
        );
    }

    #[test]
    fn calls_returns_and_traps_go_anywhere() {
        // `bl 0x8850`
        assert_eq!(flow(&[0x08, 0xf0, 0x26, 0xfa], 0x400), (4, Flow::Other));
        // `blx r0`
        assert_eq!(flow(&[0x80, 0x47], 0x2070), (2, Flow::Other));
        // `bx lr`
        assert_eq!(flow(&[0x70, 0x47], 0x8f0), (2, Flow::Other));
        // `pop {r7, pc}`
        assert_eq!(flow(&[0x80, 0xbd], 0x4e4), (2, Flow::Other));
        // `tbb [pc, r1]`
        assert_eq!(flow(&[0xdf, 0xe8, 0x01, 0xf0], 0x24d6), (4, Flow::Other));
        // `udf #0`
        assert_eq!(flow(&[0x00, 0xde], 0x43c), (2, Flow::Other));
        // `mov pc, r0` and `bkpt #0xab`, from the rp2040 test firmware.
        assert_eq!(flow(&[0x87, 0x46], 0x10000f28), (2, Flow::Other));
        assert_eq!(flow(&[0xab, 0xbe], 0x100022f2), (2, Flow::Other));
        // `pop.w {r4, r5, r6, r7, r8, pc}` and `ldr.w pc, [sp], #4`, encoded by hand: the test
        // firmware has neither.
        assert_eq!(flow(&[0xbd, 0xe8, 0xf0, 0x81], 0).1, Flow::Other);
        assert_eq!(flow(&[0x5d, 0xf8, 0x04, 0xfb], 0).1, Flow::Other);
    }

    #[test]
    fn it_blocks_hold_their_instruction_count() {
        // `it gt`
        assert_eq!(
            flow(&[0xc8, 0xbf], 0x106c),
            (2, Flow::Condition { count: 1 })
        );
        // `ite ls`
        assert_eq!(
            flow(&[0x94, 0xbf], 0xacbc),
            (2, Flow::Condition { count: 2 })
        );
    }

    #[test]
    fn other_instructions_go_on() {
        // `mrs r0, primask`
        assert_eq!(flow(&[0xef, 0xf3, 0x10, 0x80], 0x2cbe), (4, Flow::Next));
        // `dsb sy`
        assert_eq!(flow(&[0xbf, 0xf3, 0x4f, 0x8f], 0x430), (4, Flow::Next));
        // `mov r7, sp`
        assert_eq!(flow(&[0x6f, 0x46], 0x45a), (2, Flow::Next));
        // `pop {r7}`, encoded by hand.
        assert_eq!(flow(&[0x80, 0xbc], 0), (2, Flow::Next));
    }
}
