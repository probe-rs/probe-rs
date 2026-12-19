use std::collections::BTreeMap;
use std::fmt::{Debug, Formatter};
use std::mem;
use std::ops::Range;

use probe_rs_target::{FlashProperties, MemoryRange, NvmRegion, PageInfo};

use super::{CompareOutcome, FlashAlgorithm, FlashError};

/// The description of a page in flash.
#[derive(Clone, PartialEq, Eq)]
pub struct FlashPage {
    pub(super) address: u64,
    pub(super) data: Vec<u8>,
}

impl Debug for FlashPage {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlashPage")
            .field("address", &self.address())
            .field("size", &self.size())
            .finish()
    }
}

impl FlashPage {
    /// Creates a new empty flash page from a `PageInfo`.
    fn new(page_info: &PageInfo, default_value: u8) -> Self {
        Self {
            address: page_info.base_address,
            data: vec![default_value; page_info.size as usize],
        }
    }

    /// Returns the start address of the page.
    pub fn address(&self) -> u64 {
        self.address
    }

    /// Returns the size of the page in bytes.
    pub fn size(&self) -> u32 {
        self.data.len() as u32
    }

    /// Returns the data slice of the page.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Returns the mut data slice of the page.
    pub(super) fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }
}

/// The description of a sector in flash.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FlashSector {
    pub(crate) address: u64,
    pub(crate) size: u64,
}

impl FlashSector {
    /// Returns the start address of the sector.
    pub fn address(&self) -> u64 {
        self.address
    }

    /// Returns the size of the sector in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }
}

/// A struct to hold all the information about one region
/// in the flash that is erased during flashing and has to be restored to its original value afterwards.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FlashFill {
    address: u64,
    size: u64,
    page_index: usize,
}

impl FlashFill {
    /// Returns the start address of the fill.
    pub fn address(&self) -> u64 {
        self.address
    }

    /// Returns the size of the fill in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Returns the corresponding page index of the fill.
    pub fn page_index(&self) -> usize {
        self.page_index
    }
}

/// The built layout of the data in flash.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FlashLayout {
    pub(crate) sectors: Vec<FlashSector>,
    /// The sectors that a compare found empty. Their pages are programmed without an erase.
    unerased_sectors: Vec<FlashSector>,
    pub(crate) pages: Vec<FlashPage>,
    pub(crate) fills: Vec<FlashFill>,
    data_blocks: Vec<FlashDataBlockSpan>,
}

impl FlashLayout {
    /// Merge another flash layout into this one.
    pub fn merge_from(&mut self, other: FlashLayout) {
        self.sectors.extend(other.sectors);
        self.unerased_sectors.extend(other.unerased_sectors);
        self.pages.extend(other.pages);
        self.fills.extend(other.fills);
        self.data_blocks.extend(other.data_blocks);
    }

    /// List of sectors which are erased during flashing.
    pub fn sectors(&self) -> &[FlashSector] {
        &self.sectors
    }

    /// Returns the sectors that a compare checks, in address order.
    pub(crate) fn sectors_to_check(&self) -> Vec<&FlashSector> {
        let mut sectors = self
            .sectors
            .iter()
            .chain(&self.unerased_sectors)
            .collect::<Vec<_>>();
        sectors.sort_by_key(|sector| sector.address);
        sectors
    }

    /// List of pages which are programmed during flashing.
    pub fn pages(&self) -> &[FlashPage] {
        &self.pages
    }

    /// Get the fills of the flash layout.
    ///
    /// This is data which is not written during flashing, but has to be restored to its original value afterwards.
    pub fn fills(&self) -> &[FlashFill] {
        &self.fills
    }

    /// Get the data blocks of the flash layout.
    ///
    /// This is the data which is written during flashing.
    pub fn data_blocks(&self) -> &[FlashDataBlockSpan] {
        &self.data_blocks
    }

    /// Returns `true` if the layout has nothing to erase or program.
    pub(crate) fn is_empty(&self) -> bool {
        self.sectors.is_empty() && self.pages.is_empty()
    }

    /// Removes the work that compare results make unnecessary.
    ///
    /// `outcomes` holds one result for each sector.
    ///
    /// - A matching sector loses its pages, fills and data blocks.
    /// - An empty sector loses its erase.
    /// - A page stays if one sector under it does not match. Then all its sectors are erased.
    pub(crate) fn prune(&mut self, outcomes: &[CompareOutcome]) {
        assert_eq!(outcomes.len(), self.sectors.len());

        let ranges = self
            .sectors
            .iter()
            .map(|sector| sector.address..sector.address + sector.size)
            .collect::<Vec<_>>();
        let outcomes = erase_under_kept_pages(&ranges, &self.pages, outcomes);
        log_prune(&ranges, &outcomes);
        let matched = ranges
            .iter()
            .zip(&outcomes)
            .filter(|(_, outcome)| **outcome == CompareOutcome::Match)
            .map(|(range, _)| range.clone())
            .collect::<Vec<_>>();

        // The new index of each page that stays.
        let mut new_index = vec![None; self.pages.len()];
        let mut pages = Vec::new();
        for (index, page) in mem::take(&mut self.pages).into_iter().enumerate() {
            if !page_matches(&ranges, &outcomes, &page) {
                new_index[index] = Some(pages.len());
                pages.push(page);
            }
        }
        self.pages = pages;

        self.fills
            .retain_mut(|fill| match new_index[fill.page_index] {
                Some(index) => {
                    fill.page_index = index;
                    true
                }
                None => false,
            });

        self.data_blocks = self
            .data_blocks
            .iter()
            .flat_map(|block| block.cut(&matched))
            .collect();

        for (sector, outcome) in mem::take(&mut self.sectors).into_iter().zip(&outcomes) {
            match outcome {
                CompareOutcome::Match => {}
                CompareOutcome::Empty => self.unerased_sectors.push(sector),
                CompareOutcome::Mismatch => self.sectors.push(sector),
            }
        }
    }

