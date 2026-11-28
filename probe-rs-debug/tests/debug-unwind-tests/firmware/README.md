# Unwind test firmware

Each folder here is one firmware for one device and one compiler version. Its embedded-test cases
each halt the core in a state that the unwinder must handle. The captured fixtures are in
`../<folder>_<toolchain>/`: `firmware.elf`, and one `<case>.coredump` for each case.
`firmware_unwind` in `probe-rs-debug/src/debug_info.rs` checks them against snapshots.

| Folder | Device | Toolchain | Build | `--chip` |
| --- | --- | --- | --- | --- |
| `stm32u545` | STM32U545 (Cortex-M33) | 1.96.0 | `cargo test --release --no-run` | `stm32u545retx` |
| `nrf52833` | nRF52833 (Cortex-M4F, micro:bit v2) | nightly-2024-04-23 | `cargo test --no-run` | `nrf52833_xxAA` |
| `rp2040` | RP2040 (Cortex-M0+, Raspberry Pi Pico) | nightly-2024-04-23 | `cargo test --no-run` | `rp2040` |

`debugger-test` is not a firmware. It holds the variables and the deep call stack that the
`full_unwind` cases of `nrf52833` and `rp2040` stop in. These two firmwares, and `debugger-test`,
come from https://github.com/probe-rs/probe-rs-debugger-test.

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
