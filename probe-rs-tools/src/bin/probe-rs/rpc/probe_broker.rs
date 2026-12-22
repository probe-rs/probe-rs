use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use probe_rs::probe::{DebugPort, DebugProbeInfo};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

use crate::util::devices::Devices;

/// Grants exclusive use of a probe to one waiter at a time, in the order the
/// waiters arrived.
///
/// [`ProbeBroker::acquire`] carries no deadline: a caller that no longer wants
/// a probe drops the future, which takes it out of the queue.
pub struct ProbeBroker {
    inner: Mutex<Inner>,
    devices: Arc<Devices>,
}

#[derive(Default)]
struct Inner {
    holders: HashMap<DebugPort, Holder>,
    waiters: VecDeque<Waiter>,
    next_ticket: u64,
    /// The debug ports whose user has the whole probe.
    claims: Vec<DebugPort>,
}

struct Holder {
    /// The ticket of the waiter that got the probe.
    ticket: u64,
    probe: DebugProbeInfo,
    granted: Instant,
    /// Tells a holder that is over its time limit to go. `None` before the limit.
    expire: Option<oneshot::Sender<()>>,
    /// The holder was told to go.
    leaving: bool,
}

struct Waiter {
    ticket: u64,
    /// The waiter takes any one of these.
    probes: Vec<DebugProbeInfo>,
    grant: oneshot::Sender<DebugProbeInfo>,
}

impl Inner {
    fn is_free(&self, port: &DebugPort) -> bool {
        !self.holders.contains_key(port) && !self.claims.iter().any(|claim| claim.same_probe(port))
    }

    /// Hands the free debug ports to the waiters.
    fn grant_free(&mut self) {
        for waiter in std::mem::take(&mut self.waiters) {
            let is_free = |probe: &&DebugProbeInfo| self.is_free(&probe.debug_port());
            let Some(probe) = waiter.probes.iter().find(is_free).cloned() else {
                self.waiters.push_back(waiter);
                continue;
            };
            let holder = Holder {
                ticket: waiter.ticket,
                probe: probe.clone(),
                granted: Instant::now(),
                expire: None,
                leaving: false,
            };
            self.holders.insert(probe.debug_port(), holder);
            // `Waiting` leaves the queue before it drops the receiver.
            _ = waiter.grant.send(probe);
        }
    }

    /// Tells holders over their time limit to go: for each waiter only the one that has held its
    /// probe the longest.
    fn expire_holders(&mut self) {
        let is_leaving = |(_, holder): &(&DebugPort, &Holder)| holder.leaving;
        let leaving = self.holders.iter().filter(is_leaving);
        let mut leaving = leaving.map(|(port, _)| port.clone()).collect::<Vec<_>>();

        for waiter in &self.waiters {
            let ports = waiter.probes.iter().map(DebugProbeInfo::debug_port);
            let ports = ports.collect::<Vec<_>>();
            if let Some(index) = leaving.iter().position(|port| ports.contains(port)) {
                leaving.swap_remove(index);
                continue;
            }

            let over_limit = self
                .holders
                .iter_mut()
                .filter(|(port, holder)| holder.expire.is_some() && ports.contains(port));
            if let Some((_, holder)) = over_limit.min_by_key(|(_, holder)| holder.granted)
                && let Some(expire) = holder.expire.take()
            {
                holder.leaving = true;
                _ = expire.send(());
            }
        }
    }
}

/// Exclusive use of one probe. Dropping it passes the probe to the next waiter.
pub struct ProbeLease {
    broker: Arc<ProbeBroker>,
    ticket: u64,
    probe: DebugProbeInfo,
    granted: Instant,
    time_limit: Option<JoinHandle<()>>,
}

impl Default for ProbeBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl ProbeBroker {
    /// Creates a broker without named devices.
    pub fn new() -> Self {
        Self::with_devices(Devices::default())
    }

    pub fn with_devices(devices: Devices) -> Self {
        Self {
            inner: Mutex::default(),
            devices: Arc::new(devices),
        }
    }

    /// The devices of the configuration file.
    pub fn devices(&self) -> &Arc<Devices> {
        &self.devices
    }