    /// Returns the parts of a page that hold image data, as `(address, data)` pairs.
    pub(crate) fn page_data_without_fills(&self, page_index: usize) -> Vec<(u64, &[u8])> {
        let page = &self.pages[page_index];

        // The fills are in page order, and in address order in a page.
        let first = self
            .fills
            .partition_point(|fill| fill.page_index < page_index);
        let fills = self.fills[first..]
            .iter()
            .take_while(|fill| fill.page_index == page_index);

        let mut pieces = Vec::new();
        let mut offset = 0;
        for fill in fills {
            let fill_offset = (fill.address - page.address) as usize;
            if fill_offset > offset {
                pieces.push((
                    page.address + offset as u64,
                    &page.data[offset..fill_offset],
                ));
            }
            offset = fill_offset + fill.size as usize;
        }
        if offset < page.data.len() {
            pieces.push((page.address + offset as u64, &page.data[offset..]));
        }

        pieces
    }
}

/// Returns `true` if each sector that `page` covers matches.
fn page_matches(ranges: &[Range<u64>], outcomes: &[CompareOutcome], page: &FlashPage) -> bool {
    let end = page.address + page.data.len() as u64;
    let mut covered_until = page.address;
    for (range, outcome) in ranges.iter().zip(outcomes) {
        if range.end <= covered_until || end <= range.start {
            continue;
        }
        if range.start > covered_until || *outcome != CompareOutcome::Match {
            return false;
        }
        covered_until = range.end.min(end);
        if covered_until == end {
            return true;
        }
    }
    false
}

/// Turns each matching sector under a page that stays into a mismatch.
///
/// A new mismatch can keep another page, so this repeats until nothing changes.
fn erase_under_kept_pages(
    ranges: &[Range<u64>],
    pages: &[FlashPage],
    outcomes: &[CompareOutcome],
) -> Vec<CompareOutcome> {
    let mut outcomes = outcomes.to_vec();
    loop {
        let kept = pages
            .iter()
            .filter(|page| !page_matches(ranges, &outcomes, page))
            .map(|page| page.address..page.address + page.data.len() as u64)
            .collect::<Vec<_>>();

        let mut changed = false;
        for (range, outcome) in ranges.iter().zip(outcomes.iter_mut()) {
            let under_kept_page = kept
                .iter()
                .any(|page| page.start < range.end && range.start < page.end);
            if under_kept_page && *outcome == CompareOutcome::Match {
                *outcome = CompareOutcome::Mismatch;
                changed = true;
            }
        }

        if !changed {
            return outcomes;
        }
    }
}

/// Logs the action for each run of adjacent sectors with the same compare result.
fn log_prune(ranges: &[Range<u64>], outcomes: &[CompareOutcome]) {
    if !tracing::enabled!(tracing::Level::INFO) {
        return;
    }

    let mut start = 0;
    for end in 1..=ranges.len() {
        if end < ranges.len()
            && outcomes[end] == outcomes[start]
            && ranges[end].start == ranges[end - 1].end
        {
            continue;
        }
        let range = ranges[start].start..ranges[end - 1].end;
        let action = match outcomes[start] {
            CompareOutcome::Match => "skip, the flash matches the image",
            CompareOutcome::Empty => "program, the flash is erased",
            CompareOutcome::Mismatch => "erase and program",
        };
        tracing::info!("Sectors {range:#010x?}: {action}");
        start = end;
    }
}

/// A block of data that is to be written to flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlashDataBlockSpan {
    address: u64,
    size: u64,
}

impl FlashDataBlockSpan {
    /// Get the start address of the block.
    pub fn address(&self) -> u64 {
        self.address
    }

    /// Returns the size of the block in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Returns the parts of the block outside `cuts`. `cuts` are in ascending order.
    fn cut(&self, cuts: &[Range<u64>]) -> Vec<FlashDataBlockSpan> {
        let piece = |from: u64, to: u64| {
            (from < to).then(|| FlashDataBlockSpan {
                address: from,
                size: to - from,
            })
        };

        let end = self.address + self.size;
        let mut start = self.address;
        let mut pieces = Vec::new();
        for cut in cuts {
            if cut.start < end && start < cut.end {
                pieces.extend(piece(start, cut.start));
                start = cut.end;
            }
        }
        pieces.extend(piece(start, end));
        pieces
    }
}

/// A helper structure which caches all the raw data that needs to be flashed and allows building
/// a flash layout from a set of data blocks.
#[derive(Default)]
pub struct FlashBuilder {
    pub data: BTreeMap<u64, Vec<u8>>,
}

impl FlashBuilder {
    /// Creates a new `FlashBuilder` with empty data.
    pub fn new() -> Self {
        Self {
            data: BTreeMap::new(),
        }
    }

    /// Stages a chunk of data to be programmed.
    ///
    /// The chunk can cross flash boundaries as long as one flash region connects to another flash region.
    pub fn add_data(&mut self, address: u64, data: &[u8]) -> Result<(), FlashError> {
        // Ignore zero-length stuff
        if data.is_empty() {
            return Ok(());
        }

        // Check the new data doesn't overlap to the right.
        if let Some((&next_addr, next_data)) = self.data.range(address..).next()
            && address + (data.len() as u64) > next_addr
        {
            return Err(FlashError::DataOverlaps {
                added_addresses: address..address + data.len() as u64,
                existing_addresses: next_addr..next_addr + next_data.len() as u64,
            });
        }

        // Check the new data doesn't overlap to the left.
        if let Some((&prev_addr, prev_data)) = self.data.range_mut(..address).next_back() {
            let prev_end = prev_addr + (prev_data.len() as u64);

            if prev_end > address {
                return Err(FlashError::DataOverlaps {
                    added_addresses: address..address + data.len() as u64,
                    existing_addresses: prev_addr..prev_addr + prev_data.len() as u64,
                });
            }

            // Optimization: If it exactly touches the left neighbor, extend it instead.
            if prev_end == address {
                prev_data.extend(data);
                return Ok(());
            }
        }

        // Add it
        self.data.insert(address, data.to_vec());

        Ok(())
    }

