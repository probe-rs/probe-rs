use std::{collections::HashMap, convert::Infallible, future::Future};
use std::{ops::DerefMut, panic::AssertUnwindSafe, sync::Arc, time::Duration};

use crate::rpc::debug_state::ServerDebugState;
use crate::rpc::functions::file::{append_temp_file, create_temp_file, remove_temp_file};
use crate::rpc::probe_broker::{ProbeBroker, ProbeLease};
use crate::rpc::{
    ConnectionState, HostReplies, Key, ObjectMarker, Session, SessionState, SharedTargetSerial,
    functions::{
        breakpoints::{resolve_source_breakpoints, resolve_source_locations},
        chip::{chip_info, list_families, load_chip_family},
        core_dump::core_dump_default,
        core_ops::{
            core_clear_hw_bps, core_dump, core_enable_vc, core_halt, core_handle_semihosting,
            core_metadata, core_read_registers, core_run, core_set_hw_bps, core_status, core_step,
            core_write_reg,
        },
        cores::{cores_status, halt_cores, resume_cores},
        debug_vars::{
            clear_core_debug_state, evaluate as debug_evaluate, load_svd as debug_load_svd,
            scopes as debug_scopes, set_variable as debug_set_variable,
            variables as debug_variables,
        },
        disassemble::disassemble as disassemble_handler,
        flash::{
            boot, build, erase_all, erase_range, flash, load_region, new_flash_loader, verify,
        },
        info::{target_info, target_metadata},
        memory::{read_bytes, read_memory, write_bytes, write_memory},
        monitor::{monitor, write_serial},
        probe::{attach, list_probes, select_probe},
        reset::{reset, reset_and_halt, reset_target},
        rtt_client::{
            clean_up_rtt, clear_rtt_control_block, create_rtt_client, get_rtt_channels,
            poll_rtt_up, write_rtt_down,
        },
        stack_trace::{load_debug_info, take_rich_stack_trace, take_stack_trace},
        test::{list_tests, run_test, test_kickoff},
    },
};
use crate::util::probe_config::ConfiguredLister;
use probe_rs_rpc::host_calls::HostReply;
use probe_rs_rpc::transport::{
    MAX_REQUEST_LEN,
    memory::{WireRx, WireTx},
};
use probe_rs_rpc::{file::FileAccess, memory::ReadLimit};

use anyhow::anyhow;
use futures_util::FutureExt;
use postcard_rpc::Topic;
use postcard_rpc::header::{VarHeader, VarSeq};
use postcard_rpc::server::{
    Dispatch, Sender as PostcardSender, Server, SpawnContext, WireRxErrorKind,
};
use postcard_schema::Schema;
use probe_rs::config::Registry;
use probe_rs::integration::ProbeLister;
use probe_rs::probe::list::Lister;
use probe_rs::probe::list::{AllProbesLister, ProbeListItem};
use probe_rs::probe::{
    DebugProbeError, DebugProbeInfo, DebugProbeSelector, Probe, ProbeCreationError, ProbeTransport,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{
    Mutex,
    mpsc::{Receiver, Sender, channel},
};
use tokio_util::sync::CancellationToken;

pub mod breakpoints;
pub mod chip;
pub mod core_dump;
pub mod core_ops;
pub mod cores;
pub mod debug_vars;
pub mod disassemble;
pub mod file;
pub mod flash;
pub mod info;
pub mod memory;
pub mod monitor;
pub mod probe;
pub mod reset;
pub mod rtt_client;
pub mod stack_trace;
pub mod test;
pub mod write_queue;

#[derive(Clone)]
pub struct RpcSpawnContext {
    state: ConnectionState,
    sender: PostcardSender<WireTxImpl>,
    probe_broker: Arc<ProbeBroker>,
    lister: Arc<dyn ProbeLister + Send + Sync>,
    host_files: HostFiles,
    probe_time_limit: Option<ProbeTimeLimit>,
}

/// Limits how long a connection keeps a probe that another client asks for.
#[derive(Clone)]
struct ProbeTimeLimit {
    max: Duration,
    /// Receives the probe whose time is over.
    expired: Sender<DebugProbeSelector>,
}

pub(crate) trait MultiTopicWriter {
    type Sender: Send + 'static;
    type Publisher: MultiTopicPublisher;

    fn create() -> (Self::Sender, Self::Publisher);
}

impl<T> MultiTopicWriter for T
where
    T: Topic,
    T::Message: Serialize + Sized + Send + 'static,
{
    type Sender = Sender<T::Message>;
    type Publisher = TopicPublisher<T>;

    fn create() -> (Self::Sender, Self::Publisher) {
        let (tx, rx) = channel::<T::Message>(256);
        (tx, TopicPublisher { rx })
    }
}

pub(crate) trait MultiTopicPublisher {
    async fn publish(self, sender: &PostcardSender<WireTxImpl>);
}

pub(crate) struct TopicPublisher<T>
where
    T: Topic,
    T::Message: Serialize + Sized + Send + 'static,
{
    rx: Receiver<T::Message>,
}

impl<T> MultiTopicPublisher for TopicPublisher<T>
where
    T: Topic,
    T::Message: Serialize + Sized + Send + 'static,
{
    async fn publish(mut self, sender: &PostcardSender<WireTxImpl>) {
        // Run until the task drops its sender, also after a cancel, so that its last events reach
        // the client.
        while let Some(event) = self.rx.recv().await {
            if sender.publish::<T>(VarSeq::Seq2(0), &event).await.is_err() {
                tracing::debug!("Client is gone, dropping the events of {}", T::PATH);
                break;
            }
        }
    }
}

impl RpcSpawnContext {
    fn session_blocking(
        &self,
        sessid: Key<Session>,
    ) -> impl DerefMut<Target = probe_rs::Session> + use<> {
        self.shared_session(sessid).session_blocking()
    }

    fn shared_session(&self, sessid: Key<Session>) -> SessionState<'_> {
        self.state.shared_session(sessid)
    }

    pub fn object_mut_blocking<M: ObjectMarker>(
        &self,
        key: Key<M>,
    ) -> impl DerefMut<Target = M::Object> + Send + use<M> {
        self.state.object_mut_blocking(key)
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.state.token.clone()
    }

    /// Returns the serial port to the target of a session.
    pub fn target_serial(&self, sid: Key<Session>) -> Option<SharedTargetSerial> {
        self.state.target_serial(sid)
    }

    pub(crate) fn registry_blocking(&self) -> impl DerefMut<Target = Registry> + Send + use<> {
        self.state.registry.clone().blocking_lock_owned()
    }

    pub(crate) async fn registry(&self) -> impl DerefMut<Target = Registry> + Send + use<> {
        self.state.registry.clone().lock_owned().await
    }

    pub(crate) fn probe_broker(&self) -> &Arc<ProbeBroker> {
        &self.probe_broker
    }

    pub(crate) fn lister(&self) -> Lister {
        Lister::with_lister(Box::new(ArcLister(self.lister.clone())))
    }

    /// Returns the replies to host calls, if the call uses them.
    pub(crate) fn host_replies(&self, host_calls: bool) -> anyhow::Result<Option<HostReplies>> {
        host_calls.then(|| self.state.host_replies()).transpose()
    }

    /// Waits until the probe is free, then takes it for at most the time limit of the client.
    pub(crate) async fn acquire_probe(&self, probe: &DebugProbeInfo) -> ProbeLease {
        let mut lease = self.probe_broker.acquire(probe).await;
        if let Some(limit) = &self.probe_time_limit {
            let expired = limit.expired.clone();
            let selector = DebugProbeSelector::from(probe);
            // A full channel already ends the connection.
            lease.set_time_limit(limit.max, move || _ = expired.try_send(selector));
        }
        lease
    }

    pub(crate) async fn set_session(
        &self,
        session: probe_rs::Session,
        target_serial: Option<SharedTargetSerial>,
        lease: ProbeLease,
    ) -> Key<Session> {
        self.state.set_session(session, target_serial, lease).await
    }

    pub async fn run_blocking<T, F, REQ, RESP>(&mut self, request: REQ, task: F) -> RESP
    where
        T: MultiTopicWriter,
        F: FnOnce(RpcSpawnContext, REQ, T::Sender) -> RESP,
        F: Send + 'static,
        REQ: Send + 'static,
        RESP: Send + 'static,
    {
        let (sender, publisher) = T::create();

        let ctx = self.clone();
        let blocking = tokio::task::spawn_blocking(move || task(ctx, request, sender));

        // The publisher returns once the task has dropped its sender, so the events the task
        // sent are all published before its response.
        let (_, response) = tokio::join!(publisher.publish(&self.sender), blocking);
        response.unwrap()
    }
}