    /// Waits until one of `probes` is free, then takes it. Prefers the first ones.
    ///
    /// Drop the future to leave the queue.
    pub async fn acquire(self: &Arc<Self>, probes: Vec<DebugProbeInfo>) -> ProbeLease {
        let (grant, granted) = oneshot::channel();
        let ticket = {
            let mut inner = self.inner.lock();
            let ticket = inner.next_ticket;
            inner.next_ticket += 1;
            inner.waiters.push_back(Waiter {
                ticket,
                probes,
                grant,
            });
            inner.grant_free();
            inner.expire_holders();
            ticket
        };

        let mut waiting = Waiting {
            broker: self,
            ticket,
            granted,
        };
        let probe = (&mut waiting.granted)
            .await
            .expect("the broker grants a probe before it drops the waiter");
        ProbeLease {
            broker: Arc::clone(self),
            ticket,
            probe,
            granted: Instant::now(),
            time_limit: None,
        }
    }

    /// The probes that are in use. Some of them drop out of the probe list.
    pub fn probes_in_use(&self) -> Vec<DebugProbeInfo> {
        let inner = self.inner.lock();
        inner
            .holders
            .values()
            .map(|holder| holder.probe.clone())
            .collect()
    }

    fn release(&self, port: &DebugPort) {
        let mut inner = self.inner.lock();
        inner.holders.remove(port);
        inner.grant_free();
    }
}

/// Leaves the queue when it is dropped. A probe that the broker granted in the meantime goes to the
/// next waiter.
struct Waiting<'a> {
    broker: &'a ProbeBroker,
    ticket: u64,
    granted: oneshot::Receiver<DebugProbeInfo>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut inner = self.broker.inner.lock();
        inner.waiters.retain(|waiter| waiter.ticket != self.ticket);
        drop(inner);

        // Nothing is left here after `acquire` took the grant.
        if let Ok(probe) = self.granted.try_recv() {
            self.broker.release(&probe.debug_port());
        }
    }
}

impl ProbeLease {
    pub fn probe(&self) -> &DebugProbeInfo {
        &self.probe
    }

    pub fn port(&self) -> DebugPort {
        self.probe.debug_port()
    }

    /// Keeps other clients from the other debug ports of the probe. Returns `None` if another
    /// client uses one.
    pub fn claim_probe(&self) -> Option<ProbeClaim> {
        let port = self.port();
        let mut inner = self.broker.inner.lock();
        let in_use = inner
            .holders
            .keys()
            .any(|other| *other != port && other.same_probe(&port));
        if in_use {
            return None;
        }
        inner.claims.push(port.clone());
        Some(ProbeClaim {
            broker: Arc::clone(&self.broker),
            port,
        })
    }

    /// Runs `on_expired` when the lease is at least `limit` old and another client needs its
    /// probe, unless the lease was dropped before. A client that gave up before the limit does
    /// not count. If the client can take several probes, only the longest lease over its limit
    /// expires.
    pub fn set_time_limit(&mut self, limit: Duration, on_expired: impl FnOnce() + Send + 'static) {
        let expired = self.expired(limit);
        self.time_limit = Some(tokio::spawn(async move {
            expired.await;
            on_expired();
        }));
    }

    fn expired(&self, limit: Duration) -> impl Future<Output = ()> + Send + use<> {
        let broker = Arc::clone(&self.broker);
        let port = self.port();
        let ticket = self.ticket;
        let granted = self.granted;

        async move {
            sleep(limit.saturating_sub(granted.elapsed())).await;

            let (expire, expired) = oneshot::channel();
            {
                let mut inner = broker.inner.lock();
                // The next holder can have the probe already.
                if let Some(holder) = inner.holders.get_mut(&port)
                    && holder.ticket == ticket
                {
                    holder.expire = Some(expire);
                }
                inner.expire_holders();
            }
            if expired.await.is_err() {
                // The lease is gone.
                std::future::pending::<()>().await;
            }
        }
    }
}

