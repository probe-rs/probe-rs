use std::collections::{HashMap, HashSet, VecDeque};

const DM_DATA0: u64 = 0x04;
const DM_DATA_LAST: u64 = 0x0F;
const DM_DMCONTROL: u64 = 0x10;
const DM_DMSTATUS: u64 = 0x11;
const DM_HARTINFO: u64 = 0x12;
const DM_ABSTRACTCS: u64 = 0x16;
const DM_COMMAND: u64 = 0x17;
const DM_ABSTRACTAUTO: u64 = 0x18;
const DM_PROGBUF0: u64 = 0x20;
const DM_PROGBUF_LAST: u64 = 0x2F;
const DM_SBCS: u64 = 0x38;
const DM_SBADDRESS0: u64 = 0x39;
const DM_SBADDRESS1: u64 = 0x3A;
const DM_SBADDRESS2: u64 = 0x3B;
const DM_SBDATA0: u64 = 0x3C;
const DM_SBDATA3: u64 = 0x3F;
const DMCONTROL_DMACTIVE: u32 = 1 << 0;
const DMCONTROL_NDMRESET: u32 = 1 << 1;
const DMCONTROL_CLRRESETHALTREQ: u32 = 1 << 2;
const DMCONTROL_SETRESETHALTREQ: u32 = 1 << 3;
const DMCONTROL_HASEL: u32 = 1 << 26;
const DMCONTROL_ACKHAVERESET: u32 = 1 << 28;
const DMCONTROL_HARTRESET: u32 = 1 << 29;
const DMCONTROL_RESUMEREQ: u32 = 1 << 30;
const DMCONTROL_HALTREQ: u32 = 1 << 31;
const DMSTATUS_AUTHENTICATED: u32 = 1 << 7;
const DMSTATUS_HASRESETHALTREQ: u32 = 1 << 5;
const DMSTATUS_ANYHALTED: u32 = 1 << 8;
const DMSTATUS_ALLHALTED: u32 = 1 << 9;
const DMSTATUS_ANYRUNNING: u32 = 1 << 10;
const DMSTATUS_ALLRUNNING: u32 = 1 << 11;
const DMSTATUS_ANYUNAVAIL: u32 = 1 << 12;
const DMSTATUS_ALLUNAVAIL: u32 = 1 << 13;
const DMSTATUS_ANYNONEXISTENT: u32 = 1 << 14;
const DMSTATUS_ALLNONEXISTENT: u32 = 1 << 15;
const DMSTATUS_ANYRESUMEACK: u32 = 1 << 16;
const DMSTATUS_ALLRESUMEACK: u32 = 1 << 17;
const DMSTATUS_ANYHAVERESET: u32 = 1 << 18;
const DMSTATUS_ALLHAVERESET: u32 = 1 << 19;
const DCSR_XDEBUGVER: u32 = 4 << 28;
const DCSR_CAUSE_SHIFT: u32 = 6;
const DCSR_CAUSE_MASK: u32 = 0x7 << DCSR_CAUSE_SHIFT;
const DCSR_STEP: u32 = 1 << 2;
const DCSR_PRV_M: u32 = 3;
const CAUSE_EBREAK: u32 = 1;
const CAUSE_TRIGGER: u32 = 2;
const CAUSE_HALTREQ: u32 = 3;
const CAUSE_STEP: u32 = 4;
const CAUSE_RESET: u32 = 5;
const CSR_MSTATUS: u16 = 0x300;
const CSR_MISA: u16 = 0x301;
const CSR_TSELECT: u16 = 0x7a0;
const CSR_TDATA1: u16 = 0x7a1;
const CSR_TDATA2: u16 = 0x7a2;
const CSR_TINFO: u16 = 0x7a4;
const CSR_DCSR: u16 = 0x7b0;
const CSR_DPC: u16 = 0x7b1;
const GPR_BASE: u16 = 0x1000;
const GPR_LAST: u16 = 0x101F;
const SBCS_SBVERSION_1: u32 = 1 << 29;
const SBCS_SBREADONADDR: u32 = 1 << 20;
const SBCS_SBACESS_SHIFT: u32 = 17;
const SBCS_SBAUTOINCREMENT: u32 = 1 << 16;
const SBCS_SBREADONDATA: u32 = 1 << 15;
const SBCS_SBBUSYERROR: u32 = 1 << 22;
const SBCS_CONTROL_MASK: u32 =
    SBCS_SBREADONADDR | (0x7 << SBCS_SBACESS_SHIFT) | SBCS_SBAUTOINCREMENT | SBCS_SBREADONDATA;
const MAX_RUN_INSTRUCTIONS: usize = 1024;
const TRIGGER_COUNT: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerTiming {
    Before,
    After,
}

#[derive(Debug, Clone)]
pub struct Trigger {
    pub tdata1: u64,
    pub tdata2: u64,
}

#[derive(Debug, Clone)]
pub struct HartState {
    pub halted: bool,
    pub resume_ack: bool,
    pub havereset: bool,
    pub pc: u64,
    pub dcsr: u32,
    pub gprs: [u64; 32],
    pub csrs: HashMap<u16, u64>,
    pub tselect: u32,
    pub triggers: Vec<Trigger>,
}

impl HartState {
    fn new(xlen: u32, reset_pc: u64, trigger_count: u32, trigger_maskmax: u32) -> Self {
        let default_tdata1 = if xlen == 64 {
            2u64 << 60
        } else {
            (2u64 << 28) | (u64::from(trigger_maskmax & 0x3F) << 21)
        };
        Self {
            halted: false,
            resume_ack: false,
            havereset: false,
            pc: reset_pc,
            dcsr: DCSR_XDEBUGVER | DCSR_PRV_M,
            gprs: [0; 32],
            csrs: HashMap::new(),
            tselect: 0,
            triggers: (0..trigger_count)
                .map(|_| Trigger {
                    tdata1: default_tdata1,
                    tdata2: 0,
                })
                .collect(),
        }
    }
}

