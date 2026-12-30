use crate::MemoryInterface;
use crate::memory::{Operation, OperationKind};
use crate::rtt::Error;
use probe_rs_target::{MemoryRegion, RegionMergeIterator};
use std::cmp::min;
use std::ffi::CStr;
use std::num::NonZeroU64;
use zerocopy::{FromBytes, Immutable, KnownLayout};

/// Trait for channel information shared between up and down channels.
pub trait RttChannel {
    /// Returns the number of the channel.
    fn number(&self) -> usize;

    /// Returns the name of the channel or `None` if there is none.
    fn name(&self) -> Option<&str>;

    /// Returns the buffer size in bytes. Note that the usable size is one byte less due to how the
    /// ring buffer is implemented.
    fn buffer_size(&self) -> usize;
}

#[repr(C)]
#[derive(Debug, FromBytes, Immutable, KnownLayout, Clone)]
pub(crate) struct RttChannelBufferInner<T> {
    standard_name_pointer: T,
    buffer_start_pointer: T,
    size_of_buffer: u32,
    write_offset: u32,
    read_offset: u32,
    flags: u32,
}

impl<T> RttChannelBufferInner<T> {
    pub fn write_buffer_ptr_offset(&self) -> usize {
        std::mem::offset_of!(RttChannelBufferInner<T>, write_offset)
    }

    pub fn read_buffer_ptr_offset(&self) -> usize {
        std::mem::offset_of!(RttChannelBufferInner<T>, read_offset)
    }

    pub fn flags_offset(&self) -> usize {
        std::mem::offset_of!(RttChannelBufferInner<T>, flags)
    }

