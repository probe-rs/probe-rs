use std::time::Duration;

use bitvec::prelude::BitVec;
use probe_rs::{
    architecture::{
        arm::{
            ArmCommunicationInterface, ArmDebugInterface, ArmError, sequences::ArmDebugSequence,
        },
        riscv::{
            communication_interface::{RiscvError, RiscvInterfaceBuilder},
            dtm::jtag_dtm::JtagDtmBuilder,
        },
        xtensa::communication_interface::{
            XtensaCommunicationInterface, XtensaDebugInterfaceState, XtensaError,
        },
    },
    probe::{
        BitbangJtag, BitbangSwd, DebugProbe, DebugProbeError, IoSequenceItem, JtagChain,
        JtagChainAccess, JtagChainState, Pins, SwdProbe, SwdSettings, TapState, WireProtocol,
    },
};

use crate::model::{TargetHandle, TargetKind};

const ARM_IR_LEN: usize = 4;
const RISCV_IR_LEN: usize = 5;
const XTENSA_IR_LEN: usize = 5;

const ARM_ABORT_IR: u32 = 0x8;
const ARM_DPACC_IR: u32 = 0xA;
const ARM_APACC_IR: u32 = 0xB;
const ARM_IDCODE_IR: u32 = 0xE;

const RISCV_IDCODE_IR: u32 = 0x01;
const RISCV_DTMCS_IR: u32 = 0x10;
const RISCV_DMI_IR: u32 = 0x11;
const RISCV_IDCODE: u32 = 0x10F3_4477;

const XTENSA_NAR_NDR_IR: u32 = 0x1C;
const XTENSA_POWER_CONTROL_IR: u32 = 0x08;
const XTENSA_POWER_STATUS_IR: u32 = 0x09;
const XTENSA_IDCODE_IR: u32 = 0x1E;
const XTENSA_IDCODE: u32 = 0x1200_34E5;

#[derive(Debug)]
struct TapCommon {
    ir: u32,
    ir_shift: u64,
    dr_shift: u64,
    dr_len: usize,
    ir_len: usize,
}

#[derive(Debug)]
enum TapData {
    Arm {
        last_data: u32,
        last_ack: u32,
    },
    Riscv {
        abits: u32,
        dmi_response: u64,
        dmi_pending: Option<u64>,
        dmistat: u32,
    },
    Xtensa {
        nar_address: u8,
        nar_write: bool,
    },
}

/// Drives and samples wires without higher-level probe commands.
///
/// JTAG uses [`BitbangJtag::shift`], which `probe-rs` turns into JTAG batches and
/// TAP paths. SWD uses [`BitbangSwd::swd_io`], where the target decodes the bits.
#[derive(Debug)]
pub struct FakeProbe {
    target: TargetHandle,
    protocol: WireProtocol,
    speed_khz: u32,
    jtag_state: JtagChainState,
    full_state: FullTap,
    tap: TapCommon,
    tap_data: TapData,
    dr_bits_shifted: usize,
    dr_capture_indices: Vec<usize>,
    captured: BitVec,
    swd_settings: SwdSettings,
    sequence_history: Vec<bool>,
    consecutive_ones: usize,
    reset_line_connected: bool,
    nreset_high: bool,
}

impl FakeProbe {
    pub fn new(target: TargetHandle, protocol: WireProtocol) -> Self {
        let (ir, ir_len, tap_data) = match target.kind() {
            TargetKind::Arm => (
                ARM_IDCODE_IR,
                ARM_IR_LEN,
                TapData::Arm {
                    last_data: 0,
                    last_ack: 0x2,
                },
            ),
            TargetKind::Riscv => (
                RISCV_IDCODE_IR,
                RISCV_IR_LEN,
                TapData::Riscv {
                    abits: 7,
                    dmi_response: 0,
                    dmi_pending: None,
                    dmistat: 0,
                },
            ),
            TargetKind::Xtensa => (
                XTENSA_IDCODE_IR,
                XTENSA_IR_LEN,
                TapData::Xtensa {
                    nar_address: 0,
                    nar_write: false,
                },
            ),
        };
        Self {
            target,
            protocol,
            speed_khz: 1_000,
            jtag_state: JtagChainState::default(),
            full_state: FullTap::TestLogicReset,
            tap: TapCommon {
                ir,
                ir_shift: 0,
                dr_shift: 0,
                dr_len: 32,
                ir_len,
            },
            tap_data,
            dr_bits_shifted: 0,
            dr_capture_indices: Vec::new(),
            captured: BitVec::new(),
            swd_settings: SwdSettings::default(),
            sequence_history: Vec::new(),
            consecutive_ones: 0,
            reset_line_connected: true,
            nreset_high: true,
        }
    }

