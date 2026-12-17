//! Chip detection information.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_with::rust::maps_duplicate_key_is_error;

use jep106::JEP106Code;

use crate::ApAddress;
use crate::serialize::{hex_jep106_option, hex_keys_indexmap, hex_option, hex_u_int};

/// Vendor-specific chip detection information.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ChipDetectionMethod {
    /// Chip detection by identification registers in memory.
    IdRegister(IdRegisterDetection),

    /// Microchip DSU DID chip detection information, for DIDs with the PNMID/PNDID layout.
    MicrochipDsuDid(MicrochipDsuDidDetection),

    /// Espressif chip detection information.
    Espressif(EspressifDetection),

    /// Infineon XMC4000 SCU chip detection information.
    InfineonXmcScu(InfineonXmcScuDetection),

    /// Renesas RA chip detection information.
    RenesasPnr(RenesasPnrDetection),

    /// WCH-Link probe-firmware-based chip detection.
    WchLink(WchLinkDetection),

    /// Wuhan Xinyuan CW32 factory digital-signature detection.
    Cw32Signature(Cw32SignatureDetection),

    /// Texas Instruments ICEPick and FCFG1 USER_ID chip detection information.
    TiIcepick(TiIcepickDetection),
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

    /// Returns the Infineon XMC SCU detection information if available.
    pub fn as_infineon_xmc_scu(&self) -> Option<&InfineonXmcScuDetection> {
        if let Self::InfineonXmcScu(v) = self {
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

/// Chip detection by identification registers in memory, in an access port or in the debug port.
///
/// The method is tried on the chips that its architecture describes. Each register of the
/// fingerprint is read in the order listed and must hold its value, and then the target is selected
/// by a selector register, or directly. A fingerprint register listed first can keep the next
/// registers from being read, e.g. on chips where reading them would fault.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    try_from = "UncheckedIdRegisterDetection",
    into = "UncheckedIdRegisterDetection"
)]
pub struct IdRegisterDetection {
    /// The chips that the method is tried on, and how their registers are read.
    pub architecture: IdArchitecture,

    /// The registers that must hold a value.
    pub fingerprint: Vec<IdFingerprint>,

    /// How the target is selected.
    pub selection: IdSelection,
}

/// How an [`IdRegisterDetection`] selects the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdSelection {
    /// The register that selects the target.
    Selector(IdSelector),

    /// The target, when the architecture and the fingerprint already identify it.
    Target(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedIdRegisterDetection {
    architecture: IdArchitecture,
    #[serde(default)]
    fingerprint: Vec<IdFingerprint>,
    #[serde(default)]
    selector: Option<IdSelector>,
    #[serde(default)]
    target: Option<String>,
}

impl From<IdRegisterDetection> for UncheckedIdRegisterDetection {
    fn from(detection: IdRegisterDetection) -> Self {
        let (selector, target) = match detection.selection {
            IdSelection::Selector(selector) => (Some(selector), None),
            IdSelection::Target(target) => (None, Some(target)),
        };
        UncheckedIdRegisterDetection {
            architecture: detection.architecture,
            fingerprint: detection.fingerprint,
            selector,
            target,
        }
    }
}

impl TryFrom<UncheckedIdRegisterDetection> for IdRegisterDetection {
    type Error = String;

    fn try_from(unchecked: UncheckedIdRegisterDetection) -> Result<Self, Self::Error> {
        let selection = match (unchecked.selector, unchecked.target) {
            (Some(selector), None) => IdSelection::Selector(selector),
            (None, Some(target)) => IdSelection::Target(target),
            (Some(_), Some(_)) => {
                return Err("expected either `selector` or `target`, found both".to_owned());
            }
            (None, None) => return Err("expected either `selector` or `target`".to_owned()),
        };
        let detection = IdRegisterDetection {
            architecture: unchecked.architecture,
            fingerprint: unchecked.fingerprint,
            selection,
        };

        let architecture = &detection.architecture;
        for register in &detection.fingerprint {
            check_location(architecture, register.space, register.address)?;
            if register.value & !register.mask != 0 {
                return Err(format!(
                    "the fingerprint register at {:#x} has a value {:#x} with bits outside of its mask {:#x}",
                    register.address, register.value, register.mask
                ));
            }
        }

        if let IdSelection::Selector(selector) = &detection.selection {
            check_location(architecture, selector.space, selector.address)?;
            if selector.variants.is_empty() {
                return Err(format!(
                    "the selector register at {:#x} has no variants",
                    selector.address
                ));
            }
            for key in selector.variants.keys() {
                if key & !selector.mask != 0 {
                    return Err(format!(
                        "the selector register at {:#x} has a variant {key:#x} with bits outside of its mask {:#x}",
                        selector.address, selector.mask
                    ));
                }
            }
        }

        Ok(detection)
    }
}

fn check_location(
    architecture: &IdArchitecture,
    space: RegisterSpace,
    address: u64,
) -> Result<(), String> {
    if space != RegisterSpace::Memory && !matches!(architecture, IdArchitecture::Arm(_)) {
        return Err(format!(
            "the {space:?} register at {address:#x} needs the `Arm` architecture"
        ));
    }
    if space == RegisterSpace::Dp && address > 0xff {
        return Err(format!(
            "the DP register address {address:#x} must be at most 0xff"
        ));
    }
    Ok(())
}

/// The chips that an [`IdRegisterDetection`] is tried on, and how their registers are read.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IdArchitecture {
    /// ARM chips, identified by their ROM table.
    Arm(ArmIdArchitecture),

    /// RISC-V and Xtensa chips, identified by the IDCODE of their JTAG TAP.
    Jtag(JtagIdArchitecture),
}

