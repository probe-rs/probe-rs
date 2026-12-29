use std::{fmt, sync::Arc};

use probe_rs_target::{
    ArmCoreAccessOptions, CoreAccessOptions, RiscvCoreAccessOptions, XtensaCoreAccessOptions,
};

use crate::{
    Core, CoreType, Error, Target,
    architecture::{
        arm::{
            ApV2Address, ArmCoreInterface, ArmDebugInterface, FullyQualifiedApAddress,
            armv6m::Armv6m,
            armv7ar::Armv7ar,
            armv7m::Armv7m,
            armv8a::Armv8a,
            armv8m::Armv8m,
            core::{CortexARState, CortexMState, cortex_m_driver::CortexM},
            dp::DpAddress,
            sequences::{ArmDebugSequence, CoreContext, DefaultArmSequence},
        },
        riscv::{
            Riscv32, Riscv64, RiscvCoreState,
            communication_interface::RiscvCommunicationInterface,
            sequences::{DefaultRiscvSequence, RiscvDebugSequence},
        },
        xtensa::{
            Xtensa, XtensaCoreState,
            communication_interface::{XtensaCommunicationInterface, XtensaDebugInterfaceState},
            sequences::{DefaultXtensaSequence, XtensaDebugSequence},
        },
    },
    config::DebugSequence,
    core::CommonCoreState,
};

/// The state of a core that the session keeps between attaches.
#[derive(Debug)]
pub(crate) struct CombinedCoreState {
    common: CommonCoreState,

    arch: ArchCoreState,
}

/// How to reach a core, its debug sequence, and what the architecture code caches about it.
enum ArchCoreState {
    Arm {
        sequence: Arc<dyn ArmDebugSequence>,
        options: ArmCoreAccessOptions,
        core: ArmCore,
    },
    Riscv {
        sequence: Arc<dyn RiscvDebugSequence>,
        options: RiscvCoreAccessOptions,
        state: RiscvCoreState,
        is_64_bit: bool,
    },
    Xtensa {
        sequence: Arc<dyn XtensaDebugSequence>,
        options: XtensaCoreAccessOptions,
        state: XtensaCoreState,
    },
}

/// The kind of an ARM core and the state its architecture code caches.
///
/// ARMv7E-M cores are reported as ARMv7-M.
#[derive(Debug)]
enum ArmCore {
    V6m(CortexMState),
    V7m(CortexMState),
    V8m(CortexMState),
    V7a(CortexARState),
    V7r(CortexARState),
    V8a(CortexARState),
}

impl fmt::Debug for ArchCoreState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Arm { options, core, .. } => f
                .debug_struct("Arm")
                .field("sequence", &"<ArmDebugSequence>")
                .field("options", options)
                .field("core", core)
                .finish(),
            Self::Riscv {
                options,
                state,
                is_64_bit,
                ..
            } => f
                .debug_struct("Riscv")
                .field("sequence", &"<RiscvDebugSequence>")
                .field("options", options)
                .field("state", state)
                .field("is_64_bit", is_64_bit)
                .finish(),
            Self::Xtensa { options, state, .. } => f
                .debug_struct("Xtensa")
                .field("sequence", &"<XtensaDebugSequence>")
                .field("options", options)
                .field("state", state)
                .finish(),
        }
    }
}

impl ArchCoreState {
    fn new(
        target: &Target,
        options: CoreAccessOptions,
        core_type: CoreType,
    ) -> Result<Self, Error> {
        // When the target's debug_sequence doesn't match this core's architecture (e.g.
        // RP235x_riscv where the vendor returns Arm(Rp235x) for the family), use the default
        // sequence for this core's architecture so attach still works.
        match options {
            CoreAccessOptions::Arm(options) => {
                let sequence = match &target.debug_sequence {
                    DebugSequence::Arm(s) => s.clone(),
                    _ => DefaultArmSequence::create(),
                };
                let core = match core_type {
                    CoreType::Armv6m => ArmCore::V6m(CortexMState::new()),
                    CoreType::Armv7m | CoreType::Armv7em => ArmCore::V7m(CortexMState::new()),
                    CoreType::Armv8m => ArmCore::V8m(CortexMState::new()),
                    CoreType::Armv7a => ArmCore::V7a(CortexARState::new()),
                    CoreType::Armv7r => ArmCore::V7r(CortexARState::new()),
                    CoreType::Armv8a => ArmCore::V8a(CortexARState::new()),
                    _ => return Err(Self::mismatch(core_type)),
                };
                Ok(Self::Arm {
                    sequence,
                    options,
                    core,
                })
            }
            CoreAccessOptions::Riscv(options) => {
                let sequence = match &target.debug_sequence {
                    DebugSequence::Riscv(s) => s.clone(),
                    _ => DefaultRiscvSequence::create(),
                };
                let is_64_bit = match core_type {
                    CoreType::Riscv => false,
                    CoreType::Riscv64 => true,
                    _ => return Err(Self::mismatch(core_type)),
                };
                Ok(Self::Riscv {
                    sequence,
                    options,
                    state: RiscvCoreState::new(),
                    is_64_bit,
                })
            }
            CoreAccessOptions::Xtensa(options) => {
                let sequence = match &target.debug_sequence {
                    DebugSequence::Xtensa(s) => s.clone(),
                    _ => DefaultXtensaSequence::create(),
                };
                if core_type != CoreType::Xtensa {
                    return Err(Self::mismatch(core_type));
                }
                Ok(Self::Xtensa {
                    sequence,
                    options,
                    state: XtensaCoreState::new(),
                })
            }
        }
    }

