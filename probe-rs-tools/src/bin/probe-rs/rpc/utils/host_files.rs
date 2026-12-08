//! The host side of semihosting: the files and sockets that the user mapped.
//!
//! The firmware of the target is not trusted. A request opens only what the mappings of the user
//! allow.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    net::TcpStream,
    path::{Component, Path, PathBuf},
};

use crate::rpc::utils::semihosting_mappings::{HostTarget, Mappings};

/// A semihosting open mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// `r`
    Read,
    /// `r+`
    ReadUpdate,
    /// `w`
    Write,
    /// `w+`
    WriteUpdate,
    /// `a`
    Append,
    /// `a+`
    AppendUpdate,
}

/// A request to the host side.
#[derive(Debug)]
pub enum HostRequest {
    Open { path: String, mode: OpenMode },
    Close { handle: u32 },
    Read { handle: u32, len: u32 },
    Write { handle: u32, bytes: Vec<u8> },
    Seek { handle: u32, pos: u32 },
    FileLength { handle: u32 },
}

/// The value of a [`HostRequest`].
#[derive(Debug, PartialEq, Eq)]
pub enum HostValue {
    Opened { handle: u32 },
    Done,
    Read(Vec<u8>),
    Written(u32),
    Length(u64),
}

/// Why a [`HostRequest`] failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostError {
    NotMapped,
    BadHandle,
    NotFound,
    PermissionDenied,
    AlreadyExists,
    IsADirectory,
    InvalidInput,
    Interrupted,
    Other,
}

impl From<io::Error> for HostError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            io::ErrorKind::IsADirectory => Self::IsADirectory,
            io::ErrorKind::InvalidInput => Self::InvalidInput,
            io::ErrorKind::Interrupted => Self::Interrupted,
            _ => Self::Other,
        }
    }
}

enum Handle {
    File(File),
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Handle {
    fn stream(&mut self) -> &mut dyn ReadWrite {
        match self {
            Self::File(file) => file,
            Self::Tcp(stream) => stream,
            #[cfg(unix)]
            Self::Unix(stream) => stream,
        }
    }

    fn file(&mut self) -> io::Result<&mut File> {
        match self {
            Self::File(file) => Ok(file),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "only a file supports this operation",
            )),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::File(_) => "file",
            Self::Tcp(_) => "TCP stream",
            #[cfg(unix)]
            Self::Unix(_) => "UNIX stream",
        }
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// The files and sockets of one monitor or test call.
pub struct HandleTable {
    mappings: Mappings,
    handles: HashMap<u32, Handle>,
    next_handle: u32,
}

impl HandleTable {
    pub fn new(mappings: Mappings) -> Self {
        Self {
            mappings,
            handles: HashMap::new(),
            next_handle: 1,
        }
    }

    /// Runs a request. Logs why it fails.
    pub fn run(&mut self, request: HostRequest) -> Result<HostValue, HostError> {
        match request {
            HostRequest::Open { path, mode } => self.open(&path, mode),
            HostRequest::Close { handle } => match self.handles.remove(&handle) {
                Some(_) => Ok(HostValue::Done),
                None => Err(not_open("close", handle)),
            },
            HostRequest::Read { handle, len } => self.on_handle("read from", handle, |entry| {
                let mut buf = vec![0; len as usize];
                let read = entry.stream().read(&mut buf)?;
                buf.truncate(read);
                Ok(HostValue::Read(buf))
            }),
            HostRequest::Write { handle, bytes } => self.on_handle("write to", handle, |entry| {
                let written = entry.stream().write(&bytes)?;
                Ok(HostValue::Written(written as u32))
            }),
            HostRequest::Seek { handle, pos } => self.on_handle("seek in", handle, |entry| {
                let file = entry.file()?;
                file.seek(SeekFrom::Start(pos as u64))?;
                Ok(HostValue::Done)
            }),
            HostRequest::FileLength { handle } => {
                self.on_handle("read the length of", handle, |entry| {
                    let file = entry.file()?;
                    Ok(HostValue::Length(file.metadata()?.len()))
                })
            }
        }
    }

    /// Runs `operation` on an open handle. Logs the I/O error before it becomes a [`HostError`].
    fn on_handle(
        &mut self,
        action: &str,
        handle: u32,
        operation: impl FnOnce(&mut Handle) -> io::Result<HostValue>,
    ) -> Result<HostValue, HostError> {
        let Some(entry) = self.handles.get_mut(&handle) else {
            return Err(not_open(action, handle));
        };
        let kind = entry.kind();
        operation(entry).map_err(|error| {
            tracing::warn!(
                "The target wanted to {action} the {kind} with host handle {handle}, \
                but it failed: {error}"
            );
            HostError::from(error)
        })
    }

