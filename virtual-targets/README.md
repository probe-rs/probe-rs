# virtual-targets

Public-API integration tests for `probe-rs` over emulated debug targets on JTAG, SWD, and XDM wires. This crate is a member of the `probe-rs` Cargo workspace and depends on `probe-rs` with default features. It does not enable the `probe-rs` `test` feature or import internal `probe-rs` modules.

## Wire-level fake probe

`FakeProbe` (`src/probe.rs`) implements public probe driver traits and lets `probe-rs` build protocol transactions itself:

- `BitbangJtag::shift(tms, tdi, capture)` shifts one bit per clock through a 16-state IEEE 1149.1 TAP state machine. `probe-rs`'s blanket `JtagProbe` implementation (`walk_batch` and `run_bitbang_batch`) builds TAP paths and shifts from those bits.
- `BitbangSwd::swd_io` answers SWD bit streams with packet framing checks, turnaround, ACKs, data and parity bits, line resets, and TMS shifts in JTAG mode. `probe-rs`'s SWD batch lowering and `SwdPort` retry logic drive it.
- `DebugProbe` provides `try_get_arm_debug_interface`, `try_get_riscv_interface_builder` (`JtagDtmBuilder` over `FakeProbe`'s JTAG chain), and `try_get_xtensa_interface` (`XtensaCommunicationInterface` over the same chain), along with `JtagChainAccess`. `FakeProbe` does not implement `SwoAccess`.

`FakeProbe` selects one of three JTAG TAP personalities from the target model:

| TAP personality | IR width | IR instructions |
|---|---:|---|
| ARM JTAG-DP (DPv1 or DPv3) | 4 | `IDCODE` (0xE), `DPACC` (0xA), `APACC` (0xB), `ABORT` (0x8), and BYPASS, with pipelined 35-bit DR transfers and sticky status bits |
| RISC-V JTAG-DTM | 5 | `IDCODE` (0x01), `DTMCS` (0x10, 32-bit), `DMI` (0x11, 41-bit, `abits` 7), pipelined DMI requests and responses, `dmireset`, and `dmihardreset` |
| Xtensa XDM | 5 | `IDCODE` (0x1E), NAR or NDR (`0x1C`, 8-bit or 32-bit scan length), PowerControl (`0x08`), and PowerStatus (`0x09`) |

The target models (`src/arm_model/`, `src/riscv_model.rs`, `src/xtensa_model.rs`) are state machines that do not import `probe-rs`. They model ADIv5 and ADIv6 DPs and MEM-APs, Cortex-M debug registers with FPB, DWT, and Thumb instructions, ARMv7-A/R debug registers with DTR instructions, ARMv8-A debug and CTI blocks, RISC-V Debug Module v0.13 (abstract commands, a program buffer with CSR instructions, system bus, triggers, and `hartsel`), and Xtensa Nexus registers and instructions.

Tests use `TargetHandle` to set target memory or target registers and to inject target faults: SWD or JTAG WAIT responses, sticky DMI status, RISC-V `cmderr`, and Xtensa NAR status or instruction faults. Tests call `probe-rs` through its public `Probe`, `Session`, `Core`, `CoreInterface`, `MemoryInterface`, `JtagChain`, `DebugPortWire`, `Dwt`, `get_riscv_interface`, and `get_arm_interface` APIs.

## Target families

| Family | Configuration and coverage | Protocols |
|---|---|---|
| Cortex-M | Armv6-M (M0+, 4 rev-0 FPB units), Armv7-M (M3), Armv7E-M (M4 or M7), and Armv8-M (M23, M33, M55, or M85) | JTAG and SWD |
| ARMv7-A and ARMv7-R | TMS570-style debug registers, DTR instructions, banked registers, big-endian access, FPU, CPSR modes, 8 breakpoint units, Thumb halfword breakpoints, watchpoints, and DTR reset handling | JTAG and SWD |
| ARMv8-A | BCM2711-style Cortex-A72 debug and CTI in AArch64 and AArch32 | JTAG and SWD |
| RISC-V | RV32 and RV64 with multi-hart and hart-0-unavailable cases | JTAG-DTM |
| Xtensa | Default, FPU, and 64-AR windowed core profiles | JTAG or XDM |

## Test files

Each test file groups tests by target or protocol. Most cases run over both JTAG and SWD.

- `tests/black_box.rs` covers standalone JTAG and SWD attach, step, reset, memory, and the JTAG ABORT regression.
- `tests/common_suite.rs` covers halt, step, FPB units, breakpoint set and clear, reset, block memory, and JTAG or SWD WAIT retries with sticky status bit recovery.
- `tests/dwt.rs` covers Armv7-M DWT SBZ fields, Armv8-M DWT layout and ID bits, and watchpoint triggers with read and write access filtering.
- `tests/jtag_state_machine.rs` covers all six public TAP resting states, TMS-only `jtag_sequence` runs, repeated TAP resets, and Session execution afterward.
- `tests/cortex_m_profiles.rs` runs the common Cortex-M suite on the Armv6-M, Armv7-M, Armv7E-M, and Armv8-M profiles and checks the Armv8-M VPR register when MVE is present.
- `tests/arm_a_profile.rs` covers ARMv7-A, ARMv7-R, and ARMv8-A, including TMS570 regression cases and reset-sequence core types through a custom `ArmDebugSequence`.
- `tests/armv7_clobber.rs` reproduces the ARMv7 `prepare_for_clobber` bug on a cached `r0` with `dirty = false`. Its four tests fail on `black-box-validation` until `prepare_for_clobber` marks already-cached registers dirty before a clobber.
- `tests/riscv.rs` covers RV32 and RV64 stepping, breakpoints, reset, 64-bit registers, `ebreak`, DMI busy or failed requests, abstract-command errors, `mcontrol` triggers, program-buffer memory access, and hart selection.
- `tests/xtensa.rs` covers halt, step, breakpoints, reset, step from a hardware breakpoint, memory access, XDM instruction faults, NAR status, FPU registers, and windowed registers.

## Regression tests against pre-fix `probe-rs`

Each regression test in this table fails on the parent of its fix commit and passes on the fixed commit. To check a row yourself, point `Cargo.toml` at a temporary git worktree of `probe-rs` for that parent commit:

| Fix commit | Parent commit | Test that fails on the parent | Failure on the parent |
|---|---|---|---|
| `c80a55e` Fix JTAG DP abort payload bits | `842cf17637` | `black_box::jtag_wait_retry_clears_overrun_with_abort_bits` | `Arm(Dap(FaultResponse))` because sticky overrun stays set |
| `ad78abc` Fix DWT address-comparison SBZ fields | `e9c6331012` | `dwt::armv7m_dwt_address_comparisons_clear_sbz_fields` | `DATAVSIZE` stays `0b10` (`left: 2048`, `right: 0`) |
| `e95616b6` Fix Armv8-M DWT data trace and watchpoint layout | `7286c98191` | `dwt::armv8m_dwt_layout_uses_match_action_and_preserves_id` | Wrong Armv8-M `MATCH` or `ACTION` bits |
| `311e8b28` Fix Xtensa step from a hardware breakpoint | `eb2a769b88` | `xtensa::xtensa_step_from_hardware_breakpoint_advances_once` | Step from a breakpoint does not advance PC by one instruction |
| `74f48abb` Fix ARMv7-R debug issues exposed by TMS570 hardware validation | `9c9d5ceb85` | Six tests in the next table | Results in the next table |
| `f470c3b` Fix RISC-V hart discovery when hart 0 is unavailable | `8ddb73b57d` | `riscv::riscv_hart_zero_unavailable_keeps_hart_one_enabled` | Assertion `!interface.hart_enabled(0)` fails |

On `9c9d5ceb85`, the parent of `74f48abb`, six tests fail with these results:

| Test | Result on `9c9d5ceb85` |
|---|---|
| `armv7ar_reset_drains_stale_dtrrx_before_writeback` | PC reads `0xDEADBEEF` from stale DTRRX instead of `0x1004` |
| `armv7r_thumb_step_and_halfword_breakpoint` | Thumb step moves PC to `0x1004` instead of halfword `0x1002` |
| `armv7ar_watchpoint_before_access_and_step_from_watchpoint` | Step re-hits the watchpoint and leaves PC at `0x1000` instead of `0x1004` |
| `armv7r_memory_lengths_faults_and_big_endian` | Big-endian byte read returns `0x44` instead of `0x11` |
| `armv7ar_banked_registers` | Shared SYS/USR bank reads `0x55550006` instead of `0x55550000` |
| `armv7ar_fpu_and_cpsr_register_access` | CPSR mode bits read `0x0` instead of `0x12` |

## Fix commits

The first commit on this branch adds the test crate without the production fixes, and the commits after it apply the fixes. Each regression test fails until its matching fix commit is applied and passes afterwards, except step-over-breakpoint on hardware breakpoints, which `6c126e365` on `origin/master` already handles.

## Running

Run the tests, linter, and formatter check from the workspace root:

```sh
cargo test -p virtual-targets
cargo clippy -p virtual-targets --all-targets -- -D warnings
cargo fmt --all -- --check
```

On the first commit, before the fixes, 20 test functions fail and 27 pass. On the branch tip after all fixes, all 47 test functions pass.
