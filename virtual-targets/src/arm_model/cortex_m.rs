use super::ArmTargetState;

pub const CPUID: u64 = 0xE000_ED00;
pub const VTOR: u64 = 0xE000_ED08;
pub const AIRCR: u64 = 0xE000_ED0C;
pub const DFSR: u64 = 0xE000_ED30;
pub const ID_PFR1: u64 = 0xE000_ED44;
pub const DHCSR: u64 = 0xE000_EDF0;
pub const DCRSR: u64 = 0xE000_EDF4;
pub const DCRDR: u64 = 0xE000_EDF8;
pub const DEMCR: u64 = 0xE000_EDFC;
pub const MVFR0: u64 = 0xE000_EF40;
pub const MVFR1: u64 = 0xE000_EF44;
pub const FP_CTRL: u64 = 0xE000_2000;
pub const FP_COMP0: u64 = 0xE000_2008;
pub const FP_COMP_COUNT: usize = 8;
pub const DHCSR_DBGKEY: u32 = 0xA05F << 16;
pub const DFSR_HALTED: u32 = 1 << 0;
pub const DFSR_BKPT: u32 = 1 << 1;
pub const DFSR_DWTTRAP: u32 = 1 << 2;
pub const DFSR_VCATCH: u32 = 1 << 3;
pub const DEMCR_TRCENA: u32 = 1 << 24;
pub const DWT_CTRL: u64 = 0xE000_1000;
pub const DWT_COMP0: u64 = 0xE000_1020;
pub const DWT_MASK0: u64 = 0xE000_1024;
pub const DWT_FUNCTION0: u64 = 0xE000_1028;
pub const DHCSR_S_LOCKUP: u32 = 1 << 19;
pub const DHCSR_S_SLEEP: u32 = 1 << 18;
pub const DHCSR_S_HALT: u32 = 1 << 17;
pub const DHCSR_S_REGRDY: u32 = 1 << 16;
pub const DHCSR_S_RESET_ST: u32 = 1 << 25;
pub const DHCSR_C_MASKINTS: u32 = 1 << 3;
pub const DHCSR_C_STEP: u32 = 1 << 2;
pub const DHCSR_C_HALT: u32 = 1 << 1;
pub const DHCSR_C_DEBUGEN: u32 = 1 << 0;
pub const DEMCR_VC_CORERESET: u32 = 1 << 0;
pub const FP_CTRL_KEY: u32 = 1 << 1;
pub const FP_CTRL_ENABLE: u32 = 1 << 0;
pub const XPSR_THUMB: u32 = 1 << 24;
pub const REG_SP: usize = 13;
pub const REG_PC: usize = 15;
pub const REG_XPSR: usize = 16;
pub const REG_MSP: usize = 17;
pub const MAX_RUN_INSTRUCTIONS: usize = 1024;

#[derive(Debug)]
pub struct CortexMTargetState {
    pub registers: [u32; 40],
    pub dhcsr_control: u32,
    pub dfsr: u32,
    pub demcr: u32,
    pub aircr: u32,
    pub dcrdr: u32,
    pub dcrsr: u32,
    pub fp_ctrl_config: u32,
    pub fp_ctrl_enabled: bool,
    pub fp_comp: [u32; FP_COMP_COUNT],
    pub mvfr0: u32,
    pub mvfr1: u32,
    pub id_pfr1: u32,
    pub cpu_id: u32,
    pub fpscr: u32,
    pub s_regs: [u32; 32],
    pub dwt_delay_instructions: u8,
    pub dwt_ctrl_gated: bool,
    pub fpscr_write_mask: u32,
    pub reset_st: bool,
    pub halted: bool,
    pub sleeping: bool,
    pub lockup: bool,
}

impl Default for CortexMTargetState {
    fn default() -> Self {
        Self::new()
    }
}

impl CortexMTargetState {
    pub fn new() -> Self {
        let mut registers = [0u32; 40];
        registers[REG_XPSR] = XPSR_THUMB;
        Self {
            registers,
            dhcsr_control: 0,
            dfsr: 0,
            demcr: 0,
            aircr: 0,
            dcrdr: 0,
            dcrsr: 0,
            // FPB revision 1 with two instruction comparators.
            fp_ctrl_config: (1 << 28) | (2 << 4),
            fp_ctrl_enabled: false,
            fp_comp: [0; FP_COMP_COUNT],
            mvfr0: 0,
            mvfr1: 0,
            id_pfr1: 0,
            cpu_id: 0x410F_C241,
            fpscr: 0,
            s_regs: [0; 32],
            dwt_delay_instructions: 0,
            dwt_ctrl_gated: false,
            fpscr_write_mask: u32::MAX,
            reset_st: false,
            halted: false,
            sleeping: false,
            lockup: false,
        }
    }
}

