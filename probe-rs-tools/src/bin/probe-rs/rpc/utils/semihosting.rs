//! The target side of semihosting.
//!
//! The server does all target access. It answers what it can itself, and sends the calls that need a
//! host resource to the client. This module does not open files or sockets.

use std::{collections::HashMap, num::NonZeroU32, thread, time::Duration};

use anyhow::bail;
use probe_rs::{
    Core,
    semihosting::{
        CloseRequest, FileLengthRequest, OpenRequest, ReadRequest, SeekRequest, SemihostingCommand,
        WriteRequest,
    },
};
use probe_rs_rpc::{
    host_calls::{
        FileKind, HostCall, HostError, HostReply, HostRequest, HostValue, MAX_CHUNK,
        MAX_OPEN_FILES, OpenMode,
    },
    monitor::SemihostingEvent,
};

use crate::rpc::{HostReplies, functions::monitor::MonitorSender};

#[derive(Clone, Copy)]
enum TargetHandle {
    Stdout,
    Stderr,
    /// A handle of the client.
    Host {
        handle: u32,
        kind: FileKind,
    },
}

/// The handles that the target sees. A handle is its index plus one.
#[derive(Default)]
struct HandleTable(Vec<Option<TargetHandle>>);

impl HandleTable {
    fn get(&self, handle: u32) -> Option<TargetHandle> {
        *self.0.get((handle as usize).checked_sub(1)?)?
    }

    fn is_full(&self) -> bool {
        self.0.iter().flatten().count() >= MAX_OPEN_FILES
    }

    fn add(&mut self, handle: TargetHandle) -> NonZeroU32 {
        let index = self.0.iter().position(Option::is_none).unwrap_or_else(|| {
            self.0.push(None);
            self.0.len() - 1
        });
        self.0[index] = Some(handle);
        NonZeroU32::new(index as u32 + 1).expect("an index plus one is not zero")
    }

    fn remove(&mut self, handle: u32) {
        if let Some(entry) = (handle as usize)
            .checked_sub(1)
            .and_then(|index| self.0.get_mut(index))
        {
            *entry = None;
        }
    }

    /// Removes `handle` if it still leads to the client handle `client`. Another core can close
    /// the handle first, and an open can then reuse it.
    fn remove_host(&mut self, handle: u32, client: u32) {
        if matches!(self.get(handle), Some(TargetHandle::Host { handle, .. }) if handle == client) {
            self.remove(handle);
        }
    }
}

/// A read or write, which moves one chunk with each request to the client.
struct Transfer {
    handle: u32,
    kind: FileKind,
    /// The number of bytes that are done.
    done: u32,
    /// The length of the chunk that the client works on.
    chunk: u32,
}

impl Transfer {
    fn new(handle: u32, kind: FileKind) -> Self {
        Self {
            handle,
            kind,
            done: 0,
            chunk: 0,
        }
    }

    /// Records that the client moved `moved` bytes of the chunk. Returns whether another chunk
    /// follows.
    fn advance(&mut self, moved: u32, total: u32) -> bool {
        self.done += moved;
        // A stream returns what it has. Another read could block for a long time, so only a file
        // gets the next chunk.
        moved == self.chunk && self.done < total && self.kind == FileKind::File
    }
}

/// A call that waits for the client.
enum PendingCall {
    Open {
        request: OpenRequest,
        path: String,
        mode: OpenMode,
    },
    Close {
        request: CloseRequest,
        /// The handle of the target.
        target: u32,
        /// The handle of the client.
        handle: u32,
    },
    Seek {
        request: SeekRequest,
        handle: u32,
    },
    FileLength {
        request: FileLengthRequest,
        handle: u32,
    },
    Read {
        request: ReadRequest,
        transfer: Transfer,
    },
    Write {
        request: WriteRequest,
        transfer: Transfer,
    },
}

