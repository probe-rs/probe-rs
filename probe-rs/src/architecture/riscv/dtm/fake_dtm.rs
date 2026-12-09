//! A debug module in memory, for tests of the code above the DTM.

use std::time::Duration;

use crate::architecture::riscv::Dmcontrol;
use crate::architecture::riscv::communication_interface::RiscvError;
use crate::architecture::riscv::dtm::DtmAccess;
use crate::probe::queue::{Handle, Results};
use crate::probe::{CommandResult, DebugProbeError};

/// A debug module with `harts` harts behind a `hartsel` field of `hartsel_bits` bits.
#[derive(Debug)]
pub(crate) struct FakeDebugModule {
    hartsel_bits: u32,
    harts: u32,
    reports_nonexistent: bool,
    hartsel: u32,
    results: Results,
}

impl FakeDebugModule {
    pub(crate) fn new(hartsel_bits: u32, harts: u32, reports_nonexistent: bool) -> Self {
        Self {
            hartsel_bits,
            harts,
            reports_nonexistent,
            hartsel: 0,
            results: Results::new(),
        }
    }

    fn read(&self, address: u64) -> u32 {
        match address {
            0x10 => {
                let mut control = Dmcontrol(0);
                control.set_dmactive(true);
                control.set_hartsel(self.hartsel);
                control.into()
            }
            0x11 => {
                // Version 0.13, authenticated.
                let status = 2 | (1 << 7);
                if self.reports_nonexistent && self.hartsel >= self.harts {
                    // anynonexistent, allnonexistent
                    status | (1 << 14) | (1 << 15)
                } else {
                    status
                }
            }
            _ => 0,
        }
    }

    fn write(&mut self, address: u64, value: u32) {
        if address == 0x10 {
            self.hartsel = Dmcontrol(value).hartsel() & ((1 << self.hartsel_bits) - 1);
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
