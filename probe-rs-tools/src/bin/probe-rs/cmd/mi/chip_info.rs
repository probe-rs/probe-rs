use probe_rs_mi::chip_info::{
    Access, ChipInfo, Core, FlashAlgorithm, MemoryRegion, NvmRegion, Region, Sectors,
};
use probe_rs_rpc::{chip, info::WireFlashSector};
use probe_rs_rpc_client::RpcClient;

#[derive(clap::Parser)]
#[group(skip)]
pub struct Cmd {
    /// The name of the chip to describe.
    name: String,
}

impl Cmd {
    pub async fn run(self, client: RpcClient) -> anyhow::Result<()> {
        let data = client.chip_info(&self.name).await?;
        let info = to_mi_chip_info(self.name, data);
        println!("{}", serde_json::to_string(&info)?);
        Ok(())
    }
}

fn to_mi_chip_info(chip: String, data: chip::ChipData) -> ChipInfo {
    ChipInfo {
        chip,
        cores: data.cores.into_iter().map(to_mi_core).collect(),
        memory_map: data
            .memory_map
            .into_iter()
            .map(to_mi_memory_region)
            .collect(),
    }
}

fn to_mi_core(core: chip::Core) -> Core {
    Core {
        name: core.name,
        core_type: format!("{:?}", core.core_type).to_ascii_lowercase(),
    }
}

fn to_mi_memory_region(memory: chip::ChipMemoryRegion) -> MemoryRegion {
    match memory.region {
        chip::MemoryRegion::Ram(ram) => {
            MemoryRegion::Ram(to_mi_region(ram.name, ram.range, ram.cores, ram.access))
        }
        chip::MemoryRegion::Generic(generic) => MemoryRegion::Generic(to_mi_region(
            generic.name,
            generic.range,
            generic.cores,
            generic.access,
        )),
        chip::MemoryRegion::Nvm(nvm) => MemoryRegion::Nvm(NvmRegion {
            region: to_mi_region(nvm.name, nvm.range, nvm.cores, nvm.access),
            is_alias: nvm.is_alias,
            flash_algorithms: memory
                .flash_algorithms
                .into_iter()
                .map(to_mi_flash_algorithm)
                .collect(),
        }),
    }
}

fn to_mi_region(
    name: Option<String>,
    (start, end): (u64, u64),
    cores: Vec<String>,
    access: Option<chip::MemoryAccess>,
) -> Region {
    let access = access.unwrap_or_default();
    Region {
        name,
        start,
        end,
        cores,
        access: Access {
            read: access.read,
            write: access.write,
            execute: access.execute,
            boot: access.boot,
        },
    }
}

fn to_mi_flash_algorithm(algorithm: chip::FlashAlgorithm) -> FlashAlgorithm {
    FlashAlgorithm {
        name: algorithm.name,
        default: algorithm.default,
        page_size: algorithm.page_size,
        sectors: algorithm.sectors.into_iter().map(to_mi_sectors).collect(),
    }
}

fn to_mi_sectors(sectors: WireFlashSector) -> Sectors {
    Sectors {
        start: sectors.start,
        end: sectors.start + sectors.length,
        size: sectors.blocksize,
    }
}

#[cfg(test)]
mod test {
    use super::to_mi_chip_info;
    use crate::rpc::functions::chip::convert::to_wire_chip_data;
    use probe_rs::config::Registry;

    // The flash has sectors of several sizes, and the OTP sector is larger than the OTP region.
    #[test]
    fn chip_info_json() {
        let name = "STM32F765BG";
        let registry = Registry::from_builtin_families();
        let target = registry.get_target_by_name(name).unwrap();

        let info = to_mi_chip_info(name.to_string(), to_wire_chip_data(target));

        insta::assert_snapshot!(serde_json::to_string_pretty(&info).unwrap());
    }
}
