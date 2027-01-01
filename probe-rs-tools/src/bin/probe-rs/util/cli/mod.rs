//! CLI-specific building blocks.

use std::sync::Arc;
use std::time::Duration;
use std::{future::Future, path::Path, time::Instant};

use anyhow::Context;
use probe_rs::rtt::find_rtt_control_block_in_raw_file;
use ratatui::crossterm::style::Stylize;

use crate::rpc::Key;
use crate::rpc::RttClient;
use crate::rpc::functions::probe::convert::{to_wire_device_query, to_wire_protocol};
use crate::util::{
    common_options::{BinaryDownloadOptions, ProbeOptions},
    flash::CliProgressBars,
    logging,
    stream_decoder::DefmtState,
    style::{
        StackTraceAddress, StackTraceFunction, StackTraceInlineMarker, StackTraceSourceLocation,
        probe_rs_color_enabled,
    },
};
use probe_rs_rpc::CancelTopic;
use probe_rs_rpc::flash::{BootInfo, DownloadOptions, FlashLayout, ProgressEvent};
use probe_rs_rpc::format::FormatOptions;
use probe_rs_rpc::probe::{
    AttachRequest, AttachResult, DebugProbeEntry, DeviceQuery, ProbeList, ProbeTransport,
    SelectProbeResult,
};
use probe_rs_rpc::rtt_client::ScanRegion;
use probe_rs_rpc::stack_trace::StackTrace;
use probe_rs_rpc::stack_trace::StackTraceFrame;
use probe_rs_rpc_client::{
    ClientError, HostFiles, RpcClient, SemihostingOptions, SessionInterface,
};
use probe_rs_zephyr::log::Database as ZephyrLogDatabase;

pub(crate) mod format;
mod monitor;
mod output;
mod test;

pub use monitor::{FirmwareExited, monitor};
pub use output::{DecoderSettings, TargetOutput, rtt_client};
pub use test::test;

/// Attaches to the target. With `image`, the server picks the target chip from the image when it
/// detects none, and fails if the image is built for a different chip.
pub async fn attach_probe(
    client: &RpcClient,
    probe_options: ProbeOptions,
    image: Option<&Path>,
    resume_target: bool,
) -> anyhow::Result<SessionInterface> {
    let mut request = attach_request(client, probe_options, resume_target).await?;
    if let Some(image) = image {
        request.image = Some(client.upload_file(image).await?);
    }
    let result = with_slow_attach_feedback(client.attach_probe(request)).await?;
    let session = attach_outcome(client, result).await?;

    Ok(SessionInterface::new(client.clone(), session))
}

/// Returns the success value of `result`, or the failure as an error.
pub async fn attach_outcome<T>(client: &RpcClient, result: AttachResult<T>) -> anyhow::Result<T> {
    match result {
        AttachResult::Success(value) => Ok(value),
        AttachResult::ProbeNotFound => {
            print_setup_hints_if_relevant(client).await;
            Err(ProbeNotFound.into())
        }
        AttachResult::FailedToOpenProbe(error) => {
            print_setup_hints_if_relevant(client).await;
            Err(FailedToOpenProbe(error).into())
        }
        // A busy probe is accessible, so no setup hint here.
        AttachResult::ProbeInUse => Err(ProbeInUse.into()),
        AttachResult::TargetAttachFailed {
            message,
            connect_under_reset,
        } => Err(TargetAttachFailed {
            message,
            connect_under_reset,
        }
        .into()),
    }
}

/// Sends the chip description of `probe_options` to the server and selects the probe.
pub async fn attach_request(
    client: &RpcClient,
    mut probe_options: ProbeOptions,
    resume_target: bool,
) -> anyhow::Result<AttachRequest> {
    // Load the chip description if provided.
    if let Some(chip_description) = probe_options.chip_description_path.take() {
        let file = tokio::fs::read_to_string(&chip_description)
            .await
            .with_context(|| {
                format!(
                    "Failed to read chip description from {}",
                    chip_description.display()
                )
            })?;

        client.load_chip_family(file).await?;
    }

    let waits_for_probe = probe_options.attach_timeout.is_some_and(|t| !t.is_zero());
    let probe = match select_probe(
        client,
        to_wire_device_query(probe_options.probe.into()),
        probe_options.non_interactive,
        waits_for_probe,
    )
    .await
    {
        Ok(probe) => probe,
        Err(error) => {
            print_setup_hints_if_relevant(client).await;
            return Err(error);
        }
    };

    Ok(AttachRequest {
        chip: probe_options.chip,
        image: None,
        protocol: probe_options.protocol.map(to_wire_protocol),
        probe,
        speed: probe_options.speed,
        connect_under_reset: probe_options.connect_under_reset,
        allow_erase_all: probe_options.allow_erase_all,
        resume_target,
        wait_for_probe: probe_options.attach_timeout,
        cycle_power: probe_options.cycle_power,
        target_serial: probe_options.target_serial,
    })
}

