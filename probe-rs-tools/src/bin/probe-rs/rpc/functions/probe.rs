use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use futures_util::FutureExt as _;
use postcard_rpc::{header::VarHeader, server::Sender};
use probe_rs::config::TargetSelector;
use probe_rs::meta::ImageChip;
use probe_rs::probe::{DebugPort, DebugProbeInfo, Probe, ProbeTransport};
use probe_rs_rpc::file::ServerPath;
use probe_rs_rpc::probe::{
    AttachRequest, AttachResult, DebugProbeEntry, ListProbesResponse, ProbeList,
    SelectProbeRequest, SelectProbeResponse, SelectProbeResult, WireProtocol,
};

use crate::rpc::SharedTargetSerial;
use crate::rpc::functions::{HostFiles, RpcContext, RpcSpawnContext, WireTxImpl};
use crate::rpc::probe_broker::ProbeLease;
use crate::util::common_options::{
    LoadedProbeOptions, OPEN_RETRY_INTERVAL, OperationError, ProbeOptions, is_access_denied,
    probe_may_become_available,
};
use crate::util::device_settings::SerialConfig;
use crate::util::devices::{Device, DeviceFinder, DeviceQuery};
use crate::util::pwr::power_cycle;
use probe_rs_rpc::{AttachEndpoint, RpcResult};

pub fn list_probes(ctx: &mut RpcContext, _header: VarHeader, _request: ()) -> ListProbesResponse {
    let found = ctx.devices().find(&DeviceQuery::default());
    Ok(ProbeList {
        not_connected: ctx.devices().not_connected(&found),
        probes: convert::to_wire_probe_entries(&found),
    })
}

pub async fn select_probe(
    ctx: &mut RpcContext,
    _header: VarHeader,
    request: SelectProbeRequest,
) -> SelectProbeResponse {
    let query = convert::from_wire_device_query(request.query);
    match ctx.devices().resolve(&query) {
        Ok(devices) => match convert::to_wire_probe_entries(&devices).into_iter().next() {
            Some(entry) => Ok(SelectProbeResult::Success(entry)),
            None => Err(not_found(&query).into()),
        },
        Err(OperationError::MultipleProbesFound { list }) => Ok(SelectProbeResult::MultipleProbes(
            convert::to_wire_probe_entries(&list),
        )),
        Err(error) => Err(error.into()),
    }
}

fn not_found(query: &DeviceQuery) -> OperationError {
    match &query.name {
        Some(name) => OperationError::DeviceNotConnected { name: name.clone() },
        None => OperationError::NoProbesFound,
    }
}

pub async fn attach(
    ctx: RpcSpawnContext,
    header: VarHeader,
    request: AttachRequest,
    sender: Sender<WireTxImpl>,
) {
    let resp = attach_impl(ctx, request).await;

    crate::rpc::functions::reply::<AttachEndpoint>(&sender, header, &resp).await;
}

async fn attach_impl(ctx: RpcSpawnContext, request: AttachRequest) -> RpcResult<AttachResult> {
    let probe_options = ProbeOptions::from(&request);
    let image_chip = match &request.image {
        Some(path) => read_image_chip(&ctx, path).await?,
        None => None,
    };
    let open_options = OpenOptions::from(&request);
    let query = convert::from_wire_device_query(request.probe);
    // The attempts share the serial port, so that the port opens only once.
    let target_serial = Arc::new(OnceLock::new());

    let attempt = {
        let ctx = ctx.clone();
        let target_serial = target_serial.clone();
        move |device: &Device| {
            attach_once(
                ctx.clone(),
                probe_options.clone(),
                image_chip.as_ref(),
                device,
                request.resume_target,
                request.target_serial,
                &target_serial,
            )
        }
    };

    let opened = open_with_retry(&ctx, query, open_options, "attach", attempt).await?;
    let result = match opened.into_opened() {
        Ok((session, lease, chosen)) => {
            let target_serial = target_serial.get().cloned().flatten();
            let session = ctx.set_session(*session, target_serial, lease).await;
            AttachResult::Success(session, chosen)
        }
        Err(failure) => failure,
    };
    Ok(result)
}

/// Why an attempt did not open the probe.
pub(super) enum OpenFailure {
    /// The probe is not in the probe list. A probe that another process holds
    /// can drop out of the list, so this is not necessarily permanent.
    ProbeGone,
    Failed(Box<OperationError>),
}

type Opened<T> = (T, ProbeLease, Option<Box<DebugProbeEntry>>);

/// The result of [`open_with_retry`].
pub(super) enum OpenResult<T> {
    /// The attempt opened the probe. The lease keeps it for the caller. The entry is set if the
    /// server chose the probe.
    Opened(T, ProbeLease, Option<Box<DebugProbeEntry>>),
    /// Another user kept the probe for the whole wait.
    InUse,
    /// The last attempt failed.
    Failed(Box<OperationError>),
    /// The probe was not in the probe list at the last attempt.
    Gone,
}