/// Lists the probes that a client may use, also those that other clients use.
#[derive(Debug)]
pub struct LimitedLister {
    all_probes: AllProbesLister,
    probe_access: ProbeAccess,
    probe_broker: Arc<ProbeBroker>,
}

impl LimitedLister {
    pub fn new(probe_access: ProbeAccess, probe_broker: Arc<ProbeBroker>) -> Self {
        Self {
            all_probes: AllProbesLister::new(),
            probe_access,
            probe_broker,
        }
    }
}

/// Adds those of `in_use` that `selector` selects and that dropped out of `probes`.
fn add_probes_in_use(
    probes: &mut Vec<ProbeListItem>,
    in_use: Vec<DebugProbeInfo>,
    selector: Option<&DebugProbeSelector>,
) {
    for probe in in_use {
        let port = probe.debug_port();
        let is_listed = probes.iter().any(|item| {
            let listed = item.info.debug_port();
            // A driver that lists only its default channel leaves out the others on purpose.
            listed == port || (is_default_channel(&item.info) && listed.same_probe(&port))
        });
        if !is_listed && selector.is_none_or(|selector| selector.matches_probe(&probe)) {
            probes.push(ProbeListItem::accessible(probe));
        }
    }
}

/// Whether `probe` is the channel that its driver opens if the selector names none.
fn is_default_channel(probe: &DebugProbeInfo) -> bool {
    let ProbeTransport::Usb(usb) = &probe.transport else {
        return false;
    };
    usb.interface.is_none() && usb.target_interface.is_some()
}

impl ProbeLister for LimitedLister {
    fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
        if !self.probe_access.allows(selector) {
            return Err(DebugProbeError::ProbeCouldNotBeCreated(
                ProbeCreationError::CouldNotOpen,
            ));
        }
        self.all_probes.open(selector)
    }

    fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
        let mut probes = self.all_probes.list_with_access(selector);
        add_probes_in_use(&mut probes, self.probe_broker.probes_in_use(), selector);
        probes.retain(|item| {
            self.probe_access
                .allows(&DebugProbeSelector::from(&item.info))
        });
        probes
    }
}

/// The probes that a client may use.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProbeAccess {
    /// Every probe, also probes at an address that the client chooses. Only for trusted clients.
    All,
    /// Only the probes that these entries cover.
    Allow(Vec<AllowEntry>),
}

impl ProbeAccess {
    /// Whether the access list lets clients use the probe that `selector` selects. An entry
    /// covers a probe as a selector would select it: `VID:PID` every serial number of that
    /// probe, and each other selector the one probe that it names. `SCHEME://*` covers every
    /// selector of the scheme.
    pub(crate) fn allows(&self, selector: &DebugProbeSelector) -> bool {
        match self {
            ProbeAccess::All => true,
            ProbeAccess::Allow(allow) => allow.iter().any(|entry| entry.covers(selector)),
        }
    }
}

/// An entry of an `allow` list: a probe selector, or `SCHEME://*` for every selector of a scheme.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) enum AllowEntry {
    /// `usb://*`
    AnyUsb,
    /// `tcp://*`
    AnyTcp,
    /// `unix://*`
    AnyUnix,
    /// `dev://*`
    AnyDevice,
    Selector(DebugProbeSelector),
}

impl AllowEntry {
    /// Whether the entry covers every probe that `selector` selects.
    fn covers(&self, selector: &DebugProbeSelector) -> bool {
        match self {
            AllowEntry::AnyUsb => matches!(selector, DebugProbeSelector::Usb(_)),
            AllowEntry::AnyTcp => matches!(selector, DebugProbeSelector::Tcp(_)),
            AllowEntry::AnyUnix => matches!(selector, DebugProbeSelector::Unix(_)),
            AllowEntry::AnyDevice => matches!(selector, DebugProbeSelector::Device(_)),
            AllowEntry::Selector(entry) => entry.matches_selector(selector),
        }
    }
}

