use crate::memory::RegionMergeIterator as _;
use crate::serialize::hex_jep106_option;
use crate::{CoreAccessOptions, chip_detection::ChipDetectionMethod};
use crate::{MemoryRange, MemoryRegion};

use super::chip::Chip;
use super::flash_algorithm::RawFlashAlgorithm;
use jep106::JEP106Code;

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Source of a target description.
///
/// This is used for diagnostics, when
/// an error related to a target description occurs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetDescriptionSource {
    /// The target description is a generic target description,
    /// which just describes a core type (e.g. M4), without any
    /// flash algorithm or memory description.
    Generic,
    /// The target description is a built-in target description,
    /// which was included into probe-rs at compile time.
    BuiltIn,
    /// The target description was from an external source
    /// during runtime.
    External,
}

/// Type of a supported core.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoreType {
    /// ARMv6-M: Cortex M0, M0+, M1
    Armv6m,
    /// ARMv7-A: Cortex A7, A9, A15
    Armv7a,
    /// ARMv7-R: Cortex R4, R5, R7, R8
    Armv7r,
    /// ARMv7-M: Cortex M3
    Armv7m,
    /// ARMv7e-M: Cortex M4, M7
    Armv7em,
    /// ARMv8-A: Cortex A35, A55, A72
    Armv8a,
    /// ARMv8-M: Cortex M23, M33
    Armv8m,
    /// RISC-V (32-bit)
    Riscv,
    /// RISC-V (64-bit)
    Riscv64,
    /// Xtensa - TODO: may need to split into NX, LX6 and LX7
    Xtensa,
}

impl CoreType {
    /// Returns true if the core type is an ARM Cortex-M
    pub fn is_cortex_m(&self) -> bool {
        matches!(
            self,
            CoreType::Armv6m | CoreType::Armv7em | CoreType::Armv7m | CoreType::Armv8m
        )
    }

    fn is_riscv(&self) -> bool {
        matches!(self, CoreType::Riscv | CoreType::Riscv64)
    }

    fn is_xtensa(&self) -> bool {
        matches!(self, CoreType::Xtensa)
    }

    fn is_arm(&self) -> bool {
        matches!(
            self,
            CoreType::Armv6m
                | CoreType::Armv7a
                | CoreType::Armv7r
                | CoreType::Armv7em
                | CoreType::Armv7m
                | CoreType::Armv8a
                | CoreType::Armv8m
        )
    }

    /// Returns the parent architecture family of this core type.
    pub fn architecture(&self) -> Architecture {
        match self {
            CoreType::Riscv | CoreType::Riscv64 => Architecture::Riscv,
            CoreType::Xtensa => Architecture::Xtensa,
            _ => Architecture::Arm,
        }
    }
}

/// The architecture family of a specific [`CoreType`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    /// An ARM core of one of the specific types [`CoreType::Armv6m`], [`CoreType::Armv7m`], [`CoreType::Armv7em`] or [`CoreType::Armv8m`]
    Arm,
    /// A RISC-V core.
    Riscv,
    /// An Xtensa core.
    Xtensa,
}

/// Instruction set used by a core
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SerializedInstructionSet")]
pub enum InstructionSet {
    /// ARM Thumb 2 instruction set
    Thumb2,
    /// ARM A32 (often just called ARM) instruction set
    A32,
    /// ARM A64 (aarch64) instruction set
    A64,
    /// RISC-V instruction set
    Riscv {
        /// The register width.
        xlen: Xlen,
        /// The C extension: compressed 16-bit instructions.
        c: bool,
        /// The F extension: single-precision floating point. Also set for the D and Q extensions,
        /// which depend on F.
        f: bool,
        /// The E base: only the registers x0-x15.
        e: bool,
    },
    /// Xtensa instruction set
    Xtensa,
}

