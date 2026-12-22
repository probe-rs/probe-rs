use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use probe_rs::probe::{DebugPort, DebugProbeInfo};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

use crate::util::probe_config::ProbeConfigs;

/// Grants exclusive use of a probe to one waiter at a time, in the order the
/// waiters arrived.
///
/// [`ProbeBroker::acquire`] carries no deadline: a caller that no longer wants
/// the probe drops the future, which takes it out of the queue.
pub struct ProbeBroker {
    inner: Mutex<Inner>,
    /// The probe table of the configuration file.
    probe_configs: ProbeConfigs,
}

struct Inner {
    lanes: HashMap<DebugPort, Lane>,
    /// The debug ports whose user has the whole probe.
    claims: Vec<DebugPort>,
}

impl Inner {
    fn is_claimed(&self, port: &DebugPort) -> bool {
        self.claims.iter().any(|claim| claim.same_probe(port))
    }

    /// Hands the debug port to its next waiter, or marks it free if nobody wants it.
    fn pass_on(&mut self, port: &DebugPort) {
        let Some(lane) = self.lanes.get_mut(port) else {
            return;
        };

        while let Some(waiter) = lane.waiters.pop_front() {
            if waiter.grant.send(()).is_ok() {
                lane.occupied = true;
                return;
            }
        }

        self.lanes.remove(port);
    }
}

struct Lane {
    probe: DebugProbeInfo,
    occupied: bool,
    waiters: VecDeque<Waiter>,
    next_ticket: u64,
    /// Notifies the holder of the probe about each new waiter.
    arrivals: Arc<Notify>,
}

struct Waiter {
    ticket: u64,
    grant: oneshot::Sender<()>,
}

/// Exclusive use of one probe. Dropping it passes the probe to the next waiter.
pub struct ProbeLease {
    broker: Arc<ProbeBroker>,
    port: DebugPort,
    granted: Instant,
    time_limit: Option<JoinHandle<()>>,
}

impl Default for ProbeBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl ProbeBroker {
    /// Creates a broker with an empty probe table.
    pub fn new() -> Self {
        Self::new_with_config(ProbeConfigs::default())
    }

    /// Creates a broker. It gives `probe_configs` to the users of the probes.
    pub fn new_with_config(probe_configs: ProbeConfigs) -> Self {
        Self {
            inner: Mutex::new(Inner {
                lanes: HashMap::new(),
                claims: Vec::new(),
            }),
            probe_configs,
        }
    }

    /// The probe table of the configuration file.
    pub fn probe_configs(&self) -> &ProbeConfigs {
        &self.probe_configs
    }

    /// Wait until the probe is free, then take it.
    ///
    /// Drop the future to leave the queue.
    pub async fn acquire(self: &Arc<Self>, probe: &DebugProbeInfo) -> ProbeLease {
        let port = probe.debug_port();
        let (ticket, granted) = {
            let mut inner = self.inner.lock();
            let claimed = inner.is_claimed(&port);
            let lane = inner.lanes.entry(port.clone()).or_insert_with(|| Lane {
                probe: probe.clone(),
                occupied: false,
                waiters: VecDeque::new(),
                next_ticket: 0,
                arrivals: Arc::default(),
            });

            let ticket = lane.next_ticket;
            lane.next_ticket += 1;

            if !claimed && !lane.occupied && lane.waiters.is_empty() {
                lane.occupied = true;
                return self.lease(port);
            }

            let (grant, granted) = oneshot::channel();
            lane.waiters.push_back(Waiter { ticket, grant });
            lane.arrivals.notify_waiters();
            (ticket, granted)
        };

        // The guard leaves the queue if this future is dropped before the probe
        // is handed over.
        let mut guard = WaitGuard {
            broker: self,
            port: port.clone(),
            ticket,
            defused: false,
        };

        let _ = granted.await;
        guard.defused = true;

        self.lease(port)
    }

    /// The probes that are in use. Some of them drop out of the probe list.
    pub fn probes_in_use(&self) -> Vec<DebugProbeInfo> {
        let inner = self.inner.lock();
        inner
            .lanes
            .values()
            .map(|lane| lane.probe.clone())
            .collect()
    }

    fn queued(&self, port: &DebugPort) -> usize {
        self.inner
            .lock()
            .lanes
            .get(port)
            .map_or(0, |lane| lane.waiters.len())
    }

    fn lease(self: &Arc<Self>, port: DebugPort) -> ProbeLease {
        ProbeLease {
            broker: Arc::clone(self),
            port,
            granted: Instant::now(),
            time_limit: None,
        }
    }

    fn release(&self, port: &DebugPort) {
        self.inner.lock().pass_on(port);
    }
}

