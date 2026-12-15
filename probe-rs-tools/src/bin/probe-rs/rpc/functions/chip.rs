use postcard_rpc::header::VarHeader;

use probe_rs_rpc::chip::{
    ChipInfoRequest, ChipInfoResponse, ListFamiliesResponse, LoadChipFamilyRequest,
};

use crate::rpc::functions::{RpcContext, convert::lift};
use probe_rs_rpc::NoResponse;

pub async fn list_families(
    ctx: &mut RpcContext,
    _header: VarHeader,
    _req: (),
) -> ListFamiliesResponse {
    Ok(ctx
        .registry()
        .await
        .families()
        .iter()
        .map(convert::to_wire_chip_family)
        .collect())
}

pub async fn chip_info(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: ChipInfoRequest,
) -> ChipInfoResponse {
    Ok(convert::to_wire_chip_data(lift(
        ctx.registry().await.get_target_by_name(request.name),
    )?))
}

pub async fn load_chip_family(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: LoadChipFamilyRequest,
) -> NoResponse {
    lift(
        ctx.registry()
            .await
            .add_target_family_from_yaml(&request.families_yaml),
    )?;

    Ok(())
}

pub(crate) mod convert {
    use std::ops::Range;

    use probe_rs::{Target, flashing::FlashLoader};
    use probe_rs_rpc::{
        chip::{
            Chip, ChipData, ChipFamily, ChipMemoryRegion, Core, CoreType, FlashAlgorithm,
            GenericRegion, JEP106Code, MemoryAccess, MemoryRegion, NvmRegion, RamRegion,
        },
        info::WireFlashSector,
    };
    use probe_rs_target::{RawFlashAlgorithm, SectorDescription};

    pub(crate) fn to_wire_jep106_code(value: jep106::JEP106Code) -> JEP106Code {
        JEP106Code {
            id: value.id,
            cc: value.cc,
        }
    }

    pub(crate) fn from_wire_jep106_code(value: JEP106Code) -> jep106::JEP106Code {
        jep106::JEP106Code {
            id: value.id,
            cc: value.cc,
        }
    }

    pub(crate) fn to_wire_chip_family(value: &probe_rs_target::ChipFamily) -> ChipFamily {
        ChipFamily {
            name: value.name.clone(),
            manufacturer: value.manufacturer.map(to_wire_jep106_code),
            variants: value.variants.iter().map(to_wire_chip).collect(),
        }
    }

    pub(crate) fn to_wire_chip(value: &probe_rs_target::Chip) -> Chip {
        Chip {
            name: value.name.clone(),
        }
    }

    pub(crate) fn to_wire_chip_data(value: Target) -> ChipData {
        ChipData {
            memory_map: value
                .memory_map
                .iter()
                .map(|region| ChipMemoryRegion {
                    flash_algorithms: region
                        .as_nvm_region()
                        .map(|nvm| flash_algorithms_for_region(&value, nvm))
                        .unwrap_or_default(),
                    region: to_wire_memory_region(region.clone()),
                })
                .collect(),
            cores: value.cores.into_iter().map(to_wire_core).collect(),
        }
    }

    pub(crate) fn to_wire_core(value: probe_rs_target::Core) -> Core {
        Core {
            name: value.name,
            core_type: to_wire_core_type(value.core_type),
        }
    }

    pub(crate) fn to_wire_core_type(value: probe_rs_target::CoreType) -> CoreType {
        match value {
            probe_rs_target::CoreType::Armv6m => CoreType::Armv6m,
            probe_rs_target::CoreType::Armv7a => CoreType::Armv7a,
            probe_rs_target::CoreType::Armv7r => CoreType::Armv7r,
            probe_rs_target::CoreType::Armv7m => CoreType::Armv7m,
            probe_rs_target::CoreType::Armv7em => CoreType::Armv7em,
            probe_rs_target::CoreType::Armv8a => CoreType::Armv8a,
            probe_rs_target::CoreType::Armv8m => CoreType::Armv8m,
            probe_rs_target::CoreType::Riscv => CoreType::Riscv,
            probe_rs_target::CoreType::Riscv64 => CoreType::Riscv64,
            probe_rs_target::CoreType::Xtensa => CoreType::Xtensa,
        }
    }

    pub(crate) fn to_wire_memory_region(value: probe_rs_target::MemoryRegion) -> MemoryRegion {
        match value {
            probe_rs_target::MemoryRegion::Ram(rr) => MemoryRegion::Ram(to_wire_ram_region(rr)),
            probe_rs_target::MemoryRegion::Generic(gr) => {
                MemoryRegion::Generic(to_wire_generic_region(gr))
            }
            probe_rs_target::MemoryRegion::Nvm(nr) => MemoryRegion::Nvm(to_wire_nvm_region(nr)),
        }
    }

