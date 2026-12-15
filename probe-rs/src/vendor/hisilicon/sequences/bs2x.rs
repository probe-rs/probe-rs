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

