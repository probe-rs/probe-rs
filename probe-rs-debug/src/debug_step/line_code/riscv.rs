//! The control flow of RISC-V instructions, with the C extension.

use super::{Decoded, Flow, sign_extend};
use probe_rs::Xlen;

/// Decodes the instruction at the start of `code`, at `address`. `None` for an instruction longer
/// than 32 bits, or when `code` ends inside the instruction.
pub(super) fn decode(code: &[u8], address: u64, xlen: Xlen) -> Option<Decoded> {
    let (low, rest) = code.split_first_chunk()?;
    let low = u16::from_le_bytes(*low);
    if low & 0b11 != 0b11 {
        return Some(Decoded {
            length: 2,
            flow: compressed(low, address, xlen),
        });
    }
    // 48-bit and longer instructions have 0b11111 in their low bits.
    if low & 0b11100 == 0b11100 {
        return None;
    }
    let high = u16::from_le_bytes(*rest.first_chunk()?);
    let word = u32::from(low) | (u32::from(high) << 16);
    Some(Decoded {
        length: 4,
        flow: full(word, address),
    })
}

fn full(word: u32, address: u64) -> Flow {
    const BRANCH: u32 = 0x63;
    const JALR: u32 = 0x67;
    const JAL: u32 = 0x6f;
    const SYSTEM: u32 = 0x73;
    const ECALL: u32 = 0x0000_0073;
    // The custom opcodes, which hold vendor extensions such as hardware loops.
    const CUSTOM: [u32; 4] = [0x0b, 0x2b, 0x5b, 0x7b];

    let opcode = word & 0x7f;
    let rd = (word >> 7) & 0x1f;
    let funct3 = (word >> 12) & 0b111;
    match opcode {
        JAL if rd == 0 => {
            let offset = bits(word, 31, 31) << 20
                | bits(word, 19, 12) << 12
                | bits(word, 20, 20) << 11
                | bits(word, 30, 21) << 1;
            Flow::jump(address, sign_extend(offset, 21), false)
        }
        BRANCH => {
            let offset = bits(word, 31, 31) << 12
                | bits(word, 7, 7) << 11
                | bits(word, 30, 25) << 5
                | bits(word, 11, 8) << 1;
            Flow::jump(address, sign_extend(offset, 13), true)
        }
        // A call, a return or an indirect jump.
        JAL | JALR => Flow::Other,
        // The trap handler returns to the next instruction. The debugger can't unwind out of the
        // trap vector, so a step must not single-step into it.
        SYSTEM if word == ECALL => Flow::Next,
        // `ebreak`, `mret`, `wfi` and the other privileged instructions. The other `funct3` values
        // are CSR accesses.
        SYSTEM if funct3 == 0 => Flow::Other,
        _ if CUSTOM.contains(&opcode) => Flow::Other,
        _ => Flow::Next,
    }
}

fn compressed(instruction: u16, address: u64, xlen: Xlen) -> Flow {
    let word = u32::from(instruction);
    let quadrant = word & 0b11;
    let funct3 = word >> 13;
    match (quadrant, funct3) {
        // The all-zero instruction is illegal.
        _ if word == 0 => Flow::Other,
        // `c.jal` on RV32, `c.addiw` on RV64.
        (0b01, 0b001) if xlen == Xlen::X32 => Flow::Other,
        // `c.j`
        (0b01, 0b101) => {
            let offset = bits(word, 12, 12) << 11
                | bits(word, 11, 11) << 4
                | bits(word, 10, 9) << 8
                | bits(word, 8, 8) << 10
                | bits(word, 7, 7) << 6
                | bits(word, 6, 6) << 7
                | bits(word, 5, 3) << 1
                | bits(word, 2, 2) << 5;
            Flow::jump(address, sign_extend(offset, 12), false)
        }
        // `c.beqz` and `c.bnez`
        (0b01, 0b110 | 0b111) => {
            let offset = bits(word, 12, 12) << 8
                | bits(word, 11, 10) << 3
                | bits(word, 6, 5) << 6
                | bits(word, 4, 3) << 1
                | bits(word, 2, 2) << 5;
            Flow::jump(address, sign_extend(offset, 9), true)
        }
        // `c.jr`, `c.jalr` and `c.ebreak` have no `rs2`; `c.mv` and `c.add` do.
        (0b10, 0b100) if bits(word, 6, 2) == 0 => Flow::Other,
        // `c.fsdsp`, or the Zcmp instructions, which include `cm.popret` and `cm.jt`.
        (0b10, 0b101) => Flow::Other,
        _ => Flow::Next,
    }
}

