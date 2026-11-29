//! Recognises released assembly stubs by their machine code.
//!
//! The trap and exception stubs of runtime crates carry no unwind information, so the unwinder
//! has to know how each one lays out its frame. A stub's name says nothing about its layout, which
//! changes between versions and targets. Its code does: a fingerprint of the code from the stub's
//! symbol up to the call that a frame returns from identifies the layout exactly. Code that matches
//! no known fingerprint is not trusted.

use crate::DebugInfo;

/// The most code that a stub runs before it calls its handler. A frame further into a function
/// is not in a stub.
const MAX_STUB_BYTES: u64 = 512;

/// The fingerprint of the RISC-V code that leads to `pc`: from the start of the symbol that covers
/// `pc` up to and including the instruction at `pc`. `None` if the code is not available, or too
/// long for a stub.
pub(crate) fn riscv_fingerprint(debug_info: &DebugInfo, pc: u64) -> Option<u64> {
    let start = debug_info.symbol_start(pc)?;
    if pc - start >= MAX_STUB_BYTES {
        return None;
    }
    // The longest instruction is 4 bytes, so this holds the instruction at `pc`.
    let code = debug_info
        .code(start..pc + 4)
        .or_else(|| debug_info.code(start..pc + 2))?;
    let code_through_pc = &code[..riscv_instructions_end(code, pc - start)?];
    Some(fnv1a(&riscv_canonical(code_through_pc)))
}

/// The end of the instruction that contains `offset`, in bytes from the start of `code`.
fn riscv_instructions_end(code: &[u8], offset: u64) -> Option<usize> {
    let mut position = 0;
    while position <= offset as usize {
        let low = *code.get(position)?;
        // The two low bits are 0b11 for a 32-bit instruction, anything else for a 16-bit one.
        position += if low & 0b11 == 0b11 { 4 } else { 2 };
    }
    (position <= code.len()).then_some(position)
}

/// `code` with the fields that the linker fills in set to zero, so that the same stub has the
/// same fingerprint wherever it is linked: the targets of jumps, calls and branches, and the
/// addresses that `auipc` or `lui` build with the instruction after them. Linker relaxation can
/// also change the length of an instruction, which this cannot undo: such a stub does not match.
fn riscv_canonical(code: &[u8]) -> Vec<u8> {
    const OPCODE: u32 = 0x7f;
    const LUI: u32 = 0x37;
    const AUIPC: u32 = 0x17;
    const JAL: u32 = 0x6f;
    const LOAD: u32 = 0x03;
    const OP_IMM: u32 = 0x13;
    const JALR: u32 = 0x67;
    const STORE: u32 = 0x23;
    const BRANCH: u32 = 0x63;

    let mut canonical = Vec::with_capacity(code.len());
    // The register that the previous instruction loaded the upper bits of an address into.
    let mut upper_address_in = None;
    let mut position = 0;
    while position < code.len() {
        if code[position] & 0b11 != 0b11 {
            let Some(bytes) = code.get(position..position + 2) else {
                break;
            };
            let mut instruction = u16::from_le_bytes([bytes[0], bytes[1]]);
            match instruction & 0xe003 {
                // `c.j` and `c.jal` (RV32).
                0xa001 | 0x2001 => instruction &= !0x1ffc,
                // `c.beqz` and `c.bnez`.
                0xc001 | 0xe001 => instruction &= !0x1c7c,
                _ => {}
            }
            canonical.extend_from_slice(&instruction.to_le_bytes());
            upper_address_in = None;
            position += 2;
            continue;
        }

        let Some(bytes) = code.get(position..position + 4) else {
            break;
        };
        let mut instruction = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let rd = (instruction >> 7) & 0x1f;
        let rs1 = (instruction >> 15) & 0x1f;
        let completes_address = upper_address_in == Some(rs1);
        upper_address_in = None;
        match instruction & OPCODE {
            LUI | AUIPC => {
                instruction &= 0xfff;
                upper_address_in = Some(rd);
            }
            JAL => instruction &= 0xfff,
            BRANCH => instruction &= 0x01ff_f07f,
            LOAD | OP_IMM | JALR if completes_address => instruction &= 0x000f_ffff,
            STORE if completes_address => instruction &= 0x01ff_f07f,
            _ => {}
        }
        canonical.extend_from_slice(&instruction.to_le_bytes());
        position += 4;
    }
    canonical
}

/// The 64-bit FNV-1a hash of `bytes`. It is stable across Rust versions, unlike `std`'s hashers,
/// so the fingerprints can be written down.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[cfg(test)]
mod test {
    use super::riscv_canonical;

    fn words(instructions: &[u32]) -> Vec<u8> {
        instructions.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    fn halves(instructions: &[u16]) -> Vec<u8> {
        instructions.iter().flat_map(|h| h.to_le_bytes()).collect()
    }

    #[test]
    fn linker_filled_fields_do_not_change_the_canonical_code() {
        for (a, b, what) in [
            // `jal ra, _start_trap_rust` and `jal ra, _handle_priority` from the fixtures.
            (words(&[0x0e40_00ef]), words(&[0xcb1f_f0ef]), "jal"),
            // `auipc a0, 0x0; addi a0, a0, -0x234` and `auipc a0, 0x181a; addi a0, a0, -0x51e`.
            (
                words(&[0x0000_0517, 0xdcc5_0513]),
                words(&[0x0181_a517, 0xae25_0513]),
                "auipc + addi",
            ),
            // `lui a0, 0x1; sw t0, 4(a0)` and `lui a0, 0x2; sw t0, 8(a0)`.
            (
                words(&[0x0000_1537, 0x0055_2223]),
                words(&[0x0000_2537, 0x0055_2423]),
                "lui + sw",
            ),
            // `beq a0, a1, 8` and `beq a0, a1, 16`.
            (words(&[0x00b5_0463]), words(&[0x00b5_0863]), "beq"),
            // `c.j 4` and `c.j 8`.
            (halves(&[0xa011]), halves(&[0xa021]), "c.j"),
        ] {
            assert_eq!(riscv_canonical(&a), riscv_canonical(&b), "{what}");
        }
    }

    #[test]
    fn everything_else_is_kept() {
        for (a, b, what) in [
            // `jal ra` and `jal zero` (`j`) to the same target.
            (
                words(&[0x0e40_00ef]),
                words(&[0x0e40_006f]),
                "jal destination",
            ),
            // `addi a0, a0, 16` and `addi a0, a0, 32` with no `auipc` before them.
            (
                words(&[0x0105_0513]),
                words(&[0x0205_0513]),
                "addi immediate",
            ),
            // `auipc a0; addi a1, a1, 16` does not complete the address in `a0`.
            (
                words(&[0x0000_0517, 0x0105_8593]),
                words(&[0x0000_0517, 0x0205_8593]),
                "unrelated addi",
            ),
            // `sw ra, 0(sp)` and `sw ra, 4(sp)`.
            (words(&[0x0011_2023]), words(&[0x0011_2223]), "sw offset"),
        ] {
            assert_ne!(riscv_canonical(&a), riscv_canonical(&b), "{what}");
        }
    }
}
