//! Chip detection information.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_with::rust::maps_duplicate_key_is_error;

use crate::serialize::{hex_keys_indexmap, hex_option, hex_u_int};

/// Vendor-specific chip detection information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ChipDetectionMethod {
    /// Chip detection by identification registers in memory.
    IdRegister(IdRegisterDetection),

    /// Microchip ATSAM chip detection information.
    AtsamDsu(AtsamDsuDetection),

    /// Microchip DSU DID chip detection information, for DIDs with the PNMID/PNDID layout.
    MicrochipDsuDid(MicrochipDsuDidDetection),

    /// Espressif chip detection information.
    Espressif(EspressifDetection),

    /// Nordic Semiconductor FICR CONFIGID-based chip detection information.
    NordicConfigId(NordicConfigIdDetection),

    /// Nordic Semiconductor FICR INFO-based chip detection information.
    NordicFicrInfo(NordicFicrDetection),

    /// Infineon XMC4000 SCU chip detection information.
    InfineonXmcScu(InfineonXmcScuDetection),

    /// Infineon PSOC silicon ID chip detection information.
    InfineonPsocSiid(InfineonPsocSiidDetection),

    /// Renesas RA chip detection information.
    RenesasPnr(RenesasPnrDetection),

    /// WCH-Link probe-firmware-based chip detection.
    WchLink(WchLinkDetection),

    /// NXP MCXA SYSCON identification registers.
    NxpMcxa(NxpMcxaDetection),

    /// Wuhan Xinyuan CW32 factory digital-signature detection.
    Cw32Signature(Cw32SignatureDetection),

    /// Texas Instruments ICEPick and FCFG1 USER_ID chip detection information.
    TiIcepick(TiIcepickDetection),

    /// Texas Instruments CFG-AP chip detection information.
    TiCfgAp(TiCfgApDetection),
}

