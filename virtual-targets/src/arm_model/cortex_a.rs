use std::collections::HashMap;

fn a_profile_read_memory_word(memory: &HashMap<u64, u8>, address: u64) -> u32 {
    let mut bytes = [0u8; 4];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = memory.get(&(address + index as u64)).copied().unwrap_or(0);
    }
    u32::from_le_bytes(bytes)
}

fn a_profile_write_memory_word(memory: &mut HashMap<u64, u8>, address: u64, value: u32) {
    for (index, byte) in value.to_le_bytes().into_iter().enumerate() {
        memory.insert(address + index as u64, byte);
    }
}

#[derive(Debug)]
pub struct ArmV8aProfileState {
    pub debug_base: u64,
    pub cti_base: u64,
    pub reset_pc: u64,
    pub reset_psr: u64,
    pub pc: u64,
    pub x: [u64; 31],
    pub sp: u64,
    pub psr: u64,
    pub fp: [u128; 32],
    pub fpsr: u32,
    pub fpexc: u32,
    pub fpcr: u32,
    pub edscr_status: u8,
    pub edscr_ite: bool,
    pub edscr_txfull: bool,
    pub edscr_rxfull: bool,
    pub edscr_err: bool,
    pub edscr_a: bool,
    pub edscr_ma: bool,
    pub edscr_hde: bool,
    pub edscr_rw: u8,
    pub edscr_el: u8,
    pub dbgdtrrx: u32,
    pub dbgdtrtx: u32,
    pub edecr: u32,
    pub edrcr: u32,
    pub edprcr: u32,
    pub edprsr_sr: bool,
    pub edprsr_sdr: bool,
    pub eddfr: u32,
    pub dbgbvr: [u64; 6],
    pub dbgbcr: [u32; 6],
    pub dbgwvr: [u64; 4],
    pub dbgwcr: [u32; 4],
    pub fpsr_write_mask: u32,
    pub fpcr_write_mask: u32,
    pub cti_control: u32,
    pub cti_gate: u32,
    pub cti_outen: [u32; 2],
    pub pending_step: bool,
}

impl ArmV8aProfileState {
    pub fn new_aarch32(debug_base: u64, cti_base: u64) -> Self {
        let mut state = Self::new(debug_base, cti_base);
        state.edscr_rw = 0;
        state.edscr_el = 1;
        state
    }

    fn is_64_bit(&self) -> bool {
        self.edscr_rw & (1 << self.edscr_el) != 0
    }

    fn a32_get_reg(&self, register: u16) -> u32 {
        if register < 15 {
            self.x[register as usize] as u32
        } else {
            self.pc as u32
        }
    }

    fn a32_set_reg(&mut self, register: u16, value: u32) {
        if register < 15 {
            self.x[register as usize] = u64::from(value);
        } else {
            self.pc = u64::from(value);
        }
    }

    pub fn new(debug_base: u64, cti_base: u64) -> Self {
        Self {
            debug_base,
            cti_base,
            reset_pc: 0x1000,
            reset_psr: 0,
            pc: 0x1000,
            x: [0; 31],
            sp: 0,
            psr: 0,
            fp: [0; 32],
            fpsr: 0,
            fpexc: 1 << 30,
            fpcr: 0,
            // Requested halt.
            edscr_status: 0b010011,
            edscr_ite: true,
            edscr_txfull: false,
            edscr_rxfull: false,
            edscr_err: false,
            edscr_a: false,
            edscr_ma: false,
            edscr_hde: true,
            // 64-bit EL1: EDSCR.RW = 0b1111 (DDI0487 H9.2.48).
            edscr_rw: 0xF,
            edscr_el: 1,
            dbgdtrrx: 0,
            dbgdtrtx: 0,
            edecr: 0,
            edrcr: 0,
            edprcr: 0,
            edprsr_sr: false,
            edprsr_sdr: false,
            eddfr: 3 << 12,
            dbgbvr: [0; 6],
            dbgbcr: [0; 6],
            dbgwvr: [0; 4],
            dbgwcr: [0; 4],
            fpsr_write_mask: u32::MAX,
            fpcr_write_mask: u32::MAX,
            cti_control: 0,
            cti_gate: 0,
            cti_outen: [0; 2],
            pending_step: false,
        }
    }

    fn get_x(&self, register: u16) -> u64 {
        if register < 31 {
            self.x[register as usize]
        } else {
            self.sp
        }
    }

    fn set_x(&mut self, register: u16, value: u64) {
        if register < 31 {
            self.x[register as usize] = value;
        } else {
            self.sp = value;
        }
    }

    fn halted(&self) -> bool {
        !matches!(self.edscr_status, 0b000001 | 0b000010)
    }

    fn edscr(&mut self, memory: &mut HashMap<u64, u8>) -> u32 {
        if self.edscr_status == 0b000010 {
            if self.pending_step {
                self.pending_step = false;
                self.pc = self.pc.wrapping_add(4);
                self.edscr_status = 0b011011;
            } else if self.dbgbcr.iter().any(|control| control & 1 != 0)
                || self.dbgwcr.iter().any(|control| control & 1 != 0)
            {
                // Breakpoints are evaluated before executing the instruction
                // at the current PC; synchronous watchpoints cancel the
                // instruction before the data access (DDI0487 H2.2.5, D2.9).
                for _ in 0..=1024 {
                    if self.breakpoint_hit() {
                        self.edscr_status = 0b000111;
                        break;
                    }
                    let instruction = a_profile_read_memory_word(memory, self.pc);
                    if let Some((_, _, address, size, write)) =
                        self.a64_target_memory_access(instruction)
                        && self.watchpoint_hit(address, size, write)
                    {
                        self.edscr_status = 0b101011;
                        break;
                    }
                    self.execute_a64_target_memory(instruction, memory);
                    self.pc = self.pc.wrapping_add(4);
                }
            }
        }

        let mut value = u32::from(self.edscr_status & 0x3F);
        if self.edscr_ite {
            value |= 1 << 24;
        }
        if self.edscr_txfull {
            value |= 1 << 29;
        }
        if self.edscr_rxfull {
            value |= 1 << 30;
        }
        if self.edscr_err {
            value |= 1 << 6;
        }
        if self.edscr_a {
            value |= 1 << 7;
        }
        if self.edscr_ma {
            value |= 1 << 20;
        }
        if self.edscr_hde {
            value |= 1 << 14;
        }
        value |= u32::from(self.edscr_rw & 0xF) << 10;
        value |= u32::from(self.edscr_el & 0x3) << 8;
        value
    }

    fn breakpoint_hit(&self) -> bool {
        self.dbgbcr
            .iter()
            .enumerate()
            .any(|(index, control)| control & 1 != 0 && self.pc == self.dbgbvr[index])
    }

    fn a64_target_memory_access(&self, instruction: u32) -> Option<(u16, u16, u64, u64, bool)> {
        if !self.is_64_bit() {
            return None;
        }
        let kind = instruction & 0xFFFF_0C00;
        let size = match kind {
            0x3840_0400 => 1,
            0xB840_0400 => 4,
            0xF840_0400 => 8,
            0xB800_0400 => 4,
            0xF800_0400 => 8,
            _ => return None,
        };
        let write = matches!(kind, 0xB800_0400 | 0xF800_0400);
        let target = (instruction & 0x1F) as u16;
        let source = ((instruction >> 5) & 0x1F) as u16;
        let address = self.get_x(source);
        Some((source, target, address, size, write))
    }