#[derive(Debug)]
pub struct RiscvTargetState {
    // Configuration.
    pub hartsel_bits: u32,
    pub harts: u32,
    pub reports_nonexistent: bool,
    pub xlen: u32,
    pub dm_version: u32,
    pub misa: u64,
    pub reset_pc: u64,
    pub trigger_count: u32,
    pub trigger_maskmax: u32,
    pub tinfo_raises_exception: bool,
    pub tselect_clamps: bool,
    pub reset_cause_is_haltreq: bool,

    // Debug module registers.
    pub dm_active: bool,
    pub hartsel: u32,
    pub hasel: bool,
    pub hartreset: bool,
    pub reset_halt_req: bool,
    pub dmcontrol_haltreq: bool,
    pub dmcontrol_resumereq: bool,
    pub abstract_cmderr: u32,
    pub inject_cmderr: VecDeque<u32>,
    pub injected_dmi_read: Option<u8>,
    pub injected_dmi_write: Option<u8>,
    pub data: [u32; 12],
    pub sbcs_control: u32,
    pub sb_address: u64,
    pub sb_data: [u32; 4],
    pub sb_busy_error: bool,
    pub sb_error: u32,
    pub inject_sb_busy: bool,
    pub inject_sb_error: bool,
    pub progbuf_size: u8,
    pub progbuf: [u32; 16],
    pub abstractauto: u32,
    pub last_command: Option<u32>,
    pub hartinfo: u32,
    pub sbaccess_capabilities: u32,

    // Hart state.
    pub halted: bool,
    pub resume_ack: bool,
    pub havereset: bool,
    pub pc: u64,
    pub dcsr: u32,
    pub gprs: [u64; 32],
    pub csrs: HashMap<u16, u64>,
    pub tselect: u32,
    pub triggers: Vec<Trigger>,
    pub hart_states: HashMap<u32, HartState>,
    pub active_hart: u32,
    pub unavailable_harts: HashSet<u32>,

    // Target memory.
    pub memory: HashMap<u64, u8>,
}

impl RiscvTargetState {
    pub fn new(hartsel_bits: u32, harts: u32, reports_nonexistent: bool, xlen: u32) -> Self {
        let misa = if xlen == 64 {
            0x8000_0000_0014_1105
        } else {
            0x4000_1105
        };
        let reset_pc = 0x8000_0000;
        let HartState {
            halted,
            resume_ack,
            havereset,
            pc,
            dcsr,
            gprs,
            csrs,
            tselect,
            triggers,
        } = HartState::new(xlen, reset_pc, TRIGGER_COUNT, 0);
        let mut hart_states = HashMap::new();
        for hart in 1..harts {
            hart_states.insert(hart, HartState::new(xlen, reset_pc, TRIGGER_COUNT, 0));
        }
        let sbaccess_capabilities = if xlen == 64 { 0b1111 } else { 0b111 };

        Self {
            hartsel_bits,
            harts,
            reports_nonexistent,
            xlen,
            // Debug Module v0.13 (spec version field value 2).
            dm_version: 2,
            misa,
            reset_pc,
            trigger_count: TRIGGER_COUNT,
            trigger_maskmax: 0,
            tinfo_raises_exception: false,
            tselect_clamps: false,
            reset_cause_is_haltreq: false,
            dm_active: false,
            hartsel: 0,
            hasel: false,
            hartreset: false,
            reset_halt_req: false,
            dmcontrol_haltreq: false,
            dmcontrol_resumereq: false,
            abstract_cmderr: 0,
            inject_cmderr: VecDeque::new(),
            injected_dmi_read: None,
            injected_dmi_write: None,
            data: [0; 12],
            sbcs_control: 0,
            sb_address: 0,
            sb_data: [0; 4],
            sb_busy_error: false,
            sb_error: 0,
            inject_sb_busy: false,
            inject_sb_error: false,
            progbuf_size: 0,
            progbuf: [0; 16],
            abstractauto: 0,
            last_command: None,
            hartinfo: 2 << 20,
            sbaccess_capabilities,
            halted,
            resume_ack,
            havereset,
            pc,
            dcsr,
            gprs,
            csrs,
            tselect,
            triggers,
            hart_states,
            active_hart: 0,
            unavailable_harts: HashSet::new(),
            memory: HashMap::new(),
        }
    }

    fn write_memory_bytes(&mut self, address: u64, data: &[u8]) {
        for (offset, byte) in data.iter().copied().enumerate() {
            self.memory.insert(address + offset as u64, byte);
        }
    }

    fn read_memory_bytes(&self, address: u64, len: usize) -> Vec<u8> {
        (0..len)
            .map(|offset| {
                self.memory
                    .get(&(address + offset as u64))
                    .copied()
                    .unwrap_or(0)
            })
            .collect()
    }

    pub fn read_memory_value(&self, address: u64, width: usize) -> u64 {
        let bytes = self.read_memory_bytes(address, width);
        let mut value = 0u64;
        for (index, byte) in bytes.into_iter().enumerate() {
            value |= u64::from(byte) << (index * 8);
        }
        value
    }

    pub fn write_memory_value(&mut self, address: u64, width: usize, value: u64) {
        let bytes: Vec<u8> = (0..width)
            .map(|index| (value >> (index * 8)) as u8)
            .collect();
        self.write_memory_bytes(address, &bytes);
    }

    fn hartsel_mask(&self) -> u32 {
        if self.hartsel_bits >= 32 {
            u32::MAX
        } else {
            (1u32 << self.hartsel_bits) - 1
        }
    }

    fn dmcontrol_hartsel(value: u32) -> u32 {
        ((value >> 16) & 0x3FF) | (((value >> 6) & 0x3FF) << 10)
    }

    fn selected_harts(&self) -> Vec<u32> {
        if self.hasel {
            (0..self.hartsel_bits.min(32))
                .filter(|bit| self.hartsel & (1 << bit) != 0)
                .collect()
        } else {
            vec![self.hartsel]
        }
    }

    fn available_selected_harts(&self) -> Vec<u32> {
        self.selected_harts()
            .into_iter()
            .filter(|hart| *hart < self.harts && !self.unavailable_harts.contains(hart))
            .collect()
    }