/// How long an attach may run before the user gets a progress indicator.
const ATTACH_FEEDBACK_DELAY: Duration = Duration::from_millis(1500);

/// Displays a spinner while `attach` runs, but only if `attach` is slow.
///
/// An attach that waits for a busy probe can take as long as the configured
/// attach timeout, so without this the CLI looks frozen.
pub async fn with_slow_attach_feedback<F: Future>(attach: F) -> F::Output {
    let mut attach = std::pin::pin!(attach);

    tokio::select! {
        result = &mut attach => return result,
        _ = tokio::time::sleep(ATTACH_FEEDBACK_DELAY) => {}
    }

    let multi_progress = indicatif::MultiProgress::new();
    logging::set_progress_bar(multi_progress.clone());

    let spinner = multi_progress.add(indicatif::ProgressBar::new_spinner());
    spinner.set_style(
        indicatif::ProgressStyle::with_template("{msg:.green.bold} {spinner} {elapsed}")
            .expect("Error in progress bar creation. This is a bug, please report it.")
            .tick_chars("⠁⠁⠉⠙⠚⠒⠂⠂⠒⠲⠴⠤⠄⠄⠤⠠⠠⠤⠦⠖⠒⠐⠐⠒⠓⠋⠉⠈⠈✔"),
    );
    spinner.set_message(format!("{:>13}", "Attaching"));
    spinner.enable_steady_tick(Duration::from_millis(100));

    let result = attach.await;

    spinner.finish_and_clear();
    logging::clear_progress_bar();

    result
}

/// Nudge the user about probe setup after a failed attach over the RPC client.
///
/// Mirrors the direct-attach path: we key off the accessibility reported by
/// listing, not the specific error, so a probe that is present but blocked (or a
/// missing probe) prints the hint, while a busy-but-accessible probe does not.
async fn print_setup_hints_if_relevant(client: &RpcClient) {
    let relevant = match client.list_probes().await {
        Ok(ProbeList { probes, .. }) => {
            probes.is_empty() || probes.iter().any(|probe| probe.inaccessible)
        }
        // If we can't even list, something setup-related is plausible.
        Err(_) => true,
    };
    if relevant {
        crate::util::setup_hints::print_setup_hints();
    }
}

/// Returns the query of one device: `query`, or the choice of the user if `query` selects several.
/// If `may_be_missing`, `query` can also select none: then the request that uses it waits or fails.
pub async fn select_probe(
    client: &RpcClient,
    query: DeviceQuery,
    non_interactive: bool,
    may_be_missing: bool,
) -> anyhow::Result<DeviceQuery> {
    use anyhow::Context as _;
    use std::io::Write as _;

    let selected = match client.select_probe(query.clone()).await {
        Err(ClientError::Remote(_)) if may_be_missing => return Ok(query),
        selected => selected?,
    };
    match selected {
        SelectProbeResult::Success(_) => Ok(query),
        SelectProbeResult::MultipleProbes(list) => {
            if non_interactive {
                return Err(MultipleProbesFound {
                    list: describe_entries(&list),
                }
                .into());
            }

            eprintln!("Available Probes:");
            for (i, probe_info) in describe_entries(&list).iter().enumerate() {
                eprintln!("{i}: {probe_info}");
            }

            eprint!("Selection: ");
            std::io::stderr().flush().unwrap();

            let mut input = String::new();
            let read = std::io::stdin()
                .read_line(&mut input)
                .context("Failed to read the probe selection")?;

            // End of input: nobody can answer, so fail as `--non-interactive` does.
            if read == 0 {
                eprintln!();
                return Err(MultipleProbesFound {
                    list: describe_entries(&list),
                }
                .into());
            }

            let probe_idx = input
                .trim()
                .parse::<usize>()
                .context("Failed to parse probe index")?;

            let probe = list
                .get(probe_idx)
                .ok_or_else(|| anyhow::anyhow!("Probe not found"))?;

            Ok(probe.query())
        }
    }
}

