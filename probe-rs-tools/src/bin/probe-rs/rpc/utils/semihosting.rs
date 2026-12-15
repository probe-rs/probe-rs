//! The target side of semihosting.
//!
//! The server does all target access. It answers what it can itself, and sends the calls that need a
//! host resource to the client. This module does not open files or sockets.

use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU32,
    time::Duration,
};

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
use tokio_util::sync::CancellationToken;

use crate::rpc::{HostReplies, functions::monitor::MonitorSender};

const EBADF: i32 = 9;
const EINVAL: i32 = 22;
const EACCES: i32 = 13;
const EINTR: i32 = 4;
const EMFILE: i32 = 24;
const ENAMETOOLONG: i32 = 36;

/// The limits of the posted writes that the client did not answer yet. They keep the client queue
/// short, and limit the data that the target believes written.
const MAX_POSTED_WRITES: usize = 16;
const MAX_POSTED_BYTES: u32 = 512 * 1024;

#[derive(Clone, Copy)]
enum TargetHandle {
    Stdout,
    Stderr,
    /// A handle of the client.
    Host {
        handle: u32,
        kind: FileKind,
        /// Writes do not wait for the client. The target sees the timing of a stream, and a write to
        /// a file that is open for reading must fail at once, so neither posts.
        posts: bool,
    },
}

/// The writes that the server sent without waiting. The target has already seen success, so a
/// failure stays with the handle for the next call.
#[derive(Default)]
struct PostedWrites {
    /// Call id to client handle and length.
    calls: HashMap<u64, (u32, u32)>,
    bytes: u32,
    failed: HashMap<u32, HostError>,
}

impl PostedWrites {
    fn has_credit(&self) -> bool {
        self.calls.len() < MAX_POSTED_WRITES && self.bytes + MAX_CHUNK <= MAX_POSTED_BYTES
    }

    fn add(&mut self, id: u64, handle: u32, len: u32) {
        self.calls.insert(id, (handle, len));
        self.bytes += len;
    }

    /// Records a reply. Returns `false` if the reply is not for a posted write.
    fn complete(&mut self, reply: &HostReply) -> bool {
        let Some((handle, len)) = self.calls.remove(&reply.id) else {
            return false;
        };
        self.bytes -= len;

        let error = match &reply.result {
            Ok(HostValue::Written(written)) if *written == len => return true,
            Ok(_) => HostError::Other,
            Err(error) => *error,
        };
        self.failed.entry(handle).or_insert(error);
        true
    }
}

/// The data that the client read ahead for one handle, and the file position of its start.
#[derive(Default)]
struct ReadBuffer {
    data: VecDeque<u8>,
    /// A `u64`, because sequential reads can go past 4 GiB.
    position: u64,
}

impl ReadBuffer {
    /// Takes up to `len` bytes.
    fn take(&mut self, len: u32) -> Vec<u8> {
        let len = self.data.len().min(len as usize);
        self.position += len as u64;
        self.data.drain(..len).collect()
    }

    /// Moves to `position` without a call to the client. Returns `false` if the data does not reach
    /// it.
    fn seek(&mut self, position: u32) -> bool {
        match u64::from(position).checked_sub(self.position) {
            Some(skip) if skip <= self.data.len() as u64 => {
                self.take(skip as u32);
                true
            }
            _ => false,
        }
    }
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
        handle: u32,
        kind: FileKind,
        filled: u32,
        asked: u32,
    },
    Write {
        request: WriteRequest,
        handle: u32,
        kind: FileKind,
        posts: bool,
        written: u32,
        sent: u32,
    },
}

impl PendingCall {
    /// Returns the handle of the client.
    fn handle(&self) -> Option<u32> {
        match self {
            Self::Open { .. } => None,
            Self::Close { handle, .. }
            | Self::Seek { handle, .. }
            | Self::FileLength { handle, .. }
            | Self::Read { handle, .. }
            | Self::Write { handle, .. } => Some(*handle),
        }
    }
}