    fn mismatch(core_type: CoreType) -> Error {
        Error::Other(format!(
            "The core access options don't match the core type {core_type:?}."
        ))
    }

    fn core_type(&self) -> CoreType {
        match self {
            Self::Arm { core, .. } => match core {
                ArmCore::V6m(_) => CoreType::Armv6m,
                ArmCore::V7m(_) => CoreType::Armv7m,
                ArmCore::V8m(_) => CoreType::Armv8m,
                ArmCore::V7a(_) => CoreType::Armv7a,
                ArmCore::V7r(_) => CoreType::Armv7r,
                ArmCore::V8a(_) => CoreType::Armv8a,
            },
            Self::Riscv {
                is_64_bit: false, ..
            } => CoreType::Riscv,
            Self::Riscv {
                is_64_bit: true, ..
            } => CoreType::Riscv64,
            Self::Xtensa { .. } => CoreType::Xtensa,
        }
    }

    fn jtag_tap_index(&self) -> usize {
        let jtag_tap = match self {
            Self::Arm { options, .. } => options.jtag_tap,
            Self::Riscv { options, .. } => options.jtag_tap,
            Self::Xtensa { options, .. } => options.jtag_tap,
        };
        jtag_tap.unwrap_or(0)
    }

    fn not_this_architecture(architecture: &str) -> ! {
        unreachable!(
            "The stored core state is not compatible with the {architecture} architecture. \
            This should never happen. Please file a bug if it does."
        )
    }

    fn arm(&self) -> (&Arc<dyn ArmDebugSequence>, &ArmCoreAccessOptions) {
        let Self::Arm {
            sequence, options, ..
        } = self
        else {
            Self::not_this_architecture("ARM")
        };
        (sequence, options)
    }
}

impl CombinedCoreState {
    pub(crate) fn new(
        id: usize,
        options: CoreAccessOptions,
        target: &Target,
        core_type: CoreType,
    ) -> Result<Self, Error> {
        Ok(Self {
            common: CommonCoreState::new(id),
            arch: ArchCoreState::new(target, options, core_type)?,
        })
    }

    pub fn id(&self) -> usize {
        self.common.id
    }

    pub fn core_type(&self) -> CoreType {
        self.arch.core_type()
    }

    pub fn jtag_tap_index(&self) -> usize {
        self.arch.jtag_tap_index()
    }

    /// The state that a debug interface of this core works with.
    pub(crate) fn common_mut(&mut self) -> &mut CommonCoreState {
        &mut self.common
    }

    pub(crate) fn is_arm_core(&self) -> bool {
        matches!(self.arch, ArchCoreState::Arm { .. })
    }

    /// Creates the debug module state of an Xtensa core, with the properties that the target
    /// description defines.
    pub(crate) fn xtensa_interface_state(&self) -> Result<XtensaDebugInterfaceState, Error> {
        let ArchCoreState::Xtensa { options, .. } = &self.arch else {
            ArchCoreState::not_this_architecture("Xtensa")
        };

        Ok(
            XtensaDebugInterfaceState::new((&options.core_properties).try_into()?)
                .with_skip_bulk_write_status(options.skip_bulk_write_status),
        )
    }

    /// Forgets the register values that were read from `cores`, because the caller can change them.
    /// The core with the index `except` keeps its values, and every core keeps the values that were
    /// not written back.
    pub(crate) fn forget_registers(cores: &mut [Self], except: Option<usize>) {
        for (index, core) in cores.iter_mut().enumerate() {
            if Some(index) != except {
                core.common.registers.forget_clean();
            }
        }
    }

