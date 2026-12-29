//! The debug interface and the memory of one core. Both carry the state of the core, so that code
//! that only gets one of them, such as a debug sequence, works with the same state as the driver.

use std::{collections::BTreeSet, time::Duration};

use crate::{
    CoreStatus,
    core::{CommonCoreState, CoreStateRef},
    memory::{MemoryInterface, Operation},
    probe::{BitSequence, DebugProbe, DebugProbeError, Probe, WireProtocol},
};

use super::{
    ArmDebugInterface, ArmError, DapAccess, FullyQualifiedApAddress, SwdSequence, SwoAccess,
    SwoConfig,
    ap::{CSW, memory_ap::MemoryAp},
    dp::{DpAddress, DpRegisterAddress},
    memory::{ArmMemoryInterface, ProbeMemoryInterface},
    traits::DebugPortWire,
};

/// The memory of a core, with the state of that core.
pub(crate) struct CoreMemory<'a> {
    /// The memory that the probe driver opened.
    pub(crate) memory: Box<dyn ProbeMemoryInterface + 'a>,
    pub(crate) core: CoreStateRef<'a>,
}

impl<'a> CoreMemory<'a> {
    /// Memory that belongs to no core of a session. It has a state of its own.
    pub(crate) fn detached(memory: Box<dyn ProbeMemoryInterface + 'a>) -> Self {
        Self {
            memory,
            core: CoreStateRef::detached(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        memory: impl ProbeMemoryInterface + 'a,
        core: &'a mut CommonCoreState,
    ) -> Self {
        Self {
            memory: Box::new(memory),
            core: CoreStateRef::Core(core),
        }
    }
}

impl MemoryInterface<ArmError> for CoreMemory<'_> {
    fn supports_native_64bit_access(&mut self) -> bool {
        self.memory.supports_native_64bit_access()
    }

    fn read_word_64(&mut self, address: u64) -> Result<u64, ArmError> {
        self.memory.read_word_64(address)
    }

    fn read_word_32(&mut self, address: u64) -> Result<u32, ArmError> {
        self.memory.read_word_32(address)
    }

    fn read_word_16(&mut self, address: u64) -> Result<u16, ArmError> {
        self.memory.read_word_16(address)
    }

    fn read_word_8(&mut self, address: u64) -> Result<u8, ArmError> {
        self.memory.read_word_8(address)
    }

    fn read_64(&mut self, address: u64, data: &mut [u64]) -> Result<(), ArmError> {
        self.memory.read_64(address, data)
    }

    fn read_32(&mut self, address: u64, data: &mut [u32]) -> Result<(), ArmError> {
        self.memory.read_32(address, data)
    }

    fn read_16(&mut self, address: u64, data: &mut [u16]) -> Result<(), ArmError> {
        self.memory.read_16(address, data)
    }

    fn read_8(&mut self, address: u64, data: &mut [u8]) -> Result<(), ArmError> {
        self.memory.read_8(address, data)
    }

    fn read_mem_64bit(&mut self, address: u64, data: &mut [u8]) -> Result<(), ArmError> {
        self.memory.read_mem_64bit(address, data)
    }

    fn read_mem_32bit(&mut self, address: u64, data: &mut [u8]) -> Result<(), ArmError> {
        self.memory.read_mem_32bit(address, data)
    }

    fn read(&mut self, address: u64, data: &mut [u8]) -> Result<(), ArmError> {
        self.memory.read(address, data)
    }

    fn write_word_64(&mut self, address: u64, data: u64) -> Result<(), ArmError> {
        self.memory.write_word_64(address, data)
    }

    fn write_word_32(&mut self, address: u64, data: u32) -> Result<(), ArmError> {
        self.memory.write_word_32(address, data)
    }

    fn write_word_16(&mut self, address: u64, data: u16) -> Result<(), ArmError> {
        self.memory.write_word_16(address, data)
    }

    fn write_word_8(&mut self, address: u64, data: u8) -> Result<(), ArmError> {
        self.memory.write_word_8(address, data)
    }

    fn write_64(&mut self, address: u64, data: &[u64]) -> Result<(), ArmError> {
        self.memory.write_64(address, data)
    }

    fn write_32(&mut self, address: u64, data: &[u32]) -> Result<(), ArmError> {
        self.memory.write_32(address, data)
    }

    fn write_16(&mut self, address: u64, data: &[u16]) -> Result<(), ArmError> {
        self.memory.write_16(address, data)
    }

    fn write_8(&mut self, address: u64, data: &[u8]) -> Result<(), ArmError> {
        self.memory.write_8(address, data)
    }

    fn write_mem_64bit(&mut self, address: u64, data: &[u8]) -> Result<(), ArmError> {
        self.memory.write_mem_64bit(address, data)
    }

    fn write_mem_32bit(&mut self, address: u64, data: &[u8]) -> Result<(), ArmError> {
        self.memory.write_mem_32bit(address, data)
    }

    fn write(&mut self, address: u64, data: &[u8]) -> Result<(), ArmError> {
        self.memory.write(address, data)
    }

    fn supports_8bit_transfers(&self) -> Result<bool, ArmError> {
        self.memory.supports_8bit_transfers()
    }

    fn flush(&mut self) -> Result<(), ArmError> {
        self.memory.flush()
    }

    fn execute_memory_operations(&mut self, operations: &mut [Operation<'_>]) {
        self.memory.execute_memory_operations(operations)
    }
}

impl ProbeMemoryInterface for CoreMemory<'_> {
    fn execute_operations(&mut self, operations: &mut [Operation<'_>]) -> Result<(), ArmError> {
        self.memory.execute_operations(operations)
    }

    fn fully_qualified_address(&self) -> FullyQualifiedApAddress {
        self.memory.fully_qualified_address()
    }

    fn base_address(&mut self) -> Result<u64, ArmError> {
        self.memory.base_address()
    }

    fn probe_interface(&mut self) -> Result<&mut dyn ArmDebugInterface, DebugProbeError> {
        self.memory.probe_interface()
    }

    fn generic_status(&mut self) -> Result<CSW, ArmError> {
        self.memory.generic_status()
    }

    fn update_core_status(&mut self, state: CoreStatus) {
        self.memory.update_core_status(state)
    }
}

impl ArmMemoryInterface for CoreMemory<'_> {
    fn core_state(&mut self) -> &mut CommonCoreState {
        &mut self.core
    }

    fn get_arm_debug_interface(&mut self) -> Result<ArmCoreInterface<'_>, DebugProbeError> {
        let ap = self.memory.fully_qualified_address();
        let interface = self.memory.probe_interface()?;
        Ok(ArmCoreInterface::new(interface, ap, &mut self.core))
    }
}

