use std::fs::{DirBuilder, File, TryLockError};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io;
use std::path::{Path, PathBuf};

use probe_rs::probe::{DebugProbeInfo, DebugProbeSelector};

/// Gives each probe to one client at a time.
///
/// The locks are file locks, because the drivers of some probes let two users open the same probe.
/// The OS releases the locks of a process that ends.
#[derive(Debug, Clone)]
pub struct ProbeLocks {
    dir: PathBuf,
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
}

impl ProbeLocks {
    /// Uses the lock files in `dir`. The clients must share it.
    #[cfg(any(test, feature = "remote"))]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Takes `probe` or its target. Returns `None` if another client uses it.
    pub fn try_lock(
        &self,
        probe: &DebugProbeInfo,
        scope: LockScope,
    ) -> io::Result<Option<ProbeLock>> {
        // The OS can clean up a temporary folder that nobody used for some days.
        create_private_dir(&self.dir)?;
        let mut files = Vec::new();
        #[cfg(unix)]
        files.push(lock_dir(&self.dir)?);

        let target = probe.target_selector();
        let mut whole_probe = target.clone();
        if let DebugProbeSelector::Usb(usb) = &mut whole_probe {
            usb.interface = None;
        }

        let probe = self.open("probe", &whole_probe)?;
        match scope {
            LockScope::Probe => {
                if !is_locked(probe.try_lock())? {
                    return Ok(None);
                }
            }
            LockScope::Target => {
                let target = self.open("target", &target)?;
                if !is_locked(probe.try_lock_shared())? || !is_locked(target.try_lock())? {
                    return Ok(None);
                }
                files.push(target);
            }
        }
        files.push(probe);
        Ok(Some(ProbeLock { _files: files }))
    }

    fn open(&self, kind: &str, selector: &DebugProbeSelector) -> io::Result<File> {
        let mut hasher = DefaultHasher::new();
        selector.hash(&mut hasher);
        File::create(self.dir.join(format!("{kind}-{:016x}", hasher.finish())))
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

/// Keeps `systemd-tmpfiles` from a cleanup of `dir`. The lock is shared, so that the server and
/// each client that uses a probe can hold one.
#[cfg(unix)]
pub fn lock_dir(dir: &Path) -> io::Result<File> {
    let dir = File::open(dir)?;
    dir.lock_shared()?;
    Ok(dir)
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
        Self { _files: Vec::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use probe_rs::integration::FakeProbeFactory;
    use probe_rs::probe::ProbeTransport;

    fn target(interface: u8) -> DebugProbeInfo {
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
        probe
    }

    #[cfg(unix)]
    #[test]
    fn a_cleanup_skips_the_folder_while_a_probe_is_in_use() {
        let temp_dir = tempfile::tempdir().unwrap();
        let dir = temp_dir.path().join("locks");
        let locks = ProbeLocks::new(&dir);
        let lock = |interface| {
            locks
                .try_lock(&target(interface), LockScope::Target)
                .unwrap()
        };
        // `systemd-tmpfiles` skips a folder that it cannot lock.
        let is_skipped = || {
            let result = File::open(&dir).unwrap().try_lock();
            matches!(result, Err(TryLockError::WouldBlock))
        };

        let first = lock(0);
        let second = lock(1);
        assert!(first.is_some() && second.is_some());
        drop(first);
        assert!(is_skipped());
        drop(second);
        assert!(!is_skipped());

        std::fs::remove_dir_all(&dir).unwrap();
        let _lock = lock(0);
        assert!(is_skipped());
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
}
