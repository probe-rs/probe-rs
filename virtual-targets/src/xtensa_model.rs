use std::collections::HashMap;

pub const NAR_OCDID: u8 = 0x40;
pub const NAR_DCRCLR: u8 = 0x42;
pub const NAR_DCRSET: u8 = 0x43;
pub const NAR_DSR: u8 = 0x44;
pub const NAR_DDR: u8 = 0x45;
pub const NAR_DDREXEC: u8 = 0x46;
pub const NAR_DIR0EXEC: u8 = 0x47;
pub const NAR_DIR0: u8 = 0x48;
pub const SR_WINDOW_BASE: u8 = 72;
pub const SR_WINDOW_START: u8 = 73;
pub const SR_IBREAK_ENABLE: u8 = 96;
pub const SR_DDR: u8 = 104;
pub const SR_IBREAK_A0: u8 = 128;
pub const SR_DBREAK_A0: u8 = 144;
pub const SR_DBREAK_C0: u8 = 160;
pub const SR_EPC6: u8 = 182;
pub const SR_PS: u8 = 230;
pub const SR_DEBUG_CAUSE: u8 = 233;
pub const SR_ICOUNT: u8 = 236;
pub const DSR_EXEC_DONE: u32 = 1 << 0;
pub const DSR_EXEC_EXCEPTION: u32 = 1 << 1;
pub const DSR_EXEC_BUSY: u32 = 1 << 2;
pub const DSR_EXEC_OVERRUN: u32 = 1 << 3;
pub const DSR_STOPPED: u32 = 1 << 4;
pub const DSR_CORE_WROTE_DDR: u32 = 1 << 10;
pub const DSR_CORE_READ_DDR: u32 = 1 << 11;
pub const DSR_HOST_WROTE_DDR: u32 = 1 << 14;
pub const DSR_HOST_READ_DDR: u32 = 1 << 15;
pub const DSR_DBGMOD_POWER_ON: u32 = 1 << 31;
pub const CAUSE_ICOUNT: u32 = 1 << 0;
pub const CAUSE_IBREAK: u32 = 1 << 1;
pub const CAUSE_DBREAK: u32 = 1 << 2;
pub const CAUSE_BREAK_INSTRUCTION: u32 = 1 << 3;
pub const CAUSE_DEBUG_INTERRUPT: u32 = 1 << 5;
pub const SEMIHOSTING_BREAK: u32 = 0x0041E0;
pub const POWER_CORE_DOMAIN_ON: u8 = 1 << 0;
pub const POWER_MEM_DOMAIN_ON: u8 = 1 << 1;
pub const POWER_DEBUG_DOMAIN_ON: u8 = 1 << 2;
pub const POWER_CORE_WAS_RESET: u8 = 1 << 4;
pub const POWER_DEBUG_WAS_RESET: u8 = 1 << 6;
pub const MAX_RUN_INSTRUCTIONS: usize = 1024;

/// Fault injected into the next instruction whose completion is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectedExecError {
    /// Sets exception status in `DSR`.
    Exception,
    /// Records overrun status in `DSR` for the next checked instruction.
    Overrun,
    /// Keeps status busy.
    Busy,
    /// Leaves debug status clear so the instruction reads as ignored.
    Ignored,
}

#[derive(Debug)]
pub struct XtensaTargetState {
    pub memory: HashMap<u64, u8>,
    pub cpu: [u32; 64],
    pub special: [u32; 256],
    pub user: HashMap<u8, u32>,
    pub fp: [u32; 16],
    pub ddr: u32,
    pub dir0: u32,
    pub debug_control: u32,
    pub debug_status: u32,
    pub stopped: bool,
    pub reset_pc: u32,
    pub power_control: u8,
    pub power_status: u8,
    pub injected_exec_error: Option<InjectedExecError>,
    pub injected_nar_status: Option<u8>,
}

impl Default for XtensaTargetState {
    fn default() -> Self {
        Self::new()
    }
}

impl XtensaTargetState {
    pub fn new() -> Self {
        let mut special = [0u32; 256];
        special[SR_DEBUG_CAUSE as usize] = CAUSE_DEBUG_INTERRUPT;
        Self {
            memory: HashMap::new(),
            cpu: [0; 64],
            special,
            user: HashMap::new(),
            fp: [0; 16],
            ddr: 0,
            dir0: 0,
            debug_control: 0,
            debug_status: 0,
            stopped: true,
            reset_pc: 0,
            power_control: 0,
            power_status: POWER_CORE_DOMAIN_ON | POWER_MEM_DOMAIN_ON | POWER_DEBUG_DOMAIN_ON,
            injected_exec_error: None,
            injected_nar_status: None,
        }
    }