    fn execute_a64_target_memory(&mut self, instruction: u32, memory: &mut HashMap<u64, u8>) {
        let Some((source, target, address, size, write)) =
            self.a64_target_memory_access(instruction)
        else {
            return;
        };
        if write {
            let value = self.get_x(target);
            match size {
                1 => {
                    let entry = memory.entry(address).or_insert(0);
                    *entry = value as u8;
                }
                4 => a_profile_write_memory_word(memory, address, value as u32),
                8 => {
                    a_profile_write_memory_word(memory, address, value as u32);
                    a_profile_write_memory_word(
                        memory,
                        address.wrapping_add(4),
                        (value >> 32) as u32,
                    );
                }
                _ => {}
            }
        } else {
            let value = match size {
                1 => u64::from(memory.get(&address).copied().unwrap_or(0)),
                4 => u64::from(a_profile_read_memory_word(memory, address)),
                8 => {
                    let low = a_profile_read_memory_word(memory, address);
                    let high = a_profile_read_memory_word(memory, address.wrapping_add(4));
                    u64::from(low) | (u64::from(high) << 32)
                }
                _ => 0,
            };
            self.set_x(target, value);
        }
        let immediate = u64::from((instruction >> 12) & 0x1FF);
        self.set_x(source, address.wrapping_add(immediate));
    }

    fn watchpoint_hit(&self, address: u64, size: u64, write: bool) -> bool {
        for index in 0..4 {
            let wcr = self.dbgwcr[index];
            if wcr & 1 == 0 {
                continue;
            }
            let ssc = (wcr >> 14) & 0x3;
            let hmc = (wcr >> 13) & 1;
            let pac = (wcr >> 1) & 0x3;
            if ssc != 0 {
                continue;
            }
            let el = self.edscr_el;
            let privilege_matches = if hmc == 0 {
                match pac {
                    0b01 => el == 1,
                    0b10 => el == 0,
                    0b11 => el <= 1,
                    _ => false,
                }
            } else {
                match pac {
                    0b00 => el == 2,
                    0b01 => matches!(el, 1..=3),
                    0b11 => true,
                    _ => false,
                }
            };
            if !privilege_matches {
                continue;
            }
            if (wcr >> 20) & 1 != 0 {
                continue;
            }
            let lsc = (wcr >> 3) & 0x3;
            if (write && lsc & 0b10 == 0) || (!write && lsc & 0b01 == 0) {
                continue;
            }
            let mut bas = (wcr >> 5) & 0xFF;
            let wvr = self.dbgwvr[index];
            if wvr & 4 != 0 {
                bas &= 0x0F;
            }
            if bas == 0 {
                continue;
            }
            let mask = (wcr >> 24) & 0x1F;
            if mask == 0 {
                let base = wvr & !3;
                let access_end = address.wrapping_add(size - 1);
                for bit in 0..8 {
                    if bas & (1 << bit) != 0 {
                        let byte = base.wrapping_add(bit as u64);
                        if byte >= address && byte <= access_end {
                            return true;
                        }
                    }
                }
            } else {
                let mask_bits = (1u64 << mask).wrapping_sub(1);
                let range_start = wvr & !mask_bits;
                let range_end = range_start.wrapping_add(mask_bits);
                let access_end = address.wrapping_add(size - 1);
                if address <= range_end && access_end >= range_start {
                    return true;
                }
            }
        }
        false
    }

    fn halt_request(&mut self) {
        self.edscr_status = 0b010011;
        self.pending_step = false;
    }

    fn restart_request(&mut self) {
        self.edprsr_sdr = true;
        self.edscr_status = 0b000010;
        self.pending_step = self.edecr & (1 << 2) != 0;
    }

    fn reset(&mut self) {
        self.pc = self.reset_pc;
        self.x = [0; 31];
        self.sp = 0;
        self.psr = self.reset_psr;
        self.fp = [0; 32];
        self.fpsr = 0;
        self.fpexc = 1 << 30;
        self.fpcr = 0;
        // Warm reset does not reset the debug registers (DDI0487 H2.2.4,
        // H9.2.10/H9.2.11).
        self.edprsr_sr = true;
        self.edprsr_sdr = false;
        self.pending_step = false;
        let catch_reset = self.edecr & (1 << 1) != 0 && self.edscr_hde;
        self.edscr_status = if catch_reset { 0b100111 } else { 0b000010 };
    }