impl Drop for ProbeLease {
    fn drop(&mut self) {
        if let Some(time_limit) = &self.time_limit {
            time_limit.abort();
        }
        self.broker.release(&self.port());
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
        inner.grant_free();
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
            .field("probe", &self.probe)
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
        let lease = timeout(Duration::ZERO, broker.acquire(vec![probe("a")])).await;
        assert!(lease.is_ok());
    }

    #[tokio::test]
    async fn busy_probe_is_not_granted_immediately() {
        let broker = Arc::new(ProbeBroker::new());
        let _lease = broker.acquire(vec![probe("a")]).await;

        let denied = timeout(Duration::ZERO, broker.acquire(vec![probe("a")])).await;
        assert!(denied.is_err());
    }

    #[tokio::test]
    async fn different_probes_do_not_block_each_other() {
        let broker = Arc::new(ProbeBroker::new());
        let _lease = broker.acquire(vec![probe("a")]).await;

        let other = timeout(Duration::ZERO, broker.acquire(vec![probe("b")])).await;
        assert!(other.is_ok());
    }

    #[tokio::test]
    async fn release_on_drop_wakes_next_waiter() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(vec![probe("a")]).await;

        let waiter = tokio::spawn({
            let broker = Arc::clone(&broker);
            async move { broker.acquire(vec![probe("a")]).await }
        });

        tokio::task::yield_now().await;
        drop(lease);