impl<T> OpenResult<T> {
    /// Returns the opened value, or the failure as an [`AttachResult`].
    pub(super) fn into_opened<S>(self) -> Result<Opened<T>, AttachResult<S>> {
        match self {
            OpenResult::Opened(value, lease, chosen) => Ok((value, lease, chosen)),
            OpenResult::InUse => Err(AttachResult::ProbeInUse),
            OpenResult::Failed(error) => Err(match *error {
                OperationError::AttachingFailed {
                    source,
                    connect_under_reset,
                } => AttachResult::TargetAttachFailed {
                    message: source.to_string(),
                    connect_under_reset,
                },
                other => AttachResult::FailedToOpenProbe(format!("{:?}", anyhow::anyhow!(other))),
            }),
            OpenResult::Gone => Err(AttachResult::ProbeNotFound),
        }
    }
}

/// How [`open_with_retry`] opens a probe.
#[derive(Default)]
pub(super) struct OpenOptions {
    wait_for_probe: Duration,
    /// Cycle the USB power of the probe before the first attempt.
    cycle_power: bool,
}

impl From<&AttachRequest> for OpenOptions {
    fn from(request: &AttachRequest) -> Self {
        Self {
            wait_for_probe: request.wait_for_probe.unwrap_or_default(),
            cycle_power: request.cycle_power,
        }
    }
}

/// How long [`open_with_retry`] waits at least for a probe after a power cycle. The probe
/// enumerates again, and udev gives access to it.
const POWER_CYCLE_WAIT: Duration = Duration::from_secs(10);

/// How long a power cycle turns the USB port off.
const POWER_OFF_TIME: Duration = Duration::from_secs(1);

/// Finds and leases the device of `query`, then runs `attempt` until it opens the probe, the
/// probe fails for good, or the wait of `options` runs out. `operation` names the operation in the
/// error when the request is cancelled.
pub(super) async fn open_with_retry<T: Send + 'static>(
    ctx: &RpcSpawnContext,
    query: DeviceQuery,
    options: OpenOptions,
    operation: &str,
    attempt: impl Fn(&Device) -> RpcResult<Result<T, OpenFailure>> + Send + Sync + 'static,
) -> RpcResult<OpenResult<T>> {
    let cancel = ctx.cancellation_token();
    let cancelled = || Err(format!("{operation} cancelled").into());

    let OpenOptions {
        mut wait_for_probe,
        mut cycle_power,
    } = options;
    let attempt = Arc::new(attempt);
    let start = Instant::now();
    let mut held: Option<ProbeLease> = None;
    // Until then, udev can still give access to the probe.
    let mut access_deadline = Duration::ZERO;
    let mut cycled = None;
    // The probes of a pool that failed since the last pause.
    let mut busy = Vec::new();
    let mut has_choice = false;
    let mut last_failure = None;

    loop {
        // Only the outcome of the last attempt is reported, so that the caller
        // learns why the probe is unusable now, not why it was earlier.
        let mut devices = find_devices(ctx, &query, cycled.as_ref()).await?;
        let is_pool = devices.len() > 1;
        has_choice |= is_pool;
        devices.retain(|device| !busy.contains(&device.debug_port()));

        // The lease stays if no device is left, because a probe that another process holds can drop
        // out of the list.
        let failure = if devices.is_empty() {
            None
        } else {
            let remaining = wait_for_probe.saturating_sub(start.elapsed());
            // Other processes can free the busy probes in the meantime.
            let wait = if busy.is_empty() {
                remaining
            } else {
                remaining.min(OPEN_RETRY_INTERVAL)
            };
            let lease = match lease_any(ctx, &devices, held.take(), wait).await {
                Leased::Now(lease) => lease,
                Leased::AfterWait(lease) => {
                    // Another probe can be in its place after the wait.
                    held = Some(lease);
                    continue;
                }
                Leased::TimedOut if wait < remaining => {
                    busy.clear();
                    last_failure = None;
                    continue;
                }
                Leased::TimedOut => {
                    return Ok(last_failure.map_or(OpenResult::InUse, OpenResult::Failed));
                }
                Leased::Cancelled => return cancelled(),
            };

            let port = lease.port();
            if std::mem::take(&mut cycle_power) {
                held = Some(cycle_probe_power(lease).await?);
                // Another probe must not take its place while it is away.
                cycled = Some(port);
                access_deadline = start.elapsed() + POWER_CYCLE_WAIT;
                wait_for_probe = wait_for_probe.max(access_deadline);
                continue;
            }

            let is_leased = |device: &Device| device.debug_port() == port;
            let Some(device) = devices.into_iter().find(is_leased) else {
                unreachable!("the lease is for one of the devices");
            };
            let chosen = has_choice.then(|| {
                let mut entries = convert::to_wire_probe_entries([&device]);
                Box::new(entries.swap_remove(0))
            });
            let attempt = attempt.clone();
            // The attempt runs on when the client disconnects, so it keeps the lease until then.
            let (result, lease) = tokio::task::spawn_blocking(move || (attempt(&device), lease))
                .await
                .unwrap();
            let failure = match result? {
                Ok(opened) => return Ok(OpenResult::Opened(opened, lease, chosen)),
                Err(OpenFailure::ProbeGone) => None,
                Err(OpenFailure::Failed(error)) => Some(error),
            };
            if is_pool && failure.as_deref().is_none_or(probe_may_become_available) {
                // Another process uses this probe, so try the next one.
                busy.push(port);
                last_failure = failure;
                continue;
            }
            held = Some(lease);
            failure
        };
        let failure = failure.or(last_failure.take());
        busy.clear();

        let elapsed = start.elapsed();
        let broken = failure.as_deref().is_some_and(|error| {
            let gets_access = elapsed < access_deadline && is_access_denied(error);
            !gets_access && !probe_may_become_available(error)
        });

        if broken || elapsed >= wait_for_probe {
            return Ok(match failure {
                Some(error) => OpenResult::Failed(error),
                None => OpenResult::Gone,
            });
        }

        tokio::select! {
            _ = tokio::time::sleep(OPEN_RETRY_INTERVAL.min(wait_for_probe - elapsed)) => {}
            _ = cancel.cancelled() => return cancelled(),
        }
    }
}

