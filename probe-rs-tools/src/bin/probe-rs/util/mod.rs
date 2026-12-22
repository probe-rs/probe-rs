#[cfg(test)]
pub mod busy_lister;
pub mod cargo;
pub mod cli;
pub mod common_options;
pub mod device_settings;
pub mod devices;
pub mod flash;
pub mod logging;
#[cfg(feature = "remote")]
pub mod memory_limit;
pub mod meta;
pub mod pwr;
pub mod rtt;
pub mod setup_hints;
pub mod stream_decoder;
pub mod style;
pub mod visualizer;

use std::num::ParseIntError;

/// Starts probe-rs as the process `name`, which `main` recognizes like `cargo-embed`.
#[cfg(any(target_os = "linux", all(feature = "remote", not(test))))]
pub fn own_command(name: &str) -> std::io::Result<std::process::Command> {
    // This path stays valid when an update replaces the file of the running process.
    let mut command = if cfg!(target_os = "linux") {
        std::process::Command::new("/proc/self/exe")
    } else {
        std::process::Command::new(std::env::current_exe()?)
    };
    command.arg(name);
    Ok(command)
}

pub fn parse_u64(input: &str) -> Result<u64, ParseIntError> {
    parse_int::parse(input)
}

pub fn parse_duration_secs(input: &str) -> Result<std::time::Duration, String> {
    let seconds = input
        .parse::<f64>()
        .map_err(|_| format!("`{input}` is not a number of seconds"))?;

    std::time::Duration::try_from_secs_f64(seconds).map_err(|error| error.to_string())
}
