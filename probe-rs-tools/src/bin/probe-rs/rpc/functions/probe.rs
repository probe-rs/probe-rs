use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use postcard_rpc::{header::VarHeader, server::Sender};
use probe_rs::config::TargetSelector;
use probe_rs::meta::ImageChip;
use probe_rs::probe::{DebugProbeInfo, DebugProbeSelector, Probe, ProbeTransport};
use probe_rs_rpc::file::ServerPath;
use probe_rs_rpc::probe::{
    AttachRequest, AttachResult, ListProbesResponse, ProbeList, SelectProbeRequest,
    SelectProbeResponse, SelectProbeResult, WireProtocol,
};

use crate::rpc::SharedTargetSerial;
use crate::rpc::functions::{HostFiles, RpcContext, RpcSpawnContext, WireTxImpl, convert::lift};
use crate::rpc::probe_lock::{LockScope, ProbeLock};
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
    let devices = ctx.devices().find(&query);
    let mut entries = convert::to_wire_probe_entries(&devices);
    match devices.len() {
        0 => Err(ctx.devices().not_found(&query).into()),
        1 => Ok(SelectProbeResult::Success(entries.swap_remove(0))),
        _ => Ok(SelectProbeResult::MultipleProbes(entries)),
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
        Ok((session, lock)) => {
            let target_serial = target_serial.get().cloned().flatten();
            AttachResult::Success(ctx.set_session(*session, target_serial, lock).await)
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

/// The result of [`open_with_retry`].
pub(super) enum OpenResult<T> {
    /// The attempt opened the probe. The lock keeps it for the caller.
    Opened(T, ProbeLock),
    /// Another user kept the probe for the whole wait.
    InUse,
    /// The last attempt failed.
    Failed(Box<OperationError>),
    /// The probe was not in the probe list at the last attempt.
    Gone,
}

impl<T> OpenResult<T> {
    /// Returns the opened value, or the failure as an [`AttachResult`].
    pub(super) fn into_opened<S>(self) -> Result<(T, ProbeLock), AttachResult<S>> {
        match self {
            OpenResult::Opened(value, lock) => Ok((value, lock)),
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

/// How long a probe can take to enumerate and to get access from udev. [`open_with_retry`] waits at
/// least this long after a power cycle.
const ENUMERATION_WAIT: Duration = Duration::from_secs(10);

/// How long a power cycle turns the USB port off.
const POWER_OFF_TIME: Duration = Duration::from_secs(1);

/// Finds and locks the device of `query`, then runs `attempt` until it opens the probe, the
/// probe fails for good, or the wait of `options` runs out. `operation` names the operation in the
/// error when the request is cancelled.
pub(super) async fn open_with_retry<T: Send + 'static>(
    ctx: &RpcSpawnContext,
    query: DeviceQuery,
    options: OpenOptions,
    operation: &str,
    attempt: impl Fn(&Device) -> RpcResult<Result<T, OpenFailure>> + Send + Sync + 'static,
) -> RpcResult<OpenResult<T>> {
    let mut target = None;
    let mut retry = Retry {
        operation,
        wait_for_probe: options.wait_for_probe,
        wait_for_access: Duration::ZERO,
    };
    if options.cycle_power {
        if !ctx.cycle_power_allowed() {
            return Err("The server does not allow you to cycle the power of a probe.".into());
        }
        let start = Instant::now();
        let cycle_power = |device: &Device| {
            let selector = DebugProbeSelector::from(device.probe());
            let result = power_cycle(selector, POWER_OFF_TIME);
            lift(result.context("Failed to cycle the power of the probe"))?;
            Ok(Ok(device.target()))
        };
        let cycled = retry
            .run(ctx, &query, None, LockScope::Probe, cycle_power)
            .await?;
        // Another probe must not take its place while it is away.
        target = match cycled {
            OpenResult::Opened(target, _) => Some(target),
            OpenResult::InUse => return Ok(OpenResult::InUse),
            OpenResult::Failed(error) => return Ok(OpenResult::Failed(error)),
            OpenResult::Gone => return Ok(OpenResult::Gone),
        };
        let remaining = options.wait_for_probe.saturating_sub(start.elapsed());
        retry.wait_for_probe = remaining.max(ENUMERATION_WAIT);
        retry.wait_for_access = ENUMERATION_WAIT;
    }
    retry
        .run(ctx, &query, target.as_ref(), LockScope::Target, attempt)
        .await
}

struct Retry<'a> {
    /// The name of the operation in the error when the request is cancelled.
    operation: &'a str,
    wait_for_probe: Duration,
    /// How long udev can take to give access to the probe.
    wait_for_access: Duration,
}

impl Retry<'_> {
    async fn run<T: Send + 'static>(
        &self,
        ctx: &RpcSpawnContext,
        query: &DeviceQuery,
        target: Option<&DebugProbeSelector>,
        scope: LockScope,
        attempt: impl Fn(&Device) -> RpcResult<Result<T, OpenFailure>> + Send + Sync + 'static,
    ) -> RpcResult<OpenResult<T>> {
        let cancel = ctx.cancellation_token();
        let attempt = Arc::new(attempt);
        let start = Instant::now();
        // After a power cycle, the device was there before.
        let mut is_new = target.is_none();
        let mut access_deadline = start + self.wait_for_access;

        loop {
            // Only the outcome of the last attempt is reported, so that the caller
            // learns why the probe is unusable now, not why it was earlier.
            let result = open_once(ctx, query, target, scope, is_new, attempt.clone()).await?;
            is_new = false;

            let elapsed = start.elapsed();
            let done = match &result {
                OpenResult::Opened(..) => true,
                OpenResult::Failed(error) => {
                    let gets_access = Instant::now() < access_deadline && is_access_denied(error);
                    !gets_access && !probe_may_become_available(error)
                }
                OpenResult::InUse => false,
                OpenResult::Gone => {
                    // The probe enumerates when it comes back.
                    access_deadline = Instant::now() + ENUMERATION_WAIT;
                    false
                }
            };
            if done || elapsed >= self.wait_for_probe {
                return Ok(result);
            }

            tokio::select! {
                _ = tokio::time::sleep(OPEN_RETRY_INTERVAL.min(self.wait_for_probe - elapsed)) => {}
                _ = cancel.cancelled() => return Err(format!("{} cancelled", self.operation).into()),
            }
        }
    }
}

/// Makes one attempt. If `is_new`, no earlier attempt could find the device, so this fails if its
/// name is unknown.
async fn open_once<T: Send + 'static>(
    ctx: &RpcSpawnContext,
    query: &DeviceQuery,
    target: Option<&DebugProbeSelector>,
    scope: LockScope,
    is_new: bool,
    attempt: Arc<impl Fn(&Device) -> RpcResult<Result<T, OpenFailure>> + Send + Sync + 'static>,
) -> RpcResult<OpenResult<T>> {
    let Some(device) = find_device(ctx, query, target).await? else {
        let error = ctx.devices().not_found(query);
        if is_new && !probe_may_become_available(&error) {
            return Err(error.into());
        }
        return Ok(OpenResult::Gone);
    };
    if ctx.host_files != HostFiles::Allow && reaches_other_targets(device.probe()) {
        return Err(
            "The CMSIS-DAP v1 interface of this probe also reaches its other targets. Select a \
             CMSIS-DAP v2 interface."
                .into(),
        );
    }
    let Some(lock) = ctx.lock_probe(device.probe(), scope)? else {
        return Ok(OpenResult::InUse);
    };

    // The attempt runs on when the client disconnects, so it keeps the lock until then.
    let (result, lock) = tokio::task::spawn_blocking(move || (attempt(&device), lock))
        .await
        .unwrap();
    let result = match result? {
        Ok(opened) => OpenResult::Opened(opened, lock),
        Err(OpenFailure::ProbeGone) => OpenResult::Gone,
        Err(OpenFailure::Failed(error)) => OpenResult::Failed(error),
    };
    Ok(result)
}

