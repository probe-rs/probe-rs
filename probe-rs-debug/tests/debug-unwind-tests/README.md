# Unwind test fixtures

`firmware/README.md` describes the fixture folders (`<device>_<toolchain>/`) and how to capture
them.

## `atsamd51p19a.elf` and `atsamd51p19a.coredump`

The source is https://github.com/bugadani/probe-rs-test-c-firmware, commit `fc78b15`. It is an
Atmel START C project for the ATSAMD51P19A (Cortex-M4F). Build it with GNU Arm Embedded Toolchain
10.3-2021.10:

```
make CROSS_COMPILE=<toolchain>/bin/arm-none-eabi-
```

The ELF was built in `C:\_Hobby\probe-rs-test-c-firmware`. A build in that folder gives the same
ELF, byte for byte. A build in another folder changes only the source paths in the debug info, and
the `atsamd51p19a` snapshots contain those paths.

The firmware halts at the `__BKPT(0)` in `print_const_pointers`. To capture the coredump, flash
the ELF, and dump the RAM and the flash when the core halts:

```
probe-rs download --chip atsamd51p19a atsamd51p19a.elf
probe-rs debug --chip atsamd51p19a
dump 0x20000000 0x3000 0x0 11200 atsamd51p19a.coredump
```