impl TryFrom<String> for AllowEntry {
    type Error = String;

    fn try_from(entry: String) -> Result<Self, Self::Error> {
        match entry.as_str() {
            "usb://*" => Ok(AllowEntry::AnyUsb),
            "tcp://*" => Ok(AllowEntry::AnyTcp),
            "unix://*" => Ok(AllowEntry::AnyUnix),
            "dev://*" => Ok(AllowEntry::AnyDevice),
            // As a selector, `dev://sifli@*` would silently cover nothing.
            pattern if pattern.contains('*') => Err(format!(
                "`{pattern}` is not supported: `*` can only stand for a whole scheme, as in `usb://*`"
            )),
            selector => match selector.parse() {
                Ok(selector) => Ok(AllowEntry::Selector(selector)),
                Err(error) => Err(format!("`{selector}`: {error}")),
            },
        }
    }
}

impl From<AllowEntry> for String {
    fn from(entry: AllowEntry) -> Self {
        match entry {
            AllowEntry::AnyUsb => "usb://*".to_owned(),
            AllowEntry::AnyTcp => "tcp://*".to_owned(),
            AllowEntry::AnyUnix => "unix://*".to_owned(),
            AllowEntry::AnyDevice => "dev://*".to_owned(),
            AllowEntry::Selector(selector) => selector.to_string(),
        }
    }
}

/// Access to the files of the server host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostFiles {
    /// The server runs in the client process, so its files are the files of the client.
    Allow,
    /// The server accepts connections from other processes. A client must not access its files.
    /// It can use only the files that it uploaded.
    Deny,
}

pub struct RpcContext {
    /// State associated with a single connection.
    state: ConnectionState,
    sender: Option<PostcardSender<WireTxImpl>>,
    /// Probe lister shared with the dispatch handlers. Stored as
    /// `Arc<dyn ProbeLister + Send + Sync>` so [`RpcContext`] stays
    /// `Send + Sync` (the server future is driven via `tokio::spawn`).
    /// [`RpcContext::lister`] repackages it as an owned [`Lister`] per call.
    lister: Arc<dyn ProbeLister + Send + Sync>,
    probe_broker: Arc<ProbeBroker>,
    host_files: HostFiles,
    max_read_size: u64,
    max_upload_size: u64,
    max_uploads: usize,
    probe_time_limit: Option<ProbeTimeLimit>,
}

fn check_file_access(state: &ConnectionState, host_files: HostFiles, path: &str) -> RpcResult<()> {
    if host_files == HostFiles::Allow || state.is_upload(path) {
        Ok(())
    } else {
        Err(RpcError::from(format!(
            "This server opens only files that the client uploaded, and not {path}"
        )))
    }
}

impl FileAccess for RpcContext {
    fn check(&self, path: &str) -> RpcResult<()> {
        check_file_access(&self.state, self.host_files, path)
    }
}

impl ReadLimit for RpcContext {
    fn check_read_size(&self, size: u64) -> RpcResult<()> {
        if size <= self.max_read_size {
            Ok(())
        } else {
            Err(RpcError::from(format!(
                "The request needs {size} bytes, but the `max_read_size` of the server is {} bytes",
                self.max_read_size
            )))
        }
    }
}

impl FileAccess for RpcSpawnContext {
    fn check(&self, path: &str) -> RpcResult<()> {
        check_file_access(&self.state, self.host_files, path)
    }
}

/// Shim that lets a [`Lister`] own a reference to the shared
/// `Arc<dyn ProbeLister + Send + Sync>` stored in [`RpcContext`].
#[derive(Debug)]
struct ArcLister(Arc<dyn ProbeLister + Send + Sync>);

impl ProbeLister for ArcLister {
    fn open(&self, selector: &DebugProbeSelector) -> Result<Probe, DebugProbeError> {
        self.0.open(selector)
    }
    fn list_with_access(&self, selector: Option<&DebugProbeSelector>) -> Vec<ProbeListItem> {
        self.0.list_with_access(selector)
    }
}

impl SpawnContext for RpcContext {
    type SpawnCtxt = RpcSpawnContext;

    fn spawn_ctxt(&mut self) -> Self::SpawnCtxt {
        RpcSpawnContext {
            state: self.state.clone(),
            sender: self.sender.clone().unwrap(),
            probe_broker: self.probe_broker.clone(),
            lister: self.lister.clone(),
            host_files: self.host_files,
            probe_time_limit: self.probe_time_limit.clone(),
        }
    }
}

impl Drop for RpcContext {
    fn drop(&mut self) {
        // The connection is gone. Stop its requests, so that they release the session and the
        // probe lease.
        self.state.token.cancel();
    }
}

impl RpcContext {
    /// Build a context with a custom probe lister, bypassing the
    /// [`ProbeAccess`] filtering applied by [`LimitedLister`]. Used by tests
    /// that drive the in-process RPC server with a `FakeProbe`.
    pub fn with_lister(
        lister: Arc<dyn ProbeLister + Send + Sync>,
        probe_broker: Arc<ProbeBroker>,
        host_files: HostFiles,
    ) -> Self {
        let configs = probe_broker.probe_configs().clone();
        Self {
            state: ConnectionState::new(),
            sender: None,
            lister: Arc::new(ConfiguredLister::new(ArcLister(lister), configs)),
            probe_broker,
            host_files,
            max_read_size: u64::MAX,
            max_upload_size: u64::MAX,
            max_uploads: usize::MAX,
            probe_time_limit: None,
        }
    }

    /// Limits the memory that one request can read to `max_read_size` bytes.
    pub fn with_max_read_size(mut self, max_read_size: u64) -> Self {
        self.max_read_size = max_read_size;
        self
    }

    /// Limits the uploaded files that the client can have on the server at a time to
    /// `max_upload_size` bytes in total.
    pub fn with_max_upload_size(mut self, max_upload_size: u64) -> Self {
        self.max_upload_size = max_upload_size;
        self
    }