/// The deserialized form of [`InstructionSet`]. It also accepts the RISC-V variants of earlier
/// versions, so that earlier core dumps load.
#[derive(Deserialize)]
enum SerializedInstructionSet {
    Thumb2,
    A32,
    A64,
    Riscv {
        xlen: Xlen,
        c: bool,
        #[serde(default)]
        f: bool,
        #[serde(default)]
        e: bool,
    },
    Xtensa,
    RV32,
    RV32C,
    RV64,
    RV64C,
}

impl From<SerializedInstructionSet> for InstructionSet {
    fn from(value: SerializedInstructionSet) -> Self {
        let riscv = |xlen, c| InstructionSet::Riscv {
            xlen,
            c,
            f: false,
            e: false,
        };
        match value {
            SerializedInstructionSet::Thumb2 => InstructionSet::Thumb2,
            SerializedInstructionSet::A32 => InstructionSet::A32,
            SerializedInstructionSet::A64 => InstructionSet::A64,
            SerializedInstructionSet::Riscv { xlen, c, f, e } => {
                InstructionSet::Riscv { xlen, c, f, e }
            }
            SerializedInstructionSet::Xtensa => InstructionSet::Xtensa,
            SerializedInstructionSet::RV32 => riscv(Xlen::X32, false),
            SerializedInstructionSet::RV32C => riscv(Xlen::X32, true),
            SerializedInstructionSet::RV64 => riscv(Xlen::X64, false),
            SerializedInstructionSet::RV64C => riscv(Xlen::X64, true),
        }
    }
}

impl InstructionSet {
    /// Get the instruction set from a rustc target triple.
    pub fn from_target_triple(triple: &str) -> Option<Self> {
        match triple.split('-').next()? {
            "thumbv6m" | "thumbv7em" | "thumbv7m" | "thumbv8m" => Some(InstructionSet::Thumb2),
            "arm" => Some(InstructionSet::A32),
            "aarch64" => Some(InstructionSet::A64),
            "xtensa" => Some(InstructionSet::Xtensa),
            other => {
                let (xlen, features) = if let Some(features) = other.strip_prefix("riscv32") {
                    (Xlen::X32, features)
                } else {
                    (Xlen::X64, other.strip_prefix("riscv64")?)
                };
                Some(InstructionSet::Riscv {
                    xlen,
                    c: features.contains('c'),
                    // G is IMAFD.
                    f: features.contains('f') || features.contains('g'),
                    // The base ISA letter comes first, for example `riscv32emc`.
                    e: features.starts_with('e'),
                })
            }
        }
    }

    /// Get the minimum instruction size in bytes.
    pub fn get_minimum_instruction_size(&self) -> u8 {
        match self {
            InstructionSet::Thumb2 => {
                // Thumb2 uses a variable size (2 or 4) instruction set. For our purposes, we set it as 2, so that we don't accidentally read outside of addressable memory.
                2
            }
            InstructionSet::A32 => 4,
            InstructionSet::A64 => 4,
            // The C extension allows 16-bit instructions
            InstructionSet::Riscv { c: true, .. } => 2,
            InstructionSet::Riscv { c: false, .. } => 4,
            InstructionSet::Xtensa => 2,
        }
    }
    /// Get the maximum instruction size in bytes. All supported architectures have a maximum instruction size of 4 bytes.
    pub fn get_maximum_instruction_size(&self) -> u8 {
        // TODO: Xtensa may have wide instructions
        4
    }

    /// Returns whether a CPU with the `self` instruction set is compatible with a program compiled for `instr_set`.
    pub fn is_compatible(&self, instr_set: InstructionSet) -> bool {
        if *self == instr_set {
            return true;
        }

        match (*self, instr_set) {
            (
                InstructionSet::Riscv { xlen, c, f, e },
                InstructionSet::Riscv {
                    xlen: image_xlen,
                    c: image_c,
                    f: image_f,
                    e: image_e,
                },
            ) => {
                // RV32E code uses a subset of the RV32I registers, so RV32I cores also run it.
                xlen == image_xlen && (c || !image_c) && (f || !image_f) && (!e || image_e)
            }
            _ => false,
        }
    }
}

