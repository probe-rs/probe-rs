use crate::flash_device::FlashDevice;
use anyhow::{Context, Result, anyhow};
use probe_rs_target::{FlashProperties, MemoryRange, RawFlashAlgorithm, SectorDescription};

/// Extract a chunk of data from an ELF binary.
///
/// This does only return the data chunk if it is fully contained in one section.
/// If it is across two sections, no chunk will be returned.
pub(crate) fn read_elf_bin_data<'a>(
    elf: &'a goblin::elf::Elf<'_>,
    buffer: &'a [u8],
    address: u32,
    size: u32,
) -> Option<&'a [u8]> {
    log::debug!("Trying to read {size} bytes from {address:#010x}.");

    let start = address as u64;
    let end = (address + size) as u64;
    let range_to_read = start..end;

    // Iterate all segments.
    for ph in &elf.program_headers {
        let segment_address = ph.p_paddr;
        let segment_size = ph.p_memsz.min(ph.p_filesz);

        log::debug!("Segment address: {segment_address:#010x}");
        log::debug!("Segment size:    {segment_size} bytes");

        let segment = segment_address..segment_address + segment_size;
        // If the requested data is not fully inside of the current segment, skip the segment.
        if !segment.contains_range(&range_to_read) {
            log::debug!("Skipping segment.");
            continue;
        }

        let start = ph.p_offset as u32 + address - segment_address as u32;
        return Some(&buffer[start as usize..][..size as usize]);
    }

    None
}

fn extract_flash_device(elf: &goblin::elf::Elf, buffer: &[u8]) -> Result<FlashDevice> {
    // Extract the flash device info.
    for sym in elf.syms.iter() {
        let name = &elf.strtab[sym.st_name];

        if name == "FlashDevice" {
            // This struct contains information about the FLM file structure.
            let address = sym.st_value as u32;
            return FlashDevice::new(elf, buffer, address);
        }
    }

    // Failed to find flash device
    Err(anyhow!("Failed to find 'FlashDevice' symbol in ELF file."))
}

/// ELF symbol name prefix that marks a vendor-specific entry point.
///
/// Any public function symbol whose name starts with this prefix is automatically extracted into
/// [`RawFlashAlgorithm::vendor_functions`]. The prefix itself is stripped when forming the map
/// key, so `VendorFunc_read_flash_size` becomes the entry `read_flash_size`.
pub const VENDOR_FUNCTION_PREFIX: &str = "VendorFunc_";

/// Extracts a position & memory independent flash algorithm blob from the provided ELF file.
///
/// ELF symbols whose names start with [`VENDOR_FUNCTION_PREFIX`] are automatically extracted as
/// vendor-specific entry points. Their code-section-relative offsets are inserted into
/// [`RawFlashAlgorithm::vendor_functions`] with the prefix stripped from the key.
///
/// When `existing_algo` is `Some`, its non-symbol fields are kept. Every entry point, the vendor
/// functions and the RTT location come from the ELF alone, so those that the ELF lacks are cleared.
///
/// An ELF linked to a non-zero address is loaded there. One linked to 0, as the CMSIS-Pack format
/// requires, is position independent unless `fixed_load_address` is set.
pub fn extract_flash_algo(
    existing_algo: Option<RawFlashAlgorithm>,
    buffer: &[u8],
    file_name: &std::path::Path,
    default: bool,
    fixed_load_address: bool,
) -> Result<RawFlashAlgorithm> {
    let mut algo = existing_algo.unwrap_or_default();

    let elf = goblin::elf::Elf::parse(buffer)?;

    let flash_device = extract_flash_device(&elf, buffer).context(format!(
        "Failed to extract flash information from ELF file '{}'.",
        file_name.display()
    ))?;

    // Extract binary blob.
    let algorithm_binary = crate::algorithm_binary::AlgorithmBinary::new(&elf, buffer)?;
    algo.instructions = algorithm_binary.blob();

    let code_section_offset = algorithm_binary.code_section.start;

    // The symbols of this ELF decide which functions the algorithm has. An entry point that an
    // existing algorithm kept would point into unrelated code.
    algo.pc_init = None;
    algo.pc_uninit = None;
    algo.pc_program_page = None;
    algo.pc_erase_sector = None;
    algo.pc_erase_all = None;
    algo.pc_verify = None;
    algo.pc_blank_check = None;
    algo.pc_read = None;
    algo.vendor_functions.clear();
    algo.rtt_location = None;

    // Extract the function pointers,
    // and check if an RTT symbol is present.
    for sym in elf.syms.iter() {
        let name = &elf.strtab[sym.st_name];

        match name {
            "Init" => algo.pc_init = Some(sym.st_value - code_section_offset as u64),
            "UnInit" => algo.pc_uninit = Some(sym.st_value - code_section_offset as u64),
            "EraseChip" => algo.pc_erase_all = Some(sym.st_value - code_section_offset as u64),
            "EraseSector" => algo.pc_erase_sector = Some(sym.st_value - code_section_offset as u64),
            "ProgramPage" => algo.pc_program_page = Some(sym.st_value - code_section_offset as u64),
            "Verify" => algo.pc_verify = Some(sym.st_value - code_section_offset as u64),
            "BlankCheck" => algo.pc_blank_check = Some(sym.st_value - code_section_offset as u64),
            // probe-rs additions
            "ReadFlash" => algo.pc_read = Some(sym.st_value - code_section_offset as u64),
            "_SEGGER_RTT" => {
                algo.rtt_location = Some(sym.st_value);
                log::debug!("Found RTT control block at address {:#010x}", sym.st_value);
            }
            "PAGE_BUFFER" => {
                algo.data_load_address = Some(sym.st_value);
                log::debug!("Found PAGE_BUFFER at address {:#010x}", sym.st_value);
            }

            other if other.starts_with(VENDOR_FUNCTION_PREFIX) => {
                let key = other.trim_start_matches(VENDOR_FUNCTION_PREFIX).to_string();
                let offset = sym.st_value - code_section_offset as u64;
                log::debug!(
                    "Found vendor function '{other}' → key '{key}' at offset {offset:#010x}"
                );
                algo.vendor_functions.insert(key, offset);
            }

            _ => {}
        }
    }

    if fixed_load_address || algorithm_binary.code_section.load_address != 0 {
        log::debug!(
            "Flash algorithm will be loaded at fixed address {:#010x}",
            algorithm_binary.code_section.load_address
        );

        anyhow::ensure!(
            algorithm_binary.is_continuous_in_ram(),
            "If the flash algorithm is not position independent, all sections have to follow each other in RAM. \
            Please check your linkerscript."
        );

        algo.load_address = Some(algorithm_binary.code_section.load_address as u64);
        algo.data_section_offset = Some(
            (algorithm_binary.data_section.start - algorithm_binary.code_section.load_address)
                as u64,
        );
    } else {
        algo.data_section_offset = Some(algorithm_binary.data_section.start as u64);
    }

    algo.description.clone_from(&flash_device.name);
    algo.name = file_name
        .file_stem()
        .and_then(|f| f.to_str())
        .unwrap()
        .to_lowercase();
    algo.default = default;
    algo.flash_properties = FlashProperties::from(flash_device);
    algo.big_endian = !elf.little_endian;

    Ok(algo)
}