    fn execute_instruction(&mut self, instruction: u32, memory: &mut HashMap<u64, u8>) {
        self.edscr_ite = true;
        self.edscr_txfull = false;
        self.edscr_rxfull = false;

        if !self.is_64_bit() {
            // AArch32 EDITR executes a T32 instruction whose first halfword
            // is in bits [15:0] (DDI0487 H4.3.1); swap to the builder order.
            let instruction = ((instruction & 0xFFFF) << 16) | ((instruction & 0xFFFF_0000) >> 16);
            self.execute_a32_instruction(instruction, memory);
            return;
        }

        // MOV X0, SP / MOV SP, X0. The SP alias selects SP_EL0 or SP_ELx
        // according to the current EL and SPSel (DDI0487 C6.2.4).
        if instruction == 0x9100_03E0 {
            self.set_x(0, self.sp);
            return;
        }
        if instruction == 0x9100_001F {
            self.sp = self.get_x(0);
            return;
        }

        // LDR/STR with post-index immediate.
        let load_store = instruction & 0xFFFF_0C00;
        if matches!(
            load_store,
            0xF840_0400 | 0xB840_0400 | 0x3840_0400 | 0xF800_0400 | 0xB800_0400
        ) {
            let target = (instruction & 0x1F) as u16;
            let source = ((instruction >> 5) & 0x1F) as u16;
            let immediate = u64::from((instruction >> 12) & 0x1FF);
            let address = self.get_x(source);
            match load_store {
                0x3840_0400 => {
                    let value = memory.get(&address).copied().unwrap_or(0) as u64;
                    self.set_x(target, value);
                }
                0xB840_0400 => {
                    let value = a_profile_read_memory_word(memory, address);
                    self.set_x(target, u64::from(value));
                }
                0xF840_0400 => {
                    let low = a_profile_read_memory_word(memory, address);
                    let high = a_profile_read_memory_word(memory, address.wrapping_add(4));
                    self.set_x(target, u64::from(low) | (u64::from(high) << 32));
                }
                0xB800_0400 => {
                    let value = self.get_x(target) as u32;
                    a_profile_write_memory_word(memory, address, value);
                }
                0xF800_0400 => {
                    let value = self.get_x(target);
                    a_profile_write_memory_word(memory, address, value as u32);
                    a_profile_write_memory_word(
                        memory,
                        address.wrapping_add(4),
                        (value >> 32) as u32,
                    );
                }
                _ => unreachable!(),
            }
            self.set_x(source, address.wrapping_add(immediate));
            return;
        }

        // MOV Xd, Vn.D[index]
        if instruction & 0xFFEF_FC00 == 0x4E08_3C00 {
            let index = (instruction >> 20) & 0x1;
            let source = ((instruction >> 5) & 0x1F) as usize;
            let target = (instruction & 0x1F) as u16;
            let value = if index == 0 {
                self.fp[source] as u64
            } else {
                (self.fp[source] >> 64) as u64
            };
            self.set_x(target, value);
            return;
        }

        // INS Vd.D[index], Xn
        if instruction & 0xFFEF_FC00 == 0x4E08_1C00 {
            let index = (instruction >> 20) & 0x1;
            let source = ((instruction >> 5) & 0x1F) as u16;
            let target = (instruction & 0x1F) as usize;
            let value = self.get_x(source);
            if index == 0 {
                self.fp[target] = (self.fp[target] & !u128::from(u64::MAX)) | u128::from(value);
            } else {
                self.fp[target] =
                    (self.fp[target] & u128::from(u64::MAX)) | (u128::from(value) << 64);
            }
            return;
        }

        let upper = instruction & 0xFFE0_0000;
        let is_mrs = match upper {
            0xD520_0000 => true,
            0xD500_0000 => false,
            _ => return,
        };
        let op0 = ((instruction >> 19) & 0x3) as u8;
        let op1 = ((instruction >> 16) & 0x7) as u8;
        let crn = ((instruction >> 12) & 0xF) as u8;
        let crm = ((instruction >> 8) & 0xF) as u8;
        let op2 = ((instruction >> 5) & 0x7) as u8;
        let rt = (instruction & 0x1F) as u16;

        match (op0, op1, crn, crm, op2) {
            // DBGDTR_EL0
            (2, 3, 0, 4, 0) => {
                if is_mrs {
                    let value = (u64::from(self.dbgdtrtx) << 32) | u64::from(self.dbgdtrrx);
                    self.set_x(rt, value);
                } else {
                    let value = self.get_x(rt);
                    self.dbgdtrrx = (value >> 32) as u32;
                    self.dbgdtrtx = value as u32;
                    self.edscr_txfull = true;
                }
            }
            // DBGDTRTX_EL0 / DBGDTRRX_EL0
            (2, 3, 0, 5, 0) => {
                if is_mrs {
                    let value = u64::from(self.dbgdtrrx);
                    self.set_x(rt, value);
                } else {
                    self.dbgdtrtx = self.get_x(rt) as u32;
                    self.edscr_txfull = true;
                }
            }
            // DLR_EL0
            (3, 3, 4, 5, 1) => {
                if is_mrs {
                    self.set_x(rt, self.pc);
                } else {
                    self.pc = self.get_x(rt);
                }
            }
            // DSPSR_EL0
            (3, 3, 4, 5, 0) => {
                if is_mrs {
                    self.set_x(rt, self.psr);
                } else {
                    self.psr = self.get_x(rt) & 0xFFFF_FFFF;
                }
            }
            // SP_EL0
            (3, 0, 4, 1, 0) => {
                if is_mrs {
                    self.set_x(rt, self.sp);
                } else {
                    self.sp = self.get_x(rt);
                }
            }
            // FPSR / FPCR
            (3, 3, 4, 4, 1) => {
                if is_mrs {
                    self.set_x(rt, u64::from(self.fpsr));
                } else {
                    self.fpsr = (self.get_x(rt) as u32) & self.fpsr_write_mask;
                }
            }
            (3, 3, 4, 4, 0) => {
                if is_mrs {
                    self.set_x(rt, u64::from(self.fpcr));
                } else {
                    self.fpcr = (self.get_x(rt) as u32) & self.fpcr_write_mask;
                }
            }
            _ => {}
        }
    }

    fn execute_a32_instruction(&mut self, instruction: u32, memory: &mut HashMap<u64, u8>) {
        // LDR Rt, [Rn], #imm
        if instruction & 0xFFF0_0F00 == 0xF850_0B00 {
            let source = ((instruction >> 16) & 0xF) as u16;
            let target = ((instruction >> 12) & 0xF) as u16;
            let immediate = instruction & 0xFF;
            let address = self.a32_get_reg(source);
            let value = a_profile_read_memory_word(memory, u64::from(address));
            self.a32_set_reg(target, value);
            self.a32_set_reg(source, address.wrapping_add(immediate));
            return;
        }

        // STR Rt, [Rn], #imm
        if instruction & 0xFFF0_0F00 == 0xF840_0B00 {
            let source = ((instruction >> 16) & 0xF) as u16;
            let target = ((instruction >> 12) & 0xF) as u16;
            let immediate = instruction & 0xFF;
            let address = self.a32_get_reg(source);
            let value = self.a32_get_reg(target);
            a_profile_write_memory_word(memory, u64::from(address), value);
            self.a32_set_reg(source, address.wrapping_add(immediate));
            return;
        }

        // VMRS Rt, FPSCR/FPEXC
        if instruction & 0xFFF0_0FFF == 0xEEF0_0A10 {
            let control = ((instruction >> 16) & 0xF) as u8;
            let target = ((instruction >> 12) & 0xF) as u16;
            let value = match control {
                1 => self.fpsr,
                8 => self.fpexc,
                _ => 0,
            };
            self.a32_set_reg(target, value);
            return;
        }
        // VMSR FPSCR/FPEXC, Rt
        if instruction & 0xFFF0_0FFF == 0xEEE0_0A10 {
            let control = ((instruction >> 16) & 0xF) as u8;
            let source = ((instruction >> 12) & 0xF) as u16;
            let value = self.a32_get_reg(source);
            match control {
                1 => self.fpsr = value,
                8 => self.fpexc = value,
                _ => {}
            }
            return;
        }

        // VMOV Vd, Rt, Rt2 / VMOV Rt, Rt2, Vd
        if instruction & 0xFFE0_0FF0 == 0xEC40_0B10 {
            let op = (instruction >> 20) & 0x1;
            let reg2 = ((instruction >> 16) & 0xF) as u16;
            let reg1 = ((instruction >> 12) & 0xF) as u16;
            let vector = (instruction & 0xF) as usize;
            if op == 0 {
                let low = self.a32_get_reg(reg1);
                let high = self.a32_get_reg(reg2);
                self.fp[vector] = u128::from(low) | (u128::from(high) << 32);
            } else {
                let value = self.fp[vector];
                self.a32_set_reg(reg1, value as u32);
                self.a32_set_reg(reg2, (value >> 32) as u32);
            }
            return;
        }

        // MOV Rd, Rm
        if instruction & 0x0FFF_0FF0 == 0x01A0_0000 {
            let rd = ((instruction >> 12) & 0xF) as u16;
            let rm = (instruction & 0xF) as u16;
            let value = if rm == 15 {
                self.pc.wrapping_add(8) as u32
            } else {
                self.a32_get_reg(rm)
            };
            self.a32_set_reg(rd, value);
            return;
        }

        // MCR / MRC
        if instruction & 0x0F00_0010 == 0x0E00_0010 {
            let op1 = ((instruction >> 21) & 0x7) as u8;
            let crn = ((instruction >> 16) & 0xF) as u8;
            let rt = ((instruction >> 12) & 0xF) as u16;
            let coproc = ((instruction >> 8) & 0xF) as u8;
            let op2 = ((instruction >> 5) & 0x7) as u8;
            let crm = (instruction & 0xF) as u8;
            let is_mrc = instruction & (1 << 20) != 0;

            match (coproc, op1, crn, crm, op2) {
                (14, 0, 0, 5, 0) => {
                    if is_mrc {
                        let value = self.dbgdtrrx;
                        self.a32_set_reg(rt, value);
                        self.edscr_rxfull = false;
                    } else {
                        self.dbgdtrtx = self.a32_get_reg(rt);
                        self.edscr_txfull = true;
                    }
                }
                (15, 3, 4, 5, 1) => {
                    if is_mrc {
                        let value = self.pc as u32;
                        self.a32_set_reg(rt, value);
                    } else {
                        let value = self.a32_get_reg(rt);
                        self.pc = u64::from(value);
                    }
                }
                (15, 3, 4, 5, 0) => {
                    if is_mrc {
                        let value = self.psr as u32;
                        self.a32_set_reg(rt, value);
                    } else {
                        let value = self.a32_get_reg(rt);
                        self.psr = u64::from(value);
                    }
                }
                _ => {}
            }
            return;
        }

        // MRS CPSR / SPSR
        if instruction & 0x0FFF_0FFF == 0x010F_0000 {
            let rd = ((instruction >> 12) & 0xF) as u16;
            let value = self.psr as u32;
            self.a32_set_reg(rd, value);
            return;
        }
        if instruction & 0x0FFF_0FFF == 0x014F_0000 {
            let rd = ((instruction >> 12) & 0xF) as u16;
            self.a32_set_reg(rd, 0);
            return;
        }

        // MSR CPSR
        if instruction & 0x0FFF_FFF0 == 0x012F_F000 {
            let rm = (instruction & 0xF) as u16;
            let value = self.a32_get_reg(rm);
            self.psr = u64::from(value);
        }
    }