/// The debug interface of a core.
///
/// Open the memory of the core with [`ArmCoreInterface::memory_interface`]. The memory from
/// [`ArmDebugInterface::probe_memory`] does not know the core.
pub struct ArmCoreInterface<'a> {
    interface: &'a mut dyn ArmDebugInterface,
    ap: FullyQualifiedApAddress,
    core: &'a mut CommonCoreState,
}

impl<'a> ArmCoreInterface<'a> {
    pub(crate) fn new(
        interface: &'a mut dyn ArmDebugInterface,
        ap: FullyQualifiedApAddress,
        core: &'a mut CommonCoreState,
    ) -> Self {
        Self {
            interface,
            ap,
            core,
        }
    }

    /// Opens the memory behind an access port. The memory on the access port of the core works with
    /// the state of the core. Any other memory is detached.
    pub fn memory_interface(
        &mut self,
        access_port: &FullyQualifiedApAddress,
    ) -> Result<Box<dyn ArmMemoryInterface + '_>, ArmError> {
        if *access_port != self.ap {
            let memory = self.interface.probe_memory(access_port)?;
            return Ok(memory.detached());
        }
        let core = ArmCoreInterface::new(self.interface, self.ap.clone(), self.core);
        let memory = core.into_core_memory()?;
        Ok(Box::new(memory))
    }

    /// Opens the memory of the core.
    pub(crate) fn into_core_memory(self) -> Result<CoreMemory<'a>, ArmError> {
        let memory = self.interface.probe_memory(&self.ap)?;
        Ok(CoreMemory {
            memory,
            core: CoreStateRef::Core(self.core),
        })
    }
}

impl ArmDebugInterface for ArmCoreInterface<'_> {
    fn probe_memory(
        &mut self,
        access_port: &FullyQualifiedApAddress,
    ) -> Result<Box<dyn ProbeMemoryInterface + '_>, ArmError> {
        self.interface.probe_memory(access_port)
    }

    fn close(self: Box<Self>) -> Probe {
        unreachable!("only the owner of the debug interface can close it")
    }

    fn reinitialize(&mut self) -> Result<(), ArmError> {
        self.interface.reinitialize()
    }

    fn access_ports(
        &mut self,
        dp: DpAddress,
    ) -> Result<BTreeSet<FullyQualifiedApAddress>, ArmError> {
        self.interface.access_ports(dp)
    }

    fn select_debug_port(&mut self, dp: DpAddress) -> Result<(), ArmError> {
        self.interface.select_debug_port(dp)
    }

    fn current_debug_port(&self) -> Option<DpAddress> {
        self.interface.current_debug_port()
    }

    fn core_status_notification(&mut self, state: CoreStatus) {
        self.interface.core_status_notification(state)
    }

    fn active_wire_protocol(&self) -> Option<WireProtocol> {
        ArmDebugInterface::active_wire_protocol(self.interface)
    }

    fn wire_speed_khz(&self) -> Option<u32> {
        self.interface.wire_speed_khz()
    }

    fn set_wire_speed(&mut self, speed_khz: u32) -> Result<u32, ArmError> {
        self.interface.set_wire_speed(speed_khz)
    }

    fn driver_mut(&mut self) -> Option<&mut dyn DebugProbe> {
        self.interface.driver_mut()
    }
}