    fn read_memory_byte(&self, address: u64) -> u8 {
        self.memory.get(&address).copied().unwrap_or(0)
    }

    fn write_memory_byte(&mut self, address: u64, value: u8) {
        self.memory.insert(address, value);
    }

    fn write_memory_bytes(&mut self, address: u64, data: &[u8]) {
        for (offset, byte) in data.iter().copied().enumerate() {
            self.write_memory_byte(address + offset as u64, byte);
        }
    }

    fn read_memory_bytes(&self, address: u64, len: usize) -> Vec<u8> {
        (0..len)
            .map(|offset| self.read_memory_byte(address + offset as u64))
            .collect()
    }

    pub fn read_memory_u32(&self, address: u64) -> u32 {
        let bytes = self.read_memory_bytes(address, 4);
        u32::from_le_bytes(bytes.try_into().unwrap())
    }

    pub fn write_memory_u32(&mut self, address: u64, value: u32) {
        self.write_memory_bytes(address, &value.to_le_bytes());
    }

    fn read_debug_status(&mut self) -> u32 {
        let mut value = self.debug_status & !DSR_DBGMOD_POWER_ON;
        if self.stopped {
            value |= DSR_STOPPED;
        }
        let value = value | DSR_DBGMOD_POWER_ON;
        self.debug_status &= !DSR_EXEC_BUSY;
        value
    }

    pub fn write_power_control(&mut self, value: u8) {
        self.power_control = value;
        if value & (1 << 6) != 0 {
            self.power_status |= POWER_DEBUG_WAS_RESET;
        }
        if value & (1 << 4) != 0 {
            self.power_status |= POWER_CORE_WAS_RESET;
            self.reset_core();
        }
    }

    pub fn clear_power_status(&mut self, value: u8) {
        self.power_status &= !(value & (POWER_CORE_WAS_RESET | POWER_DEBUG_WAS_RESET));
    }

    pub fn reset_core(&mut self) {
        self.cpu = [0; 64];
        self.special[SR_EPC6 as usize] = self.reset_pc;
        self.special[SR_WINDOW_BASE as usize] = 0;
        self.special[SR_WINDOW_START as usize] = 0;
        self.special[SR_PS as usize] = 0;
        self.special[SR_IBREAK_ENABLE as usize] = 0;
        self.special[SR_ICOUNT as usize] = 0;
        self.special[SR_DEBUG_CAUSE as usize] = CAUSE_DEBUG_INTERRUPT;
        self.stopped = true;
    }

    pub fn nexus_read(&mut self, address: u8) -> u32 {
        match address {
            NAR_OCDID => 0x1234_5678,
            NAR_DSR => self.read_debug_status(),
            NAR_DDR | NAR_DDREXEC => self.ddr,
            _ => 0,
        }
    }

    pub fn nexus_access(&mut self, address: u8, write: bool, value: u32) -> u32 {
        if write {
            match address {
                NAR_DCRCLR => self.debug_control &= !value,
                NAR_DCRSET => {
                    self.debug_control |= value;
                    if value & (1 << 1) != 0 {
                        self.stopped = true;
                        self.special[SR_DEBUG_CAUSE as usize] = CAUSE_DEBUG_INTERRUPT;
                    }
                }
                NAR_DSR => {
                    self.debug_status &= !value;
                }
                NAR_DDR => {
                    self.ddr = value;
                    self.debug_status |= DSR_HOST_WROTE_DDR;
                }
                NAR_DDREXEC => {
                    self.ddr = value;
                    self.debug_status |= DSR_HOST_WROTE_DDR;
                    let instruction = self.dir0;
                    self.execute_instruction(instruction);
                }
                NAR_DIR0EXEC => {
                    self.dir0 = value;
                    self.execute_instruction(value);
                }
                NAR_DIR0 => self.dir0 = value,
                _ => {}
            }
            0
        } else {
            match address {
                NAR_DDR => {
                    self.debug_status |= DSR_HOST_READ_DDR;
                }
                NAR_DDREXEC => {
                    self.debug_status |= DSR_HOST_READ_DDR;
                    let instruction = self.dir0;
                    self.execute_instruction(instruction);
                }
                _ => {}
            }
            0
        }
    }

    fn cpu_index(&self, register: usize) -> usize {
        let window_base = (self.special[SR_WINDOW_BASE as usize] & 0xF) as usize;
        (window_base * 4 + register) % 64
    }

    fn get_cpu(&self, register: usize) -> u32 {
        self.cpu[self.cpu_index(register)]
    }

    fn set_cpu(&mut self, register: usize, value: u32) {
        let index = self.cpu_index(register);
        self.cpu[index] = value;
    }