    pub fn read_word(&mut self, address: u64, memory: &mut HashMap<u64, u8>) -> Option<u32> {
        if let Some(offset) = address.checked_sub(self.debug_base)
            && offset < 0x1000
        {
            let value = match offset {
                0x000 | 0x300 | 0xFB0 => 0,
                0x024 => self.edecr,
                0x080 => self.dbgdtrrx,
                0x084 => 0,
                0x088 => self.edscr(memory),
                0x08C => {
                    let value = self.dbgdtrtx;
                    if self.edscr_ma {
                        let address = self.get_x(0);
                        self.dbgdtrtx = a_profile_read_memory_word(memory, address);
                        self.set_x(0, address.wrapping_add(4));
                        self.edscr_txfull = true;
                    } else {
                        self.edscr_txfull = false;
                    }
                    value
                }
                0x090 => self.edrcr,
                0x310 => self.edprcr,
                0x314 => {
                    let mut value = 1;
                    if self.edprsr_sr {
                        value |= 1 << 3;
                    }
                    if self.halted() {
                        value |= 1 << 4;
                    }
                    if self.edprsr_sdr {
                        value |= 1 << 11;
                    }
                    // EDPRSR.SR and SDR are sticky and clear on read
                    // (DDI0487 H9.2.46).
                    self.edprsr_sr = false;
                    self.edprsr_sdr = false;
                    value
                }
                0x400..=0x45F => {
                    let relative = offset - 0x400;
                    let index = (relative / 16) as usize;
                    match relative % 16 {
                        0 => self.dbgbvr[index] as u32,
                        4 => (self.dbgbvr[index] >> 32) as u32,
                        8 => self.dbgbcr[index],
                        _ => 0,
                    }
                }
                0x800..=0x83F => {
                    let relative = offset - 0x800;
                    let index = (relative / 16) as usize;
                    match relative % 16 {
                        0 => self.dbgwvr[index] as u32,
                        4 => (self.dbgwvr[index] >> 32) as u32,
                        8 => self.dbgwcr[index],
                        _ => 0,
                    }
                }
                0xD28 => self.eddfr,
                _ => 0,
            };
            return Some(value);
        }

        if let Some(offset) = address.checked_sub(self.cti_base)
            && offset < 0x1000
        {
            let value = match offset {
                0x000 => self.cti_control,
                0x010 | 0x01C => 0,
                0x0A0 => self.cti_outen[0],
                0x0A4 => self.cti_outen[1],
                0x134 => 0,
                0x140 => self.cti_gate,
                _ => 0,
            };
            return Some(value);
        }

        None
    }

    pub fn write_word(&mut self, address: u64, value: u32, memory: &mut HashMap<u64, u8>) -> bool {
        if let Some(offset) = address.checked_sub(self.debug_base)
            && offset < 0x1000
        {
            match offset {
                0x000 | 0x300 | 0xFB0 => {}
                0x024 => self.edecr = value,
                0x080 => {
                    self.dbgdtrrx = value;
                    if self.edscr_ma {
                        let address = self.get_x(0);
                        a_profile_write_memory_word(memory, address, value);
                        self.set_x(0, address.wrapping_add(4));
                    } else {
                        self.edscr_rxfull = true;
                    }
                }
                0x084 => self.execute_instruction(value, memory),
                0x088 => {
                    self.edscr_ma = value & (1 << 20) != 0;
                    self.edscr_hde = value & (1 << 14) != 0;
                }
                0x08C => self.dbgdtrtx = value,
                0x090 => {
                    self.edrcr = value;
                    if value & (1 << 2) != 0 {
                        self.edscr_err = false;
                        self.edscr_a = false;
                    }
                }
                0x310 => {
                    self.edprcr = value;
                    if value & (1 << 1) != 0 {
                        self.reset();
                    }
                }
                0x314 => {}
                0x400..=0x45F => {
                    let relative = offset - 0x400;
                    let index = (relative / 16) as usize;
                    match relative % 16 {
                        0 => {
                            self.dbgbvr[index] =
                                (self.dbgbvr[index] & 0xFFFF_FFFF_0000_0000) | u64::from(value);
                        }
                        4 => {
                            self.dbgbvr[index] =
                                (self.dbgbvr[index] & 0xFFFF_FFFF) | (u64::from(value) << 32);
                        }
                        8 => self.dbgbcr[index] = value,
                        _ => {}
                    }
                }
                0x800..=0x83F => {
                    let relative = offset - 0x800;
                    let index = (relative / 16) as usize;
                    match relative % 16 {
                        0 => {
                            self.dbgwvr[index] =
                                (self.dbgwvr[index] & 0xFFFF_FFFF_0000_0000) | u64::from(value);
                        }
                        4 => {
                            self.dbgwvr[index] =
                                (self.dbgwvr[index] & 0xFFFF_FFFF) | (u64::from(value) << 32);
                        }
                        8 => self.dbgwcr[index] = value,
                        _ => {}
                    }
                }
                _ => {}
            }
            return true;
        }

        if let Some(offset) = address.checked_sub(self.cti_base)
            && offset < 0x1000
        {
            match offset {
                0x000 => self.cti_control = value,
                0x010 => {}
                0x01C => {
                    if value & 1 != 0 {
                        self.halt_request();
                    }
                    if value & 2 != 0 {
                        self.restart_request();
                    }
                }
                0x0A0 => self.cti_outen[0] = value,
                0x0A4 => self.cti_outen[1] = value,
                0x140 => self.cti_gate = value,
                _ => {}
            }
            return true;
        }

        false
    }
}

