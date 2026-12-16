use std::ops::Range;

use postcard_rpc::header::VarHeader;
use probe_rs::{Core, CoreDump, CoreType, MemoryInterface, config::MemoryRegion};
use probe_rs_debug::DebugInfo;
use probe_rs_rpc::core_ops::{
    CoreAccessRequest, CoreDumpDefaultResponse, WireDefaultCoreDump, WireSkippedRange,
};

use crate::rpc::functions::{
    RpcContext, convert::lift, core_ops::convert::to_wire_core_dump,
    stack_trace::variable_memory_ranges,
};

/// The System Control Space of Cortex-M cores. It holds the fault status registers.
const CORTEX_M_SCS: Range<u64> = 0xE000_E000..0xE000_F000;

/// The largest range that [`core_dump_default`] reads. Larger RAM regions are usually external
/// memory, which takes minutes to read.
const MAX_DUMP_RANGE: u64 = 16 * 1024 * 1024;

/// The most memory that [`core_dump_default`] reads in total. The dump goes back in one RPC reply,
/// and the client ends the connection on a reply larger than 256 MiB.
const MAX_DUMP_SIZE: u64 = 128 * 1024 * 1024;

/// Variable ranges closer than this are joined into one, to keep the number of reads small.
const VARIABLE_RANGE_JOIN_DISTANCE: u64 = 0x400;

/// Dumps a halted core with the default memory ranges: all RAM that the core can read, the System
/// Control Space on Cortex-M, and, when the session has debug information, the memory that the
/// variables point at in the RAM and non-volatile memory of the core.
///
/// A range that the target cannot read, that is larger than [`MAX_DUMP_RANGE`], or that does not fit
/// in [`MAX_DUMP_SIZE`] or the read limit of the server is left out and returned with the reason. A
/// failed probe fails the dump.
pub async fn core_dump_default(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: CoreAccessRequest,
) -> CoreDumpDefaultResponse {
    let debug_info = ctx
        .with_server_debug_state(request.sessid, |state| state.debug_info.clone())
        .await;

    let mut session = ctx.session(request.sessid).await;
    let core_index = request.core as usize;
    let memory_map = session.target().memory_map.clone();
    let core_name = session
        .target()
        .cores
        .get(core_index)
        .map(|core| core.name.clone())
        .unwrap_or_default();
    let mut core = lift(session.core(core_index))?;
    if !lift(core.core_halted())? {
        Err("The core must be halted to dump it")?;
    }

    let (ranges, large): (Vec<_>, Vec<_>) =
        default_ranges(&memory_map, &core_name, core.core_type())
            .into_iter()
            .partition(|range| range.end - range.start <= MAX_DUMP_RANGE);
    let limit_mib = MAX_DUMP_RANGE / (1024 * 1024);
    let skipped: Vec<_> = large
        .into_iter()
        .map(|range| WireSkippedRange {
            range,
            reason: format!("larger than {limit_mib} MiB"),
        })
        .collect();

    let variable_ranges = debug_info
        .map(|debug_info| variable_ranges(&debug_info, &mut core))
        .unwrap_or_default();

    let mut dump = lift(CoreDump::dump_core(&mut core, Vec::new()))?;
    let limit = MAX_DUMP_SIZE.min(ctx.max_read_size());
    let mut reader = DumpReader {
        data: Vec::new(),
        skipped,
        limit,
        remaining: limit,
    };
    for range in ranges {
        lift(reader.read(&mut core, range))?;
    }
    // Filter against the ranges that were read, so that a variable in a region that failed to read
    // as a whole is still read on its own.
    let read_ranges: Vec<_> = reader.data.iter().map(|(range, _)| range.clone()).collect();
    for range in variable_dump_ranges(&memory_map, &core_name, &read_ranges, variable_ranges) {
        lift(reader.read(&mut core, range))?;
    }
    dump.data = merge_adjacent_ranges(reader.data);

    Ok(WireDefaultCoreDump {
        dump: to_wire_core_dump(dump),
        skipped: reader.skipped,
    })
}

/// The memory ranges that the variables of `core` point at, or none if the walk fails.
fn variable_ranges(debug_info: &DebugInfo, core: &mut Core<'_>) -> Vec<Range<u64>> {
    variable_memory_ranges(debug_info, core).unwrap_or_else(|error| {
        tracing::warn!("The coredump leaves out the memory of the variables: {error}");
        Vec::new()
    })
}

/// The memory that [`core_dump_default`] has read, and the ranges that it left out.
struct DumpReader {
    data: Vec<(Range<u64>, Vec<u8>)>,
    skipped: Vec<WireSkippedRange>,
    /// The most bytes that the dump may read.
    limit: u64,
    /// The bytes that the dump may still read.
    remaining: u64,
}

