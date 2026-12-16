use std::ops::Range;

use postcard_schema::Schema;
use serde::{Deserialize, Serialize};

use crate::{Key, RpcError, RpcResult, Session};

/// The number of items that a client wants to read.
///
/// The server allocates memory for the items, so the count is available only through
/// [`ReadCount::checked`] and [`ReadCount::checked_with`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize, Schema)]
#[serde(transparent)]
pub struct ReadCount(u64);

impl ReadCount {
    pub fn new(count: usize) -> Self {
        Self(count as u64)
    }

    /// Returns the count, if `limit` allows to read that many `T`s.
    pub fn checked<T>(self, limit: &impl ReadLimit) -> RpcResult<usize> {
        self.checked_with(limit, |count| count.saturating_mul(size_of::<T>() as u64))
    }

    /// Returns the count, if `limit` allows to read `size(count)` bytes.
    pub fn checked_with(
        self,
        limit: &impl ReadLimit,
        size: impl FnOnce(u64) -> u64,
    ) -> RpcResult<usize> {
        limit.check_read_size(size(self.0))?;
        usize::try_from(self.0)
            .map_err(|_| RpcError::from(format!("The server cannot read {} items", self.0)))
    }
}

/// The memory ranges that a client wants to read.
///
/// The server allocates memory for the ranges, so they are available only through
/// [`ReadRanges::checked`].
#[derive(Clone, Debug, Serialize, Deserialize, Schema)]
#[serde(transparent)]
pub struct ReadRanges(Vec<Range<u64>>);

impl ReadRanges {
    pub fn new(ranges: Vec<Range<u64>>) -> Self {
        Self(ranges)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the ranges, if `limit` allows to read all of them together.
    pub fn checked(self, limit: &impl ReadLimit) -> RpcResult<Vec<Range<u64>>> {
        let mut size = 0u64;
        for range in &self.0 {
            let Some(range_size) = range.end.checked_sub(range.start) else {
                return Err(RpcError::from(format!(
                    "The memory range {range:#x?} ends before it starts"
                )));
            };
            size = size.saturating_add(range_size);
        }
        limit.check_read_size(size)?;
        Ok(self.0)
    }
}

/// Decides how much memory the server reads for one request.
pub trait ReadLimit {
    /// Returns an error if the server must not allocate `size` bytes for a request.
    fn check_read_size(&self, size: u64) -> RpcResult<()>;
}

#[derive(Serialize, Deserialize, Schema)]
pub struct WriteMemoryRequest<W> {
    pub sessid: Key<Session>,
    pub core: u32,
    pub address: u64,
    pub data: Vec<W>,
}

#[derive(Serialize, Deserialize, Schema)]
pub struct ReadMemoryRequest {
    pub sessid: Key<Session>,
    pub core: u32,
    pub address: u64,
    pub count: ReadCount,
}

#[derive(Serialize, Deserialize, Schema)]
pub struct ReadBytesRequest {
    pub sessid: Key<Session>,
    pub core: u32,
    pub address: u64,
    pub count: ReadCount,
}
