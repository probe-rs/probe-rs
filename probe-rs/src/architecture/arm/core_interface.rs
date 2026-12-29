use super::{
    ArmError,
    core::{cortex_m, registers::cortex_m::PC},
    memory::ArmMemoryInterface,
};
use crate::{RegisterId, core::CommonCoreState};

/// A core that a debug sequence works on: its memory, and what probe-rs knows about its state.
pub struct ArmCoreInterface<'a> {
    memory: &'a mut (dyn ArmMemoryInterface + 'a),
    state: &'a mut CommonCoreState,
}

impl<'a> ArmCoreInterface<'a> {
    pub(crate) fn new(
        memory: &'a mut (dyn ArmMemoryInterface + 'a),
        state: &'a mut CommonCoreState,
    ) -> Self {
        Self { memory, state }
    }

    /// The memory of the core. Access core registers with [`Self::read_core_reg`] and
    /// [`Self::write_core_reg`] instead of the debug registers.
    pub fn memory(&mut self) -> &mut dyn ArmMemoryInterface {
        &mut *self.memory
    }

    /// The memory and the state, to open the memory again after a reset.
    pub(crate) fn split(&mut self) -> (&mut dyn ArmMemoryInterface, &mut CommonCoreState) {
        (&mut *self.memory, &mut *self.state)
    }

    /// Reads a register of a halted Cortex-M core.
    pub fn read_core_reg(&mut self, register: RegisterId) -> Result<u32, ArmError> {
        cortex_m::read_core_reg(self.memory, register)
    }

    /// Writes a register of a halted Cortex-M core.
    pub fn write_core_reg(&mut self, register: RegisterId, value: u32) -> Result<(), ArmError> {
        // A write that fails can still have reached the core.
        if cortex_m::write_is_exact(register) {
            self.state.registers.forget_clean_register(register);
        } else {
            self.state.registers.forget_clean();
        }
        cortex_m::write_core_reg(self.memory, register, value)?;
        if register == PC.id() {
            self.state.record_pc_write();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::ArmCoreInterface;
    use crate::{
        HaltReason, RegisterId, RegisterValue,
        architecture::arm::core::mock::MockProbe,
        core::{CommonCoreState, CoreStatus},
    };

    const R0: RegisterId = RegisterId(0);
    const R1: RegisterId = RegisterId(1);
    const SP: RegisterId = RegisterId(13);
    const PC: RegisterId = RegisterId(15);

    fn state_after_write(register: RegisterId) -> CommonCoreState {
        let mut probe = MockProbe::new(0);
        probe.expected_write(0xE000_EDF8, 0x1234);
        probe.expected_write(0xE000_EDF4, 0x10000 | u32::from(register.0));
        probe.expected_read(0xE000_EDF0, 1 << 16);

        let mut state = CommonCoreState::for_test(CoreStatus::Halted(HaltReason::Request));
        state.registers.store(R0, RegisterValue::U32(1));
        state.registers.store(R1, RegisterValue::U32(2));

        let mut core = ArmCoreInterface::new(&mut probe, &mut state);
        core.write_core_reg(register, 0x1234).unwrap();
        state
    }

    #[test]
    fn a_register_write_forgets_only_what_it_changed() {
        let state = state_after_write(R0);

        assert!(state.registers.known(R0).is_none());
        assert_eq!(state.registers.known(R1), Some(RegisterValue::U32(2)));
        assert!(!state.pc_written);
    }

    #[test]
    fn a_stack_pointer_write_forgets_every_register() {
        let state = state_after_write(SP);

        assert!(state.registers.known(R1).is_none());
    }

    #[test]
    fn a_program_counter_write_is_recorded() {
        assert!(state_after_write(PC).pc_written);
    }
}
