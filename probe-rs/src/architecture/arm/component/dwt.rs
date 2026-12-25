//! Interface with the DWT (data watchpoint and trace) unit.
//!
//! This unit can monitor specific memory locations for write / read
//! access, this could be handy to debug a system :).
//!
//! See ARMv7-M architecture reference manual C1.8 for some additional
//! info about this stuff.

use super::super::memory::romtable::CoresightComponent;
use super::DebugComponentInterface;
use crate::architecture::arm::{ArmDebugInterface, ArmError};
use crate::{Error, memory_mapped_bitfield_register};

/// Access type watched by a DWT data watchpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchpointAccess {
    /// Trigger on reads.
    Read,
    /// Trigger on writes.
    Write,
    /// Trigger on reads and writes.
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DwtArchitecture {
    Armv7M,
    Armv8M,
}

impl WatchpointAccess {
    fn armv7_m_function_code(self) -> u32 {
        match self {
            WatchpointAccess::Read => 0b0101,
            WatchpointAccess::Write => 0b0110,
            WatchpointAccess::ReadWrite => 0b0111,
        }
    }

    fn armv8_m_match_code(self) -> u32 {
        match self {
            WatchpointAccess::Read => 0b0110,
            WatchpointAccess::Write => 0b0101,
            WatchpointAccess::ReadWrite => 0b0100,
        }
    }
}

fn dwt_architecture(function: u32) -> DwtArchitecture {
    // On Armv8-M, DWT_FUNCTION.ID[4:0] occupies bits[31:27] and is nonzero.
    // On Armv7-M those bits are reserved and read as zero. See DDI 0553B D1.2.64
    // and DDI 0403E.e C1.8.1.
    if (function >> 27) != 0 {
        DwtArchitecture::Armv8M
    } else {
        DwtArchitecture::Armv7M
    }
}

/// A struct representing a DWT unit on target.
pub struct Dwt<'a> {
    component: &'a CoresightComponent,
    interface: &'a mut dyn ArmDebugInterface,
}

impl<'a> Dwt<'a> {
    /// Creates a new DWT component representation.
    pub fn new(
        interface: &'a mut dyn ArmDebugInterface,
        component: &'a CoresightComponent,
    ) -> Self {
        Dwt {
            interface,
            component,
        }
    }

    /// Logs some info about the DWT component.
    pub fn info(&mut self) -> Result<(), Error> {
        let ctrl = Ctrl::load(self.component, self.interface)?;

        tracing::info!("DWT info:");
        tracing::info!("  number of comparators available: {}", ctrl.numcomp());
        tracing::info!("  trace sampling support: {}", !ctrl.notrcpkt());
        tracing::info!("  compare match support: {}", !ctrl.noexttrig());
        tracing::info!("  cyccnt support: {}", !ctrl.nocyccnt());
        tracing::info!("  performance counter support: {}", !ctrl.noprfcnt());

        Ok(())
    }

    /// Enables the DWT component.
    pub fn enable(&mut self) -> Result<(), ArmError> {
        let mut ctrl = Ctrl::load(self.component, self.interface)?;
        ctrl.set_synctap(0x01);
        ctrl.set_cyccntena(true);
        ctrl.store(self.component, self.interface)
    }

    /// Enables data tracing on a specific address in memory on a specific DWT unit.
    pub fn enable_data_trace(&mut self, unit: usize, address: u32) -> Result<(), ArmError> {
        let mut comp = Comp::load_unit(self.component, self.interface, unit)?;
        comp.set_comp(address);
        comp.store_unit(self.component, self.interface, unit)?;

        let mut mask = Mask::load_unit(self.component, self.interface, unit)?;
        mask.set_mask(0x0);
        mask.store_unit(self.component, self.interface, unit)?;

        let mut function = Function::load_unit(self.component, self.interface, unit)?;
        match dwt_architecture(function.0) {
            DwtArchitecture::Armv7M => {
                // This is an address comparison function. ARMv7-M C1.8.1 requires
                // DATAVADDR1, DATAVADDR0 and DATAVSIZE to be zero (SBZ) for address
                // comparisons; non-zero values are UNPREDICTABLE.
                function.set_datavaddr1(0);
                function.set_datavaddr0(0);
                function.set_datavsize(0);
                function.set_emitrange(false);
                function.set_datavmatch(false);
                function.set_cycmatch(false);
                function.set_function(0b11);
            }
            DwtArchitecture::Armv8M => {
                // Armv8-M DWT_FUNCTION: MATCH=Data Address, ACTION=Data Trace
                // Match packet, DATAVSIZE=byte, preserving read-only ID bits.
                function.0 &= !(0xFFFF << 4);
                function.0 = (function.0 & !0xF) | 0b0100;
                function.0 |= 0b10 << 4;
            }
        }

        function.store_unit(self.component, self.interface, unit)
    }

