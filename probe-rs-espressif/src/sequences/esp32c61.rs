//! Sequences for the ESP32C61.

use std::{sync::Arc, time::Duration};

use crate::sequences::esp::{EspBreakpointHandler, detect_flash_size};
use probe_rs::{
    Error, MemoryInterface, Session,
    architecture::riscv::{
        Dmcontrol, Riscv32, communication_interface::RiscvCommunicationInterface,
        sequences::RiscvDebugSequence,
    },
    config::MemoryRegion,
    flashing::FlashError,
    semihosting::{SemihostingCommand, UnknownCommandDetails},
};

/// The debug sequence implementation for the ESP32C61.
#[derive(Debug)]
pub struct ESP32C61 {}

impl ESP32C61 {
    /// Creates a new debug sequence handle for the ESP32C61.
    pub fn create() -> Arc<dyn RiscvDebugSequence> {
        Arc::new(Self {})
    }

    fn disable_wdts(&self, interface: &mut RiscvCommunicationInterface) -> Result<(), Error> {
        tracing::info!("Disabling ESP32-C61 watchdogs...");

        // tg0 wdg
        interface.write_word_32(0x6000_8064, 0x50D83AA1)?; // write protection off
        interface.write_word_32(0x6000_8048, 0x0)?;
        interface.write_word_32(0x6000_807C, 0x4)?;

        // tg1 wdg
        interface.write_word_32(0x6000_9064, 0x50D83AA1)?; // write protection off
        interface.write_word_32(0x6000_9048, 0x0)?;
        interface.write_word_32(0x6000_907C, 0x4)?;

        // disable super wdt
        interface.write_word_32(0x600B_1C20, 0x50D83AA1)?; // write protection off
        let current = interface.read_word_32(0x600B_1C1C)?;
        // set LP_WDT_SWD_DISABLE and LP_WDT_SWD_AUTO_FEED_EN
        interface.write_word_32(0x600B_1C1C, current | (1 << 30) | (1 << 18))?;

        // rtc wdg
        interface.write_word_32(0x600B_1C18, 0x50D83AA1)?; // write protection off
        interface.write_word_32(0x600B_1C00, 0x0)?;

        // clear rtc + super wdt interrupt status bits
        interface.write_word_32(0x600B_1C30, 0xC0000000)?;

        Ok(())
    }
}

impl RiscvDebugSequence for ESP32C61 {
    fn on_connect(&self, interface: &mut RiscvCommunicationInterface) -> Result<(), Error> {
        self.disable_wdts(interface)?;

        Ok(())
    }

    fn reset_system_and_halt(
        &self,
        interface: &mut RiscvCommunicationInterface,
        timeout: Duration,
    ) -> Result<(), Error> {
        const LP_AON_SYS_CFG: u64 = 0x600B_1034;
        const LP_AON_CPUCORE0_CFG: u64 = 0x600B_1038;
        const LP_AON_USB: u64 = 0x600B_1044;
        const LP_AON_HPSYS_SW_RESET: u32 = 1 << 31;
        const LP_AON_CPU_STALL_MASK: u32 = 0xFF;
        const LP_AON_CPU_STALL: u32 = 0x86;
        const LP_AON_USB_RESET_DISABLE: u32 = 1 << 31;

        interface.halt(timeout)?;

        // Keep USB-Serial-JTAG, and with it the debug link, alive across the HP system reset.
        let usb = interface.read_word_32(LP_AON_USB)?;
        interface.write_word_32(LP_AON_USB, usb | LP_AON_USB_RESET_DISABLE)?;

        // Keep the core stalled when the system reset ends, so the ROM does not run.
        let cpu_cfg = interface.read_word_32(LP_AON_CPUCORE0_CFG)? & !LP_AON_CPU_STALL_MASK;
        interface.write_word_32(LP_AON_CPUCORE0_CFG, cpu_cfg | LP_AON_CPU_STALL)?;

        // The reset aborts the write, so the write reports an error.
        let _ = interface.write_word_32(LP_AON_SYS_CFG, LP_AON_HPSYS_SW_RESET);

        std::thread::sleep(Duration::from_millis(10));

        // The debug module does not answer until it is reactivated after the reset.
        interface.write_dm_register(Dmcontrol(0))?;
        let mut dmcontrol = Dmcontrol(0);
        dmcontrol.set_dmactive(true);
        dmcontrol.set_ackhavereset(true);
        interface.write_dm_register(dmcontrol)?;
        interface.enter_debug_mode()?;

        // Request a halt, then release the stall, so the core halts on its first instruction.
        let mut dmcontrol = Dmcontrol(0);
        dmcontrol.set_dmactive(true);
        dmcontrol.set_haltreq(true);
        interface.write_dm_register(dmcontrol)?;
        interface.write_word_32(LP_AON_CPUCORE0_CFG, cpu_cfg)?;
        interface.halt(timeout)?;

        self.on_connect(interface)?;

        interface.write_word_32(LP_AON_USB, usb)?;

        // The ROM code fails to boot if UART0 SCLK is not enabled
        const PCR_BASE: u64 = 0x6009_6000;
        const UART0_SCLK_CONF_OFFSET: u64 = 0x04;
        let reg = interface.read_word_32(PCR_BASE + UART0_SCLK_CONF_OFFSET)?;
        interface.write_word_32(PCR_BASE + UART0_SCLK_CONF_OFFSET, reg | (1u32 << 22))?;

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