impl DumpReader {
    /// Reads `range`, or adds it to the left-out ranges with the reason. A failed probe is an error.
    fn read(&mut self, core: &mut Core<'_>, range: Range<u64>) -> Result<(), probe_rs::Error> {
        let size = range.end - range.start;
        if size > self.remaining {
            self.skipped.push(WireSkippedRange {
                range,
                reason: format!("the dump would be larger than {} bytes", self.limit),
            });
            return Ok(());
        }

        let mut bytes = vec![0; size as usize];
        match core.read(range.start, &mut bytes) {
            Ok(()) => {
                self.remaining -= size;
                self.data.push((range, bytes));
            }
            Err(error) => {
                // A failed memory read and a failed probe give the same error. A failed probe
                // also fails the status read.
                core.status()?;
                self.skipped.push(WireSkippedRange {
                    range,
                    reason: error.to_string(),
                });
            }
        }
        Ok(())
    }
}

/// All RAM that `core_name` can read, aliases included, and the System Control Space on Cortex-M.
fn default_ranges(
    memory_map: &[MemoryRegion],
    core_name: &str,
    core_type: CoreType,
) -> Vec<Range<u64>> {
    let mut ranges: Vec<_> = memory_map
        .iter()
        .filter_map(MemoryRegion::as_ram_region)
        .filter(|ram| ram.is_readable() && ram.accessible_by(core_name))
        .map(|ram| ram.range.clone())
        .collect();
    if core_type.is_cortex_m() {
        ranges.push(CORTEX_M_SCS);
    }
    ranges
}

/// The ranges of `variable_ranges` that a dump reads in addition to `dump_ranges`: those that lie
/// in one RAM or non-volatile memory region that `core_name` can read, and that no range of
/// `dump_ranges` holds. Ranges in the same region that are close are joined.
///
/// Memory outside these regions, such as peripheral registers, can change when it is read.
fn variable_dump_ranges(
    memory_map: &[MemoryRegion],
    core_name: &str,
    dump_ranges: &[Range<u64>],
    mut variable_ranges: Vec<Range<u64>>,
) -> Vec<Range<u64>> {
    let contains = |outer: &Range<u64>, inner: &Range<u64>| {
        outer.start <= inner.start && inner.end <= outer.end
    };
    variable_ranges.sort_by_key(|range| range.start);

    let regions = memory_map
        .iter()
        .filter_map(|region| readable_region(region, core_name));

    let mut ranges = Vec::new();
    for region in regions {
        ranges.extend(join_close_ranges(variable_ranges.iter().filter(|range| {
            contains(region, range) && !dump_ranges.iter().any(|dump| contains(dump, range))
        })));
    }
    ranges
}

/// The range of `region` if it is RAM or non-volatile memory that `core_name` can read.
fn readable_region<'a>(region: &'a MemoryRegion, core_name: &str) -> Option<&'a Range<u64>> {
    match region {
        MemoryRegion::Ram(ram) if ram.is_readable() && ram.accessible_by(core_name) => {
            Some(&ram.range)
        }
        MemoryRegion::Nvm(nvm) if nvm.is_readable() && nvm.accessible_by(core_name) => {
            Some(&nvm.range)
        }
        _ => None,
    }
}

/// Joins the sorted `ranges` that are closer than [`VARIABLE_RANGE_JOIN_DISTANCE`].
fn join_close_ranges<'a>(ranges: impl Iterator<Item = &'a Range<u64>>) -> Vec<Range<u64>> {
    let mut joined: Vec<Range<u64>> = Vec::new();
    for range in ranges {
        match joined.last_mut() {
            Some(last) if range.start <= last.end.saturating_add(VARIABLE_RANGE_JOIN_DISTANCE) => {
                last.end = last.end.max(range.end);
            }
            _ => joined.push(range.clone()),
        }
    }
    joined
}

/// Joins memory chunks that touch, so that a read across a region boundary finds one chunk.
fn merge_adjacent_ranges(mut data: Vec<(Range<u64>, Vec<u8>)>) -> Vec<(Range<u64>, Vec<u8>)> {
    data.sort_by_key(|(range, _)| range.start);

    let mut merged: Vec<(Range<u64>, Vec<u8>)> = Vec::with_capacity(data.len());
    for (range, bytes) in data {
        match merged.last_mut() {
            Some((last, last_bytes)) if last.end == range.start => {
                last.end = range.end;
                last_bytes.extend(bytes);
            }
            _ => merged.push((range, bytes)),
        }
    }

    merged
}

#[cfg(test)]
mod test {
    use probe_rs::{
        CoreType,
        config::{GenericRegion, MemoryAccess, MemoryRegion, NvmRegion, RamRegion},
    };

    use std::sync::Once;

