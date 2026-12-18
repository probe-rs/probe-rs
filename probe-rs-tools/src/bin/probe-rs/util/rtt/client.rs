use crate::util::rtt::{
    RttActiveDownChannel, RttActiveUpChannel, RttConfig, RttConnection, port_reaching,
};
use probe_rs::{
    Core, MemoryInterface, Target,
    config::MemoryRegion,
    flashing::FlashLoader,
    rtt::{Error, Rtt, RttTarget, ScanRegion},
};
use probe_rs_rpc::rtt_config::ChannelMode;
use std::ops::Range;
use std::time::{Duration, Instant};

/// How long the control block may be missing before the user is told about it.
const MISSING_CONTROL_BLOCK_WARNING_DELAY: Duration = Duration::from_secs(5);

/// Tracks a control block that has not been found, so that the user is only told once per
/// attach. Reset by replacing it with the default value.
#[derive(Default)]
struct MissingControlBlock {
    /// When we first failed to find the control block since we were last attached.
    since: Option<Instant>,

    /// Whether the user has been told that the control block is missing.
    warned: bool,
}

impl MissingControlBlock {
    fn not_found(&mut self) {
        self.since.get_or_insert_with(Instant::now);
    }

    /// Returns true once the control block has been missing for `delay`, and only the first
    /// time that is the case since we were last attached.
    fn should_warn(&mut self, delay: Duration) -> bool {
        if self.warned {
            return false;
        }

        self.warned = self.since.is_some_and(|since| since.elapsed() >= delay);
        self.warned
    }
}

pub struct RttClient {
    pub scan_region: ScanRegion,
    channel_modes: Vec<Option<ChannelMode>>,
    need_configure: bool,

    /// The internal RTT handle, if we have successfully attached to the target.
    target: Option<RttConnection>,
    last_control_block_address: Option<u64>,

    /// If the control block is initialized by the flasher, this flag is used to prevent
    /// clearing the control block when the target is reset.
    disallow_clearing_rtt_header: bool,

    /// If false, don't try to attach to the target.
    try_attaching: bool,

    /// Whether we have polled data since the last time the control block was corrupted. Used to
    /// prevent spamming the log with messages about corrupted control blocks.
    polled_data: bool,

    /// How long the control block has been missing, and whether the user was told. Used to
    /// only warn once per attach.
    missing_control_block: MissingControlBlock,

    /// The core used to poll the target.
    core_id: usize,

    /// Whether the user was told that RTT is polled through the core.
    warned_core_polling: bool,

    /// The memory port the next attach goes through, or `None` for the core.
    attach_port: Option<usize>,

    /// Whether attaching through a memory port failed, so attaching uses the core.
    port_attach_failed: bool,

    /// What RTT needs to know about the target, for the path the next attach takes.
    attach_target: Option<RttTarget>,

    /// The most bytes that one read of target memory may take: the poll buffer, and each piece of a
    /// RAM scan.
    max_read_size: usize,
}

impl RttClient {
    pub fn new(
        config: RttConfig,
        scan_region: ScanRegion,
        target: &Target,
        max_read_size: usize,
    ) -> Self {
        let core_id = if let ScanRegion::Exact(address) = scan_region {
            target.core_index_by_address(address).unwrap_or(0)
        } else {
            0
        };
        Self {
            scan_region,
            channel_modes: config.channels.iter().map(|c| c.mode).collect(),
            need_configure: true,

            target: None,
            last_control_block_address: None,
            disallow_clearing_rtt_header: false,
            try_attaching: true,
            polled_data: false,
            missing_control_block: MissingControlBlock::default(),
            core_id,
            warned_core_polling: false,
            attach_port: None,
            port_attach_failed: false,
            attach_target: None,
            max_read_size,
        }
    }

    /// Learn from `loader` whether the download initializes the RTT control
    /// block, and allow or disallow clearing the block accordingly.
    ///
    /// When using RTT with a program in flash, the RTT header will be moved to RAM on
    /// startup, so clearing it before startup is ok. However, if we're downloading to the
    /// header's final address in RAM, then it's not relocated on startup and we should not
    /// clear it. This impacts static RTT headers, like used in defmt_rtt.
    pub fn configure_from_loader(&mut self, loader: &FlashLoader) {
        // An image replaces the one this client learned from, thus this
        // assigns rather than only disallows.
        self.disallow_clearing_rtt_header = match self.scan_region {
            ScanRegion::Exact(address) => loader.has_data_for_address(address),
            _ => false,
        };

        if self.disallow_clearing_rtt_header {
            tracing::debug!(
                "RTT control block is initialized by flash loader. Disabling clearing."
            );
        }
    }

