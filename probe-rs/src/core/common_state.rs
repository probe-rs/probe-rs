use std::collections::HashMap;

use super::{CoreStatus, RegisterId, RegisterValue};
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

    /// The semihosting call that halted the core, or `Some(None)` if the breakpoint that halted
    /// the core has no call for the host. `None` until [`Core::status`](super::Core::status) checks the breakpoint.
    /// Decoded once per halt, because the answer to a call changes the registers.
    pub(super) semihosting_command: Option<Option<SemihostingCommand>>,

    /// The values of the registers that were read since the core last halted.
    pub(super) registers: HashMap<RegisterId, RegisterValue>,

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
            registers: HashMap::new(),
            halt_unchecked: false,
        }
    }

    /// Records the status of the core. A core that is not halted left debug mode.
    pub(crate) fn set_status(&mut self, status: CoreStatus) {
        if !status.is_halted() {
            self.end_halt();
            self.halt_unchecked = true;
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
        self.registers.clear();
    }

    /// Records that a core that was expected to be halted runs.
    pub(crate) fn set_not_halted(&mut self) {
        if self.status.is_halted() {
            self.status = CoreStatus::Unknown;
        }
        self.end_halt();
        self.halt_unchecked = true;
    }

    /// Forgets everything that only holds until the core runs, steps or resets.
    pub(crate) fn end_halt(&mut self) {
        self.pc_written = false;
        self.semihosting_command = None;
        self.registers.clear();
    }

    /// Forgets the values of the registers, because something else can have changed them.
    pub(crate) fn forget_registers(&mut self) {
        self.registers.clear();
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
