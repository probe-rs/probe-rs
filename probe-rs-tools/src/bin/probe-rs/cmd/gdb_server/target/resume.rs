use std::time::{Duration, Instant};

use super::{ResumeAction, RuntimeTarget};
use probe_rs_rpc::core_ops::{WireCoreStatus, WireSteppingMode};

use gdbstub::target::ext::base::multithread::{
    MultiThreadResume, MultiThreadSchedulerLocking, MultiThreadSchedulerLockingOps,
    MultiThreadSingleStep, MultiThreadSingleStepOps,
};

/// How long a resumed core may still read as halted (#3965).
const RESUME_SETTLE_TIMEOUT: Duration = Duration::from_millis(100);

impl MultiThreadResume for RuntimeTarget {
    fn resume(&mut self) -> Result<(), Self::Error> {
        self.running_cores.clear();

        let mut resume = Vec::new();
        for core in &self.cores {
            match self.resume_actions.get(&core.index) {
                Some(ResumeAction::Step) => {
                    self.block_on(
                        self.session
                            .debug_step(core.index as u32, WireSteppingMode::StepInstruction),
                    )?;
                    self.running_cores.push(core.index);
                }
                Some(ResumeAction::Resume) => resume.push(core.index as u32),
                None if !self.scheduler_locked => resume.push(core.index as u32),
                None => {}
            }
        }

        if !resume.is_empty() {
            let mut statuses = self
                .block_on(self.session.resume_cores(Some(resume.clone())))?
                .statuses;

            let start = Instant::now();
            // Right after run(), a core can still read as halted with its previous reason,
            // which would report an instant stop at the breakpoint gdb just continued from.
            while statuses
                .iter()
                .any(|(_, status)| matches!(status, WireCoreStatus::Halted(_)))
                && start.elapsed() < RESUME_SETTLE_TIMEOUT
            {
                std::thread::sleep(Duration::from_millis(1));
                statuses = self
                    .block_on(self.session.cores_status(Some(resume.clone())))?
                    .statuses;
            }

            self.running_cores
                .extend(resume.into_iter().map(|index| index as usize));
        }

        Ok(())
    }

    fn clear_resume_actions(&mut self) -> Result<(), Self::Error> {
        self.resume_actions.clear();
        self.scheduler_locked = false;
        Ok(())
    }

    fn set_resume_action_continue(
        &mut self,
        tid: gdbstub::common::Tid,
        _signal: Option<gdbstub::common::Signal>,
    ) -> Result<(), Self::Error> {
        let core_id = tid.get() - 1;
        self.resume_actions.insert(core_id, ResumeAction::Resume);
        Ok(())
    }

    fn support_single_step(&mut self) -> Option<MultiThreadSingleStepOps<'_, Self>> {
        Some(self)
    }

    fn support_scheduler_locking(&mut self) -> Option<MultiThreadSchedulerLockingOps<'_, Self>> {
        Some(self)
    }
}

impl MultiThreadSingleStep for RuntimeTarget {
    fn set_resume_action_step(
        &mut self,
        tid: gdbstub::common::Tid,
        _signal: Option<gdbstub::common::Signal>,
    ) -> Result<(), Self::Error> {
        let core_id = tid.get() - 1;
        self.resume_actions.insert(core_id, ResumeAction::Step);
        Ok(())
    }
}

impl MultiThreadSchedulerLocking for RuntimeTarget {
    fn set_resume_action_scheduler_lock(&mut self) -> Result<(), Self::Error> {
        self.scheduler_locked = true;
        Ok(())
    }
}