    /// Returns the memory port to access RTT through, or `None` to use `core`.
    ///
    /// A memory port is used when it reaches the control block and, once attached, all channel
    /// buffers.
    pub fn memory_port(&mut self, core: &Core) -> Option<usize> {
        let port = self.select_memory_port(core);
        if !self.is_attached() {
            let port_target = port
                .and_then(|port| RttTarget::for_memory_port(core.target(), port, core.is_64_bit()));
            self.attach_target = Some(port_target.unwrap_or_else(|| RttTarget::from(core)));
        }
        port
    }

    fn select_memory_port(&mut self, core: &Core) -> Option<usize> {
        let target = core.target();
        if target.memory_ports.is_empty() {
            return None;
        }

        let Some(connection) = self.target.as_ref() else {
            let address = match self.scan_region {
                ScanRegion::Exact(address) => Some(address),
                _ => self.last_control_block_address,
            };
            let port = address
                .filter(|_| !self.port_attach_failed)
                .and_then(|address| {
                    let control_block = address..address + Rtt::control_block_size() as u64;
                    port_reaching(target, std::slice::from_ref(&control_block))
                });
            self.attach_port = port;
            return port;
        };

        let port = connection.memory_port(target);
        // A re-attach goes through the same path as the polling.
        self.attach_port = port;
        if port.is_some() {
            self.port_attach_failed = false;
        } else if !self.warned_core_polling {
            self.warned_core_polling = true;
            tracing::warn!(
                "No memory port reaches the RTT control block and buffers, so RTT is polled \
                 through the core, which may halt it. Place them in memory a memory port can \
                 reach to poll RTT while the core runs."
            );
        }
        port
    }

    pub fn is_attached(&self) -> bool {
        self.target.is_some()
    }

    fn try_attach_impl(&mut self, core: &mut impl MemoryInterface) -> Result<bool, Error> {
        if self.is_attached() {
            return Ok(true);
        }

        let Some(rtt_target) = self.attach_target.clone() else {
            if self.try_attaching {
                tracing::debug!("Failed to attach - no memory access selected yet");
            }
            return Ok(false);
        };
        let Some(location) = self.find_control_block(core, &rtt_target)? else {
            return Ok(false);
        };

        let rtt = match Rtt::attach_at(core, &rtt_target, location) {
            Ok(rtt) => rtt,
            Err(Error::ControlBlockNotFound) => {
                self.last_control_block_address = None;
                tracing::debug!("Failed to attach - control block not found");
                self.missing_control_block.not_found();
                return Ok(false);
            }
            Err(Error::ControlBlockCorrupted(error)) => {
                tracing::debug!("Failed to attach - control block corrupted: {}", error);
                return Ok(false);
            }
            Err(error @ Error::BufferNotReachable { .. }) => {
                tracing::debug!("Failed to attach - {error}");
                self.port_attach_failed |= self.attach_port.is_some();
                return Ok(false);
            }
            Err(error) => return Err(error),
        };

        match RttConnection::new(rtt, self.max_read_size) {
            Ok(rtt) => {
                self.target = Some(rtt);
                self.missing_control_block = MissingControlBlock::default();
            }
            Err(Error::ControlBlockCorrupted(error)) => {
                tracing::debug!("Failed to attach - control block corrupted: {}", error);
            }
            Err(error) => return Err(error),
        };

        self.need_configure = true;
        Ok(self.target.is_some())
    }

