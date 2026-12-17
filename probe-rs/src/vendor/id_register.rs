//! Chip detection by identification registers, for the
//! [`IdRegister`](ChipDetectionMethod::IdRegister) method.

use std::collections::HashMap;

use bitvec::field::BitField;
use probe_rs_target::{
    ApAddress,
    chip_detection::{
        ChipDetectionMethod, IdArchitecture, IdRegisterDetection, IdSelection, RegisterSpace,
    },
};

use crate::{
    Error,
    architecture::arm::{
        ApV2Address, ArmChipInfo, ArmDebugInterface, ArmError, FullyQualifiedApAddress,
        dp::{DpAddress, DpRegisterAddress},
    },
    config::Registry,
    probe::{BitSequence, DebugProbeError, JtagBatch, JtagChain, Probe, WireProtocol},
};

/// Identifies an ARM chip by its JEP106 code combined with identification registers. Returns the
/// target name.
pub(crate) fn identify_arm(
    registry: &Registry,
    interface: &mut dyn ArmDebugInterface,
    chip_info: &ArmChipInfo,
) -> Option<String> {
    let mut methods = registry.families().iter().flat_map(|family| {
        family
            .chip_detection
            .iter()
            .filter_map(ChipDetectionMethod::as_id_register)
            .filter_map(move |method| {
                let IdArchitecture::Arm(arm) = &method.architecture else {
                    return None;
                };
                let matches = arm.rom_table_manufacturer.or(family.manufacturer)
                    == Some(chip_info.manufacturer)
                    && arm.rom_table_part.is_none_or(|part| part == chip_info.part);
                matches.then_some((method, arm))
            })
    });

    let mut reader = Reader {
        interface,
        values: HashMap::new(),
        accessible: HashMap::new(),
    };

    methods
        .find_map(|(method, arm)| {
            let ap = match &arm.ap {
                Some(ap) => fully_qualified_ap(chip_info.access_port.dp(), ap),
                None => chip_info.access_port.clone(),
            };
            select_target(method, |space, address| reader.read(&ap, space, address))
        })
        .map(str::to_owned)
}

/// Identifies a RISC-V or Xtensa chip by the IDCODE of its TAP combined with identification
/// registers in memory, which `read_memory` reads. Returns the target name.
pub(crate) fn identify_jtag(
    registry: &Registry,
    idcode: u32,
    mut read_memory: impl FnMut(u64) -> Option<u32>,
) -> Option<String> {
    // Families share registers, so read each once. Failures are cached too.
    let mut values = HashMap::new();
    // The registers of the `Jtag` architecture are in memory.
    let mut read = |_space: RegisterSpace, address: u64| {
        *values.entry(address).or_insert_with(|| {
            let value = read_memory(address);
            match value {
                Some(value) => tracing::debug!("ID register {address:#010x}: {value:#010x}"),
                None => tracing::debug!("Failed to read the ID register {address:#010x}"),
            }
            value
        })
    };

    jtag_methods(registry, idcode)
        .find_map(|method| select_target(method, &mut read))
        .map(str::to_owned)
}

/// Identifies a chip by the IDCODE of a TAP of the JTAG chain alone, without attaching to it, for
/// the methods that read no register. Returns the target name.
pub(crate) fn identify_jtag_chain(
    registry: &Registry,
    probe: &mut Probe,
) -> Result<Option<String>, Error> {
    if !id_register_methods(registry).any(|method| chain_target(method).is_some()) {
        return Ok(None);
    }

    // JTAG capability does not imply that the probe is currently using JTAG.
    if probe.protocol() != Some(WireProtocol::Jtag) {
        return Ok(None);
    }
    let Some(mut chain) = probe.try_as_jtag_chain() else {
        return Ok(None);
    };

    let found = identify_tap(registry, &mut chain);
    chain.select(0)?;
    found
}

/// Reads the IDCODE of each TAP of the chain, until it identifies the chip.
fn identify_tap(registry: &Registry, chain: &mut JtagChain<'_>) -> Result<Option<String>, Error> {
    let tap_count = chain.scan_chain()?.len();
    for tap in 0..tap_count {
        chain.select(tap)?;

        let mut batch = JtagBatch::new();
        let ir = BitSequence::from_bytes(&1u32.to_le_bytes(), chain.params().irlen);
        chain.shift_ir(&mut batch, &ir);
        let handle = chain.exchange_dr(&mut batch, &BitSequence::repeat(false, 32));
        chain.run_test_idle(&mut batch, 0);
        let mut results = chain.run(batch)?;
        let idcode_bits = results
            .take(handle)
            .map_err(|_| Error::Probe(DebugProbeError::Other("missing IDCODE".into())))?;
        let idcode = idcode_bits.as_bits().load_le::<u32>();
        tracing::debug!("JTAG IDCODE of TAP {tap}: {idcode:#010x}");

        if let Some(target) = jtag_methods(registry, idcode).find_map(chain_target) {
            return Ok(Some(target.to_owned()));
        }
    }

    Ok(None)
}