    /// Limits the uploaded files that the client can have on the server at a time to
    /// `max_uploads` files.
    pub fn with_max_uploads(mut self, max_uploads: usize) -> Self {
        self.max_uploads = max_uploads;
        self
    }

    /// Sends the selector of a probe to `expired` when the client has kept it for `max`, and
    /// another client asks for it.
    pub fn with_probe_time_limit(
        mut self,
        max: Option<Duration>,
        expired: Sender<DebugProbeSelector>,
    ) -> Self {
        self.probe_time_limit = max.map(|max| ProbeTimeLimit { max, expired });
        self
    }

    pub(crate) fn max_read_size(&self) -> u64 {
        self.max_read_size
    }

    pub fn set_sender(&mut self, sender: PostcardSender<WireTxImpl>) {
        self.sender = Some(sender);
    }

    pub async fn publish<T>(&self, seq_no: VarSeq, msg: &T::Message) -> anyhow::Result<()>
    where
        T: ?Sized,
        T: Topic,
        T::Message: Serialize + Schema,
    {
        self.sender
            .as_ref()
            .unwrap()
            .publish::<T>(seq_no, msg)
            .await
            .map_err(|e| anyhow!("{e:?}"))
    }

    pub async fn object_mut<M: ObjectMarker>(
        &self,
        key: Key<M>,
    ) -> impl DerefMut<Target = M::Object> + Send + use<M> {
        self.state.object_mut(key).await
    }

    pub async fn store_object<M: ObjectMarker>(&mut self, obj: M::Object) -> Key<M> {
        self.state.store_object(obj).await
    }

    pub async fn session(
        &self,
        sid: Key<Session>,
    ) -> impl DerefMut<Target = probe_rs::Session> + Send + use<> {
        self.state.session(sid).await
    }

    /// Returns the serial port to the target of a session.
    pub fn target_serial(&self, sid: Key<Session>) -> Option<SharedTargetSerial> {
        self.state.target_serial(sid)
    }

    pub fn debug_states(&self) -> DebugStatesMap {
        self.state.debug_states.clone()
    }

    /// Run `f` against the session's debug state, creating an empty state on
    /// first use. A session attached without a program binary has no DWARF,
    /// but still owns SVD and semihosting state, so the state itself always
    /// exists; only [`ServerDebugState::debug_info`] is optional.
    pub async fn with_server_debug_state<R>(
        &self,
        sessid: Key<Session>,
        f: impl FnOnce(&ServerDebugState) -> R,
    ) -> R {
        let states = self.debug_states();
        let mut guard = states.lock().await;
        f(guard.entry(sessid).or_default())
    }

    pub async fn with_server_debug_state_mut<R>(
        &self,
        sessid: Key<Session>,
        f: impl FnOnce(&mut ServerDebugState) -> R,
    ) -> R {
        let states = self.debug_states();
        let mut guard = states.lock().await;
        f(guard.entry(sessid).or_default())
    }

    pub fn lister(&self) -> Lister {
        Lister::with_lister(Box::new(ArcLister(self.lister.clone())))
    }

    pub async fn registry(&self) -> impl DerefMut<Target = Registry> + Send + use<> {
        self.state.registry.clone().lock_owned().await
    }

    pub async fn run_blocking<T, F, REQ, RESP>(&mut self, request: REQ, task: F) -> RESP
    where
        T: Topic,
        T::Message: Serialize + Schema + Sized + Send + 'static,
        F: FnOnce(RpcSpawnContext, REQ, Sender<T::Message>) -> RESP,
        F: Send + 'static,
        REQ: Send + 'static,
        RESP: Send + 'static,
    {
        self.spawn_ctxt()
            .run_blocking::<T, F, REQ, RESP>(request, task)
            .await
    }
}

async fn host_reply_handler(
    ctx: &mut RpcContext,
    _header: VarHeader,
    reply: HostReply,
    _sender: &PostcardSender<WireTxImpl>,
) {
    ctx.state.deliver_host_reply(reply);
}

async fn cancel_handler(
    ctx: &mut RpcContext,
    _header: VarHeader,
    _msg: (),
    _sender: &PostcardSender<WireTxImpl>,
) {
    // Stop all running requests. Requests that start later get a new token.
    std::mem::take(&mut ctx.state.token).cancel();
}

/// Sends the reply of a spawned handler.
pub(crate) async fn reply<E>(
    sender: &PostcardSender<WireTxImpl>,
    header: VarHeader,
    resp: &E::Response,
) where
    E: postcard_rpc::Endpoint,
    E::Response: Serialize + Schema,
{
    if sender.reply::<E>(header.seq_no, resp).await.is_err() {
        tracing::debug!("Client is gone, dropping the reply of {}", E::PATH);
    }
}

pub fn spawn_fn(
    sp: &probe_rs_rpc::TokioSpawner,
    fut: impl Future<Output = ()> + 'static + Send,
) -> Result<(), Infallible> {
    let panicked = sp.handler_panicked.clone();
    tokio::task::spawn(async move {
        // A spawned handler answers its own request. A panic drops it before it
        // replies, so the connection must end to release the client. Nothing
        // the handler touches outlives that connection.
        if AssertUnwindSafe(fut).catch_unwind().await.is_err() {
            panicked.cancel();
        }
    });
    Ok(())
}

pub(crate) type DebugStatesMap = Arc<Mutex<HashMap<Key<Session>, ServerDebugState>>>;

use probe_rs_rpc::*;

