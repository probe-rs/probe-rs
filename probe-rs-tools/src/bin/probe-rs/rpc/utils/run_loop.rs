use tokio_util::sync::CancellationToken;

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use anyhow::Result;
use probe_rs::{
    BreakpointCause, Core, CoreStatus, CoreType, Error, HaltReason, MemoryInterface, Session,
    VectorCatchCondition, semihosting::SemihostingCommand,
};

use crate::rpc::SessionState;
use crate::rpc::utils::semihosting::SemihostingHandler;
use probe_rs_rpc::host_calls::HostReply;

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

impl VectorCatchConfig {
    /// Returns whether any catch is on.
    fn any(&self) -> bool {
        self.catch_hardfault || self.catch_reset || self.catch_svc || self.catch_hlt
    }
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

/// Interval between the tries of an RTT down write to a full channel.
pub(crate) const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Interval between status polls of a core.
const CORE_POLL_INTERVAL: Duration = Duration::from_millis(250);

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

    /// Attaches to RTT and runs the firmware until it exits or can no longer continue.
    ///
    /// The run loop resumes [`Self::core_id`], and polls RTT through it. After that it treats
    /// every core alike:
    /// * A semihosting call goes to the predicate.
    /// * An exception goes to the predicate. A lockup ends the run loop.
    /// * A core that halts for another reason, or is disabled, is polled until it runs again.
    ///   When no core can run, the predicate gets the halt of the core that halted last.
    ///
    /// The firmware can reset or turn off a core other than [`Self::core_id`], so a core that does
    /// not answer a poll counts as disabled.
    ///
    /// A halt that a core is in when the run loop starts is left over from the reset or from an
    /// earlier run. The run loop polls the core until it runs. Any other error ends the run loop.
    ///
    /// Upon halt the predicate is invoked with the halt reason:
    /// * If the predicate returns `Ok(Some(r))` the run loop returns `Ok(ReturnReason::Predicate(r))`.
    /// * If the predicate returns `Ok(None)` the run loop will continue running the core that halted.
    ///   If the predicate started a host call with `host`, the core stays halted until the reply.
    ///   The session is not locked meanwhile, so other requests can use it, and the run loop keeps
    ///   polling RTT and the other cores. A reply goes into the core only if it is still halted at
    ///   the same call. A core that waits counts as running. The run loop polls it too, and drops
    ///   the call if the core left it.
    /// * If the predicate returns `Err(e)` the run loop will return `Err(e)`.
    ///
    /// When the run loop ends with a call pending, the call fails and its core runs, if it is still
    /// at the call.
    ///
    /// The function will also return on timeout with `Ok(ReturnReason::Timeout)` or if the user presses CTRL + C with `Ok(ReturnReason::Cancelled)`.
    pub fn run_until<F, R>(
        &mut self,
        shared_session: &SessionState<'_>,
        vector_catch: VectorCatchConfig,
        mut poller: impl RunLoopPoller,
        timeout: Option<Duration>,
        host: &mut SemihostingHandler<'_>,
        mut predicate: F,
    ) -> Result<ReturnReason<R>>
    where
        F: FnMut(HaltReason, &mut Core<'_>, &mut SemihostingHandler<'_>) -> Result<Option<R>>,
    {
        let mut handler = Handler {
            host,
            predicate: &mut predicate,
            answered: Duration::ZERO,
        };
        let result = self.do_run_until(
            shared_session,
            vector_catch,
            &mut poller,
            timeout,
            &mut handler,
        );

        // Clean up run loop
        let mut session = shared_session.session_blocking();
        // Always clean up after RTT but don't overwrite the original result.
        let memory_port = session
            .core(self.core_id)
            .map(|core| poller.memory_port(&core));
        let poller_exit_result = match memory_port {
            Ok(Some(index)) => session
                .memory_access_port(index)
                .map_err(Into::into)
                .and_then(|mut port| poller.exit(&mut port)),
            Ok(None) => session
                .core(self.core_id)
                .map_err(Into::into)
                .and_then(|mut core| poller.exit(&mut core)),
            // A disabled core cannot reach RTT.
            Err(Error::CoreDisabled(_)) => Ok(()),
            Err(error) => Err(error.into()),
        };
        if result.is_ok() {
            // If the result is Ok, we return the potential error during cleanup.
            poller_exit_result?;
        }

        result
    }

    fn do_run_until<R>(
        &mut self,
        shared_session: &SessionState<'_>,
        vector_catch: VectorCatchConfig,
        poller: &mut impl RunLoopPoller,
        timeout: Option<Duration>,
        handler: &mut Handler<'_, '_, R>,
    ) -> Result<ReturnReason<R>> {
        let mut cores = Cores::new(shared_session, self.core_id, vector_catch);
        {
            let mut session = shared_session.session_blocking();
            // Before the first poll, which can take long while RTT attaches: a halt that a core
            // enters after this is not left over from an earlier run.
            cores.record_start(&mut session)?;
            cores.start(&mut session, self.core_id)?;
        }

        let result = self.poll_until_end(shared_session, &mut cores, poller, timeout, handler);
        cores.end_calls(&mut shared_session.session_blocking(), handler.host);
        result
    }

