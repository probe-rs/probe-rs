//! Chip detection by identification registers, for the
//! [`IdRegister`](ChipDetectionMethod::IdRegister) method.

use std::collections::HashMap;

use probe_rs_target::{
    ApAddress,
    chip_detection::{ChipDetectionMethod, IdRegister, RegisterSpace, RegisterWidth},
};

use crate::{
    architecture::arm::{
        ApV2Address, ArmChipInfo, ArmDebugInterface, ArmError, FullyQualifiedApAddress,
        dp::{DpAddress, DpRegisterAddress},
    },
    config::Registry,
};

/// Identifies the chip by its JEP106 code combined with an identification register. Returns the
/// target name.
pub(crate) fn identify(
    registry: &Registry,
    interface: &mut dyn ArmDebugInterface,
    chip_info: &ArmChipInfo,
) -> Option<String> {
    let methods = registry
        .families()
        .iter()
        .flat_map(|family| {
            family
                .chip_detection
                .iter()
                .filter_map(ChipDetectionMethod::as_id_register)
                .map(move |method| (family, method))
        })
        .filter(|(family, method)| {
            method.rom_table_manufacturer.or(family.manufacturer) == Some(chip_info.manufacturer)
                && method
                    .rom_table_part
                    .is_none_or(|part| part == chip_info.part)
        })
        .map(|(_, method)| method);

    let mut reader = Reader {
        interface,
        values: HashMap::new(),
        accessible: HashMap::new(),
    };

    for method in methods {
        let ap = match &method.ap {
            Some(ap) => fully_qualified_ap(chip_info.access_port.dp(), ap),
            None => chip_info.access_port.clone(),
        };
        let mut read = |register: &IdRegister| reader.read(&ap, register);

        let matches = method.matches().all(|(register, field, expected)| {
            read(register).is_some_and(|value| field.extract(value) == expected)
        });
        if !matches {
            continue;
        }
        let Some((register, field, targets)) = method.selector() else {
            continue;
        };
        let Some(value) = read(register) else {
            continue;
        };
        if let Some(target) = targets.get(&field.extract(value)) {
            return Some(target.clone());
        }
    }

    None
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
    values: HashMap<(FullyQualifiedApAddress, RegisterSpace, u64, RegisterWidth), Option<u32>>,
    accessible: HashMap<FullyQualifiedApAddress, bool>,
}

impl Reader<'_> {
    fn read(&mut self, ap: &FullyQualifiedApAddress, register: &IdRegister) -> Option<u32> {
        let (space, address) = (register.space, register.address);
        if space == RegisterSpace::Memory && !self.is_accessible(ap) {
            return None;
        }

        let width = register.width.unwrap_or(RegisterWidth::U32);
        let key = (ap.clone(), space, address, width);
        if let Some(value) = self.values.get(&key) {
            return *value;
        }

        let value = match space {
            RegisterSpace::Memory => self.read_memory(ap, address, width),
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

    fn read_memory(
        &mut self,
        ap: &FullyQualifiedApAddress,
        address: u64,
        width: RegisterWidth,
    ) -> Result<u32, ArmError> {
        let mut memory = self.interface.memory_interface(ap)?;
        match width {
            RegisterWidth::U8 => memory.read_word_8(address).map(u32::from),
            RegisterWidth::U16 => memory.read_word_16(address).map(u32::from),
            RegisterWidth::U32 => memory.read_word_32(address),
        }
    }
}
