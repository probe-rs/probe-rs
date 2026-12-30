use probe_rs::{CoreType, InstructionSet};

use probe_rs_rpc::chip::{GenericRegion, MemoryRegion, RamRegion};
use probe_rs_rpc::info::WireFlashSector;

use super::{TargetDescription, gdb_memory_map_from_wire};

#[test]
fn test_target_description_microbit() {
    let target_desc = TargetDescription::new(CoreType::Armv6m, InstructionSet::Thumb2);
    let description = target_desc.get_target_xml();

    insta::assert_snapshot!(description);
}

#[test]
fn test_target_with_features() {
    let mut target_desc = TargetDescription::new(CoreType::Armv6m, InstructionSet::Thumb2);
    target_desc.add_gdb_feature("org.probe-rs.feature1");
    target_desc.add_register_from_details("r0", 32, 0.into());
    target_desc.add_register_from_details("x1", 64, 1.into());
    target_desc.add_register_from_details("t2", 64, 2.into());

    target_desc.update_register_name("t2", "at2");
    target_desc.update_register_type("at2", "special_reg");

    target_desc.add_gdb_feature("org.probe-rs.feature2");
    target_desc.add_register_from_details("v4", 128, 4.into());

    let description = target_desc.get_target_xml();

    insta::assert_snapshot!(description);
}

#[test]
fn test_memory_map_covers_all_addresses() {
    let ram = MemoryRegion::Ram(RamRegion {
        name: None,
        range: (0x2000_0000, 0x2001_0000),
        cores: vec![],
        access: None,
    });
    let peripheral_rom = MemoryRegion::Generic(GenericRegion {
        name: None,
        range: (0x4010_0000, 0x4011_0000),
        cores: vec![],
        access: None,
    });
    let flash = WireFlashSector {
        start: 0x0800_0000,
        length: 0x4_0000,
        blocksize: 0x800,
    };

    let map = gdb_memory_map_from_wire(&[ram, peripheral_rom], &[flash], CoreType::Armv7em, 32);

    insta::assert_snapshot!(map);
}