fn thumb_instruction_size(halfword: u16) -> u32 {
    match halfword & 0xF800 {
        0xE800 | 0xF000 | 0xF800 => 4,
        _ => 2,
    }
}

fn is_bkpt(halfword: u16) -> bool {
    halfword & 0xFF00 == 0xBE00
}

impl ArmTargetState {
    pub fn register(&self, selector: u16) -> u32 {
        match selector {
            33 => self.cortex_m.fpscr,
            64..=95 => self.cortex_m.s_regs[(selector - 64) as usize],
            _ => self
                .cortex_m
                .registers
                .get(selector as usize)
                .copied()
                .unwrap_or(0),
        }
    }

    pub fn set_register(&mut self, selector: u16, value: u32) {
        match selector {
            33 => self.cortex_m.fpscr = value & self.cortex_m.fpscr_write_mask,
            64..=95 => self.cortex_m.s_regs[(selector - 64) as usize] = value,
            _ => {
                if let Some(register) = self.cortex_m.registers.get_mut(selector as usize) {
                    *register = value;
                }
            }
        }
    }

    pub fn read_debug_word(&mut self, address: u64) -> Option<u32> {
        {
            let Self {
                a_profile, memory, ..
            } = self;
            if let Some(profile) = a_profile
                && let Some(value) = profile.read_debug_word(address, memory)
            {
                return Some(value);
            }
        }
        {
            let Self {
                armv8a_profile,
                memory,
                ..
            } = self;
            if let Some(profile) = armv8a_profile
                && let Some(value) = profile.read_word(address, memory)
            {
                return Some(value);
            }
        }
        match address {
            CPUID => Some(self.cortex_m.cpu_id),
            VTOR => Some(0),
            AIRCR => Some(self.cortex_m.aircr),
            DFSR => Some(self.cortex_m.dfsr),
            ID_PFR1 => Some(self.cortex_m.id_pfr1),
            DHCSR => {
                let mut value = self.cortex_m.dhcsr_control & 0x0070_FFFF;
                if self.cortex_m.halted {
                    value |= DHCSR_C_HALT | DHCSR_S_HALT;
                } else {
                    value &= !DHCSR_C_HALT;
                }
                if self.cortex_m.sleeping {
                    value |= DHCSR_S_SLEEP;
                }
                if self.cortex_m.lockup {
                    value |= DHCSR_S_LOCKUP;
                }
                value |= DHCSR_S_REGRDY;
                if self.cortex_m.reset_st {
                    value |= DHCSR_S_RESET_ST;
                    self.cortex_m.reset_st = false;
                }
                Some(value)
            }
            DCRSR => Some(self.cortex_m.dcrsr),
            DCRDR => Some(self.cortex_m.dcrdr),
            DEMCR => Some(self.cortex_m.demcr),
            MVFR0 => Some(self.cortex_m.mvfr0),
            MVFR1 => Some(self.cortex_m.mvfr1),
            FP_CTRL => {
                Some(self.cortex_m.fp_ctrl_config | u32::from(self.cortex_m.fp_ctrl_enabled))
            }
            DWT_CTRL => Some(
                if self.cortex_m.dwt_ctrl_gated && self.cortex_m.demcr & DEMCR_TRCENA == 0 {
                    0
                } else {
                    self.read_raw_word(DWT_CTRL)
                },
            ),
            _ => {
                let index = (address.checked_sub(FP_COMP0)? / 4) as usize;
                (FP_COMP0 + index as u64 * 4 == address && index < FP_COMP_COUNT)
                    .then(|| self.cortex_m.fp_comp[index])
            }
        }
    }