    fn idcode_ir(&self) -> u32 {
        match self.tap_data {
            TapData::Arm { .. } => ARM_IDCODE_IR,
            TapData::Riscv { .. } => RISCV_IDCODE_IR,
            TapData::Xtensa { .. } => XTENSA_IDCODE_IR,
        }
    }

    fn capture_dr(&mut self) {
        self.dr_bits_shifted = 0;
        self.dr_capture_indices.clear();
        let ir = self.tap.ir;
        match &self.tap_data {
            TapData::Arm {
                last_data,
                last_ack,
            } => {
                let (length, value) = match ir {
                    ARM_DPACC_IR | ARM_APACC_IR => {
                        (35, (u64::from(*last_data) << 3) | u64::from(*last_ack))
                    }
                    ARM_ABORT_IR => (35, u64::from(*last_ack)),
                    x if x == ARM_IDCODE_IR => (32, u64::from(self.target.jtag_idcode())),
                    _ => (1, 0),
                };
                self.tap.dr_len = length;
                self.tap.dr_shift = value;
            }
            TapData::Riscv {
                abits,
                dmi_response,
                dmistat,
                ..
            } => {
                let (length, value) = match ir {
                    RISCV_IDCODE_IR => (32, u64::from(RISCV_IDCODE)),
                    RISCV_DTMCS_IR => {
                        let dtmcs = 1 | (abits << 4) | (dmistat << 10);
                        (32, u64::from(dtmcs))
                    }
                    RISCV_DMI_IR => ((34 + abits) as usize, *dmi_response),
                    _ => (1, 0),
                };
                self.tap.dr_len = length;
                self.tap.dr_shift = value;
            }
            TapData::Xtensa { nar_address, .. } => {
                let (length, value) = match ir {
                    XTENSA_IDCODE_IR => (32, u64::from(XTENSA_IDCODE)),
                    XTENSA_POWER_CONTROL_IR | XTENSA_POWER_STATUS_IR => {
                        let power_status = self.target.lock().xtensa_mut().power_status;
                        (8, u64::from(power_status))
                    }
                    XTENSA_NAR_NDR_IR => {
                        // The NDR shift register is 32 bits wide. For an 8-bit segment,
                        // FakeProbe replaces the captured TDO bits with NAR status.
                        let nar = *nar_address;
                        let value = self.target.lock().xtensa_mut().nexus_read(nar);
                        (32, u64::from(value))
                    }
                    _ => (1, 0),
                };
                self.tap.dr_len = length;
                self.tap.dr_shift = value;
            }
        }
    }

