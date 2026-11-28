# Unwind test firmware

Each folder here is one firmware for one device and one compiler version. Its embedded-test cases
each halt the core in a state that the unwinder must handle. The captured fixtures are in
`../<device>_<rustc version>/`: `firmware.elf`, and one `<case>.coredump` for each case.
`firmware_unwind` in `probe-rs-debug/src/debug_info.rs` checks them against snapshots.

| Folder | Device | Compiler |
| --- | --- | --- |
| `stm32u545` | STM32U545 (Cortex-M33) | 1.96.0 |

## Capture the fixtures

1. Build the firmware. Its `rust-toolchain.toml` selects the compiler.

   ```
   cd stm32u545
   cargo test --release --no-run
   ```

   Cargo prints the path of the test binary, for example
   `target/thumbv8m.main-none-eabihf/release/deps/cases-<hash>`.

2. Connect the board, and run the capture script with that binary:

   ```
   python ../../capture.py --chip stm32u545retx --elf <test binary> --out ../../stm32u545_1.96.0
   ```

   The script flashes the firmware, runs each case with `test run`, `wait` and `dump`, and copies
   the binary to `firmware.elf`. Add `--probe <selector>` if more than one probe is connected.

3. Run `cargo insta test -p probe-rs-debug` and review the snapshot changes.

To send us a coredump of your own firmware, run the script the same way with your embedded-test
binary.
