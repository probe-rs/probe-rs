use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use probe_rs::Session;
use probe_rs::architecture::arm::{
    SwoConfig,
    component::{Dwt, TraceSink, enable_tracing, find_component},
    dp::DpAddress,
    memory::PeripheralType,
};

use addr2line::Loader;
use anyhow::anyhow;
use itm::TracePacket;
use object::Endianness;
use object::elf::{EM_ARM, FileHeader32};
use object::read::elf::FileHeader;

#[derive(clap::Args, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlatProfileArgs {
    #[clap(subcommand)]
    pub(crate) method: FlatProfileMethod,
    /// Print file and line info for each entry
    #[clap(long)]
    pub(crate) line_info: bool,
    /// Which core to profile
    #[clap(long, default_value_t = 0)]
    pub(crate) core: usize,
    /// Limit the number of entries to output
    #[clap(long, default_value_t = 25)]
    pub(crate) limit: usize,
}

#[derive(clap::Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum FlatProfileMethod {
    /// Naive, Halt -> Read PC -> Resume profiler
    #[clap(name = "naive")]
    Naive,
    /// Use the Itm port to profile the chip (ARM only)
    #[clap(name = "itm")]
    Itm {
        /// The speed of the clock feeding the TPIU/SWO module in Hz.
        clk: u32,
        /// The desired baud rate of the SWO output.
        baud: u32,
    },
    /// Use the DWT_PCSR to profile the chip (ARM only)
    #[clap(name = "pcsr")]
    Pcsr,
}

impl std::fmt::Display for FlatProfileMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        let s = format!("{self:?}");
        write!(f, "{}", s.to_lowercase())
    }
}

pub(super) fn flat_profile(
    method: &FlatProfileMethod,
    session: &mut Session,
    line_info: bool,
    duration: u64,
    core: usize,
    file_location: &Path,
    limit: usize,
) -> anyhow::Result<()> {
    // The error returned from try_from cannot be converted directly to anyhow::Error unfortunately,
    // due to a limitation in addr2line.
    let symbols = Symbols::try_from(file_location).map_err(|e| {
        anyhow!(
            "Failed to read symbol data from {}: {}",
            file_location.display(),
            e
        )
    })?;

    let start = Instant::now();
    let mut reads = 0;
    let mut samples: HashMap<u32, u64> = HashMap::with_capacity(256 * (duration as usize));
    let duration = Duration::from_secs(duration);

    match method {
        FlatProfileMethod::Naive => {
            let mut core = session.core(core)?;
            let pc_reg = core.program_counter();

            loop {
                core.halt(Duration::from_millis(10))?;
                let pc: u32 = core.read_core_reg(pc_reg)?;
                *samples.entry(pc).or_insert(1) += 1;
                reads += 1;
                core.run()?;
                if start.elapsed() > duration {
                    break;
                }
            }
        }
        FlatProfileMethod::Pcsr => {
            enable_tracing(&mut session.core(core)?)?;

            let components = session.get_arm_components(DpAddress::Default)?;
            let component = find_component(&components, PeripheralType::Dwt)?;
            let interface = session.get_arm_interface()?;

            let mut dwt = Dwt::new(interface, component);
            dwt.enable()?;

            while start.elapsed() <= duration {
                let pc = dwt.read_pcsr()?;
                *samples.entry(pc).or_insert(1) += 1;
                reads += 1;
            }
        }
        FlatProfileMethod::Itm { clk, baud } => {
            let sink = TraceSink::Swo(SwoConfig::new(*clk).set_baud(*baud));
            session.setup_tracing(core, sink)?;

            let components = session.get_arm_components(DpAddress::Default)?;
            let component = find_component(&components, PeripheralType::Dwt)?;
            let interface = session.get_arm_interface()?;
            let mut dwt = Dwt::new(interface, component);
            dwt.enable_pc_sampling()?;

            let decoder = itm::Decoder::new(
                session.swo_reader()?,
                itm::DecoderOptions { ignore_eof: true },
            );

            let iter = decoder.singles();

            for packet in iter {
                if let TracePacket::PCSample { pc: Some(pc) } = packet? {
                    *samples.entry(pc).or_insert(1) += 1;
                    reads += 1;
                }
                if start.elapsed() > duration {
                    break;
                }
            }
        }
    }

    let mut v = Vec::from_iter(samples);
    // sort by frequency
    v.sort_by_key(|&(_, b)| std::cmp::Reverse(b));

    println!("Samples {reads}");

    for (address, count) in v.into_iter().take(limit) {
        let name = symbols
            .get_name(address as u64)
            .unwrap_or(format!("UNKNOWN - {address:08X}"));
        if line_info {
            let (file, num) = symbols
                .get_location(address as u64)
                .unwrap_or(("UNKNOWN", 0));
            println!("{file}:{num}");
        }
        println!(
            "{:>50} - {:.01}%",
            name,
            (count as f64 / reads as f64) * 100.0
        );
    }

    Ok(())
}