    fn open(&mut self, path: &str, mode: OpenMode) -> Result<HostValue, HostError> {
        let Some(target) = self.mappings.resolve(path) else {
            tracing::warn!("The target wanted to open {path:?}, which no mapping allows.");
            return Err(HostError::NotMapped);
        };

        let handle = open_target(target, mode).map_err(|error| {
            tracing::warn!("The target wanted to open {path:?}, but it failed: {error}");
            HostError::from(error)
        })?;

        let id = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(id, handle);
        Ok(HostValue::Opened { handle: id })
    }
}

fn not_open(action: &str, handle: u32) -> HostError {
    tracing::warn!("The target wanted to {action} host handle {handle}, which is not open.");
    HostError::BadHandle
}

fn open_target(target: HostTarget, mode: OpenMode) -> io::Result<Handle> {
    Ok(match target {
        HostTarget::File(path) => Handle::File(open_options(mode).open(path)?),
        HostTarget::Beneath { root, path } => Handle::File(open_beneath(&root, &path, mode)?),
        HostTarget::Tcp(address) => Handle::Tcp(TcpStream::connect(address)?),
        #[cfg(unix)]
        HostTarget::Unix(path) => Handle::Unix(std::os::unix::net::UnixStream::connect(path)?),
        #[cfg(not(unix))]
        HostTarget::Unix(_) => return Err(io::Error::from(io::ErrorKind::Unsupported)),
    })
}

fn open_options(mode: OpenMode) -> std::fs::OpenOptions {
    let mut options = File::options();
    match mode {
        OpenMode::Read => options.read(true),
        OpenMode::ReadUpdate => options.read(true).write(true),
        OpenMode::Write => options.write(true).truncate(true).create(true),
        OpenMode::WriteUpdate => options.read(true).write(true).truncate(true).create(true),
        OpenMode::Append => options.append(true).create(true),
        OpenMode::AppendUpdate => options.read(true).append(true).create(true),
    };
    options
}

/// Opens a regular file beneath `root`.
fn open_beneath(root: &Path, path: &str, mode: OpenMode) -> io::Result<File> {
    let path = resolve_beneath(root, path)?;

    let file = open_options(mode).open(path)?;
    // `resolve_beneath` checked the path, but another process can replace the file before the open.
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }

    Ok(file)
}