/// The register width of a RISC-V core
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Xlen {
    /// 32-bit registers (RV32)
    X32,
    /// 64-bit registers (RV64)
    X64,
}

/// The current endianness of a core
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Endian {
    /// Little endian mode -- this is the most common mode
    Little,
    /// Big endian mode -- this is common on network hardware
    Big,
}

/// This describes a chip family with all its variants.
///
/// This struct is usually read from a target description
/// file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChipFamily {
    /// This is the name of the chip family in base form.
    /// E.g. `nRF52832`.
    pub name: String,
    /// The JEP106 code of the manufacturer.
    #[serde(serialize_with = "hex_jep106_option")]
    pub manufacturer: Option<JEP106Code>,
    /// The method(s) that may be able to identify targets in this family.
    #[serde(default)]
    pub chip_detection: Vec<ChipDetectionMethod>,
    /// The `target-gen` process will set this to `true`.
    /// Please change this to `false` if this file is modified from the generated, or is a manually created target description.
    #[serde(default)]
    pub generated_from_pack: bool,
    /// The latest release of the pack file from which this was generated.
    /// Values:
    /// - `Some("1.3.0")` if the latest pack file release was for example "1.3.0".
    /// - `None` if this was not generated from a pack file, or has been modified since it was generated.
    #[serde(default)]
    pub pack_file_release: Option<String>,
    /// This vector holds all the variants of the family.
    pub variants: Vec<Chip>,
    /// This vector holds all available algorithms.
    #[serde(default)]
    pub flash_algorithms: Vec<RawFlashAlgorithm>,
    #[serde(skip, default = "default_source")]
    /// Source of the target description, used for diagnostics
    pub source: TargetDescriptionSource,
}

fn default_source() -> TargetDescriptionSource {
    TargetDescriptionSource::External
}

impl ChipFamily {
    /// Validates the [`ChipFamily`] such that probe-rs can make assumptions about the correctness without validating thereafter.
    ///
    /// This method should be called right after the [`ChipFamily`] is created!
    pub fn validate(&self) -> Result<(), String> {
        self.reject_duplicate_target_names()?;
        self.reject_duplicate_algorithms()?;
        self.ensure_algorithms_exist()?;
        self.ensure_at_least_one_core()?;
        self.reject_incorrect_core_access_options()?;
        self.reject_ambiguous_memory_port_names()?;
        self.validate_memory_regions()?;
        self.validate_rtt_scan_regions()?;

        Ok(())
    }

    /// Rejects target descriptions with duplicate target names. Only one of these targets can
    /// be selected, so having multiple is probably a mistake.
    fn reject_duplicate_target_names(&self) -> Result<(), String> {
        let mut seen = HashSet::new();

        for chip in &self.variants {
            if !seen.insert(&chip.name) {
                return Err(format!(
                    "Target {} appears multiple times in {}",
                    chip.name, self.name,
                ));
            }
        }

        Ok(())
    }

    /// Rejects flash algorithms that the family defines, or a variant lists, more than once.
    /// Flash algorithms are selected by name, so the names must be unique.
    fn reject_duplicate_algorithms(&self) -> Result<(), String> {
        let defined = self
            .flash_algorithms
            .iter()
            .map(|algorithm| &algorithm.name);
        if let Some(name) = first_duplicate(defined) {
            return Err(format!(
                "Flash algorithm {name} is defined multiple times in {}",
                self.name
            ));
        }

        for variant in &self.variants {
            if let Some(name) = first_duplicate(&variant.flash_algorithms) {
                return Err(format!(
                    "Variant {} lists flash algorithm {name} multiple times",
                    variant.name
                ));
            }
        }

        Ok(())
    }

