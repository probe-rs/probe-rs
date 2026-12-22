use std::fs::{self, DirBuilder, File, TryLockError};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use probe_rs::probe::DebugPort;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

/// How long a user leaves a target to others after the time limit. The other clients try every
/// second, and the process of the user can need 5 s to release the target.
const COOLDOWN: Duration = Duration::from_secs(7);

/// Gives each probe to one client at a time.
///
/// The locks are file locks, because the drivers of some probes let two users open the same probe.
/// The OS releases the locks of a process that ends.
#[derive(Debug, Clone)]
pub struct ProbeLocks {
    dir: PathBuf,
    time_limit: Option<(TimeLimit, CancellationToken)>,
}

/// How long the connections of a user can keep a target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeLimit {
    pub user: String,
    pub max: Duration,
}

#[derive(Debug, Clone, Copy)]
pub enum LockScope {
    /// The connection to one target. Other clients can use the other targets of the probe.
    Target,
    /// The probe with all its targets.
    Probe,
}

/// Exclusive use of one probe or target. Dropping it makes the probe free.
pub struct ProbeLock {
    /// Empty if there are no other clients.
    _files: Vec<File>,
    /// Stops the time limit when it drops.
    _held: Option<Sender<()>>,
}

impl ProbeLocks {
    /// Uses the lock files in `dir`. The clients must share it.
    #[cfg(any(test, feature = "remote"))]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            time_limit: None,
        }
    }

    /// Cancels `expired` when the client has kept a target for the time in `limit`.
    #[cfg(any(test, feature = "remote"))]
    pub fn with_time_limit(mut self, limit: TimeLimit, expired: CancellationToken) -> Self {
        self.time_limit = Some((limit, expired));
        self
    }

    /// Takes the probe or target of `port`. Returns `None` if another client uses it.
    pub fn try_lock(&self, port: &DebugPort, scope: LockScope) -> io::Result<Option<ProbeLock>> {
        // The OS can clean up a temporary folder that nobody used for some days.
        create_private_dir(&self.dir)?;

        let probe = self.open("probe", &port.whole_probe())?;
        let mut held = None;
        let files = match scope {
            LockScope::Probe => {
                if !is_locked(probe.try_lock())? {
                    return Ok(None);
                }
                vec![probe]
            }
            LockScope::Target => {
                let target = self.open("target", port)?;
                if !is_locked(probe.try_lock_shared())? || !is_locked(target.try_lock())? {
                    return Ok(None);
                }
                if let Some((limit, expired)) = &self.time_limit {
                    let marker = self.path("expired", port);
                    if limit.is_cooling_down(&marker) {
                        return Ok(None);
                    }
                    held = Some(limit.start(marker, expired.clone()));
                }
                vec![target, probe]
            }
        };
        Ok(Some(ProbeLock {
            _files: files,
            _held: held,
        }))
    }

    fn open(&self, kind: &str, port: &DebugPort) -> io::Result<File> {
        File::create(self.path(kind, port))
    }

    fn path(&self, kind: &str, port: &DebugPort) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        port.hash(&mut hasher);
        self.dir.join(format!("{kind}-{:016x}", hasher.finish()))
    }
}

impl TimeLimit {
    /// Whether the user was the last one over the time limit, and that was a short time ago.
    fn is_cooling_down(&self, marker: &Path) -> bool {
        let age = fs::metadata(marker).and_then(|marker| marker.modified());
        age.is_ok_and(|expired| expired.elapsed().is_ok_and(|age| age < COOLDOWN))
            && fs::read_to_string(marker).is_ok_and(|user| user == self.user)
    }

    /// Runs until the returned sender drops.
    fn start(&self, marker: PathBuf, expired: CancellationToken) -> Sender<()> {
        let (held, dropped) = channel();
        let Self { user, max } = self.clone();
        std::thread::spawn(move || {
            if dropped.recv_timeout(max) == Err(RecvTimeoutError::Timeout) {
                if let Err(error) = fs::write(marker, user) {
                    tracing::warn!("Failed to note the time limit of the probe: {error}");
                }
                expired.cancel();
            }
        });
        held
    }
}

/// Creates `dir` if it is missing. On Unix, other users have no access, so they cannot take the
/// locks.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn is_locked(result: Result<(), TryLockError>) -> io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

impl ProbeLock {
    /// The lock of a client that shares the probes with nobody.
    pub fn unshared() -> Self {
        Self {
            _files: Vec::new(),
            _held: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use probe_rs::integration::FakeProbeFactory;
    use probe_rs::probe::{DebugProbeInfo, ProbeTransport};

    fn target(interface: u8) -> DebugPort {
        let serial_number = Some("A".to_owned());
        let factory = &FakeProbeFactory;
        let mut probe = DebugProbeInfo::new(
            "Probe",
            1,
            2,
            serial_number,
            factory,
            Some(interface),
            false,
        );
        let ProbeTransport::Usb(usb) = &mut probe.transport else {
            unreachable!()
        };
        usb.target_interface = Some(interface);
        probe.debug_port()
    }

    #[test]
    fn a_lock_of_the_probe_excludes_the_users_of_all_targets() {
        let dir = tempfile::tempdir().unwrap();
        let locks = ProbeLocks::new(dir.path());
        let lock = |interface, scope| locks.try_lock(&target(interface), scope).unwrap();

        let first = lock(0, LockScope::Target);
        let second = lock(1, LockScope::Target);
        assert!(first.is_some() && second.is_some());
        assert!(lock(1, LockScope::Target).is_none());

        drop(first);
        assert!(lock(0, LockScope::Probe).is_none());
        drop(second);
        let probe = lock(0, LockScope::Probe);
        assert!(probe.is_some());
        assert!(lock(1, LockScope::Target).is_none());
    }

    #[test]
    fn a_user_over_the_time_limit_leaves_the_target_to_others() {
        let dir = tempfile::tempdir().unwrap();
        let expired = CancellationToken::new();
        let locks = |user: &str, max| {
            let user = user.to_owned();
            ProbeLocks::new(dir.path()).with_time_limit(TimeLimit { user, max }, expired.clone())
        };
        let lock = |locks: ProbeLocks, interface| {
            let lock = locks.try_lock(&target(interface), LockScope::Target);
            lock.unwrap()
        };

        let held = lock(locks("a", Duration::ZERO), 0);
        assert!(held.is_some());
        while !expired.is_cancelled() {
            std::thread::yield_now();
        }
        drop(held);

        let long = Duration::from_secs(600);
        assert!(lock(locks("a", long), 0).is_none());
        assert!(lock(locks("a", long), 1).is_some());
        assert!(lock(locks("b", long), 0).is_some());
    }
}