    fn update_dr(&mut self) {
        let value = self.tap.dr_shift;
        let ir = self.tap.ir;
        let count = self.dr_bits_shifted;
        match &mut self.tap_data {
            TapData::Arm {
                last_data,
                last_ack,
            } => match ir {
                ARM_DPACC_IR | ARM_APACC_IR => {
                    let read = value & 1 != 0;
                    let addr =
                        u8::from(value & (1 << 2) != 0) * 8 + u8::from(value & (1 << 1) != 0) * 4;
                    let data = (value >> 3) as u32;
                    let (read_data, ack) =
                        self.target
                            .lock()
                            .jtag_access(ir == ARM_APACC_IR, addr, read, data);
                    *last_data = read_data;
                    *last_ack = ack;
                }
                ARM_ABORT_IR => {
                    self.target.lock().handle_jtag_abort((value >> 3) as u32);
                    *last_data = 0;
                    *last_ack = 0x2;
                }
                _ => {}
            },
            TapData::Riscv {
                abits,
                dmi_response,
                dmi_pending,
                dmistat,
            } => match ir {
                RISCV_DTMCS_IR => {
                    let word = value as u32;
                    if word & (1 << 16) != 0 {
                        // dmireset clears sticky error status but the outstanding
                        // transaction's completed result must still be returned.
                        *dmistat = 0;
                        if let Some(pending) = dmi_pending.take() {
                            *dmi_response = pending;
                        }
                    }
                    if word & (1 << 17) != 0 {
                        *dmistat = 0;
                        *dmi_pending = None;
                        *dmi_response = 0;
                    }
                }
                RISCV_DMI_IR => {
                    let op = (value & 0x3) as u8;
                    let data = ((value >> 2) & 0xFFFF_FFFF) as u32;
                    let mask = (1u64 << *abits) - 1;
                    let address = (value >> 34) & mask;
                    if *dmistat != 0 {
                        // Sticky DTM status ignores further requests until dmireset.
                        return;
                    }
                    match op {
                        1 => {
                            let mut guard = self.target.lock();
                            let state = guard.riscv_mut();
                            let value = state.read_dm(address);
                            let status = state.injected_dmi_read.take();
                            let response = (address << 34) | (u64::from(value) << 2);
                            if let Some(status) = status {
                                if status == 3 {
                                    *dmi_pending = Some(response);
                                }
                                *dmistat = u32::from(status);
                                *dmi_response = u64::from(status);
                            } else {
                                *dmi_response = response;
                            }
                        }
                        2 => {
                            let mut guard = self.target.lock();
                            let state = guard.riscv_mut();
                            let status = if let Some(status) = state.injected_dmi_write.take() {
                                status
                            } else {
                                state.write_dm(address, data);
                                0
                            };
                            if status != 0 {
                                *dmistat = u32::from(status);
                                *dmi_response = u64::from(status);
                            } else {
                                *dmi_response = address << 34;
                            }
                        }
                        _ => {} // NoOp keeps previous response
                    }
                }
                _ => {}
            },
            TapData::Xtensa {
                nar_address,
                nar_write,
            } => match ir {
                XTENSA_POWER_CONTROL_IR => {
                    self.target
                        .lock()
                        .xtensa_mut()
                        .write_power_control(value as u8);
                }
                XTENSA_POWER_STATUS_IR => {
                    self.target
                        .lock()
                        .xtensa_mut()
                        .clear_power_status(value as u8);
                }
                XTENSA_NAR_NDR_IR => {
                    if count == 8 {
                        // Only 8 bits were shifted through the 32-bit DR
                        // shifter, so the NAR byte sits in bits [31:24].
                        let nar_byte = (value >> 24) as u8;
                        *nar_address = (nar_byte >> 1) & 0x7F;
                        *nar_write = nar_byte & 1 != 0;
                    } else if count >= 32 {
                        let nar = *nar_address;
                        let write = *nar_write;
                        self.target
                            .lock()
                            .xtensa_mut()
                            .nexus_access(nar, write, value as u32);
                    }
                }
                _ => {}
            },
        }
    }

    fn finish_dr_segment(&mut self) {
        if let TapData::Xtensa { .. } = self.tap_data
            && self.tap.ir == XTENSA_NAR_NDR_IR
            && self.dr_bits_shifted == 8
        {
            let status = u32::from(
                self.target
                    .lock()
                    .xtensa_mut()
                    .injected_nar_status
                    .take()
                    .unwrap_or(0),
            );
            for (pos, index) in self.dr_capture_indices.iter().take(8).enumerate() {
                self.captured.set(*index, (status >> pos) & 1 != 0);
            }
        }
    }

