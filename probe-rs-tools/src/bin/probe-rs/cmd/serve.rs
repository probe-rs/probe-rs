//! Remote server
//!
//! The server listens for incoming websocket connections and executes commands on behalf of the
//! client. The server also provides a status webpage that shows the probes that
//! `user_defaults.access` allows.

use axum::{
    Router,
    extract::{
        ConnectInfo, State, WebSocketUpgrade,
        ws::{self, CloseFrame, WebSocket, close_code},
    },
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{any, get},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use futures_util::{SinkExt, Stream, StreamExt, stream::SplitSink};
use parking_lot::Mutex;
use probe_rs::probe::list::AllProbesLister;
use probe_rs_rpc::transport::{MAX_LOGIN_LEN, MAX_REQUEST_LEN, frame, websocket::WebsocketRx};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    time::Instant,
};
use tokio_util::bytes::{Bytes, BytesMut};

use std::{
    collections::HashMap, fmt::Write, net::IpAddr, path::PathBuf, sync::Arc, time::Duration,
};

use self::login::{LoginListener, PendingLogin};
use self::worker::{Worker, WorkerConfig};
use crate::{
    rpc::{functions::ProbeAccess, probe_lock::TimeLimit},
    util::{
        devices::{Device, DeviceFinder, DeviceQuery, Devices},
        pwr,
    },
};

mod login;
pub mod worker;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServerConfig {
    pub users: Vec<ServerUser>,
    #[serde(default)]
    pub user_defaults: UserSettings,
    pub address: Option<String>,
    pub port: Option<u16>,
    pub cycle_power: bool,
    /// The most memory that the server uses for the data that one request reads, in bytes. A
    /// disassembled instruction takes much more than its size on the target. Debug info that an
    /// uploaded file declares larger than it is, such as compressed sections, counts with the
    /// declared size. An RTT scan of all RAM reads it in pieces of this size. A client does not
    /// accept a reply larger than 256 MiB.
    pub max_read_size: Option<u64>,
    /// The most memory that one connection uses, in bytes. The server closes a connection that
    /// needs more. Memory of the USB libraries of the operating system does not count.
    pub max_memory: Option<u64>,
    /// The most disk space that the uploaded files of one connection use at a time, in bytes. The
    /// old and the new version of a changed file are both on the server for a short time.
    pub max_upload_size: Option<u64>,
    /// The most uploaded files that one connection has on the server at a time. A changed file
    /// needs a free place, because its old version is removed only after the new one is uploaded.
    pub max_uploads: Option<usize>,
    /// The most connections from one client address that wait to log in at a time. IPv6 addresses
    /// count by their /64 prefix. Connections from the loopback interface, such as those of
    /// `ssh://` clients, count only toward the total.
    pub max_waiting_logins_per_ip: Option<usize>,
    /// The addresses of reverse proxies. A connection from one of them counts for the last address
    /// in its `X-Forwarded-For` header, or only toward the total without the header. Every
    /// process that can connect from such an address can set the header.
    #[serde(default)]
    pub trusted_proxies: Vec<IpAddr>,
}

const DEFAULT_MAX_MEMORY: u64 = 1024 * 1024 * 1024;
const DEFAULT_MAX_READ_SIZE: u64 = 128 * 1024 * 1024;
const DEFAULT_MAX_UPLOAD_SIZE: u64 = 1024 * 1024 * 1024;
const DEFAULT_MAX_UPLOADS: usize = 256;
const DEFAULT_MAX_WAITING_LOGINS_PER_IP: usize = 4;
const DEFAULT_MAX_CONNECTIONS: usize = 8;
static NO_PROBES: ProbeAccess = ProbeAccess::Allow(Vec::new());

impl ServerConfig {
    #[cfg(unix)]
    pub fn socket_path(&self) -> Option<&str> {
        self.address
            .as_ref()
            .and_then(|addr| addr.strip_prefix("socket://"))
    }

    /// The configuration of the worker for a client that can use the probes in `access`.
    fn worker_config(
        &self,
        access: ProbeAccess,
        allow_cycle_power: bool,
        time_limit: Option<TimeLimit>,
        probes: &SharedProbes,
    ) -> WorkerConfig {
        WorkerConfig {
            log_file: probes.log_file.clone(),
            access,
            devices: Devices::clone(&probes.devices),
            lock_dir: probes.lock_dir.path().to_owned(),
            max_memory: self.max_memory.unwrap_or(DEFAULT_MAX_MEMORY),
            max_read_size: self.max_read_size.unwrap_or(DEFAULT_MAX_READ_SIZE),
            max_upload_size: self.max_upload_size.unwrap_or(DEFAULT_MAX_UPLOAD_SIZE),
            max_uploads: self.max_uploads.unwrap_or(DEFAULT_MAX_UPLOADS),
            allow_cycle_power,
            time_limit,
        }
    }

    /// The probes of the users without their own `access`, and of the status page.
    fn default_access(&self) -> &ProbeAccess {
        self.user_defaults.access.as_ref().unwrap_or(&NO_PROBES)
    }

    /// The probes that `user` may use.
    fn access_of<'a>(&'a self, user: &'a ServerUser) -> &'a ProbeAccess {
        user.settings
            .access
            .as_ref()
            .unwrap_or_else(|| self.default_access())
    }

    /// The most connections that `user` may have open.
    fn max_connections_of(&self, user: &ServerUser) -> usize {
        user.settings
            .max_connections
            .or(self.user_defaults.max_connections)
            .unwrap_or(DEFAULT_MAX_CONNECTIONS)
    }

    /// How long `user` may keep a probe.
    fn time_limit_of(&self, user: &ServerUser) -> Option<TimeLimit> {
        let max = user
            .settings
            .max_probe_time
            .or(self.user_defaults.max_probe_time)?;
        Some(TimeLimit {
            user: user.name.clone(),
            max: Duration::from_secs(max),
        })
    }

    fn cycle_power_allowed_for(&self, user: &ServerUser) -> bool {
        user.settings
            .allow_cycle_power
            .or(self.user_defaults.allow_cycle_power)
            .unwrap_or(false)
    }