postcard_rpc::define_dispatch! {
    app: RpcApp;
    spawn_fn: spawn_fn;
    tx_impl: WireTxImpl;
    spawn_impl: TokioSpawner;
    context: RpcContext;

    endpoints: {
        list: ENDPOINT_LIST;

        | EndpointTy                | kind      | handler           |
        | ----------                | ----      | -------           |
        | ListProbesEndpoint        | blocking  | list_probes       |
        | SelectProbeEndpoint       | async     | select_probe      |
        | AttachEndpoint            | spawn     | attach            |

        | HaltCoresEndpoint                | async | halt_cores                 |
        | ResumeCoresEndpoint              | async | resume_cores               |
        | CoresStatusEndpoint              | async | cores_status               |
        | CreateRttClientEndpoint          | async | create_rtt_client          |
        | TakeStackTraceEndpoint           | async | take_stack_trace           |
        | TakeRichStackTraceEndpoint       | async | take_rich_stack_trace      |
        | LoadDebugInfoEndpoint            | async | load_debug_info            |
        | ResolveSourceBreakpointsEndpoint | async | resolve_source_breakpoints |
        | ResolveSourceLocationsEndpoint   | async | resolve_source_locations   |
        | ScopesEndpoint                   | async | debug_scopes               |
        | VariablesEndpoint                | async | debug_variables            |
        | ClearCoreDebugStateEndpoint      | async | clear_core_debug_state     |
        | LoadSvdEndpoint                  | async | debug_load_svd             |
        | EvaluateEndpoint                 | async | debug_evaluate             |
        | SetVariableEndpoint              | async | debug_set_variable         |
        | DisassembleEndpoint              | async | disassemble_handler        |
        | NewFlashLoaderEndpoint           | async | new_flash_loader           |
        | BuildEndpoint                    | async | build                      |
        | LoadRegionEndpoint               | async | load_region                |
        | FlashEndpoint                    | async | flash                      |
        | EraseAllEndpoint                 | async | erase_all                  |
        | EraseRangeEndpoint               | async | erase_range                |
        | VerifyEndpoint                   | async | verify                     |
        | BootEndpoint                     | async | boot                       |
        | MonitorEndpoint                  | spawn | monitor                    |
        | RttDownEndpoint                  | async | write_rtt_down             |
        | SerialWriteEndpoint              | async | write_serial               |
        | GetRttChannelsEndpoint           | async | get_rtt_channels           |
        | PollRttUpEndpoint                | async | poll_rtt_up                |
        | CleanUpRttEndpoint               | async | clean_up_rtt               |
        | ClearRttControlBlockEndpoint     | async | clear_rtt_control_block    |

        | ListTestsEndpoint                | spawn | list_tests                 |
        | RunTestEndpoint                  | spawn | run_test                   |
        | TestKickoffEndpoint              | async | test_kickoff               |

        | CreateTempFileEndpoint           | async | create_temp_file           |
        | TempFileDataEndpoint             | async | append_temp_file           |
        | RemoveTempFileEndpoint           | async | remove_temp_file           |

        | ListChipFamiliesEndpoint         | async | list_families              |
        | ChipInfoEndpoint                 | async | chip_info                  |
        | LoadChipFamilyEndpoint           | async | load_chip_family           |

        | TargetMetadataEndpoint           | async | target_metadata            |
        | TargetInfoEndpoint               | async | target_info                |
        | ResetCoreEndpoint                | async | reset                      |
        | ResetCoreAndHaltEndpoint         | async | reset_and_halt             |
        | ResetTargetEndpoint              | spawn | reset_target               |

        | CoreStatusEndpoint               | async | core_status                |
        | CoreHaltEndpoint                 | async | core_halt                  |
        | CoreRunEndpoint                  | async | core_run                   |
        | CoreStepEndpoint                 | async | core_step                  |
        | CoreWriteRegEndpoint             | async | core_write_reg             |
        | CoreSetHwBpsEndpoint             | async | core_set_hw_bps            |
        | CoreClearHwBpsEndpoint           | async | core_clear_hw_bps          |
        | CoreEnableVcEndpoint             | async | core_enable_vc             |
        | CoreMetadataEndpoint             | async | core_metadata              |
        | CoreReadRegistersEndpoint        | async | core_read_registers        |
        | CoreDumpEndpoint                 | async | core_dump                  |
        | CoreDumpDefaultEndpoint          | async | core_dump_default          |
        | HandleSemihostingEndpoint        | async | core_handle_semihosting    |

        | ReadMemory8Endpoint              | async | read_memory                |
        | ReadMemory16Endpoint             | async | read_memory                |
        | ReadMemory32Endpoint             | async | read_memory                |
        | ReadMemory64Endpoint             | async | read_memory                |
        | ReadBytesEndpoint                | async | read_bytes                 |

        | WriteMemory8Endpoint             | async | write_memory               |
        | WriteMemory16Endpoint            | async | write_memory               |
        | WriteMemory32Endpoint            | async | write_memory               |
        | WriteMemory64Endpoint            | async | write_memory               |
        | WriteBytesEndpoint               | async | write_bytes                |
    };
    topics_in: {
        list: TOPICS_IN_LIST;

        | TopicTy                   | kind      | handler                       |
        | ----------                | ----      | -------                       |
        | CancelTopic               | async     | cancel_handler                |
        | HostReplyTopic            | async     | host_reply_handler            |
    };
    topics_out: {
        list: TOPICS_OUT_LIST;
    };
}

pub type WireTxImpl = WireTx<Sender<Vec<u8>>>;
pub type WireRxImpl = WireRx<Receiver<Result<Vec<u8>, WireRxErrorKind>>>;

type ServerImpl = Server<WireTxImpl, WireRxImpl, Box<[u8]>, RpcApp>;
type TxChannel = Sender<Result<Vec<u8>, WireRxErrorKind>>;
type RxChannel = Receiver<Vec<u8>>;

/// Serves a single client connection.
pub struct RpcServer {
    server: ServerImpl,
    handler_panicked: CancellationToken,
}

impl RpcServer {
    /// Answers requests until the client disconnects, or until a request
    /// handler panics.
    ///
    /// A panicked handler leaves its request unanswered. Ending the connection
    /// tells the client that the request failed, instead of leaving it to wait
    /// for a reply that nobody will send.
    pub async fn run(mut self) {
        tokio::select! {
            _ = self.server.run() => {}
            _ = self.handler_panicked.cancelled() => {
                tracing::error!("A request handler panicked. Closing the connection.");
            }
        }
    }
}

impl RpcApp {
    pub fn create_server(
        depth: usize,
        probe_access: ProbeAccess,
        probe_broker: Arc<ProbeBroker>,
        host_files: HostFiles,
    ) -> (RpcServer, TxChannel, RxChannel) {
        Self::create_server_with_lister(
            depth,
            Arc::new(LimitedLister::new(probe_access, probe_broker.clone())),
            probe_broker,
            host_files,
        )
    }

