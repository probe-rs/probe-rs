#!/usr/bin/env python3
"""Capture a coredump for each embedded-test case of an unwind test firmware.

The script flashes the firmware once, then runs each case with the probe-rs debugger:
`test run <case>`, `wait`, `dump`. It writes `firmware.elf` and `<case>.coredump` into the
output folder.

Example:

    python capture.py --chip stm32u545retx \\
        --elf firmware/stm32u545/target/thumbv8m.main-none-eabihf/release/deps/cases-<hash> \\
        --out stm32u545_1.96.0

Manual cases halt at a breakpoint that the capture sets, for example in a context switch. They
are listed in `manual_cases.txt` in the output folder, one per line:

    <case> <test> <breakpoint address> <hit>

A line `skip <test>` names a test that is only for manual cases, and gets no coredump of its own.

The test halts once when it is ready for the breakpoint. The capture then sets the breakpoint,
resumes, and dumps the core at its `<hit>`th halt. The addresses belong to the `firmware.elf` in
the folder, so `--manual` captures them with that file, and a full capture refuses to replace it
while the folder has manual cases.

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
    parser.add_argument("--elf", type=Path, help="the embedded-test binary")
    parser.add_argument("--out", required=True, type=Path, help="the fixture folder")
    parser.add_argument(
        "--manual",
        action="store_true",
        help="capture the manual cases with the firmware.elf in the fixture folder",
    )
    parser.add_argument("--timeout", type=int, default=10, help="seconds to wait for each halt")
    parser.add_argument("--probe-rs", default="probe-rs", help="the probe-rs executable")
    parser.add_argument("cases", nargs="*", help="cases to capture (default: all)")
    args = parser.parse_args()
    if args.manual:
        args.elf = args.out / "firmware.elf"
    elif not args.elf:
        parser.error("--elf is required without --manual")
    args.elf = args.elf.resolve()
    return args


def manual_lines(out):
    """The fields of each line in the `manual_cases.txt` of the fixture folder."""
    listing = out / "manual_cases.txt"
    if not listing.exists():
        return []
    lines = [line.split("#")[0].split() for line in listing.read_text().splitlines()]
    return [fields for fields in lines if fields]


def skipped_tests(out):
    """The tests that are only for manual cases."""
    return {fields[1] for fields in manual_lines(out) if len(fields) == 2 and fields[0] == "skip"}


def manual_cases(out):
    """The manual cases of the fixture folder, as (case, test, address, hit) tuples."""
    cases = []
    for fields in manual_lines(out):
        if len(fields) == 2 and fields[0] == "skip":
            continue
        if len(fields) != 4 or not fields[3].isdigit() or int(fields[3]) < 1:
            sys.exit(
                "manual_cases.txt: expected `<case> <test> <address> <hit>` or `skip <test>`, "
                f"got `{' '.join(fields)}`"
            )
        case, test, address, hit = fields
        cases.append((case, test, address, int(hit)))
    return cases


def list_tests(args):
    listing = debug(args, ["test list"], SESSION_TIMEOUT)
    tests = [line.strip() for line in listing.splitlines() if TEST_NAME.match(line.strip())]
    if not tests:
        sys.exit(f"No test cases found:\n{listing}")
    return tests


def select_tests(args, tests, firmware):
    """The tests to capture. All coredumps in the folder must come from the same `firmware.elf`."""
    manual = manual_cases(args.out)
    if manual and firmware.exists() and not filecmp.cmp(firmware, args.elf, shallow=False):
        sys.exit(
            f"{args.out} has manual cases for its firmware.elf. Update their addresses in "
            "manual_cases.txt for the new build, copy it to firmware.elf and capture them with "
            "--manual, then capture the other cases."
        )
    skipped = skipped_tests(args.out)
    tests = [t for t in tests if t not in skipped]
    if not args.cases:
        keep = {f"{case}.coredump" for case, _, _, _ in manual}
        for coredump in args.out.glob("*.coredump"):
            if coredump.name not in keep:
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


def capture_manual(args):
    """Captures each manual case in its own session, and returns the names of the missing ones."""
    cases = manual_cases(args.out)
    if args.cases:
        unknown = set(args.cases) - {case for case, _, _, _ in cases}
        if unknown:
            sys.exit(f"Unknown manual cases: {', '.join(sorted(unknown))}")
        cases = [c for c in cases if c[0] in args.cases]
    missing = []
    for case, test, address, hit in cases:
        coredump = args.out / f"{case}.coredump"
        coredump.unlink(missing_ok=True)
        commands = [f"test run {test}", f"wait {args.timeout}", f"break *{address}", "c"]
        commands += [f"wait {args.timeout}", "c"] * (hit - 1)
        commands += [f"wait {args.timeout}", f"dump {coredump.name}"]
        timeout = SESSION_TIMEOUT + (hit + 1) * args.timeout + DUMP_TIMEOUT
        try:
            output = debug(args, commands, timeout)
            print(output)
        except SystemExit as error:
            print(f"{case}: {error}")
            output = ""
        # A missed halt makes the next `wait` count the wrong hit, so the dump is not this case.
        if "did not halt" in output:
            coredump.unlink(missing_ok=True)
        if not coredump.exists():
            missing.append(case)
    return missing


def main():
    args = parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    firmware = args.out / "firmware.elf"

    if args.manual:
        missing = capture_manual(args)
        if missing:
            sys.exit(f"No coredump for: {', '.join(missing)}")
        print(f"Captured the manual cases in {args.out}")
        return

    tests = select_tests(args, list_tests(args), firmware)
    missing = capture(args, tests)
    if missing:
        sys.exit(f"No coredump for: {', '.join(missing)}")
    if not (firmware.exists() and firmware.samefile(args.elf)):
        shutil.copyfile(args.elf, firmware)
    print(f"Captured {len(tests)} coredumps in {args.out}")


if __name__ == "__main__":
    main()
