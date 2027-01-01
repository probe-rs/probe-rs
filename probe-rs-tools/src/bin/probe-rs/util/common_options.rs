use std::{
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};

use super::cargo::ArtifactError;
use crate::rpc::functions::probe::convert::to_wire_probe_entries;
use crate::util::cli::describe_entries;
use crate::util::devices::{Device, DeviceFinder, DeviceQuery, list_entries};
use crate::util::parse_u64;
use probe_rs::{
    Permissions, Session, Target,
    config::{Registry, RegistryError, TargetSelector},
    flashing::{FileDownloadError, FlashError},
    meta::ImageChipError,
    probe::{DebugProbeError, Probe, ProbeCreationError, WireProtocol, list::Accessibility},
};
use serde::{Deserialize, Serialize};

/// How long to wait before another attempt at a probe that another process
/// holds.
pub const OPEN_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Whether waiting for the probe can still turn this failure into a successful
/// open.
///
/// The wait covers a probe that another process holds, or that has not been
/// plugged in yet. Both clear on their own. A probe that answers the open and
/// then faults does not, so retrying it only hides the reason until the attach
/// timeout runs out.
pub fn probe_may_become_available(error: &OperationError) -> bool {
    let OperationError::FailedToOpenProbe(error) = error else {
        // The probe is absent, or the caller must choose between several.
        return matches!(
            error,
            OperationError::NoProbesFound | OperationError::DeviceNotConnected { .. }
        );
    };

    match error {
        DebugProbeError::ProbeCouldNotBeCreated(
            ProbeCreationError::NotFound | ProbeCreationError::CouldNotOpen,
        ) => true,
        DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::Usb(error))
        | DebugProbeError::Usb(error) => error.kind() == std::io::ErrorKind::ResourceBusy,
        _ => false,
    }
}

/// Whether the user has no access to the probe. After a probe enumerates, this is so until udev
/// applies its rules.
pub fn is_access_denied(error: &OperationError) -> bool {
    let OperationError::FailedToOpenProbe(error) = error else {
        return false;
    };
    match error {
        DebugProbeError::ProbeCouldNotBeCreated(ProbeCreationError::Usb(error))
        | DebugProbeError::Usb(error) => error.kind() == std::io::ErrorKind::PermissionDenied,
        _ => false,
    }
}

/// Common options when flashing a target device.
#[derive(Debug, clap::Parser)]
pub struct BinaryDownloadOptions {
    #[arg(long, help_heading = "DOWNLOAD CONFIGURATION")]
    pub disable_progressbars: bool,
    /// Use this flag to disable double-buffering when downloading flash data. If
    /// download fails during programming with timeout errors, try this option.
    #[arg(long, help_heading = "DOWNLOAD CONFIGURATION")]
    pub disable_double_buffering: bool,
    /// Enable this flag to restore all bytes erased in the sector erase but not overwritten by any page.
    #[arg(long, help_heading = "DOWNLOAD CONFIGURATION")]
    pub restore_unwritten: bool,
    /// Requests the flash builder to output the layout into the given file in SVG format.
    #[arg(
        value_name = "filename",
        long = "flash-layout",
        help_heading = "DOWNLOAD CONFIGURATION"
    )]
    pub flash_layout_output_path: Option<String>,
    /// Before flashing, compare each erase sector with the image, and skip the sectors that are up
    /// to date.
    #[arg(long, help_heading = "DOWNLOAD CONFIGURATION")]
    pub preverify: bool,
    /// After flashing, read back all the flashed data to verify it has been written correctly.
    #[arg(long, help_heading = "DOWNLOAD CONFIGURATION")]
    pub verify: bool,

    /// Whether to erase the entire chip before downloading
    #[arg(long, help_heading = "DOWNLOAD CONFIGURATION")]
    pub chip_erase: bool,

    /// Whether to read the RTT output from the flash loader, if available.
    #[arg(long, help_heading = "DOWNLOAD CONFIGURATION")]
    pub read_flasher_rtt: bool,
    /// The preferred flash algorithms for specific memory regions can be overridden.
    ///
    /// Multiple algorithms can be specified as a comma-separated list, e.g. --prefer-flash-algorithm=algo1,algo2
    #[arg(
        long,
        env = "PROBE_RS_PREFER_FLASH_ALGO",
        value_delimiter = ',',
        num_args = 1..,
        help_heading = "PROBE CONFIGURATION"
    )]
    pub prefer_flash_algorithm: Vec<String>,

    /// Chunk size, in bytes, for writing data directly to RAM.
    ///
    /// If unset, each RAM region is written in one go, so progress jumps straight to 100%.
    #[arg(long, help_heading = "DOWNLOAD CONFIGURATION")]
    pub ram_chunk_size: Option<u64>,
}

