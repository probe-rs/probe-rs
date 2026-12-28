use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::arm_model::{AProfileState, ArmTargetState, ArmV8aProfileState};
pub use crate::arm_model::{ARM_A_DEBUG_BASE, ARM_V8A_CTI_BASE, ARM_V8A_DEBUG_BASE};
use crate::riscv_model::RiscvTargetState;
use crate::xtensa_model::{InjectedExecError, SR_PS, XtensaTargetState};

pub const DWT_BASE: u64 = 0xE000_1000;
pub const DWT_CTRL: u64 = DWT_BASE;
pub const DWT_COMP0: u64 = DWT_BASE + 0x20;
pub const DWT_MASK0: u64 = DWT_BASE + 0x24;
pub const DWT_FUNCTION0: u64 = DWT_BASE + 0x28;
pub const ACK_OK: u8 = 0b001;
pub const ACK_WAIT: u8 = 0b010;
pub const ACK_FAULT: u8 = 0b100;

const STICKYORUN: u32 = 1 << 1;
const STICKYERR: u32 = 1 << 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Arm,
    Riscv,
    Xtensa,
}

#[derive(Debug)]
enum TargetInner {
    Arm(Box<ArmTargetState>),
    Riscv(Box<RiscvTargetState>),
    Xtensa(Box<XtensaTargetState>),
}

#[derive(Debug)]
pub struct TargetModel {
    inner: TargetInner,
    jtag_waits: VecDeque<()>,
    swd_waits: usize,
}

impl TargetModel {
    pub(crate) fn kind(&self) -> TargetKind {
        match self.inner {
            TargetInner::Arm(_) => TargetKind::Arm,
            TargetInner::Riscv(_) => TargetKind::Riscv,
            TargetInner::Xtensa(_) => TargetKind::Xtensa,
        }
    }

    pub(crate) fn arm(&self) -> &ArmTargetState {
        match &self.inner {
            TargetInner::Arm(state) => state,
            _ => panic!("expected ARM target model"),
        }
    }

    pub(crate) fn arm_mut(&mut self) -> &mut ArmTargetState {
        match &mut self.inner {
            TargetInner::Arm(state) => state,
            _ => panic!("expected ARM target model"),
        }
    }

    pub(crate) fn riscv_mut(&mut self) -> &mut RiscvTargetState {
        match &mut self.inner {
            TargetInner::Riscv(state) => state,
            _ => panic!("expected RISC-V target model"),
        }
    }

    pub(crate) fn xtensa_mut(&mut self) -> &mut XtensaTargetState {
        match &mut self.inner {
            TargetInner::Xtensa(state) => state,
            _ => panic!("expected Xtensa target model"),
        }
    }

    pub(crate) fn handle_jtag_abort(&mut self, value: u32) {
        self.arm_mut().write_dp_register(0x0, value);
    }

    pub(crate) fn jtag_idcode(&self) -> u32 {
        0x4BA0_1477
    }

    pub(crate) fn swd_line_reset(&mut self) {
        let state = self.arm_mut();
        state.select = 0;
        state.pending_ap_read = 0;
    }

    pub(crate) fn system_reset(&mut self) {
        match &mut self.inner {
            TargetInner::Arm(state) => state.system_reset(),
            TargetInner::Riscv(state) => {
                let pc = state.reset_pc;
                state.pc = pc;
                state.halted = false;
            }
            TargetInner::Xtensa(state) => state.reset_core(),
        }
    }

    pub(crate) fn jtag_access(&mut self, ap: bool, addr: u8, read: bool, value: u32) -> (u32, u32) {
        if ap {
            if !self.jtag_waits.is_empty() {
                self.jtag_waits.pop_front();
                self.arm_mut().ctrl_stat |= STICKYORUN;
                return (0, 0x1); // JTAG-DP WAIT response
            }
            if self.arm().ctrl_stat & STICKYORUN != 0 {
                self.arm_mut().ctrl_stat |= STICKYERR;
                return (0, 0x4);
            }
        }

        let state = self.arm_mut();
        let ap_sel = state.ap_sel();
        let reg_addr = state.ap_register_address(addr);
        if read {
            let data = if ap {
                let value = state.read_ap_register(ap_sel, reg_addr);
                state.pending_ap_read = value;
                value
            } else if addr == 0xC {
                state.pending_ap_read
            } else {
                state.read_dp_register(addr)
            };
            (data, 0x2)
        } else {
            if ap {
                state.write_ap_register(ap_sel, reg_addr, value);
            } else {
                state.write_dp_register(addr, value);
            }
            (0, 0x2)
        }
    }