/// Returns the target that `method` selects, if the registers of its fingerprint hold their
/// values. `read` reads a register by its space and address.
fn select_target(
    method: &IdRegisterDetection,
    mut read: impl FnMut(RegisterSpace, u64) -> Option<u32>,
) -> Option<&str> {
    let matches = method.fingerprint.iter().all(|register| {
        read(register.space, register.address).is_some_and(|value| register.matches(value))
    });
    if !matches {
        return None;
    }
    match &method.selection {
        IdSelection::Target(target) => Some(target),
        IdSelection::Selector(selector) => {
            selector.variant(read(selector.space, selector.address)?)
        }
    }
}

/// Returns the target of `method` if the IDCODE of a JTAG TAP alone identifies it.
fn chain_target(method: &IdRegisterDetection) -> Option<&str> {
    match &method.selection {
        IdSelection::Target(target)
            if matches!(method.architecture, IdArchitecture::Jtag(_))
                && method.fingerprint.is_empty() =>
        {
            Some(target)
        }
        _ => None,
    }
}

fn id_register_methods(registry: &Registry) -> impl Iterator<Item = &IdRegisterDetection> {
    registry
        .families()
        .iter()
        .flat_map(|family| &family.chip_detection)
        .filter_map(ChipDetectionMethod::as_id_register)
}

fn jtag_methods(registry: &Registry, idcode: u32) -> impl Iterator<Item = &IdRegisterDetection> {
    id_register_methods(registry).filter(move |method| {
            matches!(&method.architecture, IdArchitecture::Jtag(jtag) if jtag.idcode == idcode)
        })
}

fn fully_qualified_ap(dp: DpAddress, ap: &ApAddress) -> FullyQualifiedApAddress {
    match ap {
        ApAddress::V1(ap) => FullyQualifiedApAddress::v1_with_dp(dp, *ap),
        ApAddress::V2(ap) => FullyQualifiedApAddress::v2_with_dp(dp, ApV2Address::new(*ap)),
    }
}

/// Reads identification registers. Families share registers, so each is read once, and failures
/// are cached too.
struct Reader<'a> {
    interface: &'a mut dyn ArmDebugInterface,
    values: HashMap<(FullyQualifiedApAddress, RegisterSpace, u64), Option<u32>>,
    accessible: HashMap<FullyQualifiedApAddress, bool>,
}