    /// Logs a warning for each setting that makes a user's logins useless or unsafe. A Unix socket
    /// has no login, so it ignores the users.
    fn warn_about_users(&self) {
        #[cfg(unix)]
        if self.socket_path().is_some() {
            return;
        }

        for user in &self.users {
            if matches!(self.access_of(user), ProbeAccess::Allow(allow) if allow.is_empty()) {
                tracing::warn!(
                    "User {} can't use any probes. List the probes in `settings.access` of the \
                     user or in `user_defaults.access`, or set it to \"all\".",
                    user.name
                );
            }
            user.warn_about_token();
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        #[cfg(unix)]
        if self.socket_path().is_some() && self.port.is_some() {
            tracing::warn!("Port has no meaning for a Unix socket, it will be ignored.");
        }

        Ok(())
    }

    /// Fails if an access list has a name that is not one of `devices`.
    fn check_device_names(&self, devices: &Devices) -> anyhow::Result<()> {
        let users = self.users.iter().map(|user| &user.settings);
        for settings in users.chain([&self.user_defaults]) {
            let access = settings.access.as_ref();
            if let Some(name) = access.and_then(|access| access.unknown_name(devices)) {
                anyhow::bail!("`{name}` in an `access` list is not a device of the configuration");
            }
        }
        Ok(())
    }
}

/// The settings that a user inherits from `user_defaults` when the user does not set them. A user's
/// setting replaces the default as a whole.
// The fields have no default value, because `load_config` would merge it into the value of a file.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserSettings {
    /// The devices that the user may use, and in `user_defaults` also the devices of the status
    /// page: none, unless set. A Unix socket client can use every probe.
    pub access: Option<ProbeAccess>,
    /// The most connections that the user has open at a time: 8, unless set. A connection that the
    /// client lost counts until the server stops getting answers to its pings.
    pub max_connections: Option<usize>,
    /// The time in seconds after which the user loses a probe: no limit, unless set. The server
    /// then closes the connection, and the user can get the probe again after some seconds. A Unix
    /// socket client has no limit.
    pub max_probe_time: Option<u64>,
    /// Whether the user may cycle the USB power of a probe with `--cycle-power`: no, unless set.
    /// This also cuts the power of the other targets of the probe, and with some USB hubs, of
    /// other devices. A Unix socket client can always do it.
    pub allow_cycle_power: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServerUser {
    pub name: String,
    /// The secret that the client proves it knows. `probe-rs serve --new-token` prints a random
    /// one.
    pub token: String,
    #[serde(default)]
    pub settings: UserSettings,
}

impl ServerUser {
    /// Logs a warning if the token is easy to guess.
    fn warn_about_token(&self) {
        if self.token.chars().count() < NEW_TOKEN_LEN {
            tracing::warn!(
                "The token of user {} is shorter than {NEW_TOKEN_LEN} characters, which makes \
                 it easy to guess. Run `probe-rs serve --new-token` to make a stronger one.",
                self.name
            );
        }
    }
}

/// The number of random bytes in a token from `probe-rs serve --new-token`.
const NEW_TOKEN_BYTES: usize = 32;

/// The length of a token from `probe-rs serve --new-token`: its bytes in unpadded base64url.
const NEW_TOKEN_LEN: usize = base64::encoded_len(NEW_TOKEN_BYTES, false).unwrap();

/// Returns a random token in unpadded base64url.
fn new_token() -> Result<String, getrandom::Error> {
    let mut token = [0; NEW_TOKEN_BYTES];
    getrandom::fill(&mut token)?;
    Ok(URL_SAFE_NO_PAD.encode(token))
}

/// What the connections have in common.
struct SharedProbes {
    log_file: Option<PathBuf>,
    devices: Arc<Devices>,
    lock_dir: TempDir,
}

impl SharedProbes {
    fn new(devices: Devices, log_file: Option<PathBuf>) -> std::io::Result<Self> {
        Ok(Self {
            log_file,
            devices: Arc::new(devices),
            lock_dir: tempfile::tempdir()?,
        })
    }
}

struct ServerState {
    config: ServerConfig,
    probes: SharedProbes,
    devices: StatusDevices,
    /// The open connections of each user that has any.
    connections: Mutex<HashMap<ServerUser, usize>>,
}

impl ServerState {
    /// Takes a place for a connection of `user`. Returns `None` if the user has `max_connections`
    /// open.
    fn connect(self: &Arc<Self>, user: &ServerUser) -> Option<UserConnection> {
        let mut connections = self.connections.lock();
        let open = connections.entry(user.clone()).or_default();
        if *open >= self.config.max_connections_of(user) {
            return None;
        }
        *open += 1;
        Some(UserConnection {
            state: self.clone(),
            user: user.clone(),
        })
    }
}

/// The place of an open connection. Dropping it frees the place.
struct UserConnection {
    state: Arc<ServerState>,
    user: ServerUser,
}

impl Drop for UserConnection {
    fn drop(&mut self) {
        let mut connections = self.state.connections.lock();
        if let Some(open) = connections.get_mut(&self.user) {
            *open -= 1;
            if *open == 0 {
                connections.remove(&self.user);
            }
        }
    }
}

/// The devices of the status page, from a scan at most 2 s old.
struct StatusDevices {
    finder: DeviceFinder,
    scan: Arc<tokio::sync::Mutex<Scan>>,
}

struct Scan {
    expires: Instant,
    devices: DeviceList,
}

#[derive(Default, Clone)]
struct DeviceList {
    found: Vec<Device>,
    not_connected: Vec<String>,
}

impl StatusDevices {
    fn new(finder: DeviceFinder) -> Self {
        let scan = Scan {
            expires: Instant::now(),
            devices: DeviceList::default(),
        };
        Self {
            finder,
            scan: Arc::new(tokio::sync::Mutex::new(scan)),
        }
    }

