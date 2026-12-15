use std::io::Write;

use bytesize::ByteSize;

use probe_rs_rpc::chip::{FlashAlgorithm, MemoryAccess, MemoryRegion};
use probe_rs_rpc_client::RpcClient;

#[derive(clap::Parser)]
pub struct Cmd {
    #[clap(subcommand)]
    subcommand: Subcommand,
}

#[derive(clap::Subcommand)]
/// Inspect internal registry of supported chips
enum Subcommand {
    /// Lists all the available families and their chips with their full.
    #[clap(name = "list")]
    List,
    /// Shows chip properties of a specific chip
    #[clap(name = "info")]
    Info {
        /// The name of the chip to display.
        name: String,
    },
}

impl Cmd {
    pub async fn run(self, client: RpcClient) -> anyhow::Result<()> {
        let output = std::io::stdout().lock();

        match self.subcommand {
            Subcommand::List => print_families(&client, output).await,
            Subcommand::Info { name } => print_chip_info(&client, output, &name).await,
        }
    }
}

/// Print all the available families and their contained chips to the
/// commandline.
pub async fn print_families(client: &RpcClient, mut output: impl Write) -> anyhow::Result<()> {
    writeln!(output, "Available chips:")?;
    let families = client.list_chip_families().await?;
    for family in families {
        writeln!(output, "{}", family.name)?;
        writeln!(output, "    Variants:")?;
        for variant in family.variants {
            writeln!(output, "        {}", variant.name)?;
        }
    }
    Ok(())
}

/// Print all the available families and their contained chips to the
/// commandline.
pub async fn print_chip_info(
    client: &RpcClient,
    mut output: impl Write,
    name: &str,
) -> anyhow::Result<()> {
    writeln!(output, "{name}")?;
    let target = client.chip_info(name).await?;
    writeln!(output, "Cores ({}):", target.cores.len())?;
    for core in target.cores {
        writeln!(
            output,
            "    - {} ({:?})",
            core.name.to_ascii_lowercase(),
            core.core_type
        )?;
    }

    fn get_range_len(range: &std::ops::Range<u64>) -> u64 {
        range.end - range.start
    }

    for memory in target.memory_map {
        let range = memory.region.address_range();
        let size = ByteSize(get_range_len(&range)).display().iec();
        let kind = match &memory.region {
            MemoryRegion::Ram(_) => "RAM",
            MemoryRegion::Generic(_) => "Generic",
            MemoryRegion::Nvm(_) => "NVM",
        };
        writeln!(output, "{kind}: {range:#010x?} ({size})")?;

        if let MemoryRegion::Nvm(nvm) = memory.region {
            let access = access_names(nvm.access.unwrap_or_default());
            writeln!(output, "    Access: {access}")?;
            print_flash_algorithms(&mut output, &memory.flash_algorithms)?;
        }
    }
    Ok(())
}

fn print_flash_algorithms(
    output: &mut impl Write,
    algorithms: &[FlashAlgorithm],
) -> anyhow::Result<()> {
    if algorithms.is_empty() {
        writeln!(output, "    Flash algorithms: none")?;
        return Ok(());
    }

    writeln!(output, "    Flash algorithms:")?;
    for algorithm in algorithms {
        let default = if algorithm.default { " (default)" } else { "" };
        writeln!(output, "        - {}{default}", algorithm.name)?;

        let page_size = exact_size(algorithm.page_size.into());
        writeln!(output, "          Page size: {page_size}")?;

        writeln!(output, "          Sectors:")?;
        for sectors in &algorithm.sectors {
            let range = sectors.start..sectors.start + sectors.length;
            let size = exact_size(sectors.blocksize);
            writeln!(output, "            {range:#010x?}: {size}")?;
        }
    }
    Ok(())
}

/// Formats a size without the rounding that would show 1040 bytes as 1.0 KiB.
fn exact_size(bytes: u64) -> String {
    if bytes.is_multiple_of(1024) {
        ByteSize(bytes).display().iec().to_string()
    } else {
        format!("{bytes} B")
    }
}

fn access_names(access: MemoryAccess) -> String {
    let names = [
        (access.read, "read"),
        (access.write, "write"),
        (access.execute, "execute"),
        (access.boot, "boot"),
    ]
    .into_iter()
    .filter_map(|(allowed, name)| allowed.then_some(name))
    .collect::<Vec<_>>();

    if names.is_empty() {
        String::from("none")
    } else {
        names.join(", ")
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::future::Future;
    use std::sync::Arc;

    async fn run_on_local_server<F, Fut>(f: F)
    where
        F: Fn(RpcClient) -> Fut,
        Fut: Future<Output = ()>,
    {
        use crate::rpc::functions::RpcApp;

        // Create a local server to run commands against.
        let probe_broker = Arc::new(crate::rpc::probe_broker::ProbeBroker::new());
        let (local_server, tx, rx) = RpcApp::create_server(
            16,
            crate::rpc::functions::ProbeAccess::All,
            probe_broker,
            crate::rpc::functions::HostFiles::Allow,
        );
        let handle = tokio::spawn(async move { local_server.run().await });

        // Run the command locally.
        let client = RpcClient::new_local_from_wire(tx, rx);

        f(client).await;

        // Wait for the server to shut down
        if let Err(e) = handle.await {
            tracing::warn!("local RPC server task failed during test: {e}");
        }
    }

    #[tokio::test]
    async fn single_chip_output() {
        run_on_local_server(|client| {
            async move {
                let mut buff = Vec::new();

                print_chip_info(&client, &mut buff, "nrf52840_xxaa")
                    .await
                    .unwrap();

                // output should be valid utf8
                let output = String::from_utf8(buff).unwrap();

                insta::assert_snapshot!(output);
            }
        })
        .await;
    }

    #[tokio::test]
    async fn chip_output_lists_all_flash_algorithms_of_a_region() {
        run_on_local_server(|client| async move {
            let mut buff = Vec::new();

            print_chip_info(&client, &mut buff, "nRF51422_xxAA")
                .await
                .unwrap();

            insta::assert_snapshot!(String::from_utf8(buff).unwrap());
        })
        .await;
    }

    #[tokio::test]
    async fn multiple_chip_output() {
        run_on_local_server(|client| async move {
            let mut buff = Vec::new();

            let error = print_chip_info(&client, &mut buff, "nrf52")
                .await
                .unwrap_err();

            insta::assert_snapshot!(error.to_string());
        })
        .await;
    }
}
