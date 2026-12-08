use tokio_util::sync::CancellationToken;

use std::ops::ControlFlow;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use probe_rs::{
    BreakpointCause, Core, CoreStatus, CoreType, Error, HaltReason, MemoryInterface, Session,
    VectorCatchCondition, semihosting::SemihostingCommand,
};

use crate::rpc::SessionState;

pub struct RunLoop {
    pub core_id: usize,
    pub cancellation_token: CancellationToken,
}

/// Configuration for which vector catches to enable during the run loop.
#[derive(Debug, Clone, Copy, Default)]
pub struct VectorCatchConfig {
    pub catch_hardfault: bool,
    pub catch_reset: bool,
    pub catch_svc: bool,
    pub catch_hlt: bool,
}

#[derive(PartialEq, Debug)]
pub enum ReturnReason<R> {
    /// The predicate requested a return
    Predicate(R),
    /// Timeout elapsed
    Timeout,
    /// Cancelled
    Cancelled,
    /// The core locked up
    LockedUp,
}

/// Default interval between status polls of the primary core when RTT does not request a faster poll.
pub(crate) const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Interval between status polls of other cores. Longer than the primary interval to limit probe traffic.
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(250);

impl RunLoop {
    /// Starts `poller`. Call this before resetting the target: the reset can start cores that
    /// probe-rs does not halt, and they may write what the poller clears.
    pub fn start_poller(
        &self,
        shared_session: &SessionState<'_>,
        poller: &mut impl RunLoopPoller,
    ) -> Result<()> {
        let mut session = shared_session.session_blocking();
        let mut core = session.core(self.core_id)?;
        match poller.memory_port(&core) {
            Some(index) => {
                drop(core);
                poller.start(&mut session.memory_access_port(index)?)
            }
            None => poller.start(&mut core),
        }
    }

    /// Attaches to RTT and runs the primary core until it halts, or until a semihosting call on
    /// another enabled core ends the run.
    ///
    /// Vector catch, the initial resume, and the poller run only on [`Self::core_id`]. Other cores
    /// are observed with `status()` only. A semihosting call on another core goes to the same
    /// predicate as on the primary core. Another core that is disabled, locked up, or halted for
    /// any other reason does not end the run loop: the loop polls it until it runs again. An error
    /// on any core, including one that the predicate returns, ends the run loop.
    ///
    /// Upon halt the predicate is invoked with the halt reason:
    /// * If the predicate returns `Ok(Some(r))` the run loop returns `Ok(ReturnReason::Predicate(r))`.
    /// * If the predicate returns `Ok(None)` the run loop will continue running the core that halted.
    /// * If the predicate returns `Err(e)` the run loop will return `Err(e)`.
    ///
    /// The function will also return on timeout with `Ok(ReturnReason::Timeout)` or if the user presses CTRL + C with `Ok(ReturnReason::Cancelled)`.
    pub fn run_until<F, R>(
        &mut self,
        shared_session: &SessionState<'_>,
        vector_catch: VectorCatchConfig,
        mut poller: impl RunLoopPoller,
        timeout: Option<Duration>,
        mut predicate: F,
    ) -> Result<ReturnReason<R>>
    where
        F: FnMut(HaltReason, &mut Core) -> Result<Option<R>>,
    {
        let VectorCatchConfig {
            catch_hardfault,
            catch_reset,
            catch_svc,
            catch_hlt,
        } = vector_catch;

        // Prepare run loop
        {
            let mut session = shared_session.session_blocking();
            let mut core = session.core(self.core_id)?;
            let needs_vector_catch = catch_hardfault || catch_reset || catch_svc || catch_hlt;

            if needs_vector_catch {
                if !core.core_halted()? {
                    core.halt(Duration::from_millis(100))?;
                }

                // For ARMv7-A/R and ARMv8-A cores: if we're at the reset vector (PC = 0), step
                // past it first. This happens after reset_and_halt - enabling the reset catch
                // while at the reset vector causes an immediate halt.
                if catch_reset
                    && matches!(
                        core.core_type(),
                        CoreType::Armv7a | CoreType::Armv7r | CoreType::Armv8a
                    )
                {
                    let pc: u64 = core.read_core_reg(core.program_counter())?;
                    if pc == 0 {
                        core.step()?;
                    }
                }

                let catches = [
                    (catch_hardfault, VectorCatchCondition::HardFault),
                    (catch_reset, VectorCatchCondition::CoreReset),
                    (catch_svc, VectorCatchCondition::Svc),
                    (catch_hlt, VectorCatchCondition::Hlt),
                ];

                for (enabled, condition) in catches {
                    let result = if enabled {
                        core.enable_vector_catch(condition)
                    } else {
                        core.disable_vector_catch(condition)
                    };
                    match result {
                        Ok(_) | Err(Error::NotImplemented(_)) => {}
                        Err(e) => {
                            tracing::error!("Failed to set vector catch {:?}: {:?}", condition, e)
                        }
                    }
                }
            }

            if core.core_halted()? {
                core.run()?;
            }
        }

        let result = self.do_run_until(shared_session, &mut poller, timeout, &mut predicate);

        // Clean up run loop
        let mut session = shared_session.session_blocking();
        // Always clean up after RTT but don't overwrite the original result.
        let mut core = session.core(self.core_id)?;
        let poller_exit_result = match poller.memory_port(&core) {
            Some(index) => {
                drop(core);
                session
                    .memory_access_port(index)
                    .map_err(Into::into)
                    .and_then(|mut port| poller.exit(&mut port))
            }
            None => poller.exit(&mut core),
        };
        if result.is_ok() {
            // If the result is Ok, we return the potential error during cleanup.
            poller_exit_result?;
        }

        result
    }