/// The ARM chips that an [`IdRegisterDetection`] is tried on, and how their registers are read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArmIdArchitecture {
    /// Manufacturer that the ROM table must report. Checks for the family's manufacturer code if
    /// not set.
    #[serde(default, serialize_with = "hex_jep106_option")]
    pub rom_table_manufacturer: Option<JEP106Code>,

    /// Part number that the ROM table must report. Any part number matches if not set.
    #[serde(default, serialize_with = "hex_option")]
    pub rom_table_part: Option<u16>,

    /// The access port to read the registers through. If not set, uses the access port whose ROM
    /// table identified the chip.
    #[serde(default)]
    pub ap: Option<ApAddress>,
}

/// The JTAG chips that an [`IdRegisterDetection`] is tried on. Their registers are in memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JtagIdArchitecture {
    /// The IDCODE that the TAP must report.
    #[serde(serialize_with = "hex_u_int")]
    pub idcode: u32,
}

/// A fingerprint register, which must hold a value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdFingerprint {
    /// Where the register is, in memory if not set.
    #[serde(default)]
    pub space: RegisterSpace,

    /// Address of the register, in its space.
    #[serde(serialize_with = "hex_u_int")]
    pub address: u64,

    /// The bits of the register that are compared with `value`. All bits if not set.
    #[serde(default = "all_bits", serialize_with = "hex_u_int")]
    pub mask: u32,

    /// The value that the bits of the register in `mask` must hold.
    #[serde(serialize_with = "hex_u_int")]
    pub value: u32,
}

impl IdFingerprint {
    /// Returns whether the register `value` holds the value that it must hold.
    pub fn matches(&self, value: u32) -> bool {
        value & self.mask == self.value
    }
}

/// The register that selects the target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdSelector {
    /// Where the register is, in memory if not set.
    #[serde(default)]
    pub space: RegisterSpace,

    /// Address of the register, in its space.
    #[serde(serialize_with = "hex_u_int")]
    pub address: u64,

    /// The bits of the register that select the target. All bits if not set.
    #[serde(default = "all_bits", serialize_with = "hex_u_int")]
    pub mask: u32,

    /// The bits of the register in `mask` => Target name.
    #[serde(serialize_with = "hex_keys_indexmap")]
    #[serde(deserialize_with = "maps_duplicate_key_is_error::deserialize")]
    pub variants: IndexMap<u32, String>,
}

impl IdSelector {
    /// Returns the name of the target that the register `value` selects.
    pub fn variant(&self, value: u32) -> Option<&str> {
        self.variants.get(&(value & self.mask)).map(String::as_str)
    }
}

fn all_bits() -> u32 {
    u32::MAX
}