    async fn get(&self) -> DeviceList {
        let mut cached = self.scan.clone().lock_owned().await;
        if Instant::now() < cached.expires {
            return cached.devices.clone();
        }

        // The scan holds the lock until it stores its result, also when the request is dropped,
        // so that requests at the same time wait for one scan.
        let finder = self.finder.clone();
        tokio::task::spawn_blocking(move || {
            let devices = DeviceList::find(&finder);
            *cached = Scan {
                expires: Instant::now() + Duration::from_secs(2),
                devices: devices.clone(),
            };
            devices
        })
        .await
        .expect("the probe scan panicked")
    }
}

impl DeviceList {
    fn find(finder: &DeviceFinder) -> Self {
        let found = finder.find(&DeviceQuery::default());
        Self {
            not_connected: finder.not_connected(&found),
            found,
        }
    }
}

async fn server_info(State(state): State<Arc<ServerState>>) -> Html<String> {
    Html(status_page(&state.devices.get().await))
}

fn status_page(devices: &DeviceList) -> String {
    let connected = devices.found.iter().map(ToString::to_string);
    let not_connected = devices.not_connected.iter();
    let items = connected
        .chain(not_connected.map(|name| format!("{name}: not connected")))
        .collect::<Vec<_>>();

    let mut body = String::new();
    body.push_str("<!DOCTYPE html>");
    body.push_str("<html>");
    body.push_str("<head>");
    body.push_str("<title>probe-rs server info</title>");
    body.push_str("</head>");
    body.push_str("<body>");
    body.push_str("<h1>probe-rs status</h1>");

    if items.is_empty() {
        body.push_str("<p>No probes available</p>");
    } else {
        body.push_str("<ul>");
        for item in items {
            write!(body, "<li>{}</li>", escape_html(&item)).unwrap();
        }
        body.push_str("</ul>");
    }

    write!(body, "<p>Version: {}</p>", env!("PROBE_RS_LONG_VERSION")).unwrap();

    body.push_str("</body>");
    body.push_str("</html>");

    body
}

/// Escapes `text` for the content of an HTML element.
fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

#[derive(clap::Parser, Serialize, Deserialize)]
pub struct Cmd {
    /// Check the configuration, print a new random token for the `token` of a user, and exit.
    #[arg(long)]
    new_token: bool,
}

impl Cmd {
    pub async fn run(
        self,
        config: ServerConfig,
        devices: Devices,
        log_file: Option<PathBuf>,
    ) -> anyhow::Result<()> {
        config.validate()?;
        config.check_device_names(&devices)?;

        if config.users.is_empty() {
            tracing::warn!("No users configured.");
        }
        config.warn_about_users();

        if self.new_token {
            println!("{}", new_token()?);
            return Ok(());
        }

        if config.cycle_power {
            pwr::power_enable().await?;
        }

        let probes = SharedProbes::new(devices, log_file)?;

        #[cfg(unix)]
        if let Some(socket_path) = config.socket_path() {
            return self
                .run_unix(&PathBuf::from(socket_path), config, probes)
                .await;
        }

        self.run_tcp(config, probes).await
    }

    async fn run_tcp(self, config: ServerConfig, probes: SharedProbes) -> anyhow::Result<()> {
        let address = config.address.as_deref().unwrap_or("0.0.0.0");
        let port = config.port.unwrap_or(3000);

        let listener = tokio::net::TcpListener::bind(format!("{address}:{port}"))
            .await
            .unwrap();

        tracing::info!("listening on {}", listener.local_addr().unwrap());

        serve_websockets(listener, config, probes).await;

        Ok(())
    }

    #[cfg(unix)]
    async fn run_unix(
        self,
        socket_path: &PathBuf,
        config: ServerConfig,
        probes: SharedProbes,
    ) -> anyhow::Result<()> {
        use std::fs::{metadata, set_permissions};
        use std::os::unix::fs::PermissionsExt;
        use tokio::net::UnixListener;

        if socket_path.exists() {
            tracing::info!("removing existing unix socket for server");
            std::fs::remove_file(socket_path)?;
        }

        let listener = UnixListener::bind(socket_path)?;

        let mut perms = metadata(socket_path)?.permissions();
        perms.set_mode(0o660);
        set_permissions(socket_path, perms)?;

        tracing::info!("listening on {}", socket_path.display());

        loop {
            let (stream, _) = listener.accept().await?;

            let config = config.worker_config(ProbeAccess::All, true, None, &probes);
            tokio::spawn(async move {
                if let Err(error) = handle_unix_rpc(stream, &config).await {
                    tracing::error!("Failed to serve a client: {error:#}");
                }
            });
        }
    }
}

/// Serves the status page and the websocket endpoint on `listener`.
async fn serve_websockets(
    listener: tokio::net::TcpListener,
    config: ServerConfig,
    probes: SharedProbes,
) {
    let listener = LoginListener::new(
        listener,
        config.trusted_proxies.clone(),
        config
            .max_waiting_logins_per_ip
            .unwrap_or(DEFAULT_MAX_WAITING_LOGINS_PER_IP),
    );
    let status_finder = DeviceFinder::new(
        Arc::new(AllProbesLister::new()),
        probes.devices.clone(),
        config.default_access().clone(),
    );
    let state = Arc::new(ServerState {
        connections: Mutex::default(),
        config,
        probes,
        devices: StatusDevices::new(status_finder),
    });

    let app = Router::new()
        .route("/", get(server_info))
        .route("/worker", any(ws_handler))
        .with_state(state);

    let app = app.into_make_service_with_connect_info::<PendingLogin>();
    axum::serve(listener, app).await.unwrap();
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<ServerState>>,
    ConnectInfo(login): ConnectInfo<PendingLogin>,
    headers: HeaderMap,
) -> Response {
    if !login.admit_forwarded(&headers) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }

    // Generate a random challenge that the client needs to hash together with their token. A
    // predictable challenge would let an attacker get the replies to future challenges in advance.
    let mut challenge = [0; 64];
    if let Err(error) = getrandom::fill(&mut challenge) {
        tracing::error!("Failed to generate a login challenge: {error}");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let challenge = STANDARD.encode(challenge);

    // finalize the upgrade process by returning upgrade callback.
    // we can customize the callback by sending additional info such as address.
    let mut response = ws.on_upgrade({
        let challenge = challenge.clone();
        async move |socket| {
            handle_socket(socket, challenge, login, state).await;
        }
    });

    response.headers_mut().insert(
        "Probe-Rs-Challenge",
        HeaderValue::from_str(challenge.as_str()).unwrap(),
    );

    response
}

/// The server drops a client that does not answer a ping, or does not read a message, in this
/// time. It pings the client, and checks for an answer, every third of this time.
const CLIENT_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(30)
};

/// The size of the buffer for the replies of a worker. The server can send pings between two
/// buffers.
const REPLY_PIECE_LEN: usize = if cfg!(test) {
    // Smaller than the reply to `ListChipFamiliesEndpoint`.
    1024
} else {
    1 << 16
};

/// The time of the first ping after the last frame from the client. Any frame is an answer.
type UnansweredPing = Arc<Mutex<Option<Instant>>>;