    /// Disables data tracing on the given unit.
    pub fn disable_data_trace(&mut self, unit: usize) -> Result<(), ArmError> {
        let mut function = Function::load_unit(self.component, self.interface, unit)?;
        function.set_function(0x0);
        function.store_unit(self.component, self.interface, unit)
    }

    /// Configures a DWT comparator as a data address watchpoint.
    ///
    /// The watchpoint triggers a Watchpoint debug event when the target accesses
    /// `address` with the requested access type. `DEMCR.TRCENA` must be set for
    /// the DWT to be enabled.
    pub fn enable_data_watchpoint(
        &mut self,
        unit: usize,
        address: u32,
        access: WatchpointAccess,
    ) -> Result<(), ArmError> {
        let mut comp = Comp::load_unit(self.component, self.interface, unit)?;
        comp.set_comp(address);
        comp.store_unit(self.component, self.interface, unit)?;

        let mut mask = Mask::load_unit(self.component, self.interface, unit)?;
        mask.set_mask(0);
        mask.store_unit(self.component, self.interface, unit)?;

        let mut function = Function::load_unit(self.component, self.interface, unit)?;
        match dwt_architecture(function.0) {
            DwtArchitecture::Armv7M => {
                // Address comparison functions require DATAVADDR1/DATAVADDR0/DATAVSIZE
                // to be zero (DDI 0403E.e C1.8.1).
                function.set_datavaddr1(0);
                function.set_datavaddr0(0);
                function.set_datavsize(0);
                function.set_datavmatch(false);
                function.set_cycmatch(false);
                function.set_emitrange(false);
                function.set_function(access.armv7_m_function_code());
            }
            DwtArchitecture::Armv8M => {
                // Armv8-M DWT_FUNCTION: MATCH selects the access type, ACTION=0b01
                // generates a debug event. DATAVSIZE=0b00 watches one byte, matching
                // the Armv7-M single-address behavior. Preserve the read-only ID bits.
                function.0 &= !(0xFFFF << 4);
                function.0 = (function.0 & !0xF) | access.armv8_m_match_code();
                function.0 |= 0b01 << 4;
            }
        }

        function.store_unit(self.component, self.interface, unit)
    }

    /// Disables a DWT data watchpoint on the given comparator.
    pub fn disable_data_watchpoint(&mut self, unit: usize) -> Result<(), ArmError> {
        let mut function = Function::load_unit(self.component, self.interface, unit)?;
        function.set_function(0);
        function.store_unit(self.component, self.interface, unit)
    }

    /// Enable exception tracing.
    pub fn enable_exception_trace(&mut self) -> Result<(), ArmError> {
        let mut ctrl = Ctrl::load(self.component, self.interface)?;
        ctrl.set_exctrcena(true);
        ctrl.store(self.component, self.interface)
    }

    /// Disable exception tracing.
    pub fn disable_exception_trace(&mut self) -> Result<(), ArmError> {
        let mut ctrl = Ctrl::load(self.component, self.interface)?;
        ctrl.set_exctrcena(false);
        ctrl.store(self.component, self.interface)
    }

    /// Enable PC sample trace output
    pub fn enable_pc_sampling(&mut self) -> Result<(), ArmError> {
        let mut ctrl = Ctrl::load(self.component, self.interface)?;
        ctrl.set_pcsamplena(true);
        ctrl.set_cyctap(true);
        ctrl.set_postpreset(0x3);
        ctrl.store(self.component, self.interface)
    }

    /// Disable PC sample trace output
    pub fn disable_pc_sampling(&mut self) -> Result<(), ArmError> {
        let mut ctrl = Ctrl::load(self.component, self.interface)?;
        ctrl.set_pcsamplena(false);
        ctrl.set_cyctap(false);
        ctrl.set_postpreset(0x0);
        ctrl.store(self.component, self.interface)
    }