    pub fn size() -> usize {
        std::mem::size_of::<RttChannelBufferInner<T>>()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum RttChannelBuffer {
    Buffer32(RttChannelBufferInner<u32>),
    Buffer64(RttChannelBufferInner<u64>),
}

impl RttChannelBuffer {
    pub fn size(&self) -> usize {
        match self {
            RttChannelBuffer::Buffer32(_) => RttChannelBufferInner::<u32>::size(),
            RttChannelBuffer::Buffer64(_) => RttChannelBufferInner::<u64>::size(),
        }
    }
}

impl From<RttChannelBufferInner<u32>> for RttChannelBuffer {
    fn from(value: RttChannelBufferInner<u32>) -> Self {
        RttChannelBuffer::Buffer32(value)
    }
}

impl From<RttChannelBufferInner<u64>> for RttChannelBuffer {
    fn from(value: RttChannelBufferInner<u64>) -> Self {
        RttChannelBuffer::Buffer64(value)
    }
}

impl RttChannelBuffer {
    pub fn buffer_start_pointer(&self) -> u64 {
        match self {
            RttChannelBuffer::Buffer32(x) => u64::from(x.buffer_start_pointer),
            RttChannelBuffer::Buffer64(x) => x.buffer_start_pointer,
        }
    }

    pub fn standard_name_pointer(&self) -> Option<NonZeroU64> {
        match self {
            RttChannelBuffer::Buffer32(x) => NonZeroU64::new(u64::from(x.standard_name_pointer)),
            RttChannelBuffer::Buffer64(x) => NonZeroU64::new(x.standard_name_pointer),
        }
    }

    pub fn size_of_buffer(&self) -> u64 {
        match self {
            RttChannelBuffer::Buffer32(x) => x.size_of_buffer.into(),
            RttChannelBuffer::Buffer64(x) => x.size_of_buffer.into(),
        }
    }

    /// return (write_buffer_ptr, read_buffer_ptr)
    pub fn read_buffer_offsets(
        &self,
        memory: &mut impl MemoryInterface,
        ptr: u64,
    ) -> Result<(u64, u64), Error> {
        Ok(match self {
            RttChannelBuffer::Buffer32(h32) => {
                let mut block = [0u32; 2];
                memory.read_32(ptr + h32.write_buffer_ptr_offset() as u64, block.as_mut())?;
                (u64::from(block[0]), u64::from(block[1]))
            }
            RttChannelBuffer::Buffer64(h64) => {
                let mut block = [0u32; 2];
                memory.read_32(ptr + h64.write_buffer_ptr_offset() as u64, block.as_mut())?;
                (u64::from(block[0]), u64::from(block[1]))
            }
        })
    }

    pub fn write_write_buffer_ptr(
        &self,
        memory: &mut impl MemoryInterface,
        ptr: u64,
        buffer_ptr: u64,
    ) -> Result<(), Error> {
        match self {
            RttChannelBuffer::Buffer32(h32) => {
                memory.write_word_32(
                    ptr + h32.write_buffer_ptr_offset() as u64,
                    buffer_ptr.try_into().unwrap(),
                )?;
            }
            RttChannelBuffer::Buffer64(h64) => {
                // Only the pointers widen on 64-bit targets; the offsets
                // remain 32-bit fields, so a 64-bit write here would also
                // overwrite the read offset that follows.
                memory.write_word_32(
                    ptr + h64.write_buffer_ptr_offset() as u64,
                    buffer_ptr.try_into().unwrap(),
                )?;
            }
        };
        Ok(())
    }

    fn write_read_buffer_ptr_operation(&self, ptr: u64, buffer_ptr: u64) -> Operation<'_> {
        match self {
            RttChannelBuffer::Buffer32(h32) => Operation::new(
                ptr + h32.read_buffer_ptr_offset() as u64,
                OperationKind::WriteWord32(buffer_ptr.try_into().unwrap()),
            ),
            // As above, the read offset is a 32-bit field even on 64-bit
            // targets; a 64-bit write would also overwrite the flags.
            RttChannelBuffer::Buffer64(h64) => Operation::new(
                ptr + h64.read_buffer_ptr_offset() as u64,
                OperationKind::WriteWord32(buffer_ptr.try_into().unwrap()),
            ),
        }
    }

    pub fn read_flags(&self, memory: &mut impl MemoryInterface, ptr: u64) -> Result<u64, Error> {
        Ok(match self {
            RttChannelBuffer::Buffer32(h32) => {
                u64::from(memory.read_word_32(ptr + h32.flags_offset() as u64)?)
            }
            RttChannelBuffer::Buffer64(h64) => {
                u64::from(memory.read_word_32(ptr + h64.flags_offset() as u64)?)
            }
        })
    }

    pub fn write_flags(
        &self,
        memory: &mut impl MemoryInterface,
        ptr: u64,
        flags: u64,
    ) -> Result<(), Error> {
        match self {
            RttChannelBuffer::Buffer32(h32) => {
                memory.write_word_32(ptr + h32.flags_offset() as u64, flags.try_into().unwrap())?;
            }
            RttChannelBuffer::Buffer64(h64) => {
                memory.write_word_32(ptr + h64.flags_offset() as u64, flags.try_into().unwrap())?;
            }
        };
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct Channel {
    number: usize,
    name: Option<String>,
    metadata_ptr: u64,
    info: RttChannelBuffer,
    last_read_ptr: Option<u64>,
}

// Channels must follow this data layout when reading/writing memory in order to be compatible with
// the official RTT implementation.
//
// struct Channel {
//     const char *name; // Name of channel, pointer to null-terminated string. Optional.
//     char *buffer; // Pointer to buffer data
//     unsigned int size; // Size of data buffer. The actual capacity is one byte less.
//     unsigned int write; // Offset in data buffer of next byte to write.
//     unsigned int read; // Offset in data buffer of next byte to read.
//     // The low 2 bits of flags are used for blocking/non blocking modes, the rest are ignored.
//     unsigned int flags;
// }

impl Channel {
    pub(crate) fn from(
        memory: &mut impl MemoryInterface,
        memory_regions: &[MemoryRegion],
        number: usize,
        metadata_ptr: u64,
        info: RttChannelBuffer,
    ) -> Result<Option<Channel>, Error> {
        let buffer_ptr = info.buffer_start_pointer();
        if buffer_ptr == 0 {
            // This buffer isn't in use
            return Ok(None);
        };

        // We skip memory region check if target is a generic target without memory_map item
        if !memory_regions.is_empty() {
            let size = info.size_of_buffer();
            let Some(end) = buffer_ptr.checked_add(size) else {
                return Err(Error::ControlBlockCorrupted(format!(
                    "the buffer at {buffer_ptr:#X} with size {size} ends past the address space",
                )));
            };
            let buffer_fully_in_memory_region = memory_regions
                .iter()
                .filter_map(MemoryRegion::as_ram_region)
                .merge_consecutive()
                // `end` points at one beyond the last byte, and so does `rr.range.end`.
                .any(|rr| rr.range.contains(&buffer_ptr) && end <= rr.range.end);

            if !buffer_fully_in_memory_region {
                return Err(Error::BufferNotReachable {
                    channel: number,
                    address: buffer_ptr,
                    size,
                });
            }
        }

        let mut this = Channel {
            number,
            metadata_ptr,
            name: None,
            info,
            last_read_ptr: None,
        };

        // It's possible that the channel is not initialized with the magic string written last.
        // We call read_pointers to validate that the channel pointers are in an expected range.
        // This should at least catch most cases where the control block is partially initialized.
        this.read_pointers(memory, "")?;
        // Read channel name just after the pointer was validated to be within an expected range.
        this.name = if let Some(ptr) = this.info.standard_name_pointer() {
            read_c_string(memory, memory_regions, ptr)?
        } else {
            None
        };
        this.mode(memory)?;

        Ok(Some(this))
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn buffer_size(&self) -> usize {
        self.info.size_of_buffer() as usize
    }

    /// Reads the current channel mode from the target and returns its.
    ///
    /// See [`ChannelMode`] for more information on what the modes mean.
    pub fn mode(&self, memory: &mut impl MemoryInterface) -> Result<ChannelMode, Error> {
        let flags = self.info.read_flags(memory, self.metadata_ptr)?;

        ChannelMode::try_from(flags & ChannelMode::MASK)
    }

    /// Changes the channel mode on the target to the specified mode.
    ///
    /// See [`ChannelMode`] for more information on what the modes mean.
    pub fn set_mode(
        &self,
        memory: &mut impl MemoryInterface,
        mode: ChannelMode,
    ) -> Result<(), Error> {
        tracing::debug!("Setting RTT channel {} mode to {:?}", self.number, mode);
        let flags = self.info.read_flags(memory, self.metadata_ptr)?;

        let new_flags = ChannelMode::set(mode, flags);
        self.info
            .write_flags(memory, self.metadata_ptr, new_flags)?;

        Ok(())
    }

    fn read_pointers(
        &self,
        memory: &mut impl MemoryInterface,
        channel_kind: &str,
    ) -> Result<(u64, u64), Error> {
        let (write, read) = self.info.read_buffer_offsets(memory, self.metadata_ptr)?;

        // Validate whether the buffers are sensible
        let validate = |which, value| {
            let buffer_offset_larger_than_size_of_buffer = value >= self.info.size_of_buffer();

            if buffer_offset_larger_than_size_of_buffer {
                return Err(Error::ControlBlockCorrupted(format!(
                    "{which} pointer is {value:#010x} while buffer size is {:#010x} for {channel_kind}channel {} ({})",
                    self.info.size_of_buffer(),
                    self.number,
                    self.name().unwrap_or("no name"),
                )));
            }

            Ok(())
        };

        validate("write", write)?;
        validate("read", read)?;

        Ok((write, read))
    }
}

/// RTT up (target to host) channel.
#[derive(Debug)]
pub struct UpChannel(pub(crate) Channel);

impl UpChannel {
    /// Returns the number of the channel.
    pub fn number(&self) -> usize {
        self.0.number
    }

    /// Returns the name of the channel or `None` if there is none.
    pub fn name(&self) -> Option<&str> {
        self.0.name()
    }

    /// Returns the buffer size in bytes. Note that the usable size is one byte less due to how the
    /// ring buffer is implemented.
    pub fn buffer_size(&self) -> usize {
        self.0.buffer_size()
    }

    /// Returns the address of the buffer.
    pub fn buffer_address(&self) -> u64 {
        self.0.info.buffer_start_pointer()
    }

    /// Reads the current channel mode from the target and returns its.
    ///
    /// See [`ChannelMode`] for more information on what the modes mean.
    pub fn mode(&self, memory: &mut impl MemoryInterface) -> Result<ChannelMode, Error> {
        self.0.mode(memory)
    }

    /// Changes the channel mode on the target to the specified mode.
    ///
    /// See [`ChannelMode`] for more information on what the modes mean.
    pub fn set_mode(
        &self,
        memory: &mut impl MemoryInterface,
        mode: ChannelMode,
    ) -> Result<(), Error> {
        self.0.set_mode(memory, mode)
    }

    fn read_core(
        &mut self,
        memory: &mut impl MemoryInterface,
        mut buf: &mut [u8],
        consume: bool,
    ) -> Result<usize, Error> {
        let (write, mut read) = self.0.read_pointers(memory, "up ")?;

        let mut total = 0;

        if let Some(ptr) = self.0.last_read_ptr {
            // Check if the read pointer has changed since we last wrote it.
            if read != ptr {
                return Err(Error::ReadPointerChanged);
            }
        }

        let mut operations = Vec::with_capacity(3);

        // Read while buffer contains data and output buffer has space (maximum of two iterations)
        while !buf.is_empty() {
            let count = min(self.readable_contiguous(write, read), buf.len());
            if count == 0 {
                break;
            }

            let address = self.0.info.buffer_start_pointer() + read;
            let (buffer, remaining) = buf.split_at_mut(count);
            operations.push(Operation::new(address, OperationKind::Read(buffer)));

            total += count;
            read += count as u64;

            if read >= self.0.info.size_of_buffer() {
                // Wrap around to start
                read = 0;
            }

            buf = remaining;
        }

        if consume && total > 0 {
            // Write read pointer back to target if something was read
            operations.push(
                self.0
                    .info
                    .write_read_buffer_ptr_operation(self.0.metadata_ptr, read),
            );
        }

        memory.execute_memory_operations(&mut operations);

        for op in operations.into_iter() {
            if let Some(result) = op.result {
                result?;
            }
        }

        if consume {
            // Pointer was successfully written, update stored value
            self.0.last_read_ptr = Some(read);
        }

        Ok(total)
    }

    /// Reads some bytes from the channel to the specified buffer and returns how many bytes were
    /// read.
    ///
    /// This method will not block waiting for data in the target buffer, and may read less bytes
    /// than would fit in `buf`.
    pub fn read(
        &mut self,
        memory: &mut impl MemoryInterface,
        buf: &mut [u8],
    ) -> Result<usize, Error> {
        self.read_core(memory, buf, true)
    }

    /// Peeks at the current data in the channel buffer, copies data into the specified buffer and
    /// returns how many bytes were read.
    ///
    /// The difference from [`read`](UpChannel::read) is that this does not discard the data in the
    /// buffer.
    pub fn peek(
        &mut self,
        memory: &mut impl MemoryInterface,
        buf: &mut [u8],
    ) -> Result<usize, Error> {
        self.read_core(memory, buf, false)
    }

    /// Calculates amount of contiguous data available for reading
    fn readable_contiguous(&self, write: u64, read: u64) -> usize {
        let end = if read > write {
            self.0.info.size_of_buffer()
        } else {
            write
        };

        (end - read) as usize
    }
}

impl RttChannel for UpChannel {
    /// Returns the number of the channel.
    fn number(&self) -> usize {
        self.0.number
    }

    fn name(&self) -> Option<&str> {
        self.0.name()
    }

    fn buffer_size(&self) -> usize {
        self.0.buffer_size()
    }
}

/// RTT down (host to target) channel.
#[derive(Debug)]
pub struct DownChannel(pub(crate) Channel);

impl DownChannel {
    /// Returns the number of the channel.
    pub fn number(&self) -> usize {
        self.0.number
    }

    /// Returns the name of the channel or `None` if there is none.
    pub fn name(&self) -> Option<&str> {
        self.0.name()
    }

    /// Returns the buffer size in bytes. Note that the usable size is one byte less due to how the
    /// ring buffer is implemented.
    pub fn buffer_size(&self) -> usize {
        self.0.buffer_size()
    }

    /// Returns the address of the buffer.
    pub fn buffer_address(&self) -> u64 {
        self.0.info.buffer_start_pointer()
    }

    /// Writes some bytes into the channel buffer and returns the number of bytes written.
    ///
    /// This method will not block waiting for space to become available in the channel buffer, and
    /// may not write all of `buf`.
    pub fn write(
        &mut self,
        memory: &mut impl MemoryInterface,
        mut buf: &[u8],
    ) -> Result<usize, Error> {
        let (mut write, read) = self.0.read_pointers(memory, "down ")?;

        let mut total = 0;

        // Write while buffer has space for data and output contains data (maximum of two iterations)
        while !buf.is_empty() {
            let count = min(self.writable_contiguous(write, read), buf.len());
            if count == 0 {
                break;
            }

            memory.write(self.0.info.buffer_start_pointer() + write, &buf[..count])?;

            total += count;
            write += count as u64;

            if write >= self.0.info.size_of_buffer() {
                // Wrap around to start
                write = 0;
            }

            buf = &buf[count..];
        }

        // Write write pointer back to target
        self.0
            .info
            .write_write_buffer_ptr(memory, self.0.metadata_ptr, write)?;

        Ok(total)
    }

    /// Calculates amount of contiguous space available for writing
    fn writable_contiguous(&self, write: u64, read: u64) -> usize {
        (if read > write {
            read - write - 1
        } else if read == 0 {
            self.0.info.size_of_buffer() - write - 1
        } else {
            self.0.info.size_of_buffer() - write
        }) as usize
    }
}

impl RttChannel for DownChannel {
    /// Returns the number of the channel.
    fn number(&self) -> usize {
        self.0.number
    }

    fn name(&self) -> Option<&str> {
        self.0.name()
    }

    fn buffer_size(&self) -> usize {
        self.0.buffer_size()
    }
}

/// Reads a null-terminated string from target memory. Lossy UTF-8 decoding is used.
fn read_c_string(
    memory: &mut impl MemoryInterface,
    memory_regions: &[MemoryRegion],
    ptr: NonZeroU64,
) -> Result<Option<String>, Error> {
    let ptr = ptr.get();

    let mut bytes;

    if memory_regions.is_empty() {
        // We read byte by byte if target is a generic target without memory_map item
        bytes = Vec::with_capacity(128);

        tracing::trace!("read_c_string() ptr = {ptr:#X}");

        for i in 0..128 {
            let byte = memory.read_word_8(ptr + i)?;
            bytes.push(byte);
            if byte == 0 {
                break;
            }
        }
    } else {
        let Some(range) = memory_regions
            .iter()
            .filter(|r| r.is_ram() || r.is_nvm())
            .find_map(|r| r.contains(ptr).then_some(r.address_range()))
        else {
            return Err(Error::ControlBlockCorrupted(format!(
                "The channel name pointer is not in a valid memory region: {ptr:#X}"
            )));
        };

        tracing::trace!("read_c_string() ptr = {ptr:#X}");
        // Read up to 128 bytes not going past the end of the region
        bytes = vec![0u8; min(128, (range.end - ptr) as usize)];
        memory.read(ptr, bytes.as_mut())?;
    }

    // If the bytes read contain a null, return the preceding part as a string, otherwise None.
    let return_value = CStr::from_bytes_until_nul(&bytes)
        .map(|s| s.to_string_lossy().into_owned())
        .ok();

    tracing::trace!("read_c_string() result = {:?}", return_value);
    Ok(return_value)
}

/// Specifies what to do when a channel doesn't have enough buffer space for a complete write on the
/// target side.
#[derive(Clone, Copy, Eq, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
#[repr(u32)]
pub enum ChannelMode {
    /// Skip writing the data completely if it doesn't fit in its entirety.
    NoBlockSkip = 0,

    /// Write as much as possible of the data and ignore the rest.
    NoBlockTrim = 1,

    /// Block (spin) if the buffer is full. Note that if the application writes within a critical
    /// section, using this mode can cause the application to freeze if the buffer becomes full and
    /// is not read by the host.
    BlockIfFull = 2,
}

impl ChannelMode {
    const MASK: u64 = 0x3;

    fn set(self, flags: u64) -> u64 {
        (flags & !Self::MASK) | (self as u64)
    }
}

impl TryFrom<u64> for ChannelMode {
    type Error = Error;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(ChannelMode::NoBlockSkip),
            1 => Ok(ChannelMode::NoBlockTrim),
            2 => Ok(ChannelMode::BlockIfFull),
            _ => Err(Error::ControlBlockCorrupted(format!(
                "The channel mode flags are invalid: {value}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test::MockMemory;

    #[test]
    fn updating_64_bit_channel_offsets_preserves_adjacent_fields() {
        // On 64-bit targets only the name and buffer pointers widen; the
        // size, write offset, read offset and flags stay 32-bit fields.
        let buffer = RttChannelBuffer::Buffer64(RttChannelBufferInner {
            standard_name_pointer: 0,
            buffer_start_pointer: 0x2000,
            size_of_buffer: 16,
            write_offset: 0,
            read_offset: 5,
            flags: 2,
        });
        let base = 0x1000;
        let write_offset = base + 20;
        let read_offset = base + 24;
        let flags = base + 28;

        let mut memory = MockMemory::new();
        memory.add_range(base, vec![0; 32]);
        memory.write_word_32(read_offset, 5).unwrap();
        memory.write_word_32(flags, 2).unwrap();

        buffer.write_write_buffer_ptr(&mut memory, base, 7).unwrap();
        assert_eq!(memory.read_word_32(write_offset).unwrap(), 7);
        assert_eq!(memory.read_word_32(read_offset).unwrap(), 5);

        let mut operations = [buffer.write_read_buffer_ptr_operation(base, 9)];
        memory.execute_memory_operations(&mut operations);
        operations[0].result.take().unwrap().unwrap();
        assert_eq!(memory.read_word_32(read_offset).unwrap(), 9);
        assert_eq!(memory.read_word_32(flags).unwrap(), 2);
    }
}