    fn do_run_until<F, R>(
        &mut self,
        shared_session: &SessionState<'_>,
        poller: &mut impl RunLoopPoller,
        timeout: Option<Duration>,
        predicate: &mut F,
    ) -> Result<ReturnReason<R>>
    where
        F: FnMut(HaltReason, &mut Core) -> Result<Option<R>>,
    {
        let start = Instant::now();
        let core_count = shared_session.session_blocking().target().cores.len();
        let mut watched = (0..core_count)
            .filter(|&id| id != self.core_id)
            .map(|id| WatchedCore::new(id, start))
            .collect::<Vec<_>>();
        {
            // Before the first primary poll, which can take long while RTT attaches: an exit
            // that a core calls after this is not left over from an earlier run.
            let mut session = shared_session.session_blocking();
            for core in &mut watched {
                core.record_start(&mut session)?;
            }
        }

        let mut primary_calls = CallBackoff::default();

        loop {
            let mut next_poll;

            {
                let mut session = shared_session.session_blocking();

                {
                    next_poll = DEFAULT_POLL_INTERVAL;
                    let mut core = session.core(self.core_id)?;
                    let memory_port = poller.memory_port(&core);
                    let return_reason =
                        self.check_core(&mut core, &mut next_poll, predicate, &mut primary_calls)?;
                    if let Some(delay) = primary_calls.delay(DEFAULT_POLL_INTERVAL) {
                        next_poll = next_poll.min(delay);
                    }

                    // Poll RTT after the halt check, so one last poll after a halt flushes
                    // messages the core printed before halting, such as a panic message.
                    let poller_result = match memory_port {
                        Some(index) => {
                            drop(core);
                            session
                                .memory_access_port(index)
                                .map_err(Into::into)
                                .and_then(|mut port| poller.poll(&mut port))
                        }
                        None => poller.poll(&mut core),
                    };

                    if let Some(reason) = return_reason {
                        return reason;
                    }
                    // The poll fails once the client stops listening.
                    if self.cancellation_token.is_cancelled() {
                        return Ok(ReturnReason::Cancelled);
                    }
                    next_poll = next_poll.min(poller_result?);
                }

                match self.poll_watched(&mut watched, &mut session, predicate)? {
                    ControlFlow::Break(reason) => return Ok(reason),
                    ControlFlow::Continue(Some(due)) => next_poll = next_poll.min(due),
                    ControlFlow::Continue(None) => {}
                }
            }

            if let Some(timeout) = timeout
                && start.elapsed() >= timeout
            {
                return Ok(ReturnReason::Timeout);
            }

            // If the polling frequency is too high, the USB connection to the probe
            // can become unstable. Hence we only poll as little as necessary.
            thread::sleep(next_poll);
        }
    }