/// Handles the semihosting calls of one monitor or test call.
pub struct SemihostingHandler<'a> {
    sender: &'a MonitorSender,
    /// `None` if the client has no file mappings.
    replies: Option<HostReplies>,
    handles: HandleTable,
    /// What `SYS_ERRNO` reports.
    last_error: Option<HostError>,
    /// The call of each core that waits for the client, with its id.
    pending: HashMap<usize, (u64, PendingCall)>,
}

impl<'a> SemihostingHandler<'a> {
    pub fn new(sender: &'a MonitorSender, replies: Option<HostReplies>) -> Self {
        Self {
            sender,
            replies,
            handles: HandleTable::default(),
            last_error: None,
            pending: HashMap::new(),
        }
    }

    pub fn can_handle(command: SemihostingCommand) -> bool {
        matches!(
            command,
            SemihostingCommand::Open(_)
                | SemihostingCommand::Close(_)
                | SemihostingCommand::WriteConsole(_)
                | SemihostingCommand::Write(_)
                | SemihostingCommand::Read(_)
                | SemihostingCommand::Seek(_)
                | SemihostingCommand::FileLength(_)
                | SemihostingCommand::Remove(_)
                | SemihostingCommand::Rename(_)
                | SemihostingCommand::Errno(_)
        )
    }

    /// Handles a command that [`Self::can_handle`] accepts. The core must stay halted while
    /// [`Self::is_waiting`] returns `true` for it.
    pub fn on_command(
        &mut self,
        command: SemihostingCommand,
        core: &mut Core<'_>,
    ) -> anyhow::Result<()> {
        let call = match command {
            SemihostingCommand::Open(request) => self.on_open(request, core)?,
            SemihostingCommand::Close(request) => self.on_close(request, core)?,
            SemihostingCommand::Write(request) => self.on_write(request, core)?,
            SemihostingCommand::Read(request) => self
                .client_handle("read from", request.file_handle())
                .map(|(handle, kind)| PendingCall::Read {
                    request,
                    transfer: Transfer::new(handle, kind),
                }),
            SemihostingCommand::Seek(request) => self
                .client_handle("seek in", request.file_handle())
                .map(|(handle, _)| PendingCall::Seek { request, handle }),
            SemihostingCommand::FileLength(request) => self
                .client_handle("read the file length of", request.file_handle())
                .map(|(handle, _)| PendingCall::FileLength { request, handle }),
            SemihostingCommand::WriteConsole(request) => {
                self.send_output("stdout", request.read(core)?.into_bytes());
                None
            }
            SemihostingCommand::Remove(_) | SemihostingCommand::Rename(_) => {
                tracing::warn!(
                    "The target wanted to remove or rename a file, which is not supported."
                );
                self.last_error = Some(HostError::PermissionDenied);
                None
            }
            SemihostingCommand::Errno(request) => {
                request.write_errno(core, self.last_error.map_or(0, HostError::errno))?;
                None
            }
            other => unreachable!("`can_handle` does not accept {other}"),
        };

        match call {
            Some(call) => self.send_call(call, core),
            None => Ok(()),
        }
    }

    fn send_output(&self, stream: &str, bytes: Vec<u8>) {
        _ = self
            .sender
            .send_semihosting_event(SemihostingEvent::Output {
                stream: stream.into(),
                bytes,
            });
    }

    /// Returns the client handle of a target handle. Logs why there is none, and records the error.
    fn client_handle(&mut self, action: &str, handle: u32) -> Option<(u32, FileKind)> {
        match self.handles.get(handle) {
            Some(TargetHandle::Host { handle, kind }) => return Some((handle, kind)),
            Some(_) => {
                tracing::warn!(
                    "Target wanted to {action} the console handle {handle}, \
                    but probe-rs does not support this operation. Continuing..."
                );
            }
            None => {
                tracing::warn!(
                    "Target wanted to {action} invalid file handle {handle}. Continuing..."
                );
            }
        }
        self.last_error = Some(HostError::BadHandle);
        None
    }

