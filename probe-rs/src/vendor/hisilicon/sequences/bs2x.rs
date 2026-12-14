//! BS2X debug port initialization.

use crate::architecture::arm::{
    ArmError, DapAccess,
    dp::{DpAccess, DpAddress, DpRegisterAddress, SelectV1},
    sequences::ArmDebugSequence,
};

/// Enables the BS2X debug access ports after power-on.
#[derive(Debug)]
pub struct Bs2x;

impl ArmDebugSequence for Bs2x {
    fn debug_port_start(
        &self,
        interface: &mut dyn DapAccess,
        dp: DpAddress,
    ) -> Result<(), ArmError> {
        self.debug_port_start_default(interface, dp)?;

        // The BS2X debug APs are not visible after power-on until this vendor
        // register is written. Follow HiSpark BurnTool's ConnectCore1.JLinkScript.
        // https://gitcode.com/HiSpark/fbb_burntool/blob/master/output/configure/config_BS2X-Jlink/JLinkScript/ConnectCore1.JLinkScript
        let debug_enable = DpRegisterAddress {
            address: 0x4,
            bank: Some(0xe),
        };
        interface.write_raw_dp_register(dp, debug_enable, 1)?;
        let _ = interface.read_raw_dp_register(dp, debug_enable)?;
        interface.write_dp_register(dp, SelectV1(0))?;
        interface.flush()
    }
}

#[cfg(all(test, feature = "builtin-targets"))]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use crate::{
        architecture::arm::{
            FullyQualifiedApAddress, RegisterAddress,
            communication_interface::ArmCommunicationInterface,
        },
        config::{DebugSequence, MemoryApExt, Registry},
        probe::fake_probe::FakeProbe,
    };

    #[test]
    fn bs21e_has_flash_algorithm_and_ap1() {
        let registry = Registry::from_builtin_families();
        let target = registry.get_target_by_name("BS21E").unwrap();
        assert!(
            target
                .flash_algorithms
                .iter()
                .any(|algo| algo.name == "bs21e-sfc")
        );
        assert_eq!(
            target.default_core().memory_ap(),
            Some(FullyQualifiedApAddress::v1_with_dp(DpAddress::Default, 1))
        );
    }

    #[test]
    fn debug_port_start_makes_ap1_visible() {
        let state = Arc::new(Mutex::new((0, false)));
        let mut probe = FakeProbe::new();
        let read_state = state.clone();
        probe.set_dap_register_read_handler(Box::new(move |address| {
            let (select, enabled) = *read_state.lock().unwrap();
            Ok(match address {
                RegisterAddress::DpRegister(register) => match (register.address, select & 0xf) {
                    (0, 0) => 0x5ba0_2477,
                    (4, 0) => 0xf000_0000,
                    (4, 0xe) => u32::from(enabled),
                    // SWD AP reads return their result through RDBUFF.
                    (0xc, 0) if enabled && select == 0x0100_00f0 => 0x7477_0001,
                    _ => 0,
                },
                _ => 0,
            })
        }));
        probe.set_dap_register_write_handler(Box::new(move |address, value| {
            let mut state = state.lock().unwrap();
            if let RegisterAddress::DpRegister(register) = address {
                match register.address {
                    8 => state.0 = value,
                    4 if state.0 == 0xe && value == 1 => state.1 = true,
                    _ => {}
                }
            }
            Ok(())
        }));

        let target = Registry::from_builtin_families()
            .get_target_by_name("BS21E")
            .unwrap();
        let DebugSequence::Arm(sequence) = target.debug_sequence else {
            panic!("BS21E requires an Arm debug sequence for SWD");
        };
        let mut interface = ArmCommunicationInterface::create_swd(
            Box::new(probe),
            Default::default(),
            sequence,
            false,
        );
        let dp = DpAddress::Default;
        interface.select_debug_port(dp).unwrap();
        let ap = FullyQualifiedApAddress::v1_with_dp(dp, 1);
        assert_eq!(
            interface.read_raw_ap_register(&ap, 0xfc).unwrap(),
            0x7477_0001
        );
    }
}