    /// Check whether there is staged data for a given address range.
    pub(crate) fn has_data_in_range(&self, range: &Range<u64>) -> bool {
        self.data_in_range(range).next().is_some()
    }

    /// Iterate staged data for a given address range.
    ///
    /// Data is returned in ascending address order, and is guaranteed not to overlap.
    /// If a staged chunk is not fully contained in the range, only the contained part is
    /// returned. ie for each returned item (addr, data), it's guaranteed that the condition
    /// `start <= addr && addr + data.len() <= end` upholds.
    pub(crate) fn data_in_range<'s>(
        &'s self,
        range: &Range<u64>,
    ) -> impl Iterator<Item = (u64, &'s [u8])> + use<'s> {
        let range = range.clone();

        let mut adjusted_start = range.start;

        // Check if the immediately preceding data overlaps with the wanted range.
        // If so, adjust the iteration start so it is included.
        if let Some((&prev_addr, prev_data)) = self.data.range(..range.start).next_back()
            && prev_addr + (prev_data.len() as u64) > range.start
        {
            adjusted_start = prev_addr;
        }

        self.data
            .range(adjusted_start..range.end)
            .map(move |(&addr, data)| {
                let mut addr = addr;
                let mut data = &data[..];

                // Cut chunk from the left if it starts before `start`.
                if addr < range.start {
                    data = &data[(range.start - addr) as usize..];
                    addr = range.start;
                }

                // Cut chunk from the right if it ends before `end`.
                if addr + (data.len()) as u64 > range.end {
                    data = &data[..(range.end - addr) as usize];
                }

                (addr, data)
            })
    }

    /// Layouts the contents of a flash memory according to the contents of the flash loader.
    pub(super) fn build_sectors_and_pages(
        &self,
        region: &NvmRegion,
        flash_algorithm: &FlashAlgorithm,
        include_empty_pages: bool,
    ) -> Result<FlashLayout, FlashError> {
        self.build_layout(
            region,
            &flash_algorithm.flash_properties,
            include_empty_pages,
        )
    }

    /// Layouts the contents of flash memory using FlashProperties directly.
    ///
    /// This is used for host-side flash programming where we have FlashProperties
    /// from a DebugFlashSequence rather than a full FlashAlgorithm.
    pub(super) fn build_sectors_and_pages_from_properties(
        &self,
        region: &NvmRegion,
        flash_properties: &FlashProperties,
        include_empty_pages: bool,
    ) -> Result<FlashLayout, FlashError> {
        self.build_layout(region, flash_properties, include_empty_pages)
    }

    /// Whether there is data where `range` and the region overlap.
    fn has_data_in_overlap(&self, range: &Range<u64>, region: &NvmRegion) -> bool {
        let start = range.start.max(region.range.start);
        let end = range.end.min(region.range.end);
        start < end && self.has_data_in_range(&(start..end))
    }

    /// Core layout algorithm used by both RAM-based and host-side flash programming paths.
    ///
    /// Both [`build_sectors_and_pages`] (which has a full [`FlashAlgorithm`]) and
    /// [`build_sectors_and_pages_from_properties`] (which only has [`FlashProperties`])
    /// delegate here.  Iteration and lookup use the methods on [`FlashProperties`] directly,
    /// eliminating any duplication.
    fn build_layout(
        &self,
        region: &NvmRegion,
        props: &FlashProperties,
        include_empty_pages: bool,
    ) -> Result<FlashLayout, FlashError> {
        let mut layout = FlashLayout::default();

        for info in props.iter_sectors() {
            let range = info.address_range();

            // Ignore the sector if it's outside the NvmRegion.
            if !region.range.contains_range(&range) {
                if self.has_data_in_overlap(&range, region) {
                    tracing::warn!(
                        "Sector {range:#010x?} is only partially inside region {:#010x?} and thus is skipped.",
                        region.range
                    );
                }
                continue;
            }

            // The page containing the sector's base address is always valid here because
            // iter_sectors() only yields addresses within props.address_range.
            let page_range = props
                .page_info(info.base_address)
                .expect("sector base address is within flash range")
                .address_range();
            let sector_has_data = self.has_data_in_range(&range);
            let page_has_data = self.has_data_in_range(&page_range);

            // Ignore if neither the sector nor the page contain any data.
            if !sector_has_data && !page_has_data {
                continue;
            }

            layout.sectors.push(FlashSector {
                address: info.base_address,
                size: info.size,
            })
        }

        for info in props.iter_pages() {
            let range = info.address_range();

            // Ignore the page if it's outside the NvmRegion.
            if !region.range.contains_range(&range) {
                if self.has_data_in_overlap(&range, region) {
                    tracing::warn!(
                        "Page {range:#010x?} is only partially inside region {:#010x?} and thus is skipped.",
                        region.range
                    );
                }
                continue;
            }

            // The sector containing the page's base address is always valid here because
            // iter_pages() only yields addresses within props.address_range.
            let sector_range = props
                .sector_info(info.base_address)
                .expect("page base address is within flash range")
                .address_range();
            let sector_has_data = self.has_data_in_range(&sector_range);
            let page_has_data = self.has_data_in_range(&range);

            // If include_empty_pages, include the page if there's data in its sector, even if there's no data in the page.
            if !page_has_data && (!include_empty_pages || !sector_has_data) {
                continue;
            }

            let mut page = FlashPage::new(&info, props.erased_byte_value);

            let mut fill_start_addr = info.base_address;

            // Loop over all datablocks in the page.
            for (address, data) in self.data_in_range(&range) {
                // Copy data into the page buffer
                let offset = (address - info.base_address) as usize;
                page.data[offset..offset + data.len()].copy_from_slice(data);

                // Fill the hole between the previous data block (or page start if there are no blocks) and current block.
                if address > fill_start_addr {
                    layout.fills.push(FlashFill {
                        address: fill_start_addr,
                        size: address - fill_start_addr,
                        page_index: layout.pages.len(),
                    });
                }
                fill_start_addr = address + data.len() as u64;
            }

            // Fill the hole between the last data block (or page start if there are no blocks) and page end.
            if fill_start_addr < range.end {
                layout.fills.push(FlashFill {
                    address: fill_start_addr,
                    size: range.end - fill_start_addr,
                    page_index: layout.pages.len(),
                });
            }

            layout.pages.push(page);
        }

        // Do not erase a sector when the page over it was skipped: nothing would program it.
        let pages = &layout.pages;
        layout.sectors.retain(|sector| {
            let end = sector.address + sector.size;
            let first =
                pages.partition_point(|p| p.address + p.data.len() as u64 <= sector.address);
            pages.get(first).is_some_and(|p| p.address < end)
        });

        for (address, data) in self.data_in_range(&region.range) {
            layout.data_blocks.push(FlashDataBlockSpan {
                address,
                size: data.len() as u64,
            });
        }

        Ok(layout)
    }
}