/// Where an identification register is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegisterSpace {
    /// In memory. On ARM, read through the access port of the method.
    #[default]
    Memory,

    /// A register of the access port of the method. Its address is the register address in the
    /// access port.
    Ap,

    /// A register of the debug port, read whatever its version is. Its address is
    /// `bank << 4 | address`, e.g. `0x24` for TARGETID.
    Dp,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn id_register(yaml: &str) -> Result<IdRegisterDetection, yaml_serde::Error> {
        yaml_serde::from_str(yaml)
    }

    const DID: &str = "
        architecture: !Arm
          rom_table_part: 0xcd0
        fingerprint:
        - address: 0x10000100
          value: 0x52805
        - address: 0x41002018
          mask: 0xffbf0000
          value: 0x61840000
        selector:
          address: 0x41002018
          mask: 0xff
          variants:
            0x0: ChipA
            0x1: ChipB";

    #[test]
    fn id_register_masks() {
        let method: ChipDetectionMethod =
            yaml_serde::from_str(&format!("!IdRegister\n{DID}")).unwrap();
        let method = method.as_id_register().unwrap();
        let IdArchitecture::Arm(arm) = &method.architecture else {
            panic!("expected the Arm architecture: {method:?}");
        };
        assert_eq!(arm.rom_table_part, Some(0xcd0));

        let [part, did] = &method.fingerprint[..] else {
            panic!("expected two fingerprint registers: {method:?}");
        };
        assert!(part.matches(0x52805));
        assert!(!part.matches(0x52806));

        // Bit 22 and bits 15:0 are not compared.
        assert!(did.matches(0x61c4_5501));
        assert!(!did.matches(0x6185_0001));

        let IdSelection::Selector(selector) = &method.selection else {
            panic!("expected a selector: {method:?}");
        };
        assert_eq!(selector.variant(0x61c4_5501), Some("ChipB"));
        assert_eq!(selector.variant(0x6184_0002), None);
    }

    #[test]
    fn id_register_jtag_target() {
        let method =
            id_register("{ architecture: !Jtag { idcode: 0x5c25 }, target: ChipA }").unwrap();
        let IdArchitecture::Jtag(jtag) = &method.architecture else {
            panic!("expected the Jtag architecture: {method:?}");
        };
        assert_eq!(jtag.idcode, 0x5c25);
        assert!(method.fingerprint.is_empty());
        assert_eq!(method.selection, IdSelection::Target("ChipA".to_owned()));

        let yaml = yaml_serde::to_string(&method).unwrap();
        let round_tripped = id_register(&yaml.replace('\'', "")).unwrap();
        assert_eq!(round_tripped.selection, method.selection);
    }

    #[test]
    fn id_register_round_trips() {
        let method = id_register(DID).unwrap();
        let yaml = yaml_serde::to_string(&method).unwrap();
        let round_tripped = id_register(&yaml.replace('\'', "")).unwrap();
        assert_eq!(round_tripped.fingerprint, method.fingerprint);
        assert_eq!(round_tripped.selection, method.selection);
    }

    #[test]
    fn id_register_rejects_invalid_methods() {
        for (method, error) in [
            ("{ architecture: !Arm {} }", "either `selector` or `target`"),
            (
                "{ architecture: !Arm {}, selector: { address: 0x0, variants: { 0x1: A } }, target: A }",
                "found both",
            ),
            (
                "{ architecture: !Jtag { idcode: 0x5c25 }, selector: { space: ap, address: 0x0, variants: { 0x1: A } } }",
                "needs the `Arm` architecture",
            ),
            (
                "{ architecture: !Jtag { idcode: 0x5c25 }, fingerprint: [{ space: dp, address: 0x24, value: 0x1 }], target: A }",
                "needs the `Arm` architecture",
            ),
            ("{ target: A }", "missing field `architecture`"),
            (
                "{ architecture: !Arm {}, fingerprint: [{ address: 0x0 }], selector: { address: 0x0, variants: { 0x1: A } } }",
                "missing field `value`",
            ),
            (
                "{ architecture: !Arm {}, selector: { address: 0x0, variants: {} } }",
                "has no variants",
            ),
            (
                "{ architecture: !Arm {}, selector: { address: 0x0, variants: { 0x1: A, 0x1: B } } }",
                "duplicate",
            ),
            (
                "{ architecture: !Arm {}, fingerprint: [{ address: 0x0, mask: 0xf0, value: 0x1 }], selector: { address: 0x0, variants: { 0x1: A } } }",
                "bits outside of its mask",
            ),
            (
                "{ architecture: !Arm {}, selector: { address: 0x0, mask: 0xf0, variants: { 0x1: A } } }",
                "bits outside of its mask",
            ),
            (
                "{ architecture: !Arm {}, selector: { space: dp, address: 0x100, variants: { 0x1: A } } }",
                "at most 0xff",
            ),
            (
                "{ architecture: !Arm { part: 0x1 }, selector: { address: 0x0, variants: { 0x1: A } } }",
                "unknown field `part`",
            ),
        ] {
            let result = id_register(method);
            assert!(
                result
                    .as_ref()
                    .is_err_and(|e| e.to_string().contains(error)),
                "{method}: {result:?}"
            );
        }
    }

    #[cfg(feature = "postcard")]
    #[test]
    fn id_register_postcard_round_trips() {
        let method = id_register(DID).unwrap();
        let bytes = postcard::to_stdvec(&method).unwrap();
        let round_tripped: IdRegisterDetection = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(round_tripped.fingerprint, method.fingerprint);
        assert_eq!(round_tripped.selection, method.selection);
    }
}