/// Describes `entries` for a list. Names are shown if there are any, and USB ports only for probes
/// that look the same without them.
pub fn describe_entries(entries: &[DebugProbeEntry]) -> Vec<String> {
    let has_names = entries.iter().any(|entry| entry.name.is_some());
    let name = |entry: &DebugProbeEntry| entry.name.clone().unwrap_or("(unknown)".to_owned());
    let width = entries.iter().map(|entry| name(entry).len()).max();
    let width = width.unwrap_or_default();

    entries
        .iter()
        .map(|entry| {
            let mut line = entry.to_string();
            let looks_same = |other: &&DebugProbeEntry| {
                other.transport != entry.transport && other.to_string() == line
            };
            if entries.iter().find(looks_same).is_some()
                && let ProbeTransport::Usb(usb) = &entry.transport
                && let Some(location) = &usb.usb_location
            {
                line += &format!(" on USB port {location}");
            }
            if has_names {
                line = format!("{:width$}  {line}", name(entry));
            }
            line
        })
        .collect()
}

/// More than one probe matched, and interactive selection was disabled.
#[derive(Debug)]
pub struct MultipleProbesFound {
    pub list: Vec<String>,
}

impl std::fmt::Display for MultipleProbesFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "The following devices were found:")?;
        for (num, probe) in self.list.iter().enumerate() {
            writeln!(f, "[{num}]: {probe}")?;
        }
        write!(
            f,
            "\nUse '--probe NAME', '--probe VID:PID' or '--probe VID:PID:Serial' to select one."
        )
    }
}

impl std::error::Error for MultipleProbesFound {}

/// No probe matched the selector / listing.
#[derive(Debug, thiserror::Error)]
#[error("Probe not found. It may be in use by another program.")]
pub struct ProbeNotFound;

/// The selected probe is held by another session.
#[derive(Debug, thiserror::Error)]
#[error("Probe is already in use")]
pub struct ProbeInUse;

/// Opening the probe failed before a chip attach was attempted.
#[derive(Debug, thiserror::Error)]
#[error("Failed to open probe: {0}")]
pub struct FailedToOpenProbe(pub String);

/// The probe opened, but connecting to the chip failed.
#[derive(Debug, thiserror::Error)]
#[error("Connecting to the chip was unsuccessful: {message}")]
pub struct TargetAttachFailed {
    pub message: String,
    pub connect_under_reset: bool,
}

pub(crate) fn parse_semihosting_options(arg: &[String]) -> anyhow::Result<Option<HostFiles>> {
    let mut options = SemihostingOptions::new();
    for component in arg {
        let parts: Vec<&str> = component.splitn(2, "=").collect();
        match parts[..] {
            // Tolerating empty entries in particular makes a trailing comma tolerated.
            [] => continue,
            [single] => {
                if single.ends_with('/') {
                    options.add_file_prefix(single.into(), single.into())?;
                } else {
                    options.add_file(single.into(), single.into())?;
                }
            }
            [first, second] => {
                if first.starts_with('^') && first.ends_with('$') {
                    options.add_file_regex(first.into(), second.into())?;
                } else if first.ends_with('/') {
                    options.add_file_prefix(first.into(), second.into())?;
                } else {
                    options.add_file(first.into(), second.into())?;
                }
            }
            _ => unreachable!("splitn produces at most 2 items."),
        }
    }
    if options.mappings().is_empty() {
        return Ok(None);
    }
    // Report a bad mapping at the start, and not when the target uses it.
    let host_files = HostFiles::new(&options)?;
    host_files.check_roots()?;
    Ok(Some(host_files))
}

#[derive(Default)]
pub struct FileMetadata {
    pub defmt_data: Option<DefmtState>,
    pub zephyr_log_dictionary: Option<Arc<ZephyrLogDatabase>>,
    pub scan_regions: Option<ScanRegion>,
}

pub async fn parse_metadata(path: &Path) -> anyhow::Result<FileMetadata> {
    let elf = tokio::fs::read(path)
        .await
        .with_context(|| format!("Failed to read firmware from {}", path.display()))?;

    let mut scan_regions = None;
    let mut load_defmt_data = false;

    if let Ok(rtt_block) = find_rtt_control_block_in_raw_file(&elf) {
        match rtt_block {
            Some(addr) => {
                scan_regions = Some(ScanRegion::Exact(addr));
                load_defmt_data = true;
            }
            None => load_defmt_data = !elf.is_empty(),
        }
    }

    let defmt_data = if load_defmt_data {
        DefmtState::try_from_bytes(&elf)?
    } else {
        None
    };

    let zephyr_log_dictionary = match ZephyrLogDatabase::from_elf(&elf) {
        Ok(db) => db.map(Arc::new),
        Err(error) => {
            tracing::warn!("Failed to load the embedded Zephyr log dictionary: {error:#}");
            None
        }
    };

    Ok(FileMetadata {
        defmt_data,
        zephyr_log_dictionary,
        scan_regions,
    })
}

