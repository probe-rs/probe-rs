use std::ops::{Deref, DerefMut};

use super::{CoreStatus, register_cache::RegisterCache};
use crate::semihosting::SemihostingCommand;

/// The state of a core that is the same for every architecture. The session keeps it between
/// attaches, and the architecture code keeps it up to date.
#[derive(Debug)]
pub(crate) struct CommonCoreState {
    pub(crate) id: usize,

    /// The status of the core when it was last read or changed.
    pub(crate) status: CoreStatus,

    /// Whether the program counter was written since the core last halted. The halt reason then
    /// no longer describes the instruction at the program counter. The architecture code sets it
    /// when it writes the program counter of the halted core.
    pub(crate) pc_written: bool,

    /// The program counter of the breakpoint that halted the core, and its semihosting call, if it
    /// has one for the host. `None` until [`Core::status`](super::Core::status) checks the breakpoint. Decoded once per
    /// halt, because the answer to a call changes the registers.
    pub(super) semihosting_command: Option<(u64, Option<SemihostingCommand>)>,

    /// The registers of the halted core.
    pub(crate) registers: RegisterCache,

    /// Whether the core ran since [`Core`](super::Core) last checked a halt with
    /// [`CoreDriver::clear_false_halt`](super::CoreDriver::clear_false_halt).
    pub(super) halt_unchecked: bool,
}

impl CommonCoreState {
    /// Creates the common state of core `id`.
    pub(crate) fn new(id: usize) -> Self {
        Self {
            id,
            status: CoreStatus::Unknown,
            pc_written: false,
            semihosting_command: None,
            registers: RegisterCache::default(),
            halt_unchecked: false,
        }
    }

    /// Lends the state to a [`Core`](super::Core) or a debug interface.
    ///
    /// Copies of registers only last as long as the loan. In between, anything can reach the core
    /// through the session, but nothing can while the state is lent.
    pub(crate) fn begin_access(&mut self) -> &mut Self {
        self.registers.forget_clean();
        self
    }

    /// Records the status of the core. A core that is not halted left debug mode.
    pub(crate) fn set_status(&mut self, status: CoreStatus) {
        match status {
            // The core can have run and halted again since the last read.
            CoreStatus::Halted(_) if status != self.status => self.registers.forget_clean(),
            CoreStatus::Halted(_) => {}
            CoreStatus::Running | CoreStatus::Sleeping => self.record_run(),
            CoreStatus::LockedUp | CoreStatus::Unknown => {
                self.end_halt();
                self.halt_unchecked = true;
            }
        }
        self.status = status;
    }

    /// Records that the program counter of the halted core was written. The breakpoint that halted
    /// the core, and its semihosting call, are no longer at the program counter.
    pub(crate) fn record_pc_write(&mut self) {
        self.pc_written = true;
        self.semihosting_command = None;
    }

    /// Records a halt whose reason was not read. The status is unknown until the next read, and a
    /// written program counter stays written.
    pub(crate) fn set_halt_reason_unread(&mut self) {
        self.status = CoreStatus::Unknown;
        self.registers.forget_clean();
    }

    /// Records that a core that was expected to be halted runs.
    pub(crate) fn set_not_halted(&mut self) {
        if self.status.is_halted() {
            self.status = CoreStatus::Unknown;
        }
        self.record_run();
    }

    /// Records that the core ran. Its program changed the registers, so values that were not
    /// written back are lost.
    fn record_run(&mut self) {
        self.end_halt();
        self.registers.discard();
        self.halt_unchecked = true;
    }

    /// Forgets everything that only holds until the core runs, steps or resets. The architecture
    /// code still has to write registers back before that.
    pub(crate) fn end_halt(&mut self) {
        self.pc_written = false;
        self.semihosting_command = None;
        self.registers.forget_clean();
    }

    /// A common state for an architecture's unit tests.
    #[cfg(test)]
    pub(crate) fn for_test(status: CoreStatus) -> Self {
        Self {
            status,
            ..Self::new(0)
        }
    }
}

/// The core state that a debug interface works with.
#[derive(Debug)]
pub(crate) enum CoreStateRef<'state> {
    /// The state of a core of the session.
    Core(&'state mut CommonCoreState),

    /// The state for an interface that is not used through a core. It is gone with the interface.
    Detached(Box<CommonCoreState>),
}

impl CoreStateRef<'_> {
    pub(crate) fn detached() -> Self {
        Self::Detached(Box::new(CommonCoreState::new(0)))
    }
}

impl Deref for CoreStateRef<'_> {
    type Target = CommonCoreState;

    fn deref(&self) -> &CommonCoreState {
        match self {
            Self::Core(state) => state,
            Self::Detached(state) => state,
        }
    }
}

impl DerefMut for CoreStateRef<'_> {
    fn deref_mut(&mut self) -> &mut CommonCoreState {
        match self {
            Self::Core(state) => state,
            Self::Detached(state) => state,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CommonCoreState, CoreStatus};
    use crate::{BreakpointCause, HaltReason, RegisterId, RegisterValue};

    #[test]
    fn a_new_halt_reason_keeps_only_values_that_are_not_written_back() {
        let mut state = CommonCoreState::for_test(CoreStatus::Halted(HaltReason::Step));
        state.registers.store(RegisterId(1), RegisterValue::U32(1));
        state
            .registers
            .store_dirty(RegisterId(2), RegisterValue::U32(2));

        state.set_status(CoreStatus::Halted(HaltReason::Step));
        assert!(state.registers.known(RegisterId(1)).is_some());

        let breakpoint = HaltReason::Breakpoint(BreakpointCause::Hardware);
        state.set_status(CoreStatus::Halted(breakpoint));
        assert!(state.registers.known(RegisterId(1)).is_none());
        assert!(state.registers.is_dirty(RegisterId(2)));
    }
}
