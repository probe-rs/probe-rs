//! A debug module in memory, for tests of the code above the DTM.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use crate::architecture::riscv::Dmcontrol;
use crate::architecture::riscv::communication_interface::RiscvError;
use crate::architecture::riscv::dtm::DtmAccess;
use crate::probe::queue::{Handle, Results};
use crate::probe::{CommandResult, DebugProbeError};

/// The registers of a halted RV32 hart, by `regno`.
#[derive(Debug)]
pub(crate) struct FakeHart {
    pub(crate) registers: HashMap<u16, u32>,
    /// The `regno` of each abstract command, in order.
    pub(crate) commands: Vec<u16>,
}

impl FakeHart {
    /// Runs an access register command on `data0`, and returns its `cmderr`.
    ///
    /// Like the debug ROM of old PULP riscv-dbg versions, an exception overwrites A0, and a failed
    /// write leaves its value in S0.
    fn run_command(&mut self, command: u32, data0: &mut u32) -> u32 {
        const S0: u16 = 0x1008;
        const A0: u16 = 0x100a;
        const AARSIZE_32: u32 = 2;

        let regno = command as u16;
        let write = command & (1 << 16) != 0;
        self.commands.push(regno);

        if (command >> 20) & 0b111 != AARSIZE_32 {
            return 2;
        }
        match self.registers.get_mut(&regno) {
            Some(register) if write => *register = *data0,
            Some(register) => *data0 = *register,
            None => {
                self.registers.insert(A0, 0x2000_0000);
                if write {
                    self.registers.insert(S0, *data0);
                }
                return 3;
            }
        }
        0
    }
}

/// A debug module with `harts` harts behind a `hartsel` field of `hartsel_bits` bits.
#[derive(Debug)]
pub(crate) struct FakeDebugModule {
    hartsel_bits: u32,
    harts: u32,
    reports_nonexistent: bool,
    hartsel: u32,
    hart: Option<Rc<RefCell<FakeHart>>>,
    data0: u32,
    cmderr: u32,
    results: Results,
}

impl FakeDebugModule {
    pub(crate) fn new(hartsel_bits: u32, harts: u32, reports_nonexistent: bool) -> Self {
        Self {
            hartsel_bits,
            harts,
            reports_nonexistent,
            hartsel: 0,
            hart: None,
            data0: 0,
            cmderr: 0,
            results: Results::new(),
        }
    }

    /// Runs the abstract commands for every `hartsel` on `hart`.
    pub(crate) fn with_hart(mut self, hart: Rc<RefCell<FakeHart>>) -> Self {
        self.hart = Some(hart);
        self
    }

    fn read(&self, address: u64) -> u32 {
        match address {
            0x04 => self.data0,
            0x10 => {
                let mut control = Dmcontrol(0);
                control.set_dmactive(true);
                control.set_hartsel(self.hartsel);
                control.into()
            }
            0x11 => {
                // Version 0.13, authenticated.
                let mut status = 2 | (1 << 7);
                if self.hart.is_some() {
                    // anyhalted, allhalted
                    status |= (1 << 8) | (1 << 9);
                }
                if self.reports_nonexistent && self.hartsel >= self.harts {
                    // anynonexistent, allnonexistent
                    status | (1 << 14) | (1 << 15)
                } else {
                    status
                }
            }
            // datacount, cmderr
            0x16 => 1 | (self.cmderr << 8),
            _ => 0,
        }
    }

    fn write(&mut self, address: u64, value: u32) {
        match address {
            0x04 => self.data0 = value,
            0x10 => self.hartsel = Dmcontrol(value).hartsel() & ((1 << self.hartsel_bits) - 1),
            // cmderr is cleared by writing 1
            0x16 => self.cmderr &= !(value >> 8),
            0x17 => {
                if let Some(hart) = &self.hart {
                    self.cmderr = hart.borrow_mut().run_command(value, &mut self.data0);
                }
            }
            _ => {}
        }
    }
}

impl DtmAccess for FakeDebugModule {
    fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
        Ok(())
    }

    fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
        Ok(())
    }

    fn clear_error_state(&mut self) -> Result<(), RiscvError> {
        Ok(())
    }

    fn read_deferred_result(
        &mut self,
        handle: Handle<CommandResult>,
    ) -> Result<CommandResult, RiscvError> {
        self.results
            .take(handle)
            .map_err(|_| RiscvError::BatchedResultNotAvailable)
    }

    fn execute(&mut self) -> Result<(), RiscvError> {
        Ok(())
    }

    fn schedule_write(
        &mut self,
        address: u64,
        value: u32,
    ) -> Result<Option<Handle<CommandResult>>, RiscvError> {
        self.write(address, value);
        Ok(None)
    }

    fn schedule_read(&mut self, address: u64) -> Result<Handle<CommandResult>, RiscvError> {
        let handle = Handle::unconverted();
        let value = self.read(address);
        self.results.push(handle.id(), CommandResult::U32(value));
        Ok(handle)
    }

    fn read_with_timeout(&mut self, address: u64, _: Duration) -> Result<u32, RiscvError> {
        Ok(self.read(address))
    }

    fn write_with_timeout(
        &mut self,
        address: u64,
        value: u32,
        _: Duration,
    ) -> Result<Option<u32>, RiscvError> {
        self.write(address, value);
        Ok(None)
    }

    fn read_idcode(&mut self) -> Result<Option<u32>, DebugProbeError> {
        Ok(None)
    }
}