    fn on_open(
        &mut self,
        request: OpenRequest,
        core: &mut Core<'_>,
    ) -> anyhow::Result<Option<PendingCall>> {
        if request.path_is_too_long() {
            tracing::warn!("Target wanted to open a file with a too long path. Continuing...");
            self.last_error = Some(HostError::NameTooLong);
            return Ok(None);
        }
        let Some(path) = request.path_utf8(core)? else {
            self.last_error = Some(HostError::InvalidInput);
            return Ok(None);
        };

        if self.handles.is_full() {
            self.last_error = Some(HostError::TooManyFiles);
            return Ok(None);
        }

        if path == ":tt" {
            let handle = match request.mode().as_bytes().first() {
                Some(b'w') => TargetHandle::Stdout,
                Some(b'a') => TargetHandle::Stderr,
                _ => {
                    tracing::warn!(
                        "Target wanted to read from :tt, \
                        but probe-rs does not support this operation yet. Continuing..."
                    );
                    self.last_error = Some(HostError::InvalidInput);
                    return Ok(None);
                }
            };
            let handle = self.handles.add(handle);
            request.respond_with_handle(core, handle)?;
            return Ok(None);
        }

        if self.replies.is_none() {
            tracing::warn!("The target wanted to open {path:?}, but no file is mapped.");
            self.last_error = Some(HostError::NotMapped);
            return Ok(None);
        }

        let Some(mode) = open_mode(request.mode()) else {
            tracing::error!(
                "Target wanted to open a file with invalid mode {}.",
                request.mode()
            );
            self.last_error = Some(HostError::InvalidInput);
            return Ok(None);
        };

        Ok(Some(PendingCall::Open {
            request,
            path,
            mode,
        }))
    }

    fn on_close(
        &mut self,
        request: CloseRequest,
        core: &mut Core<'_>,
    ) -> anyhow::Result<Option<PendingCall>> {
        let target_handle = request.file_handle();
        let call = match self.handles.get(target_handle) {
            Some(TargetHandle::Host { handle, .. }) => Some(PendingCall::Close {
                request,
                target: target_handle,
                handle,
            }),
            Some(_) => {
                self.handles.remove(target_handle);
                request.success(core)?;
                None
            }
            None => {
                tracing::warn!(
                    "Target wanted to close invalid file handle {target_handle}. Continuing..."
                );
                self.last_error = Some(HostError::BadHandle);
                None
            }
        };
        Ok(call)
    }

    fn on_write(
        &mut self,
        request: WriteRequest,
        core: &mut Core<'_>,
    ) -> anyhow::Result<Option<PendingCall>> {
        let stream = match self.handles.get(request.file_handle()) {
            Some(TargetHandle::Host { handle, kind }) => {
                let transfer = Transfer::new(handle, kind);
                return Ok(Some(PendingCall::Write { request, transfer }));
            }
            Some(TargetHandle::Stdout) => "stdout",
            Some(TargetHandle::Stderr) => "stderr",
            None => {
                tracing::warn!(
                    "Target wanted to write to invalid file handle {}. Continuing...",
                    request.file_handle()
                );
                self.last_error = Some(HostError::BadHandle);
                return Ok(None);
            }
        };

        let bytes = request.read(core)?;
        let written = bytes.len() as u32;
        self.send_output(stream, bytes);
        request.finish(core, written)?;
        Ok(None)
    }

    /// Returns whether the call of a core waits for the client.
    pub fn is_waiting(&self, core_id: usize) -> bool {
        self.pending.contains_key(&core_id)
    }

