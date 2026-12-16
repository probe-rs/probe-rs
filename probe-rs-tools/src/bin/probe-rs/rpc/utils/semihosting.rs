//! The target side of semihosting.
//!
//! The server does all target access. It answers what it can itself, and sends the calls that need a
//! host resource to the client.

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
        FIRST_HOST_HANDLE, FileKind, HostCall, HostError, HostReply, HostRequest, HostValue,
        MAX_CHUNK, OpenMode, STDERR_HANDLE, STDOUT_HANDLE,
    },
    monitor::SemihostingEvent,
};

use crate::rpc::{HostReplies, functions::monitor::MonitorSender};

/// A read or write, which moves one chunk with each request to the client.
#[derive(Default)]
struct Transfer {
    /// The number of bytes that are done.
    done: u32,
    /// The length of the chunk that the client works on.
    chunk: u32,
}

impl Transfer {
    /// Records that the client moved `moved` bytes of the chunk. Returns whether another chunk
    /// follows.
    fn advance(&mut self, kind: FileKind, moved: u32, total: u32) -> bool {
        self.done += moved;
        // A stream returns what it has. Another read could block for a long time, so only a file
        // gets the next chunk.
        moved == self.chunk && self.done < total && kind == FileKind::File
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
    },
    Seek {
        request: SeekRequest,
    },
    FileLength {
        request: FileLengthRequest,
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
                .accept_host_handle("read from", request.file_handle())
                .then(|| PendingCall::Read {
                    request,
                    transfer: Transfer::default(),
                }),
            SemihostingCommand::Seek(request) => self
                .accept_host_handle("seek in", request.file_handle())
                .then_some(PendingCall::Seek { request }),
            SemihostingCommand::FileLength(request) => self
                .accept_host_handle("read the file length of", request.file_handle())
                .then_some(PendingCall::FileLength { request }),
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

    /// Returns whether the client can answer a call on `handle`. Otherwise logs why not, and records
    /// the error.
    fn accept_host_handle(&mut self, action: &str, handle: u32) -> bool {
        if console_stream(handle).is_some() {
            tracing::warn!(
                "Target wanted to {action} the console handle {handle}, \
                but probe-rs does not support this operation. Continuing..."
            );
        } else if self.replies.is_none() {
            tracing::warn!("Target wanted to {action} invalid file handle {handle}. Continuing...");
        } else {
            return true;
        }
        self.last_error = Some(HostError::BadHandle);
        false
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

        if path == ":tt" {
            let handle = match request.mode().as_bytes().first() {
                Some(b'w') => STDOUT_HANDLE,
                Some(b'a') => STDERR_HANDLE,
                _ => {
                    tracing::warn!(
                        "Target wanted to read from :tt, \
                        but probe-rs does not support this operation yet. Continuing..."
                    );
                    self.last_error = Some(HostError::InvalidInput);
                    return Ok(None);
                }
            };
            let handle = NonZeroU32::new(handle).expect("a console handle is not zero");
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
        let handle = request.file_handle();
        if console_stream(handle).is_some() {
            request.success(core)?;
            return Ok(None);
        }

        let accepted = self.accept_host_handle("close", handle);
        Ok(accepted.then_some(PendingCall::Close { request }))
    }

    fn on_write(
        &mut self,
        request: WriteRequest,
        core: &mut Core<'_>,
    ) -> anyhow::Result<Option<PendingCall>> {
        let handle = request.file_handle();
        let Some(stream) = console_stream(handle) else {
            let accepted = self.accept_host_handle("write to", handle);
            return Ok(accepted.then(|| PendingCall::Write {
                request,
                transfer: Transfer::default(),
            }));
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
            PendingCall::Close { request } => HostRequest::Close {
                handle: request.file_handle(),
            },
            PendingCall::Seek { request } => HostRequest::Seek {
                handle: request.file_handle(),
                pos: request.position(),
            },
            PendingCall::FileLength { request } => HostRequest::FileLength {
                handle: request.file_handle(),
            },
            PendingCall::Read { request, transfer } => {
                transfer.chunk = (request.bytes_to_read() - transfer.done).min(MAX_CHUNK);
                HostRequest::Read {
                    handle: request.file_handle(),
                    len: transfer.chunk,
                }
            }
            PendingCall::Write { request, transfer } => {
                let bytes = request.read_chunk(core, transfer.done, MAX_CHUNK)?;
                transfer.chunk = bytes.len() as u32;
                HostRequest::Write {
                    handle: request.file_handle(),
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
            (PendingCall::Open { request, .. }, HostValue::Opened { handle }) => {
                let Some(handle) = host_handle(handle) else {
                    bail!("The client opened a file with the invalid handle {handle}");
                };
                request.respond_with_handle(core, handle)?;
            }
            (PendingCall::Close { request }, HostValue::Done) => request.success(core)?,
            (PendingCall::Seek { request }, HostValue::Done) => request.success(core)?,
            (PendingCall::FileLength { request }, HostValue::Length(length)) => {
                // A larger value does not fit the return value, which then looks like an error.
                match i32::try_from(length) {
                    Ok(length) => request.write_length(core, length)?,
                    Err(_) => self.last_error = Some(HostError::InvalidInput),
                }
            }
            (PendingCall::Read { request, transfer }, HostValue::Read { kind, bytes }) => {
                if bytes.len() > transfer.chunk as usize {
                    bail!("The client sent more data than the target asked for");
                }
                request.write_chunk_to_target(core, transfer.done, &bytes)?;
                if transfer.advance(kind, bytes.len() as u32, request.bytes_to_read()) {
                    return Ok(true);
                }
                request.finish(core, transfer.done)?;
            }
            (PendingCall::Write { request, transfer }, HostValue::Written { kind, count }) => {
                if count > transfer.chunk {
                    bail!("The client wrote more data than the target sent");
                }
                if transfer.advance(kind, count, request.bytes_to_write()) {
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

fn console_stream(handle: u32) -> Option<&'static str> {
    match handle {
        STDOUT_HANDLE => Some("stdout"),
        STDERR_HANDLE => Some("stderr"),
        _ => None,
    }
}

/// Checks a handle that the client chose. The target must not take it for the console or an error.
fn host_handle(handle: u32) -> Option<NonZeroU32> {
    let valid = (FIRST_HOST_HANDLE..=i32::MAX as u32).contains(&handle);
    NonZeroU32::new(handle).filter(|_| valid)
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

    #[test]
    fn a_client_handle_cannot_look_like_the_console_or_an_error() {
        for handle in [
            0,
            STDOUT_HANDLE,
            STDERR_HANDLE,
            i32::MAX as u32 + 1,
            u32::MAX,
        ] {
            assert_eq!(host_handle(handle), None, "{handle}");
        }
        for handle in [FIRST_HOST_HANDLE, i32::MAX as u32] {
            assert_eq!(host_handle(handle).map(NonZeroU32::get), Some(handle));
        }
    }

    #[test]
    fn only_a_full_chunk_of_a_file_gets_another_chunk() {
        for (kind, moved, more) in [
            (FileKind::File, 10, true),
            (FileKind::File, 9, false),
            (FileKind::Stream, 10, false),
        ] {
            let mut transfer = Transfer { done: 0, chunk: 10 };
            assert_eq!(transfer.advance(kind, moved, 20), more, "{kind:?} {moved}");
        }
    }

    #[test]
    fn an_unknown_mode_has_no_value() {
        assert_eq!(open_mode("r+b"), Some(OpenMode::ReadUpdate));
        assert_eq!(open_mode("unknown"), None);
    }
}