/// Logs the client in, and starts its connection.
async fn handle_socket(
    socket: WebSocket,
    challenge: String,
    login: PendingLogin,
    state: Arc<ServerState>,
) {
    let (mut writer, reader) = socket.split();

    let unanswered_ping = UnansweredPing::default();
    let mut reader = WebsocketRx::with_max_len(
        reader.map({
            let unanswered_ping = unanswered_ping.clone();
            move |message| {
                *unanswered_ping.lock() = None;
                message.map(|message| match message {
                    ws::Message::Binary(binary) => binary,
                    _ => Bytes::new(),
                })
            }
        }),
        MAX_LOGIN_LEN,
    );

    let Some(user) = log_in(&mut reader, &challenge, &state).await else {
        close(writer, login.deadline).await;
        drop(reader);
        // The place stays taken until the deadline, so that a client cannot guess tokens faster
        // than its places allow.
        tokio::time::sleep_until(login.deadline).await;
        return;
    };
    login.logged_in();

    let Some(connection) = state.connect(user) else {
        tracing::warn!("User {} has too many connections", user.name);
        close(writer, login.deadline).await;
        return;
    };

    tracing::info!("User {} connected", user.name);
    reader.set_max_len(MAX_REQUEST_LEN);

    let access = state.config.access_of(user).clone();
    let allow_cycle_power = state.config.cycle_power_allowed_for(user);
    let time_limit = state.config.time_limit_of(user);
    let config = state
        .config
        .worker_config(access, allow_cycle_power, time_limit, &state.probes);
    let mut worker = match Worker::start(&config).await {
        Ok(worker) => worker,
        Err(error) => {
            tracing::error!("{error:#}");
            close(writer, login.deadline).await;
            return;
        }
    };
    let client_reads = serve_client(&mut writer, &mut reader, unanswered_ping, &mut worker).await;
    let limit = worker.stop().await;
    if let Some(reason) = limit {
        tracing::info!("User {} lost the connection: {reason}", user.name);
        close_with_reason(writer, reader, reason).await;
    } else if client_reads {
        close(writer, Instant::now() + CLIENT_TIMEOUT).await;
    }
    drop(connection);
}

/// Sends a close frame, so that the client can tell a clean exit from a lost connection.
async fn close(mut writer: SplitSink<WebSocket, ws::Message>, deadline: Instant) {
    _ = tokio::time::timeout_at(deadline, writer.close()).await;
}

/// Closes the websocket and tells the client why.
async fn close_with_reason(
    mut writer: SplitSink<WebSocket, ws::Message>,
    mut reader: impl Stream<Item = Result<Vec<u8>, axum::Error>> + Unpin,
    reason: &'static str,
) {
    let message = ws::Message::Close(Some(CloseFrame {
        code: close_code::POLICY,
        reason: reason.into(),
    }));
    let handshake = async {
        if writer.send(message).await.is_ok() {
            // Unread data resets the TCP connection, and the client can lose the close frame.
            while reader.next().await.is_some() {}
        }
    };
    _ = tokio::time::timeout(CLIENT_TIMEOUT, handshake).await;
}

/// Waits for the reply to `challenge`. Returns `None` if it matches no user.
///
/// The read fails when the login deadline of the connection passes.
async fn log_in<'a>(
    reader: &mut (impl Stream<Item = Result<Vec<u8>, axum::Error>> + Unpin),
    challenge: &str,
    state: &'a ServerState,
) -> Option<&'a ServerUser> {
    let challenge_response = match reader.next().await {
        Some(Ok(challenge_response)) => challenge_response,
        Some(Err(error)) => {
            tracing::warn!("Client did not log in: {error}");
            return None;
        }
        None => {
            tracing::warn!("Client disconnected before sending challenge response");
            return None;
        }
    };

    // TODO: we might want to include the username to avoid hashing a bunch of times
    let user = state.config.users.iter().find(|user| {
        let mut hasher = Sha512::new();
        hasher.update(challenge.as_bytes());
        hasher.update(user.token.as_bytes());
        challenge_response == hasher.finalize().to_vec()
    });
    if user.is_none() {
        tracing::warn!("Client failed to authenticate");
    }
    user
}

