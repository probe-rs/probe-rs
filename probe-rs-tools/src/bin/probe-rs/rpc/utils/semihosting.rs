//! The target side of semihosting.
//!
//! This module reads and writes the memory of the target. It answers console output itself, and
//! passes the calls that need a file or a socket to the host side in [`host_files`].

use std::num::NonZeroU32;

use probe_rs::{
    Core,
    semihosting::{
        CloseRequest, FileLengthRequest, MAX_TRANSFER_LEN, OpenRequest, ReadRequest, RemoveRequest,
        RenameRequest, SeekRequest, SemihostingCommand, WriteRequest,
    },
};
use probe_rs_rpc::monitor::SemihostingEvent;

use probe_rs_rpc::host_calls::{HostRequest, HostValue, OpenMode};
use probe_rs_rpc_client::{host_files, semihosting_mappings::Mappings};

#[derive(Clone, Copy)]
enum TargetHandle {
    Stdout,
    Stderr,
    /// A handle of the host side.
    Host {
        handle: u32,
    },
}

/// The handles that the target sees. A handle is its index plus one.
#[derive(Default)]
struct HandleTable(Vec<Option<TargetHandle>>);

impl HandleTable {
    fn get(&self, handle: u32) -> Option<TargetHandle> {
        *self.0.get((handle as usize).checked_sub(1)?)?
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
}

pub struct SemihostingFileManager {
    handles: HandleTable,
    host: host_files::HandleTable,
}

impl SemihostingFileManager {
    pub fn new(mappings: Mappings) -> Self {
        Self {
            handles: HandleTable::default(),
            host: host_files::HandleTable::new(mappings),
        }
    }

    pub fn can_handle(other: SemihostingCommand) -> bool {
        matches!(
            other,
            SemihostingCommand::Open(_)
                | SemihostingCommand::Close(_)
                | SemihostingCommand::WriteConsole(_)
                | SemihostingCommand::Write(_)
                | SemihostingCommand::Read(_)
                | SemihostingCommand::Seek(_)
                | SemihostingCommand::FileLength(_)
                | SemihostingCommand::Remove(_)
                | SemihostingCommand::Rename(_)
        )
    }

    pub fn handle(
        &mut self,
        command: SemihostingCommand,
        core: &mut Core<'_>,
        send: &mut impl FnMut(SemihostingEvent),
    ) -> anyhow::Result<()> {
        let mut send_output = |stream: &str, bytes: Vec<u8>| {
            send(SemihostingEvent::Output {
                stream: stream.into(),
                bytes,
            });
        };

        match command {
            SemihostingCommand::Open(request) => self.on_open(request, core),
            SemihostingCommand::Close(request) => self.on_close(request, core),
            SemihostingCommand::Write(request) => self.on_write(request, core, send_output),
            SemihostingCommand::WriteConsole(request) => {
                send_output("stdout", request.read(core)?.into_bytes());
                Ok(())
            }
            SemihostingCommand::Read(request) => self.on_read(request, core),
            SemihostingCommand::Seek(request) => self.on_seek(request, core),
            SemihostingCommand::FileLength(request) => self.on_file_length(request, core),
            SemihostingCommand::Remove(request) => on_remove(request, core),
            SemihostingCommand::Rename(request) => on_rename(request, core),
            _ => Ok(()),
        }
    }

    /// Returns the host handle of a target handle. Logs why there is none.
    fn host_handle(&self, action: &str, handle: u32) -> Option<u32> {
        match self.handles.get(handle) {
            Some(TargetHandle::Host { handle }) => Some(handle),
            Some(_) => {
                tracing::warn!(
                    "Target wanted to {action} the console handle {handle}, \
                    but probe-rs does not support this operation. Continuing..."
                );
                None
            }
            None => {
                tracing::warn!(
                    "Target wanted to {action} invalid file handle {handle}. Continuing..."
                );
                None
            }
        }
    }

    /// Runs a request on the host side. Logs a failure.
    fn run(&mut self, action: &str, request: HostRequest) -> Option<HostValue> {
        self.host
            .run(request)
            .inspect_err(|error| {
                tracing::warn!(
                    "Target wanted to {action} a file, but it failed: {error:?}. Continuing..."
                )
            })
            .ok()
    }

    fn on_open(&mut self, request: OpenRequest, core: &mut Core<'_>) -> anyhow::Result<()> {
        if request.path_is_too_long() {
            tracing::warn!("Target wanted to open a file with a too long path. Continuing...");
            return Ok(());
        }
        let path = request.path(core)?;

        let handle = if path == ":tt" {
            match request.mode().as_bytes().first() {
                Some(b'w') => TargetHandle::Stdout,
                Some(b'a') => TargetHandle::Stderr,
                _ => {
                    tracing::warn!(
                        "Target wanted to read from :tt, \
                        but probe-rs does not support this operation yet. Continuing..."
                    );
                    return Ok(());
                }
            }
        } else {
            let Some(mode) = open_mode(request.mode()) else {
                tracing::error!(
                    "Target wanted to open a file with invalid mode {}.",
                    request.mode()
                );
                return Ok(());
            };
            // The host side logs why an open fails.
            let Ok(HostValue::Opened { handle }) = self.host.run(HostRequest::Open { path, mode })
            else {
                return Ok(());
            };
            TargetHandle::Host { handle }
        };

        let handle = self.handles.add(handle);
        request.respond_with_handle(core, handle)?;
        Ok(())
    }