    fn take_active_hart(&mut self) -> HartState {
        HartState {
            halted: self.halted,
            resume_ack: self.resume_ack,
            havereset: self.havereset,
            pc: self.pc,
            dcsr: self.dcsr,
            gprs: self.gprs,
            csrs: std::mem::take(&mut self.csrs),
            tselect: self.tselect,
            triggers: std::mem::take(&mut self.triggers),
        }
    }

    fn put_active_hart(&mut self, state: HartState) {
        self.halted = state.halted;
        self.resume_ack = state.resume_ack;
        self.havereset = state.havereset;
        self.pc = state.pc;
        self.dcsr = state.dcsr;
        self.gprs = state.gprs;
        self.csrs = state.csrs;
        self.tselect = state.tselect;
        self.triggers = state.triggers;
    }

    fn save_active_hart(&mut self) {
        let hart = self.active_hart;
        let state = self.take_active_hart();
        self.hart_states.insert(hart, state);
    }

    fn load_hart(&mut self, hart: u32) {
        let state = self.hart_states.remove(&hart).unwrap_or_else(|| {
            HartState::new(
                self.xlen,
                self.reset_pc,
                self.trigger_count,
                self.trigger_maskmax,
            )
        });
        self.put_active_hart(state);
        self.active_hart = hart;
    }

    fn switch_hart(&mut self, hart: u32) {
        if self.active_hart == hart {
            return;
        }
        self.save_active_hart();
        self.load_hart(hart);
    }

    fn read_dmcontrol(&self) -> u32 {
        let mut value = 0;
        if self.dm_active {
            value |= DMCONTROL_DMACTIVE;
        }
        if self.hasel {
            value |= DMCONTROL_HASEL;
        }
        if self.hartreset {
            value |= DMCONTROL_HARTRESET;
        }
        value |= (self.hartsel & 0x3FF) << 16;
        value |= ((self.hartsel >> 10) & 0x3FF) << 6;
        value
    }

    fn write_dmcontrol(&mut self, value: u32) {
        self.dm_active = value & DMCONTROL_DMACTIVE != 0;
        self.hasel = value & DMCONTROL_HASEL != 0;
        self.hartreset = value & DMCONTROL_HARTRESET != 0;
        self.hartsel = Self::dmcontrol_hartsel(value) & self.hartsel_mask();

        if value & DMCONTROL_SETRESETHALTREQ != 0 {
            self.reset_halt_req = true;
        }
        if value & DMCONTROL_CLRRESETHALTREQ != 0 {
            self.reset_halt_req = false;
        }

        let available = self.available_selected_harts();
        if !self.dm_active || available.is_empty() {
            return;
        }

        if !self.hasel {
            self.switch_hart(available[0]);
        }

        if value & DMCONTROL_ACKHAVERESET != 0 {
            for &hart in &available {
                self.switch_hart(hart);
                self.havereset = false;
            }
            self.switch_hart(available[0]);
        }

        let haltreq = value & DMCONTROL_HALTREQ != 0;
        // resumereq is ignored while haltreq is set (Debug Spec 1.0, 3.14.2).
        let resumereq = value & DMCONTROL_RESUMEREQ != 0 && !haltreq;
        let ndmreset = value & DMCONTROL_NDMRESET != 0;
        self.dmcontrol_haltreq = haltreq;

        if self.hartreset || ndmreset {
            // The halt-on-reset request is an internal per-hart bit set by
            // setresethaltreq; haltreq also halts on reset.
            let halt_after_reset = haltreq || self.reset_halt_req;
            for &hart in &available {
                self.switch_hart(hart);
                self.reset_hart(halt_after_reset);
            }
            self.switch_hart(available[0]);
        } else if haltreq {
            for &hart in &available {
                self.switch_hart(hart);
                if !self.halted {
                    self.halted = true;
                    self.resume_ack = false;
                    self.dcsr &= !DCSR_STEP;
                    self.halt_with_cause(CAUSE_HALTREQ);
                }
            }
            self.switch_hart(available[0]);
        }

        if resumereq {
            self.dmcontrol_resumereq = true;
            for &hart in &available {
                self.switch_hart(hart);
                self.resume_hart();
            }
            self.switch_hart(available[0]);
        } else {
            self.dmcontrol_resumereq = false;
        }
    }

    fn read_dmstatus(&mut self) -> u32 {
        let mut status = self.dm_version & 0xF;
        status |= DMSTATUS_AUTHENTICATED;
        status |= DMSTATUS_HASRESETHALTREQ;

        let selected = self.selected_harts();
        if selected.is_empty() {
            return status;
        }

        let any_nonexistent = selected.iter().any(|hart| *hart >= self.harts);
        let all_nonexistent = selected.iter().all(|hart| *hart >= self.harts);
        if any_nonexistent && self.reports_nonexistent {
            status |= DMSTATUS_ANYNONEXISTENT;
            if all_nonexistent {
                status |= DMSTATUS_ALLNONEXISTENT;
            }
        }

        let existing: Vec<u32> = selected
            .into_iter()
            .filter(|hart| *hart < self.harts)
            .collect();
        if existing.is_empty() {
            return status;
        }

        let original = self.active_hart;
        let mut any_available = false;
        let mut any_unavailable = false;
        let mut any_halted = false;
        let mut all_halted = true;
        let mut any_running = false;
        let mut all_running = true;
        let mut any_resume_ack = false;
        let mut all_resume_ack = true;
        let mut any_havereset = false;
        let mut all_havereset = true;

        for &hart in &existing {
            if self.unavailable_harts.contains(&hart) {
                any_unavailable = true;
                continue;
            }

            any_available = true;
            self.switch_hart(hart);
            any_halted |= self.halted;
            all_halted &= self.halted;
            any_running |= !self.halted;
            all_running &= !self.halted;
            any_resume_ack |= self.resume_ack;
            all_resume_ack &= self.resume_ack;
            any_havereset |= self.havereset;
            all_havereset &= self.havereset;
        }
        self.switch_hart(original);

        if any_unavailable {
            status |= DMSTATUS_ANYUNAVAIL;
        }
        if !any_available {
            status |= DMSTATUS_ALLUNAVAIL;
            return status;
        }

        if any_halted {
            status |= DMSTATUS_ANYHALTED;
        }
        if all_halted {
            status |= DMSTATUS_ALLHALTED;
        }
        if any_running {
            status |= DMSTATUS_ANYRUNNING;
        }
        if all_running {
            status |= DMSTATUS_ALLRUNNING;
        }
        if any_resume_ack {
            status |= DMSTATUS_ANYRESUMEACK;
        }
        if all_resume_ack {
            status |= DMSTATUS_ALLRESUMEACK;
        }
        if any_havereset {
            status |= DMSTATUS_ANYHAVERESET;
        }
        if all_havereset {
            status |= DMSTATUS_ALLHAVERESET;
        }

        status
    }