    /// Sends the next request of `call` to the client.
    fn send_call(&mut self, mut call: PendingCall, core: &mut Core<'_>) -> anyhow::Result<()> {
        let request = match &mut call {
            PendingCall::Open { path, mode, .. } => HostRequest::Open {
                path: std::mem::take(path),
                mode: *mode,
            },
            // The client answers a second close of the same handle with an error.
            PendingCall::Close { handle, .. } => HostRequest::Close { handle: *handle },
            PendingCall::Seek { request, handle } => HostRequest::Seek {
                handle: *handle,
                pos: request.position(),
            },
            PendingCall::FileLength { handle, .. } => HostRequest::FileLength { handle: *handle },
            PendingCall::Read { request, transfer } => {
                transfer.chunk = (request.bytes_to_read() - transfer.done).min(MAX_CHUNK);
                HostRequest::Read {
                    handle: transfer.handle,
                    len: transfer.chunk,
                }
            }
            PendingCall::Write { request, transfer } => {
                let bytes = request.read_chunk(core, transfer.done, MAX_CHUNK)?;
                transfer.chunk = bytes.len() as u32;
                HostRequest::Write {
                    handle: transfer.handle,
                    bytes,
                }
            }
        };

        let Some(replies) = &self.replies else {
            bail!("A call to the client waits, but the client has no file mappings");
        };
        let id = replies.next_id();
        self.pending.insert(core.id(), (id, call));
        // A closed connection fires the cancellation token, which ends the run loop.
        _ = self.sender.send_host_call(HostCall { id, request });
        Ok(())
    }

    /// Writes the result of a reply to the target. A multi-chunk transfer sends its next chunk.
    pub fn on_reply(&mut self, reply: HostReply, core: &mut Core<'_>) -> anyhow::Result<()> {
        let core_id = core.id();
        let Some((_, mut call)) = self.pending.remove(&core_id) else {
            bail!("A reply came for core {core_id}, which has no pending call");
        };

        let value = match reply.result {
            Ok(value) => value,
            Err(error) => {
                self.last_error = Some(error);
                if let PendingCall::Close { target, handle, .. } = call {
                    self.handles.remove_host(target, handle);
                }
                return finish_with_progress(&call, core);
            }
        };

        let more = self.on_value(&mut call, value, core)?;
        if more {
            self.send_call(call, core)?;
        }
        Ok(())
    }

    /// Writes a value from the client to the target. Returns whether the call needs another chunk.
    fn on_value(
        &mut self,
        call: &mut PendingCall,
        value: HostValue,
        core: &mut Core<'_>,
    ) -> anyhow::Result<bool> {
        match (call, value) {
            (PendingCall::Open { request, .. }, HostValue::Opened { handle, kind }) => {
                let handle = self.handles.add(TargetHandle::Host { handle, kind });
                request.respond_with_handle(core, handle)?;
            }
            (
                PendingCall::Close {
                    request,
                    target,
                    handle,
                },
                HostValue::Done,
            ) => {
                self.handles.remove_host(*target, *handle);
                request.success(core)?;
            }
            (PendingCall::Seek { request, .. }, HostValue::Done) => request.success(core)?,
            (PendingCall::FileLength { request, .. }, HostValue::Length(length)) => {
                // A larger value does not fit the return value, which then looks like an error.
                match i32::try_from(length) {
                    Ok(length) => request.write_length(core, length)?,
                    Err(_) => self.last_error = Some(HostError::InvalidInput),
                }
            }
            (PendingCall::Read { request, transfer }, HostValue::Read(bytes)) => {
                if bytes.len() > transfer.chunk as usize {
                    bail!("The client sent more data than the target asked for");
                }
                request.write_chunk_to_target(core, transfer.done, &bytes)?;
                if transfer.advance(bytes.len() as u32, request.bytes_to_read()) {
                    return Ok(true);
                }
                request.finish(core, transfer.done)?;
            }
            (PendingCall::Write { request, transfer }, HostValue::Written(count)) => {
                if count > transfer.chunk {
                    bail!("The client wrote more data than the target sent");
                }
                if transfer.advance(count, request.bytes_to_write()) {
                    return Ok(true);
                }
                request.finish(core, transfer.done)?;
            }
            _ => bail!("The client sent a wrong reply"),
        }
        Ok(false)
    }