impl ChipDetectionMethod {
    /// Returns the identification register detection information if available.
    pub fn as_id_register(&self) -> Option<&IdRegisterDetection> {
        if let Self::IdRegister(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the ATSAM detection information if available.
    pub fn as_atsam_dsu(&self) -> Option<&AtsamDsuDetection> {
        if let Self::AtsamDsu(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the Microchip DSU DID detection information if available.
    pub fn as_microchip_dsu_did(&self) -> Option<&MicrochipDsuDidDetection> {
        if let Self::MicrochipDsuDid(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the Espressif detection information if available.
    pub fn as_espressif(&self) -> Option<&EspressifDetection> {
        if let Self::Espressif(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the Nordic CONFIGID detection information if available.
    pub fn as_nordic_configid(&self) -> Option<&NordicConfigIdDetection> {
        if let Self::NordicConfigId(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the Nordic FICR detection information if available.
    pub fn as_nordic_ficr(&self) -> Option<&NordicFicrDetection> {
        if let Self::NordicFicrInfo(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the Infineon XMC SCU detection information if available.
    pub fn as_infineon_xmc_scu(&self) -> Option<&InfineonXmcScuDetection> {
        if let Self::InfineonXmcScu(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the Infineon PSOC silicon ID detection information if available.
    pub fn as_infineon_psoc_siid(&self) -> Option<&InfineonPsocSiidDetection> {
        if let Self::InfineonPsocSiid(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the Renesas detection information if available.
    pub fn as_renesas_pnr(&self) -> Option<&RenesasPnrDetection> {
        if let Self::RenesasPnr(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the WCH-Link detection information if available.
    pub fn as_wch_link(&self) -> Option<&WchLinkDetection> {
        if let Self::WchLink(v) = self {
            Some(v)
        } else {
            None
        }
    }

    /// Returns the CW32 signature detection information if available.
    pub fn as_cw32_signature(&self) -> Option<&Cw32SignatureDetection> {
        if let Self::Cw32Signature(v) = self {
            Some(v)
        } else {
            None
        }
    }
}

/// Microchip ATSAM chip detection information when the device contains a DSU.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AtsamDsuDetection {
    /// DSU DID register, Processor field
    pub processor: u8,

    /// DSU DID register, Family field
    pub family: u8,

    /// DSU DID register, Series field
    pub series: u8,

    /// Devsel => Target field value
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u8, String>,
}

/// Microchip chip detection information when the device contains a DSU whose DID register has the
/// VER, PNMID, PNDID, MANID and FV fields, such as the PIC32CM PL10.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MicrochipDsuDidDetection {
    /// Address of the DSU DID register
    #[serde(serialize_with = "hex_u_int")]
    pub did_address: u32,

    /// DSU DID register, Part Number Mask ID (PNMID) field
    #[serde(serialize_with = "hex_u_int")]
    pub pnmid: u8,

    /// Part Number Device ID (PNDID) => Target name
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u8, String>,
}

/// Chip detection by identification registers in memory.
///
/// It is only tried on chips whose ROM table reports the manufacturer of the family.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "UncheckedIdRegisterDetection")]
pub struct IdRegisterDetection {
    /// Part number that the ROM table must report. Any part number matches if not set.
    #[serde(serialize_with = "hex_option")]
    pub rom_table_part: Option<u16>,

    /// The registers and their fields. One of the field selects the target.
    pub registers: Vec<IdRegister>,
}

impl IdRegisterDetection {
    /// Returns the fields that must hold a value, with their register and the value.
    pub fn matches(&self) -> impl Iterator<Item = (&IdRegister, &BitField, u32)> {
        self.fields()
            .filter_map(|(register, field, rule)| match rule {
                FieldRule::Equals(value) => Some((register, field, *value)),
                _ => None,
            })
    }

    /// Returns the field that selects the target, with its register and the field value =>
    /// Target name map.
    pub fn selector(&self) -> Option<(&IdRegister, &BitField, &IndexMap<u32, String>)> {
        self.fields()
            .find_map(|(register, field, rule)| match rule {
                FieldRule::Select(targets) => Some((register, field, targets)),
                _ => None,
            })
    }

    fn fields(&self) -> impl Iterator<Item = (&IdRegister, &BitField, &FieldRule)> {
        self.registers.iter().flat_map(|register| {
            register
                .fields
                .iter()
                .map(move |(field, rule)| (register, field, rule))
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedIdRegisterDetection {
    #[serde(default)]
    rom_table_part: Option<u16>,
    registers: Vec<IdRegister>,
}

impl TryFrom<UncheckedIdRegisterDetection> for IdRegisterDetection {
    type Error = String;

    fn try_from(unchecked: UncheckedIdRegisterDetection) -> Result<Self, Self::Error> {
        let detection = IdRegisterDetection {
            rom_table_part: unchecked.rom_table_part,
            registers: unchecked.registers,
        };

        for register in &detection.registers {
            let width = u8::from(register.width.unwrap_or(RegisterWidth::U32));
            let mut used = 0u32;
            for (field, rule) in &register.fields {
                if field.msb >= width {
                    return Err(format!(
                        "field {field} does not fit in the {width}-bit register at {:#x}",
                        register.address
                    ));
                }
                if used & field.mask() != 0 {
                    return Err(format!(
                        "field {field} overlaps another field of the register at {:#x}",
                        register.address
                    ));
                }
                used |= field.mask();

                let too_large = |value: u32| value & !(field.mask() >> field.lsb) != 0;
                match rule {
                    FieldRule::Ignored => {}
                    FieldRule::Equals(value) if too_large(*value) => {
                        return Err(format!("value {value:#x} does not fit in field {field}"));
                    }
                    FieldRule::Equals(_) => {}
                    FieldRule::Select(targets) => {
                        if let Some(value) = targets.keys().find(|value| too_large(**value)) {
                            return Err(format!("value {value:#x} does not fit in field {field}"));
                        }
                    }
                }
            }
        }

        let selectors = detection
            .fields()
            .filter(|(_, _, rule)| matches!(rule, FieldRule::Select(_)))
            .count();
        if selectors != 1 {
            return Err(format!(
                "expected exactly one field that selects the target, found {selectors}"
            ));
        }

        Ok(detection)
    }
}

/// An identification register.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdRegister {
    /// Address of the register.
    #[serde(serialize_with = "hex_u_int")]
    pub address: u64,

    /// Access width of the register, 32 bits if not set.
    #[serde(default)]
    pub width: Option<RegisterWidth>,

    /// The fields of the register, and what is done with their value.
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub fields: IndexMap<BitField, FieldRule>,
}

/// A field of a register, written `<name>_<msb>_<lsb>`, e.g. `pnmid_27_20`.
///
/// The name only describes the field.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BitField {
    /// Name of the field.
    pub name: String,
    /// The most significant bit of the field.
    pub msb: u8,
    /// The least significant bit of the field.
    pub lsb: u8,
}

impl BitField {
    /// Returns the bits of the field, in place.
    pub fn mask(&self) -> u32 {
        (u32::MAX >> (31 - self.msb)) & (u32::MAX << self.lsb)
    }

    /// Returns the field of the register `value`, shifted down to bit 0.
    pub fn extract(&self, value: u32) -> u32 {
        (value & self.mask()) >> self.lsb
    }
}

impl std::fmt::Display for BitField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}_{}_{}", self.name, self.msb, self.lsb)
    }
}

impl TryFrom<String> for BitField {
    type Error = String;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        let error = || format!("expected a field written <name>_<msb>_<lsb>, found {key:?}");

        let mut parts = key.rsplitn(3, '_');
        let (Some(lsb), Some(msb), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(error());
        };
        let (Ok(msb), Ok(lsb)) = (msb.parse::<u8>(), lsb.parse::<u8>()) else {
            return Err(error());
        };
        if name.is_empty() {
            return Err(error());
        }
        if msb < lsb || msb > 31 {
            return Err(format!(
                "field {key:?} must have its most significant bit first, at most 31"
            ));
        }

        Ok(Self {
            name: name.to_owned(),
            msb,
            lsb,
        })
    }
}

impl From<BitField> for String {
    fn from(field: BitField) -> Self {
        field.to_string()
    }
}

/// What is done with the value of a register field.
///
/// In a target description, a number is [`Equals`](Self::Equals), a map is
/// [`Select`](Self::Select) and `~` is [`Ignored`](Self::Ignored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldRule {
    /// The value is not checked. The field is only listed to describe the register.
    Ignored,

    /// The field must hold this value.
    Equals(u32),

    /// The value selects the target: field value => Target name.
    Select(IndexMap<u32, String>),
}

/// [`FieldRule`] in formats that are not human-readable, which cannot tell the variants apart by
/// their value.
#[derive(Serialize, Deserialize)]
#[serde(rename = "FieldRule")]
enum TaggedFieldRule {
    Ignored,
    Equals(u32),
    Select(IndexMap<u32, String>),
}

impl Serialize for FieldRule {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !serializer.is_human_readable() {
            let tagged = match self {
                FieldRule::Ignored => TaggedFieldRule::Ignored,
                FieldRule::Equals(value) => TaggedFieldRule::Equals(*value),
                FieldRule::Select(targets) => TaggedFieldRule::Select(targets.clone()),
            };
            return tagged.serialize(serializer);
        }

        match self {
            FieldRule::Ignored => serializer.serialize_unit(),
            FieldRule::Equals(value) => hex_u_int(value, serializer),
            FieldRule::Select(targets) => hex_keys_indexmap(targets, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for FieldRule {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !deserializer.is_human_readable() {
            return Ok(match TaggedFieldRule::deserialize(deserializer)? {
                TaggedFieldRule::Ignored => FieldRule::Ignored,
                TaggedFieldRule::Equals(value) => FieldRule::Equals(value),
                TaggedFieldRule::Select(targets) => FieldRule::Select(targets),
            });
        }
        deserializer.deserialize_any(FieldRuleVisitor)
    }
}

struct FieldRuleVisitor;

impl<'de> serde::de::Visitor<'de> for FieldRuleVisitor {
    type Value = FieldRule;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a field value, a map of field values to target names, or ~")
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<FieldRule, E> {
        Ok(FieldRule::Ignored)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<FieldRule, E> {
        Ok(FieldRule::Ignored)
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<FieldRule, E> {
        u32::try_from(value)
            .map(FieldRule::Equals)
            .map_err(|_| E::invalid_value(serde::de::Unexpected::Unsigned(value), &self))
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<FieldRule, E> {
        u32::try_from(value)
            .map(FieldRule::Equals)
            .map_err(|_| E::invalid_value(serde::de::Unexpected::Signed(value), &self))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<FieldRule, A::Error> {
        let mut targets = IndexMap::new();
        while let Some((value, target)) = map.next_entry::<u32, String>()? {
            if targets.insert(value, target).is_some() {
                return Err(serde::de::Error::custom(format!(
                    "duplicate field value {value:#x}"
                )));
            }
        }
        Ok(FieldRule::Select(targets))
    }
}

/// The access width of a register, in bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub enum RegisterWidth {
    /// 8 bits
    U8,
    /// 16 bits
    U16,
    /// 32 bits
    U32,
}

impl TryFrom<u8> for RegisterWidth {
    type Error = String;

    fn try_from(bits: u8) -> Result<Self, Self::Error> {
        match bits {
            8 => Ok(Self::U8),
            16 => Ok(Self::U16),
            32 => Ok(Self::U32),
            _ => Err(format!(
                "unsupported register width {bits}, expected 8, 16 or 32"
            )),
        }
    }
}

impl From<RegisterWidth> for u8 {
    fn from(width: RegisterWidth) -> Self {
        match width {
            RegisterWidth::U8 => 8,
            RegisterWidth::U16 => 16,
            RegisterWidth::U32 => 32,
        }
    }
}

/// Espressif chip detection information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EspressifDetection {
    /// Debug module IDCODE
    #[serde(serialize_with = "hex_u_int")]
    pub idcode: u32,

    /// Address of the magic chip value
    #[serde(serialize_with = "hex_u_int")]
    pub magic_address: u32,

    /// Magic chip value => Target name.
    ///
    /// Can be empty if the IDCODE is chip-unique and the family has a single variant.
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u32, String>,
}

/// Nordic FICR CONFIGID-based chip detection information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NordicConfigIdDetection {
    /// FICR CONFIGID address
    #[serde(serialize_with = "hex_u_int")]
    pub configid_address: u32,

    /// CONFIGID.HWID => Target name.
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub hwid: IndexMap<u32, String>,
}

/// Nordic FICR INFO-based chip detection information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NordicFicrDetection {
    /// FICR INFO.PART address
    #[serde(serialize_with = "hex_u_int")]
    pub part_address: u32,

    /// FICR INFO.VARIANT address
    #[serde(serialize_with = "hex_u_int")]
    pub variant_address: u32,

    /// The value of INFO.PART
    #[serde(serialize_with = "hex_u_int")]
    pub part: u32,

    /// INFO.VARIANT => Target name.
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u32, String>,
}

/// Infineon XMC4000 SCU chip detection information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InfineonXmcScuDetection {
    /// Chip partid
    #[serde(serialize_with = "hex_u_int")]
    pub part: u16,

    /// SCU_IDCHIP register value, bits \[19:4\]
    #[serde(serialize_with = "hex_u_int")]
    pub scu_id: u32,

    /// Flash size in kB => Target name.
    // Intentionally not hex-keyed, sizes look better in decimal.
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u32, String>,
}

/// Infineon PSOC SIID chip detection information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InfineonPsocSiidDetection {
    /// Chip family ID
    #[serde(serialize_with = "hex_u_int")]
    pub family_id: u16,

    /// Silicon ID => Target name.
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub silicon_ids: IndexMap<u16, String>,
}

/// Renesas RA chip detection information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenesasPnrDetection {
    /// Part number from `TARGETID`
    #[serde(serialize_with = "hex_u_int")]
    pub target_id: u16,

    /// `true` if the part number is stored with the last character at the lowest address.
    #[serde(default)]
    pub reverse_string: bool,

    /// Location of the first MCU part number register
    /// <https://en-support.renesas.com/knowledgeBase/21397541>
    #[serde(serialize_with = "hex_u_int")]
    pub mcu_pn_base: u32,
}

/// WCH-Link probe-firmware-based chip detection information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WchLinkDetection {
    /// Mask applied to the probe's `chip_id` before lookup.
    #[serde(serialize_with = "hex_u_int")]
    pub mask: u32,

    /// `(chip_id & mask)` => Target name.
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u32, String>,

    /// Optional post-attach SRAM/CODE split lookup keyed by `(chip_id & mask)`.
    /// Resolves a WCH variant whose code/RAM partition is OB-configurable.
    #[serde(default)]
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub ob_code_ram_splits: IndexMap<u32, ObCodeRamSplit>,
}

/// Per-`chip_id` SRAM/CODE split table — read one OB byte over the debug
/// interface and look the masked value up to pick the right variant.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObCodeRamSplit {
    /// Flash address of the OB byte to read.
    #[serde(serialize_with = "hex_u_int")]
    pub address: u64,

    /// Bitmask applied to the read byte before lookup.
    #[serde(serialize_with = "hex_u_int")]
    pub mask: u8,

    /// `(read_byte & mask)` => Target name.
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u8, String>,
}

/// NXP MCXA chip detection using the SYSCON JTAG_ID and DEVICE_TYPE registers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NxpMcxaDetection {
    /// Address of SYSCON.JTAG_ID. DEVICE_TYPE is the following 32-bit register.
    #[serde(serialize_with = "hex_u_int")]
    pub register_address: u32,

    /// Expected JTAG_ID, excluding its revision field (bits 31:28).
    #[serde(serialize_with = "hex_u_int")]
    pub jtag_id: u32,

    /// DEVICE_TYPE.DEVICE_TYPE_NUM (bits 15:0) => Target name.
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u16, String>,
}

/// Wuhan Xinyuan (CMSemicon) CW32 chip detection via the factory
/// digital-signature region.
///
/// Every CW32 device stores an ASCII part-number string (plus pin count,
/// flash/RAM sizes and a UID) in a factory-programmed signature region
/// (ROM_Factory), readable through the standard debug port. The signature
/// base differs per series; layouts come from the vendor SDK's
/// `cw32xx_digitalsign.h`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cw32SignatureDetection {
    /// Address of the ASCII part-number string.
    #[serde(serialize_with = "hex_u_int")]
    pub type_address: u32,

    /// Part-number prefix => target name, checked in declaration order.
    ///
    /// Part numbers carry a package suffix (e.g. `CW32L012C8T6`), so a
    /// prefix can be either an exact variant name or the series name when
    /// the family maps the whole series onto a single target.
    pub variants: IndexMap<String, String>,
}

/// Texas Instruments chip detection information for chips behind an ICEPick JTAG router.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TiIcepickDetection {
    /// ICEPick ID code, without its version field (bits 31:28).
    #[serde(serialize_with = "hex_u_int")]
    pub icepick_id: u32,

    /// FCFG1 USER_ID matches, checked in declaration order. The first target also selects the
    /// debug sequence that reaches the chip.
    pub variants: Vec<TiUserIdVariant>,
}

/// A target that matches the FCFG1 USER_ID register.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TiUserIdVariant {
    /// USER_ID bits compared to `value`. 0 matches any USER_ID.
    #[serde(default, serialize_with = "hex_u_int")]
    pub mask: u32,

    /// Expected USER_ID bits.
    #[serde(default, serialize_with = "hex_u_int")]
    pub value: u32,

    /// Target name.
    pub target: String,
}

/// Texas Instruments chip detection information from the CFG-AP PARTID register.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TiCfgApDetection {
    /// PARTID variant and part fields (bits 23:0) => Target name.
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u32, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id_register(yaml: &str) -> Result<IdRegisterDetection, yaml_serde::Error> {
        yaml_serde::from_str(yaml)
    }

    const DSU_DID: &str = "
        rom_table_part: 0xcd0
        registers:
        - address: 0x41002120
          fields:
            ver_31_28: ~
            pnmid_27_20: 0xba
            pndid_19_12: { 0xa: Chip }
            manid_11_1: 0x29
            fv_0_0: 1";

    #[test]
    fn id_register_fields() {
        let method: ChipDetectionMethod =
            yaml_serde::from_str(&format!("!IdRegister\n{DSU_DID}")).unwrap();
        let method = method.as_id_register().unwrap();

        let matches = method
            .matches()
            .map(|(_, field, value)| (field.to_string(), value))
            .collect::<Vec<_>>();
        assert_eq!(
            matches,
            [
                ("pnmid_27_20".to_owned(), 0xba),
                ("manid_11_1".to_owned(), 0x29),
                ("fv_0_0".to_owned(), 1)
            ]
        );

        let did = 0x0ba0_a053;
        let (register, field, targets) = method.selector().unwrap();
        assert_eq!(register.address, 0x41002120);
        assert_eq!(field.mask(), 0x000f_f000);
        assert_eq!(targets[&field.extract(did)], "Chip");
    }

    #[test]
    fn id_register_full_width_field() {
        let field = BitField::try_from("part_31_0".to_owned()).unwrap();
        assert_eq!(field.mask(), u32::MAX);
        assert_eq!(field.extract(0x52805), 0x52805);
    }

    #[test]
    fn id_register_round_trips() {
        let method = id_register(DSU_DID).unwrap();
        let yaml = yaml_serde::to_string(&method).unwrap();
        let round_tripped = id_register(&yaml.replace('\'', "")).unwrap();
        assert_eq!(
            round_tripped.registers[0].fields,
            method.registers[0].fields
        );
    }

    #[test]
    fn id_register_rejects_invalid_fields() {
        for (fields, error) in [
            ("pnmid: 0xba", "<name>_<msb>_<lsb>"),
            ("pnmid_20_27: 0xba", "most significant bit first"),
            ("pnmid_32_20: 0xba", "most significant bit first"),
            ("pnmid_27_20: 0x1ba", "does not fit"),
            ("pnmid_27_20: { 0x1ba: Chip }", "does not fit"),
            ("pnmid_27_20: 0xba\n            pndid_20_12: ~", "overlaps"),
            ("pnmid_27_20: 0xba", "exactly one field"),
            (
                "a_7_0: { 0x1: A }\n            b_15_8: { 0x1: B }",
                "exactly one field",
            ),
        ] {
            let yaml = format!(
                "registers:\n        - address: 0x0\n          fields:\n            {fields}"
            );
            let result = id_register(&yaml);
            assert!(
                result
                    .as_ref()
                    .is_err_and(|e| e.to_string().contains(error)),
                "{fields}: {result:?}"
            );
        }
    }

    #[test]
    fn id_register_rejects_field_outside_width() {
        let result = id_register(
            "registers:\n- address: 0x0\n  width: 8\n  fields:\n    devsel_15_0: { 0x1: A }",
        );
        assert!(result.is_err_and(|e| e.to_string().contains("does not fit")));
    }

    #[test]
    fn id_register_rejects_unsupported_width() {
        let result = id_register("registers:\n- address: 0x0\n  width: 24\n  fields: {}");
        assert!(result.is_err());
    }

    #[cfg(feature = "postcard")]
    #[test]
    fn id_register_postcard_round_trips() {
        let method = id_register(DSU_DID).unwrap();
        let bytes = postcard::to_stdvec(&method).unwrap();
        let round_tripped: IdRegisterDetection = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(
            round_tripped.registers[0].fields,
            method.registers[0].fields
        );
    }
}