impl From<FlashDevice> for FlashProperties {
    fn from(device: FlashDevice) -> Self {
        let sectors = device
            .sectors
            .iter()
            .map(|si| SectorDescription {
                address: si.address.into(),
                size: si.size.into(),
            })
            .collect();

        FlashProperties {
            address_range: device.start_address as u64
                ..(device.start_address as u64 + device.device_size as u64),

            page_size: device.page_size,
            erased_byte_value: device.erased_default_value,

            program_page_timeout: device.program_page_timeout,
            erase_sector_timeout: device.erase_sector_timeout,

            sectors,
        }
    }
}

#[cfg(test)]
mod test {
    use std::io::Read;
    use std::path::Path;

    use probe_rs_target::RawFlashAlgorithm;

    use super::extract_flash_algo;
    use crate::algorithm_binary::dropped_sections;

    /// Reads `nrf52xxx.flm` from the Nordic pack in the test data. It has `Verify` and
    /// `BlankCheck`, but no `ReadFlash`, no vendor functions and no RTT control block.
    fn nrf52_flm() -> Vec<u8> {
        let pack = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/test_data/NordicSemiconductor.nRF_DeviceFamilyPack.8.32.1.pack");
        let mut archive = zip::ZipArchive::new(std::fs::File::open(pack).unwrap()).unwrap();
        let mut file = archive.by_name("Flash/nrf52xxx.flm").unwrap();
        let mut elf = Vec::new();
        file.read_to_end(&mut elf).unwrap();
        elf
    }

    #[test]
    fn an_update_takes_the_functions_from_the_elf_and_keeps_the_rest() {
        let elf = nrf52_flm();
        let path = Path::new("nrf52xxx.flm");
        let existing = RawFlashAlgorithm {
            pc_verify: Some(0x9990),
            pc_read: Some(0x9994),
            vendor_functions: [("Signatures_md5".to_string(), 0x9998)]
                .into_iter()
                .collect(),
            rtt_location: Some(0x2000_0000),
            data_load_address: Some(0x2000_4000),
            stack_size: Some(0x800),
            ..RawFlashAlgorithm::default()
        };

        let updated = extract_flash_algo(Some(existing), &elf, path, true, false).unwrap();
        let fresh = extract_flash_algo(None, &elf, path, true, false).unwrap();

        // The `.flm` is linked at 0, so it is position independent.
        assert_eq!(fresh.load_address, None);

        assert_eq!(updated.pc_init, fresh.pc_init);
        assert_eq!(updated.pc_uninit, fresh.pc_uninit);
        assert_eq!(updated.pc_program_page, fresh.pc_program_page);
        assert_eq!(updated.pc_erase_sector, fresh.pc_erase_sector);
        assert_eq!(updated.pc_erase_all, fresh.pc_erase_all);
        assert_eq!(updated.pc_verify, fresh.pc_verify);
        assert_eq!(updated.pc_blank_check, fresh.pc_blank_check);
        assert_eq!(updated.pc_read, None);
        assert!(updated.vendor_functions.is_empty());
        assert_eq!(updated.rtt_location, None);

        // The ELF has no `PAGE_BUFFER`, so a template's data address stays.
        assert_eq!(updated.data_load_address, Some(0x2000_4000));
        assert_eq!(updated.stack_size, Some(0x800));
    }

    #[test]
    fn sections_missing_from_the_blob_are_reported() {
        let mut data = nrf52_flm();
        let elf = goblin::elf::Elf::parse(&data).unwrap();
        assert!(dropped_sections(&elf).is_empty());

        // Turn the device description into a vendor specific code section.
        let shstrtab = &elf.section_headers[elf.header.e_shstrndx as usize];
        let range = shstrtab.file_range().unwrap();
        let name = data[range.clone()]
            .windows(7)
            .position(|name| name == b"DevDscr")
            .unwrap();
        data[range][name..][..7].copy_from_slice(b".hicode");

        let elf = goblin::elf::Elf::parse(&data).unwrap();
        assert_eq!(dropped_sections(&elf), [".hicode"]);
    }
}
