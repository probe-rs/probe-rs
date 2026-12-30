//! The control flow of Xtensa instructions, with the code density option.

use super::{Decoded, Flow, sign_extend};

/// Decodes the instruction at the start of `code`, at `address`. `None` for the opcodes whose
/// length depends on the core configuration, such as FLIX bundles, or when `code` ends inside the
/// instruction.
pub(super) fn decode(code: &[u8], address: u64) -> Option<Decoded> {
    let op0 = code.first()? & 0xf;
    match op0 {
        0x0..=0x7 => {
            let [first, second, third] = *code.first_chunk()?;
            let word = u32::from_le_bytes([first, second, third, 0]);
            Some(Decoded {
                length: 3,
                flow: wide(word, address),
            })
        }
        0x8..=0xd => {
            let word = u32::from(u16::from_le_bytes(*code.first_chunk()?));
            Some(Decoded {
                length: 2,
                flow: narrow(word, address),
            })
        }
        _ => None,
    }
}

fn wide(word: u32, address: u64) -> Flow {
    const SYSCALL: u32 = 0x00_5000;

    let op0 = word & 0xf;
    let n = (word >> 4) & 0b11;
    let m = (word >> 6) & 0b11;
    let r = (word >> 12) & 0xf;
    let op1 = (word >> 16) & 0xf;
    let op2 = (word >> 20) & 0xf;
    let imm8 = word >> 16;
    match op0 {
        // The exception handler returns to the next instruction. A single step does not count the
        // `syscall`, so it also runs the instruction after it.
        _ if word == SYSCALL => Flow::Next,
        // `ill`, `ret`, `retw`, `jx` and `callx<n>` (r = 0), the `rf*` exception returns
        // (r = 3), `break` (r = 4) and `simcall` (r = 5).
        0x0 if op1 == 0 && op2 == 0 && matches!(r, 0 | 3 | 4 | 5) => Flow::Other,
        // `rfdo` and `rfdd`
        0x0 if op1 == 1 && op2 == 0xf => Flow::Other,
        // `call<n>`
        0x5 => Flow::Other,
        // `j`
        0x6 if n == 0 => jump(address, sign_extend(word >> 6, 18), false),
        // `beqz`, `bnez`, `bltz` and `bgez`
        0x6 if n == 1 => jump(address, sign_extend(word >> 12, 12), true),
        // `beqi`, `bnei`, `blti` and `bgei`
        0x6 if n == 2 => jump(address, sign_extend(imm8, 8), true),
        // `entry`
        0x6 if m == 0 => Flow::Next,
        // `bf` and `bt`
        0x6 if m == 1 && matches!(r, 0 | 1) => jump(address, sign_extend(imm8, 8), true),
        // `loop`, `loopnez` and `loopgtz`. The loop ends at the immediate, unsigned.
        0x6 if m == 1 && matches!(r, 8..=10) => Flow::Loop {
            end: address + 4 + u64::from(imm8),
        },
        0x6 if m == 1 => Flow::Other,
        // `bltui` and `bgeui`
        0x6 => jump(address, sign_extend(imm8, 8), true),
        // The compare-and-branch instructions.
        0x7 => jump(address, sign_extend(imm8, 8), true),
        _ => Flow::Next,
    }
}

fn narrow(word: u32, address: u64) -> Flow {
    let op0 = word & 0xf;
    let t = (word >> 4) & 0xf;
    let r = (word >> 12) & 0xf;
    match op0 {
        // `beqz.n` and `bnez.n`. The offset is unsigned.
        0xc if t & 0b1000 != 0 => {
            let offset = ((t & 0b11) << 4) | r;
            jump(address, i64::from(offset), true)
        }
        // `ret.n`, `retw.n`, `break.n` and `ill.n`, but not `nop.n`.
        0xd if r == 0xf && t != 3 => Flow::Other,
        _ => Flow::Next,
    }
}

/// A jump by `offset` from the instruction at `address`. Xtensa branches count from the address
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

    // The encodings and addresses are from `objdump` of the esp32s3 1.98.0 test firmware.

    #[test]
    fn decodes_jumps_and_branches() {
        // `j 0x403885ec`
        assert_eq!(
            flow(&[0xc6, 0xc8, 0x3f], 0x403786c5),
            (3, jump(0x403885ec, false))
        );
        // `beqz a10, 0x403789fa`
        assert_eq!(
            flow(&[0x16, 0x3a, 0x0a], 0x40378953),
            (3, jump(0x403789fa, true))
        );
        // `bnez.n a1, 0x40378471`
        assert_eq!(flow(&[0xfc, 0x01], 0x4037843d), (2, jump(0x40378471, true)));
        // `beqi a2, 2, 0x40378931`
        assert_eq!(
            flow(&[0x26, 0x22, 0x02], 0x4037892b),
            (3, jump(0x40378931, true))
        );
        // `bbci a4, 31, 0x40378040`, backwards
        assert_eq!(
            flow(&[0xf7, 0x74, 0xce], 0x4037806e),
            (3, jump(0x40378040, true))
        );
        // `bltui a8, 2, 0x40378967`
        assert_eq!(
            flow(&[0xb6, 0x28, 0x02], 0x40378961),
            (3, jump(0x40378967, true))
        );
        // `bne a8, a9, 0x4037946f`
        assert_eq!(
            flow(&[0x97, 0x98, 0xf8], 0x40379473),
            (3, jump(0x4037946f, true))
        );
    }

    #[test]
    fn calls_returns_and_traps_go_anywhere() {
        // `call8 0x420528c4`
        assert_eq!(flow(&[0xa5, 0x01, 0x42], 0x420108a9), (3, Flow::Other));
        // `callx8 a8`
        assert_eq!(flow(&[0xe0, 0x08, 0x00], 0x403788e5), (3, Flow::Other));
        // `retw.n`
        assert_eq!(flow(&[0x1d, 0xf0], 0x4037891c), (2, Flow::Other));
        // `break 0, 4`
        assert_eq!(flow(&[0x40, 0x40, 0x00], 0x403786cc), (3, Flow::Other));
    }

    #[test]
    fn decodes_zero_overhead_loops() {
        // `loop a2, 0x9`, `loopnez a3, 0x12` and `loopgtz a4, 0x17`, from the assembler.
        assert_eq!(flow(&[0x76, 0x82, 0x03], 0x2), (3, Flow::Loop { end: 0x9 }));
        assert_eq!(
            flow(&[0x76, 0x93, 0x05], 0x9),
            (3, Flow::Loop { end: 0x12 })
        );
        assert_eq!(
            flow(&[0x76, 0xa4, 0x01], 0x12),
            (3, Flow::Loop { end: 0x17 })
        );
    }

    #[test]
    fn other_instructions_go_on() {
        // `entry a1, 32`
        assert_eq!(flow(&[0x36, 0x41, 0x00], 0x403788d0), (3, Flow::Next));
        // `nop.n`
        assert_eq!(flow(&[0x3d, 0xf0], 0x4037891e), (2, Flow::Next));
        // `mov.n a13, a1`
        assert_eq!(flow(&[0xdd, 0x01], 0x40378511), (2, Flow::Next));
    }

    #[test]
    fn rejects_configuration_dependent_lengths() {
        assert_eq!(decode(&[0x0e, 0, 0, 0], 0), None);
        assert_eq!(decode(&[0x0f, 0, 0, 0], 0), None);
    }
}