    fn shift_jtag(&mut self, tms: bool, tdi: bool, capture: bool) {
        let current = self.full_state;
        if current == FullTap::ShiftIr {
            let tdo = self.tap.ir_shift & 1 != 0;
            self.tap.ir_shift =
                (self.tap.ir_shift >> 1) | (u64::from(tdi) << (self.tap.ir_len - 1));
            if capture {
                self.captured.push(tdo);
            }
        } else if current == FullTap::ShiftDr {
            let tdo = self.tap.dr_shift & 1 != 0;
            self.tap.dr_shift =
                (self.tap.dr_shift >> 1) | (u64::from(tdi) << (self.tap.dr_len - 1));
            if capture {
                self.dr_capture_indices.push(self.captured.len());
                self.captured.push(tdo);
            }
            self.dr_bits_shifted += 1;
        }

        if current == FullTap::UpdateIr {
            self.tap.ir = (self.tap.ir_shift & ((1u64 << self.tap.ir_len) - 1)) as u32;
        }
        if current == FullTap::UpdateDr {
            self.update_dr();
        }

        let next = next_tap_state(current, tms);
        if current == FullTap::ShiftDr && next != FullTap::ShiftDr {
            self.finish_dr_segment();
        }
        if next == FullTap::CaptureIr {
            self.tap.ir_shift = 0x1;
        }
        if next == FullTap::CaptureDr {
            self.capture_dr();
        }
        if next == FullTap::TestLogicReset {
            self.tap.ir = self.idcode_ir();
        }
        self.full_state = next;
    }

    fn swd_output(items: &[IoSequenceItem], index: usize) -> bool {
        match items[index] {
            IoSequenceItem::Output(value) => value,
            IoSequenceItem::Input => false,
        }
    }

    fn is_swd_frame(items: &[IoSequenceItem], start: usize) -> bool {
        const FRAME_BITS: usize = 46;
        if start + FRAME_BITS > items.len() {
            return false;
        }
        for offset in 0..8 {
            if !matches!(items[start + offset], IoSequenceItem::Output(_)) {
                return false;
            }
        }
        if !matches!(items[start + 8], IoSequenceItem::Input) {
            return false;
        }
        let a = Self::swd_output(items, start);
        let ap = Self::swd_output(items, start + 1);
        let read = Self::swd_output(items, start + 2);
        let a2 = Self::swd_output(items, start + 3);
        let a3 = Self::swd_output(items, start + 4);
        let parity = Self::swd_output(items, start + 5);
        let stop = Self::swd_output(items, start + 6);
        let park = Self::swd_output(items, start + 7);
        a && !stop && park && parity == (ap ^ read ^ a2 ^ a3)
    }

    fn sequence_bit(&mut self, bit: bool) {
        if bit {
            self.consecutive_ones += 1;
            if self.consecutive_ones >= 50 {
                self.target.lock().swd_line_reset();
            }
        } else {
            self.consecutive_ones = 0;
        }
        self.sequence_history.push(bit);
        if self.sequence_history.len() > 64 {
            let excess = self.sequence_history.len() - 64;
            self.sequence_history.drain(..excess);
        }
    }
}

impl DebugProbe for FakeProbe {
    fn get_name(&self) -> &str {
        "virtual-targets bitbang fake"
    }

    fn speed_khz(&self) -> u32 {
        self.speed_khz
    }

    fn set_speed(&mut self, speed_khz: u32) -> Result<u32, DebugProbeError> {
        self.speed_khz = speed_khz;
        Ok(speed_khz)
    }

    fn attach(&mut self) -> Result<(), DebugProbeError> {
        if self.protocol == WireProtocol::Jtag {
            let mut chain = JtagChain::new(self);
            chain.scan_chain()?;
        }
        Ok(())
    }

    fn detach(&mut self) -> Result<(), probe_rs::Error> {
        Ok(())
    }

    fn target_reset(&mut self) -> Result<(), DebugProbeError> {
        self.target.lock().system_reset();
        Ok(())
    }

    fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
        if self.reset_line_connected {
            self.nreset_high = false;
        }
        Ok(())
    }

    fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
        if self.reset_line_connected && !self.nreset_high {
            self.nreset_high = true;
            self.target.lock().system_reset();
        }
        Ok(())
    }

    fn set_reset_line_connected(&mut self, connected: bool) {
        self.reset_line_connected = connected;
    }

    fn select_protocol(&mut self, protocol: WireProtocol) -> Result<(), DebugProbeError> {
        match protocol {
            WireProtocol::Swd if self.target.kind() == TargetKind::Arm => {
                self.protocol = protocol;
                Ok(())
            }
            WireProtocol::Jtag => {
                self.protocol = protocol;
                Ok(())
            }
            _ => Err(DebugProbeError::UnsupportedProtocol(protocol)),
        }
    }

    fn active_protocol(&self) -> Option<WireProtocol> {
        Some(self.protocol)
    }

    fn has_arm_interface(&self) -> bool {
        self.target.kind() == TargetKind::Arm
    }

    fn has_riscv_interface(&self) -> bool {
        self.target.kind() == TargetKind::Riscv
    }

    fn try_get_riscv_interface_builder<'probe>(
        &'probe mut self,
    ) -> Result<Box<dyn RiscvInterfaceBuilder<'probe> + 'probe>, RiscvError> {
        Ok(Box::new(JtagDtmBuilder::new(self)))
    }

    fn has_xtensa_interface(&self) -> bool {
        self.target.kind() == TargetKind::Xtensa
    }

    fn try_get_xtensa_interface<'probe>(
        &'probe mut self,
        state: &'probe mut XtensaDebugInterfaceState,
    ) -> Result<XtensaCommunicationInterface<'probe>, XtensaError> {
        Ok(XtensaCommunicationInterface::new(self, state))
    }

    fn try_as_jtag_chain(&mut self) -> Option<JtagChain<'_>> {
        if self.protocol == WireProtocol::Jtag {
            Some(JtagChain::new(self))
        } else {
            None
        }
    }

    fn try_get_arm_debug_interface<'probe>(
        self: Box<Self>,
        sequence: std::sync::Arc<dyn ArmDebugSequence>,
    ) -> Result<Box<dyn ArmDebugInterface + 'probe>, (Box<dyn DebugProbe>, ArmError)> {
        let settings = BitbangSwd::swd_settings(self.as_ref()).clone();
        if self.protocol == WireProtocol::Swd {
            Ok(ArmCommunicationInterface::create_swd(
                self, settings, sequence, true,
            ))
        } else {
            Ok(ArmCommunicationInterface::create_jtag(
                self, settings, sequence, true,
            ))
        }
    }

    fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe> {
        self
    }

    fn try_as_swd_probe(self: Box<Self>) -> Result<Box<dyn SwdProbe>, Box<dyn DebugProbe>> {
        if self.protocol == WireProtocol::Swd {
            Ok(self)
        } else {
            Err(self)
        }
    }

    fn try_as_swd_probe_mut(&mut self) -> Option<&mut dyn SwdProbe> {
        Some(self)
    }

    fn try_as_jtag_chain_access_mut(&mut self) -> Option<&mut dyn JtagChainAccess> {
        (self.protocol == WireProtocol::Jtag).then_some(self as &mut dyn JtagChainAccess)
    }
}

impl BitbangSwd for FakeProbe {
    fn swd_io<S>(&mut self, swdio: S) -> Result<Vec<bool>, DebugProbeError>
    where
        S: IntoIterator<Item = IoSequenceItem>,
    {
        let items: Vec<IoSequenceItem> = swdio.into_iter().collect();
        if self.protocol == WireProtocol::Jtag {
            for item in &items {
                if let IoSequenceItem::Output(tms) = item {
                    self.shift_jtag(*tms, false, false);
                }
            }
            return Ok(vec![false; items.len()]);
        }
        let mut response = vec![false; items.len()];
        let mut cursor = 0;
        while cursor < items.len() {
            if Self::is_swd_frame(&items, cursor) {
                let ap = Self::swd_output(&items, cursor + 1);
                let read = Self::swd_output(&items, cursor + 2);
                let a2 = Self::swd_output(&items, cursor + 3);
                let a3 = Self::swd_output(&items, cursor + 4);
                let addr = u8::from(a2) * 4 + u8::from(a3) * 8;
                let mut data = 0u32;
                if !read {
                    for bit in 0..32 {
                        if Self::swd_output(&items, cursor + 13 + bit) {
                            data |= 1u32 << bit;
                        }
                    }
                }
                let (ack, read_data) = self.target.lock().swd_access(ap, addr, read, data);
                response[cursor + 8] = ack & 1 != 0;
                response[cursor + 9] = ack & 2 != 0;
                response[cursor + 10] = ack & 4 != 0;
                if read {
                    for bit in 0..32 {
                        response[cursor + 11 + bit] = read_data & (1u32 << bit) != 0;
                    }
                    response[cursor + 43] = read_data.count_ones() % 2 == 1;
                }
                cursor += 46;
                continue;
            }

            match items[cursor] {
                IoSequenceItem::Output(level) => self.sequence_bit(level),
                IoSequenceItem::Input => {}
            }
            cursor += 1;
        }
        Ok(response)
    }

