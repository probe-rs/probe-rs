//! The requests that semihosting makes of the host side.

use std::io;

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
