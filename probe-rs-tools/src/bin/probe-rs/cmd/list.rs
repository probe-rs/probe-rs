use probe_rs_rpc_client::RpcClient;

use crate::util::cli::describe_entries;

#[derive(clap::Parser)]
pub struct Cmd {}

impl Cmd {
    pub async fn run(self, client: RpcClient) -> anyhow::Result<()> {
        let list = client.list_probes().await?;
        let probes = list.probes;

        if !probes.is_empty() {
            println!("The following debug probes were found:");
            for (num, (line, link)) in describe_entries(&probes).iter().zip(&probes).enumerate() {
                let marker = if link.inaccessible {
                    " (inaccessible)"
                } else {
                    ""
                };
                println!("[{num}]: {line}{marker}");
            }
        } else {
            println!("No debug probes were found.");
        }
        if probes.iter().any(|probe| probe.name.is_some()) {
            eprintln!(
                "Use `--probe <name>` for a device with its settings, or `--probe <selector>` for \
                 the probe with default settings."
            );
        }

        if !list.not_connected.is_empty() {
            println!("Not connected:");
            let width = list.not_connected.iter().map(|device| device.name.len());
            let width = width.max().unwrap_or_default();
            for device in &list.not_connected {
                println!("  {:width$}  {}", device.name, device.selector);
            }
        }

        // Nudge the user about their setup if we found nothing, or found a probe we can't access.
        if probes.is_empty() || probes.iter().any(|probe| probe.inaccessible) {
            crate::util::setup_hints::print_setup_hints();
        }

        Ok(())
    }
}
