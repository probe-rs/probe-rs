use std::io::{Read, Write};
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::UnixStream;

use crate::probe::{
    DebugProbeError, ProbeCreationError,
    glasgow::mux::{DiscoveryError, hexdump},
};

trait ReadWrite: Read + Write {}

impl ReadWrite for TcpStream {}
#[cfg(unix)]
impl ReadWrite for UnixStream {}

pub struct GlasgowNetDevice(Box<dyn ReadWrite + Send>);

impl GlasgowNetDevice {
    /// Connects to the Glasgow at `addr`, given as `host:port`.
    pub fn connect_tcp(addr: &str) -> Result<Self, ProbeCreationError> {
        let stream = TcpStream::connect(addr).map_err(DiscoveryError::ConnectionFailed)?;
        tracing::info!("opened Glasgow Interface Explorer (tcp:{addr})");
        Ok(Self(Box::new(stream)))
    }

    /// Connects to the Glasgow at the Unix socket `path`.
    pub fn connect_unix(path: &str) -> Result<Self, ProbeCreationError> {
        cfg_select! {
            unix => {
                let stream = UnixStream::connect(path).map_err(DiscoveryError::ConnectionFailed)?;
                tracing::info!("opened Glasgow Interface Explorer (unix:{path})");
                Ok(Self(Box::new(stream)))
            }
            _ => {
                let _ = path;
                let error = std::io::ErrorKind::Unsupported.into();
                Err(DiscoveryError::ConnectionFailed(error).into())
            }
        }
    }

    pub fn transfer(
        &mut self,
        output: Vec<u8>,
        mut input: impl FnMut(Vec<u8>) -> Result<bool, DebugProbeError>,
    ) -> Result<(), DebugProbeError> {
        if !output.is_empty() {
            tracing::trace!("send: {}", hexdump(&output));
            self.0.write(&output).map_err(DebugProbeError::Usb)?;
        }
        let mut buffer = Vec::new();
        while !input(buffer)? {
            buffer = vec![0; 65536];
            let buffer_len = self.0.read(&mut buffer[..]).map_err(DebugProbeError::Usb)?;
            buffer.truncate(buffer_len);
            tracing::trace!("recv: {}", hexdump(&buffer));
        }
        Ok(())
    }
}