pub async fn flash(
    session: &SessionInterface,
    path: &Path,
    format: FormatOptions,
    download_options: BinaryDownloadOptions,
    rtt_client: Option<Key<RttClient>>,
    image_target: Option<String>,
) -> anyhow::Result<BootInfo> {
    // Start timer.
    let flash_timer = Instant::now();

    let mut options = DownloadOptions {
        keep_unwritten_bytes: download_options.restore_unwritten,
        do_chip_erase: download_options.chip_erase,
        skip_erase: false,
        preverify: download_options.preverify,
        verify: download_options.verify,
        disable_double_buffering: download_options.disable_double_buffering,
        preferred_algos: download_options.prefer_flash_algorithm,
        ram_chunk_size: download_options.ram_chunk_size,
    };

    options.sanitize();

    let loader = session
        .build_flash_loader(
            path.to_path_buf(),
            format,
            image_target,
            download_options.read_flasher_rtt,
            rtt_client,
        )
        .await?;

    let mut flash_layout = None;

    let pb = if download_options.disable_progressbars {
        None
    } else {
        Some(CliProgressBars::new())
    };
    session
        .flash(options, loader.loader, async |event| {
            if let ProgressEvent::FlashLayoutReady {
                flash_layout: layout,
            } = &event
            {
                flash_layout = Some(layout.clone());
            }
            if let Some(ref pb) = pb {
                pb.handle(event);
            }
        })
        .await?;

    // Visualise flash layout to file if requested.
    if let Some(visualizer_output) = download_options.flash_layout_output_path
        && let Some(phases) = flash_layout
    {
        let mut flash_layout = FlashLayout::default();
        for phase_layout in phases {
            flash_layout.merge_from(phase_layout);
        }

        let visualizer = crate::util::visualizer::visualize_flash_layout(&flash_layout);
        _ = visualizer.write_svg(visualizer_output);
    }

    logging::eprintln(format!(
        "     {} in {:.02}s",
        "Finished".green().bold(),
        flash_timer.elapsed().as_secs_f32(),
    ));

    Ok(loader.boot_info)
}

async fn display_stack_trace(
    session: &SessionInterface,
    path: &Path,
    stack_frame_limit: u32,
) -> anyhow::Result<()> {
    print!(
        "{}",
        format_stack_trace(session, path, stack_frame_limit).await?
    );

    Ok(())
}

async fn format_stack_trace(
    session: &SessionInterface,
    path: &Path,
    stack_frame_limit: u32,
) -> anyhow::Result<String> {
    use std::fmt::Write as _;

    let stack_trace = session
        .stack_trace(path.to_path_buf(), stack_frame_limit)
        .await?;

    let mut s = String::new();
    for StackTrace { core, frames } in stack_trace.cores.iter() {
        writeln!(s, "Core {core}").unwrap();
        for (i, frame) in frames.iter().enumerate() {
            writeln!(s, "    Frame {i}: {}", format_stack_frame(frame)).unwrap();
        }
        if frames.len() >= stack_frame_limit as usize {
            writeln!(
                s,
                "Use `--stack-frame-limit` to increase the number of frames displayed."
            )
            .unwrap();
        }
    }

    Ok(s)
}

/// Formats a single stack frame for display.
pub(crate) fn format_stack_frame(frame: &StackTraceFrame) -> String {
    use std::fmt::Write as _;

    let color = probe_rs_color_enabled();

    let mut s = String::new();
    write!(
        &mut s,
        "{} @ {}",
        StackTraceFunction::new(frame.function_name.as_str()).colorize(color),
        StackTraceAddress::new(format!("{:#x}", frame.program_counter)).colorize(color),
    )
    .unwrap();
    if frame.is_inlined {
        write!(
            &mut s,
            " {}",
            StackTraceInlineMarker::new("inline").colorize(color)
        )
        .unwrap();
    }
    if let Some(loc) = &frame.location {
        write!(
            &mut s,
            "\n        {}",
            StackTraceSourceLocation::new(format!("{loc}")).colorize(color)
        )
        .unwrap();
    }
    s
}

/// Asks the server to stop the running command. If the connection is gone, the command ends with
/// that error, so a failed send is not an error here.
async fn send_cancel(session: &SessionInterface) {
    if let Err(error) = session.client().publish::<CancelTopic>(&()).await {
        tracing::debug!("Failed to send the cancel: {error}");
    }
}

