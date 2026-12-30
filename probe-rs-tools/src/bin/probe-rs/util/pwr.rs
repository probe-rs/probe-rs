//! Helpers for usb power control

use std::time::Duration;
#[cfg(target_os = "linux")]
use std::{
    ffi::OsString,
    path::Path,
    process::{Command, Stdio},
};

#[cfg(target_os = "linux")]
use anyhow::Context as _;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use nusb::{DeviceInfo, MaybeFuture as _};
use probe_rs::probe::DebugProbeSelector;

/// Turns the USB port of `probe` off for `off_time`. Fails before that if several devices match.
pub fn power_cycle(probe: DebugProbeSelector, off_time: Duration) -> Result<()> {
    let DebugProbeSelector::Usb(mut selector) = probe else {
        bail!("power cycling only works for USB probes, not {probe}");
    };
    // The whole device loses its power.
    selector.interface = None;

    let mut devices = nusb::list_devices()
        .wait()?
        .filter(|device| selector.matches(device));
    let device = devices
        .next()
        .ok_or_else(|| anyhow!("no USB device found for {selector}"))?;
    if devices.next().is_some() {
        bail!("several USB devices match {selector}, so probe-rs cannot choose the USB port");
    }

    power_cycle_device(&device, off_time)
}

/// The name of the process that turns a USB port off and on.
#[cfg(target_os = "linux")]
pub const POWER_CYCLE_PROCESS: &str = "usb-power-cycle";

/// Another process turns the port off and on, so that the port does not stay off if this process
/// ends in between.
#[cfg(target_os = "linux")]
fn power_cycle_device(device: &DeviceInfo, off_time: Duration) -> Result<()> {
    // This path stays valid when an update replaces the file of the running process.
    let output = Command::new("/proc/self/exe")
        .arg(POWER_CYCLE_PROCESS)
        .arg(device.sysfs_path().join("port"))
        .arg(off_time.as_millis().to_string())
        .env_remove("RUST_BACKTRACE")
        .env_remove("RUST_LIB_BACKTRACE")
        .stdin(Stdio::null())
        .output()?;
    if output.status.code().is_none() {
        bail!("the USB port can still be off: {}", output.status);
    }
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        bail!("{}", error.trim_start_matches("Error: ").trim_end());
    }
    Ok(())
}

/// Runs this process as [`POWER_CYCLE_PROCESS`]. The arguments are the name of the process, the
/// directory of the port, and the time without power in milliseconds.
#[cfg(target_os = "linux")]
pub fn run_power_cycle_process(args: &[OsString]) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let [_, port, off_time] = args else {
        bail!("only probe-rs can start this process");
    };
    let off_time = off_time.to_str().and_then(|time| time.parse().ok());
    let off_time = Duration::from_millis(off_time.context("the time is not a number")?);

    // After a signal had a listener once, it no longer ends the process.
    for kind in [
        SignalKind::hangup(),
        SignalKind::interrupt(),
        SignalKind::quit(),
        SignalKind::terminate(),
    ] {
        drop(signal(kind)?);
    }

    power_cycle_port(Path::new(port), off_time)
}

#[cfg(target_os = "linux")]
fn power_cycle_port(port: &Path, off_time: Duration) -> Result<()> {
    use rustix::fd::OwnedFd;
    use rustix::fs::{Mode, OFlags};
    use std::fs::File;
    use std::io::Write;

    fn write_disable(port: &OwnedFd, value: &[u8]) -> std::io::Result<()> {
        let flags = OFlags::WRONLY | OFlags::TRUNC;
        let file = rustix::fs::openat(port, "disable", flags, Mode::empty())?;
        File::from(file).write_all(value)
    }

    // The device goes away with its power. The open directory of the port stays valid.
    let port = rustix::fs::open(port, OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;

    write_disable(&port, b"1")?;
    std::thread::sleep(off_time);
    write_disable(&port, b"0")?;

    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn power_cycle_device(_device: &DeviceInfo, _off_time: Duration) -> Result<()> {
    anyhow::bail!("USB power reset is only supported on linux")
}

#[cfg(all(feature = "remote", not(target_os = "linux")))]
/// Enable power control on all attached hubs
pub async fn power_enable() -> Result<()> {
    anyhow::bail!("USB power reset is only supported on linux")
}

#[cfg(all(feature = "remote", target_os = "linux"))]
/// Enable power control on all attached hubs
pub async fn power_enable() -> Result<()> {
    use std::fs;

    use tokio::time::sleep;
    use tracing::{info, warn};

    const USB_CLASS_HUB: u8 = 0x09;
    const MAX_ITERATIONS: usize = 5;

    info!("Enabling power to all hubs!");

    for iteration in 1..=MAX_ITERATIONS {
        info!(
            "Hub power enable iteration {}/{}",
            iteration, MAX_ITERATIONS
        );
        let mut any_enabled = false;

        for dev in nusb::list_devices().await? {
            // If the device is not a usb hub, continue

            use std::ffi::{OsStr, OsString};
            if dev.class() != USB_CLASS_HUB {
                continue;
            }

            let dev_path = dev.sysfs_path();
            info!("Enabling power for hub at: {dev_path:?}");

            let mut iface_name =
                OsString::from(dev_path.components().next_back().unwrap().as_os_str());
            iface_name.push(OsStr::new(":1.0"));

            let iface_path = dev_path.join(iface_name);
            info!("iface_path: {iface_path:?}");

            // Scan for port directories matching pattern {busdev}-port{number}
            let entries = match fs::read_dir(&iface_path) {
                Ok(entries) => entries,
                Err(e) => {
                    warn!("Failed to read hub directory {iface_path:?}: {e}");
                    continue;
                }
            };

            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => continue,
                };

                let file_name = entry.file_name();
                let name = file_name.to_string_lossy();

                // Match directories like "1-1.4-port1", "2-3-port5", etc.
                if name.contains("-port") && entry.path().is_dir() {
                    let disable_path = entry.path().join("disable");

                    // Read current state
                    let current_state = match fs::read_to_string(&disable_path) {
                        Ok(s) => s.trim().to_string(),
                        Err(e) => {
                            warn!("Failed to read disable file for port {name}: {e}");
                            continue;
                        }
                    };

                    if current_state == "0" {
                        // Already enabled, nothing to do
                        continue;
                    }

                    info!("Enabling port: {name} (current state: {current_state})");

                    match fs::write(&disable_path, b"0") {
                        Err(e) => {
                            warn!("Failed to enable port {name}: {e}");
                        }
                        Ok(_) => {
                            info!("Successfully enabled port {name}");
                            any_enabled = true;
                        }
                    }
                }
            }
        }

        if !any_enabled {
            info!("No more ports to enable, done");
            break;
        }

        if iteration < MAX_ITERATIONS {
            info!("Waiting 20s for new hubs to appear...");
            sleep(Duration::from_secs(20)).await;
        }
    }

    Ok(())
}