    pub(crate) fn swd_access(&mut self, ap: bool, addr: u8, read: bool, data: u32) -> (u8, u32) {
        if ap && self.swd_waits > 0 {
            self.swd_waits -= 1;
            self.arm_mut().ctrl_stat |= STICKYORUN;
            return (ACK_WAIT, 0);
        }
        let state = self.arm_mut();
        let ap_sel = state.ap_sel();
        let reg_addr = state.ap_register_address(addr);
        if ap && state.ctrl_stat & STICKYERR != 0 {
            return (ACK_FAULT, 0);
        }
        if read {
            let value = if ap {
                let returned = std::mem::take(&mut state.pending_ap_read);
                state.pending_ap_read = state.read_ap_register(ap_sel, reg_addr);
                returned
            } else if addr == 0xC {
                state.pending_ap_read
            } else {
                state.read_dp_register(addr)
            };
            (ACK_OK, value)
        } else {
            if ap {
                state.write_ap_register(ap_sel, reg_addr, data);
            } else {
                state.write_dp_register(addr, data);
            }
            (ACK_OK, 0)
        }
    }
}

/// Handle to prepare target memory and inject target-side conditions.
///
/// Tests drive `probe-rs` through `FakeProbe` and public `probe-rs` APIs; this
/// handle only models target memory, target state, and target faults.
#[derive(Debug, Clone)]
pub struct TargetHandle {
    inner: Arc<Mutex<TargetModel>>,
}

impl TargetHandle {
    pub fn new_arm_m3() -> Self {
        let mut state = ArmTargetState::new();
        // Six instruction breakpoint units, matching the common suite profile.
        state.cortex_m.fp_ctrl_config = (1 << 28) | (6 << 4);
        Self::from_arm_state(state)
    }

    pub fn new_arm_profile(core_type: probe_rs::CoreType) -> Self {
        let mut state = ArmTargetState::new();
        match core_type {
            probe_rs::CoreType::Armv6m => {
                state.cortex_m.cpu_id = 0x410C_C601;
                // Armv6-M uses FPB revision 0 (REPLACE field encoding).
                state.cortex_m.fp_ctrl_config = 4 << 4;
            }
            probe_rs::CoreType::Armv7em => {
                state.cortex_m.cpu_id = 0x411F_C270;
                state.cortex_m.fp_ctrl_config = (1 << 28) | (8 << 4);
                state.cortex_m.mvfr0 = 0x1011_0221;
            }
            probe_rs::CoreType::Armv8m => {
                state.cortex_m.cpu_id = 0x411F_D230;
                state.cortex_m.fp_ctrl_config = (1 << 28) | (8 << 4);
            }
            probe_rs::CoreType::Armv7m => {
                state.cortex_m.fp_ctrl_config = (1 << 28) | (6 << 4);
            }
            _ => panic!("not a Cortex-M core type: {core_type:?}"),
        }
        Self::from_arm_state(state)
    }

    pub fn new_armv7ar() -> Self {
        let mut state = ArmTargetState::new();
        state.a_profile = Some(AProfileState::new(ARM_A_DEBUG_BASE));
        Self::from_arm_state(state)
    }

    pub fn new_armv8a() -> Self {
        let mut state = ArmTargetState::new();
        state.armv8a_profile = Some(ArmV8aProfileState::new(
            ARM_V8A_DEBUG_BASE,
            ARM_V8A_CTI_BASE,
        ));
        Self::from_arm_state(state)
    }

    pub fn new_armv8a_aarch32() -> Self {
        let mut state = ArmTargetState::new();
        state.armv8a_profile = Some(ArmV8aProfileState::new_aarch32(
            ARM_V8A_DEBUG_BASE,
            ARM_V8A_CTI_BASE,
        ));
        Self::from_arm_state(state)
    }