#[cfg(test)]
mod tests {
    use probe_rs_target::{FlashProperties, MemoryAccess, SectorDescription};

    use super::*;

    fn assemble_demo_flash1() -> (NvmRegion, FlashAlgorithm) {
        let sd = SectorDescription {
            size: 4096,
            address: 0,
        };

        let flash_algorithm = FlashAlgorithm {
            flash_properties: FlashProperties {
                address_range: 0..1 << 16,
                page_size: 1024,
                erased_byte_value: 255,
                program_page_timeout: 200,
                erase_sector_timeout: 200,
                sectors: vec![sd],
            },
            ..Default::default()
        };

        let region = NvmRegion {
            name: Some("FLASH".into()),
            access: Some(MemoryAccess {
                boot: true,
                ..Default::default()
            }),
            range: 0..1 << 16,
            cores: vec!["main".into()],
            memory_ports: vec![],
            is_alias: false,
        };

        (region, flash_algorithm)
    }

    fn assemble_demo_flash2() -> (NvmRegion, FlashAlgorithm) {
        let sd = SectorDescription {
            size: 128,
            address: 0,
        };

        let flash_algorithm = FlashAlgorithm {
            flash_properties: FlashProperties {
                address_range: 0..1 << 16,
                page_size: 1024,
                erased_byte_value: 255,
                program_page_timeout: 200,
                erase_sector_timeout: 200,
                sectors: vec![sd],
            },
            ..Default::default()
        };

        let region = NvmRegion {
            name: Some("FLASH".into()),
            access: Some(MemoryAccess {
                boot: true,
                ..Default::default()
            }),
            range: 0..1 << 16,
            cores: vec!["main".into()],
            memory_ports: vec![],
            is_alias: false,
        };

        (region, flash_algorithm)
    }

