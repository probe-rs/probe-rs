//! Client upload cache for remote RPC sessions.
//!
//! The cache keeps the last upload of each source file. Changed bytes at the
//! same path produce a new upload, which replaces the old one on the server.
//! So a session that rebuilds a binary many times does not fill the disk of
//! the server.

use probe_rs_rpc::{
    Key, TempFileHandle,
    file::{ServerPath, TempFile},
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

/// SHA-256 digest of a local file's contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContentHash([u8; 32]);

impl ContentHash {
    pub fn from_bytes(data: &[u8]) -> Self {
        let digest = Sha256::digest(data);
        Self(digest.into())
    }
}

/// A resolved local upload: canonical path, content identity, and the path
/// the RPC server should read (remote temp path, or the local path in-process).
///
/// The remote path is valid until the same file is resolved with other contents.
/// After that, the server refuses it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedUpload {
    pub canonical_path: PathBuf,
    pub content_hash: ContentHash,
    pub remote_path: ServerPath,
}

impl ResolvedUpload {
    pub fn server_path(&self) -> &ServerPath {
        &self.remote_path
    }
}

#[derive(Debug)]
struct CachedUpload {
    content_hash: ContentHash,
    path: ServerPath,
    key: Key<TempFileHandle>,
}

/// The last upload of each source file of one connection, by canonical path.
#[derive(Debug, Default)]
pub(crate) struct UploadCache {
    entries: HashMap<PathBuf, CachedUpload>,
}

impl UploadCache {
    pub(crate) fn lookup(
        &self,
        canonical_path: &Path,
        content_hash: ContentHash,
    ) -> Option<ServerPath> {
        self.entries
            .get(canonical_path)
            .filter(|upload| upload.content_hash == content_hash)
            .map(|upload| upload.path.clone())
    }

    /// Records a successful upload. Returns the upload that it replaces, which the caller must
    /// remove from the server.
    #[must_use]
    pub(crate) fn insert(
        &mut self,
        canonical_path: PathBuf,
        content_hash: ContentHash,
        file: TempFile,
    ) -> Option<Key<TempFileHandle>> {
        let upload = CachedUpload {
            content_hash,
            path: ServerPath::new(file.path),
            key: file.key,
        };
        let replaced = self.entries.insert(canonical_path, upload)?;
        Some(replaced.key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(bytes: &[u8]) -> ContentHash {
        ContentHash::from_bytes(bytes)
    }

    fn temp_file(path: &str) -> TempFile {
        TempFile {
            path: path.to_owned(),
            key: Key::new(),
        }
    }

    #[test]
    fn changed_content_replaces_the_upload() {
        let mut cache = UploadCache::default();
        let path = PathBuf::from("/tmp/firmware.elf");
        let v1 = temp_file("/remote/v1");
        let v1_key = v1.key;

        assert_eq!(cache.insert(path.clone(), hash(b"v1"), v1), None);
        assert_eq!(
            cache.lookup(&path, hash(b"v1")),
            Some(ServerPath::new("/remote/v1"))
        );
        assert_eq!(cache.lookup(&path, hash(b"v2")), None);

        let replaced = cache.insert(path.clone(), hash(b"v2"), temp_file("/remote/v2"));
        assert_eq!(replaced, Some(v1_key));
        assert_eq!(cache.lookup(&path, hash(b"v1")), None);
        assert_eq!(
            cache.lookup(&path, hash(b"v2")),
            Some(ServerPath::new("/remote/v2"))
        );
    }

    #[test]
    fn identical_content_at_different_paths_is_tracked_separately() {
        let mut cache = UploadCache::default();
        let elf = PathBuf::from("/tmp/firmware.elf");
        let copy = PathBuf::from("/tmp/copy.elf");

        assert_eq!(
            cache.insert(elf.clone(), hash(b"elf"), temp_file("/remote/elf")),
            None
        );

        assert_eq!(
            cache.lookup(&elf, hash(b"elf")),
            Some(ServerPath::new("/remote/elf"))
        );
        assert_eq!(cache.lookup(&copy, hash(b"elf")), None);
    }
}