impl DapAccess for ArmCoreInterface<'_> {
    fn read_raw_dp_register(
        &mut self,
        dp: DpAddress,
        addr: DpRegisterAddress,
    ) -> Result<u32, ArmError> {
        self.interface.read_raw_dp_register(dp, addr)
    }

    fn write_raw_dp_register(
        &mut self,
        dp: DpAddress,
        addr: DpRegisterAddress,
        value: u32,
    ) -> Result<(), ArmError> {
        self.interface.write_raw_dp_register(dp, addr, value)
    }

    fn read_raw_ap_register(
        &mut self,
        ap: &FullyQualifiedApAddress,
        addr: u64,
    ) -> Result<u32, ArmError> {
        self.interface.read_raw_ap_register(ap, addr)
    }

    fn read_raw_ap_register_repeated(
        &mut self,
        ap: &FullyQualifiedApAddress,
        addr: u64,
        values: &mut [u32],
    ) -> Result<(), ArmError> {
        self.interface
            .read_raw_ap_register_repeated(ap, addr, values)
    }

    fn access_raw_ap_registers(
        &mut self,
        ap: &FullyQualifiedApAddress,
        accesses: &[(u64, Option<u32>)],
        values: &mut [u32],
    ) -> Result<(), ArmError> {
        self.interface.access_raw_ap_registers(ap, accesses, values)
    }

    fn write_raw_ap_register(
        &mut self,
        ap: &FullyQualifiedApAddress,
        addr: u64,
        value: u32,
    ) -> Result<(), ArmError> {
        self.interface.write_raw_ap_register(ap, addr, value)
    }

    fn write_raw_ap_register_repeated(
        &mut self,
        ap: &FullyQualifiedApAddress,
        addr: u64,
        values: &[u32],
    ) -> Result<(), ArmError> {
        self.interface
            .write_raw_ap_register_repeated(ap, addr, values)
    }

    fn flush(&mut self) -> Result<(), ArmError> {
        self.interface.flush()
    }

    fn active_wire_protocol(&self) -> Option<WireProtocol> {
        DapAccess::active_wire_protocol(self.interface)
    }

    fn debug_port_reconnect_with(
        &mut self,
        connect: &mut dyn FnMut(&mut dyn DebugPortWire) -> Result<(), ArmError>,
    ) -> Result<(), ArmError> {
        self.interface.debug_port_reconnect_with(connect)
    }

    fn memory_ap_epoch(&self) -> u64 {
        self.interface.memory_ap_epoch()
    }

    fn take_memory_ap(&mut self, ap: &FullyQualifiedApAddress) -> Option<MemoryAp> {
        self.interface.take_memory_ap(ap)
    }

    fn store_memory_ap(&mut self, memory_ap: MemoryAp) {
        self.interface.store_memory_ap(memory_ap)
    }
}

impl SwdSequence for ArmCoreInterface<'_> {
    fn swj_sequence(&mut self, bits: &BitSequence) -> Result<(), DebugProbeError> {
        self.interface.swj_sequence(bits)
    }

    fn swj_pins(
        &mut self,
        pin_out: u32,
        pin_select: u32,
        pin_wait: u32,
    ) -> Result<u32, DebugProbeError> {
        self.interface.swj_pins(pin_out, pin_select, pin_wait)
    }
}

impl SwoAccess for ArmCoreInterface<'_> {
    fn enable_swo(&mut self, config: &SwoConfig) -> Result<(), ArmError> {
        self.interface.enable_swo(config)
    }

    fn disable_swo(&mut self) -> Result<(), ArmError> {
        self.interface.disable_swo()
    }

    fn read_swo(&mut self) -> Result<Vec<u8>, ArmError> {
        self.interface.read_swo()
    }

    fn read_swo_timeout(&mut self, timeout: Duration) -> Result<Vec<u8>, ArmError> {
        self.interface.read_swo_timeout(timeout)
    }

    fn swo_poll_interval_hint(&mut self, config: &SwoConfig) -> Option<Duration> {
        self.interface.swo_poll_interval_hint(config)
    }

    fn swo_buffer_size(&mut self) -> Option<usize> {
        self.interface.swo_buffer_size()
    }
}

#[cfg(test)]
mod tests {
    use super::ArmCoreInterface;
    use crate::{
        architecture::arm::{FullyQualifiedApAddress, sequences::DefaultArmSequence},
        core::CommonCoreState,
        probe::{DebugProbe, fake_probe::FakeProbe},
    };

    #[test]
    fn only_the_memory_of_the_core_has_its_state() {
        let core_ap = FullyQualifiedApAddress::v1_with_default_dp(0);
        let other_ap = FullyQualifiedApAddress::v1_with_default_dp(1);
        let probe = Box::new(FakeProbe::with_mocked_core());
        let mut probe_interface = probe
            .try_get_arm_debug_interface(DefaultArmSequence::create())
            .unwrap();
        let mut core = CommonCoreState::new(3);
        let mut interface =
            ArmCoreInterface::new(&mut *probe_interface, core_ap.clone(), &mut core);

        let mut memory = interface.memory_interface(&core_ap).unwrap();
        memory.core_state().record_pc_write();
        drop(memory);

        let mut other = interface.memory_interface(&other_ap).unwrap();
        assert!(!other.core_state().pc_written);
        drop(other);

        assert!(core.pc_written);
    }
}