    /// Polls the cores and RTT until there is a reason to end the run loop.
    fn poll_until_end<R>(
        &self,
        shared_session: &SessionState<'_>,
        cores: &mut Cores,
        poller: &mut impl RunLoopPoller,
        timeout: Option<Duration>,
        handler: &mut Handler<'_, '_, R>,
    ) -> Result<ReturnReason<R>> {
        let start = Instant::now();
        // `None` while the poller wants no poll.
        let mut next_rtt_poll = Some(start);
        let mut deadline = timeout.map(|timeout| Deadline::new(start, timeout));
        let mut reply = None;

        loop {
            let waited = cores.cores.iter().any(WatchedCore::is_waiting);
            {
                let mut session = shared_session.session_blocking();

                let end = self.poll_cores(cores, &mut session, handler, &mut reply)?;

                // Poll RTT after the halt checks, so one last poll after the end flushes
                // messages that the firmware printed before it stopped, such as a panic message.
                if end.is_some() || next_rtt_poll.is_some_and(|due| Instant::now() >= due) {
                    let delay = self.poll_rtt(&mut session, poller);
                    if let Some(reason) = end {
                        return Ok(reason);
                    }
                    // The poll fails once the client stops listening.
                    if self.cancellation_token.is_cancelled() {
                        return Ok(ReturnReason::Cancelled);
                    }
                    next_rtt_poll = Instant::now().checked_add(delay?);
                }
            }

            let answered = std::mem::take(&mut handler.answered);
            if let Some(deadline) = &mut deadline
                && deadline.check(Instant::now(), waited, answered)
            {
                return Ok(ReturnReason::Timeout);
            }

            // If the polling frequency is too high, the USB connection to the probe
            // can become unstable. Hence we only poll as little as necessary. A reply ends the
            // wait early.
            let next = cores.next_poll(next_rtt_poll);
            let wait = next.saturating_duration_since(Instant::now());
            reply = handler.host.wait(wait);
        }
    }

    /// Polls the cores that are due. Returns a reason to end the run loop.
    fn poll_cores<R>(
        &self,
        cores: &mut Cores,
        session: &mut Session,
        handler: &mut Handler<'_, '_, R>,
        reply: &mut Option<(usize, HostReply)>,
    ) -> Result<Option<ReturnReason<R>>> {
        let end = match cores.poll(session, handler, reply)? {
            ControlFlow::Break(reason) => Some(reason),
            ControlFlow::Continue(()) if self.cancellation_token.is_cancelled() => {
                Some(ReturnReason::Cancelled)
            }
            ControlFlow::Continue(()) => None,
        };
        Ok(end)
    }

    /// Polls RTT through [`Self::core_id`]. Returns the time until the next poll.
    fn poll_rtt(&self, session: &mut Session, poller: &mut impl RunLoopPoller) -> Result<Duration> {
        let mut core = match session.core(self.core_id) {
            Ok(core) => core,
            // RTT waits until the core can be reached again.
            Err(Error::CoreDisabled(_)) => return Ok(CORE_POLL_INTERVAL),
            Err(error) => return Err(error.into()),
        };
        match poller.memory_port(&core) {
            Some(index) => {
                drop(core);
                session
                    .memory_access_port(index)
                    .map_err(Into::into)
                    .and_then(|mut port| poller.poll(&mut port))
            }
            None => poller.poll(&mut core),
        }
    }
}

/// The vector catches of a core.
fn vector_catches(
    config: VectorCatchConfig,
    catch_reset: bool,
) -> [(bool, VectorCatchCondition); 4] {
    [
        (config.catch_hardfault, VectorCatchCondition::HardFault),
        (catch_reset, VectorCatchCondition::CoreReset),
        (config.catch_svc, VectorCatchCondition::Svc),
        (config.catch_hlt, VectorCatchCondition::Hlt),
    ]
}