    pub(crate) fn to_wire_nvm_region(value: probe_rs_target::NvmRegion) -> NvmRegion {
        NvmRegion {
            name: value.name,
            range: (value.range.start, value.range.end),
            cores: value.cores,
            is_alias: value.is_alias,
            access: value.access.map(to_wire_memory_access),
        }
    }

    fn flash_algorithms_for_region(
        target: &Target,
        region: &probe_rs_target::NvmRegion,
    ) -> Vec<FlashAlgorithm> {
        // The flash loader programs a region through its first core.
        let Some(core) = region.cores.first() else {
            return vec![];
        };
        let select = |preferred: &[String]| {
            FlashLoader::get_flash_algorithm_for_region(region, target, core, preferred).ok()
        };
        let default = select(&[]);

        target
            .flash_algorithms
            .iter()
            // The loader ignores a preferred algorithm that does not fit the region.
            .filter(|algo| {
                select(std::slice::from_ref(&algo.name))
                    .is_some_and(|selected| selected.name == algo.name)
            })
            .map(|algo| FlashAlgorithm {
                name: algo.name.clone(),
                default: default.is_some_and(|default| default.name == algo.name),
                page_size: algo.flash_properties.page_size,
                sectors: sector_groups(algo)
                    .into_iter()
                    .filter_map(|group| sectors_in_range(group, &region.range))
                    .collect(),
            })
            .collect()
    }

    /// Returns the sectors of the algorithm at absolute addresses, grouped by size.
    pub(crate) fn sector_groups(algo: &RawFlashAlgorithm) -> Vec<WireFlashSector> {
        let flash = &algo.flash_properties.address_range;

        let mut sectors = algo.flash_properties.sectors.clone();
        sectors.sort_by_key(|s| s.address);
        let flash_size = flash.end - flash.start;
        sectors.push(SectorDescription {
            size: 0,
            address: flash_size,
        });

        sectors
            .iter()
            .zip(sectors.iter().skip(1))
            .map(|(current, next)| (current, next.address.min(flash_size)))
            .filter(|(current, end)| current.address < *end)
            .map(|(current, end)| WireFlashSector {
                start: flash.start + current.address,
                length: end - current.address,
                blocksize: current.size,
            })
            .collect()
    }

    /// Reduces a group to the whole sectors that overlap `range`.
    fn sectors_in_range(group: WireFlashSector, range: &Range<u64>) -> Option<WireFlashSector> {
        let start = group.start.max(range.start);
        let end = (group.start + group.length).min(range.end);
        if start >= end || group.blocksize == 0 {
            return None;
        }

        let first = (start - group.start) / group.blocksize;
        let last = (end - group.start).div_ceil(group.blocksize);

        Some(WireFlashSector {
            start: group.start + first * group.blocksize,
            length: (last - first) * group.blocksize,
            blocksize: group.blocksize,
        })
    }

    pub(crate) fn to_wire_ram_region(value: probe_rs_target::RamRegion) -> RamRegion {
        RamRegion {
            name: value.name,
            range: (value.range.start, value.range.end),
            cores: value.cores,
            access: value.access.map(to_wire_memory_access),
        }
    }

    pub(crate) fn to_wire_generic_region(value: probe_rs_target::GenericRegion) -> GenericRegion {
        GenericRegion {
            name: value.name,
            range: (value.range.start, value.range.end),
            cores: value.cores,
            access: value.access.map(to_wire_memory_access),
        }
    }

    pub(crate) fn to_wire_memory_access(value: probe_rs_target::MemoryAccess) -> MemoryAccess {
        MemoryAccess {
            read: value.read,
            write: value.write,
            execute: value.execute,
            boot: value.boot,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::convert::to_wire_chip_data;
    use probe_rs::config::Registry;
    use probe_rs_rpc::{chip::FlashAlgorithm, info::WireFlashSector};

    fn flash_algorithms(target: &str, region_start: u64) -> Vec<FlashAlgorithm> {
        let registry = Registry::from_builtin_families();
        let target = registry.get_target_by_name(target).unwrap();
        to_wire_chip_data(target)
            .memory_map
            .into_iter()
            .find(|memory| memory.region.address_range().start == region_start)
            .unwrap()
            .flash_algorithms
    }

    #[test]
    fn flash_algorithm_that_covers_part_of_the_region_is_not_listed() {
        let algorithms = flash_algorithms("MIMXRT1052DVL6B", 0x6000_0000);

        assert_eq!(algorithms.len(), 1);
        assert_eq!(algorithms[0].name, "mimxrt105x_hyper_256kb_sec");
    }

    #[test]
    fn sectors_start_at_a_region_inside_the_algorithm_range() {
        let algorithms = flash_algorithms("STM32H743ZI", 0x0810_0000);

        assert_eq!(
            algorithms[0].sectors,
            [WireFlashSector {
                start: 0x0810_0000,
                length: 0x0010_0000,
                blocksize: 0x2_0000,
            }]
        );
    }
}
