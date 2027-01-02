//! Sequences for the ESP32H21.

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

const WDT_WKEY: u32 = 0x50D8_3AA1;

const TIMG0_WDTCONFIG0: u64 = 0x6000_9048;
const TIMG0_WDTWPROTECT: u64 = 0x6000_9064;
const TIMG1_WDTCONFIG0: u64 = 0x6000_A048;
const TIMG1_WDTWPROTECT: u64 = 0x6000_A064;

const LP_WDT_CONFIG0: u64 = 0x600B_1C00;
const LP_WDT_WPROTECT: u64 = 0x600B_1C1C;
const LP_WDT_SWD_CONFIG: u64 = 0x600B_1C20;
const LP_WDT_SWD_WPROTECT: u64 = 0x600B_1C24;
const LP_WDT_SWD_AUTO_FEED_EN: u32 = 1 << 18;
const LP_WDT_SWD_DISABLE: u32 = 1 << 30;

const LP_AON_SYS_CFG: u32 = 0x600B_1034;
const LP_AON_HPSYS_SW_RESET: u32 = 1 << 31;

const DCSR: u16 = 0x7b0;
const DCSR_EBREAKM: u64 = 1 << 15;
const DCSR_EBREAKS: u64 = 1 << 13;
const DCSR_EBREAKU: u64 = 1 << 12;

const PCR_UART0_SCLK_CONF: u64 = 0x6009_6004;
const PCR_UART0_SCLK_EN: u32 = 1 << 22;
const PCR_SPI2_CONF: u64 = 0x6009_60BC;
const PCR_SPI2_CLK_EN: u32 = 1 << 0;
const PCR_SPI2_CLKM_CONF: u64 = 0x6009_60C0;
const PCR_SPI2_CLKM_EN: u32 = 1 << 22;
const PCR_SEC_CONF: u64 = 0x6009_613C;
// 0 selects XTAL.
const PCR_SEC_CLK_SEL: u32 = 0b11;
const PCR_SYSCLK_CONF: u64 = 0x6009_610C;
// 0 selects XTAL.
const PCR_SOC_CLK_SEL: u32 = 0b11 << 16;
const PCR_CPU_FREQ_CONF: u64 = 0x6009_6114;
const PCR_CPU_DIV_NUM: u32 = 0xFF;
const PCR_AHB_FREQ_CONF: u64 = 0x6009_6118;
const PCR_AHB_DIV_NUM: u32 = 0xFF;
const PCR_BUS_CLK_UPDATE: u64 = 0x6009_6148;
const PCR_BUS_CLOCK_UPDATE: u32 = 1 << 0;

/// The debug sequence implementation for the ESP32H21.
#[derive(Debug)]
pub struct ESP32H21 {}

impl ESP32H21 {
    /// Creates a new debug sequence handle for the ESP32H21.
    pub fn create() -> Arc<dyn RiscvDebugSequence> {
        Arc::new(Self {})
    }

    fn disable_wdts(&self, interface: &mut RiscvCommunicationInterface) -> Result<(), Error> {
        tracing::info!("Disabling ESP32-H21 watchdogs...");

        // Super WDT
        interface.write_word_32(LP_WDT_SWD_WPROTECT, WDT_WKEY)?;
        let current = interface.read_word_32(LP_WDT_SWD_CONFIG)?;
        interface.write_word_32(
            LP_WDT_SWD_CONFIG,
            current | LP_WDT_SWD_DISABLE | LP_WDT_SWD_AUTO_FEED_EN,
        )?;
        interface.write_word_32(LP_WDT_SWD_WPROTECT, 0x0)?;

        // TG0 WDT
        interface.write_word_32(TIMG0_WDTWPROTECT, WDT_WKEY)?;
        interface.write_word_32(TIMG0_WDTCONFIG0, 0x0)?;
        interface.write_word_32(TIMG0_WDTWPROTECT, 0x0)?;

        // TG1 WDT
        interface.write_word_32(TIMG1_WDTWPROTECT, WDT_WKEY)?;
        interface.write_word_32(TIMG1_WDTCONFIG0, 0x0)?;
        interface.write_word_32(TIMG1_WDTWPROTECT, 0x0)?;

        // RTC WDT
        interface.write_word_32(LP_WDT_WPROTECT, WDT_WKEY)?;
        interface.write_word_32(LP_WDT_CONFIG0, 0x0)?;
        interface.write_word_32(LP_WDT_WPROTECT, 0x0)?;

        Ok(())
    }
}