/// Sets the vector catches of a halted core.
fn set_vector_catches(
    core: &mut Core<'_>,
    catches: [(bool, VectorCatchCondition); 4],
) -> Result<(), Error> {
    for (enabled, condition) in catches {
        let result = if enabled {
            core.enable_vector_catch(condition)
        } else {
            core.disable_vector_catch(condition)
        };
        match result {
            Ok(_) | Err(Error::NotImplemented(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Sets the vector catches of the core that the run loop starts, with the reset catch.
fn set_started_catches(core: &mut Core<'_>, vector_catch: VectorCatchConfig) -> Result<()> {
    if !core.core_halted()? {
        core.halt(Duration::from_millis(100))?;
    }

    // For ARMv7-A/R and ARMv8-A cores: if we're at the reset vector (PC = 0), step
    // past it first. This happens after reset_and_halt - enabling the reset catch
    // while at the reset vector causes an immediate halt.
    if vector_catch.catch_reset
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

    let catches = vector_catches(vector_catch, vector_catch.catch_reset);
    if let Err(error) = set_vector_catches(core, catches) {
        tracing::error!("Failed to set the vector catches: {error:?}");
    }
    Ok(())
}

/// The run loop's view of every core.
struct Cores {
    cores: Vec<WatchedCore>,
    vector_catch: VectorCatchConfig,
}

impl Cores {
    fn new(
        shared_session: &SessionState<'_>,
        started: usize,
        vector_catch: VectorCatchConfig,
    ) -> Self {
        let start = Instant::now();
        let core_count = shared_session.session_blocking().target().cores.len();
        let needs_vector_catch = vector_catch.any();
        let cores = (0..core_count)
            .map(|id| {
                let mut core = WatchedCore::new(id, id == started, start);
                // The started core gets its catches when it starts.
                if needs_vector_catch && !core.started {
                    core.catches = Catches::Pending;
                }
                core
            })
            .collect();
        Self {
            cores,
            vector_catch,
        }
    }

    /// Records the state of each core when the run loop starts.
    fn record_start(&mut self, session: &mut Session) -> Result<()> {
        for core in &mut self.cores {
            core.record_start(session)?;
        }
        Ok(())
    }

    /// Sets the vector catches of `core_id`, and runs it.
    fn start(&mut self, session: &mut Session, core_id: usize) -> Result<()> {
        let mut core = session.core(core_id)?;
        if core.status()? == CoreStatus::LockedUp {
            // Only a reset takes the core out of a lockup. Until then the lockup is stale, and the
            // core gets the catches of the other cores once it runs.
            if self.vector_catch.any() {
                self.cores[core_id].catches = Catches::Pending;
            }
            return Ok(());
        }
        if self.vector_catch.any() {
            set_started_catches(&mut core, self.vector_catch)?;
        }

        if core.core_halted()? {
            core.run()?;
        }
        self.cores[core_id].enter(WatchState::Running);
        Ok(())
    }

    /// Polls the cores that are due, and the one that `reply` belongs to. Returns a reason to end
    /// the run loop.
    fn poll<R>(
        &mut self,
        session: &mut Session,
        handler: &mut Handler<'_, '_, R>,
        reply: &mut Option<(usize, HostReply)>,
    ) -> Result<ControlFlow<ReturnReason<R>>> {
        for core in &mut self.cores {
            let core_reply = take_reply(reply, core.id);
            if core_reply.is_none() && !core.is_due(Instant::now()) {
                continue;
            }
            if let Poll::Return(reason) =
                core.poll(session, self.vector_catch, handler, core_reply)?
            {
                return Ok(ControlFlow::Break(reason));
            }
        }

        if !self.cores.iter().all(WatchedCore::is_stopped) {
            return Ok(ControlFlow::Continue(()));
        }
        // The firmware cannot continue. The predicate gets the halt of the core that halted last.
        // Without a halt during the run, the cores are as they were at the start.
        let Some((id, reason)) = self
            .cores
            .iter()
            .filter_map(|core| match core.state {
                WatchState::Halted(reason) => Some((core.halted_at?, core.id, reason)),
                _ => None,
            })
            .max_by_key(|(halted_at, ..)| *halted_at)
            .map(|(_, id, reason)| (id, reason))
        else {
            return Ok(ControlFlow::Continue(()));
        };
        if !self.confirm_stopped(session)? {
            return Ok(ControlFlow::Continue(()));
        }
        let mut core = session.core(id)?;
        let flow = match self.cores[id].on_halt(reason, &mut core, handler)? {
            Poll::Return(reason) => ControlFlow::Break(reason),
            Poll::Again(_) | Poll::Waiting => ControlFlow::Continue(()),
        };
        Ok(flow)
    }

    /// Fails the host call of each core that still waits, and runs the core. A core that left the
    /// call, for example after a reset by another request, does not get the result, and does not
    /// run if someone else halted it.
    fn end_calls(&self, session: &mut Session, host: &mut SemihostingHandler<'_>) {
        for core in &self.cores {
            let WatchState::Waiting(halt) = core.state else {
                continue;
            };
            if let Err(error) = end_call(session, host, core.id, halt) {
                tracing::warn!(
                    "Failed to end the semihosting call of core {}: {error:?}",
                    core.id
                );
            }
        }
    }

    /// Reads the status of every core again, because a state can be a poll interval old. Returns
    /// whether every core is still stopped. A core that is not is polled at once.
    fn confirm_stopped(&mut self, session: &mut Session) -> Result<bool> {
        let mut stopped = true;
        for core in &mut self.cores {
            let status = match read_status(session, core.id) {
                Ok(status) => Some(status),
                Err(Error::CoreDisabled(_)) => None,
                Err(error) if core.started => return Err(error.into()),
                Err(_) => None,
            };
            if !core.is_still_stopped(status) {
                core.next_poll = Some(Instant::now());
                stopped = false;
            }
        }
        Ok(stopped)
    }

    /// Returns when the run loop polls next: when the next core with an interval is due, or RTT
    /// at `next_rtt_poll`. A core that is polled at every pass does not set the pace.
    fn next_poll(&self, next_rtt_poll: Option<Instant>) -> Instant {
        self.cores
            .iter()
            .filter_map(|core| core.next_poll)
            .chain(next_rtt_poll)
            .min()
            .unwrap_or_else(|| Instant::now() + CORE_POLL_INTERVAL)
    }
}

fn read_status(session: &mut Session, core_id: usize) -> Result<CoreStatus, Error> {
    let mut core = session.core(core_id)?;
    core.status()
}

/// Fails the host call of a core, and runs the core if it is still at the call.
fn end_call(
    session: &mut Session,
    host: &mut SemihostingHandler<'_>,
    core_id: usize,
    halt: HostCallHalt,
) -> Result<()> {
    let mut core = session.core(core_id)?;
    let status = core.status()?;
    if !halt.is_current(status, &mut core)? {
        host.forget(core_id);
        return Ok(());
    }
    host.abort_pending(&mut core)?;
    core.run()?;
    Ok(())
}

/// The deadline of the run loop.
///
/// The clock stops while a core is halted for a semihosting call. A slow file system or network must
/// not use up the time of a test, but a test that hangs while it prints still times out.
struct Deadline {
    at: Instant,
    checked: Instant,
}

impl Deadline {
    fn new(start: Instant, timeout: Duration) -> Self {
        Self {
            at: start + timeout,
            checked: start,
        }
    }

    /// Returns whether the deadline passed. The time since the last check does not count if a core
    /// `waited` for a host call. Otherwise the time that the predicate took, `answered`, does not
    /// count.
    fn check(&mut self, now: Instant, waited: bool, answered: Duration) -> bool {
        self.at += if waited { now - self.checked } else { answered };
        self.checked = now;
        now >= self.at
    }
}

/// Answers the halts of the run loop: the predicate decides, and `host` makes the host calls.
struct Handler<'a, 'h, R> {
    host: &'a mut SemihostingHandler<'h>,
    predicate: &'a mut Predicate<'a, R>,
    /// How long the predicate took for the halts since the last check of the [`Deadline`].
    answered: Duration,
}

type Predicate<'a, R> =
    dyn FnMut(HaltReason, &mut Core<'_>, &mut SemihostingHandler<'_>) -> Result<Option<R>> + 'a;

/// The halt of a core that waits for the reply to a host call.
#[derive(Clone, Copy, Debug, PartialEq)]
struct HostCallHalt {
    reason: HaltReason,
    pc: u64,
}

impl HostCallHalt {
    fn read(reason: HaltReason, core: &mut Core<'_>) -> Result<Self> {
        Ok(Self {
            reason,
            pc: core.read_core_reg(core.program_counter())?,
        })
    }

    /// Returns `true` if the core still waits at the same call.
    fn is_current(&self, status: CoreStatus, core: &mut Core<'_>) -> Result<bool> {
        Ok(status == CoreStatus::Halted(self.reason)
            && self.pc == core.read_core_reg::<u64>(core.program_counter())?)
    }
}

/// Takes `reply` if it belongs to `core_id`.
fn take_reply(reply: &mut Option<(usize, HostReply)>, core_id: usize) -> Option<HostReply> {
    reply
        .take_if(|(id, _)| *id == core_id)
        .map(|(_, reply)| reply)
}

/// What the run loop last saw of a core.
#[derive(Clone, Copy, Debug, PartialEq)]
enum WatchState {
    /// The run loop has not seen the core yet.
    Unseen,
    /// The core runs or sleeps.
    Running,
    /// The core is disabled, or does not answer.
    Disabled,
    /// The core is halted for a reason other than a semihosting call.
    Halted(HaltReason),
    /// The core was locked up when the run loop started.
    LockedUp,
    /// The core waits for the reply to a host call.
    Waiting(HostCallHalt),
}

/// What the run loop does with a core after a status read.
#[derive(Debug, PartialEq)]
enum WatchAction {
    /// The predicate handles the halt: a semihosting call or an exception.
    Predicate(HaltReason),
    /// The core locked up, which ends the run loop.
    LockedUp,
    /// The run loop polls the core again later.
    Wait,
}

/// The vector catches of a core other than the started one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Catches {
    /// The run loop has nothing to set.
    Done,
    /// The catches wait until the core can be reached.
    Pending,
    /// The run loop asked the core to halt for the catches, and did not resume it yet.
    Halting,
}

/// A core of the run loop, which it observes with `status()`.
///
/// A core ends the run loop through a semihosting call, an exception or a lockup, and the started
/// core also through an error. A core that is disabled, or halted for another reason, is polled
/// until it runs again.
struct WatchedCore {
    id: usize,
    /// Whether the run loop started this core, and polls RTT through it.
    started: bool,
    state: WatchState,
    /// When the core halted while the run loop ran. `None` for a halt from before the start.
    halted_at: Option<Instant>,
    /// When the core is due. `None` polls it at every pass of the run loop.
    next_poll: Option<Instant>,
    calls: CallBackoff,
    catches: Catches,
}

impl WatchedCore {
    fn new(id: usize, started: bool, start: Instant) -> Self {
        Self {
            id,
            started,
            state: WatchState::Unseen,
            halted_at: None,
            next_poll: Some(start),
            calls: CallBackoff::default(),
            catches: Catches::Done,
        }
    }

    /// Records the state of the core when the run loop starts. A semihosting call other than an
    /// exit goes to the predicate at the first poll.
    fn record_start(&mut self, session: &mut Session) -> Result<()> {
        match read_status(session, self.id) {
            Ok(status) => _ = self.observe(status),
            Err(error) => _ = self.on_unreachable(error)?,
        }
        Ok(())
    }

    /// Records that the core cannot be reached. Returns the time until the next poll, or `None` to
    /// poll at every pass of the run loop.
    fn on_unreachable(&mut self, error: Error) -> Result<Option<Duration>> {
        let interval = match error {
            // Retry at every pass of the run loop, so a hart that leaves reset is configured
            // before it can panic.
            Error::CoreDisabled(_) => None,
            error if self.started => return Err(error.into()),
            error => {
                tracing::debug!("Core {} does not answer: {error:?}", self.id);
                Some(CORE_POLL_INTERVAL)
            }
        };
        self.enter(WatchState::Disabled);
        Ok(interval)
    }

    /// Returns whether the core is due for a poll.
    fn is_due(&self, now: Instant) -> bool {
        self.next_poll.is_none_or(|next_poll| now >= next_poll)
    }

    fn is_waiting(&self) -> bool {
        matches!(self.state, WatchState::Waiting(_))
    }

    /// Returns whether the core cannot run. A core that waits for a host call runs on after the
    /// reply.
    fn is_stopped(&self) -> bool {
        matches!(
            self.state,
            WatchState::Halted(_) | WatchState::Disabled | WatchState::LockedUp
        )
    }

    /// Returns whether `status` (`None` for a disabled core) is the stop that the core is in. Any
    /// other status needs a poll, which can also end the run loop, for example on a new lockup.
    fn is_still_stopped(&self, status: Option<CoreStatus>) -> bool {
        match (self.state, status) {
            (WatchState::Disabled, None) | (WatchState::LockedUp, Some(CoreStatus::LockedUp)) => {
                true
            }
            (WatchState::Halted(cached), Some(CoreStatus::Halted(reason))) => cached == reason,
            _ => false,
        }
    }

    /// Polls the core, runs the predicate on a semihosting call or an exception, and continues its
    /// host call.
    fn poll<R>(
        &mut self,
        session: &mut Session,
        vector_catch: VectorCatchConfig,
        handler: &mut Handler<'_, '_, R>,
        reply: Option<HostReply>,
    ) -> Result<Poll<R>> {
        let poll = self.check(session, vector_catch, handler, reply)?;
        match &poll {
            Poll::Again(interval) => {
                self.next_poll = interval.map(|interval| Instant::now() + interval);
            }
            // The reply wakes the run loop. The poll finds a core that left the call, for example
            // after a reset.
            Poll::Waiting => self.next_poll = Some(Instant::now() + CORE_POLL_INTERVAL),
            Poll::Return(_) => {}
        }
        Ok(poll)
    }

    fn check<R>(
        &mut self,
        session: &mut Session,
        vector_catch: VectorCatchConfig,
        handler: &mut Handler<'_, '_, R>,
        reply: Option<HostReply>,
    ) -> Result<Poll<R>> {
        let (mut core, status) = match self.reach(session, vector_catch) {
            Ok(reached) => reached,
            Err(error) => {
                if self.is_waiting() {
                    let left_call = matches!(error, Error::CoreDisabled(_));
                    if !left_call && !self.started && reply.is_none() {
                        // The core can still be at the call. Without the call, the next poll would
                        // send it to the client again.
                        tracing::debug!("Core {} does not answer: {error:?}", self.id);
                        return Ok(Poll::Waiting);
                    }
                    handler.host.forget(self.id);
                }
                return Ok(Poll::Again(self.on_unreachable(error)?));
            }
        };

        if let WatchState::Waiting(halt) = self.state {
            if halt.is_current(status, &mut core)? {
                let Some(reply) = reply else {
                    return Ok(Poll::Waiting);
                };
                handler.host.on_reply(reply, &mut core)?;
                return self.run_or_wait(halt.reason, &mut core, handler.host);
            }
            // Stale data must not go into firmware that restarted during the call.
            tracing::warn!("Core {} left a semihosting call during the call.", self.id);
            handler.host.forget(self.id);
            self.enter(WatchState::Running);
        }

        match self.observe(status) {
            WatchAction::Wait => {
                let delay = self.calls.delay(CORE_POLL_INTERVAL);
                Ok(Poll::Again(Some(delay.unwrap_or(CORE_POLL_INTERVAL))))
            }
            WatchAction::LockedUp => Ok(Poll::Return(ReturnReason::LockedUp)),
            WatchAction::Predicate(reason) => self.on_halt(reason, &mut core, handler),
        }
    }

    /// Reads the status of the core, after it sets the vector catches that wait for it.
    fn reach<'s>(
        &mut self,
        session: &'s mut Session,
        vector_catch: VectorCatchConfig,
    ) -> Result<(Core<'s>, CoreStatus), Error> {
        let mut core = session.core(self.id)?;
        if self.catches == Catches::Done {
            let status = core.status()?;
            return Ok((core, status));
        }

        let result = self.set_catches(&mut core, vector_catch);
        let status = core.status()?;
        if let Err(error) = result {
            if self.is_own_halt(status) {
                tracing::debug!("Failed to resume core {}: {error:?}", self.id);
            } else {
                tracing::warn!(
                    "Failed to set the vector catches of core {}: {error:?}",
                    self.id
                );
                self.catches = Catches::Done;
            }
        }
        Ok((core, status))
    }

    /// Sets the vector catches. The core must be halted for this. A core that runs is resumed after
    /// it, and one that is halted stays so: the run loop does not start it. A locked-up core is left
    /// alone until a reset.
    fn set_catches(
        &mut self,
        core: &mut Core<'_>,
        vector_catch: VectorCatchConfig,
    ) -> Result<(), Error> {
        let status = core.status()?;
        if status == CoreStatus::LockedUp {
            return Ok(());
        }
        if !status.is_halted() {
            self.catches = Catches::Halting;
            if let Err(error) = core.halt(Duration::from_millis(100)) {
                // The halt request stays until the core halts. Take it back, so the core does not
                // halt later for no reason.
                _ = core.run();
                return Err(error);
            }
        }
        let result = set_vector_catches(core, vector_catches(vector_catch, false));
        // The core can halt by itself before the halt request, for example on a semihosting call.
        // Then it stays halted for its poll.
        let status = core.status()?;
        if self.is_own_halt(status) {
            core.run()?;
        }
        self.catches = Catches::Done;
        result
    }

    /// Returns whether the core is in the halt that the run loop asked for. [`Core::run`] steps
    /// first, so a resume that failed can leave a step as the reason.
    fn is_own_halt(&self, status: CoreStatus) -> bool {
        self.catches == Catches::Halting
            && matches!(
                status,
                CoreStatus::Halted(HaltReason::Request | HaltReason::Step)
            )
    }

    /// Runs the predicate on a halt.
    fn on_halt<R>(
        &mut self,
        reason: HaltReason,
        core: &mut Core<'_>,
        handler: &mut Handler<'_, '_, R>,
    ) -> Result<Poll<R>> {
        let seen = Instant::now();
        let poll = match (handler.predicate)(reason, core, handler.host)? {
            Some(output) => Poll::Return(ReturnReason::Predicate(output)),
            None => self.run_or_wait(reason, core, handler.host)?,
        };
        handler.answered += seen.elapsed();
        Ok(poll)
    }

    /// Runs the core, which is halted for `reason`, if it does not wait for a host call.
    fn run_or_wait<R>(
        &mut self,
        reason: HaltReason,
        core: &mut Core<'_>,
        host: &SemihostingHandler<'_>,
    ) -> Result<Poll<R>> {
        if host.is_waiting(self.id) {
            if !self.is_waiting() {
                self.enter(WatchState::Waiting(HostCallHalt::read(reason, core)?));
            }
            return Ok(Poll::Waiting);
        }
        core.run()?;
        self.calls.answered();
        if self.is_waiting() {
            self.enter(WatchState::Running);
        }
        // Re-poll immediately, to speed up reading strings from semihosting.
        Ok(Poll::Again(Some(Duration::ZERO)))
    }

    /// Records the status of the core, and decides what to do with it.
    fn observe(&mut self, status: CoreStatus) -> WatchAction {
        match status {
            // An exit or an exception that the core was in before the run loop started belongs to
            // an earlier run, for example one that ended on this exit, or to the reset. It stays
            // stale until the core runs.
            CoreStatus::Halted(
                reason @ (HaltReason::Exception
                | HaltReason::Breakpoint(BreakpointCause::Semihosting(
                    SemihostingCommand::ExitSuccess | SemihostingCommand::ExitError(_),
                ))),
            ) if self.state == WatchState::Unseen || self.state == WatchState::Halted(reason) => {
                self.enter(WatchState::Halted(reason));
                WatchAction::Wait
            }
            CoreStatus::Halted(
                reason @ (HaltReason::Exception
                | HaltReason::Breakpoint(BreakpointCause::Semihosting(_))),
            ) => {
                // The predicate runs the core, or ends the run loop.
                self.enter(WatchState::Running);
                WatchAction::Predicate(reason)
            }
            CoreStatus::Halted(reason) => {
                if self.state != WatchState::Unseen && self.state != WatchState::Halted(reason) {
                    self.halted_at = Some(Instant::now());
                }
                self.enter(WatchState::Halted(reason));
                WatchAction::Wait
            }
            CoreStatus::LockedUp
                if self.state == WatchState::Unseen || self.state == WatchState::LockedUp =>
            {
                self.enter(WatchState::LockedUp);
                WatchAction::Wait
            }
            CoreStatus::LockedUp => WatchAction::LockedUp,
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
        if !matches!(state, WatchState::Halted(_)) {
            self.halted_at = None;
        }
        let id = self.id;
        match state {
            // A core that halts while the program runs is news. One that was already halted
            // when the run loop started, for example after an attach under reset, is not.
            WatchState::Halted(reason) if previous == WatchState::Running => tracing::warn!(
                "Core {id} halted ({reason:?}). The run goes on while another core can run, and the core is polled until it runs again."
            ),
            WatchState::Halted(reason) => tracing::debug!("Core {id} is halted ({reason:?})"),
            WatchState::Disabled => tracing::debug!("Core {id} is disabled"),
            WatchState::LockedUp => tracing::debug!("Core {id} is locked up"),
            WatchState::Running => tracing::debug!("Core {id} runs"),
            WatchState::Unseen | WatchState::Waiting(_) => {}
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
    /// The run loop ends for this reason.
    Return(ReturnReason<R>),
    /// Poll again after this time, or at every pass of the run loop if `None`.
    Again(Option<Duration>),
    /// The core waits for the reply to a host call.
    Waiting,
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
        WatchedCore::new(1, false, Instant::now())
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
                WatchAction::Predicate(WRITE)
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
            WatchAction::Predicate(EXIT)
        );
    }

    #[test]
    fn an_exit_after_a_disabled_start_goes_to_the_predicate() {
        let mut core = watched();
        core.enter(WatchState::Disabled);

        assert_eq!(
            core.observe(CoreStatus::Halted(EXIT)),
            WatchAction::Predicate(EXIT)
        );
    }

    #[test]
    fn the_backoff_grows_with_the_age_of_the_call() {
        let delay = |since_ms| {
            backoff_delay(Duration::from_millis(since_ms), CORE_POLL_INTERVAL)
                .map(|delay| delay.as_millis())
        };

        assert_eq!(delay(0), Some(1));
        assert_eq!(delay(1), Some(1));
        assert_eq!(delay(40), Some(40));
        assert_eq!(delay(249), Some(249));
        // The normal poll interval applies again.
        assert_eq!(delay(250), None);
    }

    #[test]
    fn a_core_locked_up_at_start_is_polled_until_it_runs() {
        let mut core = watched();

        assert_eq!(core.observe(CoreStatus::LockedUp), WatchAction::Wait);
        assert_eq!(core.state, WatchState::LockedUp);
        assert_eq!(core.observe(CoreStatus::LockedUp), WatchAction::Wait);
        assert_eq!(core.observe(CoreStatus::Sleeping), WatchAction::Wait);
        assert_eq!(core.state, WatchState::Running);
    }

    #[test]
    fn a_lockup_while_running_ends_the_run() {
        let mut core = watched();
        core.observe(CoreStatus::Running);

        assert_eq!(core.observe(CoreStatus::LockedUp), WatchAction::LockedUp);
    }

    /// A RISC-V hart that is halted after a reset reports an exception.
    #[test]
    fn an_exception_from_before_the_run_is_polled_until_the_core_runs() {
        let mut core = watched();
        let exception = CoreStatus::Halted(HaltReason::Exception);

        assert_eq!(core.observe(exception), WatchAction::Wait);
        assert_eq!(core.observe(exception), WatchAction::Wait);

        core.observe(CoreStatus::Running);
        assert_eq!(
            core.observe(exception),
            WatchAction::Predicate(HaltReason::Exception)
        );
    }

    #[test]
    fn only_a_halt_during_the_run_has_a_halt_time() {
        let mut core = watched();
        core.observe(CoreStatus::Halted(HaltReason::Request));
        assert!(core.halted_at.is_none());
        assert!(core.is_stopped());

        core.observe(CoreStatus::Running);
        assert!(!core.is_stopped());
        core.observe(CoreStatus::Halted(HaltReason::Request));
        assert!(core.halted_at.is_some());
        assert!(core.is_stopped());

        core.observe(CoreStatus::Running);
        assert!(core.halted_at.is_none());
    }

    #[test]
    fn a_disabled_core_is_stopped() {
        let mut core = watched();
        core.enter(WatchState::Disabled);

        assert!(core.is_stopped());
    }

    /// A stale exit stays the stop of its core, so the run can end on another core's halt.
    #[test]
    fn a_stale_exit_is_still_stopped() {
        let mut core = watched();
        core.observe(CoreStatus::Halted(EXIT));

        assert!(core.is_still_stopped(Some(CoreStatus::Halted(EXIT))));
    }

    #[test]
    fn a_new_status_is_not_still_stopped() {
        let mut core = watched();
        core.observe(CoreStatus::Running);
        core.observe(CoreStatus::Halted(HaltReason::Request));

        assert!(core.is_still_stopped(Some(CoreStatus::Halted(HaltReason::Request))));
        assert!(!core.is_still_stopped(Some(CoreStatus::Halted(HaltReason::Exception))));
        assert!(!core.is_still_stopped(Some(CoreStatus::Halted(WRITE))));
        assert!(!core.is_still_stopped(Some(CoreStatus::LockedUp)));
        assert!(!core.is_still_stopped(Some(CoreStatus::Running)));
        assert!(!core.is_still_stopped(None));

        core.enter(WatchState::Disabled);
        assert!(core.is_still_stopped(None));
        assert!(!core.is_still_stopped(Some(CoreStatus::LockedUp)));
    }

    const CALL: HostCallHalt = HostCallHalt {
        reason: WRITE,
        pc: 0x100,
    };

    #[test]
    fn a_core_that_waits_for_a_host_call_is_not_stopped() {
        let mut core = watched();
        core.enter(WatchState::Waiting(CALL));

        assert!(!core.is_stopped());
        assert!(!core.is_still_stopped(Some(CoreStatus::Halted(WRITE))));
    }

    #[test]
    fn a_core_polled_at_every_pass_does_not_set_the_pace() {
        let now = Instant::now();
        let mut every_pass = watched();
        every_pass.next_poll = None;
        let polled = WatchedCore::new(1, false, now + CORE_POLL_INTERVAL);
        let cores = Cores {
            cores: vec![every_pass, polled],
            vector_catch: VectorCatchConfig::default(),
        };

        assert_eq!(cores.next_poll(None), now + CORE_POLL_INTERVAL);
        let rtt = now + Duration::from_millis(10);
        assert_eq!(cores.next_poll(Some(rtt)), rtt);
    }

    #[test]
    fn the_clock_stops_while_a_core_waits() {
        let ms = Duration::from_millis;
        let start = Instant::now();
        let mut deadline = Deadline::new(start, ms(1000));

        assert!(!deadline.check(start + ms(500), false, ms(0)));
        // The calls that other cores make during a wait do not count twice.
        assert!(!deadline.check(start + ms(5000), true, ms(50)));
        assert!(!deadline.check(start + ms(5499), false, ms(0)));
        assert!(deadline.check(start + ms(5500), false, ms(0)));
    }

    #[test]
    fn calls_answered_at_once_stop_the_clock() {
        let ms = Duration::from_millis;
        let start = Instant::now();
        let mut deadline = Deadline::new(start, ms(1000));

        assert!(!deadline.check(start + ms(1049), false, ms(50)));
        assert!(deadline.check(start + ms(1050), false, ms(0)));
    }

    #[test]
    fn a_core_that_does_not_answer_is_polled_until_it_runs() {
        let mut core = watched();
        core.observe(CoreStatus::Running);

        let interval = core.on_unreachable(Error::Timeout).unwrap();
        assert_eq!(interval, Some(CORE_POLL_INTERVAL));
        assert!(core.is_stopped());

        assert_eq!(core.observe(CoreStatus::Running), WatchAction::Wait);
        assert_eq!(core.state, WatchState::Running);
    }

    #[test]
    fn an_error_on_the_started_core_ends_the_run() {
        let mut core = WatchedCore::new(0, true, Instant::now());

        assert!(core.on_unreachable(Error::Timeout).is_err());
    }

    #[test]
    fn only_a_halt_that_the_run_loop_asked_for_is_its_own() {
        let mut core = watched();
        core.catches = Catches::Pending;
        assert!(!core.is_own_halt(CoreStatus::Halted(HaltReason::Request)));

        core.catches = Catches::Halting;
        assert!(core.is_own_halt(CoreStatus::Halted(HaltReason::Request)));
        assert!(core.is_own_halt(CoreStatus::Halted(HaltReason::Step)));
        assert!(!core.is_own_halt(CoreStatus::Halted(WRITE)));
    }
}
