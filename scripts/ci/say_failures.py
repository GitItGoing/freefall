#!/usr/bin/env python3
"""Run a test command, and when it fails also say what failed as a GitHub note.

    python scripts/ci/say_failures.py cargo test --no-fail-fast

GitHub shows a job's log only to people who are signed in; a note on the run
can be read by anyone. The output and the exit code stay the command's own.
"""

from __future__ import annotations

import re
import subprocess
import sys

# pytest's error lines and summary, a Rust panic, a failed Rust test, a compiler error,
# where each thread was when a test hung (tests/hang_guard.py).
SAYS = re.compile(
    r"^(E  |FAILED |ERROR |error|test .* FAILED$|    \S+$|(Current t|T)hread 0x|  File \".*\", line \d+ in )"
    r"|panicked at|Fatal|Timeout"
)
AFTER = 4  # lines after a panic: its message
LIMIT = 50_000  # characters; GitHub cuts a note at 64 KB
NAMED = re.compile(r"^(FAILED |ERROR |test .* FAILED$)")


def failures(text: str) -> str:
    keep, left = [], 0
    for line in text.splitlines():
        if "panicked at" in line:
            left = AFTER + 1
        if left or SAYS.search(line):
            keep.append(line.rstrip())
        left = max(0, left - 1)
    # Every failed test by name first: the details after them may not all fit.
    names = [line for line in keep if NAMED.search(line)]
    details = [line for line in keep if not NAMED.search(line)]
    if not keep:
        return text.rstrip()[-LIMIT:]
    return "\n".join(names + details)[:LIMIT]


def note(title: str, text: str) -> str:
    for a, b in (("%", "%25"), ("\r", ""), ("\n", "%0A")):
        text = text.replace(a, b)
    return f"::error title={title}::{text}"


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__, file=sys.stderr)
        return 2
    run = subprocess.Popen(argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    seen = []
    for line in run.stdout:
        sys.stdout.buffer.write(line)
        sys.stdout.buffer.flush()
        seen.append(line)
    code = run.wait()
    if code:
        said = note("failed", failures(b"".join(seen).decode("utf-8", "replace")))
        sys.stdout.buffer.write(said.encode() + b"\n")
        sys.stdout.buffer.flush()
    return code


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
