//! BL70x debug sequence.

use std::{sync::Arc, time::Duration};

use crate::{Error, MemoryInterface};

use crate::architecture::riscv::{
    Dmcontrol, communication_interface::RiscvCommunicationInterface, sequences::RiscvDebugSequence,
};

/// Start of the boot ROM, where reset begins execution.
const ROM_ENTRY: u64 = 0x2100_0000;
/// TCM word borrowed for the parking loop.
const PARK: u64 = 0x2201_fff0;
/// HBN retention registers read by the ROM: a wake-up request and its address.
const HBN_RSV0: u64 = 0x4000_f100;
const HBN_RSV1: u64 = 0x4000_f104;
const HBN_WAKE_REQUEST: u32 = 0x4e42_4845;
const HBN_WAKE_DONE: u32 = 0x4e42_4857;

#[derive(Debug)]
pub(super) struct Bl70x;

impl Bl70x {
    pub(super) fn create() -> Arc<dyn RiscvDebugSequence> {
        Arc::new(Self)
    }
}

impl RiscvDebugSequence for Bl70x {
    /// Neither `hartreset` nor `ndmreset` resets the hart, and a system reset also
    /// resets the debug module. Instead, as OpenOCD's `bl702.cfg` does, request an HBN
    /// wake-up into a parking loop, perform the SDK's `GLB_SW_System_Reset`, halt in the
    /// loop and point the PC at the ROM entry. Before the boot ROM jumps out, it locks
    /// its own region in Bouffalo's TZC block (`tzc_rom_ctrl`, 0x4000_5040), so the ROM
    /// reads back as 0xdeadbeef and cannot be executed. `ndmreset` returns the TZC to its
    /// reset state without touching the halted hart; resuming then boots from flash.
    fn reset_system_and_halt(
        &self,
        interface: &mut RiscvCommunicationInterface,
        timeout: Duration,
    ) -> Result<(), Error> {
        interface.halt(timeout)?;
        let saved = interface.read_word_32(PARK)?;
        let result = (|| {
            interface.write_word_32(PARK, 0x0000_006f)?; // jal zero, 0
            interface.write_word_32(HBN_RSV1, PARK as u32)?;
            interface.write_word_32(HBN_RSV0, HBN_WAKE_REQUEST)?;

            // GLB_SW_System_Reset: select RC32M before latching undivided HCLK/BCLK.
            let root = interface.read_word_32(0x4000_f030)?;
            interface.write_word_32(0x4000_f030, root & !3)?;
            let clocks = interface.read_word_32(0x4000_0000)?;
            interface.write_word_32(0x4000_0000, clocks & 0xff00_00ff)?;
            interface.write_word_32(0x4000_0ffc, 1)?;
            interface.write_word_32(0x4000_0ffc, 0)?;
            let resets = interface.read_word_32(0x4000_0018)? & !7;
            interface.write_word_32(0x4000_0018, resets)?;
            // Reset can interrupt the program-buffer store's completion handshake.
            let reset_result = interface.write_word_32(0x4000_0018, resets | 6);
            std::thread::sleep(Duration::from_millis(2));
            interface.enter_debug_mode()?;
            interface.halt(timeout)?;
            let pc = interface.read_csr_progbuf(0x7b1)?;
            let wakeup = interface.read_word_32(HBN_RSV0)?;
            if pc != PARK || wakeup != HBN_WAKE_DONE {
                return Err(Error::Other(format!(
                    "BL70x system reset did not reach the ROM parking loop: PC={pc:#x}, wakeup={wakeup:#x}, reset={reset_result:?}"
                )));
            }
            interface.write_word_32(PARK, saved)?;
            interface.write_word_32(HBN_RSV0, 0)?;
            interface.write_word_32(HBN_RSV1, 0)?;
            let dcsr = interface.read_csr_progbuf(0x7b0)?;
            interface.write_csr(0x7b0, dcsr | (1 << 15))?;
            let mstatus = interface.read_csr_progbuf(0x300)?;
            interface.write_csr(0x300, mstatus & !8)?;
            interface.write_csr(0x7b1, ROM_ENTRY)?;

            let mut dmcontrol = Dmcontrol(0);
            dmcontrol.set_dmactive(true);
            dmcontrol.set_ndmreset(true);
            interface.write_dm_register(dmcontrol)?;
            dmcontrol.set_ndmreset(false);
            interface.write_dm_register(dmcontrol)?;
            Ok(())
        })();
        if result.is_err() && interface.halt(timeout).is_ok() {
            // Do not leave a stale ROM wake-up request after a failed reset.
            let _ = interface.write_word_32(PARK, saved);
            let _ = interface.write_word_32(HBN_RSV0, 0);
            let _ = interface.write_word_32(HBN_RSV1, 0);
        }
        result
    }
}