#[derive(Debug)]
pub struct AProfileState {
    pub base: u64,
    pub reset_pc: u32,
    pub pc: u32,
    // User/System register bank for r0-r14. R0-R7 are shared with all modes;
    // r8-r12 are shared except in FIQ; r13/r14 are banked per mode.
    pub regs: [u32; 15],
    pub fiq_r8_12: [u32; 5],
    pub fiq_sp: u32,
    pub fiq_lr: u32,
    pub irq_sp: u32,
    pub irq_lr: u32,
    pub svc_sp: u32,
    pub svc_lr: u32,
    pub abt_sp: u32,
    pub abt_lr: u32,
    pub und_sp: u32,
    pub und_lr: u32,
    pub cpsr: u32,
    pub spsr: u32,
    pub dbgdscr_halted: bool,
    pub dbgdscr_restarted: bool,
    pub dbgdscr_moe: u8,
    pub dbgdscr_itren: bool,
    pub dbgdscr_hdbgen: bool,
    pub dbgdscr_mdbgen: bool,
    pub dbgdscr_extdccmode: u8,
    pub dbgdscr_instrcoml_l: bool,
    pub dbgdscr_txfull_l: bool,
    pub dbgdscr_rxfull_l: bool,
    pub dbgdscr_sdabort_l: bool,
    pub dbgvcr: u32,
    pub dbgprcr: u32,
    pub dbgprsr_sr: bool,
    pub dbgdidr: u32,
    pub dbgdrcr: u32,
    pub dbgdtrrx: u32,
    pub dbgdtrtx: u32,
    pub fast_instruction: Option<u32>,
    pub dbgbvr: [u32; 8],
    pub dbgbcr: [u32; 8],
    pub dbgwvr: [u32; 16],
    pub dbgwcr: [u32; 16],
    pub fpsr: u32,
    pub fpexc: u32,
    pub cpacr: u32,
    pub mvfr0: u32,
    pub fp: [u64; 16],
    pub fault_ranges: Vec<(u32, u32)>,
}

impl AProfileState {
    fn mode(&self) -> u32 {
        self.cpsr & 0x1F
    }

    fn privileged(&self) -> bool {
        // USR is PL0 and shares the user bank with SYS. Treat an unset mode as
        // privileged so tests can leave CPSR at zero.
        self.mode() != 0x10
    }

    fn read_reg(&self, reg: usize) -> u32 {
        match reg {
            0..=7 => self.regs[reg],
            8..=12 if self.mode() == 0x11 => self.fiq_r8_12[reg - 8],
            8..=12 => self.regs[reg],
            13 => match self.mode() {
                0x11 => self.fiq_sp,
                0x12 => self.irq_sp,
                0x13 => self.svc_sp,
                0x17 => self.abt_sp,
                0x1B => self.und_sp,
                _ => self.regs[13],
            },
            14 => match self.mode() {
                0x11 => self.fiq_lr,
                0x12 => self.irq_lr,
                0x13 => self.svc_lr,
                0x17 => self.abt_lr,
                0x1B => self.und_lr,
                _ => self.regs[14],
            },
            15 => {
                // DDI0406C.b Table C5-1: ARM reads PC+8, Thumb reads PC+4.
                let offset = if self.cpsr & (1 << 5) != 0 { 4 } else { 8 };
                self.pc.wrapping_add(offset)
            }
            _ => 0,
        }
    }

    fn write_reg(&mut self, reg: usize, value: u32) {
        match reg {
            0..=7 => self.regs[reg] = value,
            8..=12 if self.mode() == 0x11 => self.fiq_r8_12[reg - 8] = value,
            8..=12 => self.regs[reg] = value,
            13 => match self.mode() {
                0x11 => self.fiq_sp = value,
                0x12 => self.irq_sp = value,
                0x13 => self.svc_sp = value,
                0x17 => self.abt_sp = value,
                0x1B => self.und_sp = value,
                _ => self.regs[13] = value,
            },
            14 => match self.mode() {
                0x11 => self.fiq_lr = value,
                0x12 => self.irq_lr = value,
                0x13 => self.svc_lr = value,
                0x17 => self.abt_lr = value,
                0x1B => self.und_lr = value,
                _ => self.regs[14] = value,
            },
            15 => self.pc = value,
            _ => {}
        }
    }

    fn big_endian(&self) -> bool {
        self.cpsr & (1 << 9) != 0
    }

