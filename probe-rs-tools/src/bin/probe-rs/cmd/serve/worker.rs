//! The worker processes of the server. Each handles the requests of one client, so that a request
//! that hangs or crashes ends with its client.
//!
//! The first line of a worker's standard input is its [`WorkerConfig`]. After that, the standard
//! input and output are the data stream of the client.

use std::{
    io::{self, Read as _},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::Context as _;
use probe_rs::probe::list::AllProbesLister;
use probe_rs_rpc::transport::{Deframer, MAX_REQUEST_LEN, frame};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tokio::{
    io::AsyncWriteExt as _,
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{
        mpsc::{UnboundedSender, unbounded_channel},
        oneshot,
    },
};
use tokio_util::sync::CancellationToken;

use crate::{
    rpc::{
        functions::{HostFiles, ProbeAccess, RpcApp, RpcContext},
        probe_lock::{ProbeLocks, TimeLimit},
    },
    util::{devices::Devices, logging::setup_logging, memory_limit},
};

/// The name of a worker process.
pub const WORKER_PROCESS: &str = "serve-worker";

/// The exit code of a worker whose client kept a probe for too long.
pub const TIME_LIMIT_EXIT_CODE: u8 = 3;

#[derive(Debug, thiserror::Error)]
#[error("The client reached the probe time limit")]
pub struct TimeLimitReached;

const REQUEST_DEPTH: usize = 16;

/// The size of the buffer for the data of the client.
const RECEIVE_LEN: usize = 1 << 16;

/// How long a worker can clean up after its client is gone.
const STOP_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(5)
};

/// What a worker needs to know about its client and the server.
#[derive(Serialize, Deserialize)]
pub struct WorkerConfig {
    /// The worker gets this as an argument, because it logs before it reads its configuration.
    #[serde(skip)]
    pub log_file: Option<PathBuf>,
    pub access: ProbeAccess,
    pub devices: Devices,
    pub lock_dir: PathBuf,
    pub max_memory: u64,
    pub max_read_size: u64,
    pub max_upload_size: u64,
    pub max_uploads: usize,
    pub allow_cycle_power: bool,
    pub time_limit: Option<TimeLimit>,
}

impl WorkerConfig {
    /// The locks cancel `expired` at the time limit.
    pub fn rpc_context(self, expired: CancellationToken) -> RpcContext {
        let lister = Arc::new(AllProbesLister::new());
        let locks = self.probe_locks(expired);
        RpcContext::with_lister(lister, Arc::new(self.devices), HostFiles::Deny)
            .with_probe_locks(locks)
            .with_access(self.access)
            .with_max_read_size(self.max_read_size)
            .with_max_upload_size(self.max_upload_size)
            .with_max_uploads(self.max_uploads)
            .with_cycle_power_allowed(self.allow_cycle_power)
    }

    fn probe_locks(&self, expired: CancellationToken) -> ProbeLocks {
        let locks = ProbeLocks::new(&self.lock_dir);
        match &self.time_limit {
            Some(limit) => locks.with_time_limit(limit.clone(), expired),
            None => locks,
        }
    }
}

/// The server's end of a worker process.
pub struct Worker {
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    process: Child,
    /// The uploaded files. A process that was killed leaves them behind.
    _temp_dir: TempDir,
}

impl Worker {
    pub async fn start(config: &WorkerConfig) -> anyhow::Result<Self> {
        let temp_dir = tempfile::Builder::new().prefix("probe-rs-").tempdir()?;
        let mut process = worker_command()?
            .args(&config.log_file)
            .envs(["TMPDIR", "TMP", "TEMP"].map(|name| (name, temp_dir.path())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("Failed to start a worker process")?;
        let mut stdin = process.stdin.take().expect("stdin is piped");
        let stdout = process.stdout.take().expect("stdout is piped");
        #[cfg(test)]
        let stdout = tests::skip_test_output(stdout).await;

        let mut config = serde_json::to_vec(config)?;
        config.push(b'\n');
        stdin.write_all(&config).await?;

        Ok(Self {
            stdin,
            stdout,
            process,
            _temp_dir: temp_dir,
        })
    }

    /// Tells the process that its client is gone, and waits until it ends. Returns the reason if
    /// the client reached a limit.
    pub async fn stop(mut self) -> Option<&'static str> {
        drop((self.stdin, self.stdout));

        // The process ends itself after `STOP_TIMEOUT`, unless even that fails.
        match tokio::time::timeout(STOP_TIMEOUT * 2, self.process.wait()).await {
            Ok(Ok(status)) if status.success() => {}
            Ok(Ok(status)) => match status.code().and_then(|code| u8::try_from(code).ok()) {
                Some(TIME_LIMIT_EXIT_CODE) => return Some("the probe time limit was reached"),
                Some(memory_limit::EXIT_CODE) => return Some("the memory limit was reached"),
                _ => tracing::warn!("A worker process ended with {status}"),
            },
            Ok(Err(error)) => tracing::error!("Failed to wait for a worker process: {error}"),
            Err(_) => {
                tracing::warn!("A worker process did not stop in time, so it was killed");
                if let Err(error) = self.process.kill().await {
                    tracing::error!("Failed to kill a worker process: {error}");
                }
            }
        }
        None
    }
}

cfg_select! {
    test => {
        use tests::worker_command;
    }
    _ => {
        fn worker_command() -> io::Result<Command> {
            Ok(crate::util::own_command(WORKER_PROCESS)?.into())
        }
    }
}

/// Runs this process as a worker.
pub async fn run_worker(log_file: Option<&Path>) -> anyhow::Result<()> {
    let _logger = setup_logging(log_file, None)?;
    run(WorkerConfig::rpc_context).await
}

async fn run(
    context: impl FnOnce(WorkerConfig, CancellationToken) -> RpcContext,
) -> anyhow::Result<()> {
    let print_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        print_panic(info);
        std::process::exit(101);
    }));

    let mut config = String::new();
    io::stdin().read_line(&mut config)?;
    let config: WorkerConfig =
        serde_json::from_str(&config).context("Only `probe-rs serve` can start a worker")?;

    // The exit needs the standard output, which allocates when it is first used.
    _ = io::stdout();
    memory_limit::set_limit(config.max_memory);

    let expired = CancellationToken::new();
    let context = context(config, expired.clone());
    let (server, requests, mut replies) =
        RpcApp::create_server_with_context(REQUEST_DEPTH, context);
    // A request can block the thread of the server, so the other futures need another task.
    let mut server = tokio::spawn(server.run());

    let send_replies = async {
        let mut stdout = tokio::io::stdout();
        while let Some(reply) = replies.recv().await {
            // This fails when the client is gone.
            if stdout.write_all(&frame(&reply)).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    };
    // The queue has no limit, so that a request that hangs does not hide the end of the input.
    let (queue, mut queued) = unbounded_channel();
    let forward_requests = async {
        while let Some(request) = queued.recv().await {
            if requests.send(Ok(request)).await.is_err() {
                break;
            }
        }
    };
    // The runtime waits for its own blocking reads before the process can end, so this is a thread.
    let (input_ended_tx, input_ended) = oneshot::channel();
    std::thread::spawn(move || input_ended_tx.send(receive_requests(queue)));

    let result = tokio::select! {
        _ = &mut server => Ok(()),
        _ = send_replies => Ok(()),
        _ = forward_requests => Ok(()),
        _ = expired.cancelled() => Err(TimeLimitReached.into()),
        Ok(result) = input_ended => result.context("Failed to receive a request"),
    };

    // This drops the context, which cancels the requests. The process ends when they stop.
    server.abort();
    let code = exit_code(&result);
    std::thread::spawn(move || {
        std::thread::sleep(STOP_TIMEOUT);
        std::process::exit(code.max(1).into());
    });
    result
}