    pub fn write_debug_word(&mut self, address: u64, value: u32) -> bool {
        {
            let Self {
                a_profile, memory, ..
            } = self;
            if let Some(profile) = a_profile
                && profile.write_debug_word(address, value, memory)
            {
                return true;
            }
        }
        {
            let Self {
                armv8a_profile,
                memory,
                ..
            } = self;
            if let Some(profile) = armv8a_profile
                && profile.write_word(address, value, memory)
            {
                return true;
            }
        }
        match address {
            CPUID | VTOR | ID_PFR1 | MVFR0 | MVFR1 => true,
            AIRCR => {
                self.cortex_m.aircr = value & 0xFFFF;
                // 0x05FA is the VECTKEY value; SYSRESETREQ is bit 2.
                if value >> 16 == 0x05FA && value & (1 << 2) != 0 {
                    self.system_reset();
                }
                true
            }
            DFSR => {
                self.cortex_m.dfsr &= !(value & 0x1F);
                true
            }
            DHCSR => {
                self.write_dhcsr(value);
                true
            }
            DCRSR => {
                self.write_dcrsr(value);
                true
            }
            DCRDR => {
                self.cortex_m.dcrdr = value;
                true
            }
            DEMCR => {
                self.cortex_m.demcr = value;
                true
            }
            FP_CTRL => {
                if value & FP_CTRL_KEY != 0 {
                    self.cortex_m.fp_ctrl_enabled = value & FP_CTRL_ENABLE != 0;
                }
                true
            }
            _ => {
                let offset = address.wrapping_sub(FP_COMP0);
                if address >= FP_COMP0 && offset.is_multiple_of(4) {
                    let index = (offset / 4) as usize;
                    if index < FP_COMP_COUNT {
                        self.cortex_m.fp_comp[index] = value;
                        return true;
                    }
                }
                false
            }
        }
    }

    fn write_dhcsr(&mut self, value: u32) {
        if value & 0xFFFF_0000 != DHCSR_DBGKEY {
            return;
        }

        let was_halted = self.cortex_m.halted;
        self.cortex_m.dhcsr_control =
            (self.cortex_m.dhcsr_control & !0x0000_003F) | (value & 0x0000_003F);

        let debugen = value & DHCSR_C_DEBUGEN != 0;
        let halt_request = value & DHCSR_C_HALT != 0;
        let step_request = value & DHCSR_C_STEP != 0;

        if !debugen {
            self.cortex_m.halted = false;
            self.cortex_m.dhcsr_control &= !DHCSR_C_HALT;
            return;
        }

        if halt_request {
            if !was_halted {
                self.cortex_m.halted = true;
                self.cortex_m.dfsr |= DFSR_HALTED;
            }
            self.cortex_m.dhcsr_control |= DHCSR_C_HALT;
        } else if was_halted && step_request {
            self.execute_step();
        } else if was_halted {
            self.resume_until_event();
        }
    }

    fn write_dcrsr(&mut self, value: u32) {
        self.cortex_m.dcrsr = value;
        let selector = (value & 0x7F) as u16;
        if value & (1 << 16) != 0 {
            // REGWnR: DCRDR was written by the host and is transferred into the
            // selected core register.
            self.set_register(selector, self.cortex_m.dcrdr);
        } else {
            self.cortex_m.dcrdr = self.register(selector);
        }
    }

    fn execute_step(&mut self) {
        self.cortex_m.dhcsr_control &= !DHCSR_C_STEP;
        let pc = self.cortex_m.registers[REG_PC];

        if self.breakpoint_at(pc) {
            self.cortex_m.halted = true;
            self.cortex_m.dfsr |= DFSR_BKPT;
        } else {
            let halfword =
                u16::from_le_bytes(self.read_memory_bytes(u64::from(pc), 2).try_into().unwrap());
            if is_bkpt(halfword) {
                self.cortex_m.halted = true;
                self.cortex_m.dfsr |= DFSR_BKPT;
            } else {
                let (next_pc, watchpoint) = self.execute_thumb_instruction(pc, halfword);
                self.cortex_m.registers[REG_PC] = next_pc;
                self.cortex_m.halted = true;
                self.cortex_m.dfsr |= if watchpoint {
                    DFSR_DWTTRAP
                } else {
                    DFSR_HALTED
                };
            }
        }

        self.cortex_m.dhcsr_control |= DHCSR_C_HALT;
    }