    pub fn new_bcm2711_a72() -> Self {
        let mut state = ArmTargetState::new();
        let mut profile = ArmV8aProfileState::new(ARM_V8A_DEBUG_BASE, ARM_V8A_CTI_BASE);
        profile.pc = 0x10458;
        profile.reset_pc = 0;
        profile.reset_psr = 0x3CD;
        profile.sp = 0x7FFA0;
        profile.psr = 0x6000_03C9;
        profile.edscr_el = 2;
        profile.eddfr = 0x1030_5106;
        profile.fpsr_write_mask = 0xF800_009F;
        profile.fpcr_write_mask = 0x07C0_0000;
        state.armv8a_profile = Some(profile);
        Self::from_arm_state(state)
    }

    pub fn new_riscv(xlen: u32) -> Self {
        let mut state = RiscvTargetState::new(1, 1, true, xlen);
        state.progbuf_size = 16;
        Self::from_inner(TargetInner::Riscv(Box::new(state)))
    }

    pub fn new_riscv_multi(harts: u32, hartsel_bits: u32, reports_nonexistent: bool) -> Self {
        let mut state = RiscvTargetState::new(hartsel_bits, harts, reports_nonexistent, 32);
        state.progbuf_size = 16;
        Self::from_inner(TargetInner::Riscv(Box::new(state)))
    }

    pub fn new_xtensa(reset_pc: u32) -> Self {
        let mut state = XtensaTargetState::new();
        state.reset_pc = reset_pc;
        state.special[crate::xtensa_model::SR_EPC6 as usize] = reset_pc;
        Self::from_inner(TargetInner::Xtensa(Box::new(state)))
    }

    fn from_arm_state(state: ArmTargetState) -> Self {
        Self::from_inner(TargetInner::Arm(Box::new(state)))
    }

