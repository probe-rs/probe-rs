#!/usr/bin/env python3
"""Capture a coredump for each embedded-test case of an unwind test firmware.

The script flashes the firmware once, then runs each case with the probe-rs debugger:
`test run <case>`, `wait`, `dump`. It writes `firmware.elf` and `<case>.coredump` into the
output folder.

Example:

    python capture.py --chip stm32u545retx \\
        --elf firmware/stm32u545/target/thumbv8m.main-none-eabihf/release/deps/cases-<hash> \\
        --out stm32u545_1.96.0

Needs Python 3.8 and a probe-rs build with the `wait` debugger command.
"""

import argparse
import filecmp
import re
import shutil
import subprocess
import sys
from pathlib import Path

# A test name in the `test list` reply, for example `tests::nested_exceptions`.
TEST_NAME = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*(::[A-Za-z_][A-Za-z0-9_]*)+$")

# The time for probe-rs to attach and flash, in seconds.
SESSION_TIMEOUT = 120

# The time to dump all RAM of one case, in seconds. An RP2040 dump through a Pico probe takes
# about 40 s.
DUMP_TIMEOUT = 120


def case_name(test):
    return test.split("::")[-1]


def debug(args, commands, timeout):
    """Runs `probe-rs debug` in the output folder with the `-c` commands, and returns its output."""
    command = [args.probe_rs, "debug", "--chip", args.chip, "--launch", "--no-catch-hardfault"]
    if args.probe:
        command += ["--probe", args.probe]
    command.append(str(args.elf))
    for c in commands + ["quit"]:
        command += ["-c", c]
    try:
        result = subprocess.run(
            command,
            cwd=args.out,
            capture_output=True,
            text=True,
            errors="replace",
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        sys.exit(f"probe-rs did not finish within {timeout} s.")
    output = result.stdout + result.stderr
    if result.returncode != 0:
        sys.exit(f"probe-rs failed with exit code {result.returncode}:\n{output}")
    return output


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--chip", required=True)
    parser.add_argument("--probe", help="probe selector, for example 0483:374e:<serial>")
    parser.add_argument("--elf", required=True, type=Path, help="the embedded-test binary")
    parser.add_argument("--out", required=True, type=Path, help="the fixture folder")
    parser.add_argument("--timeout", type=int, default=10, help="seconds to wait for each halt")
    parser.add_argument("--probe-rs", default="probe-rs", help="the probe-rs executable")
    parser.add_argument("cases", nargs="*", help="cases to capture (default: all)")
    args = parser.parse_args()
    args.elf = args.elf.resolve()
    return args


def list_tests(args):
    listing = debug(args, ["test list"], SESSION_TIMEOUT)
    tests = [line.strip() for line in listing.splitlines() if TEST_NAME.match(line.strip())]
    if not tests:
        sys.exit(f"No test cases found:\n{listing}")
    return tests


def select_tests(args, tests, firmware):
    """The tests to capture. All coredumps in the folder must come from the same `firmware.elf`."""
    if not args.cases:
        for coredump in args.out.glob("*.coredump"):
            coredump.unlink()
        return tests

    unknown = set(args.cases) - {case_name(t) for t in tests}
    if unknown:
        sys.exit(f"Unknown cases: {', '.join(sorted(unknown))}")
    if firmware.exists() and not filecmp.cmp(firmware, args.elf, shallow=False):
        sys.exit(f"{firmware} is from another build. Capture all cases.")
    return [t for t in tests if case_name(t) in args.cases]


def capture(args, tests):
    """Runs every test and dumps the core, and returns the names of the missing coredumps."""
    commands = []
    for test in tests:
        coredump = args.out / f"{case_name(test)}.coredump"
        coredump.unlink(missing_ok=True)
        commands += [f"test run {test}", f"wait {args.timeout}", f"dump {coredump.name}"]
    timeout = SESSION_TIMEOUT + len(tests) * (args.timeout + DUMP_TIMEOUT)
    output = debug(args, commands, timeout)
    print(output)

    missing = [t for t in tests if not (args.out / f"{case_name(t)}.coredump").exists()]
    if "did not halt" in output and not missing:
        missing = ["a case that did not halt"]
    return missing


def main():
    args = parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    firmware = args.out / "firmware.elf"

    tests = select_tests(args, list_tests(args), firmware)
    missing = capture(args, tests)
    if missing:
        sys.exit(f"No coredump for: {', '.join(missing)}")
    shutil.copyfile(args.elf, firmware)
    print(f"Captured {len(tests)} coredumps in {args.out}")


if __name__ == "__main__":
    main()
