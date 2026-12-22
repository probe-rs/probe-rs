//! Public-API integration tests over emulated wire-level debug targets for `probe-rs`.
//!
//! `FakeProbe` implements `BitbangJtag` and `BitbangSwd` along with the public
//! probe identity traits, and `probe-rs` lowers JTAG-DP, DMI, XDM, and SWD
//! transactions onto those wires. Tests reach `probe-rs` only through its public API.

mod arm_model;
mod riscv_model;
mod xtensa_model;

mod model;
mod probe;

pub use model::{
    ARM_A_DEBUG_BASE, ARM_V8A_CTI_BASE, ARM_V8A_DEBUG_BASE, DWT_BASE, DWT_COMP0, DWT_CTRL,
    DWT_FUNCTION0, DWT_MASK0, TargetHandle,
};
pub use probe::FakeProbe;
pub use xtensa_model::InjectedExecError;

use probe_rs::{
    Permissions, Session,
    config::{Registry, TargetSelector},
    probe::{Probe, WireProtocol},
};

/// Attach to a Cortex-M3 target over SWD or JTAG through public APIs.
pub fn attach_cortex_m3(
    target: TargetHandle,
    protocol: WireProtocol,
) -> Result<Session, probe_rs::Error> {
    let mut probe = Probe::new(FakeProbe::new(target, protocol));
    probe.select_protocol(protocol)?;
    let registry = Registry::from_builtin_families();
    probe.attach_with_registry(
        TargetSelector::Unspecified("Cortex-M3".to_owned()),
        Permissions::new(),
        &registry,
    )
}

/// Register a target family from target YAML and attach to `chip_name`.
pub fn attach_from_yaml(
    target: TargetHandle,
    protocol: WireProtocol,
    yaml: &str,
    chip_name: &str,
) -> Result<Session, probe_rs::Error> {
    let mut probe = Probe::new(FakeProbe::new(target, protocol));
    probe.select_protocol(protocol)?;
    let mut registry = Registry::from_builtin_families();
    registry
        .add_target_family_from_yaml(yaml)
        .map_err(probe_rs::Error::ChipNotFound)?;
    probe.attach_with_registry(
        TargetSelector::Unspecified(chip_name.to_owned()),
        Permissions::new(),
        &registry,
    )
}
