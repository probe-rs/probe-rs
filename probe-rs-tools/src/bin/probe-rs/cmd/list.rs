use probe_rs_rpc_client::RpcClient;

use crate::util::cli::{describe_entries, name_beside_selector};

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
            let lines = list.not_connected.iter().map(|device| {
                let name = name_beside_selector(&device.name, &device.selector);
                (name, &device.selector)
            });
            let width = lines.clone().map(|(name, _)| name.len()).max();
            let width = width.unwrap_or_default();
            for (name, selector) in lines {
                println!("  {name:width$}  {selector}");
            }
        }

        // Nudge the user about their setup if we found nothing, or found a probe we can't access.
        if probes.is_empty() || probes.iter().any(|probe| probe.inaccessible) {
            crate::util::setup_hints::print_setup_hints();
        }

        Ok(())
    }
}
