use std::path::PathBuf;

use time::UtcOffset;

use crate::cmd::run::{MonitoringOptions, NormalRunOptions};
use crate::rpc::utils::run_loop::VectorCatchConfig;
use crate::util::cli::format::FormatOptions;
use crate::util::cli::{
    self, DecoderSettings, FileMetadata, TargetOutput, parse_metadata, rtt_client,
};
use crate::util::common_options::ProbeOptions;
use probe_rs_rpc::monitor::MonitorMode;
use probe_rs_rpc_client::RpcClient;

#[derive(clap::Parser)]
#[group(skip)]
pub struct Cmd {
    /// Options only used when in normal run mode
    #[clap(flatten)]
    pub(crate) run_options: NormalRunOptions,

    #[clap(flatten)]
    pub(crate) probe_options: ProbeOptions,

    /// The path to the ELF file used to locate the RTT control block and decode defmt frames.
    /// The target is not flashed or reset.
    #[clap(index = 1)]
    pub(crate) path: Option<PathBuf>,

    #[clap(flatten)]
    pub(crate) format_options: FormatOptions,

    #[clap(flatten)]
    pub(crate) monitor_options: MonitoringOptions,
}

impl Cmd {
    pub async fn run(self, client: RpcClient, utc_offset: UtcOffset) -> anyhow::Result<()> {
        let file_meta = match &self.path {
            Some(path) => parse_metadata(path).await?,
            None => FileMetadata::default(),
        };
        // Report a bad mapping before the target is touched.
        cli::parse_semihosting_options(&self.monitor_options.semihosting_file)?;

        // Show the output of the serial port to the target.
        let probe_options = ProbeOptions {
            target_serial: true,
            ..self.probe_options
        };
        let session = cli::attach_probe(&client, probe_options, self.path.as_deref(), true).await?;

        let rtt_client = rtt_client(&session, &file_meta, &self.monitor_options).await?;
        let decoders = DecoderSettings::new(&file_meta, &self.monitor_options, Some(utc_offset));
        let output = TargetOutput::new(decoders, Some(rtt_client), &self.monitor_options).await?;

        cli::monitor(
            &session,
            MonitorMode::AttachToRunning,
            self.path.as_deref(),
            &self.monitor_options,
            output,
            VectorCatchConfig {
                catch_hardfault: !self.run_options.no_catch_hardfault,
                catch_reset: !self.run_options.no_catch_reset,
                catch_svc: !self.run_options.no_catch_svc,
                catch_hlt: !self.run_options.no_catch_hlt,
            },
        )
        .await
    }
}