    fn from_inner(inner: TargetInner) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TargetModel {
                inner,
                jtag_waits: VecDeque::new(),
                swd_waits: 0,
            })),
        }
    }

    pub fn kind(&self) -> TargetKind {
        self.lock().kind()
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, TargetModel> {
        self.inner.lock().expect("target model mutex poisoned")
    }

    pub fn write_word(&self, address: u64, value: u32) {
        match &mut self.lock().inner {
            TargetInner::Arm(state) => state.write_raw_word(address, value),
            TargetInner::Riscv(state) => state.write_memory_value(address, 4, u64::from(value)),
            TargetInner::Xtensa(state) => state.write_memory_u32(address, value),
        }
    }

    pub fn write_halfword(&self, address: u64, value: u16) {
        self.write_bytes(address, &value.to_le_bytes());
    }

    pub fn write_halfwords(&self, address: u64, values: &[u16]) {
        for (index, value) in values.iter().copied().enumerate() {
            self.write_halfword(address + 2 * index as u64, value);
        }
    }

    pub fn write_bytes(&self, address: u64, data: &[u8]) {
        let mut guard = self.lock();
        match &mut guard.inner {
            TargetInner::Arm(state) => state.write_memory_bytes(address, data),
            TargetInner::Riscv(state) => {
                for (index, byte) in data.iter().copied().enumerate() {
                    state.write_memory_value(address + index as u64, 1, u64::from(byte));
                }
            }
            TargetInner::Xtensa(state) => {
                for (index, byte) in data.iter().copied().enumerate() {
                    let addr = address + index as u64;
                    let word_addr = addr & !3;
                    let shift = (addr & 3) * 8;
                    let mut word = state.read_memory_u32(word_addr);
                    word = (word & !(0xFF << shift)) | (u32::from(byte) << shift);
                    state.write_memory_u32(word_addr, word);
                }
            }
        }
    }

    pub fn read_bytes(&self, address: u64, len: usize) -> Vec<u8> {
        let guard = self.lock();
        (0..len)
            .map(|index| {
                let addr = address + index as u64;
                let shift = (addr & 3) * 8;
                match &guard.inner {
                    TargetInner::Arm(state) => {
                        ((state.read_raw_word(addr & !3) >> shift) & 0xFF) as u8
                    }
                    TargetInner::Riscv(state) => state.read_memory_value(addr, 1) as u8,
                    TargetInner::Xtensa(state) => {
                        ((state.read_memory_u32(addr & !3) >> shift) & 0xFF) as u8
                    }
                }
            })
            .collect()
    }

    pub fn write_vector_table(&self, reset_handler: u32, stack_pointer: u32) {
        self.write_word(0, stack_pointer);
        self.write_word(4, reset_handler);
    }

    pub fn read_target_memory_word(&self, address: u64) -> u32 {
        let bytes = self.read_bytes(address, 4);
        u32::from_le_bytes(bytes.try_into().unwrap())
    }

    pub fn fail_next_jtag_ap_with_wait(&self) {
        self.lock().jtag_waits.push_back(());
    }

    pub fn fail_next_swd_ap_with_wait(&self) {
        self.lock().swd_waits += 1;
    }

    pub fn ctrl_stat(&self) -> u32 {
        self.lock().arm().ctrl_stat
    }

    pub fn sticky_flags_set(&self) -> bool {
        self.ctrl_stat() & (STICKYORUN | STICKYERR) != 0
    }

    pub(crate) fn jtag_idcode(&self) -> u32 {
        self.lock().jtag_idcode()
    }

    // Fault and state setup helpers for tests.

    pub fn set_cpacr(&self, value: u32) {
        self.lock().arm_mut().a_profile.as_mut().unwrap().cpacr = value;
    }

    pub fn push_a32_fault_range(&self, start: u32, end: u32) {
        self.lock()
            .arm_mut()
            .a_profile
            .as_mut()
            .unwrap()
            .fault_ranges
            .push((start, end));
    }

    pub fn inject_dtrrx(&self, value: u32) {
        let mut guard = self.lock();
        let profile = guard.arm_mut().a_profile.as_mut().unwrap();
        profile.dbgdtrrx = value;
        profile.dbgdscr_rxfull_l = true;
    }

    pub fn dtrrx_full(&self) -> bool {
        self.lock()
            .arm()
            .a_profile
            .as_ref()
            .unwrap()
            .dbgdscr_rxfull_l
    }

    pub fn set_a64_xreg(&self, index: usize, value: u64) {
        self.lock().arm_mut().armv8a_profile.as_mut().unwrap().x[index] = value;
    }

    pub fn set_cortex_m_mvfr(&self, mvfr0: u32, mvfr1: u32) {
        let mut guard = self.lock();
        let state = guard.arm_mut();
        state.cortex_m.mvfr0 = mvfr0;
        state.cortex_m.mvfr1 = mvfr1;
    }

    pub fn set_riscv_pc(&self, pc: u64) {
        self.lock().riscv_mut().pc = pc;
    }

    pub fn set_riscv_reset_and_pc(&self, pc: u64) {
        let mut guard = self.lock();
        let state = guard.riscv_mut();
        state.reset_pc = pc;
        state.pc = pc;
    }

    pub fn inject_dmi_read_status(&self, status: u8) {
        self.lock().riscv_mut().injected_dmi_read = Some(status);
    }

    pub fn queue_cmderr(&self, code: u32) {
        self.lock().riscv_mut().inject_cmderr.push_back(code);
    }

    pub fn set_hart_unavailable(&self, hart: u32) {
        self.lock().riscv_mut().unavailable_harts.insert(hart);
    }

    pub fn set_xtensa_exec_error(&self, error: Option<InjectedExecError>) {
        self.lock().xtensa_mut().injected_exec_error = error;
    }

    pub fn set_xtensa_nar_status(&self, status: Option<u8>) {
        self.lock().xtensa_mut().injected_nar_status = status;
    }

    pub fn seed_xtensa_window_state(&self) {
        const WINDOW_BASE_SR: usize = 72;
        const WINDOW_START_SR: usize = 73;
        const PS_WOE: u32 = 1 << 18;
        let mut guard = self.lock();
        let state = match &mut guard.inner {
            TargetInner::Xtensa(state) => state,
            _ => panic!("expected Xtensa target model"),
        };
        for (index, register) in state.cpu.iter_mut().enumerate() {
            *register = 0x1000_0000 + index as u32;
        }
        state.special[WINDOW_BASE_SR] = 1;
        state.special[WINDOW_START_SR] = 0;
        state.special[SR_PS as usize] = PS_WOE;
    }

    pub fn xtensa_cpu_register(&self, index: usize) -> u32 {
        match &self.lock().inner {
            TargetInner::Xtensa(state) => state.cpu[index],
            _ => panic!("expected Xtensa target model"),
        }
    }
}