/// Queues the requests of the client until it is gone.
fn receive_requests(queue: UnboundedSender<Vec<u8>>) -> anyhow::Result<()> {
    let mut stdin = io::stdin().lock();
    let mut deframer = Deframer::new(MAX_REQUEST_LEN);
    let mut received = vec![0; RECEIVE_LEN];
    loop {
        let len = stdin.read(&mut received)?;
        if len == 0 {
            return Ok(());
        }
        deframer.push(&received[..len]);
        while let Some(request) = deframer.next_message() {
            queue.send(request)?;
        }
        anyhow::ensure!(!deframer.next_is_too_long(), "a request is too long");
    }
}

/// The exit code of a worker with this result.
pub fn exit_code(result: &anyhow::Result<()>) -> u8 {
    match result {
        Ok(()) => 0,
        Err(error) if error.is::<TimeLimitReached>() => TIME_LIMIT_EXIT_CODE,
        Err(_) => 1,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::rpc::functions::probe::tests::busy_lister;
    use tokio::io::AsyncReadExt as _;

    const START: u8 = b'\x02';

    /// Runs the test [`worker_process`] in a new process, because the test binary has no command
    /// line of its own. The test runner captures what the fake probe prints.
    pub fn worker_command() -> io::Result<Command> {
        let mut command = Command::new(std::env::current_exe()?);
        let (_, module) = module_path!().split_once("::").unwrap();
        command.args([&format!("{module}::worker_process"), "--exact", "--ignored"]);
        Ok(command)
    }

    /// Skips the output of the test runner before the first reply.
    pub async fn skip_test_output(mut stdout: ChildStdout) -> ChildStdout {
        while stdout.read_u8().await.is_ok_and(|byte| byte != START) {}
        stdout
    }

    /// The probe that a device with one of these names selects in a worker of a test. Its worker
    /// has no other probes.
    pub const FREE_PROBE: &str = "free-probe";
    pub const STUCK_PROBE: &str = "stuck-probe";

    #[test]
    fn a_worker_gets_all_settings_of_the_devices() {
        for protocol in ["swd", "jtag", "cjtag", "cjtag-short"] {
            let devices = format!(
                r#"{{"board": {{"probe": "0403:6010-1:A", "settings": {{
                    "protocol": "{protocol}", "speed": 100, "driver": {{"type": "ftdi"}}
                }}}}}}"#
            );
            let devices: Devices = serde_json::from_str(&devices).unwrap();

            let sent = serde_json::to_string(&devices).unwrap();

            assert_eq!(serde_json::from_str::<Devices>(&sent).unwrap(), devices);
        }
    }

    #[test]
    #[ignore = "not a test, but the worker process of other tests"]
    fn worker_process() {
        use std::io::Write as _;

        io::stdout().write_all(&[START]).unwrap();
        io::stdout().flush().unwrap();
        let worker = run(|config, expired| {
            let lister = if config.devices.contains(FREE_PROBE) {
                busy_lister(0)
            } else if config.devices.contains(STUCK_PROBE) {
                busy_lister(0).stuck()
            } else {
                return config.rpc_context(expired);
            };
            let locks = config.probe_locks(expired);
            RpcContext::with_lister(Arc::new(lister), Arc::new(config.devices), HostFiles::Deny)
                .with_probe_locks(locks)
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(worker);
        // Like in a real worker, this waits for the requests to stop.
        drop(runtime);
        // The test runner must not print its summary to the closed output.
        std::process::exit(exit_code(&result).into());
    }
}