impl RiscvDebugSequence for ESP32H21 {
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

        // Halt the core when the system reset ends, so the ROM does not run before the clock
        // fixes below.
        let mut dmcontrol = Dmcontrol(0);
        dmcontrol.set_dmactive(true);
        dmcontrol.set_resethaltreq(true);
        interface.write_dm_register(dmcontrol)?;

        // System reset. `0x447000` selects a 32-bit system-bus access and clears the sticky
        // `sbbusyerror` and `sberror`, which block the write. The bus silently drops a write
        // while `sbreadondata` is set. The write also clears `LP_AON_FORCE_DOWNLOAD_BOOT`.
        interface.write_dm_register(Sbcs(0x447000))?;
        interface.write_dm_register(Sbaddress0(LP_AON_SYS_CFG))?;
        interface.write_dm_register(Sbdata0(LP_AON_HPSYS_SW_RESET))?;

        std::thread::sleep(Duration::from_millis(10));

        let mut dmcontrol = Dmcontrol(0);
        dmcontrol.set_dmactive(true);
        dmcontrol.set_ackhavereset(true);
        interface.write_dm_register(dmcontrol)?;

        interface.enter_debug_mode()?;

        // A later reset by the firmware must not halt the core.
        let mut dmcontrol = Dmcontrol(0);
        dmcontrol.set_dmactive(true);
        dmcontrol.set_clrresethaltreq(true);
        interface.write_dm_register(dmcontrol)?;

        self.on_connect(interface)?;

        // The system reset keeps the PCR clock configuration of the firmware. Restore what
        // ESP-IDF restores before its CPU reset:
        // - the ROM fails to boot without UART0 SCLK,
        // - the SHA accelerator hangs the bootloader if the crypto clock is not XTAL,
        // - a ROM bug breaks the USB-Serial-JTAG without the SPI2 clocks,
        // - the bootloader powers down the BBPLL if the CPU clock still selects it. The BBPLL also
        //   clocks the USB-Serial-JTAG, which then stops responding if the probe is using it.
        let reg = interface.read_word_32(PCR_UART0_SCLK_CONF)?;
        interface.write_word_32(PCR_UART0_SCLK_CONF, reg | PCR_UART0_SCLK_EN)?;
        let reg = interface.read_word_32(PCR_SEC_CONF)?;
        interface.write_word_32(PCR_SEC_CONF, reg & !PCR_SEC_CLK_SEL)?;
        let reg = interface.read_word_32(PCR_SPI2_CONF)?;
        interface.write_word_32(PCR_SPI2_CONF, reg | PCR_SPI2_CLK_EN)?;
        let reg = interface.read_word_32(PCR_SPI2_CLKM_CONF)?;
        interface.write_word_32(PCR_SPI2_CLKM_CONF, reg | PCR_SPI2_CLKM_EN)?;
        let reg = interface.read_word_32(PCR_SYSCLK_CONF)?;
        interface.write_word_32(PCR_SYSCLK_CONF, reg & !PCR_SOC_CLK_SEL)?;
        let reg = interface.read_word_32(PCR_CPU_FREQ_CONF)?;
        interface.write_word_32(PCR_CPU_FREQ_CONF, reg & !PCR_CPU_DIV_NUM)?;
        let reg = interface.read_word_32(PCR_AHB_FREQ_CONF)?;
        interface.write_word_32(PCR_AHB_FREQ_CONF, reg & !PCR_AHB_DIV_NUM)?;
        interface.write_word_32(PCR_BUS_CLK_UPDATE, PCR_BUS_CLOCK_UPDATE)?;

        // The system reset clears `dcsr`. Halt on `ebreak` again for breakpoints and semihosting.
        let dcsr = interface.read_csr_progbuf(DCSR)?;
        interface.write_csr(DCSR, dcsr | DCSR_EBREAKM | DCSR_EBREAKS | DCSR_EBREAKU)?;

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