    #[test]
    fn single_byte_in_single_page() {
        let (region, flash_algorithm) = assemble_demo_flash1();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0, &[42]).unwrap();
        let flash_layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, true)
            .unwrap();

        let erased_byte_value = flash_algorithm.flash_properties.erased_byte_value;

        assert_eq!(
            flash_layout,
            FlashLayout {
                unerased_sectors: vec![],
                sectors: vec![FlashSector {
                    address: 0x0000,
                    size: 0x1000,
                },],
                pages: vec![
                    FlashPage {
                        address: 0x0000,
                        data: {
                            let mut data = vec![erased_byte_value; 1024];
                            data[0] = 42;
                            data
                        },
                    },
                    FlashPage {
                        address: 0x0400,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x0800,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x0C00,
                        data: vec![erased_byte_value; 1024],
                    },
                ],
                fills: vec![
                    FlashFill {
                        address: 0x0001,
                        size: 0x03FF,
                        page_index: 0,
                    },
                    FlashFill {
                        address: 0x0400,
                        size: 0x0400,
                        page_index: 1,
                    },
                    FlashFill {
                        address: 0x0800,
                        size: 0x0400,
                        page_index: 2,
                    },
                    FlashFill {
                        address: 0x0C00,
                        size: 0x0400,
                        page_index: 3,
                    }
                ],
                data_blocks: vec![FlashDataBlockSpan {
                    address: 0,
                    size: 1,
                }],
            }
        )
    }

    #[test]
    fn page_data_without_fills() {
        let (region, flash_algorithm) = assemble_demo_flash1();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0x10, &[1, 2]).unwrap();
        flash_builder.add_data(0x20, &[3]).unwrap();
        let flash_layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, true)
            .unwrap();

        assert_eq!(
            flash_layout.page_data_without_fills(0),
            vec![(0x10, &[1, 2][..]), (0x20, &[3][..])]
        );
        assert!(flash_layout.page_data_without_fills(1).is_empty());
    }

    /// Two sectors with data: one byte at 0x0010, and one byte at 0x1010.
    fn two_sector_layout() -> FlashLayout {
        let (region, flash_algorithm) = assemble_demo_flash1();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0x0010, &[1]).unwrap();
        flash_builder.add_data(0x1010, &[2]).unwrap();
        flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, false)
            .unwrap()
    }

    #[test]
    fn prune_removes_a_matching_sector() {
        let mut layout = two_sector_layout();

        layout.prune(&[CompareOutcome::Match, CompareOutcome::Mismatch]);

        assert_eq!(layout.sectors().len(), 1);
        assert_eq!(layout.sectors()[0].address(), 0x1000);
        assert_eq!(layout.pages().len(), 1);
        assert_eq!(layout.pages()[0].address(), 0x1000);
        assert!(layout.fills().iter().all(|fill| fill.page_index() == 0));
        assert_eq!(layout.fills().len(), 2);
        assert_eq!(
            layout.data_blocks(),
            &[FlashDataBlockSpan {
                address: 0x1010,
                size: 1
            }]
        );
    }

    #[test]
    fn prune_keeps_the_pages_of_an_empty_sector() {
        let mut layout = two_sector_layout();

        layout.prune(&[CompareOutcome::Empty, CompareOutcome::Mismatch]);

        assert_eq!(layout.sectors().len(), 1);
        assert_eq!(layout.sectors()[0].address(), 0x1000);
        assert_eq!(layout.pages().len(), 2);
        // A compressed transfer leaves out the fills, and does not program them.
        assert!(layout.fills().iter().any(|fill| fill.address() < 0x1000));
        assert_eq!(layout.data_blocks().len(), 2);
    }

    #[test]
    fn prune_with_all_mismatches_changes_nothing() {
        let mut layout = two_sector_layout();
        let original = layout.clone();

        layout.prune(&[CompareOutcome::Mismatch, CompareOutcome::Mismatch]);

        assert_eq!(layout, original);
    }

    #[test]
    fn prune_keeps_a_page_when_a_later_sector_mismatches() {
        let (region, flash_algorithm) = assemble_demo_flash2();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0x300, &[1]).unwrap();
        let mut layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, false)
            .unwrap();
        assert_eq!(layout.pages().len(), 1);
        assert_eq!(layout.sectors().len(), 8);

        let mut outcomes = [CompareOutcome::Match; 8];
        outcomes[6] = CompareOutcome::Mismatch;
        layout.prune(&outcomes);

        assert_eq!(layout.pages().len(), 1);
        // The page is programmed, so each sector under it needs an erase.
        assert_eq!(layout.sectors().len(), 8);
    }

    #[test]
    fn equal_bytes_full_single_page() {
        let (region, flash_algorithm) = assemble_demo_flash1();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0, &[42; 1024]).unwrap();
        let flash_layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, true)
            .unwrap();

        let erased_byte_value = flash_algorithm.flash_properties.erased_byte_value;

        assert_eq!(
            flash_layout,
            FlashLayout {
                unerased_sectors: vec![],
                sectors: vec![FlashSector {
                    address: 0x0000,
                    size: 0x1000,
                },],
                pages: vec![
                    FlashPage {
                        address: 0x0000,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x0400,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x0800,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x0C00,
                        data: vec![erased_byte_value; 1024],
                    },
                ],
                fills: vec![
                    FlashFill {
                        address: 0x0400,
                        size: 0x0400,
                        page_index: 1,
                    },
                    FlashFill {
                        address: 0x0800,
                        size: 0x0400,
                        page_index: 2,
                    },
                    FlashFill {
                        address: 0x0C00,
                        size: 0x0400,
                        page_index: 3,
                    }
                ],
                data_blocks: vec![FlashDataBlockSpan {
                    address: 0,
                    size: 1024,
                }],
            }
        )
    }

    #[test]
    fn equal_bytes_one_full_page_one_page_one_byte() {
        let (region, flash_algorithm) = assemble_demo_flash1();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0, &[42; 1025]).unwrap();
        let flash_layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, true)
            .unwrap();

        let erased_byte_value = flash_algorithm.flash_properties.erased_byte_value;

        assert_eq!(
            flash_layout,
            FlashLayout {
                unerased_sectors: vec![],
                sectors: vec![FlashSector {
                    address: 0x0000,
                    size: 0x1000,
                },],
                pages: vec![
                    FlashPage {
                        address: 0x0000,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x0400,
                        data: {
                            let mut data = vec![erased_byte_value; 1024];
                            data[0] = 42;
                            data
                        },
                    },
                    FlashPage {
                        address: 0x0800,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x0C00,
                        data: vec![erased_byte_value; 1024],
                    },
                ],
                fills: vec![
                    FlashFill {
                        address: 0x0401,
                        size: 0x03FF,
                        page_index: 1,
                    },
                    FlashFill {
                        address: 0x0800,
                        size: 0x0400,
                        page_index: 2,
                    },
                    FlashFill {
                        address: 0x0C00,
                        size: 0x0400,
                        page_index: 3,
                    }
                ],
                data_blocks: vec![FlashDataBlockSpan {
                    address: 0,
                    size: 1025,
                }],
            }
        )
    }

    #[test]
    fn equal_bytes_one_full_page_one_page_one_byte_skip_fill() {
        let (region, flash_algorithm) = assemble_demo_flash1();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0, &[42; 1025]).unwrap();
        let flash_layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, false)
            .unwrap();

        let erased_byte_value = flash_algorithm.flash_properties.erased_byte_value;

        assert_eq!(
            flash_layout,
            FlashLayout {
                unerased_sectors: vec![],
                sectors: vec![FlashSector {
                    address: 0x0000,
                    size: 0x1000,
                },],
                pages: vec![
                    FlashPage {
                        address: 0x0000,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x0400,
                        data: {
                            let mut data = vec![erased_byte_value; 1024];
                            data[0] = 42;
                            data
                        },
                    },
                ],
                fills: vec![FlashFill {
                    address: 0x0401,
                    size: 0x03FF,
                    page_index: 1,
                },],
                data_blocks: vec![FlashDataBlockSpan {
                    address: 0,
                    size: 1025,
                }],
            }
        )
    }

    #[test]
    fn equal_bytes_one_page_from_offset_span_two_pages() {
        let (region, flash_algorithm) = assemble_demo_flash1();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(42, &[42; 1024]).unwrap();
        let flash_layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, true)
            .unwrap();

        let erased_byte_value = flash_algorithm.flash_properties.erased_byte_value;

        assert_eq!(
            flash_layout,
            FlashLayout {
                unerased_sectors: vec![],
                sectors: vec![FlashSector {
                    address: 0x000000,
                    size: 0x001000,
                },],
                pages: vec![
                    FlashPage {
                        address: 0x000000,
                        data: {
                            let mut data = vec![42; 1024];
                            for d in &mut data[..42] {
                                *d = erased_byte_value;
                            }
                            data
                        },
                    },
                    FlashPage {
                        address: 0x000400,
                        data: {
                            let mut data = vec![erased_byte_value; 1024];
                            for d in &mut data[..42] {
                                *d = 42;
                            }
                            data
                        },
                    },
                    FlashPage {
                        address: 0x000800,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x000C00,
                        data: vec![erased_byte_value; 1024],
                    },
                ],
                fills: vec![
                    FlashFill {
                        address: 0x000000,
                        size: 0x00002A,
                        page_index: 0,
                    },
                    FlashFill {
                        address: 0x00042A,
                        size: 0x0003D6,
                        page_index: 1,
                    },
                    FlashFill {
                        address: 0x000800,
                        size: 0x000400,
                        page_index: 2,
                    },
                    FlashFill {
                        address: 0x000C00,
                        size: 0x000400,
                        page_index: 3,
                    },
                ],
                data_blocks: vec![FlashDataBlockSpan {
                    address: 42,
                    size: 1024,
                },],
            }
        )
    }

    #[test]
    fn equal_bytes_four_and_a_half_pages_two_sectors() {
        let (region, flash_algorithm) = assemble_demo_flash1();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0, &[42; 5024]).unwrap();
        let flash_layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, true)
            .unwrap();

        let erased_byte_value = flash_algorithm.flash_properties.erased_byte_value;

        assert_eq!(
            flash_layout,
            FlashLayout {
                unerased_sectors: vec![],
                sectors: vec![
                    FlashSector {
                        address: 0x000000,
                        size: 0x001000,
                    },
                    FlashSector {
                        address: 0x001000,
                        size: 0x001000,
                    },
                ],
                pages: vec![
                    FlashPage {
                        address: 0x000000,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x000400,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x000800,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x000C00,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x001000,
                        data: {
                            let mut data = vec![erased_byte_value; 1024];
                            for d in &mut data[..928] {
                                *d = 42;
                            }
                            data
                        },
                    },
                    FlashPage {
                        address: 0x001400,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x001800,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x001C00,
                        data: vec![erased_byte_value; 1024],
                    },
                ],
                fills: vec![
                    FlashFill {
                        address: 0x0013A0,
                        size: 0x000060,
                        page_index: 4,
                    },
                    FlashFill {
                        address: 0x001400,
                        size: 0x000400,
                        page_index: 5,
                    },
                    FlashFill {
                        address: 0x001800,
                        size: 0x000400,
                        page_index: 6,
                    },
                    FlashFill {
                        address: 0x001C00,
                        size: 0x000400,
                        page_index: 7,
                    },
                ],
                data_blocks: vec![FlashDataBlockSpan {
                    address: 0,
                    size: 5024,
                },],
            }
        )
    }

    #[test]
    fn equal_bytes_in_two_data_chunks_multiple_sectors() {
        let (region, flash_algorithm) = assemble_demo_flash1();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0, &[42; 5024]).unwrap();
        flash_builder.add_data(7860, &[42; 5024]).unwrap();
        let flash_layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, true)
            .unwrap();

        let erased_byte_value = flash_algorithm.flash_properties.erased_byte_value;

        assert_eq!(
            flash_layout,
            FlashLayout {
                unerased_sectors: vec![],
                sectors: vec![
                    FlashSector {
                        address: 0x000000,
                        size: 0x001000,
                    },
                    FlashSector {
                        address: 0x001000,
                        size: 0x001000,
                    },
                    FlashSector {
                        address: 0x002000,
                        size: 0x001000,
                    },
                    FlashSector {
                        address: 0x003000,
                        size: 0x001000,
                    },
                ],
                pages: vec![
                    FlashPage {
                        address: 0x000000,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x000400,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x000800,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x000C00,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x001000,
                        data: {
                            let mut data = vec![42; 1024];
                            for d in &mut data[928..1024] {
                                *d = erased_byte_value;
                            }
                            data
                        },
                    },
                    FlashPage {
                        address: 0x001400,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x001800,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x001C00,
                        data: {
                            let mut data = vec![42; 1024];
                            for d in &mut data[..692] {
                                *d = erased_byte_value;
                            }
                            data
                        },
                    },
                    FlashPage {
                        address: 0x002000,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x002400,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x002800,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x002C00,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x003000,
                        data: {
                            let mut data = vec![42; 1024];
                            for d in &mut data[596..1024] {
                                *d = erased_byte_value;
                            }
                            data
                        },
                    },
                    FlashPage {
                        address: 0x003400,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x003800,
                        data: vec![erased_byte_value; 1024],
                    },
                    FlashPage {
                        address: 0x003C00,
                        data: vec![erased_byte_value; 1024],
                    },
                ],
                fills: vec![
                    FlashFill {
                        address: 0x0013A0,
                        size: 0x000060,
                        page_index: 4,
                    },
                    FlashFill {
                        address: 0x001400,
                        size: 0x000400,
                        page_index: 5,
                    },
                    FlashFill {
                        address: 0x001800,
                        size: 0x000400,
                        page_index: 6,
                    },
                    FlashFill {
                        address: 0x001C00,
                        size: 0x0002B4,
                        page_index: 7,
                    },
                    FlashFill {
                        address: 0x003254,
                        size: 0x0001AC,
                        page_index: 12,
                    },
                    FlashFill {
                        address: 0x003400,
                        size: 0x000400,
                        page_index: 13,
                    },
                    FlashFill {
                        address: 0x003800,
                        size: 0x000400,
                        page_index: 14,
                    },
                    FlashFill {
                        address: 0x003C00,
                        size: 0x000400,
                        page_index: 15,
                    },
                ],
                data_blocks: vec![
                    FlashDataBlockSpan {
                        address: 0,
                        size: 5024,
                    },
                    FlashDataBlockSpan {
                        address: 7860,
                        size: 5024,
                    },
                ],
            }
        )
    }

    #[test]
    fn two_data_chunks_multiple_sectors_smaller_than_page() {
        let (region, flash_algorithm) = assemble_demo_flash2();
        let mut flash_builder = FlashBuilder::new();
        flash_builder.add_data(0, &[42; 5024]).unwrap();
        flash_builder.add_data(7860, &[42; 5024]).unwrap();
        let flash_layout = flash_builder
            .build_sectors_and_pages(&region, &flash_algorithm, true)
            .unwrap();

        let erased_byte_value = flash_algorithm.flash_properties.erased_byte_value;

        assert_eq!(
            flash_layout,
            FlashLayout {
                unerased_sectors: vec![],
                sectors: {
                    let mut sectors = Vec::with_capacity(88);
                    for i in 0..40 {
                        sectors.push(FlashSector {
                            address: 128 * i as u64,
                            size: 0x000080,
                        });
                    }

                    for i in 56..104 {
                        sectors.push(FlashSector {
                            address: 128 * i as u64,
                            size: 0x000080,
                        });
                    }

                    sectors
                },
                pages: vec![
                    FlashPage {
                        address: 0x000000,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x000400,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x000800,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x000C00,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x001000,
                        data: {
                            let mut data = vec![42; 1024];
                            for d in &mut data[928..1024] {
                                *d = erased_byte_value;
                            }
                            data
                        },
                    },
                    FlashPage {
                        address: 0x001C00,
                        data: {
                            let mut data = vec![42; 1024];
                            for d in &mut data[..692] {
                                *d = erased_byte_value;
                            }
                            data
                        },
                    },
                    FlashPage {
                        address: 0x002000,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x002400,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x002800,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x002C00,
                        data: vec![42; 1024],
                    },
                    FlashPage {
                        address: 0x003000,
                        data: {
                            let mut data = vec![42; 1024];
                            for d in &mut data[596..1024] {
                                *d = erased_byte_value;
                            }
                            data
                        },
                    },
                ],
                fills: vec![
                    FlashFill {
                        address: 0x0013A0,
                        size: 0x000060,
                        page_index: 4,
                    },
                    FlashFill {
                        address: 0x001C00,
                        size: 0x0002B4,
                        page_index: 5,
                    },
                    FlashFill {
                        address: 0x003254,
                        size: 0x0001AC,
                        page_index: 10,
                    }
                ],
                data_blocks: vec![
                    FlashDataBlockSpan {
                        address: 0,
                        size: 5024,
                    },
                    FlashDataBlockSpan {
                        address: 7860,
                        size: 5024,
                    },
                ],
            }
        )
    }

    // -------------------------------------------------------------------------
    // Tests for FlashProperties methods (iter_sectors, iter_pages, sector_info,
    // page_info).  These are device-independent and require no probe connection.
    // -------------------------------------------------------------------------

    fn uniform_props(start: u64, end: u64, page_size: u32, sector_size: u64) -> FlashProperties {
        FlashProperties {
            address_range: start..end,
            page_size,
            erased_byte_value: 0xFF,
            program_page_timeout: 100,
            erase_sector_timeout: 100,
            sectors: vec![SectorDescription {
                size: sector_size,
                address: 0,
            }],
        }
    }

    #[test]
    fn flash_properties_iter_sectors_uniform() {
        // 4 uniform 4KB sectors spanning 16KB
        let props = uniform_props(0x0000, 0x4000, 1024, 0x1000);
        let sectors: Vec<_> = props.iter_sectors().collect();
        assert_eq!(sectors.len(), 4);
        assert_eq!(sectors[0].base_address, 0x0000);
        assert_eq!(sectors[0].size, 0x1000);
        assert_eq!(sectors[3].base_address, 0x3000);
    }

    #[test]
    fn flash_properties_iter_pages_uniform() {
        // 4 pages of 1KB inside 4KB flash
        let props = uniform_props(0x0000, 0x1000, 0x400, 0x1000);
        let pages: Vec<_> = props.iter_pages().collect();
        assert_eq!(pages.len(), 4);
        assert_eq!(pages[0].base_address, 0x0000);
        assert_eq!(pages[0].size, 0x400);
        assert_eq!(pages[3].base_address, 0x0C00);
    }

    #[test]
    fn flash_properties_sector_info_in_range() {
        let props = uniform_props(0x0800, 0x2800, 0x800, 0x1000);
        // Address inside first sector
        let info = props.sector_info(0x0900).unwrap();
        assert_eq!(info.base_address, 0x0800);
        assert_eq!(info.size, 0x1000);
    }

    #[test]
    fn flash_properties_sector_info_out_of_range() {
        let props = uniform_props(0x0000, 0x1000, 0x400, 0x1000);
        assert!(props.sector_info(0x2000).is_none());
    }

    #[test]
    fn flash_properties_page_info_in_range() {
        let props = uniform_props(0x0000, 0x4000, 0x800, 0x2000);
        let info = props.page_info(0x0900).unwrap();
        assert_eq!(info.base_address, 0x0800);
        assert_eq!(info.size, 0x800);
    }

    #[test]
    fn flash_properties_page_info_out_of_range() {
        let props = uniform_props(0x0000, 0x1000, 0x400, 0x1000);
        assert!(props.page_info(0x5000).is_none());
    }

    #[test]
    fn flash_properties_multi_sector_description() {
        // First 4KB in 1KB sectors, then the next 4KB in 2KB sectors
        let props = FlashProperties {
            address_range: 0x0000..0x8000,
            page_size: 0x400,
            erased_byte_value: 0xFF,
            program_page_timeout: 100,
            erase_sector_timeout: 100,
            sectors: vec![
                SectorDescription {
                    size: 0x1000,
                    address: 0x0000,
                },
                SectorDescription {
                    size: 0x2000,
                    address: 0x4000,
                },
            ],
        };
        let sectors: Vec<_> = props.iter_sectors().collect();
        // 4 sectors of 0x1000 + 2 sectors of 0x2000 = 6 total
        assert_eq!(sectors.len(), 6);
        assert_eq!(sectors[0].size, 0x1000);
        assert_eq!(sectors[4].base_address, 0x4000);
        assert_eq!(sectors[4].size, 0x2000);
        assert_eq!(sectors[5].base_address, 0x6000);
    }

    #[test]
    fn flash_algorithm_delegates_to_flash_properties() {
        // Verify FlashAlgorithm methods produce the same results as FlashProperties methods
        let props = uniform_props(0x0000, 0x4000, 0x800, 0x2000);
        let algo = FlashAlgorithm {
            flash_properties: props.clone(),
            ..Default::default()
        };

        let props_sectors: Vec<_> = props.iter_sectors().collect();
        let algo_sectors: Vec<_> = algo.iter_sectors().collect();
        assert_eq!(props_sectors.len(), algo_sectors.len());
        for (p, a) in props_sectors.iter().zip(algo_sectors.iter()) {
            assert_eq!(p.base_address, a.base_address);
            assert_eq!(p.size, a.size);
        }

        assert_eq!(props.sector_info(0x1500), algo.sector_info(0x1500));
        assert_eq!(props.page_info(0x1500), algo.page_info(0x1500));
    }

    #[test]
    fn sector_of_a_skipped_page_is_not_erased() {
        // Like EFM32GG11B: the last page crosses the end of the region.
        let props = uniform_props(0x0000, 0x10000, 0x3000, 0x1000);
        let region = NvmRegion {
            name: None,
            range: 0x0000..0x10000,
            cores: vec!["main".into()],
            memory_ports: vec![],
            is_alias: false,
            access: None,
        };

        let mut builder = FlashBuilder::new();
        builder.add_data(0xFFFF, &[1]).unwrap();
        let layout = builder.build_layout(&region, &props, false).unwrap();

        assert!(layout.pages.is_empty());
        assert!(layout.sectors.is_empty());
    }
}