/// Bits `high..=low` of `word`, shifted down.
fn bits(word: u32, high: u32, low: u32) -> u32 {
    (word >> low) & ((1 << (high - low + 1)) - 1)
}

#[cfg(test)]
mod test {
    use super::{Flow, decode};
    use probe_rs::Xlen;

    fn flow(code: &[u8], address: u64) -> (u64, Flow) {
        let decoded = decode(code, address, Xlen::X32).unwrap();
        (decoded.length, decoded.flow)
    }

    fn jump(target: u64, conditional: bool) -> Flow {
        Flow::Jump {
            target,
            conditional,
        }
    }

    // The encodings and addresses are from `llvm-objdump` of the esp32c6 1.98.0 test firmware.

    #[test]
    fn decodes_jumps_and_branches() {
        // `j 0x4201235e` (`c.j`)
        assert_eq!(
            flow(&[0xdd, 0xb7], 0x42012378),
            (2, jump(0x4201235e, false))
        );
        // `j 0x40800548` (`jal zero`)
        assert_eq!(
            flow(&[0x6f, 0x00, 0x80, 0x54], 0x40800000),
            (4, jump(0x40800548, false))
        );
        // `bnez a0, 0x40800808` (`c.bnez`)
        assert_eq!(flow(&[0x11, 0xe1], 0x40800804), (2, jump(0x40800808, true)));
        // `bltu s10, a0, 0x40800c18`, backwards
        assert_eq!(
            flow(&[0xe3, 0x6d, 0xad, 0xfa], 0x40800c5e),
            (4, jump(0x40800c18, true))
        );
    }

    #[test]
    fn calls_returns_and_traps_go_anywhere() {
        // `jal 0x40800678`, a call
        assert_eq!(
            flow(&[0xef, 0x00, 0x40, 0x0e], 0x40800594),
            (4, Flow::Other)
        );
        // `jalr -374(ra)`
        assert_eq!(
            flow(&[0xe7, 0x80, 0xa0, 0xe8], 0x4080020e),
            (4, Flow::Other)
        );
        // `jalr t0` (`c.jalr`)
        assert_eq!(flow(&[0x82, 0x92], 0x408000f2), (2, Flow::Other));
        // `ret` (`c.jr ra`)
        assert_eq!(flow(&[0x82, 0x80], 0x40800814), (2, Flow::Other));
        // `ebreak` (`c.ebreak`)
        assert_eq!(flow(&[0x02, 0x90], 0x42012376), (2, Flow::Other));
        // `ebreak`
        assert_eq!(flow(&[0x73, 0x00, 0x10, 0x00], 0), (4, Flow::Other));
        // `mret`
        assert_eq!(flow(&[0x73, 0x00, 0x20, 0x30], 0), (4, Flow::Other));
    }

    #[test]
    fn ecall_goes_on() {
        assert_eq!(flow(&[0x73, 0x00, 0x00, 0x00], 0), (4, Flow::Next));
    }

    #[test]
    fn other_instructions_go_on() {
        // `mv s1, a0` (`c.mv`)
        assert_eq!(flow(&[0xaa, 0x84], 0x408008dc), (2, Flow::Next));
        // `add a0, a0, s1` (`c.add`)
        assert_eq!(flow(&[0x26, 0x95], 0x408008ea), (2, Flow::Next));
        // `csrr t1, mepc`
        assert_eq!(flow(&[0x73, 0x23, 0x10, 0x34], 0x40800166), (4, Flow::Next));
        // `addi sp, sp, -80` (`c.addi16sp`)
        assert_eq!(flow(&[0x5d, 0x71], 0x40800080), (2, Flow::Next));
    }

    #[test]
    fn c_jal_is_a_call_only_on_rv32() {
        // `c.jal` on RV32, `c.addiw a0, 0` on RV64.
        assert_eq!(
            decode(&[0x01, 0x25], 0, Xlen::X32).unwrap().flow,
            Flow::Other
        );
        assert_eq!(
            decode(&[0x01, 0x25], 0, Xlen::X64).unwrap().flow,
            Flow::Next
        );
    }

    #[test]
    fn rejects_long_and_cut_instructions() {
        assert_eq!(decode(&[0x1f, 0, 0, 0, 0, 0], 0, Xlen::X32), None);
        assert_eq!(decode(&[0x73, 0x23], 0, Xlen::X32), None);
    }
}
