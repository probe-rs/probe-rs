//! Sequences for the ESP32C5.

use std::{sync::Arc, time::Duration};

use crate::sequences::esp::{EspBreakpointHandler, detect_flash_size};
use probe_rs::{
    Error, MemoryInterface, Session,
    architecture::riscv::{
        Dmcontrol, Riscv32,
        communication_interface::{RiscvCommunicationInterface, Sbaddress0, Sbcs, Sbdata0},
        sequences::RiscvDebugSequence,
    },
    config::MemoryRegion,
    flashing::FlashError,
    semihosting::{SemihostingCommand, UnknownCommandDetails},
};

/// The debug sequence implementation for the ESP32C5.
#[derive(Debug)]
pub struct ESP32C5 {}

impl ESP32C5 {
    /// Creates a new debug sequence handle for the ESP32C5.
    pub fn create() -> Arc<dyn RiscvDebugSequence> {
        Arc::new(Self {})
    }

    fn disable_wdts(&self, interface: &mut RiscvCommunicationInterface) -> Result<(), Error> {
        tracing::info!("Disabling ESP32-C5 watchdogs...");
        // disable LP_WDT_SWD
        interface.write_word_32(0x600B1C20, 0x50D83AA1)?; // write protection off
        let current = interface.read_word_32(0x600B_1C1C)?;
        // set LP_WDT_SWD_DISABLE and LP_WDT_SWD_AUTO_FEED_EN
        interface.write_word_32(0x600B_1C1C, current | (1 << 30) | (1 << 18))?;
        interface.write_word_32(0x600B1C20, 0x0)?; // write protection on

        // tg0 wdg
        interface.write_word_32(0x6000_8064, 0x50D83AA1)?; // write protection off
        interface.write_word_32(0x6000_8048, 0x0)?;
        interface.write_word_32(0x6000_8064, 0x0)?; // write protection on

        // tg1 wdg
        interface.write_word_32(0x6000_9064, 0x50D83AA1)?; // write protection off
        interface.write_word_32(0x6000_9048, 0x0)?;
        interface.write_word_32(0x6000_9064, 0x0)?; // write protection on

        // rtc wdg
        interface.write_word_32(0x600B_1C18, 0x50D83AA1)?; // write protection off
        interface.write_word_32(0x600B_1C00, 0x0)?;
        interface.write_word_32(0x600B_1C18, 0x0)?; // write protection on

        Ok(())
    }
}

impl RiscvDebugSequence for ESP32C5 {
    fn on_connect(&self, interface: &mut RiscvCommunicationInterface) -> Result<(), Error> {
        self.disable_wdts(interface)?;

        Ok(())
    }

    fn on_halt(&self, interface: &mut RiscvCommunicationInterface) -> Result<(), Error> {
        self.disable_wdts(interface)
    }

    fn reset_system_and_halt(
        &self,
        interface: &mut RiscvCommunicationInterface,
        timeout: Duration,
    ) -> Result<(), Error> {
        interface.halt(timeout)?;

        // System reset. `0x447000` selects a 32-bit system-bus access and clears the sticky
        // `sbbusyerror` and `sberror`, which block the write. The bus silently drops a write
        // while `sbreadondata` is set.
        interface.write_dm_register(Sbcs(0x447000))?;
        interface.write_dm_register(Sbaddress0(0x600b1034))?;
        interface.write_dm_register(Sbdata0(0x80000000_u32))?;

        // The reset aborts the write. A DMI write right after it times out. A read
        // recovers the transport, so the sequence ignores the returned value.
        std::thread::sleep(Duration::from_millis(10));
        let _ = interface.read_dm_register::<Sbcs>();

        // clear dmactive to clear sbbusy otherwise debug module gets stuck
        interface.write_dm_register(Dmcontrol(0))?;

        let mut dmcontrol = Dmcontrol(0);
        dmcontrol.set_dmactive(true);
        dmcontrol.set_resumereq(true);
        interface.write_dm_register(dmcontrol)?;

        std::thread::sleep(Duration::from_millis(10));

        let mut dmcontrol = Dmcontrol(0);
        dmcontrol.set_dmactive(true);
        dmcontrol.set_ackhavereset(true);
        interface.write_dm_register(dmcontrol)?;

        interface.enter_debug_mode()?;
        self.on_connect(interface)?;

        // The ROM code fails to boot if UART0 SCLK is not enabled. The system reset does
        // not restore it.
        const PCR_UART0_SCLK_CONF: u64 = 0x6009_6004;
        const UART0_SCLK_EN: u32 = 1 << 22;
        let reg = interface.read_word_32(PCR_UART0_SCLK_CONF)?;
        interface.write_word_32(PCR_UART0_SCLK_CONF, reg | UART0_SCLK_EN)?;

        interface.reset_hart_and_halt(timeout)?;

        Ok(())
    }

    fn on_unknown_semihosting_command(
        &self,
        interface: &mut Riscv32,
        details: UnknownCommandDetails,
    ) -> Result<Option<SemihostingCommand>, Error> {
        EspBreakpointHandler::handle_riscv_idf_semihosting(interface, details)
    }

    fn detect_memory_map(
        &self,
        session: &mut Session,
        memory_map: &mut Vec<MemoryRegion>,
    ) -> Result<(), FlashError> {
        detect_flash_size(session, memory_map)
    }
}