/// Supported bit-widths for read/write commands (not every device may support each width).
#[derive(Debug, Copy, Clone, Serialize, Deserialize, clap::ValueEnum)]
pub enum ReadWriteBitWidth {
    /// 8-bit width
    B8 = 8,
    /// 16-bit width
    B16 = 16,
    /// 32-bit width
    B32 = 32,
    /// 64-bit width
    B64 = 64,
}

/// Common options for read/write operations to a target device.
#[derive(Debug, clap::Parser)]
pub struct ReadWriteOptions {
    /// Width of the data to read/write.
    #[clap(value_enum, ignore_case = true)]
    pub width: ReadWriteBitWidth,
    /// The address to start from.
    /// Takes an integer as an argument, and can be specified in decimal (16), hexadecimal (0x10) or octal (0o20) format.
    #[clap(value_parser = parse_u64)]
    pub address: u64,
}

/// Common options and logic when interfacing with a [Probe].
#[derive(clap::Parser, Clone, Debug, Serialize, Deserialize)]
pub struct ProbeOptions {
    #[arg(long, env = "PROBE_RS_CHIP", help_heading = "PROBE CONFIGURATION")]
    pub chip: Option<String>,
    #[arg(
        value_name = "chip description file path",
        long,
        env = "PROBE_RS_CHIP_DESCRIPTION_PATH",
        help_heading = "PROBE CONFIGURATION"
    )]
    pub chip_description_path: Option<PathBuf>,

    /// Protocol used to connect to chip. Possible options: [swd, jtag, cjtag]
    #[arg(long, env = "PROBE_RS_PROTOCOL", help_heading = "PROBE CONFIGURATION")]
    pub protocol: Option<WireProtocol>,

    /// Whether to cycle usb power before run. The attach then waits for the probe for at least
    /// 10 seconds.
    #[arg(
        long,
        env = "PROBE_RS_CYCLE_POWER",
        help_heading = "PROBE CONFIGURATION"
    )]
    pub cycle_power: bool,

    /// Disable interactive probe selection
    #[arg(
        long,
        env = "PROBE_RS_NON_INTERACTIVE",
        help_heading = "PROBE CONFIGURATION"
    )]
    pub non_interactive: bool,

    /// Use this flag to select a device of the configuration file by its name, or a probe.
    ///
    /// A probe selector with a serial number selects the probe with default settings.
    /// A shorter selector, such as '--probe VID:PID', also selects the matching devices of the
    /// configuration file. For multi-channel FTDI probes (e.g. FT2232H),
    /// use '--probe VID:PID-INTERFACE' to select the channel (0=A, 1=B, 2=C, 3=D).
    /// Example: '--probe 0403:6010-1' selects Channel B.
    #[arg(long, env = "PROBE_RS_PROBE", help_heading = "PROBE CONFIGURATION")]
    pub probe: Option<String>,

    /// The protocol speed in kHz.
    #[arg(long, env = "PROBE_RS_SPEED", help_heading = "PROBE CONFIGURATION")]
    pub speed: Option<u32>,

    /// Use this flag to assert the nreset & ntrst pins during attaching the probe to
    /// the chip.
    #[arg(
        long,
        env = "PROBE_RS_CONNECT_UNDER_RESET",
        help_heading = "PROBE CONFIGURATION"
    )]
    pub connect_under_reset: bool,

    /// Use this flag to allow all memory, including security keys and 3rd party
    /// firmware, to be erased even when it has read-only protection.
    #[arg(
        long,
        env = "PROBE_RS_ALLOW_ERASE_ALL",
        help_heading = "PROBE CONFIGURATION"
    )]
    pub allow_erase_all: bool,

    /// How long to wait for a busy probe, in seconds.
    ///
    /// Another process, or another user of the same server, can hold the probe.
    /// With this option the attach waits for the probe instead of failing
    /// immediately.
    #[arg(
        long,
        value_name = "seconds",
        value_parser = crate::util::parse_duration_secs,
        env = "PROBE_RS_ATTACH_TIMEOUT",
        help_heading = "PROBE CONFIGURATION"
    )]
    #[serde(default)]
    pub attach_timeout: Option<Duration>,

    /// Open the serial port to the target. The commands that show target output set it.
    #[arg(skip)]
    #[serde(skip)]
    pub target_serial: bool,
}