    /// Like [`RpcApp::create_server`] but with a custom probe lister. Used by
    /// tests that drive the in-process RPC server with a `FakeProbe`.
    pub fn create_server_with_lister(
        depth: usize,
        lister: Arc<dyn ProbeLister + Send + Sync>,
        probe_broker: Arc<ProbeBroker>,
        host_files: HostFiles,
    ) -> (RpcServer, TxChannel, RxChannel) {
        let context = RpcContext::with_lister(lister, probe_broker, host_files);
        Self::create_server_with_context(depth, context)
    }

    pub fn create_server_with_context(
        depth: usize,
        context: RpcContext,
    ) -> (RpcServer, TxChannel, RxChannel) {
        let client_to_server = channel::<Result<Vec<u8>, WireRxErrorKind>>(depth);
        let server_to_client = channel::<Vec<u8>>(depth);

        let client_to_server_rx = WireRx::new(client_to_server.1);
        let server_to_client_tx = WireTx::new(server_to_client.0);

        let spawner = TokioSpawner::default();
        let handler_panicked = spawner.handler_panicked.clone();

        let mut dispatcher = RpcApp::new(context, spawner);
        let vkk = dispatcher.min_key_len();
        dispatcher
            .context
            .set_sender(PostcardSender::new(server_to_client_tx.clone(), vkk));

        (
            RpcServer {
                server: Server::new(
                    server_to_client_tx,
                    client_to_server_rx,
                    vec![0u8; MAX_REQUEST_LEN].into_boxed_slice(),
                    dispatcher,
                    vkk,
                ),
                handler_panicked,
            },
            client_to_server.0,
            server_to_client.1,
        )
    }
}

pub(crate) mod convert {
    use crate::util::common_options::OperationError;
    use probe_rs_rpc::{RpcError, RpcResult};

    pub(crate) fn rpc_error_anyhow(e: anyhow::Error) -> RpcError {
        format!("{e:?}").into()
    }

    pub(crate) fn rpc_error_anyhow_from<E: Into<anyhow::Error>>(e: E) -> RpcError {
        rpc_error_anyhow(e.into())
    }

    pub(crate) fn lift<T, E: Into<anyhow::Error>>(result: Result<T, E>) -> RpcResult<T> {
        result.map_err(rpc_error_anyhow_from)
    }

    pub(crate) fn rpc_error_probe_rs(e: probe_rs::Error) -> RpcError {
        rpc_error_anyhow_from(e)
    }

    pub(crate) fn rpc_error_debug(e: probe_rs_debug::DebugError) -> RpcError {
        rpc_error_anyhow_from(e)
    }

    pub(crate) fn rpc_error_flash(e: probe_rs::flashing::FlashError) -> RpcError {
        rpc_error_anyhow_from(e)
    }

    pub(crate) fn rpc_error_rtt(e: probe_rs::rtt::Error) -> RpcError {
        rpc_error_anyhow_from(e)
    }

    impl From<OperationError> for RpcError {
        fn from(e: OperationError) -> RpcError {
            rpc_error_anyhow_from(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use postcard_rpc::header::VarKeyKind;
    use probe_rs::integration::FakeProbeFactory;
    use probe_rs_rpc::{RttTopic, host_calls::HostValue, monitor::RttEvent};

    #[tokio::test]
    async fn a_probe_in_use_is_listed_only_for_clients_that_may_use_it() {
        let broker = Arc::new(ProbeBroker::new());
        let probe = DebugProbeInfo::new(
            "Mock probe",
            0x12,
            0x23,
            Some("A".to_owned()),
            &FakeProbeFactory,
            None,
            false,
        );
        let _lease = broker.acquire(&probe).await;
        let list = |access: ProbeAccess, selector: &str| {
            let lister = LimitedLister::new(access, broker.clone());
            lister.list(Some(&selector.parse().unwrap()))
        };

        assert_eq!(
            list(ProbeAccess::All, "0012:0023"),
            std::slice::from_ref(&probe)
        );
        assert!(list(ProbeAccess::All, "0012:0023:B").is_empty());
        assert!(list(ProbeAccess::Allow(Vec::new()), "0012:0023").is_empty());
    }

    #[test]
    fn a_channel_in_use_does_not_join_the_default_channel() {
        let channel = |interface, target_interface| {
            let mut probe = DebugProbeInfo::new(
                "Mock probe",
                0x12,
                0x23,
                Some("A".to_owned()),
                &FakeProbeFactory,
                interface,
                false,
            );
            let ProbeTransport::Usb(usb) = &mut probe.transport else {
                unreachable!()
            };
            usb.target_interface = Some(target_interface);
            probe
        };
        let default = channel(None, 0);
        let second = channel(Some(1), 1);

        let selector = "0012:0023".parse().unwrap();
        let mut probes = vec![ProbeListItem::accessible(default.clone())];
        add_probes_in_use(&mut probes, vec![second.clone()], Some(&selector));
        assert_eq!(probes.len(), 1);

        let selector = "0012:0023-1".parse().unwrap();
        let mut probes = Vec::new();
        add_probes_in_use(&mut probes, vec![default, second.clone()], Some(&selector));
        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].info, second);
    }

    #[test]
    fn access_lists_cover_probes_as_selectors_do() {
        let selector = |s: &str| s.parse::<DebugProbeSelector>().unwrap();

        let allow = ProbeAccess::Allow(vec![
            AllowEntry::Selector(selector("0483:3748")),
            AllowEntry::Selector(selector("tcp://cmsis-dap@host:4441")),
            AllowEntry::Selector(selector("dev://spidev@/dev/spidev0.0")),
            AllowEntry::Selector(selector("0403:6010-1")),
        ]);
        assert!(allow.allows(&selector("0483:3748:ABC")));
        assert!(!allow.allows(&selector("0483:374b:ABC")));
        assert!(allow.allows(&selector("tcp://cmsis-dap@host:4441")));
        assert!(!allow.allows(&selector("tcp://xvc@host:4441")));
        assert!(allow.allows(&selector("dev://spidev@/dev/spidev0.0")));
        assert!(!allow.allows(&selector("dev://spidev@/dev/spidev0.1")));
        assert!(allow.allows(&selector("0403:6010-1:A")));
        assert!(!allow.allows(&selector("0403:6010:A")));
    }