    /// Make sure the algorithms used on the variant actually exist on the family (this is basically a check for typos).
    fn ensure_algorithms_exist(&self) -> Result<(), String> {
        for variant in &self.variants {
            for algorithm_name in variant.flash_algorithms.iter() {
                if !self
                    .flash_algorithms
                    .iter()
                    .any(|algorithm| &algorithm.name == algorithm_name)
                {
                    return Err(format!(
                        "The chip variant {chip_name} refers to a flash algorithm {algorithm_name}, \
                        which is not defined in the {family_name} family.",
                        chip_name = variant.name,
                        family_name = self.name,
                    ));
                }
            }
        }

        Ok(())
    }

    // Check that there is at least one core.
    fn ensure_at_least_one_core(&self) -> Result<(), String> {
        for variant in &self.variants {
            let Some(core) = variant.cores.first() else {
                return Err(format!(
                    "variant `{}` does not contain any cores",
                    variant.name
                ));
            };

            // Make sure that the core types (architectures) are not mixed.
            let architecture = core.core_type.architecture();
            if variant
                .cores
                .iter()
                .any(|core| core.core_type.architecture() != architecture)
            {
                return Err(format!(
                    "variant `{}` contains mixed core architectures",
                    variant.name
                ));
            }
        }

        Ok(())
    }

    fn reject_incorrect_core_access_options(&self) -> Result<(), String> {
        // We check each variant if it is valid.
        // If one is not valid, we abort with an appropriate error message.
        for variant in &self.variants {
            // Core specific validation logic based on type
            for core in variant.cores.iter() {
                // The core access options must match the core type specified
                match &core.core_access_options {
                    CoreAccessOptions::Arm(_) if !core.core_type.is_arm() => {
                        return Err(format!(
                            "Arm options don't match core type {:?} on core {}",
                            core.core_type, core.name
                        ));
                    }
                    CoreAccessOptions::Riscv(_) if !core.core_type.is_riscv() => {
                        return Err(format!(
                            "Riscv options don't match core type {:?} on core {}",
                            core.core_type, core.name
                        ));
                    }
                    CoreAccessOptions::Xtensa(_) if !core.core_type.is_xtensa() => {
                        return Err(format!(
                            "Xtensa options don't match core type {:?} on core {}",
                            core.core_type, core.name
                        ));
                    }
                    CoreAccessOptions::Xtensa(options) => {
                        if !(2..=7).contains(&options.core_properties.debug_level) {
                            return Err(format!(
                                "Core {} has invalid debug_level {}, expected 2..=7",
                                core.name, options.core_properties.debug_level
                            ));
                        }
                    }
                    CoreAccessOptions::Arm(options) => {
                        if matches!(
                            core.core_type,
                            CoreType::Armv7a | CoreType::Armv7r | CoreType::Armv8a
                        ) && options.debug_base.is_none()
                        {
                            return Err(format!("Core {} requires setting debug_base", core.name));
                        }

                        if core.core_type == CoreType::Armv8a && options.cti_base.is_none() {
                            return Err(format!("Core {} requires setting cti_base", core.name));
                        }
                    }
                    _ => {}
                }
            }
        }

        Ok(())
    }

    /// Memory regions name cores and memory ports in the same way, so a memory port must not
    /// share its name with a core or another memory port.
    fn reject_ambiguous_memory_port_names(&self) -> Result<(), String> {
        for variant in &self.variants {
            for (index, port) in variant.memory_ports.iter().enumerate() {
                let is_core = variant.cores.iter().any(|core| core.name == port.name);
                let is_duplicate = variant.memory_ports[..index]
                    .iter()
                    .any(|other| other.name == port.name);
                if is_core || is_duplicate {
                    return Err(format!(
                        "Variant {}, memory port name {} is not unique among cores and memory ports",
                        variant.name, port.name
                    ));
                }
            }
        }

        Ok(())
    }

