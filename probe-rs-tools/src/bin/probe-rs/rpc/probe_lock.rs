use std::fs::{File, TryLockError, create_dir_all};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io;
use std::path::PathBuf;

use probe_rs::probe::DebugProbeInfo;

/// Gives each probe to one client at a time.
///
/// The locks are file locks, because the drivers of some probes let two users open the same probe.
/// The OS releases the locks of a process that ends.
#[derive(Debug, Clone)]
pub struct ProbeLocks {
    dir: PathBuf,
}

/// Exclusive use of one probe. Dropping it makes the probe free.
pub struct ProbeLock {
    /// `None` if there are no other clients.
    _file: Option<File>,
}

impl ProbeLocks {
    /// Uses the lock files in `dir`. The clients must share it.
    #[cfg(any(test, feature = "remote"))]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Takes the probe. Returns `None` if another client uses it.
    pub fn try_lock(&self, probe: &DebugProbeInfo) -> io::Result<Option<ProbeLock>> {
        let mut hasher = DefaultHasher::new();
        probe.target_selector().hash(&mut hasher);
        // The OS can clean up a temporary folder that nobody used for some days.
        create_dir_all(&self.dir)?;
        let file = File::create(self.dir.join(format!("{:016x}", hasher.finish())))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(ProbeLock { _file: Some(file) })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

impl ProbeLock {
    /// The lock of a client that shares the probes with nobody.
    pub fn unshared() -> Self {
        Self { _file: None }
    }
}