    fn memory_read_word(&self, memory: &HashMap<u64, u8>, address: u64) -> u32 {
        let mut bytes = [0u8; 4];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = memory.get(&(address + index as u64)).copied().unwrap_or(0);
        }
        if self.big_endian() {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        }
    }

    fn memory_write_word(&self, memory: &mut HashMap<u64, u8>, address: u64, value: u32) {
        let bytes = if self.big_endian() {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        };
        for (index, byte) in bytes.into_iter().enumerate() {
            memory.insert(address + index as u64, byte);
        }
    }

    fn memory_read_byte(&self, memory: &HashMap<u64, u8>, address: u64) -> u8 {
        memory.get(&address).copied().unwrap_or(0)
    }

    fn memory_write_byte(&self, memory: &mut HashMap<u64, u8>, address: u64, value: u8) {
        memory.insert(address, value);
    }

    fn fault_range_hit(&self, address: u32, size: u32) -> bool {
        let Some(end) = address.checked_add(size) else {
            return true;
        };
        self.fault_ranges
            .iter()
            .any(|&(start, range_end)| address < range_end && end > start)
    }

    fn debug_memory_fault(&self, address: u32, size: u32) -> bool {
        address & (size - 1) != 0 || self.fault_range_hit(address, size)
    }

    fn signal_data_abort(&mut self) {
        self.dbgdscr_sdabort_l = true;
        self.dbgdscr_instrcoml_l = true;
        self.dbgdscr_txfull_l = false;
    }

    fn dbgdscr(&mut self, memory: &mut HashMap<u64, u8>) -> u32 {
        if !self.dbgdscr_halted {
            self.poll_running(memory);
        }
        let mut value = 0;
        if self.dbgdscr_halted {
            value |= 1;
        }
        if self.dbgdscr_restarted {
            value |= 1 << 1;
        }
        value |= u32::from(self.dbgdscr_moe & 0xF) << 2;
        if self.dbgdscr_itren {
            value |= 1 << 13;
        }
        if self.dbgdscr_hdbgen {
            value |= 1 << 14;
        }
        if self.dbgdscr_mdbgen {
            value |= 1 << 15;
        }
        value |= u32::from(self.dbgdscr_extdccmode & 3) << 20;
        if self.dbgdscr_instrcoml_l {
            value |= 1 << 24;
        }
        if self.dbgdscr_txfull_l {
            value |= (1 << 26) | (1 << 29);
        }
        if self.dbgdscr_sdabort_l {
            value |= 1 << 6;
        }
        if self.dbgdscr_rxfull_l {
            value |= (1 << 27) | (1 << 30);
        }
        value
    }

    fn poll_running(&mut self, memory: &mut HashMap<u64, u8>) {
        if self.dbgdscr_halted {
            return;
        }
        let has_bp = self.dbgbcr.iter().any(|bcr| *bcr & 1 != 0);
        let has_wp = self.dbgwcr.iter().any(|wcr| *wcr & 1 != 0);
        if !has_bp && !has_wp {
            return;
        }
        // Breakpoint comparators are tested before committing each instruction
        // (DDI0406C.b C3.3.1). Watchpoints on a data access are synchronous and
        // cancel the instruction before the access is observed (C3.4).
        for _ in 0..=1024 {
            if self.breakpoint_hit() {
                self.dbgdscr_halted = true;
                self.dbgdscr_restarted = true;
                self.dbgdscr_moe = 1;
                return;
            }
            let pc = self.pc;
            if self.cpsr & (1 << 5) != 0 {
                // Model minimal Thumb execution: keep the fetched halfword and
                // advance PC by 2 bytes so PC, step, and breakpoint checks run.
                let halfword = if pc & 2 != 0 {
                    (self.memory_read_word(memory, u64::from(pc & !3)) >> 16) as u16
                } else {
                    self.memory_read_word(memory, u64::from(pc & !3)) as u16
                };
                // MOVS Rd, #imm8 (T1).
                if halfword & 0xF800 == 0x2000 {
                    let rd = ((halfword >> 8) & 0x7) as usize;
                    let value = u32::from(halfword & 0xFF);
                    self.write_reg(rd, value);
                }
                self.pc = pc.wrapping_add(2);
                continue;
            }
            let instruction = self.memory_read_word(memory, u64::from(pc));
            let accesses = self.a32_target_memory_accesses(instruction);
            if accesses
                .iter()
                .any(|&(address, size, write)| self.watchpoint_hit(address, size, write))
            {
                self.dbgdscr_halted = true;
                self.dbgdscr_restarted = true;
                self.dbgdscr_moe = 0b1010;
                return;
            }
            if instruction & 0x0FFF_FFF0 == 0x012F_FF10 {
                // BX Rm: bit 0 of the target selects Thumb state.
                let rm = (instruction & 0xF) as usize;
                let target = self.read_reg(rm);
                if target & 1 != 0 {
                    self.cpsr |= 1 << 5;
                } else {
                    self.cpsr &= !(1 << 5);
                }
                self.pc = target & !1;
                continue;
            }
            self.execute_a32_target_memory(instruction, memory);
            self.pc = pc.wrapping_add(4);
        }
    }

    fn a32_block_transfer(&self, instruction: u32) -> Option<(usize, bool, bool, u32, Vec<usize>)> {
        if instruction & 0x0E00_0000 != 0x0800_0000 {
            return None;
        }
        let reg_list = instruction & 0xFFFF;
        if reg_list == 0 {
            return None;
        }
        let pre_indexed = instruction & (1 << 24) != 0;
        let up = instruction & (1 << 23) != 0;
        let writeback = instruction & (1 << 21) != 0;
        let load = instruction & (1 << 20) != 0;
        let rn = ((instruction >> 16) & 0xF) as usize;
        let count = reg_list.count_ones();
        let base = self.read_reg(rn);
        let start = match (pre_indexed, up) {
            (false, true) => base,
            (true, true) => base.wrapping_add(4),
            (false, false) => base.wrapping_sub(4 * count).wrapping_add(4),
            (true, false) => base.wrapping_sub(4 * count),
        };
        let registers: Vec<usize> = (0..15).filter(|reg| reg_list & (1 << reg) != 0).collect();
        Some((rn, writeback, load, start, registers))
    }

    fn a32_target_memory_accesses(&self, instruction: u32) -> Vec<(u32, u32, bool)> {
        // Single data transfer, immediate, pre-indexed, no writeback.
        if instruction & 0x0C00_0000 == 0x0400_0000
            && instruction & (1 << 25) == 0
            && instruction & (1 << 24) != 0
            && instruction & (1 << 23) != 0
            && instruction & (1 << 21) == 0
        {
            let byte = instruction & (1 << 22) != 0;
            let load = instruction & (1 << 20) != 0;
            let rn = ((instruction >> 16) & 0xF) as usize;
            let address = self.read_reg(rn).wrapping_add(instruction & 0xFFF);
            return vec![(address, if byte { 1 } else { 4 }, !load)];
        }
        // LDM/STM block transfers.
        if let Some((_, _, load, start, registers)) = self.a32_block_transfer(instruction) {
            return registers
                .into_iter()
                .enumerate()
                .map(|(index, _)| (start.wrapping_add((index as u32) * 4), 4, !load))
                .collect();
        }
        Vec::new()
    }

    fn execute_a32_target_memory(&mut self, instruction: u32, memory: &mut HashMap<u64, u8>) {
        // Single data transfer.
        if instruction & 0x0C00_0000 == 0x0400_0000
            && instruction & (1 << 25) == 0
            && instruction & (1 << 24) != 0
            && instruction & (1 << 23) != 0
            && instruction & (1 << 21) == 0
        {
            let byte = instruction & (1 << 22) != 0;
            let load = instruction & (1 << 20) != 0;
            let rn = ((instruction >> 16) & 0xF) as usize;
            let rt = ((instruction >> 12) & 0xF) as usize;
            let address = self.read_reg(rn).wrapping_add(instruction & 0xFFF);
            if load {
                let value = if byte {
                    u32::from(self.memory_read_byte(memory, u64::from(address)))
                } else {
                    self.memory_read_word(memory, u64::from(address))
                };
                self.write_reg(rt, value);
            } else if byte {
                let value = self.read_reg(rt) as u8;
                self.memory_write_byte(memory, u64::from(address), value);
            } else {
                let value = self.read_reg(rt);
                self.memory_write_word(memory, u64::from(address), value);
            }
            return;
        }
        // LDM/STM block transfers.
        if let Some((rn, writeback, load, start, registers)) = self.a32_block_transfer(instruction)
        {
            let base = self.read_reg(rn);
            for (index, reg) in registers.iter().copied().enumerate() {
                let address = start.wrapping_add((index as u32) * 4);
                if load {
                    let value = self.memory_read_word(memory, u64::from(address));
                    self.write_reg(reg, value);
                } else {
                    let value = self.read_reg(reg);
                    self.memory_write_word(memory, u64::from(address), value);
                }
            }
            if writeback {
                let count = registers.len() as u32;
                let new_base = if instruction & (1 << 23) != 0 {
                    base.wrapping_add(4 * count)
                } else {
                    base.wrapping_sub(4 * count)
                };
                self.write_reg(rn, new_base);
            }
        }
    }

    fn watchpoint_hit(&self, address: u32, size: u32, write: bool) -> bool {
        for index in 0..16 {
            let wcr = self.dbgwcr[index];
            if wcr & 1 == 0 {
                continue;
            }
            // Model unlinked watchpoints in non-secure and non-hyp state only.
            // PAC=01 selects PL1, PAC=10 selects PL0, and PAC=11 selects both.
            let ssc = (wcr >> 14) & 0x3;
            let hmc = (wcr >> 13) & 1;
            let pac = (wcr >> 1) & 0x3;
            let pac_matches = match pac {
                0b01 => self.privileged(),
                0b10 => !self.privileged(),
                0b11 => true,
                _ => false,
            };
            if ssc != 0 || hmc != 0 || !pac_matches {
                continue;
            }
            let wt = (wcr >> 20) & 1;
            if wt != 0 {
                continue;
            }
            let lsc = (wcr >> 3) & 0x3;
            if (write && lsc & 0b10 == 0) || (!write && lsc & 0b01 == 0) {
                continue;
            }
            let mut bas = (wcr >> 5) & 0xFF;
            let wvr = self.dbgwvr[index];
            if wvr & 4 != 0 {
                bas &= 0x0F;
            }
            if bas == 0 {
                continue;
            }
            let mask = (wcr >> 24) & 0x1F;
            if mask == 0 {
                let base = wvr & !3;
                let access_end = address.wrapping_add(size - 1);
                for bit in 0..8 {
                    if bas & (1 << bit) != 0 {
                        let byte = base.wrapping_add(bit as u32);
                        if byte >= address && byte <= access_end {
                            return true;
                        }
                    }
                }
            } else {
                let mask_bits = (1u32 << mask).wrapping_sub(1);
                let range_start = wvr & !mask_bits;
                let range_end = range_start.wrapping_add(mask_bits);
                let access_end = address.wrapping_add(size - 1);
                if address <= range_end && access_end >= range_start {
                    return true;
                }
            }
        }
        false
    }

    fn breakpoint_address_match(&self, bcr: u32, bvr: u32) -> bool {
        if (bvr & !3) != (self.pc & !3) {
            return false;
        }
        let bas = (bcr >> 5) & 0xF;
        if self.cpsr & (1 << 5) != 0 {
            if self.pc & 2 != 0 {
                (bas & 0b1100) == 0b1100
            } else {
                (bas & 0b0011) == 0b0011
            }
        } else {
            // ARM instruction address matching requires BAS=1111.
            bas == 0b1111
        }
    }

    fn breakpoint_hit(&self) -> bool {
        for (index, bcr) in self.dbgbcr.iter().copied().enumerate() {
            if bcr & 1 == 0 {
                continue;
            }
            let breakpoint_type = (bcr >> 20) & 0xF;
            let address_match = self.breakpoint_address_match(bcr, self.dbgbvr[index]);
            match breakpoint_type {
                0 if address_match => return true,
                4 if !address_match => return true,
                _ => {}
            }
        }
        false
    }

    fn write_dbgdrcr(&mut self, value: u32) {
        self.dbgdrcr = value;
        if value & (1 << 2) != 0 {
            self.dbgdscr_sdabort_l = false;
        }
        if value & 1 != 0 {
            self.dbgdscr_halted = true;
            // DBGDSCR.RESTARTED remains 1 if the processor re-enters Debug
            // state (DDI0406C.b C11.11.31).
            self.dbgdscr_moe = 0;
        }
        if value & 2 != 0 {
            self.dbgdscr_halted = false;
            self.dbgdscr_restarted = true;
            self.dbgdscr_moe = 0;
        }
    }

    fn write_dbgprcr(&mut self, value: u32) {
        self.dbgprcr = value;
        if value & 2 != 0 {
            let catch_reset = self.dbgvcr & 1 != 0 && self.dbgdscr_hdbgen;
            self.pc = self.reset_pc;
            self.regs = [0; 15];
            self.fiq_r8_12 = [0; 5];
            self.fiq_sp = 0;
            self.fiq_lr = 0;
            self.irq_sp = 0;
            self.irq_lr = 0;
            self.svc_sp = 0;
            self.svc_lr = 0;
            self.abt_sp = 0;
            self.abt_lr = 0;
            self.und_sp = 0;
            self.und_lr = 0;
            self.cpsr = 0;
            self.spsr = 0;
            self.fp = [0; 16];
            self.cpacr = 0xC000_0000;
            self.fpexc = 0;
            self.dbgdscr_sdabort_l = false;
            // Warm reset must not affect the debug session
            // (DDI0406C.b C7.4); breakpoint registers survive.
            self.dbgdscr_halted = catch_reset;
            if !catch_reset {
                self.dbgdscr_restarted = true;
            }
            self.dbgdscr_moe = if catch_reset { 5 } else { 0 };
            self.dbgprsr_sr = true;
        }
    }

    fn execute_instruction(&mut self, instr: u32, memory: &mut HashMap<u64, u8>) {
        self.dbgdscr_instrcoml_l = true;
        self.dbgdscr_txfull_l = false;

        // MOV Rd, Rm
        if instr & 0x0FFF_0FF0 == 0x01A0_0000 {
            let rd = ((instr >> 12) & 0xF) as usize;
            let rm = (instr & 0xF) as usize;
            let value = self.read_reg(rm);
            self.write_reg(rd, value);
            return;
        }

        // LDC p14, c5, [Rn], #imm
        if instr & 0x0FF0_FFFF == 0x0CB0_5E01 {
            let rn = ((instr >> 16) & 0xF) as usize;
            let increment = (instr & 0xFF) * 4;
            let address = self.read_reg(rn);
            if self.debug_memory_fault(address, 4) {
                self.signal_data_abort();
                return;
            }
            self.dbgdtrtx = self.memory_read_word(memory, u64::from(address));
            self.dbgdscr_txfull_l = true;
            self.write_reg(rn, address.wrapping_add(increment));
            return;
        }

        // STC p14, c5, [Rn], #imm
        if instr & 0x0FF0_FFFF == 0x0CA0_5E01 {
            let rn = ((instr >> 16) & 0xF) as usize;
            let increment = (instr & 0xFF) * 4;
            let address = self.read_reg(rn);
            if self.debug_memory_fault(address, 4) {
                // STC consumes DBGDTRRX before taking the data abort.
                self.dbgdscr_rxfull_l = false;
                self.signal_data_abort();
                return;
            }
            self.memory_write_word(memory, u64::from(address), self.dbgdtrrx);
            self.dbgdscr_rxfull_l = false;
            self.write_reg(rn, address.wrapping_add(increment));
            return;
        }

        // VMOV r0, r1, Dm / VMOV Dm, r0, r1
        if instr & 0xFFEF_0FF0 == 0xEC41_0B10 {
            let op = (instr >> 20) & 1;
            let index = (instr & 0xF) as usize;
            if index < self.fp.len() {
                if op == 1 {
                    let value = self.fp[index];
                    self.write_reg(0, value as u32);
                    self.write_reg(1, (value >> 32) as u32);
                } else {
                    let value = u64::from(self.read_reg(0)) | (u64::from(self.read_reg(1)) << 32);
                    self.fp[index] = value;
                }
            }
            return;
        }

        // VMRS Rt, FPSCR/FPEXC
        if instr & 0x0FF0_0FFF == 0x0EF0_0A10 {
            let control = ((instr >> 16) & 0xF) as u8;
            let rt = ((instr >> 12) & 0xF) as usize;
            let value = match control {
                1 => self.fpsr,
                7 => self.mvfr0,
                8 => self.fpexc,
                _ => 0,
            };
            self.write_reg(rt, value);
            return;
        }
        // VMSR FPSCR/FPEXC, Rt
        if instr & 0x0FF0_0FFF == 0x0EE0_0A10 {
            let control = ((instr >> 16) & 0xF) as u8;
            let rt = ((instr >> 12) & 0xF) as usize;
            let value = self.read_reg(rt);
            match control {
                1 => self.fpsr = value,
                8 => self.fpexc = value,
                _ => {}
            }
            return;
        }

        // MCR / MRC
        if instr & 0x0F00_0010 == 0x0E00_0010 {
            let op1 = (instr >> 21) & 0x7;
            let crn = (instr >> 16) & 0xF;
            let rt = ((instr >> 12) & 0xF) as usize;
            let coproc = (instr >> 8) & 0xF;
            let op2 = (instr >> 5) & 0x7;
            let crm = instr & 0xF;
            let is_mrc = instr & (1 << 20) != 0;
            if coproc == 14 && op1 == 0 && crn == 0 && crm == 5 && op2 == 0 {
                if is_mrc {
                    let value = self.dbgdtrrx;
                    self.write_reg(rt, value);
                    self.dbgdscr_rxfull_l = false;
                } else {
                    self.dbgdtrtx = self.read_reg(rt);
                    self.dbgdscr_txfull_l = true;
                }
            } else if coproc == 15 && op1 == 0 && crn == 1 && crm == 0 && op2 == 2 {
                if is_mrc {
                    self.write_reg(rt, self.cpacr);
                } else {
                    self.cpacr = self.read_reg(rt);
                }
            }
            return;
        }

        // MRS / MRS SPSR
        if instr & 0x0FFF_0FFF == 0x010F_0000 {
            let rd = ((instr >> 12) & 0xF) as usize;
            let value = if instr & (1 << 22) != 0 {
                self.spsr
            } else {
                self.cpsr
            };
            self.write_reg(rd, value);
            return;
        }
        if instr & 0x0FFF_0FFF == 0x014F_0000 {
            let rd = ((instr >> 12) & 0xF) as usize;
            self.write_reg(rd, self.spsr);
            return;
        }

        // MSR CPSR, Rm
        if instr & 0x0FFF_FFF0 == 0x012F_F000 {
            let rm = (instr & 0xF) as usize;
            self.cpsr = self.read_reg(rm);
        }
    }

    pub fn read_debug_word(&mut self, address: u64, memory: &mut HashMap<u64, u8>) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        if offset >= 0x1000 {
            return None;
        }
        let value = match offset {
            0x000 => self.dbgdidr,
            0x01C => self.dbgvcr,
            0x028 | 0x02C | 0xFB0 => 0,
            0x080 => self.dbgdtrrx,
            0x084 => 0,
            0x088 => self.dbgdscr(memory),
            0x08C => {
                let value = self.dbgdtrtx;
                self.dbgdscr_txfull_l = false;
                if self.dbgdscr_extdccmode == 2
                    && let Some(instruction) = self.fast_instruction
                {
                    self.execute_instruction(instruction, memory);
                }
                value
            }
            0x090 => self.dbgdrcr,
            0x100..=0x11C => self.dbgbvr[((offset - 0x100) / 4) as usize],
            0x140..=0x15C => self.dbgbcr[((offset - 0x140) / 4) as usize],
            0x180..=0x1BC => self.dbgwvr[((offset - 0x180) / 4) as usize],
            0x1C0..=0x1FC => self.dbgwcr[((offset - 0x1C0) / 4) as usize],
            0x310 => self.dbgprcr,
            0x314 => {
                let mut value = 1;
                if self.dbgprsr_sr {
                    value |= 1 << 3;
                }
                if self.dbgdscr_halted {
                    value |= 1 << 4;
                }
                // DBGPRSR.SR is sticky and clears on read
                // (DDI0406C.b C11.11.41).
                self.dbgprsr_sr = false;
                value
            }
            _ => 0,
        };
        Some(value)
    }

    pub fn write_debug_word(
        &mut self,
        address: u64,
        value: u32,
        memory: &mut HashMap<u64, u8>,
    ) -> bool {
        let Some(offset) = address.checked_sub(self.base) else {
            return false;
        };
        if offset >= 0x1000 {
            return false;
        }
        match offset {
            0x000 => {}
            0x01C => self.dbgvcr = value,
            0x028 | 0x02C | 0xFB0 => {}
            0x080 => {
                // Reject writes when DBGDSCR.RXfull is set and keep the previous
                // value, matching hardware.
                if !self.dbgdscr_rxfull_l {
                    self.dbgdtrrx = value;
                    self.dbgdscr_rxfull_l = true;
                    if self.dbgdscr_extdccmode == 2
                        && let Some(instruction) = self.fast_instruction
                    {
                        self.execute_instruction(instruction, memory);
                    }
                }
            }
            0x084 => {
                if self.dbgdscr_extdccmode == 2 {
                    self.fast_instruction = Some(value);
                } else {
                    self.execute_instruction(value, memory);
                }
            }
            0x088 => {
                self.dbgdscr_itren = value & (1 << 13) != 0;
                self.dbgdscr_hdbgen = value & (1 << 14) != 0;
                self.dbgdscr_mdbgen = value & (1 << 15) != 0;
                let extdccmode = ((value >> 20) & 0x3) as u8;
                if extdccmode != 2 {
                    self.fast_instruction = None;
                }
                self.dbgdscr_extdccmode = extdccmode;
            }
            0x08C => self.dbgdtrtx = value,
            0x090 => self.write_dbgdrcr(value),
            0x100..=0x11C => self.dbgbvr[((offset - 0x100) / 4) as usize] = value,
            0x140..=0x15C => self.dbgbcr[((offset - 0x140) / 4) as usize] = value,
            0x180..=0x1BC => self.dbgwvr[((offset - 0x180) / 4) as usize] = value,
            0x1C0..=0x1FC => self.dbgwcr[((offset - 0x1C0) / 4) as usize] = value,
            0x310 => self.write_dbgprcr(value),
            0x314 => {}
            _ => {}
        }
        true
    }
}

