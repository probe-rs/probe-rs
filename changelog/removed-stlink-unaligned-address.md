Removed `StlinkError::UnalignedAddress`. An unaligned access through an ST-Link now returns `MemoryNotAligned` with the address.