/// Removes a waiter that gave up. If the waiter is no longer queued, the probe
/// was already handed to it, so the lane must be passed on instead.
struct WaitGuard<'a> {
    broker: &'a Arc<ProbeBroker>,
    port: DebugPort,
    ticket: u64,
    defused: bool,
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        if self.defused {
            return;
        }

        let queued = {
            let mut inner = self.broker.inner.lock();
            let Some(lane) = inner.lanes.get_mut(&self.port) else {
                return;
            };

            let queued = lane.waiters.iter().any(|w| w.ticket == self.ticket);
            lane.waiters.retain(|w| w.ticket != self.ticket);
            if queued && !lane.occupied && lane.waiters.is_empty() {
                inner.lanes.remove(&self.port);
            }
            queued
        };

        if !queued {
            self.broker.release(&self.port);
        }
    }
}

impl ProbeLease {
    pub fn port(&self) -> &DebugPort {
        &self.port
    }

    /// Keeps other clients from the other debug ports of the probe. Returns `None` if another
    /// client uses one.
    pub fn claim_probe(&self) -> Option<ProbeClaim> {
        let mut inner = self.broker.inner.lock();
        let in_use = inner
            .lanes
            .iter()
            .any(|(port, lane)| lane.occupied && *port != self.port && port.same_probe(&self.port));
        if in_use {
            return None;
        }
        inner.claims.push(self.port.clone());
        Some(ProbeClaim {
            broker: Arc::clone(&self.broker),
            port: self.port.clone(),
        })
    }

    /// Runs `on_expired` when the lease is at least `limit` old and another client asks for the
    /// probe, unless the lease was dropped before. A client that gave up before the limit does
    /// not count.
    pub fn set_time_limit(&mut self, limit: Duration, on_expired: impl FnOnce() + Send + 'static) {
        let expired = self.expired(limit);
        self.time_limit = Some(tokio::spawn(async move {
            expired.await;
            on_expired();
        }));
    }

    fn expired(&self, limit: Duration) -> impl Future<Output = ()> + Send + use<> {
        let broker = Arc::clone(&self.broker);
        let port = self.port.clone();
        let granted = self.granted;
        // The lane exists as long as the lease does.
        let arrivals = broker.inner.lock().lanes[&port].arrivals.clone();

        async move {
            sleep(limit.saturating_sub(granted.elapsed())).await;

            // Listen before the check, so that no waiter comes in between. A client that does not
            // want to wait leaves the queue at once, so do not check the queue again.
            let arrival = arrivals.notified();
            if broker.queued(&port) == 0 {
                arrival.await;
            }
        }
    }
}

impl Drop for ProbeLease {
    fn drop(&mut self) {
        if let Some(time_limit) = &self.time_limit {
            time_limit.abort();
        }
        self.broker.release(&self.port);
    }
}

/// Exclusive use of all debug ports of a probe. Drop it before the lease.
pub struct ProbeClaim {
    broker: Arc<ProbeBroker>,
    port: DebugPort,
}

impl Drop for ProbeClaim {
    fn drop(&mut self) {
        let mut inner = self.broker.inner.lock();
        inner.claims.retain(|claim| *claim != self.port);

        let free = inner
            .lanes
            .iter()
            .filter(|(port, lane)| !lane.occupied && port.same_probe(&self.port))
            .map(|(port, _)| port.clone())
            .collect::<Vec<_>>();
        for port in free {
            inner.pass_on(&port);
        }
    }
}

impl fmt::Debug for ProbeBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProbeBroker")
    }
}