impl AProfileState {
    pub fn new(base: u64) -> Self {
        Self {
            base,
            reset_pc: 0x1000,
            pc: 0x1000,
            regs: [0; 15],
            fiq_r8_12: [0; 5],
            fiq_sp: 0,
            fiq_lr: 0,
            irq_sp: 0,
            irq_lr: 0,
            svc_sp: 0,
            svc_lr: 0,
            abt_sp: 0,
            abt_lr: 0,
            und_sp: 0,
            und_lr: 0,
            cpsr: 0,
            spsr: 0,
            dbgdscr_halted: true,
            dbgdscr_restarted: false,
            dbgdscr_moe: 0,
            dbgdscr_itren: false,
            dbgdscr_hdbgen: true,
            dbgdscr_mdbgen: false,
            dbgdscr_extdccmode: 0,
            dbgdscr_instrcoml_l: true,
            dbgdscr_txfull_l: false,
            dbgdscr_rxfull_l: false,
            dbgdscr_sdabort_l: false,
            dbgvcr: 0,
            dbgprcr: 0,
            dbgprsr_sr: false,
            // TMS570LC43X: 8 breakpoints, 8 watchpoints, v7 Debug (rev 0x12).
            dbgdidr: 0x7704_0012,
            dbgdrcr: 0,
            dbgdtrrx: 0,
            dbgdtrtx: 0,
            fast_instruction: None,
            dbgbvr: [0; 8],
            dbgbcr: [0; 8],
            dbgwvr: [0; 16],
            dbgwcr: [0; 16],
            fpsr: 0,
            fpexc: 1 << 30,
            cpacr: 0xC000_0000,
            mvfr0: 0x1011_0221,
            fp: [0; 16],
            fault_ranges: Vec::new(),
        }
    }
}