    #[test]
    fn a_scheme_wildcard_covers_only_its_scheme() {
        let schemes = [
            ("usb://*", "0483:3748:ABC"),
            ("tcp://*", "tcp://cmsis-dap@host:4441"),
            ("unix://*", "unix://glasgow@/run/glasgow.sock"),
            ("dev://*", "dev://spidev@/dev/spidev0.0"),
        ];

        for (wildcard, _) in schemes {
            let entry = AllowEntry::try_from(wildcard.to_owned()).unwrap();
            assert_eq!(String::from(entry.clone()), wildcard);

            let access = ProbeAccess::Allow(vec![entry]);
            for (scheme, selector) in schemes {
                let allowed = access.allows(&selector.parse().unwrap());
                assert_eq!(allowed, scheme == wildcard, "{wildcard} and {selector}");
            }
        }
    }

    #[test]
    fn a_wildcard_stands_only_for_a_whole_scheme() {
        for entry in [
            "*",
            "usb://0483:*",
            "0483:3748:*",
            "dev://sifli@*",
            "tcp://*@host",
        ] {
            assert!(AllowEntry::try_from(entry.to_owned()).is_err(), "{entry}");
        }
        assert!("usb://*".parse::<DebugProbeSelector>().is_err());
    }

    #[tokio::test]
    async fn run_blocking_publishes_every_event_before_it_returns() {
        const EVENTS: usize = 16;

        // A wire that holds a single frame keeps the publisher behind the task.
        let (wire_tx, mut wire_rx) = channel::<Vec<u8>>(1);
        let frames = tokio::spawn(async move {
            let mut frames = 0;
            while wire_rx.recv().await.is_some() {
                frames += 1;
            }
            frames
        });

        let mut ctx = RpcSpawnContext {
            state: ConnectionState::new(),
            sender: PostcardSender::new(WireTx::new(wire_tx), VarKeyKind::Key4),
            probe_broker: Arc::new(ProbeBroker::new()),
            lister: Arc::new(LimitedLister::new(ProbeAccess::All, Arc::default())),
            host_files: HostFiles::Allow,
            probe_time_limit: None,
        };

        ctx.run_blocking::<RttTopic, _, _, _>((), |_, (), sender| {
            for _ in 0..EVENTS {
                let event = RttEvent::Output {
                    channel: 0,
                    bytes: vec![0],
                };
                sender.blocking_send(event).unwrap();
            }
        })
        .await;

        drop(ctx);
        assert_eq!(frames.await.unwrap(), EVENTS);
    }

    #[test]
    fn remote_server_opens_only_uploads() {
        let state = ConnectionState::new();
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().display().to_string();
        state.add_upload(file, 1).unwrap();

        assert!(check_file_access(&state, HostFiles::Deny, &path).is_ok());
        assert!(check_file_access(&state, HostFiles::Deny, "/etc/passwd").is_err());
        assert!(check_file_access(&state, HostFiles::Allow, "/etc/passwd").is_ok());
    }

    #[test]
    fn a_connection_has_a_limited_number_of_uploads() {
        const MAX_UPLOADS: usize = 4;

        let state = ConnectionState::new();
        let upload = || state.add_upload(tempfile::NamedTempFile::new().unwrap(), MAX_UPLOADS);

        let first = upload().unwrap();
        for _ in 1..MAX_UPLOADS {
            upload().unwrap();
        }
        assert!(upload().is_err());

        state.remove_upload(first).unwrap();
        assert!(upload().is_ok());
    }

    #[cfg(feature = "remote")]
    mod uploads {
        use super::*;
        use postcard_rpc::{
            Endpoint,
            header::{VarHeader, VarKey, VarSeq},
        };
        use probe_rs_rpc::{
            Key, ListChipFamiliesEndpoint,
            debug_vars::LoadSvdRequest,
            file::{AppendFileRequest, RemoveFileRequest, ServerPath, TempFile},
            flash::BuildRequest,
            format::FormatOptions,
            stack_trace::{LoadDebugInfoRequest, TakeStackTraceRequest},
        };

        fn remote_context() -> RpcContext {
            RpcContext::with_lister(
                Arc::new(LimitedLister::new(ProbeAccess::All, Arc::default())),
                Arc::new(ProbeBroker::new()),
                HostFiles::Deny,
            )
        }

        fn header() -> VarHeader {
            VarHeader {
                key: VarKey::Key8(ListChipFamiliesEndpoint::REQ_KEY),
                seq_no: VarSeq::Seq4(0),
            }
        }

        fn is_refused<T>(result: RpcResult<T>) -> bool {
            result.is_err_and(|error| error.to_string().contains("only files that the client"))
        }

        async fn upload(ctx: &mut RpcContext) -> ServerPath {
            ServerPath::new(
                file::create_temp_file(ctx, header(), ())
                    .await
                    .unwrap()
                    .path,
            )
        }

        fn load_debug_info_request(path: ServerPath) -> LoadDebugInfoRequest {
            LoadDebugInfoRequest {
                sessid: Key::new(),
                path,
            }
        }

        #[tokio::test]
        async fn a_connection_opens_its_own_uploads() {
            let mut ctx = remote_context();
            let path = upload(&mut ctx).await;

            // The empty upload is opened, and then fails to parse.
            let result =
                stack_trace::load_debug_info(&mut ctx, header(), load_debug_info_request(path))
                    .await;
            assert!(result.is_err());
            assert!(!is_refused(result));
        }

        /// Loads debug info that decompresses to `size` bytes, with a read limit of 1 KiB.
        async fn load_debug_info_decompressing_to(size: u32) -> RpcResult<()> {
            let mut ctx = remote_context().with_max_read_size(1024);
            let TempFile { path, key } = file::create_temp_file(&mut ctx, header(), ())
                .await
                .unwrap();
            let data = stack_trace::tests::elf_with_compressed_section(size);
            file::append_temp_file(&mut ctx, header(), AppendFileRequest { data, key })
                .await
                .unwrap();

            let load = load_debug_info_request(ServerPath::new(path));
            stack_trace::load_debug_info(&mut ctx, header(), load).await
        }