impl ProbeOptions {
    pub fn load(self, registry: &mut Registry) -> Result<LoadedProbeOptions<'_>, OperationError> {
        LoadedProbeOptions::new(self, registry)
    }

    /// Convenience method that attaches to the specified probe, target,
    /// and target session.
    pub fn simple_attach<'r>(
        self,
        registry: &'r mut Registry,
        devices: &DeviceFinder,
    ) -> Result<(Session, LoadedProbeOptions<'r>), OperationError> {
        let mut common_options = self.load(registry)?;

        let target = common_options.get_target_selector()?;
        let probe = common_options.attach_probe(devices)?;
        let session = common_options.attach_session(probe, target)?;

        Ok((session, common_options))
    }
}

/// Common options and logic when interfacing with a [Probe] which already did all pre operation preparation.
pub struct LoadedProbeOptions<'r>(
    ProbeOptions,
    &'r mut Registry,
    /// The device that the user chose from several.
    Option<DeviceQuery>,
);

impl<'r> LoadedProbeOptions<'r> {
    /// Performs necessary init calls such as loading all chip descriptions
    /// and returns a newtype that ensures initialization.
    pub(crate) fn new(
        probe_options: ProbeOptions,
        registry: &'r mut Registry,
    ) -> Result<Self, OperationError> {
        let mut options = Self(probe_options, registry, None);
        // Load the target description, if given in the cli parameters.
        options.maybe_load_chip_desc()?;
        Ok(options)
    }

    /// Add targets contained in file given by --chip-description-path
    /// to probe-rs registry.
    ///
    /// Note: should be called before any functions in [ProbeOptions].
    fn maybe_load_chip_desc(&mut self) -> Result<(), OperationError> {
        if let Some(ref cdp) = self.0.chip_description_path {
            let yaml = std::fs::read_to_string(cdp).map_err(|error| {
                OperationError::ChipDescriptionNotFound {
                    source: error,
                    path: cdp.clone(),
                }
            })?;

            self.1.add_target_family_from_yaml(&yaml).map_err(|error| {
                OperationError::FailedChipDescriptionParsing {
                    source: error,
                    path: cdp.clone(),
                }
            })?;
        }

        Ok(())
    }

    /// The registry, with the chip description of the options loaded.
    pub(crate) fn registry(&self) -> &Registry {
        self.1
    }

    /// Resolves a resultant target selector from passed [ProbeOptions].
    pub fn get_target_selector(&self) -> Result<TargetSelector, OperationError> {
        let target = if let Some(chip_name) = &self.0.chip {
            let target = self.1.get_target_by_name(chip_name).map_err(|error| {
                OperationError::ChipNotFound {
                    source: error,
                    name: chip_name.clone(),
                }
            })?;

            TargetSelector::Specified(Box::new(target))
        } else {
            TargetSelector::Auto
        };

        Ok(target)
    }

    /// Finds the device of the options. If there are several, the user chooses once, unless started
    /// in non-interactive mode.
    fn find_device(
        &mut self,
        devices: &DeviceFinder,
        select: impl FnOnce(&[Device]) -> Result<Option<usize>, OperationError>,
    ) -> Result<Device, OperationError> {
        let query = self.2.clone().unwrap_or_else(|| DeviceQuery {
            name: self.0.probe.clone(),
            probe: None,
        });
        let mut found = devices.find(&query);
        if found.len() > 1 {
            let mut list = list_entries(found);
            if self.0.non_interactive {
                return Err(OperationError::MultipleProbesFound { list });
            }
            let index = select(&list)?;
            let index = index.ok_or(OperationError::NoProbesFound)?;
            let device = list.swap_remove(index);
            self.2 = Some(device.query());
            return Ok(device);
        }
        found.pop().ok_or_else(|| devices.not_found(&query))
    }