    /// Read the program counter sample register for the PC value.
    ///
    /// This is an optional DWT component, so your DWT may not implement
    /// it. An implementation that doesn't include this component returns
    /// zero.
    ///
    /// Make sure that tracing is enabled. Otherwise, the value is unknown.
    ///
    /// The PC value is `!0` if the processor is in a debug state or another
    /// state that disables the DWT.
    ///
    /// For more information, see section C1.8.5 of the ARMv7-M architecture
    /// reference manual.
    pub fn read_pcsr(&mut self) -> Result<u32, ArmError> {
        Ok(Pcsr::load(self.component, self.interface)?.eiasample())
    }
}

memory_mapped_bitfield_register! {
    pub struct Ctrl(pub u32);
    0x00, "DWT/CTRL",
    impl From;
    pub u8, numcomp, _: 31, 28;
    pub notrcpkt, _: 27;
    pub noexttrig, _: 26;
    pub nocyccnt, _: 25;
    pub noprfcnt, _: 24;
    pub cycevtena, set_cycevtena: 22;
    pub foldevtena, set_foldevtena: 21;
    pub lsuevtena, set_lsuevtena: 20;
    pub sleepevtena, set_sleepevtena: 19;
    pub excevtena, set_excevtena: 18;
    pub cpievtena, set_cpievtena: 17;
    pub exctrcena, set_exctrcena: 16;
    pub pcsamplena, set_pcsamplena: 12;
    /// 00 Disabled. No Synchronization packets.
    /// 01 Synchronization counter tap at CYCCNT[24].
    /// 10 Synchronization counter tap at CYCCNT[26].
    /// 11 Synchronization counter tap at CYCCNT[28].
    pub u8, synctap, set_synctap: 11, 10;
    pub cyctap, set_cyctap: 9;
    pub u8, postinit, set_postinit: 8, 5;
    pub postpreset, set_postpreset: 4, 1;
    pub cyccntena, set_cyccntena: 0;

}

impl DebugComponentInterface for Ctrl {}

memory_mapped_bitfield_register! {
    pub struct Cyccnt(pub u32);
    0x04, "DWT/CYCCNT",
    impl From;
}

memory_mapped_bitfield_register! {
    pub struct Cpicnt(pub u32);
    0x08, "DWT/CPICNT",
    impl From;
}

memory_mapped_bitfield_register! {
    pub struct Exccnt(pub u32);
    0x0C, "DWT/EXCCNT",
    impl From;
}

memory_mapped_bitfield_register! {
    pub struct Comp(pub u32);
    0x20, "DWT/COMP",
    impl From;
    pub u32, comp, set_comp: 31, 0;
}

impl DebugComponentInterface for Comp {}

memory_mapped_bitfield_register! {
    pub struct Mask(pub u32);
    0x24, "DWT/MASK",
    impl From;
    pub u32, mask, set_mask: 4, 0;
}

impl DebugComponentInterface for Mask {}

memory_mapped_bitfield_register! {
    pub struct Function(pub u32);
    0x28, "DWT/FUNCTION",
    impl From;
    pub matched, _: 24;
    pub u8, datavaddr1, set_datavaddr1: 19, 16;
    pub u8, datavaddr0, set_datavaddr0: 15, 12;
    /// 00 Byte.
    /// 01 Halfword.
    /// 10 Word.
    pub u8, datavsize, set_datavsize: 11, 10;
    pub lnk1ena, _: 9;
    pub datavmatch, set_datavmatch: 8;
    pub cycmatch, set_cycmatch: 7;
    pub emitrange, set_emitrange: 5;
    pub function, set_function: 3, 0;
}

impl DebugComponentInterface for Function {}

memory_mapped_bitfield_register! {
    pub struct Pcsr(pub u32);
    0x1C, "DWT/PCSR",
    impl From;
    pub u32, eiasample, _: 31, 0;
}

impl DebugComponentInterface for Pcsr {}

#[cfg(test)]
mod tests {
    use super::Function;

    /// Demonstrates a field usage that
    /// was previously in this module.
    #[test]
    fn invalid_datavsize() {
        let mut func = Function(0);

        func.set_datavsize(0x10);
        assert_eq!(func.0, 0);

        func.set_datavsize(0b10);
        assert_eq!(func.0, 0b10 << 10);
    }
}