    fn resume_until_event(&mut self) {
        self.cortex_m.halted = false;
        self.cortex_m.dhcsr_control &= !(DHCSR_C_HALT | DHCSR_C_STEP);

        let mut pending_watchpoint = 0u8;
        for _ in 0..MAX_RUN_INSTRUCTIONS {
            let pc = self.cortex_m.registers[REG_PC];
            let halfword =
                u16::from_le_bytes(self.read_memory_bytes(u64::from(pc), 2).try_into().unwrap());

            if self.breakpoint_at(pc) || is_bkpt(halfword) {
                self.cortex_m.halted = true;
                self.cortex_m.dfsr |= DFSR_BKPT;
                self.cortex_m.dhcsr_control |= DHCSR_C_HALT;
                return;
            }

            let (next_pc, watchpoint) = self.execute_thumb_instruction(pc, halfword);
            self.cortex_m.registers[REG_PC] = next_pc;
            if watchpoint {
                if self.cortex_m.dwt_delay_instructions == 0 {
                    self.cortex_m.halted = true;
                    self.cortex_m.dfsr |= DFSR_DWTTRAP;
                    self.cortex_m.dhcsr_control |= DHCSR_C_HALT;
                    return;
                }
                pending_watchpoint = self.cortex_m.dwt_delay_instructions;
            } else if pending_watchpoint != 0 {
                pending_watchpoint -= 1;
                if pending_watchpoint == 0 {
                    self.cortex_m.halted = true;
                    self.cortex_m.dfsr |= DFSR_DWTTRAP;
                    self.cortex_m.dhcsr_control |= DHCSR_C_HALT;
                    return;
                }
            }
        }
    }

    fn execute_thumb_instruction(&mut self, pc: u32, halfword: u16) -> (u32, bool) {
        let size = thumb_instruction_size(halfword);
        let watchpoint = size == 2 && self.execute_thumb_memory_instruction(halfword);
        let mut next_pc = pc.wrapping_add(size);

        if size == 2 {
            // MOVS Rd, #imm8 (T1).
            if halfword & 0xF800 == 0x2000 {
                let rd = ((halfword >> 8) & 0x7) as usize;
                self.cortex_m.registers[rd] = u32::from(halfword & 0xFF);
            } else if halfword & 0xF800 == 0x3000 {
                // ADDS Rd, #imm8 (T1).
                let rd = ((halfword >> 8) & 0x7) as usize;
                self.cortex_m.registers[rd] =
                    self.cortex_m.registers[rd].wrapping_add(u32::from(halfword & 0xFF));
            } else if halfword & 0xF800 == 0xE000 {
                // B T2: sign-extend imm11 and branch PC + 4 + offset * 2.
                let imm11 = i32::from(halfword & 0x7FF);
                let signed = if imm11 & 0x400 != 0 {
                    imm11 - 0x800
                } else {
                    imm11
                };
                next_pc = (i64::from(pc) + 4 + i64::from(signed) * 2) as u32;
            }
        }

        (next_pc, watchpoint)
    }

    fn execute_thumb_memory_instruction(&mut self, halfword: u16) -> bool {
        // Thumb LDR/STR (immediate, 16-bit): 0x6800/0x6000 + imm5:Rn:Rt.
        let opcode = halfword & 0xF800;
        if opcode != 0x6800 && opcode != 0x6000 {
            return false;
        }
        let immediate = u32::from((halfword >> 6) & 0x1F) * 4;
        let rn = ((halfword >> 3) & 0x7) as usize;
        let rt = (halfword & 0x7) as usize;
        let address = self.cortex_m.registers[rn].wrapping_add(immediate);

        if opcode == 0x6800 {
            let watchpoint = self.dwt_watchpoint_match(address, 4, false);
            let value = self.read_raw_word(u64::from(address));
            self.cortex_m.registers[rt] = value;
            watchpoint
        } else {
            let watchpoint = self.dwt_watchpoint_match(address, 4, true);
            let value = self.cortex_m.registers[rt];
            self.write_raw_word(u64::from(address), value);
            watchpoint
        }
    }