/// Returns the path of `path` beneath `root`. A symbolic link cannot lead out of `root`.
///
/// The open comes after this check, and `w` truncates at the open, so the check cannot use the open
/// file. Semihosting has no call that creates a link or renames a file, so the target cannot change
/// a link between the check and the open.
fn resolve_beneath(root: &Path, path: &str) -> io::Result<PathBuf> {
    let root = root.canonicalize()?;

    let mut resolved = root.clone();
    for component in Path::new(path).components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the path leaves the root",
            ));
        };
        resolved.push(name);

        match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                // This also refuses a dangling link, which an open could use to create a file
                // outside of the root.
                resolved = resolved.canonicalize()?;
                if !resolved.starts_with(&root) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "a symbolic link leaves the root",
                    ));
                }
            }
            Ok(_) => {}
            // A new file. The open fails if a parent directory is missing.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    // Opening a device can have an effect before the open file can be checked. For example, a
    // serial port can reset a board.
    match std::fs::metadata(&resolved) {
        Ok(metadata) if !metadata.is_file() => Err(io::Error::other("not a regular file")),
        Ok(_) => Ok(resolved),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(resolved),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod test {
    use probe_rs_rpc::semihosting_options::SemihostingOptions;

    use super::*;

    const CONTENTS: &[u8] = b"0123456789";

    fn table_for(root: &Path) -> HandleTable {
        let mut options = SemihostingOptions::new();
        options
            .add_file_prefix("in/".to_owned(), format!("{}/", root.display()))
            .unwrap();
        HandleTable::new(Mappings::new(&options).unwrap())
    }

    fn open(table: &mut HandleTable, path: &str, mode: OpenMode) -> Result<u32, HostError> {
        match table.run(HostRequest::Open {
            path: path.to_owned(),
            mode,
        })? {
            HostValue::Opened { handle } => Ok(handle),
            _ => panic!("open returned another value"),
        }
    }

    #[test]
    fn a_file_works_through_requests() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut table = table_for(dir.path());

        let handle = open(&mut table, "in/file.txt", OpenMode::WriteUpdate).unwrap();
        assert_eq!(
            table.run(HostRequest::Write {
                handle,
                bytes: CONTENTS.to_vec()
            }),
            Ok(HostValue::Written(10))
        );
        assert_eq!(
            table.run(HostRequest::FileLength { handle }),
            Ok(HostValue::Length(10))
        );
        assert_eq!(
            table.run(HostRequest::Seek { handle, pos: 8 }),
            Ok(HostValue::Done)
        );
        assert_eq!(
            table.run(HostRequest::Read { handle, len: 100 }),
            Ok(HostValue::Read(b"89".to_vec()))
        );
        assert_eq!(
            table.run(HostRequest::Close { handle }),
            Ok(HostValue::Done)
        );
        assert_eq!(
            table.run(HostRequest::Close { handle }),
            Err(HostError::BadHandle)
        );
    }

    #[test]
    fn an_unmapped_path_fails() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut table = table_for(dir.path());

        for path in ["other.txt", "in/../other.txt", "tcp:localhost:1"] {
            assert_eq!(
                open(&mut table, path, OpenMode::Read),
                Err(HostError::NotMapped),
                "{path}"
            );
        }
    }

    #[test]
    fn handle_zero_is_invalid() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut table = table_for(dir.path());

        assert_eq!(
            table.run(HostRequest::Read { handle: 0, len: 1 }),
            Err(HostError::BadHandle)
        );
    }

    #[test]
    fn a_stream_cannot_seek_or_tell_its_length() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut options = SemihostingOptions::new();
        options
            .add_file(
                "stream".to_owned(),
                format!("tcp:{}", listener.local_addr().unwrap()),
            )
            .unwrap();
        let mut table = HandleTable::new(Mappings::new(&options).unwrap());

        let handle = open(&mut table, "stream", OpenMode::ReadUpdate).unwrap();
        assert_eq!(
            table.run(HostRequest::Seek { handle, pos: 0 }),
            Err(HostError::InvalidInput)
        );
        assert_eq!(
            table.run(HostRequest::FileLength { handle }),
            Err(HostError::InvalidInput)
        );
    }

    #[test]
    fn a_closed_handle_is_not_reused() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut table = table_for(dir.path());

        let first = open(&mut table, "in/file.txt", OpenMode::Append).unwrap();
        table.run(HostRequest::Close { handle: first }).unwrap();
        let second = open(&mut table, "in/file.txt", OpenMode::Append).unwrap();

        assert_ne!(first, second);
    }

    #[test]
    fn modes_follow_the_c_library() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("file.txt");
        let write = |mode| {
            let mut file = open_beneath(dir.path(), "file.txt", mode).unwrap();
            file.write_all(b"ab").unwrap();
        };

        std::fs::write(&path, CONTENTS).unwrap();
        assert!(open_beneath(dir.path(), "file.txt", OpenMode::Read).is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), CONTENTS);

        write(OpenMode::ReadUpdate);
        assert_eq!(std::fs::read(&path).unwrap(), b"ab23456789");

        write(OpenMode::Append);
        assert_eq!(std::fs::read(&path).unwrap(), b"ab23456789ab");

        write(OpenMode::Write);
        assert_eq!(std::fs::read(&path).unwrap(), b"ab");
    }

    #[test]
    fn open_beneath_refuses_a_path_that_leaves_the_root() {
        let dir = tempfile::TempDir::new().unwrap();

        assert!(open_beneath(dir.path(), "../outside.txt", OpenMode::Write).is_err());
        assert!(!dir.path().parent().unwrap().join("outside.txt").exists());
    }

    /// Creates a directory with `root/` and `outside.txt` next to each other.
    #[cfg(unix)]
    fn root_with_outside_file() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, CONTENTS).unwrap();
        (dir, root, outside)
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_the_last_component_cannot_leave_the_root() {
        let (_dir, root, outside) = root_with_outside_file();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();

        assert!(open_beneath(&root, "link", OpenMode::Write).is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), CONTENTS);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_cannot_create_a_file_outside_the_root() {
        let (dir, root, _outside) = root_with_outside_file();
        let created = dir.path().join("created.txt");
        std::os::unix::fs::symlink(&created, root.join("link")).unwrap();

        assert!(open_beneath(&root, "link", OpenMode::Write).is_err());
        assert!(!created.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_at_a_parent_component_cannot_leave_the_root() {
        let (dir, root, _outside) = root_with_outside_file();
        std::os::unix::fs::symlink(dir.path(), root.join("link")).unwrap();

        assert!(open_beneath(&root, "link/outside.txt", OpenMode::Read).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_the_root_works() {
        let (_dir, root, _outside) = root_with_outside_file();
        std::fs::write(root.join("file.txt"), CONTENTS).unwrap();
        std::os::unix::fs::symlink("file.txt", root.join("link")).unwrap();

        assert!(open_beneath(&root, "link", OpenMode::Read).is_ok());
    }

    #[test]
    fn open_beneath_refuses_a_directory_before_the_open() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();

        assert!(resolve_beneath(dir.path(), "sub").is_err());
    }
}