    fn read_abstractcs(&self) -> u32 {
        let datacount = if self.xlen == 64 { 4u32 } else { 2u32 };
        datacount | (self.abstract_cmderr << 8) | (u32::from(self.progbuf_size) << 24)
    }

    fn write_abstractcs(&mut self, value: u32) {
        let clear = (value >> 8) & 0x7;
        self.abstract_cmderr &= !clear;
    }

    fn read_sbcs(&self) -> u32 {
        let sbasize = if self.xlen == 64 { 64u32 } else { 32u32 };
        let value = SBCS_SBVERSION_1 | (sbasize << 5) | (self.sbaccess_capabilities & 0x1F);
        value
            | (self.sbcs_control & SBCS_CONTROL_MASK)
            | (u32::from(self.sb_busy_error) << 22)
            | ((self.sb_error & 0x7) << 12)
    }

    fn write_sbcs(&mut self, value: u32) {
        if value & SBCS_SBBUSYERROR != 0 {
            self.sb_busy_error = false;
        }
        let clear_error = (value >> 12) & 0x7;
        if clear_error != 0 {
            self.sb_error &= !clear_error;
        }
        self.sbcs_control = value & SBCS_CONTROL_MASK;
    }

    fn sbaccess_width(&self) -> usize {
        match (self.sbcs_control >> SBCS_SBACESS_SHIFT) & 0x7 {
            0 => 1,
            1 => 2,
            2 => 4,
            3 => 8,
            4 => 16,
            _ => 4,
        }
    }

    fn trigger_sb_read(&mut self) {
        if self.inject_sb_busy {
            self.inject_sb_busy = false;
            self.sb_busy_error = true;
            return;
        }
        if self.inject_sb_error {
            self.inject_sb_error = false;
            self.sb_error = 1;
            return;
        }
        let width = self.sbaccess_width();
        let address = self.sb_address;
        let value = self.read_memory_value(address, width.min(16));
        self.sb_data = [0; 4];
        for (index, word) in self.sb_data.iter_mut().enumerate().take(width.div_ceil(4)) {
            *word = (value >> (index * 32)) as u32;
        }
        if self.sbcs_control & SBCS_SBAUTOINCREMENT != 0 {
            self.sb_address = self.sb_address.wrapping_add(width as u64);
        }
    }

    fn read_sbdata(&mut self, index: usize) -> u32 {
        let value = self.sb_data[index];
        if index == 0 && self.sbcs_control & SBCS_SBREADONDATA != 0 {
            self.trigger_sb_read();
        }
        value
    }

    fn write_sbdata(&mut self, index: usize, value: u32) {
        self.sb_data[index] = value;
        if index != 0 {
            return;
        }

        if self.inject_sb_busy {
            self.inject_sb_busy = false;
            self.sb_busy_error = true;
            return;
        }
        if self.inject_sb_error {
            self.inject_sb_error = false;
            self.sb_error = 1;
            return;
        }
        let width = self.sbaccess_width();
        let mut data = 0u64;
        for (word_index, word) in self.sb_data.iter().enumerate().take(width.div_ceil(4)) {
            data |= u64::from(*word) << (word_index * 32);
        }
        self.write_memory_value(self.sb_address, width.min(16), data);
        if self.sbcs_control & SBCS_SBAUTOINCREMENT != 0 {
            self.sb_address = self.sb_address.wrapping_add(width as u64);
        }
    }

    fn write_sbaddress(&mut self, index: usize, value: u32) {
        match index {
            0 => {
                self.sb_address = (self.sb_address & !0xFFFF_FFFF) | u64::from(value);
                if self.sbcs_control & SBCS_SBREADONADDR != 0 {
                    self.trigger_sb_read();
                }
            }
            1 => {
                self.sb_address = (self.sb_address & 0xFFFF_FFFF) | (u64::from(value) << 32);
            }
            _ => {}
        }
    }

    pub fn read_dm(&mut self, address: u64) -> u32 {
        match address {
            DM_DATA0..=DM_DATA_LAST => {
                let index = (address - DM_DATA0) as usize;
                let value = self.data[index];
                if self.abstractauto & (1 << index) != 0
                    && let Some(command) = self.last_command
                {
                    self.execute_abstract_command(command, true);
                }
                value
            }
            DM_DMCONTROL => self.read_dmcontrol(),
            DM_DMSTATUS => self.read_dmstatus(),
            DM_HARTINFO => self.hartinfo,
            DM_ABSTRACTCS => self.read_abstractcs(),
            DM_COMMAND => 0,
            DM_ABSTRACTAUTO => self.abstractauto,
            DM_PROGBUF0..=DM_PROGBUF_LAST => {
                let index = (address - DM_PROGBUF0) as usize;
                let value = self.progbuf[index];
                if self.abstractauto & (1 << (16 + index)) != 0
                    && let Some(command) = self.last_command
                {
                    self.execute_abstract_command(command, true);
                }
                value
            }
            DM_SBCS => self.read_sbcs(),
            DM_SBADDRESS0 => self.sb_address as u32,
            DM_SBADDRESS1 => (self.sb_address >> 32) as u32,
            DM_SBADDRESS2 => 0,
            DM_SBDATA0..=DM_SBDATA3 => self.read_sbdata((address - DM_SBDATA0) as usize),
            _ => 0,
        }
    }