    fn dwt_watchpoint_match(&mut self, address: u32, size: u32, write: bool) -> bool {
        // DEMCR.TRCENA globally enables DWT and ITM (DDI 0403E.e C1.6.5).
        if self.cortex_m.demcr & DEMCR_TRCENA == 0
            || self.cortex_m.dhcsr_control & DHCSR_C_DEBUGEN == 0
        {
            return false;
        }

        let ctrl = self.read_raw_word(DWT_CTRL);
        let num_comp = ((ctrl >> 28) & 0xF) as usize;
        for unit in 0..num_comp {
            let base = DWT_COMP0 + 16 * unit as u64;
            let function = self.read_raw_word(base + (DWT_FUNCTION0 - DWT_COMP0));
            let armv8_m = function >> 27 != 0;
            let (matches_access, datavsize) = if armv8_m {
                // Armv8-M DWT_FUNCTION: ACTION[5:4] must request a debug event
                // and MATCH[3:0] selects the access type (DDI 0553B D1.2.64).
                if (function >> 4) & 0x3 != 0b01 {
                    continue;
                }
                let matches = match function & 0xF {
                    0b0100 => true,   // Data Address (read/write)
                    0b0101 => write,  // Data Address, writes
                    0b0110 => !write, // Data Address, reads
                    _ => false,
                };
                (matches, (function >> 10) & 0x3)
            } else {
                // DATAVMATCH/CYCMATCH select data-value/cycle matching; the
                // address-watchpoint model does not implement those.
                if function & (1 << 8) != 0 || (unit == 0 && function & (1 << 7) != 0) {
                    continue;
                }
                let matches = match function & 0xF {
                    0b0101 => !write, // Read watchpoint (RO)
                    0b0110 => write,  // Write watchpoint (WO)
                    0b0111 => true,   // Read/write watchpoint (RW)
                    _ => false,
                };
                (matches, 0)
            };
            if !matches_access {
                continue;
            }
            let mask = self.read_raw_word(base + (DWT_MASK0 - DWT_COMP0)) & 0x1F;
            let mask_bits = if mask == 0 {
                0
            } else {
                (1u32 << mask).wrapping_sub(1)
            };
            let comp = self.read_raw_word(base);
            let comp_start = comp & !mask_bits;
            let mut comp_end = comp_start.wrapping_add(mask_bits);
            if armv8_m {
                comp_end |= (1u32 << datavsize).wrapping_sub(1);
            }
            let access_start = address;
            let access_end = address.wrapping_add(size - 1);
            if access_start <= comp_end && access_end >= comp_start {
                let matched = function | (1 << 24);
                self.write_raw_word(base + (DWT_FUNCTION0 - DWT_COMP0), matched);
                return true;
            }
        }
        false
    }

    fn breakpoint_at(&self, pc: u32) -> bool {
        if !self.cortex_m.fp_ctrl_enabled {
            return false;
        }

        let rev = (self.cortex_m.fp_ctrl_config >> 28) & 0xF;
        let num_code = (((self.cortex_m.fp_ctrl_config >> 12) & 0x7) << 4)
            | ((self.cortex_m.fp_ctrl_config >> 4) & 0xF);

        for comp in self.cortex_m.fp_comp.iter().take(num_code as usize) {
            if comp & 1 == 0 {
                continue;
            }

            match rev {
                0 => {
                    let replace = (comp >> 30) & 0x3;
                    let matches_address = (comp & 0x1FFF_FFFC) == (pc & 0x1FFF_FFFC);
                    let matches_halfword = match replace {
                        0b01 => pc & 0x2 == 0,
                        0b10 => pc & 0x2 != 0,
                        0b11 => true,
                        _ => false,
                    };
                    if matches_address && matches_halfword {
                        return true;
                    }
                }
                1 if (comp & !1) == pc => {
                    return true;
                }
                _ => {}
            }
        }

        false
    }

    pub fn system_reset(&mut self) {
        let halt_on_reset = self.cortex_m.demcr & DEMCR_VC_CORERESET != 0
            && self.cortex_m.dhcsr_control & DHCSR_C_DEBUGEN != 0;

        let sp = self.read_raw_word(0x0);
        let reset_pc = self.read_raw_word(0x4);
        self.cortex_m.registers[REG_SP] = sp;
        self.cortex_m.registers[REG_MSP] = sp;
        self.cortex_m.registers[REG_PC] = reset_pc & !1;
        self.cortex_m.registers[REG_XPSR] = XPSR_THUMB;
        self.cortex_m.fpscr = 0;
        self.cortex_m.s_regs = [0; 32];

        // A Local reset preserves debug state except DEMCR[19:16] and does
        // not clear DFSR or the FPB configuration (DDI0403E.e C1.6.1, C1.6.5,
        // C1.11).
        self.cortex_m.demcr &= !(0xF << 16);
        if halt_on_reset {
            self.cortex_m.dfsr |= DFSR_VCATCH;
        }
        self.cortex_m.halted = halt_on_reset;
        self.cortex_m.dhcsr_control &= !(DHCSR_C_HALT | DHCSR_C_STEP | DHCSR_C_MASKINTS);
        if halt_on_reset {
            self.cortex_m.dhcsr_control |= DHCSR_C_HALT;
        }
        self.cortex_m.reset_st = true;
        self.cortex_m.aircr = 0;
    }
}