    fn on_close(&mut self, request: CloseRequest, core: &mut Core<'_>) -> anyhow::Result<()> {
        let target_handle = request.file_handle();
        let closed = match self.handles.get(target_handle) {
            Some(TargetHandle::Host { handle }) => {
                self.run("close", HostRequest::Close { handle }).is_some()
            }
            Some(_) => true,
            None => {
                tracing::warn!(
                    "Target wanted to close invalid file handle {target_handle}. Continuing..."
                );
                return Ok(());
            }
        };

        self.handles.remove(target_handle);
        if closed {
            request.success(core)?;
        }
        Ok(())
    }

    fn on_write(
        &mut self,
        request: WriteRequest,
        core: &mut Core<'_>,
        mut send_output: impl FnMut(&str, Vec<u8>),
    ) -> anyhow::Result<()> {
        let stream = match self.handles.get(request.file_handle()) {
            Some(TargetHandle::Stdout) => "stdout",
            Some(TargetHandle::Stderr) => "stderr",
            Some(TargetHandle::Host { handle }) => {
                let bytes = request.read(core)?;
                if let Some(HostValue::Written(written)) =
                    self.run("write to", HostRequest::Write { handle, bytes })
                {
                    request.write_status(core, (request.bytes_to_write() - written) as i32)?;
                }
                return Ok(());
            }
            None => {
                tracing::warn!(
                    "Target wanted to write to invalid file handle {}. Continuing...",
                    request.file_handle()
                );
                return Ok(());
            }
        };

        let bytes = request.read(core)?;
        let written = bytes.len() as u32;
        send_output(stream, bytes);
        request.write_status(core, (request.bytes_to_write() - written) as i32)?;
        Ok(())
    }

    /// Runs a request on the host handle of `target_handle`. Logs why it fails.
    fn call_host(
        &mut self,
        action: &str,
        target_handle: u32,
        request: impl FnOnce(u32) -> HostRequest,
    ) -> Option<HostValue> {
        let handle = self.host_handle(action, target_handle)?;
        self.run(action, request(handle))
    }

    fn on_read(&mut self, request: ReadRequest, core: &mut Core<'_>) -> anyhow::Result<()> {
        let len = request.bytes_to_read().min(MAX_TRANSFER_LEN);
        if let Some(HostValue::Read(bytes)) =
            self.call_host("read from", request.file_handle(), |handle| {
                HostRequest::Read { handle, len }
            })
        {
            request.write_buffer_to_target(core, &bytes)?;
        }
        Ok(())
    }

    fn on_seek(&mut self, request: SeekRequest, core: &mut Core<'_>) -> anyhow::Result<()> {
        let pos = request.position();
        if let Some(HostValue::Done) = self.call_host("seek in", request.file_handle(), |handle| {
            HostRequest::Seek { handle, pos }
        }) {
            request.success(core)?;
        }
        Ok(())
    }

    fn on_file_length(
        &mut self,
        request: FileLengthRequest,
        core: &mut Core<'_>,
    ) -> anyhow::Result<()> {
        if let Some(HostValue::Length(length)) =
            self.call_host("read the file length of", request.file_handle(), |handle| {
                HostRequest::FileLength { handle }
            })
        {
            request.write_length(core, length as i32)?;
        }
        Ok(())
    }
}

fn on_remove(request: RemoveRequest, core: &mut Core<'_>) -> anyhow::Result<()> {
    let path = request.path(core)?;

    tracing::warn!(
        "Target wanted to remove file {path:?}, \
        but probe-rs does not support this operation yet. Continuing..."
    );

    Ok(())
}

fn on_rename(request: RenameRequest, core: &mut Core<'_>) -> anyhow::Result<()> {
    let from_path = request.from_path(core)?;
    let to_path = request.to_path(core)?;

    tracing::warn!(
        "Target wanted to rename file {from_path:?} to {to_path:?}, \
        but probe-rs does not support this operation yet. Continuing..."
    );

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

    const HOST: TargetHandle = TargetHandle::Host { handle: 7 };

    #[test]
    fn handle_zero_is_invalid() {
        let mut table = HandleTable::default();
        table.add(HOST);

        assert!(table.get(0).is_none());
        table.remove(0);
        assert!(table.get(1).is_some());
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
    fn an_unknown_mode_has_no_value() {
        assert_eq!(open_mode("r+b"), Some(OpenMode::ReadUpdate));
        assert_eq!(open_mode("unknown"), None);
    }
}