enum Leased {
    Now(ProbeLease),
    AfterWait(ProbeLease),
    TimedOut,
    Cancelled,
}

/// Leases the probe of one of `devices`, or keeps `held` if it is for one of them.
async fn lease_any(
    ctx: &RpcSpawnContext,
    devices: &[Device],
    held: Option<ProbeLease>,
    wait: Duration,
) -> Leased {
    let is_leased = |lease: &ProbeLease| {
        let port = lease.port();
        devices.iter().any(|device| device.debug_port() == port)
    };
    if let Some(lease) = held.filter(is_leased) {
        return Leased::Now(lease);
    }

    let probes = devices.iter().map(|device| device.probe().clone());
    let mut acquire = std::pin::pin!(ctx.acquire_probe(probes.collect()));
    if let Some(lease) = acquire.as_mut().now_or_never() {
        return Leased::Now(lease);
    }

    let cancel = ctx.cancellation_token();
    tokio::select! {
        granted = tokio::time::timeout(wait, acquire) => match granted {
            Ok(lease) => Leased::AfterWait(lease),
            Err(_) => Leased::TimedOut,
        },
        _ = cancel.cancelled() => Leased::Cancelled,
    }
}

/// Cycles the USB power of the probe, also if the client goes away in the meantime. `lease` keeps
/// the other clients away until the power is on again.
async fn cycle_probe_power(lease: ProbeLease) -> RpcResult<ProbeLease> {
    let cycle = move || {
        let _claim = lease.claim_probe().context(
            "Cannot cycle the power, because another client uses another target of the probe",
        )?;
        power_cycle(lease.probe(), POWER_OFF_TIME)
            .context("Failed to cycle the power of the probe")?;
        anyhow::Ok(lease)
    };
    crate::rpc::functions::convert::lift(tokio::task::spawn_blocking(cycle).await.unwrap())
}

/// Whether `probe` is the only HID interface of a probe that connects to several targets. The queue
/// cannot keep its user away from the targets of the other interfaces.
fn reaches_other_debug_ports(probe: &DebugProbeInfo) -> bool {
    matches!(
        &probe.transport,
        ProbeTransport::Usb(usb) if usb.is_hid_interface && usb.target_interface.is_some()
    )
}

/// Finds the device of `query` among the devices that the client may use. Returns several only if
/// probe-rs can take any of them. After a power cycle, `port` limits the search to the same probe.
async fn find_devices(
    ctx: &RpcSpawnContext,
    query: &DeviceQuery,
    port: Option<&DebugPort>,
) -> RpcResult<Vec<Device>> {
    let finder = ctx.devices().clone();
    let query = query.clone();
    let mut devices = tokio::task::spawn_blocking(move || finder.resolve(&query))
        .await
        .unwrap()?;
    devices.retain(|device| port.is_none_or(|port| device.debug_port() == *port));

    let reaches_others = |device: &Device| reaches_other_debug_ports(device.probe());
    if ctx.host_files == HostFiles::Deny && devices.iter().any(reaches_others) {
        return Err(
            "The CMSIS-DAP v1 interface of this probe also reaches its other \
                    targets. Select a CMSIS-DAP v2 interface."
                .into(),
        );
    }
    Ok(devices)
}

/// Opens `device` once.
pub(super) fn open_probe(
    devices: &DeviceFinder,
    loaded: &LoadedProbeOptions,
    device: &Device,
) -> Result<Probe, OpenFailure> {
    match loaded.open_device(devices, device) {
        Ok(probe) => Ok(probe),
        Err(_) if !devices.is_listed(device) => Err(OpenFailure::ProbeGone),
        Err(error) => Err(OpenFailure::Failed(Box::new(error))),
    }
}

fn attach_once(
    ctx: RpcSpawnContext,
    probe_options: ProbeOptions,
    image_chip: Option<&ImageChip>,
    device: &Device,
    resume_target: bool,
    open_serial: bool,
    target_serial: &OnceLock<Option<SharedTargetSerial>>,
) -> RpcResult<Result<Box<probe_rs::Session>, OpenFailure>> {
    use crate::rpc::functions::convert::lift;

    let mut registry = ctx.registry_blocking();
    let loaded = probe_options.with_device(device).load(&mut registry)?;
    // Detection comes first, and the image chip is the fallback.
    let target = loaded.get_target_selector()?;
    let target = match (target, image_chip) {
        (TargetSelector::Auto, Some(chip)) => TargetSelector::AutoOr(chip.name.clone()),
        (TargetSelector::Specified(target), Some(chip)) => {
            // Attach can change the chip, for example erase it to unlock it, so check first.
            chip.check_target(&target, loaded.registry())
                .map_err(OperationError::from)?;
            TargetSelector::Specified(target)
        }
        (target, _) => target,
    };

    let mut probe = match open_probe(ctx.devices(), &loaded, device) {
        Ok(probe) => probe,
        Err(failure) => return Ok(Err(failure)),
    };

    if open_serial {
        let config = &device.settings.serial;
        // Open the serial port before attach, so that it receives the output after a reset.
        target_serial.get_or_init(|| open_target_serial(&mut probe, config));
    }

    let mut session = loaded.attach_session(probe, target)?;
    if resume_target {
        lift(session.resume_all_cores())?;
    }

    Ok(Ok(Box::new(session)))
}