    /// Finds the device of the options and opens its probe, waiting for it while
    /// [`ProbeOptions::attach_timeout`] has not passed.
    ///
    /// Another process can hold the probe, in which case opening it fails, or
    /// the probe drops out of the probe list altogether.
    pub fn attach_probe(&mut self, devices: &DeviceFinder) -> Result<Probe, OperationError> {
        let wait_for_probe = self.0.attach_timeout.unwrap_or(Duration::ZERO);
        let start = Instant::now();

        loop {
            let opened = self
                .find_device(devices, select_interactively)
                .and_then(|device| self.open_device(devices, &device));

            let error = match opened {
                Ok(probe) => return Ok(probe),
                Err(error) => error,
            };

            let elapsed = start.elapsed();
            if elapsed >= wait_for_probe || !probe_may_become_available(&error) {
                if setup_hint_warranted(&error, devices) {
                    crate::util::setup_hints::print_setup_hints();
                }
                return Err(error);
            }

            std::thread::sleep(OPEN_RETRY_INTERVAL.min(wait_for_probe - elapsed));
        }
    }

    /// Opens the probe of `device` once and configures it.
    pub fn open_device(
        &self,
        devices: &DeviceFinder,
        device: &Device,
    ) -> Result<Probe, OperationError> {
        let mut probe = devices.open(device)?;

        if let Some(protocol) = self.0.protocol {
            // Select protocol and speed
            probe.select_protocol(protocol).map_err(|error| {
                OperationError::FailedToSelectProtocol {
                    source: error,
                    protocol,
                }
            })?;
        }

        if let Some(speed) = self.0.speed {
            let _actual_speed = probe.set_speed(speed).map_err(|error| {
                OperationError::FailedToSelectProtocolSpeed {
                    source: error,
                    speed,
                }
            })?;

            // Warn the user if they specified a speed the debug probe does not support
            // and a fitting speed was automatically selected.
            let protocol_speed = probe.speed_khz();
            if let Some(speed) = self.0.speed
                && protocol_speed < speed
            {
                tracing::warn!(
                    "Unable to use specified speed of {} kHz, actual speed used is {} kHz",
                    speed,
                    protocol_speed
                );
            }

            tracing::info!("Protocol speed {} kHz", protocol_speed);
        }

        Ok(probe)
    }

    /// Attaches to target device session. Attaches under reset if
    /// specified by [ProbeOptions::connect_under_reset].
    pub fn attach_session(
        &self,
        probe: Probe,
        target: TargetSelector,
    ) -> Result<Session, OperationError> {
        self.attach_session_with(probe, target, self.0.connect_under_reset)
    }

    /// Attaches to target device session. Attaches under reset if `under_reset` is set.
    pub fn attach_session_with(
        &self,
        probe: Probe,
        target: TargetSelector,
        under_reset: bool,
    ) -> Result<Session, OperationError> {
        let mut permissions = Permissions::new();
        if self.0.allow_erase_all {
            permissions = permissions.allow_erase_all();
        }

        let session = if under_reset {
            probe.attach_under_reset_with_registry(target, permissions, self.1)
        } else {
            probe.attach_with_registry(target, permissions, self.1)
        }
        .map_err(|error| OperationError::AttachingFailed {
            source: error,
            connect_under_reset: under_reset,
        })?;

        Ok(session)
    }

    pub(crate) fn chip(&self) -> Option<String> {
        self.0.chip.clone()
    }
}

impl AsRef<ProbeOptions> for LoadedProbeOptions<'_> {
    fn as_ref(&self) -> &ProbeOptions {
        &self.0
    }
}

#[derive(clap::Parser, Debug, Default)]
pub struct CargoOptions {
    #[arg(value_name = "binary", long, hide = true)]
    pub bin: Option<String>,
    #[arg(long, hide = true)]
    pub example: Option<String>,
    #[arg(short, long, hide = true)]
    pub package: Option<String>,
    #[arg(long, hide = true)]
    pub release: bool,
    #[arg(long, hide = true)]
    pub target: Option<String>,
    #[arg(value_name = "PATH", long, hide = true)]
    pub manifest_path: Option<PathBuf>,
    #[arg(long, hide = true)]
    pub no_default_features: bool,
    #[arg(long, hide = true)]
    pub all_features: bool,
    #[arg(long, hide = true)]
    pub features: Vec<String>,
    /// Escape hatch: all args passed after a sentinel `--` end up here,
    /// unprocessed. Used to pass arguments to cargo not declared in
    /// [CargoOptions].
    ///
    /// `last = true` keeps these values from being claimed by an earlier
    /// positional (notably cargo-embed's optional config profile), matching
    /// cargo-flash and the help text above.
    #[arg(hide = true, last = true)]
    pub trailing_opts: Vec<String>,
}