    /// Ensures that the memory is assigned to a core, and that all the cores exist
    fn validate_memory_regions(&self) -> Result<(), String> {
        for variant in &self.variants {
            let core_names = variant
                .cores
                .iter()
                .map(|core| &core.name)
                .collect::<Vec<_>>();

            if variant.memory_map.is_empty() && self.source != TargetDescriptionSource::Generic {
                return Err(format!(
                    "Variant {} does not contain any memory regions",
                    variant.name
                ));
            }

            for memory in &variant.memory_map {
                for core in memory.cores() {
                    if !core_names.contains(&core) {
                        return Err(format!(
                            "Variant {}, memory region {:?} is assigned to a non-existent core {}",
                            variant.name, memory, core
                        ));
                    }
                }

                for port in memory.memory_ports() {
                    if !variant.memory_ports.iter().any(|p| &p.name == port) {
                        return Err(format!(
                            "Variant {}, memory region {:?} is assigned to a non-existent memory port {}",
                            variant.name, memory, port
                        ));
                    }
                }

                if memory.cores().is_empty() {
                    return Err(format!(
                        "Variant {}, memory region {:?} is not assigned to a core",
                        variant.name, memory
                    ));
                }
            }
        }

        Ok(())
    }

    fn validate_rtt_scan_regions(&self) -> Result<(), String> {
        for variant in &self.variants {
            let Some(rtt_scan_ranges) = &variant.rtt_scan_ranges else {
                return Ok(());
            };

            let ram_regions = variant
                .memory_map
                .iter()
                .filter_map(MemoryRegion::as_ram_region)
                .merge_consecutive()
                .collect::<Vec<_>>();

            // The custom ranges must all be enclosed by exactly one of
            // the defined RAM regions.
            for scan_range in rtt_scan_ranges {
                if ram_regions
                    .iter()
                    .any(|region| region.range.contains_range(scan_range))
                {
                    continue;
                }

                return Err(format!(
                    "The RTT scan region ({:#010x?}) of {} is not enclosed by any single RAM region.",
                    scan_range, variant.name,
                ));
            }
        }

        Ok(())
    }
}

fn first_duplicate<'a>(names: impl IntoIterator<Item = &'a String>) -> Option<&'a String> {
    let mut seen = HashSet::new();
    names.into_iter().find(|name| !seen.insert(*name))
}

impl ChipFamily {
    /// Get the different [Chip]s which are part of this
    /// family.
    pub fn variants(&self) -> &[Chip] {
        &self.variants
    }

    /// Get all flash algorithms for this family of chips.
    pub fn algorithms(&self) -> &[RawFlashAlgorithm] {
        &self.flash_algorithms
    }

    /// Try to find a [RawFlashAlgorithm] with a given name.
    pub fn get_algorithm(&self, name: impl AsRef<str>) -> Option<&RawFlashAlgorithm> {
        let name = name.as_ref();
        self.flash_algorithms.iter().find(|elem| elem.name == name)
    }