impl fmt::Debug for ProbeLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProbeLease")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use probe_rs::integration::FakeProbeFactory;
    use probe_rs::probe::ProbeTransport;
    use tokio::time::timeout;

    use super::*;

    fn probe(serial: &str) -> DebugProbeInfo {
        DebugProbeInfo::new(
            "Mock probe",
            0x1234,
            0x5678,
            Some(serial.to_owned()),
            &FakeProbeFactory,
            None,
            false,
        )
    }

    #[tokio::test]
    async fn free_probe_is_granted_immediately() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = timeout(Duration::ZERO, broker.acquire(&probe("a"))).await;
        assert!(lease.is_ok());
    }

    #[tokio::test]
    async fn busy_probe_is_not_granted_immediately() {
        let broker = Arc::new(ProbeBroker::new());
        let _lease = broker.acquire(&probe("a")).await;

        let denied = timeout(Duration::ZERO, broker.acquire(&probe("a"))).await;
        assert!(denied.is_err());
    }

    #[tokio::test]
    async fn different_probes_do_not_block_each_other() {
        let broker = Arc::new(ProbeBroker::new());
        let _lease = broker.acquire(&probe("a")).await;

        let other = timeout(Duration::ZERO, broker.acquire(&probe("b"))).await;
        assert!(other.is_ok());
    }

    #[tokio::test]
    async fn release_on_drop_wakes_next_waiter() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(&probe("a")).await;

        let waiter = tokio::spawn({
            let broker = Arc::clone(&broker);
            async move { broker.acquire(&probe("a")).await }
        });

        tokio::task::yield_now().await;
        drop(lease);

        assert!(timeout(Duration::from_secs(5), waiter).await.is_ok());
    }

    #[tokio::test]
    async fn waiters_are_served_in_order() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(&probe("a")).await;

        let (order_tx, mut order_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut waiters = Vec::new();
        for id in 0..3 {
            let broker = Arc::clone(&broker);
            let order_tx = order_tx.clone();
            waiters.push(tokio::spawn(async move {
                let lease = broker.acquire(&probe("a")).await;
                order_tx.send(id).unwrap();
                lease
            }));
            // Give each waiter time to enqueue, so the order is well defined.
            tokio::task::yield_now().await;
        }
        drop(order_tx);

        drop(lease);
        for waiter in waiters {
            let lease = timeout(Duration::from_secs(5), waiter)
                .await
                .unwrap()
                .unwrap();
            drop(lease);
        }

        let mut order = Vec::new();
        while let Some(id) = order_rx.recv().await {
            order.push(id);
        }
        assert_eq!(order, vec![0, 1, 2]);
    }

    #[tokio::test]
    async fn dropping_a_waiter_removes_it_from_the_queue() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(&probe("a")).await;

        // This waiter gives up before the probe is free.
        timeout(Duration::from_millis(10), broker.acquire(&probe("a")))
            .await
            .unwrap_err();
        assert_eq!(broker.queued(&probe("a").debug_port()), 0);

        let waiter = tokio::spawn({
            let broker = Arc::clone(&broker);
            async move { broker.acquire(&probe("a")).await }
        });
        tokio::task::yield_now().await;
        drop(lease);

        assert!(timeout(Duration::from_secs(5), waiter).await.is_ok());
    }

    const LIMIT: Duration = Duration::from_secs(60);

    #[tokio::test(start_paused = true)]
    async fn a_lease_expires_at_the_limit_while_a_client_waits() {
        let broker = Arc::new(ProbeBroker::new());
        let a = probe("a");
        let lease = broker.acquire(&a).await;
        let start = Instant::now();

        tokio::select! {
            _ = broker.acquire(&a) => panic!("the probe was free"),
            _ = lease.expired(LIMIT) => {}
        }

        assert_eq!(start.elapsed().as_secs(), LIMIT.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_over_the_limit_expires_when_a_client_arrives() {
        let broker = Arc::new(ProbeBroker::new());
        let a = probe("a");
        let lease = broker.acquire(&a).await;
        let mut expired = std::pin::pin!(lease.expired(LIMIT));

        // A client that gave up before the limit, and a client of another probe.
        timeout(LIMIT / 2, broker.acquire(&probe("a")))
            .await
            .unwrap_err();
        timeout(LIMIT * 2, &mut expired).await.unwrap_err();
        let _other = broker.acquire(&probe("b")).await;
        timeout(LIMIT, broker.acquire(&probe("b")))
            .await
            .unwrap_err();
        timeout(LIMIT, &mut expired).await.unwrap_err();

        // This client does not wait for the probe.
        timeout(Duration::ZERO, broker.acquire(&probe("a")))
            .await
            .unwrap_err();
        timeout(Duration::ZERO, expired).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_limit_starts_when_the_probe_is_granted() {
        let broker = Arc::new(ProbeBroker::new());
        let first = broker.acquire(&probe("a")).await;

        let a = probe("a");
        let mut second = std::pin::pin!(broker.acquire(&a));
        timeout(LIMIT * 2, &mut second).await.unwrap_err();
        drop(first);
        let second = second.await;

        tokio::select! {
            _ = broker.acquire(&a) => panic!("the probe was free"),
            _ = second.expired(LIMIT) => panic!("the time in the queue counted"),
            _ = sleep(LIMIT / 2) => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_lease_does_not_expire() {
        let broker = Arc::new(ProbeBroker::new());
        let mut lease = broker.acquire(&probe("a")).await;
        let (expired_tx, expired) = oneshot::channel();
        lease.set_time_limit(LIMIT, move || expired_tx.send(()).unwrap());
        drop(lease);

        let _next = broker.acquire(&probe("a")).await;
        timeout(LIMIT * 2, broker.acquire(&probe("a")))
            .await
            .unwrap_err();

        assert!(expired.await.is_err());
    }

    /// A target of a probe that connects to several targets.
    fn target(interface: u8) -> DebugProbeInfo {
        let mut probe = probe("a");
        let ProbeTransport::Usb(usb) = &mut probe.transport else {
            unreachable!()
        };
        usb.target_interface = Some(interface);
        probe
    }

    #[tokio::test]
    async fn a_claim_keeps_others_from_the_other_targets_of_the_probe() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(&target(0)).await;
        let claim = lease.claim_probe().expect("nobody uses the probe");

        let other_target = target(1);
        let mut other = std::pin::pin!(broker.acquire(&other_target));
        timeout(Duration::from_millis(10), &mut other)
            .await
            .unwrap_err();
        assert!(
            timeout(Duration::ZERO, broker.acquire(&probe("b")))
                .await
                .is_ok()
        );

        drop(claim);
        assert!(timeout(Duration::from_secs(5), other).await.is_ok());
    }

    #[tokio::test]
    async fn a_probe_with_another_user_cannot_be_claimed() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(&target(0)).await;
        let other = broker.acquire(&target(1)).await;
        assert!(lease.claim_probe().is_none());

        drop(other);
        assert!(lease.claim_probe().is_some());
    }
}