impl Reader<'_> {
    fn read(
        &mut self,
        ap: &FullyQualifiedApAddress,
        space: RegisterSpace,
        address: u64,
    ) -> Option<u32> {
        if space == RegisterSpace::Memory && !self.is_accessible(ap) {
            return None;
        }

        let key = (ap.clone(), space, address);
        if let Some(value) = self.values.get(&key) {
            return *value;
        }

        let value = match space {
            RegisterSpace::Memory => self.read_memory(ap, address),
            RegisterSpace::Ap => self.interface.read_raw_ap_register(ap, address),
            RegisterSpace::Dp => {
                let address = DpRegisterAddress {
                    address: address as u8 & 0xf,
                    bank: Some(address as u8 >> 4),
                };
                self.interface.read_raw_dp_register(ap.dp(), address)
            }
        };
        let value = match value {
            Ok(value) => {
                tracing::debug!(?ap, "ID register {space:?} {address:#010x}: {value:#010x}");
                Some(value)
            }
            Err(error) => {
                tracing::debug!(
                    ?ap,
                    "Failed to read the ID register {space:?} {address:#010x}: {error}"
                );
                None
            }
        };
        self.values.insert(key, value);
        value
    }

    fn is_accessible(&mut self, ap: &FullyQualifiedApAddress) -> bool {
        if let Some(accessible) = self.accessible.get(ap) {
            return *accessible;
        }

        let status = self
            .interface
            .memory_interface(ap)
            .and_then(|mut memory| memory.generic_status());
        let accessible = matches!(status, Ok(status) if status.DeviceEn());
        if !accessible {
            tracing::debug!(?ap, ?status, "Cannot read the ID registers");
        }
        self.accessible.insert(ap.clone(), accessible);
        accessible
    }

    fn read_memory(&mut self, ap: &FullyQualifiedApAddress, address: u64) -> Result<u32, ArmError> {
        self.interface.memory_interface(ap)?.read_word_32(address)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use probe_rs_target::ScanChainElement;

    use super::identify_jtag_chain;
    use crate::{
        Error,
        config::Registry,
        probe::{
            BatchExecutionError, CommandResult, DebugProbe, DebugProbeError, JtagBatch,
            JtagChainAccess, JtagChainState, JtagOp, JtagProbe, Probe, Results, WireProtocol,
            jtag::chain::ChainParams,
        },
    };

    #[derive(Debug)]
    struct ProtocolProbe {
        protocol: WireProtocol,
        scans: Arc<AtomicUsize>,
        jtag_state: JtagChainState,
    }

    impl DebugProbe for ProtocolProbe {
        fn get_name(&self) -> &str {
            "protocol test probe"
        }

        fn speed_khz(&self) -> u32 {
            1_000
        }

        fn set_speed(&mut self, speed_khz: u32) -> Result<u32, DebugProbeError> {
            Ok(speed_khz)
        }

        fn attach(&mut self) -> Result<(), DebugProbeError> {
            Ok(())
        }

        fn detach(&mut self) -> Result<(), Error> {
            Ok(())
        }

        fn target_reset(&mut self) -> Result<(), DebugProbeError> {
            unreachable!()
        }

        fn target_reset_assert(&mut self) -> Result<(), DebugProbeError> {
            unreachable!()
        }

        fn set_reset_line_connected(&mut self, _connected: bool) {}

        fn target_reset_deassert(&mut self) -> Result<(), DebugProbeError> {
            unreachable!()
        }

        fn select_protocol(&mut self, protocol: WireProtocol) -> Result<(), DebugProbeError> {
            self.protocol = protocol;
            Ok(())
        }

        fn active_protocol(&self) -> Option<WireProtocol> {
            Some(self.protocol)
        }

        fn try_as_jtag_chain(&mut self) -> Option<crate::probe::JtagChain<'_>> {
            Some(crate::probe::JtagChain::new(self))
        }

        fn into_probe(self: Box<Self>) -> Box<dyn DebugProbe> {
            self
        }
    }

    impl JtagChainAccess for ProtocolProbe {
        fn chain_state(&mut self) -> &mut JtagChainState {
            &mut self.jtag_state
        }

        fn chain_state_ref(&self) -> &JtagChainState {
            &self.jtag_state
        }
    }

    impl JtagProbe for ProtocolProbe {
        fn run_batch(
            &mut self,
            batch: &JtagBatch,
        ) -> Result<crate::probe::Results, BatchExecutionError<DebugProbeError>> {
            self.scans.fetch_add(1, Ordering::Relaxed);

            let mut results = Results::new();
            for (id, op) in batch.iter() {
                if let JtagOp::Exchange {
                    data,
                    capture: true,
                } = op
                    && id.should_capture()
                {
                    results.push(id, CommandResult::VecU8(vec![0; data.len().div_ceil(8)]));
                }
            }
            Ok(results)
        }
    }

    /// A family that the IDCODE that [`ProtocolProbe`] reads, 0, identifies.
    const FAMILY: &str = "
name: Test Family
chip_detection:
- !IdRegister
  architecture: !Jtag
    idcode: 0x0
  target: Test Chip
variants:
- name: Test Chip
  cores:
  - name: main
    type: riscv
    core_access_options: !Riscv {}
  memory_map:
  - !Ram
    range:
      start: 0x20000000
      end: 0x20004000
    cores:
    - main
";

    #[test]
    fn jtag_chain_detection_only_scans_active_jtag_probes() {
        let mut registry = Registry::new();
        registry.add_target_family_from_yaml(FAMILY).unwrap();

        for (protocol, expected_scans, expected) in [
            (WireProtocol::Swd, 0, None),
            (WireProtocol::Jtag, 1, Some("Test Chip")),
        ] {
            let scans = Arc::new(AtomicUsize::new(0));
            let mut probe = probe(protocol, scans.clone());

            let detected = identify_jtag_chain(&registry, &mut probe).unwrap();

            assert_eq!(detected.as_deref(), expected);
            assert_eq!(scans.load(Ordering::Relaxed), expected_scans);
        }
    }

    #[test]
    fn jtag_chain_detection_needs_an_idcode_method() {
        let scans = Arc::new(AtomicUsize::new(0));
        let mut probe = probe(WireProtocol::Jtag, scans.clone());

        let detected = identify_jtag_chain(&Registry::new(), &mut probe).unwrap();

        assert_eq!(detected, None);
        assert_eq!(scans.load(Ordering::Relaxed), 0);
    }

    fn probe(protocol: WireProtocol, scans: Arc<AtomicUsize>) -> Probe {
        Probe::new(ProtocolProbe {
            protocol,
            scans,
            jtag_state: JtagChainState {
                scan_chain: vec![ScanChainElement {
                    name: None,
                    ir_len: Some(4),
                }],
                chain_params: ChainParams {
                    irlen: 4,
                    ..ChainParams::default()
                },
                ..JtagChainState::default()
            },
        })
    }
}
