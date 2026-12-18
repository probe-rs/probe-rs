use crate::util::stream_decoder::DecodedData;
use postcard_schema::Schema;
use probe_rs::rtt::{self, DownChannel, Error, Rtt, UpChannel};
use probe_rs::{MemoryAccessPort, MemoryInterface, Session, Target, config::MemoryRegion};
use probe_rs_rpc::rtt_config::{ChannelMode, RttChannelConfig};
use probe_rs_target::RegionMergeIterator;
use serde::{Deserialize, Serialize};
use std::ops::Range;

pub(crate) mod client;

pub trait RttDataHandler {
    async fn on_binary_data(&mut self, data: &[u8]) -> Result<(), Error> {
        self.on_string_data(DecodedData::Binary(data).to_string())
            .await
    }

    async fn on_string_data(&mut self, data: String) -> Result<(), Error>;
}

/// Returns the first memory port that reaches all of `ranges`.
fn port_reaching(target: &Target, ranges: &[Range<u64>]) -> Option<usize> {
    target.memory_ports.iter().position(|port| {
        let regions = target
            .memory_map
            .iter()
            .filter(|region| region.accessible_by(&port.name))
            .filter_map(MemoryRegion::as_ram_region)
            .merge_consecutive()
            .collect::<Vec<_>>();
        ranges.iter().all(|range| {
            regions
                .iter()
                .any(|region| region.range.start <= range.start && range.end <= region.range.end)
        })
    })
}

/// Memory access for RTT, through a memory port when one reaches the RTT memory.
pub fn rtt_access<'s>(
    session: &'s mut Session,
    client: &mut client::RttClient,
) -> Result<MemoryAccessPort<'s>, probe_rs::Error> {
    let port = client.memory_port(&session.core(client.core_id())?);
    match port {
        Some(index) => session.memory_access_port(index),
        None => session
            .core(client.core_id())
            .map(MemoryAccessPort::new_for_core),
    }
}

pub(crate) fn from_wire_channel_mode(mode: ChannelMode) -> rtt::ChannelMode {
    match mode {
        ChannelMode::NoBlockSkip => rtt::ChannelMode::NoBlockSkip,
        ChannelMode::NoBlockTrim => rtt::ChannelMode::NoBlockTrim,
        ChannelMode::BlockIfFull => rtt::ChannelMode::BlockIfFull,
    }
}

pub(crate) fn to_wire_channel_mode(mode: rtt::ChannelMode) -> ChannelMode {
    match mode {
        rtt::ChannelMode::NoBlockSkip => ChannelMode::NoBlockSkip,
        rtt::ChannelMode::NoBlockTrim => ChannelMode::NoBlockTrim,
        rtt::ChannelMode::BlockIfFull => ChannelMode::BlockIfFull,
    }
}

/// The initial configuration for RTT (Real Time Transfer). This configuration is complimented with the additional information specified for each of the channels in `RttChannel`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, Schema)]
pub struct RttConfig {
    #[serde(default, rename = "rttEnabled")]
    pub enabled: bool,

    /// Configure data_format and show_timestamps for select channels
    #[serde(default = "Vec::new", rename = "rttChannelFormats")]
    pub channels: Vec<RttChannelConfig>,

    /// Default channel configuration.
    #[serde(default)]
    pub default_config: RttChannelConfig,
}

impl RttConfig {
    /// Returns the configuration for the specified channel number, if it exists.
    pub fn channel_config(&self, channel_number: u32) -> &RttChannelConfig {
        self.channels
            .iter()
            .find(|ch| ch.channel_number == Some(channel_number))
            .unwrap_or(&self.default_config)
    }
}

/// The most bytes that one poll reads from an up channel. The size of a channel's buffer comes from
/// target memory, and on a target without a memory map nothing checks it, so the host does not
/// allocate a buffer of that size. A fuller channel drains over several polls.
const MAX_POLL_SIZE: usize = 1024 * 1024;

#[derive(Debug)]
pub struct RttActiveUpChannel {
    pub up_channel: UpChannel,

    /// If set, the original mode of the channel before we first changed it. Upon exit we should do
    /// our best to restore the original mode.
    original_mode: Option<ChannelMode>,
}