/// Whether `probe` is the only HID interface of a probe that connects to several targets. The lock
/// does not keep its user away from the targets of the other interfaces.
fn reaches_other_targets(probe: &DebugProbeInfo) -> bool {
    matches!(
        &probe.transport,
        ProbeTransport::Usb(usb) if usb.is_hid_interface && usb.target_interface.is_some()
    )
}

/// Finds the device of `query` among the devices that the client may use. Fails if there are
/// several. After a power cycle, `target` limits the search to the same probe.
pub(super) async fn find_device(
    ctx: &RpcSpawnContext,
    query: &DeviceQuery,
    target: Option<&DebugProbeSelector>,
) -> RpcResult<Option<Device>> {
    let mut devices = tokio::task::spawn_blocking({
        let finder = ctx.devices().clone();
        let query = query.clone();
        move || finder.find(&query)
    })
    .await
    .unwrap();
    devices.retain(|device| target.is_none_or(|target| device.target() == *target));

    if devices.len() > 1 {
        return Err(OperationError::MultipleProbesFound { list: devices }.into());
    }
    Ok(devices.pop())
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
    let mut registry = ctx.registry_blocking();
    let loaded = probe_options.load(&mut registry)?;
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
    use crate::rpc::functions::{HostFiles, ProbeAccess, RpcApp};
    use crate::rpc::probe_lock::ProbeLocks;
    use crate::util::busy_lister::BusyLister;
    use figment2::Figment;
    use figment2::providers::{Format as _, Toml};
    use probe_rs::architecture::arm::FullyQualifiedApAddress;
    use probe_rs::integration::{FakeProbe, Operation, ProbeLister};
    use probe_rs::probe::{DebugProbeError, list::ProbeListItem};
    use probe_rs_rpc::probe::{DebugProbeSelector as WireSelector, DeviceQuery as WireDeviceQuery};
    use probe_rs_rpc_client::{ClientError, RpcClient, TransportError};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
            Arc::default(),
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

        assert!(matches!(result, AttachResult::Success(_)));
        assert_eq!(lister.attempts(), 3);
    }

    /// A probe that another process holds can be missing from the probe list.
    #[tokio::test]
    async fn unlisted_probe_is_retried_until_it_reappears() {
        let lister = Arc::new(busy_lister(2).hidden_while_busy());

        let result = attach(lister.clone(), Some(Duration::from_secs(30))).await;

        assert!(matches!(result, AttachResult::Success(_)));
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
            Arc::default(),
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

        // Another request for the same probe.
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

    async fn attach_with_locks(
        lister: &Arc<BusyLister>,
        locks: &ProbeLocks,
        request: AttachRequest,
    ) -> AttachResult {
        let context = RpcContext::with_lister(lister.clone(), Arc::default(), HostFiles::Allow)
            .with_probe_locks(locks.clone());
        let (server, tx, rx) = RpcApp::create_server_with_context(16, context);
        let server = tokio::spawn(server.run());
        let client = RpcClient::new_local_from_wire(tx, rx);
        let result = client.attach_probe(request).await.unwrap();
        drop(client);
        _ = server.await;
        result
    }

    #[tokio::test]
    async fn an_unknown_name_fails_without_waiting_for_the_probe() {
        let lister = Arc::new(busy_lister(0));
        let mut request = test_request(&lister, Some(Duration::from_secs(600)));
        request.probe.probe = None;
        request.probe.name = Some("typo".to_owned());

        let context = RpcContext::with_lister(lister, Arc::default(), HostFiles::Allow);
        let (server, tx, rx) = RpcApp::create_server_with_context(16, context);
        tokio::spawn(server.run());
        let client = RpcClient::new_local_from_wire(tx, rx);

        let error = client.attach_probe(request).await.err();
        let error = format!("{error:?}");
        assert!(error.contains("No device has the name 'typo'"), "{error}");
    }

    /// Drops the probe out of the list for a while after the first attempt.
    #[derive(Debug)]
    struct VanishingLister {
        probe: BusyLister,
        hidden_listings: AtomicUsize,
    }

    impl ProbeLister for VanishingLister {
        fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
            self.probe.open(selector)
        }

        fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
            // Once after the failed open, and twice for the next attempt.
            if self.probe.attempts() == 1 && self.hidden_listings.fetch_add(1, Ordering::SeqCst) < 3
            {
                return Vec::new();
            }
            self.probe.list_with_access(selector)
        }
    }

    /// The client may use the probe, but not every probe that the name stands for.
    #[tokio::test]
    async fn a_name_is_not_unknown_after_its_probe_was_found() {
        let lister = Arc::new(VanishingLister {
            probe: busy_lister(1),
            hidden_listings: AtomicUsize::new(0),
        });
        let mut request = test_request(&lister.probe, Some(Duration::from_secs(30)));
        request.probe.probe = None;
        request.probe.name = Some("board".to_owned());

        let devices = Toml::string("board.probe = \"0012:0023\"");
        let devices = Figment::from(devices).extract().unwrap();
        let allow = "0012:0023:busy_serial".to_owned().try_into().unwrap();
        let context = RpcContext::with_lister(lister.clone(), Arc::new(devices), HostFiles::Allow)
            .with_access(ProbeAccess::Allow(vec![allow]));
        let (server, tx, rx) = RpcApp::create_server_with_context(16, context);
        tokio::spawn(server.run());
        let client = RpcClient::new_local_from_wire(tx, rx);

        let result = client.attach_probe(request).await;
        assert!(matches!(result, Ok(AttachResult::Success(_))));
        assert!(lister.hidden_listings.load(Ordering::SeqCst) >= 3);
    }

    /// Lists the probe after `hidden_listings` lists, and refuses access to the first open.
    #[derive(Debug)]
    struct PluggedInLister {
        probe: BusyLister,
        hidden_listings: usize,
        listings: AtomicUsize,
        opens: AtomicUsize,
    }

    impl ProbeLister for PluggedInLister {
        fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
            if self.opens.fetch_add(1, Ordering::SeqCst) == 0 {
                let denied = std::io::ErrorKind::PermissionDenied;
                return Err(DebugProbeError::Usb(denied.into()));
            }
            self.probe.open(selector)
        }

        fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
            if self.listings.fetch_add(1, Ordering::SeqCst) < self.hidden_listings {
                return Vec::new();
            }
            self.probe.list_with_access(selector)
        }
    }

    /// udev gives access to a probe only after the probe enumerates.
    #[tokio::test]
    async fn access_is_awaited_only_for_a_probe_that_was_missing() {
        for (hidden_listings, succeeds) in [(0, false), (1, true)] {
            let lister = Arc::new(PluggedInLister {
                probe: busy_lister(0),
                hidden_listings,
                listings: AtomicUsize::new(0),
                opens: AtomicUsize::new(0),
            });
            let request = test_request(&lister.probe, Some(Duration::from_secs(600)));
            let (server, tx, rx) =
                RpcApp::create_server_with_lister(16, lister, Arc::default(), HostFiles::Allow);
            tokio::spawn(server.run());
            let client = RpcClient::new_local_from_wire(tx, rx);

            let result = client.attach_probe(request).await.unwrap();
            let attached = matches!(result, AttachResult::Success(_));
            assert_eq!(attached, succeeds, "{hidden_listings}");
        }
    }

    #[tokio::test]
    async fn another_spelling_of_the_selector_waits_for_the_same_probe() {
        let lister = Arc::new(busy_lister(0));
        let lock_dir = tempfile::tempdir().unwrap();
        let locks = ProbeLocks::new(lock_dir.path());
        let mut request = test_request(&lister, None);
        let Some(WireSelector::Usb(usb)) = &mut request.probe.probe else {
            unreachable!()
        };
        // "busy_serial" in hex.
        usb.serial_number = Some("627573795F73657269616C".to_owned());

        let lock = locks.try_lock(&lister.info, LockScope::Target).unwrap();
        assert!(lock.is_some());
        let result = attach_with_locks(&lister, &locks, request.clone()).await;
        assert!(matches!(result, AttachResult::ProbeInUse));
        assert_eq!(lister.attempts(), 0);

        let request = AttachRequest {
            wait_for_probe: Some(Duration::from_secs(600)),
            ..request
        };
        let attach = attach_with_locks(&lister, &locks, request);
        let release = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(lock);
        };
        let (result, ()) = tokio::join!(attach, release);
        assert!(matches!(result, AttachResult::Success(_)));
    }

    #[tokio::test]
    async fn a_client_keeps_the_probe_until_it_disconnects() {
        let lister = Arc::new(busy_lister(0));
        let temp_dir = tempfile::tempdir().unwrap();
        // The folder does not exist yet, as after a cleanup by the OS.
        let locks = ProbeLocks::new(temp_dir.path().join("locks"));
        let is_free = || {
            let lock = locks.try_lock(&lister.info, LockScope::Target).unwrap();
            lock.is_some()
        };
        let context = RpcContext::with_lister(lister.clone(), Arc::default(), HostFiles::Allow)
            .with_probe_locks(locks.clone());
        let (server, tx, rx) = RpcApp::create_server_with_context(16, context);
        let server = tokio::spawn(server.run());
        let client = RpcClient::new_local_from_wire(tx, rx);

        let result = client.attach_probe(test_request(&lister, None)).await;
        assert!(matches!(result, Ok(AttachResult::Success(_))));
        assert!(!is_free());

        drop(client);
        server.await.unwrap();
        assert!(is_free());
    }

    /// The server must stop the requests of a client that is gone. A request
    /// that keeps going takes the probe.
    #[tokio::test]
    async fn a_waiting_attach_stops_when_the_client_disconnects() {
        let lister = Arc::new(busy_lister(usize::MAX));
        let (server, tx, rx) = RpcApp::create_server_with_lister(
            16,
            lister.clone() as Arc<dyn ProbeLister + Send + Sync>,
            Arc::default(),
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

        // A last attempt can still run.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let attempts = lister.attempts();
        tokio::time::sleep(OPEN_RETRY_INTERVAL + Duration::from_millis(200)).await;
        assert_eq!(lister.attempts(), attempts, "the request goes on");
    }
}

pub(crate) mod convert {
    use super::{AttachRequest, Device, DeviceQuery, WireProtocol};
    use crate::util::common_options::ProbeOptions;
    use probe_rs::probe::list::{Accessibility, ProbeListItem};
    use probe_rs_rpc::probe::{CJtagActivation, DebugProbeEntry};

    /// Returns an entry for each way to open the devices.
    pub(super) fn to_wire_probe_entries(devices: &[Device]) -> Vec<DebugProbeEntry> {
        devices
            .iter()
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