    fn swd_settings(&self) -> &SwdSettings {
        &self.swd_settings
    }

    fn swj_pins_op(
        &mut self,
        out: Pins,
        select: Pins,
        _wait: Duration,
    ) -> Result<(), DebugProbeError> {
        if select.nreset() && self.reset_line_connected {
            let high = out.nreset();
            if high && !self.nreset_high {
                self.target.lock().system_reset();
            }
            self.nreset_high = high;
        }
        Ok(())
    }
}

impl BitbangJtag for FakeProbe {
    fn tap_state(&mut self) -> &mut TapState {
        &mut self.jtag_state.tap_state
    }

    fn shift(&mut self, tms: bool, tdi: bool, capture: bool) -> Result<(), DebugProbeError> {
        self.shift_jtag(tms, tdi, capture);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), DebugProbeError> {
        Ok(())
    }

    fn captured(&mut self) -> Result<BitVec, DebugProbeError> {
        Ok(std::mem::take(&mut self.captured))
    }
}

impl JtagChainAccess for FakeProbe {
    fn chain_state(&mut self) -> &mut JtagChainState {
        &mut self.jtag_state
    }

    fn chain_state_ref(&self) -> &JtagChainState {
        &self.jtag_state
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FullTap {
    TestLogicReset,
    RunTestIdle,
    SelectDrScan,
    CaptureDr,
    ShiftDr,
    Exit1Dr,
    PauseDr,
    Exit2Dr,
    UpdateDr,
    SelectIrScan,
    CaptureIr,
    ShiftIr,
    Exit1Ir,
    PauseIr,
    Exit2Ir,
    UpdateIr,
}

fn next_tap_state(state: FullTap, tms: bool) -> FullTap {
    use FullTap as S;
    match (state, tms) {
        (S::TestLogicReset, false) | (S::TestLogicReset, true) => {
            if tms {
                S::TestLogicReset
            } else {
                S::RunTestIdle
            }
        }
        (S::RunTestIdle, false) => S::RunTestIdle,
        (S::RunTestIdle, true) => S::SelectDrScan,
        (S::SelectDrScan, false) => S::CaptureDr,
        (S::SelectDrScan, true) => S::SelectIrScan,
        (S::CaptureDr, false) => S::ShiftDr,
        (S::CaptureDr, true) => S::Exit1Dr,
        (S::ShiftDr, false) => S::ShiftDr,
        (S::ShiftDr, true) => S::Exit1Dr,
        (S::Exit1Dr, false) => S::PauseDr,
        (S::Exit1Dr, true) => S::UpdateDr,
        (S::PauseDr, false) => S::PauseDr,
        (S::PauseDr, true) => S::Exit2Dr,
        (S::Exit2Dr, false) => S::ShiftDr,
        (S::Exit2Dr, true) => S::UpdateDr,
        (S::UpdateDr, false) => S::RunTestIdle,
        (S::UpdateDr, true) => S::SelectDrScan,
        (S::SelectIrScan, false) => S::CaptureIr,
        (S::SelectIrScan, true) => S::TestLogicReset,
        (S::CaptureIr, false) => S::ShiftIr,
        (S::CaptureIr, true) => S::Exit1Ir,
        (S::ShiftIr, false) => S::ShiftIr,
        (S::ShiftIr, true) => S::Exit1Ir,
        (S::Exit1Ir, false) => S::PauseIr,
        (S::Exit1Ir, true) => S::UpdateIr,
        (S::PauseIr, false) => S::PauseIr,
        (S::PauseIr, true) => S::Exit2Ir,
        (S::Exit2Ir, false) => S::ShiftIr,
        (S::Exit2Ir, true) => S::UpdateIr,
        (S::UpdateIr, false) => S::RunTestIdle,
        (S::UpdateIr, true) => S::SelectDrScan,
    }
}