#[cfg(test)]
mod proptests {
    use std::collections::BTreeMap;

    use probe_rs_target::{FlashProperties, SectorDescription};
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Checks a layout against a byte-wise model of the added data, for a region that starts
        /// and ends on a sector and page border.
        #[test]
        fn layout_matches_the_added_data(
            sector_shift in 7u32..13,
            page_shift in 5u32..13,
            region_start in 0u64..4,
            region_len in 1u64..8,
            include_empty_pages: bool,
            chunks in prop::collection::vec(
                (0u64..0x9000, prop::collection::vec(any::<u8>(), 1..300)),
                0..8,
            ),
        ) {
            let erased = 0xFF;
            let props = FlashProperties {
                address_range: 0..1 << 16,
                page_size: 1 << page_shift,
                erased_byte_value: erased,
                program_page_timeout: 200,
                erase_sector_timeout: 200,
                sectors: vec![SectorDescription { size: 1 << sector_shift, address: 0 }],
            };
            let align = sector_shift.max(page_shift);
            let region = NvmRegion {
                name: None,
                range: region_start << align..(region_start + region_len) << align,
                cores: vec!["main".into()],
                memory_ports: vec![],
                is_alias: false,
                access: None,
            };

            let mut builder = FlashBuilder::new();
            let mut model = BTreeMap::new();
            for (address, data) in &chunks {
                // Chunks that overlap earlier data are refused.
                if builder.add_data(*address, data).is_ok() {
                    model.extend(data.iter().enumerate().map(|(i, byte)| (address + i as u64, *byte)));
                }
            }
            let layout = builder.build_layout(&region, &props, include_empty_pages).unwrap();

            let sector_of = |address: u64| {
                layout.sectors.iter().find(|s| (s.address..s.address + s.size).contains(&address))
            };
            let mut programmed = BTreeMap::new();
            for (index, page) in layout.pages.iter().enumerate() {
                let range = page.address..page.address + page.data.len() as u64;
                for (address, byte) in range.clone().zip(&page.data) {
                    prop_assert_eq!(*byte, model.get(&address).copied().unwrap_or(erased));
                    prop_assert!(programmed.insert(address, index).is_none(), "pages overlap");
                    prop_assert!(sector_of(address).is_some(), "page is not erased");
                }

                // The fills are the bytes of the page that hold no data.
                let filled: u64 = layout.fills.iter().filter(|f| f.page_index == index).map(|f| f.size).sum();
                prop_assert_eq!(filled + model.range(range).count() as u64, page.data.len() as u64);
            }

            // Data in the region is programmed, and data in an erased sector is not lost.
            for address in model.keys() {
                if region.range.contains(address) || sector_of(*address).is_some() {
                    prop_assert!(programmed.contains_key(address), "data at {address:#x} is lost");
                }
            }
        }
    }
}
