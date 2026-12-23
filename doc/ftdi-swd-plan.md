# FTDI SWD mode, with the debuggerEX (ft2232h_logic) pinout

**Starting point:** `ftdi/mod.rs` can only drive SWDIO; it rejects SWD transfers and `select_protocol(Swd)`. The shared SWD layer already handles ACK, parity and WAIT retries, so only the FTDI driver and its config change.
**Source:** your `swd_ftdi_project` read a SAMD21 over J3 at up to 15 MHz. I reuse its pin values and sampling method. The old `FTDI_SWD_PLAN.md` targets an API that no longer exists here.

**Status:** phases 1 to 5 are implemented on the `ftdi-swd` branch, without hardware. Phase 6 is open. The reply buffer and reset code have no unit tests, because they need a USB device.

## Phase 1: Pin layouts
- Add `ftdi/layout.rs`: JTAG pins, optional SWD pins, SWDIO direction bit and optional nRESET bit. Existing adapters keep their exact values.
- Add a `layout` driver setting: `debuggerex-j3` or `debuggerex-edge`. The board reports the stock `0403:6010` ID, so it can't be detected safely.
- Pins as level/direction: J3 JTAG `1c08/ff3b`, J3 SWD `0c08/ff3b`, edge JTAG `3c48/ff7b`, edge SWD `2c08/ff3b`.

## Phase 2: SWD encoding (no USB)
- Extend `Command` with "set low pins" and "read bits", and reuse the existing buffering and reply code.
- Change direction with ADBUS5 only (`08` drive, `28` release), with SWCLK held low.
- Sample on the rising edge, then shift each input run by one bit, because probe-rs expects ACK0 in the turnaround slot.
- Fix `Command::len()`: a 7-bit `TdiBits` reports 3 bytes but encodes 6, so the buffer limit can be exceeded.
- Test with a small simulated target: read, write, WAIT, no reply, and a batch larger than the chip buffer.

## Phase 3: Protocol selection
- Store the protocol, with JTAG as the default. Accept SWD only when the layout has SWD pins; otherwise return today's error.
- Use `create_swd` for ARM in SWD mode, and implement `try_as_swd_probe`. RISC-V and Xtensa return "JTAG not available" in SWD mode.
- `attach` applies the pins of the selected protocol. The JTAG path stays unchanged.

## Phase 4: Target reset
- Drive nRESET with ACBUS3 (low = asserted), for `target_reset*` and `swj_pins`. Other pins return "not supported", which triggers the existing SAMD fallback.
- Connect-under-reset asserts reset *before* `attach`, so start MPSSE on first use and don't reinitialise it in `attach`; that would release reset.
- Track pin state so that SWDIO and reset changes don't overwrite each other. Reject `uart_reset` together with a layout that has nRESET.

## Phase 5: Software checks and PR preparation
- Add config parsing tests, docs for `layout`, and one-line changelog fragments. Run fmt, clippy and the `probe-rs` and `probe-rs-tools` tests.
- Split into three stacked PRs: layouts, SWD, reset. Open them only after Phase 6.

## Phase 6: Hardware (last)
- J3 with the SAMD21 at 100 kHz: `info`, RAM read/write, flash and verify, connect-under-reset. Then 1, 4, 10 and 15 MHz; 30 MHz failed in your prototype.
- Then check JTAG on J3, switching SWD to JTAG without a power cycle (a known openOCD problem), and the edge connector, whose SWD is untested so far.

**Not included:** resistor-based SWD adapters, FT4232H debuggerEX, SWO, multidrop testing.
**To confirm:** are you happy with the `layout` setting, and should the edge connector be in the first version? I suggest yes to both.