    use super::{default_ranges, merge_adjacent_ranges, variable_dump_ranges};

    fn ram(
        range: std::ops::Range<u64>,
        cores: &[&str],
        access: Option<MemoryAccess>,
    ) -> MemoryRegion {
        MemoryRegion::Ram(RamRegion {
            name: None,
            range,
            cores: cores.iter().map(|core| core.to_string()).collect(),
            memory_ports: vec![],
            is_alias: false,
            access,
        })
    }

    fn memory_map() -> Vec<MemoryRegion> {
        vec![
            MemoryRegion::Nvm(NvmRegion {
                name: None,
                range: 0x0000_0000..0x0004_0000,
                cores: vec!["app".to_string()],
                memory_ports: vec![],
                is_alias: false,
                access: None,
            }),
            ram(0x0080_0000..0x0082_0000, &["app", "net"], None),
            MemoryRegion::Generic(GenericRegion {
                name: None,
                range: 0x4000_0000..0x5000_0000,
                cores: vec!["app".to_string()],
                memory_ports: vec![],
                access: None,
            }),
            ram(0x2000_0000..0x2002_0000, &["app"], None),
            ram(0x2100_0000..0x2101_0000, &["net"], None),
            ram(
                0x3000_0000..0x3000_1000,
                &["app", "net"],
                Some(MemoryAccess {
                    read: false,
                    ..MemoryAccess::default()
                }),
            ),
        ]
    }

    #[test]
    fn default_ranges_are_the_cores_readable_ram_and_the_cortex_m_scs() {
        assert_eq!(
            default_ranges(&memory_map(), "app", CoreType::Armv8m),
            vec![
                0x0080_0000..0x0082_0000,
                0x2000_0000..0x2002_0000,
                0xE000_E000..0xE000_F000,
            ]
        );
        assert_eq!(
            default_ranges(&memory_map(), "net", CoreType::Riscv),
            vec![0x0080_0000..0x0082_0000, 0x2100_0000..0x2101_0000]
        );
    }

    #[test]
    fn variable_dump_ranges_are_the_new_ranges_in_memory_regions_joined() {
        let memory_map = memory_map();
        let dump_ranges = default_ranges(&memory_map, "app", CoreType::Armv8m);

        let variable_ranges = vec![
            // Flash, close together: joined.
            0x0000_1000..0x0000_1010,
            0x0000_1200..0x0000_1204,
            // Flash, far from the others.
            0x0000_8000..0x0000_8004,
            // Inside a RAM range that the dump already reads.
            0x2000_0100..0x2000_0104,
            // Peripheral registers, and memory outside every region.
            0x4000_0000..0x4000_0004,
            0x6000_0000..0x6000_0004,
            // Runs past the end of flash.
            0x0003_FFFC..0x0004_0004,
        ];

        assert_eq!(
            variable_dump_ranges(&memory_map, "app", &dump_ranges, variable_ranges),
            vec![0x0000_1000..0x0000_1204, 0x0000_8000..0x0000_8004]
        );
    }

    #[test]
    fn espressif_flash_is_dumped_only_through_its_bus_window() {
        static ESPRESSIF_TARGETS: Once = Once::new();
        ESPRESSIF_TARGETS.call_once(probe_rs_espressif::register_plugin);
        let target = probe_rs::config::Registry::from_builtin_families()
            .get_target_by_name("esp32s3")
            .unwrap();
        let dump_ranges = default_ranges(&target.memory_map, "cpu0", CoreType::Xtensa);

        let variable_ranges = vec![
            // The flash's own address space, which only the flash loader reads. A dangling pointer
            // of an empty slice points here.
            0x0000_0004..0x0000_0068,
            // The same flash, as the CPU reads it through the data bus.
            0x3c00_0020..0x3c00_0040,
        ];

        assert_eq!(
            variable_dump_ranges(&target.memory_map, "cpu0", &dump_ranges, variable_ranges),
            vec![0x3c00_0020..0x3c00_0040]
        );
    }

    #[test]
    fn adjacent_dump_ranges_are_merged() {
        let data = vec![
            (0x2003_0000..0x2004_0000, vec![2; 0x1_0000]),
            (0xE000_E000..0xE000_F000, vec![3; 0x1000]),
            (0x2000_0000..0x2003_0000, vec![1; 0x3_0000]),
        ];

        let merged = merge_adjacent_ranges(data);

        let ranges = merged
            .iter()
            .map(|(range, _)| range.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            ranges,
            vec![0x2000_0000..0x2004_0000, 0xE000_E000..0xE000_F000]
        );
        assert_eq!(merged[0].1[0x2_FFFF], 1);
        assert_eq!(merged[0].1[0x3_0000], 2);
        assert_eq!(merged[0].1.len(), 0x4_0000);
    }
}