impl CargoOptions {
    /// Generates a suitable help string to append to your program's
    /// --help. Example usage:
    /// ```no_run
    /// use crate::util::common_options::{FlashOptions, CargoOptions};
    /// use crate::util::clap::{Parser, CommandFactory, FromArgMatches};
    ///
    /// let help_message = CargoOptions::help_message("cargo flash");
    ///
    /// let matches = FlashOptions::command()
    ///     .bin_name("cargo flash")
    ///     .after_help(&help_message)
    ///     .get_matches_from(std::env::args());
    /// let opts = FlashOptions::from_arg_matches(&matches);
    /// ```
    pub fn help_message(bin: &str) -> String {
        format!(
            r#"
CARGO BUILD OPTIONS:

    The following options are forwarded to 'cargo build':

        --bin
        --example
    -p, --package
        --release
        --target
        --manifest-path
        --no-default-features
        --all-features
        --features

    Additionally, all options passed after a sentinel '--'
    are also forwarded.

    For example, if you run the command '{bin} --release -- \
    --some-cargo-flag', this means that 'cargo build \
    --release --some-cargo-flag' will be called.
"#
        )
    }

    /// Generates list of arguments to cargo from a `CargoOptions`. For
    /// example, if [CargoOptions::release] is set, resultant list will
    /// contain a `"--release"`.
    pub fn to_cargo_options(&self) -> Vec<String> {
        // Handle known options
        let mut args: Vec<String> = vec![];
        macro_rules! maybe_push_str_opt {
            ($field:expr, $name:expr) => {{
                if let Some(value) = $field {
                    args.push(format!("--{}", stringify!($name)));
                    args.push(value.clone());
                }
            }};
        }

        maybe_push_str_opt!(&self.bin, bin);
        maybe_push_str_opt!(&self.example, example);
        maybe_push_str_opt!(&self.package, package);
        if self.release {
            args.push("--release".to_string());
        }
        maybe_push_str_opt!(&self.target, target);
        if let Some(path) = &self.manifest_path {
            args.push("--manifest-path".to_string());
            args.push(path.display().to_string());
        }
        if self.no_default_features {
            args.push("--no-default-features".to_string());
        }
        if self.all_features {
            args.push("--all-features".to_string());
        }
        if !self.features.is_empty() {
            args.push("--features".to_string());
            args.push(self.features.join(","));
        }

        // handle unknown options (passed after sentinel '--')
        args.append(&mut self.trailing_opts.clone());

        args
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OperationError {
    #[error("No connected probes were found.")]
    NoProbesFound,

    #[error("Failed to open the ELF file '{path}'.")]
    FailedToOpenElf {
        #[source]
        source: std::io::Error,
        path: PathBuf,
    },

    #[error(transparent)]
    ImageChip(#[from] ImageChipError),

    #[error("Failed to load the ELF data.")]
    FailedToLoadElfData(#[source] FileDownloadError),

    #[error("Failed to open the debug probe.")]
    FailedToOpenProbe(#[from] DebugProbeError),

    #[error("{} probes were found: {}", .list.len(), print_device_list(.list))]
    MultipleProbesFound { list: Vec<Device> },

    #[error("The device '{name}' is not connected.")]
    DeviceNotConnected { name: String },

    #[error("No device has the name '{name}', and it is not a probe selector.")]
    UnknownDevice { name: String },

    #[error("The flashing procedure failed for '{path}'.")]
    FlashingFailed {
        source: Box<FlashError>,
        target: Box<Target>, // Box to reduce enum size
        target_spec: Option<String>,
        path: PathBuf,
    },

    #[error("Failed to open the chip description '{path}'.")]
    ChipDescriptionNotFound {
        source: std::io::Error,
        path: PathBuf,
    },

    #[error("Failed to parse the chip description '{path}'.")]
    FailedChipDescriptionParsing {
        source: RegistryError,
        path: PathBuf,
    },

    #[error("Failed to change the working directory to '{path}'.")]
    FailedToChangeWorkingDirectory {
        source: std::io::Error,
        path: PathBuf,
    },

    #[error("Failed to build the cargo project at '{path}'.")]
    FailedToBuildExternalCargoProject {
        source: ArtifactError,
        path: PathBuf,
    },

    #[error("Failed to build the cargo project.")]
    FailedToBuildCargoProject(#[source] ArtifactError),

    #[error("The chip '{name}' was not found in the database.")]
    ChipNotFound { source: RegistryError, name: String },

    #[error("The protocol '{protocol}' could not be selected.")]
    FailedToSelectProtocol {
        source: DebugProbeError,
        protocol: WireProtocol,
    },

    #[error("The protocol speed could not be set to '{speed}' kHz.")]
    FailedToSelectProtocolSpeed { source: DebugProbeError, speed: u32 },

    #[error("Connecting to the chip was unsuccessful.")]
    AttachingFailed {
        source: probe_rs::Error,
        connect_under_reset: bool,
    },

    #[error("Failed to get a handle to the first core.")]
    AttachingToCoreFailed(#[source] probe_rs::Error),

    #[error("Failed to write to file")]
    IOError(#[source] std::io::Error),

    #[error("Failed to parse CLI arguments.")]
    CliArgument(#[from] clap::Error),
    #[error("Failed to parse interactive probe index selection")]
    ParseProbeIndex(#[source] std::num::ParseIntError),

    #[error(transparent)]
    Anyhow(#[from] anyhow::Error),
}

/// Whether to nudge the user about probe setup after a failed attach.
///
/// We key this off the accessibility signal from listing, not the open error: a
/// permission problem can surface as several different error variants (or get
/// swallowed into "no probe found"), while a busy device (EBUSY) is fully
/// accessible and shouldn't trigger it. So we show the hint when no probe was
/// found at all, or when the lister reports a probe the current user can't access.
fn setup_hint_warranted(error: &OperationError, devices: &DeviceFinder) -> bool {
    matches!(error, OperationError::NoProbesFound)
        || devices
            .list()
            .iter()
            .flat_map(Device::entries)
            .any(|probe| probe.accessibility != Accessibility::Accessible)
}

/// Lets the user choose one of `list` on the terminal. Returns `None` for an index that is not in
/// the list.
fn select_interactively(list: &[Device]) -> Result<Option<usize>, OperationError> {
    eprintln!("Available Probes:{}", print_device_list(list));
    eprint!("Selection: ");
    std::io::stderr().flush().unwrap();

    let mut input = String::new();
    std::io::stdin()
        .read_line(&mut input)
        .expect("Expect input for probe selection");

    let index = input
        .trim()
        .parse::<usize>()
        .map_err(OperationError::ParseProbeIndex)?;
    Ok((index < list.len()).then_some(index))
}

/// Formats each way to open the devices of `list` on its own line.
fn print_device_list(list: &[Device]) -> String {
    let mut output = String::new();

    let entries = to_wire_probe_entries(list);
    for (i, entry) in describe_entries(&entries).iter().enumerate() {
        output.push_str(&format!("\n    [{i}]: {entry}"));
    }

    output
}

impl From<std::io::Error> for OperationError {
    fn from(e: std::io::Error) -> Self {
        OperationError::IOError(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::functions::ProbeAccess;
    use crate::util::busy_lister::BusyLister;
    use crate::util::devices::tests::{finder, probe, with_interface};
    use probe_rs::integration::FakeProbe;
    use std::sync::Arc;

    fn busy_lister(free_after: usize) -> (Arc<BusyLister>, DeviceFinder) {
        make_lister(free_after, false)
    }

    fn faulty_lister() -> (Arc<BusyLister>, DeviceFinder) {
        make_lister(usize::MAX, true)
    }

    fn make_lister(free_after: usize, faulty: bool) -> (Arc<BusyLister>, DeviceFinder) {
        let lister = BusyLister::new(free_after, FakeProbe::with_mocked_core());
        let lister = Arc::new(if faulty { lister.faulty() } else { lister });

        let handle = DeviceFinder::new(lister.clone(), Arc::default(), ProbeAccess::All);
        (lister, handle)
    }

    fn probe_options(attach_timeout: Option<Duration>) -> ProbeOptions {
        ProbeOptions {
            chip: None,
            chip_description_path: None,
            protocol: None,
            cycle_power: false,
            non_interactive: true,
            probe: None,
            speed: None,
            connect_under_reset: false,
            allow_erase_all: false,
            attach_timeout,
            target_serial: false,
        }
    }

    /// `--attach-timeout` must also work for the commands that attach directly
    /// instead of over RPC, such as `gdb` and `itm`.
    #[test]
    fn busy_probe_is_retried_until_the_attach_timeout() {
        let (lister, handle) = busy_lister(2);
        let mut registry = Registry::from_builtin_families();
        let mut options = probe_options(Some(Duration::from_secs(30)))
            .load(&mut registry)
            .unwrap();

        assert!(options.attach_probe(&handle).is_ok());
        assert_eq!(lister.attempts(), 3);
    }

    /// The wait cannot repair a probe that faults, so the attach timeout must
    /// not delay the report.
    #[test]
    fn faulting_probe_is_reported_without_waiting_out_the_attach_timeout() {
        let (lister, handle) = faulty_lister();
        let mut registry = Registry::from_builtin_families();
        let mut options = probe_options(Some(Duration::from_secs(600)))
            .load(&mut registry)
            .unwrap();

        assert!(options.attach_probe(&handle).is_err());
        assert_eq!(lister.attempts(), 1);
    }

    #[test]
    fn unknown_name_is_reported_without_waiting_out_the_attach_timeout() {
        let (_, handle) = busy_lister(0);
        let mut registry = Registry::from_builtin_families();
        let mut options = probe_options(Some(Duration::from_secs(600)));
        options.probe = Some("typo".to_owned());
        let mut options = options.load(&mut registry).unwrap();

        let error = options.attach_probe(&handle).err();
        assert!(matches!(error, Some(OperationError::UnknownDevice { .. })));
    }

    #[test]
    fn busy_probe_is_tried_once_without_an_attach_timeout() {
        let (lister, handle) = busy_lister(usize::MAX);
        let mut registry = Registry::from_builtin_families();
        let mut options = probe_options(None).load(&mut registry).unwrap();

        assert!(options.attach_probe(&handle).is_err());
        assert_eq!(lister.attempts(), 1);
    }

    #[test]
    fn the_user_can_choose_the_device_and_its_driver() {
        // Two drivers list the first probe, each with its own interface.
        let [xds, dap] = [2, 5].map(|interface| with_interface(probe(1, "A", 1), interface));
        let probes = vec![xds, dap, probe(2, "B", 2)];
        let devices = finder(probes.clone(), "board.probe = \"0012:0001\"");
        let choices = [
            (Some("board"), &probes[0]),
            (Some("board"), &probes[1]),
            (None, &probes[2]),
        ];
        let as_choice = |device: &Device| (device.name.clone(), device.probe().clone());
        let choices = choices.map(|(name, probe)| (name.map(str::to_owned), probe.clone()));
        let mut registry = Registry::new();

        for (index, choice) in choices.iter().enumerate() {
            let mut options = probe_options(None);
            options.non_interactive = false;
            let mut options = options.load(&mut registry).unwrap();

            let select = |list: &[Device]| {
                assert!(list.iter().map(as_choice).eq(choices.clone()));
                Ok(Some(index))
            };
            let device = options.find_device(&devices, select).unwrap();
            assert_eq!(&as_choice(&device), choice);

            let device = options.find_device(&devices, |_| panic!("asked twice"));
            assert_eq!(&as_choice(&device.unwrap()), choice);
        }
    }

    #[test]
    fn to_cargo_options() {
        assert_eq!(
            CargoOptions {
                bin: Some("foobar".into()),
                example: Some("foobar".into()),
                package: Some("foobar".into()),
                release: true,
                target: Some("foobar".into()),
                manifest_path: Some("/tmp/Cargo.toml".into()),
                no_default_features: true,
                all_features: true,
                features: vec!["feat1".into(), "feat2".into()],
                trailing_opts: vec!["--some-cargo-option".into()],
            }
            .to_cargo_options(),
            [
                "--bin",
                "foobar",
                "--example",
                "foobar",
                "--package",
                "foobar",
                "--release",
                "--target",
                "foobar",
                "--manifest-path",
                "/tmp/Cargo.toml",
                "--no-default-features",
                "--all-features",
                "--features",
                "feat1,feat2",
                "--some-cargo-option",
            ]
        );
    }
}