    fn execute_instruction(&mut self, instruction: u32) {
        let instruction = instruction & 0x00FF_FFFF;
        self.debug_status &=
            !(DSR_EXEC_DONE | DSR_EXEC_EXCEPTION | DSR_EXEC_BUSY | DSR_EXEC_OVERRUN);

        let high = (instruction >> 16) & 0xFF;
        let bits15_12 = (instruction >> 12) & 0xF;
        let low = instruction & 0xF;

        // RSR, WSR, LDDR32.P and SDDR32.P do not wait for a status read, so
        // injected errors apply to the next instruction whose completion is checked.
        let waits = high != 0x03 && high != 0x13 && !(bits15_12 == 0x7 && low == 0);
        if waits && let Some(error) = self.injected_exec_error.take() {
            match error {
                InjectedExecError::Exception => self.debug_status |= DSR_EXEC_EXCEPTION,
                InjectedExecError::Overrun => self.debug_status |= DSR_EXEC_OVERRUN,
                InjectedExecError::Busy => self.debug_status |= DSR_EXEC_BUSY,
                InjectedExecError::Ignored => {}
            }
            return;
        }
        if low == 2 && (bits15_12 == 0x2 || bits15_12 == 0x6) {
            let s = ((instruction >> 8) & 0xF) as usize;
            let t = ((instruction >> 4) & 0xF) as usize;
            let address = self.get_cpu(s).wrapping_add(high.wrapping_mul(4));
            if bits15_12 == 0x2 {
                // L32I
                let value = self.read_memory_u32(u64::from(address));
                self.set_cpu(t, value);
            } else {
                // S32I
                let value = self.get_cpu(t);
                self.write_memory_u32(u64::from(address), value);
            }
            self.debug_status |= DSR_EXEC_DONE;
            return;
        }

        if instruction == 0xF1E000 {
            // RFDO: return to running state.
            self.resume_target();
            self.debug_status |= DSR_EXEC_DONE;
            return;
        }

        match high {
            0x00 => {
                if low == 0 && bits15_12 == 0x7 {
                    let src = ((instruction >> 8) & 0xF) as usize;
                    let address = self.get_cpu(src);
                    match (instruction >> 4) & 0xF {
                        0xE => {
                            // LDDR32.P
                            self.ddr = self.read_memory_u32(u64::from(address));
                            self.set_cpu(src, address.wrapping_add(4));
                            self.debug_status |= DSR_CORE_READ_DDR;
                        }
                        0xF => {
                            // SDDR32.P
                            self.write_memory_u32(u64::from(address), self.ddr);
                            self.set_cpu(src, address.wrapping_add(4));
                            self.debug_status |= DSR_CORE_WROTE_DDR;
                        }
                        _ => {}
                    }
                }
            }
            0x03 => {
                // RSR
                let sr = ((instruction >> 8) & 0xFF) as u8;
                let t = ((instruction >> 4) & 0xF) as usize;
                if sr == SR_DDR {
                    self.set_cpu(t, self.ddr);
                    self.debug_status |= DSR_CORE_READ_DDR;
                } else {
                    let value = self.special[sr as usize];
                    self.set_cpu(t, value);
                }
            }
            0x13 => {
                // WSR
                let sr = ((instruction >> 8) & 0xFF) as u8;
                let t = ((instruction >> 4) & 0xF) as usize;
                if sr == SR_DDR {
                    self.ddr = self.get_cpu(t);
                    self.debug_status |= DSR_CORE_WROTE_DDR;
                } else {
                    let value = self.get_cpu(t);
                    self.special[sr as usize] = value;
                }
            }
            0xE3 => {
                // RUR
                let cpu = ((instruction >> 12) & 0xF) as usize;
                let ur = ((((instruction >> 8) & 0xF) << 4) | ((instruction >> 4) & 0xF)) as u8;
                let value = self.user.get(&ur).copied().unwrap_or(0);
                self.set_cpu(cpu, value);
            }
            0xF3 => {
                // WUR
                let ur = ((instruction >> 8) & 0xFF) as u8;
                let cpu = ((instruction >> 4) & 0xF) as usize;
                let value = self.get_cpu(cpu);
                self.user.insert(ur, value);
            }
            0xFA => {
                let field = (instruction >> 4) & 0xF;
                if field == 4 {
                    // RFR
                    let cpu = ((instruction >> 12) & 0xF) as usize;
                    let fr = ((instruction >> 8) & 0xF) as usize;
                    let value = self.fp[fr];
                    self.set_cpu(cpu, value);
                } else if field == 5 {
                    // WFR
                    let fr = ((instruction >> 12) & 0xF) as usize;
                    let cpu = ((instruction >> 8) & 0xF) as usize;
                    let value = self.get_cpu(cpu);
                    self.fp[fr] = value;
                }
            }
            0x40 if bits15_12 == 0x8 && low == 0 => {
                // ROTW: rotate the register window by the signed 4-bit immediate.
                let immediate = ((instruction >> 4) & 0xF) as i8;
                let delta = if immediate >= 8 {
                    i32::from(immediate) - 16
                } else {
                    i32::from(immediate)
                };
                let window_base = self.special[SR_WINDOW_BASE as usize] as i32;
                self.special[SR_WINDOW_BASE as usize] = (window_base + delta).rem_euclid(16) as u32;
            }
            _ => {}
        }

        self.debug_status |= DSR_EXEC_DONE;
    }