        #[tokio::test]
        async fn debug_info_that_decompresses_past_the_read_limit_is_refused() {
            let result = load_debug_info_decompressing_to(1025).await;

            assert!(result.is_err_and(|error| error.to_string().contains("max_read_size")));
        }

        #[tokio::test]
        async fn debug_info_that_decompresses_to_the_read_limit_loads() {
            assert!(load_debug_info_decompressing_to(1024).await.is_ok());
        }

        #[tokio::test]
        async fn a_removed_upload_is_refused() {
            let mut ctx = remote_context();
            let TempFile { path, key } = file::create_temp_file(&mut ctx, header(), ())
                .await
                .unwrap();
            file::remove_temp_file(&mut ctx, header(), RemoveFileRequest { key })
                .await
                .unwrap();

            let load = load_debug_info_request(ServerPath::new(path));
            assert!(is_refused(
                stack_trace::load_debug_info(&mut ctx, header(), load).await
            ));
            let append = AppendFileRequest { data: vec![0], key };
            assert!(
                file::append_temp_file(&mut ctx, header(), append)
                    .await
                    .is_err()
            );
            assert!(
                file::remove_temp_file(&mut ctx, header(), RemoveFileRequest { key })
                    .await
                    .is_err()
            );
        }

        #[tokio::test]
        async fn a_connection_cannot_open_other_files() {
            let mut ctx = remote_context();
            let path = upload(&mut remote_context()).await;

            let result =
                stack_trace::load_debug_info(&mut ctx, header(), load_debug_info_request(path))
                    .await;
            assert!(is_refused(result));
        }

        #[tokio::test]
        async fn every_endpoint_that_opens_a_file_checks_it() {
            let mut ctx = remote_context();
            let own = upload(&mut ctx).await;
            let other = upload(&mut remote_context()).await;

            let stack_trace = TakeStackTraceRequest {
                sessid: Key::new(),
                path: other.clone(),
                stack_frame_limit: 1,
            };
            assert!(is_refused(
                stack_trace::take_stack_trace(&mut ctx, header(), stack_trace).await
            ));

            let svd = LoadSvdRequest {
                sessid: Key::new(),
                core: 0,
                path: Some(other.clone()),
            };
            assert!(is_refused(
                debug_vars::load_svd(&mut ctx, header(), svd).await
            ));

            let build = |path: &ServerPath,
                         idf_bootloader: Option<&ServerPath>,
                         idf_partition_table: Option<&ServerPath>| {
                let mut format = FormatOptions::default();
                format.idf_options.idf_bootloader = idf_bootloader.cloned();
                format.idf_options.idf_partition_table = idf_partition_table.cloned();
                BuildRequest {
                    sessid: Key::new(),
                    path: path.clone(),
                    format,
                    image_target: None,
                    read_flasher_rtt: false,
                    rtt_client: None,
                }
            };
            for request in [
                build(&other, None, None),
                build(&own, Some(&other), None),
                build(&own, None, Some(&other)),
            ] {
                assert!(is_refused(flash::build(&mut ctx, header(), request).await));
            }
        }
    }

    #[test]
    fn one_call_at_a_time_gets_the_host_replies() {
        let state = ConnectionState::new();

        let first = state.host_replies().unwrap();
        let old_id = first.next_id();
        assert!(state.host_replies().is_err());
        drop(first);

        let second = state.host_replies().unwrap();
        let id = second.next_id();
        assert_ne!(id, old_id);
        state.deliver_host_reply(HostReply {
            id,
            result: Ok(HostValue::Done),
        });
        assert_eq!(second.receiver().try_recv().unwrap().id, id);
    }

    /// The client can go away while a task publishes events. The server must
    /// not panic.
    #[tokio::test]
    async fn run_blocking_survives_a_closed_connection() {
        let (wire_tx, wire_rx) = channel::<Vec<u8>>(1);
        drop(wire_rx);

        let mut ctx = RpcSpawnContext {
            state: ConnectionState::new(),
            sender: PostcardSender::new(WireTx::new(wire_tx), VarKeyKind::Key4),
            probe_broker: Arc::new(ProbeBroker::new()),
            lister: Arc::new(LimitedLister::new(ProbeAccess::All, Arc::default())),
            host_files: HostFiles::Allow,
            probe_time_limit: None,
        };
        let result = tokio::spawn(async move {
            ctx.run_blocking::<RttTopic, _, _, _>((), |_, (), sender| {
                let event = RttEvent::Output {
                    channel: 0,
                    bytes: vec![0],
                };
                _ = sender.blocking_send(event);
            })
            .await
        })
        .await;

        assert!(result.is_ok(), "run_blocking panicked");
    }

    /// A task can send events after a cancel, for example the RTT output of
    /// its last poll. The publisher must forward them.
    #[tokio::test]
    async fn run_blocking_publishes_events_sent_after_a_cancel() {
        let (wire_tx, mut wire_rx) = channel::<Vec<u8>>(16);
        let frames = tokio::spawn(async move {
            let mut frames = 0;
            while wire_rx.recv().await.is_some() {
                frames += 1;
            }
            frames
        });

        let mut ctx = RpcSpawnContext {
            state: ConnectionState::new(),
            sender: PostcardSender::new(WireTx::new(wire_tx), VarKeyKind::Key4),
            probe_broker: Arc::new(ProbeBroker::new()),
            lister: Arc::new(LimitedLister::new(ProbeAccess::All, Arc::default())),
            host_files: HostFiles::Allow,
            probe_time_limit: None,
        };
        let token = ctx.cancellation_token();

        let sent = ctx
            .run_blocking::<RttTopic, _, _, _>((), move |_, (), sender| {
                token.cancel();
                // Give the publisher time to see the cancel.
                std::thread::sleep(std::time::Duration::from_millis(100));
                let event = RttEvent::Output {
                    channel: 0,
                    bytes: vec![0],
                };
                sender.blocking_send(event).is_ok()
            })
            .await;

        drop(ctx);
        assert!(sent, "the publisher stopped at the cancel");
        assert_eq!(frames.await.unwrap(), 1);
    }
}
