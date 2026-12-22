mod cortex_a;
mod cortex_m;

use std::collections::HashMap;

use probe_rs::architecture::arm::ap::{ApClass, ApType, IDR};

pub use cortex_a::{AProfileState, ArmV8aProfileState};

const DP_ID: u8 = 0x0;
const DP_CTRL_STAT: u8 = 0x4;
const DP_SELECT: u8 = 0x8;
const DP_RDBUFF: u8 = 0xC;
const AP_CSW: u16 = 0x00;
const AP_TAR: u16 = 0x04;
const AP_DRW: u16 = 0x0C;
const AP_BASE: u16 = 0xF8;
const AP_IDR: u16 = 0xFC;
pub const ARM_A_DEBUG_BASE: u64 = 0x8000_1000;
pub const ARM_V8A_DEBUG_BASE: u64 = 0x8000_0000;
pub const ARM_V8A_CTI_BASE: u64 = 0x8000_2000;

#[derive(Debug)]
pub struct ApState {
    regs: [u32; 256],
}

impl ApState {
    fn memory_ap() -> Self {
        let mut regs = [0u32; 256];

        let mut idr = IDR::from_raw(0);
        idr.set_REVISION(0);
        idr.set_DESIGNER(jep106::JEP106Code::new(4, 0x3b));
        idr.set_CLASS(ApClass::MemAp);
        idr.set_VARIANT(0);
        idr.set_TYPE(ApType::AmbaAhb3);
        regs[AP_IDR as usize] = idr.into();

        // Present, ADIv5 base address format.
        regs[AP_BASE as usize] = 0x0000_0003;
        ApState { regs }
    }
}

#[derive(Debug)]
pub struct ArmTargetState {
    // ADI transport state.
    pub dpidr: u32,
    pub ctrl_stat: u32,
    pub select: u32,
    pub pending_ap_read: u32,
    pub aps: HashMap<u8, ApState>,

    // A-profile debug register model, if configured.
    pub a_profile: Option<cortex_a::AProfileState>,
    pub armv8a_profile: Option<cortex_a::ArmV8aProfileState>,

    // Target memory.
    pub memory: HashMap<u64, u8>,

    // Cortex-M state.
    pub cortex_m: cortex_m::CortexMTargetState,
}

impl ArmTargetState {
    pub fn new() -> Self {
        let mut aps = HashMap::new();
        aps.insert(0, ApState::memory_ap());

        let mut state = Self {
            // ARM SW-DP, DPv1, part 0xBA, designer 0x23B.
            dpidr: 0x2BA0_1477,
            ctrl_stat: 0,
            select: 0,
            pending_ap_read: 0,
            aps,
            a_profile: None,
            armv8a_profile: None,
            memory: HashMap::new(),
            cortex_m: cortex_m::CortexMTargetState::new(),
        };
        state.write_raw_word(cortex_m::DWT_CTRL, 0x4000_0001);
        state
    }

    pub fn write_memory_bytes(&mut self, address: u64, data: &[u8]) {
        for (offset, byte) in data.iter().copied().enumerate() {
            self.memory.insert(address + offset as u64, byte);
        }
    }

    pub fn read_memory_bytes(&self, address: u64, len: usize) -> Vec<u8> {
        (0..len)
            .map(|offset| {
                self.memory
                    .get(&(address + offset as u64))
                    .copied()
                    .unwrap_or(0)
            })
            .collect()
    }

    pub fn read_raw_word(&self, address: u64) -> u32 {
        let bytes = self.read_memory_bytes(address, 4);
        u32::from_le_bytes(bytes.try_into().unwrap())
    }

    pub fn write_raw_word(&mut self, address: u64, value: u32) {
        self.write_memory_bytes(address, &value.to_le_bytes());
    }

    pub fn ap_sel(&self) -> u8 {
        ((self.select >> 24) & 0xFF) as u8
    }

    pub fn ap_bank(&self) -> u8 {
        ((self.select >> 4) & 0xF) as u8
    }

    pub fn dp_bank(&self) -> u8 {
        (self.select & 0xF) as u8
    }

    pub fn ap_register_address(&self, addr: u8) -> u16 {
        (u16::from(self.ap_bank()) << 4) | u16::from(addr & 0xC)
    }

    pub fn read_dp_register(&mut self, addr: u8) -> u32 {
        match addr {
            DP_ID if self.dp_bank() == 0 => self.dpidr,
            DP_CTRL_STAT if self.dp_bank() == 0 => {
                let mut ctrl = self.ctrl_stat;
                if ctrl & (1 << 30) != 0 {
                    ctrl |= 1 << 31;
                }
                if ctrl & (1 << 28) != 0 {
                    ctrl |= 1 << 29;
                }
                ctrl |= 1 << 6; // READOK
                ctrl
            }
            DP_SELECT => self.select,
            DP_RDBUFF => std::mem::take(&mut self.pending_ap_read),
            _ => 0,
        }
    }