    /// The call of a core ends without a reply. The core runs after this.
    pub fn abort_pending(&mut self, core: &mut Core<'_>) -> anyhow::Result<()> {
        self.last_error = Some(HostError::Interrupted);
        match self.pending.remove(&core.id()) {
            Some((_, call)) => finish_with_progress(&call, core),
            None => Ok(()),
        }
    }

    /// Forgets the call of a core. Its reply is stale after this.
    pub fn forget(&mut self, core_id: usize) {
        self.pending.remove(&core_id);
    }

    /// Waits for a reply for at most `timeout`. Returns the reply with its core. Drops a stale
    /// reply, for example to a call that ended early.
    pub fn wait(&mut self, timeout: Duration) -> Option<(usize, HostReply)> {
        let Some(replies) = &self.replies else {
            thread::sleep(timeout);
            return None;
        };
        let reply = replies.receiver().recv_timeout(timeout).ok()?;
        let (core_id, _) = self.pending.iter().find(|(_, (id, _))| *id == reply.id)?;
        Some((*core_id, reply))
    }
}

/// Reports a partial transfer. Otherwise the return value stays -1, from the decode of the command.
fn finish_with_progress(call: &PendingCall, core: &mut Core<'_>) -> anyhow::Result<()> {
    match call {
        PendingCall::Read { request, transfer } if transfer.done > 0 => {
            request.finish(core, transfer.done)?
        }
        PendingCall::Write { request, transfer } if transfer.done > 0 => {
            request.finish(core, transfer.done)?
        }
        _ => {}
    }
    Ok(())
}

fn open_mode(mode: &str) -> Option<OpenMode> {
    Some(match mode {
        "r" | "rb" => OpenMode::Read,
        "r+" | "r+b" => OpenMode::ReadUpdate,
        "w" | "wb" => OpenMode::Write,
        "w+" | "w+b" => OpenMode::WriteUpdate,
        "a" | "ab" => OpenMode::Append,
        "a+" | "a+b" => OpenMode::AppendUpdate,
        _ => return None,
    })
}

#[cfg(test)]
mod test {
    use super::*;

    const HOST: TargetHandle = TargetHandle::Host {
        handle: 7,
        kind: FileKind::File,
    };

    #[test]
    fn handle_zero_is_invalid() {
        let mut table = HandleTable::default();
        table.add(HOST);

        assert!(table.get(0).is_none());
        table.remove(0);
        assert!(table.get(1).is_some());
    }

    /// Two cores can close the same handle, and an open can reuse it before the second close ends.
    #[test]
    fn a_late_close_keeps_a_reused_handle() {
        let mut table = HandleTable::default();
        let handle = table.add(HOST).get();
        table.remove_host(handle, 7);
        let reopened = TargetHandle::Host {
            handle: 8,
            kind: FileKind::File,
        };
        assert_eq!(table.add(reopened).get(), handle);

        table.remove_host(handle, 7);

        assert!(table.get(handle).is_some());
    }

    #[test]
    fn a_closed_target_handle_can_be_used_again() {
        let mut table = HandleTable::default();
        assert_eq!(table.add(TargetHandle::Stdout).get(), 1);
        assert_eq!(table.add(TargetHandle::Stderr).get(), 2);

        table.remove(1);
        assert!(table.get(1).is_none());
        assert_eq!(table.add(HOST).get(), 1);
    }

    #[test]
    fn the_table_is_limited() {
        let mut table = HandleTable::default();
        for _ in 0..MAX_OPEN_FILES {
            assert!(!table.is_full());
            table.add(HOST);
        }
        assert!(table.is_full());
    }

    #[test]
    fn an_unknown_mode_has_no_value() {
        assert_eq!(open_mode("r+b"), Some(OpenMode::ReadUpdate));
        assert_eq!(open_mode("unknown"), None);
    }
}