impl RttActiveUpChannel {
    pub fn new(up_channel: UpChannel) -> Self {
        Self {
            up_channel,
            original_mode: None,
        }
    }

    pub fn change_mode(
        &mut self,
        core: &mut impl MemoryInterface,
        mode: ChannelMode,
    ) -> Result<(), Error> {
        if self.original_mode.is_none() {
            self.original_mode = Some(to_wire_channel_mode(self.up_channel.mode(core)?));
        }
        self.up_channel.set_mode(core, from_wire_channel_mode(mode))
    }

    pub fn channel_name(&self) -> String {
        self.up_channel
            .name()
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("Unnamed RTT up channel - {}", self.up_channel.number()))
    }

    /// Returns the buffer size in bytes. Note that the usable size is one byte less due to how the
    /// ring buffer is implemented.
    pub fn buffer_size(&self) -> usize {
        self.up_channel.buffer_size()
    }

    pub fn number(&self) -> u32 {
        self.up_channel.number() as u32
    }

    /// Clean up temporary changes made to the channel.
    pub fn clean_up(&mut self, core: &mut impl MemoryInterface) -> Result<(), Error> {
        if let Some(mode) = self.original_mode.take() {
            self.up_channel
                .set_mode(core, from_wire_channel_mode(mode))?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct RttActiveDownChannel {
    pub down_channel: DownChannel,
}

impl RttActiveDownChannel {
    pub fn new(down_channel: DownChannel) -> Self {
        Self { down_channel }
    }

    pub fn channel_name(&self) -> String {
        self.down_channel
            .name()
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("Unnamed RTT down channel - {}", self.down_channel.number()))
    }

    /// Returns the buffer size in bytes. Note that the usable size is one byte less due to how the
    /// ring buffer is implemented.
    pub fn buffer_size(&self) -> usize {
        self.down_channel.buffer_size()
    }

    pub fn number(&self) -> u32 {
        self.down_channel.number() as u32
    }

    /// Writes as much of `data` as the target's buffer accepts, returning how many
    /// bytes were taken. This does not block: a caller that discards the count
    /// cannot know what to retry, and silently loses the remainder.
    pub fn write(
        &mut self,
        core: &mut impl MemoryInterface,
        data: impl AsRef<[u8]>,
    ) -> Result<usize, Error> {
        self.down_channel.write(core, data.as_ref())
    }
}

/// Once an active connection with the Target RTT control block has been established, we configure
/// each of the active channels, and hold essential state information for successful communication.
#[derive(Debug)]
pub struct RttConnection {
    control_block_addr: u64,
    control_block_size: u64,
    pub active_up_channels: Vec<RttActiveUpChannel>,
    pub active_down_channels: Vec<RttActiveDownChannel>,
    /// The data of the last poll of any up channel, as large as the largest up channel, up to
    /// [`MAX_POLL_SIZE`].
    poll_buffer: Box<[u8]>,
}

impl RttConnection {
    /// RttActiveTarget collects references to all the `RttActiveChannel`s, for latter polling/pushing of data.
    pub fn new(rtt: Rtt) -> Result<Self, Error> {
        let control_block_addr = rtt.ptr();
        let control_block_size = rtt.size() as u64;

        let active_up_channels = rtt
            .up_channels
            .into_iter()
            .map(RttActiveUpChannel::new)
            .collect::<Vec<_>>();

        let active_down_channels = rtt
            .down_channels
            .into_iter()
            .map(RttActiveDownChannel::new)
            .collect::<Vec<_>>();

        let poll_size = active_up_channels
            .iter()
            .map(RttActiveUpChannel::buffer_size)
            .max()
            .unwrap_or_default()
            .min(MAX_POLL_SIZE);

        Ok(Self {
            control_block_addr,
            control_block_size,
            active_up_channels,
            active_down_channels,
            poll_buffer: vec![0; poll_size].into_boxed_slice(),
        })
    }

    /// The memory used by the control block and the channel buffers.
    fn memory_ranges(&self) -> impl Iterator<Item = Range<u64>> + '_ {
        let control_block =
            self.control_block_addr..self.control_block_addr + self.control_block_size;
        let up = self.active_up_channels.iter().map(|c| {
            let start = c.up_channel.buffer_address();
            start..start + c.up_channel.buffer_size() as u64
        });
        let down = self.active_down_channels.iter().map(|c| {
            let start = c.down_channel.buffer_address();
            start..start + c.down_channel.buffer_size() as u64
        });
        std::iter::once(control_block).chain(up).chain(down)
    }

    /// Returns the first memory port that reaches all RTT memory.
    fn memory_port(&self, target: &Target) -> Option<usize> {
        port_reaching(target, &self.memory_ranges().collect::<Vec<_>>())
    }

    /// The polls that read a full up channel, at least one.
    pub fn polls_to_empty(&self, channel_idx: u32) -> usize {
        self.active_up_channels
            .get(channel_idx as usize)
            .map_or(1, |channel| {
                channel
                    .buffer_size()
                    .div_ceil(self.poll_buffer.len().max(1))
                    .max(1)
            })
    }

    /// Reads the available data of an up channel, at most [`MAX_POLL_SIZE`] bytes.
    pub fn poll_channel(
        &mut self,
        core: &mut impl MemoryInterface,
        channel_idx: u32,
    ) -> Result<&[u8], Error> {
        let channel_idx = channel_idx as usize;
        let channel = self
            .active_up_channels
            .get_mut(channel_idx)
            .ok_or(Error::MissingChannel(channel_idx))?;
        let read = channel.up_channel.read(core, &mut self.poll_buffer)?;
        Ok(&self.poll_buffer[..read])
    }

    /// Send data to a down channel, returning how many bytes it accepted.
    pub fn write_down_channel(
        &mut self,
        core: &mut impl MemoryInterface,
        channel_idx: u32,
        data: impl AsRef<[u8]>,
    ) -> Result<usize, Error> {
        let channel_idx = channel_idx as usize;
        if let Some(channel) = self.active_down_channels.get_mut(channel_idx) {
            channel.write(core, data)
        } else {
            Err(Error::MissingChannel(channel_idx))
        }
    }

    /// Clean up temporary changes made to the channels.
    pub fn clean_up(&mut self, core: &mut impl MemoryInterface) -> Result<(), Error> {
        for channel in self.active_up_channels.iter_mut() {
            channel.clean_up(core)?;
        }
        Ok(())
    }

    /// Overwrites the control block with zeros. This is useful after resets.
    pub fn clear_control_block(&mut self, core: &mut impl MemoryInterface) -> Result<(), Error> {
        let zeros = vec![0; Rtt::control_block_size()];
        core.write(self.control_block_addr, &zeros)?;
        self.active_down_channels.clear();
        self.active_up_channels.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use probe_rs::{rtt, test::MockMemory};

    #[test]
    fn each_poll_returns_the_data_of_its_own_channel() {
        const CONTROL_BLOCK: u64 = 0x2000_0000;
        const LARGE: u32 = 0x2000_1000;
        const SMALL: u32 = 0x2000_2000;

        let mut memory = MockMemory::new();
        let mut control_block = Rtt::RTT_ID.to_vec();
        // Two up channels without a name: buffer, size, write and read offsets, flags.
        for word in [2, 0, 0, SMALL, 16, 3, 0, 0, 0, LARGE, 64, 40, 0, 0] {
            control_block.extend_from_slice(&u32::to_le_bytes(word));
        }
        memory.add_range(CONTROL_BLOCK, control_block);
        memory.add_range(LARGE.into(), vec![1; 64]);
        memory.add_range(SMALL.into(), vec![2; 16]);

        let target = rtt::RttTarget {
            is_64_bit: false,
            memory_regions: vec![],
        };
        let rtt = Rtt::attach_at(&mut memory, &target, CONTROL_BLOCK).unwrap();
        let mut connection = RttConnection::new(rtt).unwrap();

        assert_eq!(connection.poll_channel(&mut memory, 1).unwrap(), [1; 40]);
        assert_eq!(connection.poll_channel(&mut memory, 0).unwrap(), [2; 3]);
    }

    #[test]
    fn channel_mode_wire_conversion_round_trips() {
        for mode in [
            rtt::ChannelMode::NoBlockSkip,
            rtt::ChannelMode::NoBlockTrim,
            rtt::ChannelMode::BlockIfFull,
        ] {
            assert_eq!(from_wire_channel_mode(to_wire_channel_mode(mode)), mode);
        }
    }
}