/// Handles the semihosting calls of one monitor or test call.
pub struct SemihostingHandler<'a> {
    sender: &'a MonitorSender,
    /// `None` if the client has no file mappings.
    replies: Option<HostReplies>,
    handles: HandleTable,
    errno: i32,
    /// The call of each core that waits for the client, with its id.
    pending: HashMap<usize, (u64, PendingCall)>,
    posted: PostedWrites,
    /// The data that the client read ahead, by client handle. Only a regular file that is open for
    /// reading has one.
    read_buffers: HashMap<u32, ReadBuffer>,
}

impl<'a> SemihostingHandler<'a> {
    pub fn new(sender: &'a MonitorSender, replies: Option<HostReplies>) -> Self {
        Self {
            sender,
            replies,
            handles: HandleTable::default(),
            errno: 0,
            pending: HashMap::new(),
            posted: PostedWrites::default(),
            read_buffers: HashMap::new(),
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
            SemihostingCommand::Read(request) => self.on_read(request, core)?,
            SemihostingCommand::Seek(request) => self.on_seek(request, core)?,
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
                self.errno = EACCES;
                None
            }
            SemihostingCommand::Errno(request) => {
                request.write_errno(core, self.errno)?;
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

    /// Returns the client handle of a target handle. Logs why there is none, and sets the errno.
    fn client_handle(&mut self, action: &str, handle: u32) -> Option<(u32, FileKind)> {
        match self.handles.get(handle) {
            Some(TargetHandle::Host { handle, kind, .. }) => return Some((handle, kind)),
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
        self.errno = EBADF;
        None
    }

    fn on_open(
        &mut self,
        request: OpenRequest,
        core: &mut Core<'_>,
    ) -> anyhow::Result<Option<PendingCall>> {
        if request.path_is_too_long() {
            tracing::warn!("Target wanted to open a file with a too long path. Continuing...");
            self.errno = ENAMETOOLONG;
            return Ok(None);
        }
        let Some(path) = request.path_utf8(core)? else {
            self.errno = EINVAL;
            return Ok(None);
        };

        if self.handles.is_full() {
            self.errno = EMFILE;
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
                    self.errno = EINVAL;
                    return Ok(None);
                }
            };
            let handle = self.handles.add(handle);
            request.respond_with_handle(core, handle)?;
            return Ok(None);
        }

        if self.replies.is_none() {
            tracing::warn!("The target wanted to open {path:?}, but no file is mapped.");
            self.errno = EACCES;
            return Ok(None);
        }

        let Some(mode) = open_mode(request.mode()) else {
            tracing::error!(
                "Target wanted to open a file with invalid mode {}.",
                request.mode()
            );
            self.errno = EINVAL;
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
        Ok(match self.handles.get(target_handle) {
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
                self.errno = EBADF;
                None
            }
        })
    }

    fn on_write(
        &mut self,
        request: WriteRequest,
        core: &mut Core<'_>,
    ) -> anyhow::Result<Option<PendingCall>> {
        let stream = match self.handles.get(request.file_handle()) {
            Some(TargetHandle::Host {
                handle,
                kind,
                posts,
            }) => {
                if let Some(error) = self.posted.failed.remove(&handle) {
                    self.errno = error.errno();
                    return Ok(None);
                }
                let mut written = 0;
                if posts && self.post_write(request, handle, &mut written, core)? {
                    return Ok(None);
                }
                return Ok(Some(PendingCall::Write {
                    request,
                    handle,
                    kind,
                    posts,
                    written,
                    sent: 0,
                }));
            }
            Some(TargetHandle::Stdout) => "stdout",
            Some(TargetHandle::Stderr) => "stderr",
            None => {
                tracing::warn!(
                    "Target wanted to write to invalid file handle {}. Continuing...",
                    request.file_handle()
                );
                self.errno = EBADF;
                return Ok(None);
            }
        };

        let bytes = request.read(core)?;
        let written = bytes.len() as u32;
        self.send_output(stream, bytes);
        request.finish(core, written)?;
        Ok(None)
    }

    /// Sends the chunks of a write without waiting, as far as the credit goes. Returns whether the
    /// write is complete. Otherwise the next chunk must wait for the client. It answers in order, so
    /// its reply to that chunk gives all the credit back.
    fn post_write(
        &mut self,
        request: WriteRequest,
        handle: u32,
        written: &mut u32,
        core: &mut Core<'_>,
    ) -> anyhow::Result<bool> {
        while *written < request.bytes_to_write() {
            if !self.posted.has_credit() {
                return Ok(false);
            }
            let bytes = request.read_chunk(core, *written, MAX_CHUNK)?;
            let len = bytes.len() as u32;
            let id = self.send(HostRequest::Write { handle, bytes })?;
            self.posted.add(id, handle, len);
            *written += len;
        }
        request.finish(core, *written)?;
        Ok(true)
    }

    fn on_read(
        &mut self,
        request: ReadRequest,
        core: &mut Core<'_>,
    ) -> anyhow::Result<Option<PendingCall>> {
        let Some((handle, kind)) = self.client_handle("read from", request.file_handle()) else {
            return Ok(None);
        };

        let mut filled = 0;
        if let Some(buffer) = self.read_buffers.get_mut(&handle) {
            let bytes = buffer.take(request.bytes_to_read());
            request.write_chunk_to_target(core, 0, &bytes)?;
            filled = bytes.len() as u32;
            // This includes an empty read, which would grow the buffer.
            if filled == request.bytes_to_read() {
                request.finish(core, filled)?;
                return Ok(None);
            }
        }

        Ok(Some(PendingCall::Read {
            request,
            handle,
            kind,
            filled,
            asked: 0,
        }))
    }

    fn on_seek(
        &mut self,
        request: SeekRequest,
        core: &mut Core<'_>,
    ) -> anyhow::Result<Option<PendingCall>> {
        let Some((handle, _)) = self.client_handle("seek in", request.file_handle()) else {
            return Ok(None);
        };
        if let Some(buffer) = self.read_buffers.get_mut(&handle)
            && buffer.seek(request.position())
        {
            request.success(core)?;
            return Ok(None);
        }
        Ok(Some(PendingCall::Seek { request, handle }))
    }

    /// Returns whether the call of a core waits for the client.
    pub fn is_waiting(&self, core_id: usize) -> bool {
        self.pending.contains_key(&core_id)
    }

    /// Sends the next request of `call` to the client.
    fn send_call(&mut self, mut call: PendingCall, core: &mut Core<'_>) -> anyhow::Result<()> {
        let request = match &mut call {
            PendingCall::Open { path, mode, .. } => HostRequest::Open {
                path: path.clone(),
                mode: *mode,
            },
            // The client answers a second close of the same handle with an error.
            PendingCall::Close { handle, .. } => HostRequest::Close { handle: *handle },
            PendingCall::Seek { request, handle } => HostRequest::Seek {
                handle: *handle,
                pos: request.position(),
            },
            PendingCall::FileLength { handle, .. } => HostRequest::FileLength { handle: *handle },
            PendingCall::Read {
                request,
                handle,
                filled,
                asked,
                ..
            } => {
                *asked = match self.read_buffers.contains_key(handle) {
                    true => MAX_CHUNK,
                    false => (request.bytes_to_read() - *filled).min(MAX_CHUNK),
                };
                HostRequest::Read {
                    handle: *handle,
                    len: *asked,
                }
            }
            PendingCall::Write {
                request,
                handle,
                written,
                sent,
                ..
            } => {
                let bytes = request.read_chunk(core, *written, MAX_CHUNK)?;
                *sent = bytes.len() as u32;
                HostRequest::Write {
                    handle: *handle,
                    bytes,
                }
            }
        };

        let id = self.send(request)?;
        self.pending.insert(core.id(), (id, call));
        Ok(())
    }

    /// Sends a request to the client. Returns the id of the call.
    fn send(&self, request: HostRequest) -> anyhow::Result<u64> {
        let Some(replies) = &self.replies else {
            bail!("A call to the client waits, but the client has no file mappings");
        };
        let id = replies.next_id();
        // A closed connection fires the cancellation token, which ends the run loop.
        _ = self.sender.send_host_call(HostCall { id, request });
        Ok(id)
    }

    /// Writes the result of a reply to the target. A multi-chunk transfer sends its next chunk.
    pub fn on_reply(&mut self, reply: HostReply, core: &mut Core<'_>) -> anyhow::Result<()> {
        let core_id = core.id();
        let Some((_, mut call)) = self.pending.remove(&core_id) else {
            bail!("A reply came for core {core_id}, which has no pending call");
        };

        if let PendingCall::Close { target, handle, .. } = call {
            self.handles.remove_host(target, handle);
            self.read_buffers.remove(&handle);
        }

        // The client answers in order, so every earlier posted write of the handle is done. After a
        // failed one the data has a hole, so the call reports no progress: the return value stays -1.
        if let Some(handle) = call.handle()
            && let Some(error) = self.posted.failed.remove(&handle)
        {
            self.errno = error.errno();
            return Ok(());
        }

        let value = match reply.result {
            Ok(value) => value,
            Err(error) => {
                self.errno = error.errno();
                return finish_with_progress(&call, core);
            }
        };

        // A stream returns what it has. Another read could block for a long time, so only a file
        // gets the next chunk.
        let more = match (&mut call, value) {
            (PendingCall::Open { request, mode, .. }, HostValue::Opened { handle, kind }) => {
                let is_file = kind == FileKind::File;
                if is_file && *mode == OpenMode::Read {
                    self.read_buffers.insert(handle, ReadBuffer::default());
                }
                let handle = self.handles.add(TargetHandle::Host {
                    handle,
                    kind,
                    posts: is_file && *mode != OpenMode::Read,
                });
                request.respond_with_handle(core, handle)?;
                false
            }
            (PendingCall::Close { request, .. }, HostValue::Done) => {
                request.success(core)?;
                false
            }
            (PendingCall::Seek { request, handle }, HostValue::Done) => {
                if let Some(buffer) = self.read_buffers.get_mut(handle) {
                    *buffer = ReadBuffer {
                        data: VecDeque::new(),
                        position: request.position().into(),
                    };
                }
                request.success(core)?;
                false
            }
            (PendingCall::FileLength { request, .. }, HostValue::Length(length)) => {
                // A larger value does not fit the return value, which then looks like an error.
                match i32::try_from(length) {
                    Ok(length) => request.write_length(core, length)?,
                    Err(_) => self.errno = EINVAL,
                }
                false
            }
            (
                PendingCall::Read {
                    request,
                    handle,
                    kind,
                    filled,
                    asked,
                },
                HostValue::Read(mut bytes),
            ) => {
                let read = bytes.len() as u32;
                if read > *asked {
                    bail!("The client sent more data than the target asked for");
                }
                // The client read on from the end of the buffer, which can hold data that came after
                // this call went out, for example a read-ahead for another core.
                let left = request.bytes_to_read() - *filled;
                match self.read_buffers.get_mut(handle) {
                    Some(buffer) => {
                        buffer.data.extend(&bytes);
                        bytes = buffer.take(left);
                    }
                    None => bytes.truncate(left as usize),
                }
                request.write_chunk_to_target(core, *filled, &bytes)?;
                *filled += bytes.len() as u32;
                let more =
                    read == *asked && *filled < request.bytes_to_read() && *kind == FileKind::File;
                if !more {
                    request.finish(core, *filled)?;
                }
                more
            }
            (
                PendingCall::Write {
                    request,
                    kind,
                    written,
                    sent,
                    ..
                },
                HostValue::Written(count),
            ) => {
                if count > *sent {
                    bail!("The client wrote more data than the target sent");
                }
                *written += count;
                let more = count == *sent
                    && *written < request.bytes_to_write()
                    && *kind == FileKind::File;
                if !more {
                    request.finish(core, *written)?;
                }
                more
            }
            _ => bail!("The client sent a wrong reply"),
        };

        if !more {
            return Ok(());
        }
        if let PendingCall::Write {
            request,
            handle,
            posts: true,
            written,
            ..
        } = &mut call
            && self.post_write(*request, *handle, written, core)?
        {
            return Ok(());
        }
        self.send_call(call, core)
    }

    /// The call of a core ends without a reply. The core runs after this.
    pub fn abort_pending(&mut self, core: &mut Core<'_>) -> anyhow::Result<()> {
        self.errno = EINTR;
        match self.pending.remove(&core.id()) {
            Some((_, call)) => finish_with_progress(&call, core),
            None => Ok(()),
        }
    }

    /// Forgets the call of a core. Its reply is stale after this.
    pub fn forget(&mut self, core_id: usize) {
        if let Some((_, PendingCall::Read { handle, .. })) = self.pending.remove(&core_id) {
            // The client read for a lost reply, so the buffer no longer knows the position of the
            // client. Later reads and seeks of the handle go to the client.
            self.read_buffers.remove(&handle);
        }
    }

    /// Waits for the posted writes, which the target already saw succeed. The client logs a failure.
    pub fn drain(&mut self, token: &CancellationToken) {
        while !self.posted.calls.is_empty() && !token.is_cancelled() {
            self.wait(Duration::from_millis(100));
        }
        if !self.posted.calls.is_empty() {
            tracing::warn!(
                "{} semihosting writes were not confirmed before the end.",
                self.posted.calls.len()
            );
        }
    }

    /// Waits for a reply for at most `timeout`. Returns the reply with its core. Records a reply to
    /// a posted write, and drops a stale reply, for example to a call that ended early.
    pub fn wait(&mut self, timeout: Duration) -> Option<(usize, HostReply)> {
        let Some(replies) = &self.replies else {
            std::thread::sleep(timeout);
            return None;
        };
        let reply = replies.receiver().recv_timeout(timeout).ok()?;
        if self.posted.complete(&reply) {
            return None;
        }
        let (core_id, _) = self.pending.iter().find(|(_, (id, _))| *id == reply.id)?;
        Some((*core_id, reply))
    }
}

/// Reports a partial transfer. Otherwise the return value stays -1, from the decode of the command.
fn finish_with_progress(call: &PendingCall, core: &mut Core<'_>) -> anyhow::Result<()> {
    match call {
        PendingCall::Read {
            request, filled, ..
        } if *filled > 0 => request.finish(core, *filled)?,
        PendingCall::Write {
            request, written, ..
        } if *written > 0 => request.finish(core, *written)?,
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
        posts: true,
    };

    fn written(id: u64, count: u32) -> HostReply {
        HostReply {
            id,
            result: Ok(HostValue::Written(count)),
        }
    }

    #[test]
    fn posted_writes_are_limited_by_count_and_bytes() {
        let mut posted = PostedWrites::default();
        for id in 0..MAX_POSTED_WRITES as u64 {
            assert!(posted.has_credit());
            posted.add(id, 1, 1);
        }
        assert!(!posted.has_credit());
        assert!(posted.complete(&written(0, 1)));
        assert!(posted.has_credit());

        let mut posted = PostedWrites::default();
        posted.add(0, 1, MAX_POSTED_BYTES - MAX_CHUNK + 1);
        assert!(!posted.has_credit());
    }

    #[test]
    fn a_failed_posted_write_stays_with_its_handle() {
        let mut posted = PostedWrites::default();
        posted.add(0, 1, 10);
        posted.add(1, 1, 10);
        posted.add(2, 2, 10);

        assert!(!posted.complete(&written(3, 10)));
        assert!(posted.complete(&HostReply {
            id: 0,
            result: Err(HostError::NotFound),
        }));
        // A short write loses data too. The first failure stays.
        assert!(posted.complete(&written(1, 5)));
        assert!(posted.complete(&written(2, 10)));

        assert_eq!(posted.failed, HashMap::from([(1, HostError::NotFound)]));
        assert!(posted.calls.is_empty());
    }

    #[test]
    fn a_read_buffer_serves_reads_and_forward_seeks() {
        let mut buffer = ReadBuffer::default();
        buffer.data.extend(b"0123456789");

        assert_eq!(buffer.take(2), b"01");
        assert!(buffer.seek(5));
        assert_eq!(buffer.take(2), b"56");
        assert_eq!(buffer.take(100), b"789");
        assert!(buffer.take(1).is_empty());

        // Earlier data is gone, and later data needs the client.
        assert!(!buffer.seek(3));
        assert!(!buffer.seek(11));
        assert!(buffer.seek(10));
    }

    #[test]
    fn the_buffer_reads_past_4_gib() {
        let mut buffer = ReadBuffer {
            data: VecDeque::from(*b"0123"),
            position: u64::from(u32::MAX) - 1,
        };

        assert_eq!(buffer.take(4), b"0123");

        // A seek of the target cannot reach this far, so it goes to the client.
        assert!(!buffer.seek(u32::MAX));
    }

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
            posts: true,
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