    fn breakpoint_at_pc(&self) -> Option<usize> {
        let pc = self.special[SR_EPC6 as usize];
        let enabled = self.special[SR_IBREAK_ENABLE as usize];
        (0..2).find(|&index| {
            enabled & (1 << index) != 0 && self.special[SR_IBREAK_A0 as usize + index] == pc
        })
    }

    fn advance_program_pc(&mut self) {
        let pc = self.special[SR_EPC6 as usize];
        self.special[SR_EPC6 as usize] = pc.wrapping_add(3);
    }

    fn halt_with_cause(&mut self, cause: u32) {
        self.stopped = true;
        self.special[SR_DEBUG_CAUSE as usize] = cause;
    }

    fn break_instruction_at_pc(&self) -> bool {
        let pc = self.special[SR_EPC6 as usize];
        let bytes = self.read_memory_bytes(u64::from(pc), 3);
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]) == SEMIHOSTING_BREAK
    }

    fn execute_target_instruction(&mut self) -> bool {
        let pc = self.special[SR_EPC6 as usize];
        let bytes = self.read_memory_bytes(u64::from(pc), 3);
        let instruction = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]);
        let high = (instruction >> 16) & 0xFF;
        let bits15_12 = (instruction >> 12) & 0xF;
        let low = instruction & 0xF;
        if low != 2 || (bits15_12 != 0x2 && bits15_12 != 0x6) {
            return false;
        }

        let s = ((instruction >> 8) & 0xF) as usize;
        let t = ((instruction >> 4) & 0xF) as usize;
        let address = self.get_cpu(s).wrapping_add(high.wrapping_mul(4));
        let write = bits15_12 == 0x6;
        if let Some(index) = self.data_breakpoint_match(address, 4, write) {
            self.halt_with_cause(CAUSE_DBREAK | ((index as u32) << 8));
            return true;
        }
        if write {
            let value = self.get_cpu(t);
            self.write_memory_u32(u64::from(address), value);
        } else {
            let value = self.read_memory_u32(u64::from(address));
            self.set_cpu(t, value);
        }
        false
    }

    fn data_breakpoint_match(&self, address: u32, size: u32, write: bool) -> Option<usize> {
        for index in 0..2 {
            let control = self.special[SR_DBREAK_C0 as usize + index];
            let enable = if write { 1 << 31 } else { 1 << 30 };
            if control & enable == 0 {
                continue;
            }
            // DBREAKC[5:0] is the alignment mask for the watched block
            // (DDI/Xtensa ISA Reference 4.7.6.3, Table 4-124).
            let mask = control & 0x3F;
            let shift = mask.trailing_zeros().min(6);
            let align_mask = (1u32 << shift).wrapping_sub(1);
            let start = address & !align_mask;
            let end = address.wrapping_add(size - 1) & !align_mask;
            let break_address = self.special[SR_DBREAK_A0 as usize + index];
            if break_address >= start && break_address <= end {
                return Some(index);
            }
        }
        None
    }

    fn resume_target(&mut self) {
        self.stopped = false;

        if self.breakpoint_at_pc().is_some() {
            self.halt_with_cause(CAUSE_IBREAK);
            return;
        }
        if self.break_instruction_at_pc() {
            self.halt_with_cause(CAUSE_BREAK_INSTRUCTION);
            return;
        }

        if self.special[SR_ICOUNT as usize] != 0 {
            self.special[SR_ICOUNT as usize] = 0;
            if self.execute_target_instruction() {
                return;
            }
            self.advance_program_pc();
            self.halt_with_cause(CAUSE_ICOUNT);
            return;
        }

        for _ in 0..MAX_RUN_INSTRUCTIONS {
            if self.breakpoint_at_pc().is_some() {
                self.halt_with_cause(CAUSE_IBREAK);
                return;
            }
            if self.break_instruction_at_pc() {
                self.halt_with_cause(CAUSE_BREAK_INSTRUCTION);
                return;
            }
            if self.execute_target_instruction() {
                return;
            }
            self.advance_program_pc();
        }
    }
}