    /// Tries to find a [RawFlashAlgorithm] with a given name and returns it with the
    /// core assignment fixed to the cores of the given chip.
    pub fn get_algorithm_for_chip(
        &self,
        name: impl AsRef<str>,
        chip: &Chip,
    ) -> Option<RawFlashAlgorithm> {
        self.get_algorithm(name).map(|algo| {
            let mut algo_cores = if algo.cores.is_empty() {
                chip.cores.iter().map(|core| core.name.clone()).collect()
            } else {
                algo.cores.clone()
            };

            // only keep cores in the algo that are also in the chip
            algo_cores.retain(|algo_core| {
                chip.cores
                    .iter()
                    .any(|chip_core| &chip_core.name == algo_core)
            });

            RawFlashAlgorithm {
                cores: algo_cores,
                ..algo.clone()
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn riscv_target_triples() {
        let riscv = |xlen, c, f, e| Some(InstructionSet::Riscv { xlen, c, f, e });
        let from = InstructionSet::from_target_triple;
        assert_eq!(
            from("riscv32imac-unknown-none-elf"),
            riscv(Xlen::X32, true, false, false)
        );
        assert_eq!(
            from("riscv32imafc-unknown-none-elf"),
            riscv(Xlen::X32, true, true, false)
        );
        assert_eq!(
            from("riscv32emc-unknown-none-elf"),
            riscv(Xlen::X32, true, false, true)
        );
        assert_eq!(
            from("riscv64gc-unknown-none-elf"),
            riscv(Xlen::X64, true, true, false)
        );
    }

    #[test]
    fn riscv_f_compatibility() {
        let riscv = |f| InstructionSet::Riscv {
            xlen: Xlen::X32,
            c: true,
            f,
            e: false,
        };
        assert!(riscv(true).is_compatible(riscv(false)));
        assert!(!riscv(false).is_compatible(riscv(true)));
    }

    #[test]
    fn riscv_e_compatibility() {
        let riscv = |e| InstructionSet::Riscv {
            xlen: Xlen::X32,
            c: true,
            f: false,
            e,
        };
        assert!(riscv(false).is_compatible(riscv(true)));
        assert!(!riscv(true).is_compatible(riscv(false)));
    }

    fn family_with_region_port(port: &str) -> ChipFamily {
        family(&["ahb-ap"], port)
    }

    fn family(ports: &[&str], region_port: &str) -> ChipFamily {
        let ports = ports
            .iter()
            .map(|port| {
                format!("  - name: {port}\n    memory_port_options: !Arm\n      ap: !v1 0\n")
            })
            .collect::<String>();
        let yaml = format!(
            r#"
name: Test Family
variants:
- name: TestChip
  cores:
  - name: core0
    type: armv7a
    core_access_options: !Arm
      ap: !v1 1
      debug_base: 0x80090000
  memory_ports:
{ports}  memory_map:
  - !Ram
    range:
      start: 0x0
      end: 0x1000
    cores:
    - core0
    memory_ports:
    - {region_port}
"#
        );
        yaml_serde::from_str(&yaml).expect("test family YAML should parse")
    }

    #[test]
    fn memory_region_with_known_port_is_valid() {
        family_with_region_port("ahb-ap")
            .validate()
            .expect("region with existing memory port should be valid");
    }

    #[test]
    fn memory_region_with_unknown_port_is_rejected() {
        let error = family_with_region_port("does-not-exist")
            .validate()
            .expect_err("region with unknown memory port should be rejected");
        assert!(error.contains("non-existent memory port does-not-exist"));
    }

    #[test]
    fn memory_port_named_like_a_core_is_rejected() {
        let error = family(&["core0"], "core0")
            .validate()
            .expect_err("memory port named like a core should be rejected");
        assert!(error.contains("memory port name core0 is not unique"));
    }

    #[test]
    fn duplicate_memory_port_names_are_rejected() {
        let error = family(&["ahb-ap", "ahb-ap"], "ahb-ap")
            .validate()
            .expect_err("duplicate memory port names should be rejected");
        assert!(error.contains("memory port name ahb-ap is not unique"));
    }

    fn flash_algorithm(name: &str) -> RawFlashAlgorithm {
        RawFlashAlgorithm {
            name: name.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn flash_algorithm_listed_twice_by_a_variant_is_rejected() {
        let mut family = family_with_region_port("ahb-ap");
        family.flash_algorithms = vec![flash_algorithm("algo")];
        family.variants[0].flash_algorithms = vec!["algo".to_string(), "algo".to_string()];

        let error = family.validate().unwrap_err();
        assert_eq!(
            error,
            "Variant TestChip lists flash algorithm algo multiple times"
        );
    }

    #[test]
    fn flash_algorithm_defined_twice_is_rejected() {
        let mut family = family_with_region_port("ahb-ap");
        family.flash_algorithms = vec![flash_algorithm("algo"), flash_algorithm("algo")];

        let error = family.validate().unwrap_err();
        assert_eq!(
            error,
            "Flash algorithm algo is defined multiple times in Test Family"
        );
    }
}
