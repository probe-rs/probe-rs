pub(crate) mod data;
pub(crate) use data::{GdbRegisterSource, TargetDescription, build_target_description};

#[cfg(test)]
mod test;

use std::ops::Range;

use super::RuntimeTarget;
use super::utils::copy_range_to_buf;
use probe_rs::CoreType;
use probe_rs_rpc::chip::MemoryRegion;
use probe_rs_rpc::info::WireFlashSector;

use anyhow::anyhow;
use gdbstub::target::TargetError;
use gdbstub::target::ext::memory_map::MemoryMap;
use gdbstub::target::ext::target_description_xml_override::TargetDescriptionXmlOverride;

impl TargetDescriptionXmlOverride for RuntimeTarget {
    fn target_description_xml(
        &self,
        annex: &[u8],
        offset: u64,
        length: usize,
        buf: &mut [u8],
    ) -> gdbstub::target::TargetResult<usize, Self> {
        if annex != b"target.xml" {
            return Err(TargetError::Fatal(anyhow!(
                "Unsupported annex: '{}'",
                String::from_utf8_lossy(annex)
            )));
        }

        let xml = self.target_desc.get_target_xml();
        Ok(copy_range_to_buf(xml.as_bytes(), offset, length, buf))
    }
}

impl RuntimeTarget {
    pub(crate) fn load_target_desc(&mut self) -> Result<usize, anyhow::Error> {
        // `cores_status` skips disabled cores and fails on any other error.
        let cores = self.cores.iter().map(|core| core.index as u32).collect();
        let enabled = self
            .block_on(self.session.cores_status(Some(cores)))?
            .statuses;
        let position = self
            .cores
            .iter()
            .position(|core| {
                enabled
                    .iter()
                    .any(|(index, _)| *index as usize == core.index)
            })
            .ok_or_else(|| anyhow!("None of the GDB stub's cores is enabled"))?;
        let metadata = self.core_metadata(position)?;

        self.target_desc = build_target_description(
            metadata.registers,
            self.cores[position].core_type,
            metadata.instruction_set,
        );
        Ok(position)
    }

    pub(crate) fn build_memory_map_xml(&self, position: usize) -> Result<String, anyhow::Error> {
        let core = &self.cores[position];
        let metadata = core
            .metadata
            .ok_or_else(|| anyhow!("Core {} has no metadata", core.index))?;
        let core_type = core.core_type;

        let address_size = metadata
            .registers
            .pc()
            .map(|reg| reg.size_in_bits())
            .unwrap_or(32);

        Ok(gdb_memory_map_from_wire(
            &self.memory_map,
            &self.flash_sectors,
            core_type,
            address_size,
        ))
    }
}

impl MemoryMap for RuntimeTarget {
    fn memory_map_xml(
        &self,
        offset: u64,
        length: usize,
        buf: &mut [u8],
    ) -> gdbstub::target::TargetResult<usize, Self> {
        let xml = self
            .memory_map_xml
            .as_deref()
            .ok_or_else(|| TargetError::Fatal(anyhow!("Memory map is not ready")))?;
        Ok(copy_range_to_buf(xml.as_bytes(), offset, length, buf))
    }
}

/// The size of the address space. The 64-bit size does not fit, so its last address is left out.
fn address_space_size(address_size: usize) -> u64 {
    match address_size {
        64 => u64::MAX,
        _ => 1 << 32,
    }
}

fn full_ram_memory_map(address_size: usize) -> String {
    let length = address_space_size(address_size);

    format!(
        r#"<?xml version="1.0"?>
<!DOCTYPE memory-map PUBLIC "+//IDN gnu.org//DTD GDB Memory Map V1.0//EN" "http://sourceware.org/gdb/gdb-memory-map.dtd">
<memory-map>
<memory type="ram" start="0x0" length="{length:#x}"/>
</memory-map>"#
    )
}

/// Adds an entry of the given kind for every part of `range` that has no entry yet.
fn fill_gaps(entries: &mut Vec<(Range<u64>, String)>, range: Range<u64>, kind: &str) {
    entries.sort_by_key(|(range, _)| range.start);

    let mut gaps = Vec::new();
    let mut start = range.start;
    for (entry, _) in entries.iter() {
        gaps.push(start..entry.start.min(range.end));
        start = start.max(entry.end);
    }
    gaps.push(start..range.end);

    for gap in gaps.into_iter().filter(|gap| !gap.is_empty()) {
        let start = gap.start;
        let length = gap.end - gap.start;
        let entry = format!(r#"<memory type="{kind}" start="{start:#x}" length="{length:#x}"/>\n"#);
        entries.push((gap, entry));
    }
}

fn gdb_memory_map_from_wire(
    memory_map: &[MemoryRegion],
    flash_sectors: &[WireFlashSector],
    primary_core_type: CoreType,
    address_size: usize,
) -> String {
    // Cortex-A cores use virtual addressing; any address may be valid.
    if matches!(primary_core_type, CoreType::Armv7a | CoreType::Armv8a) {
        return full_ram_memory_map(address_size);
    }

    if memory_map.is_empty() && flash_sectors.is_empty() {
        return full_ram_memory_map(address_size);
    }

    let mut xml_map = r#"<?xml version="1.0"?>
<!DOCTYPE memory-map PUBLIC "+//IDN gnu.org//DTD GDB Memory Map V1.0//EN" "http://sourceware.org/gdb/gdb-memory-map.dtd">
<memory-map>
"#
    .to_owned();

    let mut entries = Vec::new();
    for sector in flash_sectors {
        let entry = format!(
            r#"<memory type="flash" start="{start:#x}" length="{length:#x}"><property name="blocksize">{blocksize:#x}</property></memory>\n"#,
            start = sector.start,
            length = sector.length,
            blocksize = sector.blocksize,
        );
        entries.push((sector.start..sector.start + sector.length, entry));
    }

    for region in memory_map {
        let kind = match region {
            MemoryRegion::Ram(_) => "ram",
            MemoryRegion::Generic(_) | MemoryRegion::Nvm(_) => "rom",
        };
        fill_gaps(&mut entries, region.address_range(), kind);
    }

    // GDB refuses to access addresses that are not in the map, and writes software breakpoints into
    // `ram`. Only the Cortex-M ranges that are not executable by default become `ram`: peripherals,
    // external devices and the system area.
    if primary_core_type.is_cortex_m() {
        fill_gaps(&mut entries, 0x4000_0000..0x6000_0000, "ram");
        fill_gaps(&mut entries, 0xA000_0000..0x1_0000_0000, "ram");
    }
    // GDB can read `rom`, and uses hardware breakpoints there.
    fill_gaps(&mut entries, 0..address_space_size(address_size), "rom");

    entries.sort_by_key(|(range, _)| range.start);
    for (_, entry) in entries {
        xml_map.push_str(&entry);
    }

    xml_map.push_str(r#"</memory-map>"#);
    xml_map
}