    /// Polls the other cores that are due. Returns a reason to end the run loop, or the time
    /// until the next core is due.
    fn poll_watched<F, R>(
        &self,
        watched: &mut [WatchedCore],
        session: &mut Session,
        predicate: &mut F,
    ) -> Result<ControlFlow<ReturnReason<R>, Option<Duration>>>
    where
        F: FnMut(HaltReason, &mut Core) -> Result<Option<R>>,
    {
        let mut next_due = None::<Duration>;
        for core in watched {
            let due = match core.due_in(Instant::now()) {
                Some(due) => Some(due),
                None => match core.poll(session, predicate)? {
                    Poll::Return(output) => {
                        return Ok(ControlFlow::Break(ReturnReason::Predicate(output)));
                    }
                    Poll::Again(_) if self.cancellation_token.is_cancelled() => {
                        return Ok(ControlFlow::Break(ReturnReason::Cancelled));
                    }
                    Poll::Again(interval) => interval,
                },
            };
            if let Some(due) = due {
                next_due = Some(next_due.map_or(due, |next| next.min(due)));
            }
        }
        Ok(ControlFlow::Continue(next_due))
    }

    /// Checks the primary core for a halt, and runs the predicate on one.
    fn check_core<F, R>(
        &self,
        core: &mut Core<'_>,
        next_poll: &mut Duration,
        predicate: &mut F,
        calls: &mut CallBackoff,
    ) -> Result<Option<Result<ReturnReason<R>>>>
    where
        F: FnMut(HaltReason, &mut Core) -> Result<Option<R>>,
    {
        Ok(match core.status()? {
            CoreStatus::Halted(reason) => match predicate(reason, core) {
                Ok(Some(r)) => Some(Ok(ReturnReason::Predicate(r))),
                Err(e) => Some(Err(e)),
                Ok(None) => {
                    // Re-poll immediately if the core was halted, to speed up reading strings
                    // from semihosting. The core is not expected to be halted for other reasons.
                    *next_poll = Duration::ZERO;
                    core.run()?;
                    calls.answered();
                    None
                }
            },
            CoreStatus::Running | CoreStatus::Sleeping | CoreStatus::Unknown => {
                // Carry on
                None
            }

            CoreStatus::LockedUp => Some(Ok(ReturnReason::LockedUp)),
        })
    }
}

/// What the run loop last saw of a core other than the primary one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum WatchState {
    /// The run loop has not seen the core yet.
    Unseen,
    /// The core runs or sleeps.
    Running,
    /// The core is disabled.
    Disabled,
    /// The core is halted for a reason other than a semihosting call.
    Halted(HaltReason),
    /// The core is locked up.
    LockedUp,
}

/// What the run loop does with a core other than the primary one after a status read.
#[derive(Debug, PartialEq)]
enum WatchAction {
    /// The predicate handles the semihosting call of the halted core.
    Semihosting(HaltReason),
    /// The run loop polls the core again later.
    Wait,
}

/// A core other than the primary one, which the run loop observes with `status()` only.
///
/// Such a core ends the run loop only through a semihosting call or an error. A core that is
/// disabled, locked up, or halted for another reason is polled until it runs again.
struct WatchedCore {
    id: usize,
    state: WatchState,
    next_poll: Instant,
    calls: CallBackoff,
}

impl WatchedCore {
    fn new(id: usize, start: Instant) -> Self {
        Self {
            id,
            state: WatchState::Unseen,
            next_poll: start,
            calls: CallBackoff::default(),
        }
    }