/// Returns `false` if the client stopped reading.
async fn serve_client(
    writer: &mut SplitSink<WebSocket, ws::Message>,
    mut reader: impl Stream<Item = Result<Vec<u8>, axum::Error>> + Unpin,
    unanswered_ping: UnansweredPing,
    worker: &mut Worker,
) -> bool {
    let Worker { stdin, stdout, .. } = worker;

    let sender = async {
        let period = CLIENT_TIMEOUT / 3;
        let mut ping = tokio::time::interval_at(Instant::now() + period, period);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut replies = BytesMut::new();
        // Send the replies of the worker to the client.
        loop {
            replies.reserve(REPLY_PIECE_LEN);
            let message = tokio::select! {
                biased;

                _ = ping.tick() => ws::Message::Ping(Bytes::new()),
                read = stdout.read_buf(&mut replies) => {
                    if read.is_ok_and(|len| len > 0) {
                        ws::Message::Binary(replies.split().freeze())
                    } else {
                        tracing::warn!("Worker stopped");
                        break;
                    }
                }
            };
            let is_ping = matches!(message, ws::Message::Ping(_));
            match tokio::time::timeout(CLIENT_TIMEOUT, writer.send(message)).await {
                Ok(Ok(())) => {
                    if is_ping {
                        unanswered_ping.lock().get_or_insert_with(Instant::now);
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => {
                    tracing::warn!("Client stopped reading");
                    return false;
                }
            }
        }
        true
    };

    let receiver = async {
        let mut check = tokio::time::interval(CLIENT_TIMEOUT / 3);

        // Forward messages from the client to the worker
        loop {
            // Read first, so that answers that came in while the server was busy count.
            let msg = tokio::select! {
                biased;

                msg = reader.next() => msg,
                _ = check.tick() => {
                    let sent = *unanswered_ping.lock();
                    if sent.is_some_and(|sent| sent.elapsed() >= CLIENT_TIMEOUT) {
                        tracing::warn!("Client stopped responding");
                        break;
                    }
                    continue;
                }
            };
            let Some(Ok(msg)) = msg else {
                tracing::info!("Client disconnected");
                break;
            };
            if stdin.write_all(&frame(&msg)).await.is_err() {
                tracing::warn!("Worker stopped");
                break;
            }
        }
    };

    tokio::select! {
        reads = sender => reads,
        _ = receiver => true,
    }
}

#[cfg(unix)]
async fn handle_unix_rpc(
    stream: tokio::net::UnixStream,
    config: &WorkerConfig,
) -> anyhow::Result<()> {
    tracing::info!("Unix socket client connected");

    let (mut reader, mut writer) = stream.into_split();
    let mut worker = Worker::start(config).await?;
    tokio::select! {
        _ = tokio::io::copy(&mut worker.stdout, &mut writer) => tracing::warn!("Worker stopped"),
        _ = tokio::io::copy(&mut reader, &mut worker.stdin) => {
            tracing::info!("Client disconnected");
        }
    }
    if let Some(reason) = worker.stop().await {
        tracing::warn!("A Unix socket client lost the connection: {reason}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::worker::tests::{FREE_PROBE, STUCK_PROBE};
    use super::*;
    use crate::rpc::functions::{
        AllowEntry, RpcApp, RpcContext,
        probe::tests::{busy_lister, test_request},
    };
    use crate::util::devices::tests::ListLister;
    use figment2::{
        Figment,
        providers::{Data, Format as _, Json, Toml},
    };
    use probe_rs::integration::FakeProbeFactory;
    use probe_rs::probe::DebugProbeInfo;
    use probe_rs_rpc::{
        Key, memory::ReadRanges, probe::AttachResult, rtt_client::ScanRegion,
        rtt_config::RttChannelConfig,
    };
    use probe_rs_rpc_client::{RpcClient, SessionInterface};
    use std::time::{Duration, Instant};
    use tokio_tungstenite::tungstenite::Message;

    fn no_devices() -> SharedProbes {
        SharedProbes::new(Devices::default(), None).unwrap()
    }

    fn status_page_of(name: &str, serial_number: &str, devices: &str) -> String {
        let probe = DebugProbeInfo::new(
            name,
            0x12,
            0x23,
            Some(serial_number.to_owned()),
            &FakeProbeFactory,
            None,
            false,
        );
        let finder = DeviceFinder::new(
            Arc::new(ListLister(vec![probe])),
            Arc::new(Figment::from(Toml::string(devices)).extract().unwrap()),
            ProbeAccess::All,
        );
        status_page(&DeviceList::find(&finder))
    }

    #[test]
    fn the_status_page_shows_probe_names_as_text() {
        let page = status_page_of("<script>&", "<b>", "");

        assert!(page.contains("&lt;script&gt;&amp;"), "{page}");
        assert!(page.contains("&lt;b&gt;"), "{page}");
        assert!(
            !page.contains("<script>") && !page.contains("<b>"),
            "{page}"
        );
    }

    #[test]
    fn the_status_page_shows_named_devices() {
        let devices = "board.probe = \"0012:0023\"\nshelf.probe = \"0012:0024\"";
        let page = status_page_of("Mock probe", "A", devices);

        assert!(page.contains("<li>board: Mock probe"), "{page}");
        assert!(page.contains("<li>shelf: not connected</li>"), "{page}");
    }

    #[test]
    fn an_access_list_names_only_configured_devices() {
        let config: ServerConfig = {
            let default = serde_json::to_string(&ServerConfig::default()).unwrap();
            let access = "user_defaults.access = { allow = [\"board\", \"0012:0023\"] }";
            Figment::from(Data::<Json>::string(&default))
                .merge(Toml::string(access))
                .extract()
                .unwrap()
        };
        let devices = "board.probe = \"0012:0023\"";
        let devices = Figment::from(Toml::string(devices)).extract().unwrap();

        assert!(config.check_device_names(&devices).is_ok());
        assert!(config.check_device_names(&Devices::default()).is_err());
    }

    #[test]
    fn users_without_access_get_the_default_access() {
        // The config file is merged into the default config, as `load_config` does.
        let config = |toml: &str| {
            let default = serde_json::to_string(&ServerConfig::default()).unwrap();
            Figment::from(Data::<Json>::string(&default))
                .merge(Toml::string(toml))
                .extract::<ServerConfig>()
                .ok()
        };
        let users = r#"
            [[users]]
            name = "inherits"
            token = "secret"

            [[users]]
            name = "all"
            token = "secret"
            settings.access = "all"

            [[users]]
            name = "none"
            token = "secret"
            settings.access = { allow = [] }
        "#;
        let access = |config: &ServerConfig| {
            config
                .users
                .iter()
                .map(|user| config.access_of(user).clone())
                .collect::<Vec<_>>()
        };
        let none = ProbeAccess::Allow(Vec::new());
        let usb = ProbeAccess::Allow(vec![AllowEntry::AnyUsb]);

        let without_default = config(users).unwrap();
        assert!(without_default.user_defaults.access.is_none());
        assert!(without_default.user_defaults.max_connections.is_none());
        assert_eq!(
            access(&without_default),
            [none.clone(), ProbeAccess::All, none.clone()]
        );

        let with_defaults =
            |access: &str| config(&format!("{users}\n[user_defaults]\naccess = {access}"));
        let with_list = with_defaults("{ allow = [\"usb://*\"] }").unwrap();
        assert_eq!(access(&with_list), [usb, ProbeAccess::All, none.clone()]);

        let with_all = with_defaults("\"all\"").unwrap();
        assert_eq!(
            access(&with_all),
            [ProbeAccess::All, ProbeAccess::All, none]
        );

        assert!(with_defaults("{ deny = [\"0483:3748:A\"] }").is_none());
    }

    #[test]
    fn users_without_max_connections_get_the_default_limit() {
        let user = |max_connections| ServerUser {
            name: "user".to_owned(),
            token: TOKEN.to_owned(),
            settings: UserSettings {
                max_connections,
                ..UserSettings::default()
            },
        };
        let mut config = ServerConfig::default();
        assert_eq!(config.max_connections_of(&user(None)), 8);

        config.user_defaults.max_connections = Some(2);
        assert_eq!(config.max_connections_of(&user(None)), 2);
        assert_eq!(config.max_connections_of(&user(Some(3))), 3);
    }

    #[test]
    fn users_cycle_the_power_only_if_the_config_allows_it() {
        let user = |allow_cycle_power| ServerUser {
            name: "user".to_owned(),
            token: TOKEN.to_owned(),
            settings: UserSettings {
                allow_cycle_power,
                ..UserSettings::default()
            },
        };
        let mut config = ServerConfig::default();
        assert!(!config.cycle_power_allowed_for(&user(None)));
        assert!(config.cycle_power_allowed_for(&user(Some(true))));

        config.user_defaults.allow_cycle_power = Some(true);
        assert!(config.cycle_power_allowed_for(&user(None)));
        assert!(!config.cycle_power_allowed_for(&user(Some(false))));
    }

    #[tokio::test]
    async fn a_user_cannot_cycle_the_power_by_default() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(serve(listener));
        let client = probe_rs_rpc_client::connect(&format!("ws://{address}"), Some(TOKEN), "test")
            .await
            .unwrap();

        let request = probe_rs_rpc::probe::AttachRequest {
            cycle_power: true,
            ..test_request(&busy_lister(0), None)
        };
        let error = client
            .attach_probe(request)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("does not allow you to cycle the power"),
            "{error}"
        );
    }

    fn local_context(config: &ServerConfig) -> RpcContext {
        config
            .worker_config(ProbeAccess::All, true, None, &no_devices())
            .rpc_context(Default::default())
    }

    /// Starts a server for one connection, whose workers have `probe`, one of the probes in
    /// [`worker::tests`]. Returns its URL.
    async fn start_server_with(probe: &str, max_probe_time: Option<u64>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let devices = format!("{probe}.probe = \"0012:0023\"");
        let devices = Figment::from(Toml::string(&devices)).extract().unwrap();
        let probes = SharedProbes::new(devices, None).unwrap();
        let mut config = one_connection();
        config.user_defaults.max_probe_time = max_probe_time;
        tokio::spawn(serve_websockets(listener, config, probes));
        format!("ws://{address}")
    }

    /// Logs in when the last client has lost its only place.
    async fn connect_after_the_last_client(url: &str) -> RpcClient {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let client = probe_rs_rpc_client::connect(url, Some(TOKEN), "test").await;
                if let Ok(client) = client
                    && client.list_probes().await.is_ok()
                {
                    return client;
                }
            }
        })
        .await
        .expect("the last client kept its place")
    }

    #[tokio::test]
    async fn a_client_can_attach_after_the_last_client() {
        let url = start_server_with(FREE_PROBE, None).await;
        for _ in 0..2 {
            let client = connect_after_the_last_client(&url).await;
            let request = test_request(&busy_lister(0), None);
            let attached = client.attach_probe(request).await;
            assert!(matches!(attached, Ok(AttachResult::Success(_))));
        }
    }

    /// A request that never returns must not run on without its client.
    #[tokio::test]
    async fn a_stuck_request_ends_with_its_client() {
        let url = start_server_with(STUCK_PROBE, None).await;
        let client = connect_after_the_last_client(&url).await;
        let request = test_request(&busy_lister(0), None);
        let attach = client.attach_probe(request);
        let attached = tokio::time::timeout(Duration::from_millis(500), attach).await;
        assert!(attached.is_err(), "the attach did not hang");
        drop(client);

        connect_after_the_last_client(&url).await;
    }

    #[tokio::test]
    async fn a_client_over_the_time_limit_is_told_why_it_is_disconnected() {
        for probe in [FREE_PROBE, STUCK_PROBE] {
            let url = start_server_with(probe, Some(1)).await;
            let client = connect_after_the_last_client(&url).await;
            let request = test_request(&busy_lister(0), None);
            let attached = client.attach_probe(request).await;
            assert_eq!(attached.is_ok(), probe == FREE_PROBE);

            let error = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Err(error) = client.list_probes().await {
                        return error.to_string();
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            });
            let error = error.await.expect("the client kept the probe");
            assert!(
                error.contains("the probe time limit was reached"),
                "{error}"
            );
        }
    }

    #[tokio::test]
    async fn a_client_over_the_memory_limit_is_told_why_it_is_disconnected() {
        let config = ServerConfig {
            max_memory: Some(1024),
            ..one_connection()
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(serve_websockets(listener, config, no_devices()));

        let client = probe_rs_rpc_client::connect(&url, Some(TOKEN), "test").await;

        let error = client.err().unwrap().to_string();
        assert!(error.contains("the memory limit was reached"), "{error}");
    }

    #[tokio::test]
    async fn requests_over_the_configured_read_size_are_refused() {
        let config = ServerConfig {
            max_read_size: Some(1024),
            ..ServerConfig::default()
        };
        let context = local_context(&config);
        let (server, tx, rx) = RpcApp::create_server_with_context(16, context);
        let server = tokio::spawn(server.run());

        let client = RpcClient::new_local_from_wire(tx, rx);
        // The size check comes before the session lookup, so no session has to exist.
        let session = SessionInterface::new(client, Key::new());
        let core = session.core(0);

        let scan = ScanRegion::Ranges(ReadRanges::new(vec![0..1000, 2000..2025]));
        let errors = [
            core.read_memory_8(0, 1025).await.err(),
            core.read_memory_64(0, 129).await.err(),
            core.read_bytes(0, 1025).await.err(),
            core.dump_core(vec![0..1000, 2000..2025]).await.err(),
            session
                .create_rtt_client(scan, vec![], RttChannelConfig::default())
                .await
                .err(),
            session.disassemble(0, 0, 0, 0, 1024).await.err(),
            session.disassemble(0, 0, 0, -1024, 1).await.err(),
            session
                .disassemble(0, 0, 0, i64::MIN, usize::MAX)
                .await
                .err(),
        ];
        for (i, error) in errors.into_iter().enumerate() {
            let error = error.unwrap_or_else(|| panic!("request {i} was accepted"));
            assert!(
                format!("{error:?}").contains("max_read_size"),
                "request {i}: {error:?}"
            );
        }

        // The size of a reversed range wraps around.
        let reversed = std::ops::Range { start: 2, end: 1 };
        assert!(core.dump_core(vec![reversed]).await.is_err());

        drop((core, session));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn uploads_over_the_configured_size_are_refused() {
        const LIMIT: usize = 1024 * 1024;

        let config = ServerConfig {
            max_upload_size: Some(LIMIT as u64),
            ..ServerConfig::default()
        };
        let context = local_context(&config);
        let (server, tx, rx) = RpcApp::create_server_with_context(16, context);
        let server = tokio::spawn(server.run());
        let client = RpcClient::new_from_wire(tx, rx);

        let dir = tempfile::tempdir().unwrap();
        let upload = async |name: &str, size: usize| {
            let path = dir.path().join(name);
            std::fs::write(&path, vec![0; size]).unwrap();
            client.resolve_upload(&path).await
        };

        let error = upload("a", LIMIT + 1).await.unwrap_err();
        assert!(
            format!("{error:?}").contains("max_upload_size"),
            "{error:?}"
        );

        // This fits only if the client removed the part of the refused file.
        upload("a", LIMIT).await.unwrap();
        assert!(upload("b", 1).await.is_err());

        drop(client);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn uploads_over_the_configured_count_are_refused() {
        let config = ServerConfig {
            max_uploads: Some(1),
            ..ServerConfig::default()
        };
        let context = local_context(&config);
        let (server, tx, rx) = RpcApp::create_server_with_context(16, context);
        let server = tokio::spawn(server.run());
        let client = RpcClient::new_from_wire(tx, rx);

        let dir = tempfile::tempdir().unwrap();
        let upload = async |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, [0]).unwrap();
            client.resolve_upload(&path).await
        };

        upload("a").await.unwrap();
        let error = upload("b").await.unwrap_err();
        assert!(format!("{error:?}").contains("max_uploads"), "{error:?}");

        drop(client);
        server.await.unwrap();
    }

    /// The server must end the websocket with a close frame, so that the
    /// client can tell a refused login from a lost connection.
    #[tokio::test]
    async fn a_refused_login_closes_the_websocket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // No users, so every login fails.
        let server = serve_websockets(listener, ServerConfig::default(), no_devices());

        let client = async {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{address}/worker"))
                .await
                .unwrap();
            ws.send(Message::Binary(frame(b"wrong").freeze()))
                .await
                .unwrap();

            ws.collect::<Vec<_>>().await
        };

        let messages = tokio::select! {
            _ = server => panic!("the server stopped"),
            messages = tokio::time::timeout(Duration::from_secs(5), client) => {
                messages.expect("the websocket stayed open")
            }
        };

        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Ok(Message::Close(_)))),
            "no close frame, the client got: {messages:?}"
        );
    }

    /// A client must not make the server buffer data before it logs in.
    #[tokio::test]
    async fn a_too_long_login_closes_the_websocket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = serve_websockets(listener, ServerConfig::default(), no_devices());

        let client = async {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{address}/worker"))
                .await
                .unwrap();
            // Only the length comes, so a server that waits for the rest stays silent.
            let length = (MAX_LOGIN_LEN as u32 + 1).to_le_bytes();
            ws.send(Message::Binary(Bytes::copy_from_slice(&length)))
                .await
                .unwrap();

            ws.collect::<Vec<_>>().await
        };

        let messages = tokio::select! {
            _ = server => panic!("the server stopped"),
            messages = tokio::time::timeout(CLIENT_TIMEOUT / 2, client) => {
                messages.expect("the server waited for the message")
            }
        };

        assert!(
            messages
                .iter()
                .any(|message| matches!(message, Ok(Message::Close(_)))),
            "no close frame, the client got: {messages:?}"
        );
    }

    type ClientWebsocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    const TOKEN: &str = "token";

    /// Runs a server with one user on `listener`.
    async fn serve(listener: tokio::net::TcpListener) {
        serve_websockets(listener, one_connection(), no_devices()).await
    }

    /// A configuration with one user, who can use every probe on one connection.
    fn one_connection() -> ServerConfig {
        ServerConfig {
            users: vec![ServerUser {
                name: "user".to_owned(),
                token: TOKEN.to_owned(),
                settings: UserSettings {
                    access: Some(ProbeAccess::All),
                    max_connections: Some(1),
                    ..UserSettings::default()
                },
            }],
            // Without `X-Forwarded-For`, the test clients count only toward the total.
            trusted_proxies: vec![IpAddr::from([127, 0, 0, 1])],
            max_waiting_logins_per_ip: Some(1),
            ..ServerConfig::default()
        }
    }

    async fn log_in(address: std::net::SocketAddr) -> ClientWebsocket {
        try_log_in(address).await.expect("the login failed")
    }

    /// Returns `None` if the server closed the websocket.
    async fn try_log_in(address: std::net::SocketAddr) -> Option<ClientWebsocket> {
        let (mut ws, response) = tokio_tungstenite::connect_async(format!("ws://{address}/worker"))
            .await
            .unwrap();
        let challenge = response.headers()["Probe-Rs-Challenge"].to_str().unwrap();
        let mut hasher = Sha512::new();
        hasher.update(challenge.as_bytes());
        hasher.update(TOKEN.as_bytes());
        ws.send(Message::Binary(frame(&hasher.finalize()).freeze()))
            .await
            .unwrap();

        // The server only pings a client that logged in.
        loop {
            match ws.next().await {
                Some(Ok(Message::Ping(_))) => return Some(ws),
                Some(Ok(_)) => {}
                _ => return None,
            }
        }
    }

    /// Runs a server, and runs `client` with its address.
    async fn with_server<R>(client: impl AsyncFnOnce(std::net::SocketAddr) -> R) -> R {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        tokio::select! {
            _ = serve(listener) => panic!("the server stopped"),
            result = client(address) => result,
        }
    }

    /// Runs a server, logs in, and runs `client` on the websocket.
    async fn with_logged_in_client<R>(client: impl AsyncFnOnce(ClientWebsocket) -> R) -> R {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        tokio::select! {
            _ = serve(listener) => panic!("the server stopped"),
            result = async { client(log_in(address).await).await } => result,
        }
    }

    /// The server must end the connection of a client that stopped
    /// responding, for example after a power loss. Otherwise its requests run
    /// on and hold the probes.
    #[tokio::test]
    async fn the_server_drops_a_client_that_stopped_responding() {
        let ended = with_logged_in_client(async |mut ws| {
            // Stop responding. Reading the websocket would answer the pings of the server.
            tokio::time::sleep(CLIENT_TIMEOUT * 2).await;

            tokio::time::timeout(Duration::from_secs(5), async {
                while ws.next().await.is_some() {}
            })
            .await
        })
        .await;

        assert!(ended.is_ok(), "the server kept the connection open");
    }

    /// An idle client answers the pings of the server, and stays connected.
    #[tokio::test]
    async fn the_server_keeps_an_idle_client() {
        let ended = with_logged_in_client(async |mut ws| {
            tokio::time::timeout(CLIENT_TIMEOUT * 2, async {
                while ws.next().await.is_some() {}
            })
            .await
        })
        .await;

        assert!(ended.is_err(), "the server dropped an idle client");
    }

    /// A user's connection over `max_connections` ends after the login, and a closed connection
    /// frees its place.
    #[tokio::test]
    async fn each_user_has_a_limited_number_of_connections() {
        with_server(async |address| {
            let mut first = log_in(address).await;
            assert!(try_log_in(address).await.is_none(), "a second connection");

            first.close(None).await.unwrap();
            while first.next().await.is_some() {}
            // The server frees the place after the client sees the end of the websocket.
            tokio::time::timeout(CLIENT_TIMEOUT, async {
                while try_log_in(address).await.is_none() {}
            })
            .await
            .expect("the closed connection kept its place");
        })
        .await;
    }

    /// A websocket that does not log in must not hold a place on the server past its login
    /// deadline.
    #[tokio::test]
    async fn a_websocket_ends_at_the_login_deadline() {
        let ended = with_server(async |address| {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{address}/worker"))
                .await
                .unwrap();
            // The client timeout would end the websocket only after `CLIENT_TIMEOUT`.
            tokio::time::timeout(CLIENT_TIMEOUT * 3 / 4, async {
                while ws.next().await.is_some() {}
            })
            .await
        })
        .await;

        assert!(ended.is_ok(), "the websocket outlived its login deadline");
    }

    /// The server refuses a connection while too many wait to log in.
    #[tokio::test]
    async fn the_server_refuses_connections_over_the_waiting_limit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let response = with_server(async |address| {
            let mut waiting = vec![];
            for _ in 0..login::MAX_WAITING_LOGINS {
                waiting.push(tokio::net::TcpStream::connect(address).await.unwrap());
            }
            let mut refused = tokio::net::TcpStream::connect(address).await.unwrap();
            refused
                .write_all(b"GET /none HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = vec![];
            _ = refused.read_to_end(&mut response).await;
            response
        })
        .await;

        assert!(
            response.is_empty(),
            "the server answered: {}",
            String::from_utf8_lossy(&response)
        );
    }

    /// A client that sends requests and never reads their answers must not keep its place past
    /// the login deadline.
    #[tokio::test]
    async fn a_client_that_does_not_read_loses_its_place_at_the_deadline() {
        use tokio::io::AsyncWriteExt;

        let logged_in = with_server(async |address| {
            let past_deadline = tokio::time::Instant::now() + login::LOGIN_TIMEOUT * 2;
            let mut stalled = tokio::net::TcpStream::connect(address).await.unwrap();
            let requests = b"GET /none HTTP/1.1\r\nHost: x\r\n\r\n".repeat(100_000);
            // The server stops reading when its answers fill the socket buffers.
            _ = tokio::time::timeout_at(past_deadline, stalled.write_all(&requests)).await;
            tokio::time::sleep_until(past_deadline).await;

            let mut waiting = vec![];
            for _ in 1..login::MAX_WAITING_LOGINS {
                waiting.push(tokio::net::TcpStream::connect(address).await.unwrap());
            }
            // There is a free place only if the server dropped the stalled connection.
            tokio::time::timeout(CLIENT_TIMEOUT, log_in(address)).await
        })
        .await;

        assert!(logged_in.is_ok(), "the login did not finish");
    }

    /// Behind a trusted proxy, the client in `X-Forwarded-For` has a limited number of places. A
    /// failed login keeps its place until the deadline.
    #[tokio::test]
    async fn each_forwarded_client_has_a_limited_number_of_places() {
        use tokio_tungstenite::tungstenite::{
            Error, client::IntoClientRequest, http::HeaderValue as ClientHeader,
        };

        with_server(async |address| {
            let connect = async |forwarded_for: &str| {
                let mut request = format!("ws://{address}/worker")
                    .into_client_request()
                    .unwrap();
                request.headers_mut().insert(
                    "X-Forwarded-For",
                    ClientHeader::from_str(forwarded_for).unwrap(),
                );
                match tokio_tungstenite::connect_async(request).await {
                    Ok((ws, _)) => Some(ws),
                    Err(Error::Http(response)) if response.status() == 429 => None,
                    Err(error) => panic!("the connection failed: {error}"),
                }
            };

            let first = connect("10.0.0.1")
                .await
                .expect("the first client was refused");
            // The proxy adds the client address last. The client can forge the others.
            assert!(connect("10.0.0.2, 10.0.0.1").await.is_none());
            assert!(connect("10.0.0.1, 10.0.0.2").await.is_some());
            drop(first);

            let start = tokio::time::Instant::now();
            let mut failed = connect("10.0.0.3").await.unwrap();
            failed
                .send(Message::Binary(frame(b"wrong").freeze()))
                .await
                .unwrap();
            while failed.next().await.is_some() {}
            assert!(connect("10.0.0.3").await.is_none());

            tokio::time::sleep_until(start + login::LOGIN_TIMEOUT * 2).await;
            assert!(connect("10.0.0.3").await.is_some());
        })
        .await;
    }

    /// Runs a server, and blocks the thread of its timers and sockets for `stall` right after its
    /// second ping. A client on another thread answers this ping after `pong_delay`, and the other
    /// pings at once. Returns when the pings after the first arrived, and if the server ended the
    /// connection.
    async fn stall_the_server(stall: Duration, pong_delay: Duration) -> (Vec<Instant>, bool) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (pinged_tx, pinged_rx) = tokio::sync::oneshot::channel();

        let client = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut ws = log_in(address).await;
                let mut pings = vec![];
                let mut pinged_tx = Some(pinged_tx);
                let ended = tokio::time::timeout(stall + CLIENT_TIMEOUT, async {
                    while let Some(Ok(message)) = ws.next().await {
                        if let Message::Ping(_) = message {
                            if pings.is_empty() {
                                _ = pinged_tx.take().unwrap().send(());
                                // The client answers when it reads or writes again.
                                tokio::time::sleep(pong_delay).await;
                            }
                            pings.push(Instant::now());
                        }
                    }
                })
                .await;
                (pings, ended.is_ok())
            })
        });

        let stall_server = async {
            pinged_rx.await.unwrap();
            std::thread::sleep(stall);
            tokio::task::spawn_blocking(move || client.join().unwrap())
                .await
                .unwrap()
        };

        tokio::select! {
            _ = serve(listener) => panic!("the server stopped"),
            result = stall_server => result,
        }
    }

    /// The server must not drop a client that answered a ping while the server was stalled.
    #[tokio::test]
    async fn the_server_keeps_a_client_after_a_stall() {
        let (_, ended) = stall_the_server(CLIENT_TIMEOUT * 2, CLIENT_TIMEOUT / 5).await;

        assert!(
            !ended,
            "the server dropped a client that answered the pings"
        );
    }

    /// The server must not send the pings that it missed in a stall back to back.
    #[tokio::test]
    async fn the_server_sends_no_burst_of_pings_after_a_stall() {
        let (pings, ended) = stall_the_server(CLIENT_TIMEOUT * 5 / 6, Duration::ZERO).await;

        assert!(!ended, "the server dropped the client");
        assert!(pings.len() >= 2, "only {} pings came", pings.len());
        // A burst sends the pings microseconds apart.
        let gap = pings.windows(2).map(|w| w[1] - w[0]).min().unwrap();
        assert!(
            gap > Duration::from_millis(10),
            "two pings came {gap:?} apart"
        );
    }

    /// The server must send a large reply in pieces, so that it can send pings between them.
    #[tokio::test]
    async fn the_server_sends_a_large_reply_in_pieces() {
        use postcard_rpc::{
            Endpoint,
            header::{VarHeader, VarKey, VarSeq},
        };
        use probe_rs_rpc::{ListChipFamiliesEndpoint, transport::Deframer};

        let pieces = with_logged_in_client(async |mut ws| {
            let request = VarHeader {
                key: VarKey::Key8(ListChipFamiliesEndpoint::REQ_KEY),
                seq_no: VarSeq::Seq4(0),
            };
            ws.send(Message::Binary(frame(&request.write_to_vec()).freeze()))
                .await
                .unwrap();

            let mut deframer = Deframer::default();
            let mut pieces = 0;
            // The pings keep the connection open, so a reply that is cut off never ends the loop.
            tokio::time::timeout(Duration::from_secs(5), async {
                while deframer.next_message().is_none() {
                    if let Message::Binary(piece) = ws.next().await.unwrap().unwrap() {
                        deframer.push(&piece);
                        pieces += 1;
                    }
                }
            })
            .await
            .expect("the reply did not come");
            pieces
        })
        .await;

        assert!(pieces > 1, "the reply came in {pieces} piece");
    }
}
