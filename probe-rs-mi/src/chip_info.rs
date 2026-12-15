//! Used to provide information about a supported chip.
//!
//! Returned by `probe-rs mi chip-info`

use serde::{Deserialize, Serialize};

/// The description of a chip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChipInfo {
    /// The chip name, as accepted by `--chip` options of `probe-rs`.
    pub chip: String,
    /// The cores of the chip.
    pub cores: Vec<Core>,
    /// The memory regions of the chip.
    pub memory_map: Vec<MemoryRegion>,
}

/// A core of a chip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Core {
    /// The name of the core.
    pub name: String,
    /// The type of the core, as in target description files. For example, `armv7em`.
    pub core_type: String,
}

/// A memory region, tagged with its `kind`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemoryRegion {
    /// RAM.
    Ram(Region),
    /// Memory that is neither RAM nor non-volatile memory.
    Generic(Region),
    /// Flash, EEPROM or other non-volatile memory.
    Nvm(NvmRegion),
}

/// The properties that all memory regions have.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Region {
    /// The name of the region.
    pub name: Option<String>,
    /// The first address of the region.
    pub start: u64,
    /// The address after the last byte of the region.
    pub end: u64,
    /// The names of the cores that can access the region.
    pub cores: Vec<String>,
    /// The access permissions of the region.
    pub access: Access,
}

/// A region of non-volatile memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NvmRegion {
    /// The properties that all memory regions have.
    #[serde(flatten)]
    pub region: Region,
    /// True if the region is an alias of a different region.
    pub is_alias: bool,
    /// The flash algorithms that can program the region.
    pub flash_algorithms: Vec<FlashAlgorithm>,
}

/// The access permissions of a memory region.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Access {
    /// True if the region is readable.
    pub read: bool,
    /// True if the region is writable.
    pub write: bool,
    /// True if the region is executable.
    pub execute: bool,
    /// True if the chip boots from the region.
    pub boot: bool,
}

/// A flash algorithm, as it applies to one [`NvmRegion`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlashAlgorithm {
    /// The name, as accepted by the `--prefer-flash-algorithm` option of `probe-rs`.
    pub name: String,
    /// True if `probe-rs` uses this algorithm for the region without `--prefer-flash-algorithm`.
    ///
    /// When no algorithm of a region is the default, the user has to select one.
    pub default: bool,
    /// The page size, in bytes.
    pub page_size: u32,
    /// The whole sectors that overlap the region, grouped by size.
    ///
    /// The first and the last sector can extend past the region.
    pub sectors: Vec<Sectors>,
}

/// Adjacent flash sectors of the same size.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sectors {
    /// The first address of the first sector.
    pub start: u64,
    /// The address after the last byte of the last sector.
    pub end: u64,
    /// The size of each sector, in bytes.
    pub size: u64,
}