/// Reads the chip that the image at `path` is built for. Returns `None` if the image names no
/// chip that the registry can use.
async fn read_image_chip(ctx: &RpcSpawnContext, path: &ServerPath) -> RpcResult<Option<ImageChip>> {
    let path = path.checked(ctx)?;
    let image = tokio::fs::read(path)
        .await
        .map_err(|source| OperationError::FailedToOpenElf {
            source,
            path: path.to_path_buf(),
        })?;
    Ok(ImageChip::from_image(&image, &*ctx.registry().await))
}

/// Takes the serial port to the target and opens it. Errors are not fatal for attach.
fn open_target_serial(probe: &mut Probe, config: &SerialConfig) -> Option<SharedTargetSerial> {
    let result = config.target_serial(probe).and_then(|serial| {
        let Some((mut serial, settings)) = serial else {
            return Ok(None);
        };
        serial.open(&settings)?;
        Ok(Some(SharedTargetSerial::from(serial)))
    });
    result.unwrap_or_else(|error| {
        tracing::warn!("Failed to open the serial port to the target: {error:#}");
        None
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::rpc::functions::{HostFiles, RpcApp};
    use crate::rpc::probe_broker::ProbeBroker;
    use crate::util::busy_lister::BusyLister;
    use figment2::Figment;
    use figment2::providers::{Format as _, Toml};
    use probe_rs::architecture::arm::FullyQualifiedApAddress;
    use probe_rs::integration::{FakeProbe, Operation, ProbeLister};
    use probe_rs::probe::{DebugProbeError, DebugProbeSelector, list::ProbeListItem};
    use probe_rs_rpc::probe::{DebugProbeSelector as WireSelector, DeviceQuery as WireDeviceQuery};
    use probe_rs_rpc_client::{ClientError, RpcClient, TransportError};
    use std::path::PathBuf;
    use std::sync::Arc;

    const TEST_CHIP_NAME: &str = "nRF52833_xxAA";

    fn program_binary() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
            "../probe-rs-debug/tests/debug-unwind-tests/nrf52833_nightly-2024-04-23/firmware.elf",
        )
    }

    /// A busy probe that answers an attach to the test chip.
    pub(crate) fn busy_lister(free_after: usize) -> BusyLister {
        let probe = FakeProbe::with_mocked_core_and_binary(program_binary().as_path());
        probe.expect_operation(Operation::ReadRawApRegister {
            ap: FullyQualifiedApAddress::v1_with_default_dp(1),
            address: 0xC,
            result: 1,
        });
        BusyLister::new(free_after, probe)
    }

    async fn attach(lister: Arc<BusyLister>, wait_for_probe: Option<Duration>) -> AttachResult {
        attach_raw(lister, wait_for_probe).await.unwrap()
    }

    async fn attach_raw(
        lister: Arc<BusyLister>,
        wait_for_probe: Option<Duration>,
    ) -> Result<AttachResult, ClientError> {
        let request = test_request(&lister, wait_for_probe);
        send_attach(lister, HostFiles::Allow, request).await
    }

    /// Selects `probe` without a name.
    fn test_query(probe: &DebugProbeInfo) -> WireDeviceQuery {
        WireDeviceQuery {
            name: None,
            probe: Some(convert::to_wire_debug_probe_selector(probe.into())),
        }
    }

    /// An attach request for the test chip on the probe of `lister`.
    pub(crate) fn test_request(
        lister: &BusyLister,
        wait_for_probe: Option<Duration>,
    ) -> AttachRequest {
        AttachRequest {
            chip: Some(TEST_CHIP_NAME.to_owned()),
            image: None,
            protocol: None,
            probe: test_query(&lister.info),
            speed: None,
            connect_under_reset: false,
            allow_erase_all: false,
            resume_target: false,
            wait_for_probe,
            cycle_power: false,
            target_serial: false,
        }
    }

    /// Sends `request` to a server that lists the probe of `lister`.
    async fn send_attach(
        lister: Arc<BusyLister>,
        host_files: HostFiles,
        request: AttachRequest,
    ) -> Result<AttachResult, ClientError> {
        let (server, tx, rx) = RpcApp::create_server_with_lister(
            16,
            lister as Arc<dyn ProbeLister + Send + Sync>,
            Arc::new(ProbeBroker::new()),
            host_files,
        );
        let handle = tokio::spawn(async move { server.run().await });
        let client = RpcClient::new_local_from_wire(tx, rx);

        let result = client.attach_probe(request).await;

        drop(client);
        _ = handle.await;

        result
    }

    #[tokio::test]
    async fn remote_server_opens_no_image_that_the_client_did_not_upload() {
        let lister = Arc::new(busy_lister(0));
        let image_file = tempfile::NamedTempFile::new().unwrap();
        let request = AttachRequest {
            image: Some(ServerPath::new(image_file.path().display().to_string())),
            ..test_request(&lister, None)
        };

        let result = send_attach(lister, HostFiles::Deny, request).await;

        let Err(error) = result else {
            panic!("the attach succeeded");
        };
        assert!(
            error
                .to_string()
                .contains("opens only files that the client uploaded"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn busy_probe_fails_immediately_without_a_timeout() {
        let lister = Arc::new(busy_lister(usize::MAX));

        let result = attach(lister.clone(), None).await;

        assert!(matches!(result, AttachResult::FailedToOpenProbe(_)));
        assert_eq!(lister.attempts(), 1);
    }

    #[tokio::test]
    async fn busy_probe_is_retried_until_it_can_be_opened() {
        let lister = Arc::new(busy_lister(2));

        let result = attach(lister.clone(), Some(Duration::from_secs(30))).await;

        assert!(matches!(result, AttachResult::Success(..)));
        assert_eq!(lister.attempts(), 3);
    }

    /// A probe that another process holds can be missing from the probe list.
    #[tokio::test]
    async fn unlisted_probe_is_retried_until_it_reappears() {
        let lister = Arc::new(busy_lister(2).hidden_while_busy());

        let result = attach(lister.clone(), Some(Duration::from_secs(30))).await;

        assert!(matches!(result, AttachResult::Success(..)));
    }

    /// The reason the probe could not be opened is more useful than a bare
    /// "the probe is in use".
    #[tokio::test]
    async fn expired_wait_reports_why_the_probe_could_not_be_opened() {
        let lister = Arc::new(busy_lister(usize::MAX));

        let result = attach(lister.clone(), Some(Duration::from_millis(1500))).await;

        let AttachResult::FailedToOpenProbe(error) = result else {
            panic!("expected the open error");
        };
        assert!(
            error.contains("could not be opened"),
            "unexpected error: {error}"
        );
        assert!(lister.attempts() > 1, "the probe was tried only once");
    }

    /// A probe that faults is broken now and stays broken, so the wait cannot
    /// help. Retrying it until the attach timeout only delays the report.
    #[tokio::test]
    async fn faulting_probe_is_reported_without_waiting_out_the_timeout() {
        let lister = Arc::new(busy_lister(usize::MAX).faulty());

        let result = attach(lister.clone(), Some(Duration::from_secs(600))).await;

        let AttachResult::FailedToOpenProbe(error) = result else {
            panic!("expected the open error");
        };
        assert!(
            error.contains("hardware fault or protocol violation"),
            "unexpected error: {error}"
        );
        assert_eq!(lister.attempts(), 1);
    }

    /// A panicked handler cannot answer its request. The connection has to end,
    /// or the client waits for a reply that nobody will send.
    #[tokio::test]
    async fn a_panicking_handler_closes_the_connection() {
        let lister = Arc::new(busy_lister(usize::MAX).panicking());

        let result = tokio::time::timeout(
            Duration::from_secs(30),
            attach_raw(lister.clone(), Some(Duration::from_secs(600))),
        )
        .await
        .expect("the client was left waiting for a reply");

        let Err(error) = result else {
            panic!("the panicked handler answered the request");
        };
        assert!(
            matches!(
                error,
                ClientError::Transport(TransportError::Closed | TransportError::BadResponse)
            ),
            "expected a lost connection, got {error}"
        );
    }

    /// Ctrl+C sends one cancel. It must also stop a request that started
    /// before the latest request.
    #[tokio::test]
    async fn a_cancel_stops_an_earlier_request() {
        let lister = Arc::new(busy_lister(usize::MAX));
        let request = AttachRequest {
            chip: Some(TEST_CHIP_NAME.to_owned()),
            image: None,
            protocol: None,
            probe: test_query(&lister.info),
            speed: None,
            connect_under_reset: false,
            allow_erase_all: false,
            resume_target: false,
            wait_for_probe: Some(Duration::from_secs(600)),
            cycle_power: false,
            target_serial: false,
        };
        let (server, tx, rx) = RpcApp::create_server_with_lister(
            16,
            lister.clone() as Arc<dyn ProbeLister + Send + Sync>,
            Arc::new(ProbeBroker::new()),
            HostFiles::Allow,
        );
        let server = tokio::spawn(server.run());
        let client = RpcClient::new_local_from_wire(tx, rx);

        let mut first = tokio::spawn({
            let client = client.clone();
            let request = request.clone();
            async move { client.attach_probe(request).await }
        });
        while lister.attempts() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // The second request waits for the lease that the first one holds.
        let second = tokio::spawn({
            let client = client.clone();
            async move { client.attach_probe(request).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;

        client
            .publish::<probe_rs_rpc::CancelTopic>(&())
            .await
            .unwrap();

        let stopped = tokio::time::timeout(Duration::from_secs(5), &mut first)
            .await
            .is_ok();

        first.abort();
        second.abort();
        drop(client);
        _ = server.await;

        assert!(stopped, "the cancel did not stop the first request");
    }

    async fn attach_with_broker(
        lister: Arc<dyn ProbeLister + Send + Sync>,
        broker: Arc<ProbeBroker>,
        request: AttachRequest,
    ) -> AttachResult {
        let (server, tx, rx) =
            RpcApp::create_server_with_lister(16, lister, broker, HostFiles::Allow);
        let server = tokio::spawn(server.run());
        let client = RpcClient::new_local_from_wire(tx, rx);
        let result = client.attach_probe(request).await.unwrap();
        drop(client);
        _ = server.await;
        result
    }

    #[tokio::test]
    async fn another_spelling_of_the_selector_waits_for_the_same_probe() {
        let lister = Arc::new(busy_lister(0));
        let broker = Arc::new(ProbeBroker::new());
        let mut request = test_request(&lister, None);
        let Some(WireSelector::Usb(usb)) = &mut request.probe.probe else {
            unreachable!()
        };
        // "busy_serial" in hex.
        usb.serial_number = Some("627573795F73657269616C".to_owned());

        let lease = broker.acquire(vec![lister.info.clone()]).await;
        let result = attach_with_broker(lister.clone(), broker.clone(), request.clone()).await;
        assert!(matches!(result, AttachResult::ProbeInUse));
        assert_eq!(lister.attempts(), 0);

        drop(lease);
        let result = attach_with_broker(lister, broker, request).await;
        assert!(matches!(result, AttachResult::Success(..)));
    }

    /// Lists the probes of these listers, and opens each through its own.
    #[derive(Debug)]
    struct Pool([BusyLister; 2]);

    impl ProbeLister for Pool {
        fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
            let is_selected = |lister: &&BusyLister| selector.matches_probe(&lister.info);
            self.0.iter().find(is_selected).unwrap().open(selector)
        }

        fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
            let infos = self.0.iter().map(|lister| lister.info.clone());
            infos
                .filter(|info| selector.is_none_or(|selector| selector.matches_probe(info)))
                .map(ProbeListItem::accessible)
                .collect()
        }
    }

    /// Returns a pool of the probes "A" and "B", which can be opened after this many attempts, its
    /// broker, and a request for any of them.
    fn pool(free_after: [usize; 2]) -> (Pool, Arc<ProbeBroker>, AttachRequest) {
        let mut pool = Pool(free_after.map(busy_lister));
        for (lister, serial_number) in pool.0.iter_mut().zip(["A", "B"]) {
            let ProbeTransport::Usb(usb) = &mut lister.info.transport else {
                unreachable!()
            };
            usb.serial_number = Some(serial_number.to_owned());
        }
        let ProbeTransport::Usb(usb) = &pool.0[0].info.transport else {
            unreachable!()
        };
        let selector = format!("{:04x}:{:04x}", usb.vendor_id, usb.product_id);
        let devices = format!("any = {{ probe = \"{selector}\", chip = \"{TEST_CHIP_NAME}\" }}");
        let devices = Figment::from(Toml::string(&devices)).extract().unwrap();
        let request = AttachRequest {
            chip: None,
            probe: WireDeviceQuery {
                name: Some("any".to_owned()),
                probe: None,
            },
            ..test_request(&pool.0[0], None)
        };

        (pool, Arc::new(ProbeBroker::with_devices(devices)), request)
    }

    fn assert_chosen<T>(result: AttachResult<T>, serial_number: &str) {
        let AttachResult::Success(_, Some(chosen)) = result else {
            panic!("the attach failed or the client does not learn the probe");
        };
        assert!(
            chosen.to_string().contains(&format!(":{serial_number}")),
            "{chosen}"
        );
    }

    #[tokio::test]
    async fn a_pool_skips_a_probe_that_another_process_uses() {
        let (pool, broker, request) = pool([usize::MAX, 0]);
        let result = attach_with_broker(Arc::new(pool), broker, request).await;
        assert_chosen(result, "B");
    }

    #[tokio::test]
    async fn a_pool_client_returns_to_a_probe_that_another_process_freed() {
        let (pool, broker, mut request) = pool([1, 0]);
        request.wait_for_probe = Some(Duration::from_secs(60));
        let _lease = broker.acquire(vec![pool.0[1].info.clone()]).await;
        let result = attach_with_broker(Arc::new(pool), broker, request).await;
        assert_chosen(result, "A");
    }

    #[tokio::test]
    async fn a_pool_client_learns_why_the_only_free_probe_did_not_open() {
        let (pool, broker, request) = pool([usize::MAX, 0]);
        let _lease = broker.acquire(vec![pool.0[1].info.clone()]).await;
        let result = attach_with_broker(Arc::new(pool), broker, request).await;
        assert!(matches!(result, AttachResult::FailedToOpenProbe(_)));
    }

    #[tokio::test]
    async fn a_client_does_not_queue_for_a_probe_that_it_cannot_see() {
        let lister = Arc::new(busy_lister(usize::MAX).hidden_while_busy());
        let broker = Arc::new(ProbeBroker::new());
        let request = test_request(&lister, Some(Duration::from_secs(600)));
        let attach = tokio::spawn(attach_with_broker(lister.clone(), broker.clone(), request));
        while lister.attempts() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(broker.probes_in_use().is_empty());
        attach.abort();
    }

    /// The server must stop the requests of a client that is gone. A request
    /// that keeps going holds the probe lease.
    #[tokio::test]
    async fn a_waiting_attach_stops_when_the_client_disconnects() {
        let lister = Arc::new(busy_lister(usize::MAX));
        let broker = Arc::new(ProbeBroker::new());
        let (server, tx, rx) = RpcApp::create_server_with_lister(
            16,
            lister.clone() as Arc<dyn ProbeLister + Send + Sync>,
            broker.clone(),
            HostFiles::Allow,
        );
        let server = tokio::spawn(server.run());
        let client = RpcClient::new_local_from_wire(tx, rx);

        let request = AttachRequest {
            chip: Some(TEST_CHIP_NAME.to_owned()),
            image: None,
            protocol: None,
            probe: test_query(&lister.info),
            speed: None,
            connect_under_reset: false,
            allow_erase_all: false,
            resume_target: false,
            wait_for_probe: Some(Duration::from_secs(600)),
            cycle_power: false,
            target_serial: false,
        };
        let attach = tokio::spawn(async move { client.attach_probe(request).await });
        while lister.attempts() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Drop the client.
        attach.abort();
        _ = attach.await;
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the server did not stop")
            .unwrap();

        let lease = tokio::time::timeout(
            Duration::from_secs(5),
            broker.acquire(vec![lister.info.clone()]),
        )
        .await;
        assert!(
            lease.is_ok(),
            "the request of the gone client still holds the probe lease"
        );
    }
}

pub(crate) mod convert {
    use super::{AttachRequest, Device, DeviceQuery, WireProtocol};
    use crate::util::common_options::ProbeOptions;
    use probe_rs::probe::list::{Accessibility, ProbeListItem};
    use probe_rs_rpc::probe::{CJtagActivation, DebugProbeEntry};

    /// Returns an entry for each way to open the devices.
    pub(super) fn to_wire_probe_entries<'a>(
        devices: impl IntoIterator<Item = &'a Device>,
    ) -> Vec<DebugProbeEntry> {
        devices
            .into_iter()
            .flat_map(|device| {
                let to_wire = |entry: &ProbeListItem| to_wire_probe_entry(device, entry.clone());
                device.entries().iter().map(to_wire)
            })
            .collect()
    }

    fn to_wire_probe_entry(device: &Device, item: ProbeListItem) -> DebugProbeEntry {
        let inaccessible = item.accessibility == Accessibility::PermissionDenied;
        let probe = item.info;
        let probe_type = probe.probe_type();
        let transport = match probe.transport {
            probe_rs::probe::ProbeTransport::Usb(usb) => {
                probe_rs_rpc::probe::ProbeTransport::Usb(probe_rs_rpc::probe::UsbProbeEntry {
                    vendor_id: usb.vendor_id,
                    product_id: usb.product_id,
                    serial_number: usb.serial_number.unwrap_or_default(),
                    interface: usb.interface,
                    usb_location: usb.usb_location.map(to_wire_usb_location),
                })
            }
            probe_rs::probe::ProbeTransport::Tcp(address) => {
                probe_rs_rpc::probe::ProbeTransport::Tcp(to_wire_tcp_address(address))
            }
            probe_rs::probe::ProbeTransport::Unix(address) => {
                probe_rs_rpc::probe::ProbeTransport::Unix(to_wire_unix_address(address))
            }
            probe_rs::probe::ProbeTransport::Device(address) => {
                probe_rs_rpc::probe::ProbeTransport::Device(to_wire_device_address(address))
            }
        };
        DebugProbeEntry {
            name: device.name.clone(),
            probe_type,
            inaccessible,
            identifier: probe.identifier,
            transport,
        }
    }

    pub(crate) fn to_wire_device_query(query: DeviceQuery) -> probe_rs_rpc::probe::DeviceQuery {
        probe_rs_rpc::probe::DeviceQuery {
            name: query.name,
            probe: query.probe.map(to_wire_debug_probe_selector),
        }
    }

    pub(crate) fn from_wire_device_query(query: probe_rs_rpc::probe::DeviceQuery) -> DeviceQuery {
        DeviceQuery {
            name: query.name,
            probe: query.probe.map(from_wire_debug_probe_selector),
        }
    }

    fn from_wire_cjtag_activation(activation: CJtagActivation) -> probe_rs::probe::CjtagActivation {
        match activation {
            CJtagActivation::Long => probe_rs::probe::CjtagActivation::Long,
            CJtagActivation::Short => probe_rs::probe::CjtagActivation::Short,
        }
    }

    fn to_wire_cjtag_activation(activation: probe_rs::probe::CjtagActivation) -> CJtagActivation {
        match activation {
            probe_rs::probe::CjtagActivation::Long => CJtagActivation::Long,
            probe_rs::probe::CjtagActivation::Short => CJtagActivation::Short,
        }
    }

    pub(crate) fn from_wire_protocol(protocol: WireProtocol) -> probe_rs::probe::WireProtocol {
        match protocol {
            WireProtocol::Jtag => probe_rs::probe::WireProtocol::Jtag,
            WireProtocol::Swd => probe_rs::probe::WireProtocol::Swd,
            WireProtocol::CJtag(activation) => {
                probe_rs::probe::WireProtocol::CJtag(from_wire_cjtag_activation(activation))
            }
        }
    }

    pub(crate) fn to_wire_protocol(protocol: probe_rs::probe::WireProtocol) -> WireProtocol {
        match protocol {
            probe_rs::probe::WireProtocol::Jtag => WireProtocol::Jtag,
            probe_rs::probe::WireProtocol::Swd => WireProtocol::Swd,
            probe_rs::probe::WireProtocol::CJtag(activation) => {
                WireProtocol::CJtag(to_wire_cjtag_activation(activation))
            }
        }
    }

    pub(crate) fn to_wire_debug_probe_selector(
        selector: probe_rs::probe::DebugProbeSelector,
    ) -> probe_rs_rpc::probe::DebugProbeSelector {
        match selector {
            probe_rs::probe::DebugProbeSelector::Usb(selector) => {
                probe_rs_rpc::probe::DebugProbeSelector::Usb(to_wire_usb_selector(selector))
            }
            probe_rs::probe::DebugProbeSelector::Tcp(address) => {
                probe_rs_rpc::probe::DebugProbeSelector::Tcp(to_wire_tcp_address(address))
            }
            probe_rs::probe::DebugProbeSelector::Unix(address) => {
                probe_rs_rpc::probe::DebugProbeSelector::Unix(to_wire_unix_address(address))
            }
            probe_rs::probe::DebugProbeSelector::Device(address) => {
                probe_rs_rpc::probe::DebugProbeSelector::Device(to_wire_device_address(address))
            }
        }
    }

    pub(crate) fn from_wire_debug_probe_selector(
        selector: probe_rs_rpc::probe::DebugProbeSelector,
    ) -> probe_rs::probe::DebugProbeSelector {
        match selector {
            probe_rs_rpc::probe::DebugProbeSelector::Usb(selector) => {
                probe_rs::probe::DebugProbeSelector::Usb(from_wire_usb_selector(selector))
            }
            probe_rs_rpc::probe::DebugProbeSelector::Tcp(address) => {
                probe_rs::probe::DebugProbeSelector::Tcp(from_wire_tcp_address(address))
            }
            probe_rs_rpc::probe::DebugProbeSelector::Unix(address) => {
                probe_rs::probe::DebugProbeSelector::Unix(from_wire_unix_address(address))
            }
            probe_rs_rpc::probe::DebugProbeSelector::Device(address) => {
                probe_rs::probe::DebugProbeSelector::Device(from_wire_device_address(address))
            }
        }
    }

    fn to_wire_usb_location(
        location: probe_rs::probe::UsbLocation,
    ) -> probe_rs_rpc::probe::UsbLocation {
        probe_rs_rpc::probe::UsbLocation {
            bus: location.bus,
            ports: location.ports,
        }
    }

    fn from_wire_usb_location(
        location: probe_rs_rpc::probe::UsbLocation,
    ) -> probe_rs::probe::UsbLocation {
        probe_rs::probe::UsbLocation {
            bus: location.bus,
            ports: location.ports,
        }
    }

    fn to_wire_usb_selector(
        selector: probe_rs::probe::UsbSelector,
    ) -> probe_rs_rpc::probe::UsbSelector {
        probe_rs_rpc::probe::UsbSelector {
            vendor_id: selector.vendor_id,
            product_id: selector.product_id,
            serial_number: selector.serial_number,
            interface: selector.interface,
            usb_location: selector.usb_location.map(to_wire_usb_location),
        }
    }

    fn from_wire_usb_selector(
        selector: probe_rs_rpc::probe::UsbSelector,
    ) -> probe_rs::probe::UsbSelector {
        probe_rs::probe::UsbSelector {
            vendor_id: selector.vendor_id,
            product_id: selector.product_id,
            serial_number: selector.serial_number,
            interface: selector.interface,
            usb_location: selector.usb_location.map(from_wire_usb_location),
        }
    }

    fn to_wire_tcp_address(
        address: probe_rs::probe::TcpAddress,
    ) -> probe_rs_rpc::probe::TcpAddress {
        probe_rs_rpc::probe::TcpAddress {
            driver: address.driver,
            address: address.address,
        }
    }

    fn from_wire_tcp_address(
        address: probe_rs_rpc::probe::TcpAddress,
    ) -> probe_rs::probe::TcpAddress {
        probe_rs::probe::TcpAddress {
            driver: address.driver,
            address: address.address,
        }
    }

    fn to_wire_unix_address(
        address: probe_rs::probe::UnixAddress,
    ) -> probe_rs_rpc::probe::UnixAddress {
        probe_rs_rpc::probe::UnixAddress {
            driver: address.driver,
            path: address.path,
        }
    }

    fn from_wire_unix_address(
        address: probe_rs_rpc::probe::UnixAddress,
    ) -> probe_rs::probe::UnixAddress {
        probe_rs::probe::UnixAddress {
            driver: address.driver,
            path: address.path,
        }
    }

    fn to_wire_device_address(
        address: probe_rs::probe::DeviceAddress,
    ) -> probe_rs_rpc::probe::DeviceAddress {
        probe_rs_rpc::probe::DeviceAddress {
            driver: address.driver,
            address: address.address,
        }
    }

    fn from_wire_device_address(
        address: probe_rs_rpc::probe::DeviceAddress,
    ) -> probe_rs::probe::DeviceAddress {
        probe_rs::probe::DeviceAddress {
            driver: address.driver,
            address: address.address,
        }
    }

    impl From<&AttachRequest> for ProbeOptions {
        fn from(request: &AttachRequest) -> Self {
            ProbeOptions {
                chip: request.chip.clone(),
                chip_description_path: None,
                protocol: request.protocol.map(from_wire_protocol),
                non_interactive: true,
                probe: None,
                speed: request.speed,
                connect_under_reset: request.connect_under_reset,
                // `open_with_retry` cycles the power.
                cycle_power: false,
                allow_erase_all: request.allow_erase_all,
                // `attach_impl` runs the wait, so that it can also retry a
                // probe that has dropped out of the probe list, and so that the
                // client can cancel it.
                attach_timeout: None,
                target_serial: false,
            }
        }
    }
}