/// Returns whether the file at `path` is a 32-bit ARM ELF file. Reads only the ELF header.
fn is_arm_elf(path: &Path) -> std::io::Result<bool> {
    let mut header = [0; size_of::<FileHeader32<Endianness>>()];
    match File::open(path)?.read_exact(&mut header) {
        Ok(()) => {}
        // Too short for an ELF32 header, so not a 32-bit ELF file.
        Err(e) if e.kind() == ErrorKind::UnexpectedEof => return Ok(false),
        Err(e) => return Err(e),
    }
    let Ok(header) = FileHeader32::<Endianness>::parse(&header[..]) else {
        return Ok(false);
    };
    Ok(header
        .endian()
        .is_ok_and(|endian| header.e_machine(endian) == EM_ARM))
}

// Wrapper around addr2line that allows the caller to look up function names
pub(crate) struct Symbols {
    loader: Loader,
    /// True for an ARM ELF file, where the symbol value of a Thumb function has bit 0 set.
    thumb_symbols: bool,
}

impl Symbols {
    pub fn try_from(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let loader = Loader::new(path)?;
        let thumb_symbols = is_arm_elf(path)?;
        Ok(Self {
            loader,
            thumb_symbols,
        })
    }

    /// Returns the name of the function at the given address, if one can be found.
    pub fn get_name(&self, addr: u64) -> Option<String> {
        // The basic steps here are:
        //   1. find which frame `addr` is in
        //   2. look up and demangle the function name
        //   3. if no function name is found, try to look it up in the object file
        //      directly
        //   4. return a demangled function name, if one was found
        let mut frames = self.loader.find_frames(addr).ok()?;

        frames
            .next()
            .ok()
            .flatten()
            .and_then(|frame| {
                frame
                    .function
                    .and_then(|name| name.demangle().map(|s| s.into_owned()).ok())
            })
            .or_else(|| self.find_symbol(addr))
    }

    /// Returns the name of the symbol that covers the given address.
    fn find_symbol(&self, addr: u64) -> Option<String> {
        // A Thumb function covers `value..value + size`, with bit 0 set in `value`. Setting bit 0
        // of `addr` keeps it in the same instruction, also for an ARM-state function.
        let addr = if self.thumb_symbols { addr | 1 } else { addr };
        self.loader.find_symbol(addr).map(|sym| sym.to_string())
    }

    /// Returns the file name and line number of the function at the given address, if one can be.
    pub fn get_location(&self, addr: u64) -> Option<(&str, u32)> {
        // Find the location which `addr` is in. If we can determine a file name and
        // line number for this function we will return them both in a tuple.
        self.loader.find_location(addr).ok()?.and_then(|location| {
            let file = location.file?;
            let line = location.line?;

            Some((file, line))
        })
    }
}

#[cfg(test)]
mod test {
    use std::path::{Path, PathBuf};

    use super::{Symbols, is_arm_elf};

    fn test_elf(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../probe-rs-debug/tests/debug-unwind-tests")
            .join(name)
    }

    #[test]
    fn is_arm_elf_reads_the_machine_from_the_header() {
        assert!(is_arm_elf(&test_elf("rp2040_nightly-2024-04-23/firmware.elf")).unwrap());
        // A 32-bit RISC-V ELF file.
        assert!(!is_arm_elf(&test_elf("esp32c3_1.98.0/firmware.elf")).unwrap());
        // Not an ELF file.
        let cargo_toml = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        assert!(!is_arm_elf(&cargo_toml).unwrap());
    }

    #[test]
    fn find_symbol_returns_the_thumb_function_that_starts_at_the_address() {
        let symbols =
            Symbols::try_from(&test_elf("rp2040_nightly-2024-04-23/firmware.elf")).unwrap();

        // `SysTick` starts where `semihosting_exit_extended` ends.
        assert_eq!(
            symbols.find_symbol(0x1000_2e96).as_deref(),
            Some("semihosting_exit_extended")
        );
        assert_eq!(symbols.find_symbol(0x1000_2e98).as_deref(), Some("SysTick"));
    }
}
