#!/usr/bin/env python3
"""Run each real-terminal TUI test alone and cap stalls with a clear name."""

import os
import signal
import subprocess
import sys


def run(args, timeout=None):
    process = subprocess.Popen(args, start_new_session=True)
    try:
        return process.wait(timeout=timeout)
    except subprocess.TimeoutExpired:
        print(f"Timed out after {timeout}s: {' '.join(args)}", flush=True)
        os.killpg(process.pid, signal.SIGTERM)
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
        return 124


def main():
    cargo = ["cargo", "test", "--locked", "--test", "tui"]
    listed = subprocess.run(
        cargo + ["--", "--list"], check=True, text=True, capture_output=True
    ).stdout
    tests = [line.split(": test", 1)[0] for line in listed.splitlines() if line.endswith(": test")]
    if not tests:
        print("No TUI tests found", file=sys.stderr)
        return 1

    print(f"Running {len(tests)} TUI tests individually (60s timeout each)", flush=True)
    for index, name in enumerate(tests, 1):
        print(f"[{index}/{len(tests)}] {name}", flush=True)
        code = run(cargo + [name, "--", "--exact", "--nocapture"], timeout=60)
        if code:
            return code
    return 0


if __name__ == "__main__":
    sys.exit(main())