    pub fn write_dm(&mut self, address: u64, value: u32) {
        match address {
            DM_DATA0..=DM_DATA_LAST => {
                let index = (address - DM_DATA0) as usize;
                self.data[index] = value;
                // Autoexec runs after the data register access completes
                // (Debug Spec 1.0, 3.14.8).
                if self.abstractauto & (1 << index) != 0
                    && let Some(command) = self.last_command
                {
                    self.execute_abstract_command(command, true);
                }
            }
            DM_DMCONTROL => self.write_dmcontrol(value),
            DM_ABSTRACTCS => self.write_abstractcs(value),
            DM_COMMAND => self.execute_abstract_command(value, false),
            DM_ABSTRACTAUTO => self.abstractauto = value,
            DM_PROGBUF0..=DM_PROGBUF_LAST => {
                let index = (address - DM_PROGBUF0) as usize;
                self.progbuf[index] = value;
                if self.abstractauto & (1 << (16 + index)) != 0
                    && let Some(command) = self.last_command
                {
                    self.execute_abstract_command(command, true);
                }
            }
            DM_SBCS => self.write_sbcs(value),
            DM_SBADDRESS0 => self.write_sbaddress(0, value),
            DM_SBADDRESS1 => self.write_sbaddress(1, value),
            DM_SBDATA0..=DM_SBDATA3 => self.write_sbdata((address - DM_SBDATA0) as usize, value),
            _ => {}
        }
    }

    fn dcsr_value(&self) -> u32 {
        (self.dcsr & !0xF000_0000) | DCSR_XDEBUGVER
    }

    fn set_dcsr_cause(&mut self, cause: u32) {
        self.dcsr = (self.dcsr & !DCSR_CAUSE_MASK) | ((cause & 0x7) << DCSR_CAUSE_SHIFT);
    }

    fn halt_with_cause(&mut self, cause: u32) {
        self.halted = true;
        self.set_dcsr_cause(cause);
        self.dcsr = (self.dcsr & !0x3) | DCSR_PRV_M;
    }

    pub fn default_trigger_tdata1(&self) -> u64 {
        if self.xlen == 64 {
            2u64 << 60
        } else {
            (2u64 << 28) | (u64::from(self.trigger_maskmax & 0x3F) << 21)
        }
    }

    fn reset_hart(&mut self, halt: bool) {
        self.pc = self.mask_pc(self.reset_pc);
        self.havereset = true;
        self.resume_ack = false;
        let cause = if halt && self.reset_cause_is_haltreq {
            CAUSE_HALTREQ
        } else {
            CAUSE_RESET
        };
        self.dcsr = DCSR_XDEBUGVER | (cause << DCSR_CAUSE_SHIFT) | DCSR_PRV_M;
        self.halted = halt;
        let default_tdata1 = self.default_trigger_tdata1();
        for trigger in &mut self.triggers {
            trigger.tdata1 = default_tdata1;
            trigger.tdata2 = 0;
        }
    }

    fn mask_pc(&self, pc: u64) -> u64 {
        if self.xlen == 64 {
            pc
        } else {
            pc & 0xFFFF_FFFF
        }
    }

    fn has_compressed_extension(&self) -> bool {
        self.misa & (1 << 2) != 0
    }

    fn instruction_size(&self, pc: u64) -> u64 {
        let bytes = self.read_memory_bytes(pc, 2);
        let halfword = u16::from_le_bytes(bytes.try_into().unwrap());
        if self.has_compressed_extension() && halfword & 0x3 != 0x3 {
            2
        } else {
            4
        }
    }

    fn is_ebreak(&self, pc: u64) -> bool {
        let bytes = self.read_memory_bytes(pc, 4);
        let halfword = u16::from_le_bytes([bytes[0], bytes[1]]);
        if self.has_compressed_extension() && halfword & 0x3 != 0x3 {
            return halfword == 0x9002; // c.ebreak
        }
        u32::from_le_bytes(bytes.try_into().unwrap()) == 0x0010_0073
    }

    fn trigger_control(&self, trigger: &Trigger) -> Option<(u32, u32)> {
        let trigger_type = if self.xlen == 64 {
            (trigger.tdata1 >> 60) as u32
        } else {
            ((trigger.tdata1 >> 28) & 0xF) as u32
        };
        if trigger_type != 2 && trigger_type != 6 {
            return None;
        }

        // mcontrol/mcontrol6: type, dmode and WARL action rules are in the
        // RISC-V Debug Specification 1.0, sections 5.7.11 and 5.7.12.
        let dmode = if self.xlen == 64 {
            trigger.tdata1 & (1 << 59) != 0
        } else {
            trigger.tdata1 & (1 << 27) != 0
        };
        let control = trigger.tdata1 as u32;
        let action = (control >> 12) & 0xF;
        let match_kind = (control >> 7) & 0xF;
        if !dmode || action != 1 || match_kind != 0 {
            return None;
        }
        // Model address matching only. Do not treat data matching (select=1)
        // as an address comparison.
        let select = if trigger_type == 6 {
            control & (1 << 21) != 0
        } else {
            control & (1 << 19) != 0
        };
        if select {
            return None;
        }
        Some((trigger_type, control))
    }

    fn trigger_size_matches(trigger_type: u32, control: u32, access_size: u64) -> bool {
        if trigger_type == 6 {
            let size = (control >> 16) & 0x7;
            let required = match size {
                0 => return true,
                1 => 1,
                2 => 2,
                3 => 4,
                4 => 6,
                5 => 8,
                6 => 10,
                7 => 16,
                _ => return false,
            };
            access_size == required
        } else {
            let size = (control >> 16) & 0x3;
            size == 0 || access_size == 1 << (size - 1)
        }
    }

    fn data_trigger_timing(
        &self,
        address: u64,
        access_size: u64,
        write: bool,
    ) -> Option<(usize, TriggerTiming)> {
        let mut after = None;
        for (index, trigger) in self.triggers.iter().enumerate() {
            let Some((trigger_type, control)) = self.trigger_control(trigger) else {
                continue;
            };
            // This model runs in M-mode only.
            let m = control & (1 << 6) != 0;
            let load = control & 1 != 0;
            let store = control & (1 << 1) != 0;
            let access = if write { store } else { load };
            if !m
                || !access
                || trigger.tdata2 != address
                || !Self::trigger_size_matches(trigger_type, control, access_size)
            {
                continue;
            }
            // `mcontrol` timing chooses before or after; `mcontrol6` stores the
            // trigger time in `hit0`. Data accesses trigger right after retirement
            // (`hit0` = 3).
            let timing = if trigger_type == 6 || control & (1 << 18) != 0 {
                TriggerTiming::After
            } else {
                TriggerTiming::Before
            };
            if timing == TriggerTiming::Before {
                return Some((index, TriggerTiming::Before));
            }
            if after.is_none() {
                after = Some((index, TriggerTiming::After));
            }
        }
        after
    }

