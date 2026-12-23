# Unwind test firmware

Each firmware here is for one device and one compiler version. Its embedded-test cases each halt
the core in a state that the unwinder must handle. The captured fixtures are in
`../<device>_<toolchain>/`: `firmware.elf`, and one `<case>.coredump` for each case.
`firmware_unwind` in `probe-rs-debug/src/debug_info.rs` checks them against snapshots.

| Folder | Device | Toolchain | Build | `--chip` |
| --- | --- | --- | --- | --- |
| `stm32u545` | STM32U545 (Cortex-M33) | 1.96.0 | `cargo test --release --no-run` | `stm32u545retx` |
| `stm32l432` | STM32L432 (Cortex-M4F) | 1.96.0 | `cargo test --release --no-run` | `stm32l432kcux` |
| `nrf52833` | nRF52833 (Cortex-M4F, micro:bit v2) | nightly-2024-04-23 | `cargo test --no-run` | `nrf52833_xxAA` |
| `rp2040` | RP2040 (Cortex-M0+, Raspberry Pi Pico) | nightly-2024-04-23 | `cargo test --no-run` | `rp2040` |
| `esp-hal-1.2` | ESP32-C3 | 1.98.0 | `cargo test --no-run --features esp32c3 --target riscv32imc-unknown-none-elf` | `esp32c3` |
| `esp-hal-1.2` | ESP32-C6 | 1.98.0 | `cargo test --no-run --features esp32c6 --target riscv32imac-unknown-none-elf` | `esp32c6` |
| `esp-hal-1.2` | ESP32-S3 | esp 1.98.0 | `cargo +esp-1.98.0 test --no-run --features esp32s3 --target xtensa-esp32s3-none-elf` | `esp32s3` |
| `esp-hal-1.0.0-beta.1` | ESP32-C3 | 1.86.0 | `cargo test --no-run --features esp32c3 --target riscv32imc-unknown-none-elf` | `esp32c3` |
| `esp-hal-1.0.0-beta.1` | ESP32-C6 | 1.86.0 | `cargo test --no-run --features esp32c6 --target riscv32imac-unknown-none-elf` | `esp32c6` |
| `esp-hal-1.0.0-beta.1` | ESP32-S3 | esp 1.86.0 | `cargo +esp-1.86.0 test --no-run --features esp32s3 --target xtensa-esp32s3-none-elf` | `esp32s3` |
| `esp-hal-1.3` | ESP32-S31 | 1.100.0 | `cargo test --no-run` | `esp32s31` |

`stm32l432` builds two test binaries, each with its own fixture folder: `cases` into
`stm32l432_1.96.0` and `after_push` into `stm32l432_after_push_1.96.0`. Run the capture script
once for each binary, with its own `--elf` and `--out`.

`debugger-test` is not a firmware. It holds the variables and the deep call stack that the
`full_unwind` cases of `nrf52833` and `rp2040` stop in. These two firmwares, and `debugger-test`,
come from https://github.com/probe-rs/probe-rs-debugger-test.

The two ESP folders build the same cases for three devices each. `esp-common` holds the code that
doesn't depend on the esp-hal version. 1.86.0 is too old for esp-hal 1.2, so that firmware uses
esp-hal 1.0.0-beta.1. The ESP32-S3 needs the Xtensa compiler; install it with
`espup install --name esp-1.98.0 --toolchain-version 1.98.0.0` (and the same for 1.86.0).

`esp-hal-1.3` tests the unwind info (CFI) in esp-hal's own assembly: the FPU interrupt wrapper of
esp-riscv-rt, the IPC handlers of esp-hal and the context switch of esp-rtos. Its context switch
cases are manual cases (see `capture.py`): they halt at breakpoints listed in
`esp32s31_1.100.0/manual_cases.txt`. After a rebuild, check those addresses against the new ELF,
copy the ELF to `firmware.elf`, capture the manual cases with `--manual`, then capture the other
cases with `--elf ../../esp32s31_1.100.0/firmware.elf`.

## Capture the fixtures

1. Build the firmware with the command in the table. Its `rust-toolchain.toml` selects the
   compiler. Cargo prints the path of the test binary, for example
   `target/thumbv8m.main-none-eabihf/release/deps/cases-<hash>`.

2. Connect the board, and run the capture script with that binary, for example:

   ```
   python ../../capture.py --chip stm32u545retx --elf <test binary> --out ../../stm32u545_1.96.0
   ```

   The script flashes the firmware, runs each case with `test run`, `wait` and `dump`, and copies
   the binary to `firmware.elf`. Add `--probe <selector>` if more than one probe is connected.

3. Run `cargo insta test -p probe-rs-debug` and review the snapshot changes.

To send us a coredump of your own firmware, run the script the same way with your embedded-test
binary.