        assert!(timeout(Duration::from_secs(5), waiter).await.is_ok());
    }

    #[tokio::test]
    async fn waiters_are_served_in_order() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(vec![probe("a")]).await;

        let (order_tx, mut order_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut waiters = Vec::new();
        for id in 0..3 {
            let broker = Arc::clone(&broker);
            let order_tx = order_tx.clone();
            waiters.push(tokio::spawn(async move {
                let lease = broker.acquire(vec![probe("a")]).await;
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
        let lease = broker.acquire(vec![probe("a")]).await;

        // This waiter gives up before the probe is free.
        timeout(Duration::from_millis(10), broker.acquire(vec![probe("a")]))
            .await
            .unwrap_err();
        assert!(broker.inner.lock().waiters.is_empty());

        let waiter = tokio::spawn({
            let broker = Arc::clone(&broker);
            async move { broker.acquire(vec![probe("a")]).await }
        });
        tokio::task::yield_now().await;
        drop(lease);

        assert!(timeout(Duration::from_secs(5), waiter).await.is_ok());
    }

    const LIMIT: Duration = Duration::from_secs(60);

    #[tokio::test(start_paused = true)]
    async fn a_lease_expires_at_the_limit_while_a_client_waits() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(vec![probe("a")]).await;
        let start = Instant::now();

        tokio::select! {
            _ = broker.acquire(vec![probe("a")]) => panic!("the probe was free"),
            _ = lease.expired(LIMIT) => {}
        }

        assert_eq!(start.elapsed().as_secs(), LIMIT.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn the_time_limit_of_a_dropped_lease_does_not_touch_the_next_one() {
        let broker = Arc::new(ProbeBroker::new());
        let first = broker.acquire(vec![probe("a")]).await;
        let stale = first.expired(LIMIT);
        drop(first);
        let second = broker.acquire(vec![probe("a")]).await;
        let mut waiter = std::pin::pin!(broker.acquire(vec![probe("a")]));

        tokio::select! {
            _ = stale => panic!("the lease is gone"),
            _ = second.expired(LIMIT * 2) => {}
            _ = &mut waiter => panic!("the probe was free"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lease_over_the_limit_expires_when_a_client_arrives() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(vec![probe("a")]).await;
        let mut expired = std::pin::pin!(lease.expired(LIMIT));

        // A client that gave up before the limit, and a client of another probe.
        timeout(LIMIT / 2, broker.acquire(vec![probe("a")]))
            .await
            .unwrap_err();
        timeout(LIMIT * 2, &mut expired).await.unwrap_err();
        let _other = broker.acquire(vec![probe("b")]).await;
        timeout(LIMIT, broker.acquire(vec![probe("b")]))
            .await
            .unwrap_err();
        timeout(LIMIT, &mut expired).await.unwrap_err();

        // This client does not wait for the probe.
        timeout(Duration::ZERO, broker.acquire(vec![probe("a")]))
            .await
            .unwrap_err();
        timeout(Duration::ZERO, expired).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_limit_starts_when_the_probe_is_granted() {
        let broker = Arc::new(ProbeBroker::new());
        let first = broker.acquire(vec![probe("a")]).await;

        let mut second = std::pin::pin!(broker.acquire(vec![probe("a")]));
        timeout(LIMIT * 2, &mut second).await.unwrap_err();
        drop(first);
        let second = second.await;

        tokio::select! {
            _ = broker.acquire(vec![probe("a")]) => panic!("the probe was free"),
            _ = second.expired(LIMIT) => panic!("the time in the queue counted"),
            _ = sleep(LIMIT / 2) => {}
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_lease_does_not_expire() {
        let broker = Arc::new(ProbeBroker::new());
        let mut lease = broker.acquire(vec![probe("a")]).await;
        let (expired_tx, expired) = oneshot::channel();
        lease.set_time_limit(LIMIT, move || expired_tx.send(()).unwrap());
        drop(lease);

        let _next = broker.acquire(vec![probe("a")]).await;
        timeout(LIMIT * 2, broker.acquire(vec![probe("a")]))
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
        let lease = broker.acquire(vec![target(0)]).await;
        let claim = lease.claim_probe().expect("nobody uses the probe");

        let mut other = std::pin::pin!(broker.acquire(vec![target(1)]));
        timeout(Duration::from_millis(10), &mut other)
            .await
            .unwrap_err();
        assert!(
            timeout(Duration::ZERO, broker.acquire(vec![probe("b")]))
                .await
                .is_ok()
        );

        drop(claim);
        assert!(timeout(Duration::from_secs(5), other).await.is_ok());
    }

    #[tokio::test]
    async fn a_probe_with_another_user_cannot_be_claimed() {
        let broker = Arc::new(ProbeBroker::new());
        let lease = broker.acquire(vec![target(0)]).await;
        let other = broker.acquire(vec![target(1)]).await;
        assert!(lease.claim_probe().is_none());

        drop(other);
        assert!(lease.claim_probe().is_some());
    }

    #[tokio::test]
    async fn a_waiter_for_several_probes_gets_the_first_free_one() {
        let broker = Arc::new(ProbeBroker::new());
        let pool = || vec![probe("a"), probe("b")];
        let first = broker.acquire(pool()).await;
        let second = broker.acquire(pool()).await;
        assert_eq!(*first.probe(), probe("a"));
        assert_eq!(*second.probe(), probe("b"));

        let mut waiter = std::pin::pin!(broker.acquire(pool()));
        timeout(Duration::from_millis(10), &mut waiter)
            .await
            .unwrap_err();
        drop(second);
        let third = timeout(Duration::from_secs(5), waiter).await.unwrap();
        assert_eq!(*third.probe(), probe("b"));
    }

    #[tokio::test(start_paused = true)]
    async fn each_waiter_expires_only_the_longest_lease() {
        let broker = Arc::new(ProbeBroker::new());
        let pool = || vec![probe("a"), probe("b")];
        let b = broker.acquire(vec![probe("b")]).await;
        sleep(LIMIT / 2).await;
        let a = broker.acquire(vec![probe("a")]).await;
        let mut b_expired = std::pin::pin!(b.expired(LIMIT));
        let mut a_expired = std::pin::pin!(a.expired(LIMIT));
        timeout(LIMIT * 2, &mut b_expired).await.unwrap_err();
        timeout(LIMIT * 2, &mut a_expired).await.unwrap_err();

        let mut first = std::pin::pin!(broker.acquire(pool()));
        timeout(Duration::ZERO, &mut first).await.unwrap_err();
        timeout(Duration::ZERO, b_expired).await.unwrap();
        timeout(LIMIT, &mut a_expired).await.unwrap_err();

        let mut second = std::pin::pin!(broker.acquire(pool()));
        timeout(Duration::ZERO, &mut second).await.unwrap_err();
        timeout(Duration::ZERO, a_expired).await.unwrap();
    }
}