    fn record_trigger_hit(&mut self, index: usize, timing: TriggerTiming) {
        let Some(trigger) = self.triggers.get_mut(index) else {
            return;
        };
        let trigger_type = if self.xlen == 64 {
            (trigger.tdata1 >> 60) as u32
        } else {
            ((trigger.tdata1 >> 28) & 0xF) as u32
        };
        match trigger_type {
            2 => trigger.tdata1 |= 1 << 20,
            6 => {
                // hit1[25] is the MSB and hit0[22] the LSB (Debug Spec 1.0,
                // 5.7.12). 1 = before, 3 = immediately after.
                let hit = match timing {
                    TriggerTiming::Before => 1u64,
                    TriggerTiming::After => 3u64,
                };
                if hit & 1 != 0 {
                    trigger.tdata1 |= 1 << 22;
                }
                if hit & 2 != 0 {
                    trigger.tdata1 |= 1 << 25;
                }
            }
            _ => {}
        }
    }

    fn execute_one_instruction(&mut self, pc: u64) -> bool {
        let bytes = self.read_memory_bytes(pc, 4);
        let instruction = u32::from_le_bytes(bytes.try_into().unwrap());
        let opcode = instruction & 0x7F;
        let rd = ((instruction >> 7) & 0x1F) as usize;
        let funct3 = (instruction >> 12) & 0x7;
        let rs1 = ((instruction >> 15) & 0x1F) as usize;

        match opcode {
            0x13 if funct3 == 0 => {
                // ADDI (including NOP as ADDI x0, x0, 0)
                let immediate = i64::from(instruction as i32 >> 20) as u64;
                let value = self.gprs[rs1].wrapping_add(immediate);
                self.write_gpr(rd, value);
            }
            0x37 => {
                // LUI
                self.write_gpr(rd, u64::from(instruction & 0xFFFF_F000));
            }
            0x03 if funct3 == 2 => {
                // LW
                let immediate = (i64::from(instruction) << 32 >> 52) as u64;
                let address = self.gprs[rs1].wrapping_add(immediate);
                let timing = self.data_trigger_timing(address, 4, false);
                if let Some((index, TriggerTiming::Before)) = timing {
                    // Timing=before: the memory access is performed, including
                    // side effects, but the destination register is not
                    // updated and dpc stays at this instruction.
                    let _ = self.read_memory_value(address, 4);
                    self.record_trigger_hit(index, TriggerTiming::Before);
                    self.halt_with_cause(CAUSE_TRIGGER);
                    return true;
                }
                let value = self.read_memory_value(address, 4) as u32;
                self.write_gpr(rd, value as i64 as u64);
                if let Some((index, TriggerTiming::After)) = timing {
                    let size = self.instruction_size(pc);
                    self.pc = self.mask_pc(pc.wrapping_add(size));
                    self.record_trigger_hit(index, TriggerTiming::After);
                    self.halt_with_cause(CAUSE_TRIGGER);
                    return true;
                }
            }
            0x23 if funct3 == 2 => {
                // SW
                let immediate = (((instruction >> 25) << 5) | ((instruction >> 7) & 0x1F)) as i32;
                let immediate = (i64::from(immediate) << 52 >> 52) as u64;
                let address = self.gprs[rs1].wrapping_add(immediate);
                let timing = self.data_trigger_timing(address, 4, true);
                if let Some((index, TriggerTiming::Before)) = timing {
                    self.record_trigger_hit(index, TriggerTiming::Before);
                    self.halt_with_cause(CAUSE_TRIGGER);
                    return true;
                }
                let rs2 = ((instruction >> 20) & 0x1F) as usize;
                self.write_memory_value(address, 4, u64::from(self.gprs[rs2] as u32));
                if let Some((index, TriggerTiming::After)) = timing {
                    let size = self.instruction_size(pc);
                    self.pc = self.mask_pc(pc.wrapping_add(size));
                    self.record_trigger_hit(index, TriggerTiming::After);
                    self.halt_with_cause(CAUSE_TRIGGER);
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    fn execute_trigger_timing(
        &self,
        pc: u64,
        instruction_size: u64,
    ) -> Option<(usize, TriggerTiming)> {
        let mut after = None;
        for (index, trigger) in self.triggers.iter().enumerate() {
            let Some((trigger_type, control)) = self.trigger_control(trigger) else {
                continue;
            };
            let m = control & (1 << 6) != 0;
            let execute = control & (1 << 2) != 0;
            if !m
                || !execute
                || trigger.tdata2 != pc
                || !Self::trigger_size_matches(trigger_type, control, instruction_size)
            {
                continue;
            }
            let timing = if trigger_type == 2 && control & (1 << 18) != 0 {
                TriggerTiming::After
            } else {
                TriggerTiming::Before
            };
            if timing == TriggerTiming::Before {
                return Some((index, TriggerTiming::Before));
            }
            if after.is_none() {
                after = Some((index, TriggerTiming::After));
            }
        }
        after
    }

    fn resume_hart(&mut self) {
        self.resume_ack = true;
        if !self.halted {
            return;
        }

        if self.dcsr & DCSR_STEP != 0 {
            self.dcsr &= !DCSR_STEP;
            let pc = self.pc;
            let size = self.instruction_size(pc);
            let execute_timing = self.execute_trigger_timing(pc, size);
            if let Some((index, TriggerTiming::Before)) = execute_timing {
                self.record_trigger_hit(index, TriggerTiming::Before);
                self.halt_with_cause(CAUSE_TRIGGER);
            } else if self.is_ebreak(pc) {
                self.halt_with_cause(CAUSE_EBREAK);
            } else if self.execute_one_instruction(pc) {
                return;
            } else {
                self.pc = self.mask_pc(pc.wrapping_add(size));
                if let Some((index, TriggerTiming::After)) = execute_timing {
                    self.record_trigger_hit(index, TriggerTiming::After);
                    self.halt_with_cause(CAUSE_TRIGGER);
                } else {
                    self.halt_with_cause(CAUSE_STEP);
                }
            }
            return;
        }

        self.halted = false;
        self.set_dcsr_cause(0);
        for _ in 0..MAX_RUN_INSTRUCTIONS {
            let pc = self.pc;
            let size = self.instruction_size(pc);
            let execute_timing = self.execute_trigger_timing(pc, size);
            if let Some((index, TriggerTiming::Before)) = execute_timing {
                self.record_trigger_hit(index, TriggerTiming::Before);
                self.dmcontrol_resumereq = false;
                self.halt_with_cause(CAUSE_TRIGGER);
                return;
            }
            if self.is_ebreak(pc) {
                self.dmcontrol_resumereq = false;
                self.halt_with_cause(CAUSE_EBREAK);
                return;
            }
            if self.execute_one_instruction(pc) {
                self.dmcontrol_resumereq = false;
                return;
            }
            self.pc = self.mask_pc(pc.wrapping_add(size));
            if let Some((index, TriggerTiming::After)) = execute_timing {
                self.record_trigger_hit(index, TriggerTiming::After);
                self.dmcontrol_resumereq = false;
                self.halt_with_cause(CAUSE_TRIGGER);
                return;
            }
        }
    }

    fn read_csr(&self, address: u16) -> u64 {
        match address {
            CSR_MISA => self.misa,
            CSR_TSELECT => u64::from(self.tselect),
            CSR_TDATA1 => self
                .triggers
                .get(self.tselect as usize)
                .map(|trigger| trigger.tdata1)
                .unwrap_or(0),
            CSR_TDATA2 => self
                .triggers
                .get(self.tselect as usize)
                .map(|trigger| trigger.tdata2)
                .unwrap_or(0),
            CSR_TINFO => {
                if (self.tselect as usize) < self.triggers.len() {
                    // Version 1 (ratified 1.0), with mcontrol (type 2) and
                    // mcontrol6 (type 6) advertised in info (Debug Spec 1.0,
                    // 5.7.5).
                    (1 << 24) | (1 << 2) | (1 << 6)
                } else {
                    1
                }
            }
            CSR_DCSR => u64::from(self.dcsr_value()),
            CSR_DPC => self.pc,
            CSR_MSTATUS => self.csrs.get(&address).copied().unwrap_or(0),
            _ => self.csrs.get(&address).copied().unwrap_or(0),
        }
    }

    fn write_csr(&mut self, address: u16, value: u64) {
        match address {
            CSR_MISA => {}
            CSR_TSELECT => {
                self.tselect = if self.tselect_clamps && !self.triggers.is_empty() {
                    (value as u32).min(self.triggers.len() as u32 - 1)
                } else {
                    value as u32
                };
            }
            CSR_TDATA1 => {
                if let Some(trigger) = self.triggers.get_mut(self.tselect as usize) {
                    let mut value = if self.xlen == 64 {
                        value
                    } else {
                        value & 0xFFFF_FFFF
                    };
                    let trigger_type = if self.xlen == 64 {
                        ((value >> 60) & 0xF) as u32
                    } else {
                        ((value >> 28) & 0xF) as u32
                    };
                    let dmode = if self.xlen == 64 {
                        value & (1 << 59) != 0
                    } else {
                        value & (1 << 27) != 0
                    };
                    let mut control = value as u32;
                    let mut changed = false;
                    // tdata1 is WARL: hardware must prevent action=1 with
                    // dmode=0 (RISC-V Debug Specification 1.0, 5.2/5.7.11).
                    if (trigger_type == 2 || trigger_type == 6)
                        && !dmode
                        && (control >> 12) & 0xF == 1
                    {
                        control &= !(0xF << 12);
                        changed = true;
                    }
                    // This model only implements address matching (select=0,
                    // MATCH=exact).
                    if trigger_type == 2 {
                        control &= !(1 << 19);
                        control &= !(0xF << 7);
                        changed = true;
                    } else if trigger_type == 6 {
                        control &= !(1 << 21);
                        control &= !(0xF << 7);
                        changed = true;
                    }
                    if trigger_type == 2 && self.trigger_maskmax != 0 && self.xlen == 32 {
                        // Maskmax is read-only WARL on the validated hardware.
                        control = (control & !(0x3F << 21)) | ((self.trigger_maskmax & 0x3F) << 21);
                        changed = true;
                    }
                    if changed {
                        value = if self.xlen == 64 {
                            (value & 0xFFFF_FFFF_0000_0000) | u64::from(control)
                        } else {
                            u64::from(control)
                        };
                    }
                    trigger.tdata1 = value;
                }
            }
            CSR_TDATA2 => {
                if let Some(trigger) = self.triggers.get_mut(self.tselect as usize) {
                    trigger.tdata2 = if self.xlen == 64 {
                        value
                    } else {
                        value & 0xFFFF_FFFF
                    };
                }
            }
            CSR_TINFO => {}
            CSR_DCSR => self.dcsr = (value as u32) & 0x0FFF_FFFF,
            CSR_DPC => {
                self.pc = self.mask_pc(value);
            }
            CSR_MSTATUS => {
                self.csrs.insert(address, value);
            }
            _ => {
                self.csrs.insert(address, value);
            }
        }
    }

    fn read_register(&self, regno: u16) -> u64 {
        if regno <= 0xFFF {
            self.read_csr(regno)
        } else if (GPR_BASE..=GPR_LAST).contains(&regno) {
            let index = (regno - GPR_BASE) as usize;
            if index == 0 { 0 } else { self.gprs[index] }
        } else {
            0
        }
    }

    fn write_register(&mut self, regno: u16, value: u64) {
        if regno <= 0xFFF {
            self.write_csr(regno, value);
        } else if (GPR_BASE..=GPR_LAST).contains(&regno) {
            let index = (regno - GPR_BASE) as usize;
            if index != 0 {
                self.gprs[index] = if self.xlen == 64 {
                    value
                } else {
                    value & 0xFFFF_FFFF
                };
            }
        }
    }

    fn write_gpr(&mut self, index: usize, value: u64) {
        if index == 0 {
            return;
        }
        self.gprs[index] = if self.xlen == 64 {
            value
        } else {
            value & 0xFFFF_FFFF
        };
    }

    fn sign_extend(value: u64, bits: u32) -> i64 {
        let shift = 64 - bits;
        ((value << shift) as i64) >> shift
    }

    fn execute_program_buffer(&mut self) -> Result<(), ()> {
        for index in 0..self.progbuf_size as usize {
            let instruction = self.progbuf[index];
            if instruction == 0x0010_0073 {
                return Ok(());
            }

            let opcode = instruction & 0x7F;
            let rd = ((instruction >> 7) & 0x1F) as usize;
            let funct3 = (instruction >> 12) & 0x7;
            let rs1 = ((instruction >> 15) & 0x1F) as usize;
            let rs2 = ((instruction >> 20) & 0x1F) as usize;

            match opcode {
                0x03 => {
                    let immediate = i64::from((instruction as i32) >> 20);
                    let address = self.gprs[rs1].wrapping_add(immediate as u64);
                    let width = match funct3 {
                        0 | 4 => 1,
                        1 | 5 => 2,
                        2 | 6 => 4,
                        3 => 8,
                        _ => return Err(()),
                    };
                    let raw = self.read_memory_value(address, width);
                    let value = match funct3 {
                        0 => Self::sign_extend(raw, 8) as u64,
                        1 => Self::sign_extend(raw, 16) as u64,
                        2 => Self::sign_extend(raw, 32) as u64,
                        _ => raw,
                    };
                    self.write_gpr(rd, value);
                }
                0x23 => {
                    let immediate =
                        (((instruction >> 25) << 5) | ((instruction >> 7) & 0x1F)) as i32;
                    let immediate = (immediate << 20) >> 20;
                    let address = self.gprs[rs1].wrapping_add(immediate as i64 as u64);
                    let width = match funct3 {
                        0 => 1,
                        1 => 2,
                        2 => 4,
                        3 => 8,
                        _ => return Err(()),
                    };
                    self.write_memory_value(address, width, self.gprs[rs2]);
                }
                0x13 if funct3 == 0 => {
                    let immediate = i64::from((instruction as i32) >> 20);
                    let value = self.gprs[rs1].wrapping_add(immediate as u64);
                    self.write_gpr(rd, value);
                }
                0x37 => {
                    let value = u64::from(instruction & 0xFFFF_F000);
                    self.write_gpr(rd, value);
                }
                0x73 => {
                    let csr = (instruction >> 20) as u16;
                    let old = self.read_csr(csr);
                    let zimm_or_reg = if funct3 >= 5 {
                        rs1 as u64
                    } else {
                        self.gprs[rs1]
                    };
                    match funct3 {
                        1 | 5 => self.write_csr(csr, zimm_or_reg),
                        2 | 6 if rs1 != 0 => self.write_csr(csr, old | zimm_or_reg),
                        3 | 7 if rs1 != 0 => self.write_csr(csr, old & !zimm_or_reg),
                        2 | 3 | 6 | 7 => {}
                        _ => return Err(()),
                    }
                    self.write_gpr(rd, old);
                }
                _ => return Err(()),
            }
        }
        Ok(())
    }

    fn execute_abstract_command(&mut self, value: u32, _autoexec: bool) {
        if let Some(cmderr) = self.inject_cmderr.pop_front() {
            self.abstract_cmderr = cmderr;
            return;
        }
        self.last_command = Some(value);

        let cmd_type = (value >> 24) & 0xFF;

        match cmd_type {
            0 => {
                let transfer = value & (1 << 17) != 0;
                let write = value & (1 << 16) != 0;
                let aarsize = (value >> 20) & 0x7;
                let regno = (value & 0xFFFF) as u16;
                let postexec = value & (1 << 18) != 0;

                if transfer {
                    if write {
                        let data = if aarsize >= 3 {
                            (u64::from(self.data[1]) << 32) | u64::from(self.data[0])
                        } else {
                            u64::from(self.data[0])
                        };
                        self.write_register(regno, data);
                    } else {
                        if self.tinfo_raises_exception && regno == CSR_TINFO {
                            self.abstract_cmderr = 3;
                            return;
                        }
                        let data = self.read_register(regno);
                        self.data[0] = data as u32;
                        self.data[1] = (data >> 32) as u32;
                    }
                }

                if postexec && self.execute_program_buffer().is_err() {
                    self.abstract_cmderr = 2;
                } else {
                    self.abstract_cmderr = 0;
                }
            }
            2 => {
                let write = value & (1 << 16) != 0;
                let aamsize = (value >> 20) & 0x7;
                let postincrement = value & (1 << 19) != 0;
                let width = match aamsize {
                    0 => 1,
                    1 => 2,
                    2 => 4,
                    3 => 8,
                    4 => 16,
                    _ => {
                        self.abstract_cmderr = 2;
                        return;
                    }
                };

                let address = if self.xlen == 64 {
                    (u64::from(self.data[3]) << 32) | u64::from(self.data[2])
                } else {
                    u64::from(self.data[1])
                };

                if write {
                    let data = if width > 4 {
                        (u64::from(self.data[1]) << 32) | u64::from(self.data[0])
                    } else {
                        u64::from(self.data[0])
                    };
                    self.write_memory_value(address, width, data);
                } else {
                    let data = self.read_memory_value(address, width);
                    self.data[0] = data as u32;
                    self.data[1] = (data >> 32) as u32;
                }

                if postincrement {
                    let next = address.wrapping_add(width as u64);
                    if self.xlen == 64 {
                        self.data[2] = next as u32;
                        self.data[3] = (next >> 32) as u32;
                    } else {
                        self.data[1] = next as u32;
                    }
                }

                self.abstract_cmderr = 0;
            }
            _ => self.abstract_cmderr = 2,
        }
    }
}