    pub fn write_dp_register(&mut self, addr: u8, value: u32) {
        match addr {
            DP_ID => {
                // ABORT is not banked.
                if value & (1 << 4) != 0 {
                    self.ctrl_stat &= !(1 << 1); // ORUNERRCLR -> STICKYORUN
                }
                if value & (1 << 3) != 0 {
                    self.ctrl_stat &= !(1 << 7); // WDATAERRCLR -> WDATAERR
                }
                if value & (1 << 2) != 0 {
                    self.ctrl_stat &= !(1 << 5); // STKERRCLR -> STICKYERR
                }
                if value & (1 << 1) != 0 {
                    self.ctrl_stat &= !(1 << 4); // STKCMPCLR -> STICKYCMP
                }
            }
            DP_CTRL_STAT if self.dp_bank() == 0 => {
                // Sticky flags are write-1-to-clear on CTRL/STAT writes.
                let sticky_mask = (1 << 1) | (1 << 4) | (1 << 5) | (1 << 7);
                let cleared = value & sticky_mask;
                self.ctrl_stat &= !cleared;
                let remaining_sticky = self.ctrl_stat & sticky_mask;
                self.ctrl_stat =
                    (value & !((1 << 31) | (1 << 29) | sticky_mask)) | remaining_sticky;
            }
            DP_SELECT => self.select = value,
            DP_RDBUFF => {}
            _ => {}
        }
    }

    pub fn read_ap_register(&mut self, ap_sel: u8, reg_addr: u16) -> u32 {
        if (0x10..=0x1C).contains(&reg_addr) {
            let Some(ap) = self.aps.get(&ap_sel) else {
                return 0;
            };
            let tar = u64::from(ap.regs[AP_TAR as usize]);
            return self.read_word(tar + u64::from(reg_addr - 0x10));
        }
        if reg_addr == AP_DRW {
            let Some(ap) = self.aps.get(&ap_sel) else {
                return 0;
            };
            let csw = ap.regs[AP_CSW as usize];
            let tar = ap.regs[AP_TAR as usize];
            let (value, new_tar) = self.memory_read(u64::from(tar), csw);
            if let Some(ap) = self.aps.get_mut(&ap_sel) {
                ap.regs[AP_TAR as usize] = new_tar as u32;
                ap.regs[AP_DRW as usize] = value;
            }
            return value;
        }

        self.aps
            .get(&ap_sel)
            .and_then(|ap| ap.regs.get(reg_addr as usize))
            .copied()
            .unwrap_or(0)
    }

    pub fn write_ap_register(&mut self, ap_sel: u8, reg_addr: u16, value: u32) {
        if (0x10..=0x1C).contains(&reg_addr) {
            let Some(ap) = self.aps.get(&ap_sel) else {
                return;
            };
            let tar = u64::from(ap.regs[AP_TAR as usize]);
            self.write_word(tar + u64::from(reg_addr - 0x10), value);
            return;
        }
        if reg_addr == AP_DRW {
            let Some(ap) = self.aps.get(&ap_sel) else {
                return;
            };
            let csw = ap.regs[AP_CSW as usize];
            let tar = ap.regs[AP_TAR as usize];
            let new_tar = self.memory_write(u64::from(tar), csw, value);
            if let Some(ap) = self.aps.get_mut(&ap_sel) {
                ap.regs[AP_TAR as usize] = new_tar as u32;
                ap.regs[AP_DRW as usize] = value;
            }
            return;
        }

        if let Some(ap) = self.aps.get_mut(&ap_sel)
            && let Some(register) = ap.regs.get_mut(reg_addr as usize)
        {
            *register = value;
        }
    }

    pub fn memory_size(csw: u32) -> u64 {
        match csw & 0x7 {
            0 => 1, // U8
            1 => 2, // U16
            _ => 4, // U32
        }
    }

    pub fn memory_increment(csw: u32) -> u64 {
        // 0b00 = off, 0b01 = single, 0b10 = packed.
        if (csw >> 4) & 0x3 == 0 {
            0
        } else {
            Self::memory_size(csw)
        }
    }

    pub fn memory_read(&mut self, address: u64, csw: u32) -> (u32, u64) {
        let value = self.read_word(address & !3);
        (value, address.wrapping_add(Self::memory_increment(csw)))
    }

    pub fn memory_write(&mut self, address: u64, csw: u32, value: u32) -> u64 {
        let size = Self::memory_size(csw);
        match size {
            1 => {
                let lane = ((address & 3) * 8) as u32;
                let byte = ((value >> lane) & 0xFF) as u8;
                let word_address = address & !3;
                let mut word = self.read_word(word_address);
                word = (word & !(0xFF << lane)) | (u32::from(byte) << lane);
                self.write_word(word_address, word);
            }
            2 => {
                let lane = ((address & 3) * 8) as u32;
                let half = ((value >> lane) & 0xFFFF) as u16;
                let word_address = address & !3;
                let mut word = self.read_word(word_address);
                word = (word & !(0xFFFF << lane)) | (u32::from(half) << lane);
                self.write_word(word_address, word);
            }
            _ => {
                let word_address = address & !3;
                self.write_word(word_address, value);
            }
        }

        address.wrapping_add(Self::memory_increment(csw))
    }

    pub fn read_word(&mut self, address: u64) -> u32 {
        if let Some(value) = self.read_debug_word(address) {
            return value;
        }
        self.read_raw_word(address)
    }

    pub fn write_word(&mut self, address: u64, value: u32) {
        if self.write_debug_word(address, value) {
            return;
        }
        self.write_raw_word(address, value);
    }
}
