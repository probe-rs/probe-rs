//! Tests the process that turns a USB port off and on, with a plain file as the port.
#![cfg(target_os = "linux")]

use std::{
    fs,
    process::{Child, Command},
    thread::sleep,
    time::Duration,
};

fn send_signal(process: &Child, signal: &str) {
    let status = Command::new("kill")
        .args([signal, &process.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn a_signal_does_not_leave_the_port_off() {
    let port = tempfile::tempdir().unwrap();
    let disable = port.path().join("disable");
    fs::write(&disable, "0").unwrap();

    let mut process = Command::new(env!("CARGO_BIN_EXE_probe-rs"))
        .arg("usb-power-cycle")
        .arg(port.path())
        .arg("1000")
        .spawn()
        .unwrap();
    while fs::read_to_string(&disable).unwrap() != "1" {
        assert!(process.try_wait().unwrap().is_none());
        sleep(Duration::from_millis(10));
    }
    for signal in ["-HUP", "-INT", "-QUIT", "-TERM"] {
        send_signal(&process, signal);
    }

    assert!(process.wait().unwrap().success());
    assert_eq!(fs::read_to_string(&disable).unwrap(), "0");
}