/// Waits for SIGTERM (Unix) or Ctrl+Break (Windows), as sent by process supervisors.
async fn terminate_signal() -> &'static str {
    cfg_select! {
        unix => {
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("failed to install signal handler")
                .recv()
                .await;
            "SIGTERM"
        }
        windows => {
            tokio::signal::windows::ctrl_break()
                .expect("failed to install signal handler")
                .recv()
                .await;
            "Ctrl+Break"
        }
        _ => {
            std::future::pending().await
        }
    }
}

/// Runs a future until completion, running another future when a shutdown signal is received.
///
/// This function enables cooperative asynchronous cancellation without dropping the future.
async fn with_ctrl_c<F, I>(f: F, on_ctrl_c: I) -> F::Output
where
    F: Future,
    I: Future,
{
    let mut run = std::pin::pin!(f);

    tokio::select! {
        _ = tokio::signal::ctrl_c() => eprintln!("Received Ctrl+C, exiting"),
        signal = terminate_signal() => eprintln!("Received {signal}, exiting"),
        result = &mut run => return result,
    };

    let (_, r) = tokio::join! {
        on_ctrl_c,
        run,
    };

    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::functions::probe::tests::{busy_lister, test_request};
    use crate::rpc::functions::{HostFiles as ServerFiles, RpcApp};
    use crate::util::busy_lister::BusyLister;
    use probe_rs_rpc::probe::{UsbLocation, UsbProbeEntry};

    /// Attaches to a probe that is missing from the first lists, and returns the error.
    async fn attach_to_missing_probe(
        lister: Arc<BusyLister>,
        name: Option<&str>,
        attach_timeout: Option<Duration>,
    ) -> Option<String> {
        let (server, tx, rx) = RpcApp::create_server_with_lister(
            16,
            lister.clone(),
            Arc::default(),
            ServerFiles::Allow,
        );
        tokio::spawn(server.run());
        let client = RpcClient::new_local_from_wire(tx, rx);

        let mut options = ProbeOptions::from(&test_request(&lister, attach_timeout));
        options.attach_timeout = attach_timeout;
        options.probe = name.map(|name| name.parse().unwrap());
        let result = attach_probe(&client, options, None, false).await;
        result.err().map(|error| format!("{error:?}"))
    }

    #[tokio::test]
    async fn attach_timeout_waits_for_a_missing_probe() {
        let lister = || Arc::new(busy_lister(2).hidden_while_busy());
        let wait = Some(Duration::from_secs(600));

        assert_eq!(attach_to_missing_probe(lister(), None, wait).await, None);

        let error = attach_to_missing_probe(lister(), None, None).await.unwrap();
        assert!(error.contains("No connected probes"), "{error}");

        let error = attach_to_missing_probe(lister(), Some("typo"), wait).await;
        let error = error.unwrap();
        assert!(error.contains("No device has the name 'typo'"), "{error}");
    }

    fn entry(name: Option<&str>, serial_number: &str, port: u8) -> DebugProbeEntry {
        DebugProbeEntry {
            name: name.map(str::to_owned),
            identifier: "DAP".to_owned(),
            transport: ProbeTransport::Usb(UsbProbeEntry {
                vendor_id: 0x0d28,
                product_id: 0x0204,
                interface: None,
                serial_number: serial_number.to_owned(),
                usb_location: Some(UsbLocation {
                    bus: "001".to_owned(),
                    ports: vec![4, port],
                }),
            }),
            probe_type: "CMSIS-DAP".to_owned(),
            inaccessible: false,
        }
    }

    #[test]
    fn the_usb_port_is_shown_for_probes_that_look_the_same() {
        let entries = [entry(None, "A", 1), entry(None, "", 2), entry(None, "", 3)];
        assert_eq!(
            describe_entries(&entries),
            [
                "DAP -- 0d28:0204:A (CMSIS-DAP)",
                "DAP -- 0d28:0204: (CMSIS-DAP) on USB port 1-4.2",
                "DAP -- 0d28:0204: (CMSIS-DAP) on USB port 1-4.3",
            ]
        );
    }

    #[test]
    fn names_are_shown_if_there_are_any() {
        let entries = [entry(Some("microbit"), "A", 1), entry(None, "B", 2)];
        assert_eq!(
            describe_entries(&entries),
            [
                "microbit   DAP -- 0d28:0204:A (CMSIS-DAP)",
                "(unknown)  DAP -- 0d28:0204:B (CMSIS-DAP)",
            ]
        );
    }

    #[test]
    fn the_bus_of_a_usb_port_has_no_leading_zeros() {
        for (bus, text) in [("001", "1-1.4"), ("010", "10-1.4"), ("00", "0-1.4")] {
            let location = UsbLocation {
                bus: bus.to_owned(),
                ports: vec![1, 4],
            };
            assert_eq!(location.to_string(), text);
        }
    }
}
