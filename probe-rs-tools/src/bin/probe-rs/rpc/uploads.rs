//! The files that the client of a server uploaded.

use std::{collections::HashMap, io::Write as _, path::Path, sync::Arc};

use anyhow::Context as _;
use parking_lot::Mutex;
use probe_rs_rpc::{Key, TempFileHandle};
use tempfile::NamedTempFile;

/// A file that the client uploaded.
struct Upload {
    file: NamedTempFile,
    size: u64,
}

/// The files that the client uploaded and did not remove. The clones share them.
#[derive(Clone)]
pub struct Uploads {
    files: Arc<Mutex<HashMap<Key<TempFileHandle>, Upload>>>,
    /// The most bytes that all files together can have.
    pub max_size: u64,
    pub max_count: usize,
}

impl Uploads {
    pub fn new() -> Self {
        Self {
            files: Arc::new(Mutex::new(HashMap::new())),
            max_size: u64::MAX,
            max_count: usize::MAX,
        }
    }

    /// Keeps `file` until the client removes it or disconnects.
    pub fn add(&self, file: NamedTempFile) -> anyhow::Result<Key<TempFileHandle>> {
        let mut files = self.files.lock();
        if files.len() >= self.max_count {
            anyhow::bail!(
                "The client has as many uploaded files as the `max_uploads` of the server, which \
                is {}",
                self.max_count
            );
        }
        let key = Key::new();
        files.insert(key, Upload { file, size: 0 });
        Ok(key)
    }

    /// Appends `data` to an uploaded file.
    pub fn append(&self, key: Key<TempFileHandle>, data: &[u8]) -> anyhow::Result<()> {
        let mut files = self.files.lock();
        let used: u64 = files.values().map(|upload| upload.size).sum();
        let upload = files
            .get_mut(&key)
            .context("The uploaded file does not exist")?;

        let size = data.len() as u64;
        if used + size > self.max_size {
            anyhow::bail!(
                "The uploaded files need more than the `max_upload_size` of the server, which is \
                {} bytes",
                self.max_size
            );
        }

        // A failed write can still use disk space.
        upload.size += size;
        upload
            .file
            .write_all(data)
            .context("Failed to write temporary file")
    }

    /// Deletes an uploaded file. The server refuses its path from now on.
    pub fn remove(&self, key: Key<TempFileHandle>) -> anyhow::Result<()> {
        let upload = self.files.lock().remove(&key);
        upload
            .context("The uploaded file does not exist")?
            .file
            .close()
            .context("Failed to delete temporary file")
    }

    /// Returns `true` if the client uploaded the file at `path` and did not remove it.
    pub fn contains(&self, path: &str) -> bool {
        self.files
            .lock()
            .values()
            .any(|upload| upload.file.path() == Path::new(path))
    }
}