    /// Returns the address of the control block, without reading the block, or `None` if it
    /// has not been found.
    fn find_control_block(
        &mut self,
        core: &mut impl MemoryInterface,
        rtt_target: &RttTarget,
    ) -> Result<Option<u64>, Error> {
        if !self.try_attaching {
            return Ok(None);
        }

        if let Some(location) = self.last_control_block_address {
            return Ok(Some(location));
        }

        match self.scan(core, rtt_target) {
            Ok(location) => {
                self.last_control_block_address = Some(location);
                Ok(Some(location))
            }
            Err(Error::ControlBlockNotFound) => {
                tracing::debug!("Failed to attach - control block not found");
                self.missing_control_block.not_found();
                Ok(None)
            }
            Err(Error::NoControlBlockLocation) => {
                tracing::debug!("Failed to attach - control block location not specified");
                self.try_attaching = false;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub fn try_attach(&mut self, core: &mut impl MemoryInterface) -> Result<bool, Error> {
        let attached = self.try_attach_impl(core)?;

        if attached && self.need_configure {
            self.configure(core)?;
            self.need_configure = false;
        }

        Ok(self.is_attached())
    }

    /// Tells the user, once, that the control block has not shown up. Attaching fails silently
    /// while the firmware has yet to initialize RTT, which looks the same as firmware that
    /// never does, or an ELF file that does not match the firmware on the target.
    pub(crate) fn warn_if_control_block_is_missing(&mut self) {
        if !self
            .missing_control_block
            .should_warn(MISSING_CONTROL_BLOCK_WARNING_DELAY)
        {
            return;
        }

        let delay = MISSING_CONTROL_BLOCK_WARNING_DELAY.as_secs();
        match self.scan_region {
            ScanRegion::Exact(address) => tracing::warn!(
                "No RTT control block found at {address:#010x} after {delay} seconds. \
                 The ELF file may not match the firmware on the target, or the firmware \
                 has not initialized RTT. Still trying to attach."
            ),
            _ => tracing::warn!(
                "No RTT control block found after {delay} seconds. The firmware may not \
                 have initialized RTT. Still trying to attach."
            ),
        }
    }

    pub fn poll_channel(
        &mut self,
        core: &mut impl MemoryInterface,
        channel: u32,
    ) -> Result<&[u8], Error> {
        self.try_attach(core)?;

        let Some(target) = &mut self.target else {
            return Ok(&[]);
        };
        let read = match target.poll_channel(core, channel).map(<[u8]>::len) {
            Ok(read) => read,

            Err(Error::ControlBlockCorrupted(error)) => {
                if self.polled_data {
                    tracing::warn!("RTT control block corrupted ({error}), re-attaching");
                }
                self.target = None;
                self.polled_data = false;
                return Ok(&[]);
            }
            Err(Error::ReadPointerChanged) => {
                if self.polled_data {
                    tracing::warn!("RTT read pointer changed, re-attaching");
                }
                self.target = None;
                self.polled_data = false;
                return Ok(&[]);
            }

            Err(other) => return Err(other),
        };
        self.polled_data = true;

        Ok(self
            .target
            .as_ref()
            .map_or(&[], |target| &target.poll_buffer[..read]))
    }

    /// Finds the control block. A RAM region larger than `max_read_size` is scanned in pieces, so
    /// that the scan does not read it all at once.
    fn scan(&self, core: &mut impl MemoryInterface, rtt_target: &RttTarget) -> Result<u64, Error> {
        let Some(ram) = self.ram_to_split(rtt_target) else {
            return Rtt::find_control_block(core, rtt_target, &self.scan_region);
        };

        let max = self.max_read_size as u64;
        let mut found = Vec::new();
        for piece in ram.into_iter().flat_map(|range| scan_pieces(range, max)) {
            match Rtt::find_control_block(core, rtt_target, &ScanRegion::Ranges(vec![piece])) {
                Ok(address) => found.push(address),
                Err(Error::ControlBlockNotFound) => {}
                Err(error) => return Err(error),
            }
        }
        match found.as_slice() {
            [] => Err(Error::ControlBlockNotFound),
            [address] => Ok(*address),
            _ => Err(Error::MultipleControlBlocksFound(found)),
        }
    }

    /// The RAM ranges that a `Ram` scan reads, if one of them is larger than `max_read_size`.
    fn ram_to_split(&self, rtt_target: &RttTarget) -> Option<Vec<Range<u64>>> {
        let ScanRegion::Ram = self.scan_region else {
            return None;
        };
        let ram = rtt_target
            .memory_regions
            .iter()
            .filter_map(MemoryRegion::as_ram_region)
            .filter(|ram| !ram.is_alias)
            .map(|ram| ram.range.clone())
            .collect::<Vec<_>>();
        ram.iter()
            .any(|range| range.end.saturating_sub(range.start) > self.max_read_size as u64)
            .then_some(ram)
    }

    /// Reads up to a full channel, so that the last poll at the end of a run shows all that the
    /// firmware wrote before it stopped. Each poll reads at most
    /// `max_read_size` bytes, and
    /// `output` gets the data of each poll. Returns whether any data came.
    pub(crate) fn drain_channel<E: From<Error>>(
        &mut self,
        core: &mut impl MemoryInterface,
        channel: u32,
        mut output: impl FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<bool, E> {
        self.try_attach(core)?;
        // A poll that loses the control block detaches the channels.
        let polls = self
            .target
            .as_ref()
            .map_or(1, |target| target.polls_to_empty(channel));

        let mut received = false;
        for _ in 0..polls {
            let data = self.poll_channel(core, channel)?;
            if data.is_empty() {
                break;
            }
            received = true;
            output(data)?;
        }
        Ok(received)
    }

    /// Writes as much of `input` as the target accepts, returning that count.
    /// Returns 0 if RTT is not attached yet, in which case nothing was sent.
    pub(crate) fn write_down_channel(
        &mut self,
        core: &mut impl MemoryInterface,
        channel: u32,
        input: impl AsRef<[u8]>,
    ) -> Result<usize, Error> {
        self.try_attach(core)?;

        let Some(target) = self.target.as_mut() else {
            return Ok(0);
        };

        target.write_down_channel(core, channel, input)
    }

    pub fn clean_up(&mut self, core: &mut impl MemoryInterface) -> Result<(), Error> {
        self.need_configure = true;

        if let Some(target) = self.target.as_mut() {
            target.clean_up(core)?;
        }

        Ok(())
    }

    /// This function prevents probe-rs from attaching to an RTT control block that is not
    /// supposed to be valid. This is useful when probe-rs has reset the MCU before attaching,
    /// or during/after flashing, when the MCU has not yet been started.
    pub(crate) fn clear_control_block(
        &mut self,
        core: &mut impl MemoryInterface,
    ) -> Result<(), Error> {
        if self.disallow_clearing_rtt_header {
            tracing::debug!("Not clearing RTT control block");
            return Ok(());
        }

        tracing::debug!("Clearing RTT control block");
        if let Some(mut target) = self.target.take() {
            target.clear_control_block(core)
        } else {
            self.clear_unattached_control_block(core)
        }
    }

    /// Clears the control block without attaching to it. Attaching follows the channel name
    /// pointers, which in a stale block can point at memory that is not readable before the
    /// firmware runs, such as flash that the cache does not map yet. On some chips (ESP32-S31)
    /// such a read never completes and wedges the system bus.
    fn clear_unattached_control_block(
        &mut self,
        core: &mut impl MemoryInterface,
    ) -> Result<(), Error> {
        if let Some(rtt_target) = self.attach_target.clone() {
            self.find_control_block(core, &rtt_target)?;
        }

        // There's nothing we can do if we don't know where the control block is.
        let Some(location) = self.last_control_block_address.take() else {
            return Ok(());
        };

        // While the entire block isn't valid in itself, some parts of it may be.
        // Depending on the firmware, the control block may be initialized in such
        // an order where probe-rs can attach to it before it is fully valid.
        if let ScanRegion::Exact(scan_location) = self.scan_region {
            // If we know the exact location where a control block should be, we can clear
            // the whole block.
            if location == scan_location {
                if self.attach_target.as_ref().is_some_and(|t| t.is_64_bit) {
                    const SIZE_64B: usize = 16 + 2 * 8;
                    core.write_8(location, &[0; SIZE_64B])?;
                } else {
                    const SIZE_32B: usize = 16 + 2 * 4;
                    core.write_8(location, &[0; SIZE_32B])?;
                }
            }
        } else {
            // If we have to scan for the location or we somehow found the magic string
            // somewhere else, we can only clear the magic string.
            let mut magic = [0; Rtt::RTT_ID.len()];
            core.read_8(location, &mut magic)?;
            if magic == Rtt::RTT_ID {
                core.write_8(location, &[0; 16])?;
            }
        }

        Ok(())
    }

    pub(crate) fn up_channels(&self) -> &[RttActiveUpChannel] {
        self.target
            .as_ref()
            .map(|t| t.active_up_channels.as_slice())
            .unwrap_or_default()
    }

    pub(crate) fn down_channels(&self) -> &[RttActiveDownChannel] {
        self.target
            .as_ref()
            .map(|t| t.active_down_channels.as_slice())
            .unwrap_or_default()
    }

    pub(crate) fn core_id(&self) -> usize {
        self.core_id
    }

    pub(crate) fn configure(&mut self, core: &mut impl MemoryInterface) -> Result<(), Error> {
        let Some(target) = self.target.as_mut() else {
            return Ok(());
        };

        for channel in target.active_up_channels.as_mut_slice() {
            let channel_mode = self
                .channel_modes
                .get(channel.up_channel.number())
                .copied()
                .unwrap_or_else(|| {
                    if channel.channel_name() == "defmt" {
                        // defmt channel is always blocking
                        Some(ChannelMode::BlockIfFull)
                    } else {
                        None
                    }
                });

            if let Some(mode) = channel_mode {
                channel.change_mode(core, mode)?;
            }
        }

        Ok(())
    }
}

/// Splits `range` into pieces of at most `max` bytes, each at a word-aligned offset. A piece ends
/// an RTT ID less one byte after the next one starts, so that each ID is in exactly one piece.
fn scan_pieces(range: Range<u64>, max: u64) -> impl Iterator<Item = Range<u64>> {
    let overlap = Rtt::RTT_ID.len() as u64 - 1;
    // A piece holds an ID and a word more, so that the scan moves forward.
    let max = max.max(overlap + 4);
    let step = (max - overlap) & !3;
    let len = step + overlap;
    let range_end = range.end;
    let end = move |start: u64| range_end.min(start.saturating_add(len));

    std::iter::successors(Some(range.start), move |&start| {
        (end(start) < range_end).then(|| start + step)
    })
    .map(move |start| start..end(start))
}

#[cfg(test)]
mod test {
    use super::*;
    use probe_rs::{config::Registry, test::MockMemory};

    const CONTROL_BLOCK: u64 = 0x2000_0000;
    const ELSEWHERE: u64 = 0x2000_1000;

    fn target() -> Target {
        Registry::from_builtin_families()
            .get_target_by_name("nRF52833_xxAA")
            .unwrap()
    }

    fn loader_writing(target: &Target, address: u64) -> FlashLoader {
        let mut loader = target.flash_loader();
        loader.add_data(address, &[0; 16]).unwrap();
        loader
    }

    fn client(target: &Target) -> RttClient {
        RttClient::new(
            RttConfig::default(),
            ScanRegion::Exact(CONTROL_BLOCK),
            target,
            usize::MAX,
        )
    }

    #[test]
    fn a_control_block_that_the_download_writes_is_not_cleared() {
        let target = target();
        let mut client = client(&target);

        client.configure_from_loader(&loader_writing(&target, CONTROL_BLOCK));

        assert!(client.disallow_clearing_rtt_header);
    }

    #[test]
    fn a_control_block_that_the_program_initializes_is_cleared() {
        let target = target();
        let mut client = client(&target);

        client.configure_from_loader(&loader_writing(&target, ELSEWHERE));

        assert!(!client.disallow_clearing_rtt_header);
    }

    #[test]
    fn a_later_image_decides_again_whether_the_control_block_is_cleared() {
        let target = target();
        let mut client = client(&target);

        client.configure_from_loader(&loader_writing(&target, CONTROL_BLOCK));
        client.configure_from_loader(&loader_writing(&target, ELSEWHERE));

        assert!(!client.disallow_clearing_rtt_header);
    }

    #[test]
    fn a_scanned_control_block_is_cleared() {
        let target = target();
        let mut client = RttClient::new(RttConfig::default(), ScanRegion::Ram, &target, usize::MAX);

        client.configure_from_loader(&loader_writing(&target, CONTROL_BLOCK));

        assert!(!client.disallow_clearing_rtt_header);
    }

    #[test]
    fn a_stale_control_block_is_cleared_without_reading_its_channel_names() {
        // The name points into flash, which the mock does not have: reading it panics, like
        // the read that never completes on a chip whose flash is not mapped yet.
        const NAME_IN_FLASH: u32 = 0x1bd4;
        const BUFFER: u32 = 0x2000_0100;

        let target = target();
        let mut memory = MockMemory::new();
        let mut control_block = Rtt::RTT_ID.to_vec();
        for word in [1, 0, NAME_IN_FLASH, BUFFER, 64, 0, 0, 0] {
            control_block.extend_from_slice(&u32::to_le_bytes(word));
        }
        memory.add_range(CONTROL_BLOCK, control_block);

        let mut client = client(&target);
        client.attach_target = Some(RttTarget {
            is_64_bit: false,
            memory_regions: target.memory_map.clone(),
        });

        client.clear_control_block(&mut memory).unwrap();

        // The ID and the channel counts.
        let mut header = [0xff; 24];
        memory.read_8(CONTROL_BLOCK, &mut header).unwrap();
        assert_eq!(header, [0; 24]);
    }

    #[test]
    fn a_channel_larger_than_one_poll_is_drained_whole() {
        const BUFFER: u32 = 0x2000_1000;
        const MAX_READ_SIZE: usize = 16;
        let size = 40;
        let written = 33;

        let mut memory = MockMemory::new();
        let mut control_block = Rtt::RTT_ID.to_vec();
        // One up channel without a name: buffer, size, write and read offsets, flags.
        for word in [1, 0, 0, BUFFER, size as u32, written as u32, 0, 0] {
            control_block.extend_from_slice(&u32::to_le_bytes(word));
        }
        memory.add_range(CONTROL_BLOCK, control_block);
        let data = (0..size).map(|i| i as u8).collect::<Vec<_>>();
        memory.add_range(BUFFER.into(), data.clone());

        let mut client = RttClient::new(
            RttConfig::default(),
            ScanRegion::Exact(CONTROL_BLOCK),
            &target(),
            MAX_READ_SIZE,
        );
        // Without memory regions, as on a target without a memory map, nothing checks the size.
        client.attach_target = Some(RttTarget {
            is_64_bit: false,
            memory_regions: vec![],
        });

        let mut received = Vec::new();
        let any = client
            .drain_channel(&mut memory, 0, |polled| {
                assert!(polled.len() <= MAX_READ_SIZE);
                received.extend_from_slice(polled);
                Ok::<_, Error>(())
            })
            .unwrap();

        assert!(any);
        assert_eq!(received.len(), written);
        assert!(received == data[..written]);
    }

    #[test]
    fn scan_pieces_are_limited_and_overlap_by_an_id_less_one_byte() {
        let range = 0x2000_0000..0x2000_1000;

        let pieces = scan_pieces(range.clone(), 1024).collect::<Vec<_>>();

        assert!(pieces.iter().all(|piece| piece.end - piece.start <= 1024));
        assert_eq!(pieces.first().unwrap().start, range.start);
        assert_eq!(pieces.last().unwrap().end, range.end);
        for pair in pieces.windows(2) {
            assert_eq!(pair[0].end, pair[1].start + Rtt::RTT_ID.len() as u64 - 1);
        }
    }

    /// Scans 4 KiB of RAM in pieces of 1 KiB, with an RTT ID at `id_offset`.
    fn scan_ram_with_id_at(id_offset: usize) -> Option<u64> {
        const RAM: u64 = 0x2000_0000;
        const MAX_READ_SIZE: usize = 1024;

        let mut ram = vec![0; 4 * MAX_READ_SIZE];
        ram[id_offset..][..Rtt::RTT_ID.len()].copy_from_slice(&Rtt::RTT_ID);
        let mut memory = MockMemory::new();
        memory.add_range(RAM, ram.clone());

        let target = target();
        let mut client = RttClient::new(
            RttConfig::default(),
            ScanRegion::Ram,
            &target,
            MAX_READ_SIZE,
        );
        let rtt_target = RttTarget {
            is_64_bit: false,
            memory_regions: vec![MemoryRegion::Ram(probe_rs::config::RamRegion {
                name: None,
                range: RAM..RAM + ram.len() as u64,
                cores: vec![],
                memory_ports: vec![],
                is_alias: false,
                access: None,
            })],
        };
        assert!(client.ram_to_split(&rtt_target).is_some());

        client
            .find_control_block(&mut memory, &rtt_target)
            .unwrap()
            .map(|address| address - RAM)
    }

    #[test]
    fn a_ram_scan_in_pieces_finds_an_id_across_their_boundary() {
        assert_eq!(scan_ram_with_id_at(1020), Some(1020));
    }

    #[test]
    fn a_ram_scan_in_pieces_finds_an_id_at_the_start_of_a_piece_once() {
        let second_piece = scan_pieces(0..4096, 1024).nth(1).unwrap().start as usize;

        assert_eq!(scan_ram_with_id_at(second_piece), Some(second_piece as u64));
    }

    #[test]
    fn a_control_block_that_was_not_looked_for_is_not_missing() {
        let mut missing = MissingControlBlock::default();

        assert!(!missing.should_warn(Duration::ZERO));
    }

    #[test]
    fn a_control_block_is_not_missing_before_the_delay_has_passed() {
        let mut missing = MissingControlBlock::default();
        missing.not_found();

        assert!(!missing.should_warn(Duration::from_secs(3600)));
    }

    #[test]
    fn a_missing_control_block_is_reported_once() {
        let mut missing = MissingControlBlock::default();
        missing.not_found();

        assert!(missing.should_warn(Duration::ZERO));
        assert!(!missing.should_warn(Duration::ZERO));
    }
}
