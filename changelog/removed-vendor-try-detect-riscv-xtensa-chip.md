Removed `Vendor::try_detect_riscv_chip` and `Vendor::try_detect_xtensa_chip`. RISC-V and Xtensa chips are detected by the `IdRegister` chip detection method in their target description.