    pub(crate) fn attach_arm<'probe>(
        &'probe mut self,
        target: &'probe mut Target,
        arm_interface: &'probe mut Box<dyn ArmDebugInterface>,
    ) -> Result<Core<'probe>, Error> {
        let memory_ap = self.arm_memory_ap();
        let core_type = self.core_type();
        let ArchCoreState::Arm {
            sequence,
            options,
            core,
        } = &mut self.arch
        else {
            ArchCoreState::not_this_architecture("ARM")
        };
        let sequence = sequence.clone();
        match sequence.on_attach(&mut **arm_interface, &memory_ap, core_type, target) {
            Ok(CoreContext::Kept) => {}
            Ok(CoreContext::Lost) => self.common.end_halt(),
            Err(error) => {
                // The hook can have reset the core before it failed.
                self.common.registers.forget_clean();
                return Err(error.into());
            }
        }

        let memory = arm_interface.memory_interface(&memory_ap)?;

        let common = &mut self.common;
        Ok(match core {
            ArmCore::V6m(s) => {
                Core::new(target, CortexM::<Armv6m>::new(memory, s, common, sequence)?)
            }
            ArmCore::V7m(s) => {
                Core::new(target, CortexM::<Armv7m>::new(memory, s, common, sequence)?)
            }
            ArmCore::V8m(s) => {
                Core::new(target, CortexM::<Armv8m>::new(memory, s, common, sequence)?)
            }
            ArmCore::V7a(s) | ArmCore::V7r(s) => Core::new(
                target,
                Armv7ar::new(
                    memory,
                    s,
                    common,
                    options.debug_base.expect("base_address not specified"),
                    sequence,
                    core_type,
                )?,
            ),
            ArmCore::V8a(s) => Core::new(
                target,
                Armv8a::new(
                    memory,
                    s,
                    common,
                    options.debug_base.expect("base_address not specified"),
                    options.cti_base.expect("cti_address not specified"),
                    sequence,
                )?,
            ),
        })
    }

    pub(crate) fn enable_arm_debug(
        &self,
        interface: &mut dyn ArmDebugInterface,
    ) -> Result<(), Error> {
        let (sequence, options) = self.arch.arm();

        tracing::debug_span!("debug_core_start", id = self.id()).in_scope(|| {
            // Enable debug mode
            sequence.debug_core_start(
                interface,
                &self.arm_memory_ap(),
                self.core_type(),
                options.debug_base,
                options.cti_base,
            )
        })?;

        Ok(())
    }

    pub(crate) fn arm_reset_catch_set(
        &mut self,
        interface: &mut dyn ArmDebugInterface,
    ) -> Result<(), Error> {
        let mut memory = interface.memory_interface(&self.arm_memory_ap())?;
        let core_type = self.core_type();
        let (sequence, options) = self.arch.arm();

        let reset_catch_span = tracing::debug_span!("reset_catch_set", id = self.id()).entered();
        let mut core = ArmCoreInterface::new(&mut *memory, &mut self.common);
        sequence.reset_catch_set(&mut core, core_type, options.debug_base)?;

        drop(reset_catch_span);

        Ok(())
    }

    pub(crate) fn attach_riscv<'probe>(
        &'probe mut self,
        target: &'probe Target,
        mut interface: RiscvCommunicationInterface<'probe>,
    ) -> Result<Core<'probe>, Error> {
        let ArchCoreState::Riscv {
            sequence,
            options,
            state,
            is_64_bit,
        } = &mut self.arch
        else {
            ArchCoreState::not_this_architecture("RISC-V")
        };
        let sequence = sequence.clone();

        let hart = options.hart_id.unwrap_or_default();
        interface.select_hart(hart)?;
        interface
            .memory_access_config()
            .set_target_overrides(&options.memory_access);
        interface.attach_core(&mut self.common);

        Ok(if *is_64_bit {
            Core::new(target, Riscv64::new(interface, state, sequence)?)
        } else {
            Core::new(target, Riscv32::new(interface, state, sequence)?)
        })
    }

    pub(crate) fn attach_xtensa<'probe>(
        &'probe mut self,
        target: &'probe Target,
        mut interface: XtensaCommunicationInterface<'probe>,
    ) -> Result<Core<'probe>, Error> {
        let ArchCoreState::Xtensa {
            sequence, state, ..
        } = &mut self.arch
        else {
            ArchCoreState::not_this_architecture("Xtensa")
        };
        let sequence = sequence.clone();

        interface.attach_core(&mut self.common);

        let driver = Xtensa::new(interface, state, sequence)?;
        Ok(Core::new(target, driver))
    }

    /// Get the memory AP for this core.
    ///
    /// ## Panic
    ///
    /// This function will panic if the core is not an ARM core and doesn't have a memory AP
    pub(crate) fn arm_memory_ap(&self) -> FullyQualifiedApAddress {
        let (_, options) = self.arch.arm();

        let dp = match options.targetsel {
            None => DpAddress::Default,
            Some(x) => DpAddress::Multidrop(x),
        };
        match &options.ap {
            probe_rs_target::ApAddress::V1(ap) => FullyQualifiedApAddress::v1_with_dp(dp, *ap),
            probe_rs_target::ApAddress::V2(ap) => {
                FullyQualifiedApAddress::v2_with_dp(dp, ApV2Address::new(*ap))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        HaltReason, MemoryInterface, MemoryMappedRegister, RegisterId, RegisterValue,
        architecture::arm::{ArmError, armv6m::Dhcsr},
        config::Registry,
        core::CoreStatus,
        memory::{Operation, OperationKind},
        probe::{DebugProbe, fake_probe::FakeProbe},
    };

    const R0: RegisterId = RegisterId(0);
    const DHCSR: u64 = Dhcsr::ADDRESS_OFFSET;

    type Access = fn(&mut Core<'_>);

    /// What the `on_attach` hook returns. `None` is an error.
    #[derive(Debug)]
    struct AttachSequence(Option<CoreContext>);

    impl ArmDebugSequence for AttachSequence {
        fn on_attach(
            &self,
            _interface: &mut dyn ArmDebugInterface,
            _ap: &FullyQualifiedApAddress,
            _core_type: CoreType,
            _target: &mut Target,
        ) -> Result<CoreContext, ArmError> {
            self.0.ok_or(ArmError::CoreDisabled)
        }
    }

    fn keeps_registers(context: Option<CoreContext>) -> bool {
        let registry = Registry::from_builtin_families();
        let mut target = registry.get_target_by_name("STM32G081KBUx").unwrap();
        target.debug_sequence = DebugSequence::Arm(Arc::new(AttachSequence(context)));

        let options = target.cores[0].core_access_options.clone();
        let mut core = CombinedCoreState::new(0, options, &target, CoreType::Armv6m).unwrap();
        core.common.status = CoreStatus::Halted(HaltReason::Request);
        core.common.registers.store(R0, RegisterValue::U32(1));

        let probe = Box::new(FakeProbe::with_mocked_core());
        let mut interface = probe
            .try_get_arm_debug_interface(DefaultArmSequence::create())
            .unwrap();
        let attached = core.attach_arm(&mut target, &mut interface).is_ok();
        assert_eq!(attached, context.is_some());

        core.common.registers.known(R0).is_some()
    }

    #[test]
    fn a_memory_write_forgets_registers_and_a_read_keeps_them() {
        let registry = Registry::from_builtin_families();
        let mut target = registry.get_target_by_name("STM32G081KBUx").unwrap();
        let options = target.cores[0].core_access_options.clone();
        let mut state = CombinedCoreState::new(0, options, &target, CoreType::Armv6m).unwrap();
        let mut interface = Box::new(FakeProbe::with_mocked_core())
            .try_get_arm_debug_interface(DefaultArmSequence::create())
            .unwrap();
        let mut core = state.attach_arm(&mut target, &mut interface).unwrap();

        let accesses: [(bool, Access); 4] = [
            (true, |core| {
                core.read_word_32(DHCSR).unwrap();
            }),
            (true, |core| {
                let mut data = [0];
                let read = Operation::new(DHCSR, OperationKind::Read32(&mut data));
                core.execute_memory_operations(&mut [read]);
            }),
            (false, |core| core.write_word_32(DHCSR, 0).unwrap()),
            (false, |core| {
                let write = Operation::new(DHCSR, OperationKind::WriteWord32(0));
                core.execute_memory_operations(&mut [write]);
            }),
        ];
        for (keeps, access) in accesses {
            let registers = &mut core.inner.common_state_mut().registers;
            registers.store(R0, RegisterValue::U32(1));
            access(&mut core);
            let known = core.inner.common_state().registers.known(R0);
            assert_eq!(known.is_some(), keeps);
        }
    }

    #[test]
    fn registers_are_kept_only_when_the_attach_kept_the_core() {
        assert!(keeps_registers(Some(CoreContext::Kept)));
        assert!(!keeps_registers(Some(CoreContext::Lost)));
        assert!(!keeps_registers(None));
    }
}