    /// Records the state of the core when the run loop starts. A semihosting call other than an
    /// exit goes to the predicate at the first poll.
    fn record_start(&mut self, session: &mut Session) -> Result<()> {
        match session.core(self.id) {
            Ok(mut core) => _ = self.observe(core.status()?),
            Err(Error::CoreDisabled(_)) => self.enter(WatchState::Disabled),
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    /// Returns the time until the core is due, or `None` if it is due now.
    fn due_in(&self, now: Instant) -> Option<Duration> {
        (now < self.next_poll).then(|| self.next_poll - now)
    }

    /// Polls the core, and runs the predicate on a semihosting call.
    fn poll<F, R>(&mut self, session: &mut Session, predicate: &mut F) -> Result<Poll<R>>
    where
        F: FnMut(HaltReason, &mut Core) -> Result<Option<R>>,
    {
        let poll = self.check(session, predicate)?;
        if let Poll::Again(interval) = &poll {
            self.next_poll = Instant::now() + interval.unwrap_or_default();
        }
        Ok(poll)
    }

    fn check<F, R>(&mut self, session: &mut Session, predicate: &mut F) -> Result<Poll<R>>
    where
        F: FnMut(HaltReason, &mut Core) -> Result<Option<R>>,
    {
        let mut core = match session.core(self.id) {
            Ok(core) => core,
            Err(Error::CoreDisabled(_)) => {
                self.enter(WatchState::Disabled);
                // Retry on the next primary poll so a hart that leaves reset is configured
                // before it can panic.
                return Ok(Poll::Again(None));
            }
            Err(error) => return Err(error.into()),
        };

        match self.observe(core.status()?) {
            WatchAction::Wait => {
                let delay = self.calls.delay(WATCH_POLL_INTERVAL);
                Ok(Poll::Again(Some(delay.unwrap_or(WATCH_POLL_INTERVAL))))
            }
            WatchAction::Semihosting(reason) => {
                if let Some(output) = predicate(reason, &mut core)? {
                    return Ok(Poll::Return(output));
                }
                // Re-poll immediately, to speed up reading strings from semihosting.
                core.run()?;
                self.calls.answered();
                Ok(Poll::Again(Some(Duration::ZERO)))
            }
        }
    }

    /// Records the status of the core, and decides what to do with it.
    fn observe(&mut self, status: CoreStatus) -> WatchAction {
        match status {
            // An exit that the core called before the run loop started belongs to an earlier
            // run, for example one that ended on this exit. It stays stale until the core runs.
            CoreStatus::Halted(
                reason @ HaltReason::Breakpoint(BreakpointCause::Semihosting(
                    SemihostingCommand::ExitSuccess | SemihostingCommand::ExitError(_),
                )),
            ) if self.state == WatchState::Unseen || self.state == WatchState::Halted(reason) => {
                self.enter(WatchState::Halted(reason));
                WatchAction::Wait
            }
            CoreStatus::Halted(
                reason @ HaltReason::Breakpoint(BreakpointCause::Semihosting(_)),
            ) => {
                // The predicate runs the core, or ends the run loop.
                self.state = WatchState::Running;
                WatchAction::Semihosting(reason)
            }
            CoreStatus::Halted(reason) => {
                self.enter(WatchState::Halted(reason));
                WatchAction::Wait
            }
            CoreStatus::LockedUp => {
                self.enter(WatchState::LockedUp);
                WatchAction::Wait
            }
            CoreStatus::Running | CoreStatus::Sleeping | CoreStatus::Unknown => {
                self.enter(WatchState::Running);
                WatchAction::Wait
            }
        }
    }

    /// Changes the state, and logs the change.
    fn enter(&mut self, state: WatchState) {
        let previous = std::mem::replace(&mut self.state, state);
        if previous == state {
            return;
        }
        let id = self.id;
        match state {
            // A core that halts while the program runs is news. One that was already halted
            // when the run loop started, for example after an attach under reset, is not.
            WatchState::Halted(reason) if previous == WatchState::Running => tracing::warn!(
                "Core {id} halted ({reason:?}). The run goes on, and the core is polled until it runs again."
            ),
            WatchState::Halted(reason) => tracing::debug!("Core {id} is halted ({reason:?})"),
            WatchState::Disabled => tracing::debug!("Core {id} is disabled"),
            WatchState::LockedUp => tracing::debug!("Core {id} is locked up"),
            WatchState::Running => tracing::debug!("Core {id} runs"),
            WatchState::Unseen => {}
        }
    }
}

/// When a core last made a semihosting call that the predicate answered.
///
/// Firmware that made a semihosting call often makes the next one soon, so a core is polled again
/// after about as long as its last call is old. This costs a few polls per call, no more than RTT
/// output, which polls with no delay while data comes.
#[derive(Default)]
struct CallBackoff {
    last: Option<Instant>,
}

impl CallBackoff {
    fn answered(&mut self) {
        self.last = Some(Instant::now());
    }

    /// Returns the delay of the next poll, or `None` if the normal poll `interval` applies again.
    fn delay(&mut self, interval: Duration) -> Option<Duration> {
        let delay = backoff_delay(self.last?.elapsed(), interval);
        if delay.is_none() {
            self.last = None;
        }
        delay
    }
}

/// Returns the delay of the next poll of a core whose last semihosting call is `since` old, or
/// `None` if its normal poll `interval` applies again.
fn backoff_delay(since: Duration, interval: Duration) -> Option<Duration> {
    (since < interval).then(|| since.max(Duration::from_millis(1)))
}

/// The result of one poll of a [`WatchedCore`].
enum Poll<R> {
    /// The predicate ends the run loop with this output.
    Return(R),
    /// Poll again after this time, or at every poll of the primary core if `None`.
    Again(Option<Duration>),
}

pub trait RunLoopPoller {
    fn start(&mut self, core: &mut impl MemoryInterface) -> Result<()>;

    /// Returns the memory port to poll through instead of the core.
    fn memory_port(&mut self, _core: &Core) -> Option<usize> {
        None
    }

    fn poll(&mut self, core: &mut impl MemoryInterface) -> Result<Duration>;
    fn exit(&mut self, core: &mut impl MemoryInterface) -> Result<()>;
}

pub struct NoopPoller;

impl RunLoopPoller for NoopPoller {
    fn start(&mut self, _core: &mut impl MemoryInterface) -> Result<()> {
        Ok(())
    }

    fn poll(&mut self, _core: &mut impl MemoryInterface) -> Result<Duration> {
        Ok(Duration::from_secs(u64::MAX))
    }

    fn exit(&mut self, _core: &mut impl MemoryInterface) -> Result<()> {
        Ok(())
    }
}

/// Runs two pollers through the memory interface that the first one selects.
impl<A, B> RunLoopPoller for (A, B)
where
    A: RunLoopPoller,
    B: RunLoopPoller,
{
    fn start(&mut self, core: &mut impl MemoryInterface) -> Result<()> {
        self.0.start(core)?;
        self.1.start(core)
    }

    fn memory_port(&mut self, core: &Core) -> Option<usize> {
        self.0.memory_port(core)
    }

    fn poll(&mut self, core: &mut impl MemoryInterface) -> Result<Duration> {
        let next = self.0.poll(core)?;
        Ok(next.min(self.1.poll(core)?))
    }

    fn exit(&mut self, core: &mut impl MemoryInterface) -> Result<()> {
        let first = self.0.exit(core);
        let second = self.1.exit(core);
        first.and(second)
    }
}

impl<T> RunLoopPoller for Option<T>
where
    T: RunLoopPoller,
{
    fn start(&mut self, core: &mut impl MemoryInterface) -> Result<()> {
        if let Some(poller) = self {
            poller.start(core)
        } else {
            NoopPoller.start(core)
        }
    }

    fn memory_port(&mut self, core: &Core) -> Option<usize> {
        self.as_mut()?.memory_port(core)
    }

    fn poll(&mut self, core: &mut impl MemoryInterface) -> Result<Duration> {
        if let Some(poller) = self {
            poller.poll(core)
        } else {
            NoopPoller.poll(core)
        }
    }

    fn exit(&mut self, core: &mut impl MemoryInterface) -> Result<()> {
        if let Some(poller) = self {
            poller.exit(core)
        } else {
            NoopPoller.exit(core)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use probe_rs::semihosting::UnknownCommandDetails;

    const EXIT: HaltReason = HaltReason::Breakpoint(BreakpointCause::Semihosting(
        SemihostingCommand::ExitSuccess,
    ));

    const WRITE: HaltReason = HaltReason::Breakpoint(BreakpointCause::Semihosting(
        SemihostingCommand::Unknown(UnknownCommandDetails {
            operation: 0x05,
            parameter: 0,
        }),
    ));

    fn watched() -> WatchedCore {
        WatchedCore::new(1, Instant::now())
    }

    #[test]
    fn a_core_halted_at_start_is_polled_until_it_runs() {
        let mut core = watched();

        let halted = CoreStatus::Halted(HaltReason::Request);
        assert_eq!(core.observe(halted), WatchAction::Wait);
        assert_eq!(core.observe(halted), WatchAction::Wait);
        assert_eq!(core.state, WatchState::Halted(HaltReason::Request));

        assert_eq!(core.observe(CoreStatus::Running), WatchAction::Wait);
        assert_eq!(core.state, WatchState::Running);
    }

    #[test]
    fn a_core_that_halts_while_running_does_not_end_the_run() {
        let mut core = watched();
        core.observe(CoreStatus::Running);

        let breakpoint = HaltReason::Breakpoint(BreakpointCause::Software);
        assert_eq!(
            core.observe(CoreStatus::Halted(breakpoint)),
            WatchAction::Wait
        );
        assert_eq!(core.state, WatchState::Halted(breakpoint));
    }

    #[test]
    fn a_semihosting_call_goes_to_the_predicate_in_any_state() {
        for status in [
            None,
            Some(CoreStatus::Running),
            Some(CoreStatus::Halted(HaltReason::Exception)),
            Some(CoreStatus::LockedUp),
        ] {
            let mut core = watched();
            if let Some(status) = status {
                core.observe(status);
            }

            assert_eq!(
                core.observe(CoreStatus::Halted(WRITE)),
                WatchAction::Semihosting(WRITE)
            );
        }
    }

    #[test]
    fn an_exit_from_before_the_run_is_polled_until_the_core_runs() {
        let mut core = watched();

        assert_eq!(core.observe(CoreStatus::Halted(EXIT)), WatchAction::Wait);
        assert_eq!(core.state, WatchState::Halted(EXIT));
        assert_eq!(core.observe(CoreStatus::Halted(EXIT)), WatchAction::Wait);

        core.observe(CoreStatus::Running);
        assert_eq!(
            core.observe(CoreStatus::Halted(EXIT)),
            WatchAction::Semihosting(EXIT)
        );
    }

    #[test]
    fn an_exit_after_a_disabled_start_goes_to_the_predicate() {
        let mut core = watched();
        core.enter(WatchState::Disabled);

        assert_eq!(
            core.observe(CoreStatus::Halted(EXIT)),
            WatchAction::Semihosting(EXIT)
        );
    }

    #[test]
    fn the_backoff_grows_with_the_age_of_the_call() {
        let delay = |since_ms| {
            backoff_delay(Duration::from_millis(since_ms), DEFAULT_POLL_INTERVAL)
                .map(|delay| delay.as_millis())
        };

        assert_eq!(delay(0), Some(1));
        assert_eq!(delay(1), Some(1));
        assert_eq!(delay(40), Some(40));
        assert_eq!(delay(99), Some(99));
        // The normal poll interval applies again.
        assert_eq!(delay(100), None);
    }

    #[test]
    fn the_backoff_of_another_core_ends_at_its_own_interval() {
        let since = Duration::from_millis(200);

        assert_eq!(backoff_delay(since, DEFAULT_POLL_INTERVAL), None);
        assert_eq!(backoff_delay(since, WATCH_POLL_INTERVAL), Some(since));
    }

    #[test]
    fn a_locked_up_core_is_polled_until_it_runs() {
        let mut core = watched();

        assert_eq!(core.observe(CoreStatus::LockedUp), WatchAction::Wait);
        assert_eq!(core.state, WatchState::LockedUp);
        assert_eq!(core.observe(CoreStatus::Sleeping), WatchAction::Wait);
        assert_eq!(core.state, WatchState::Running);
    }
}
