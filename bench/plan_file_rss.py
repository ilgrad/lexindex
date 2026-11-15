"""The peak resident memory of `lexindex plan` over a keys file, streamed and held.

`lexindex plan <file>` prices the file through `plan_file`, which sorts it externally and never
holds it; `lexindex plan - < <file>` reads the same keys from standard input, which cannot be read
twice, so it holds them and prices them through `plan`. Each runs in a process of its own, and the
kernel's count of the process's peak resident set is read when it exits. The two ladders are
compared byte for byte. Nothing is timed. `plan_file` spills its runs beside the file, so the file
must sit in a writable directory.

Run:
  uv run --no-project python bench/plan_file_rss.py target/release/lexindex <keys.txt> > \\
      bench/results/plan-file-rss-<date>-<host>-<commit>.txt
"""

from __future__ import annotations

import os
import platform
import subprocess
import sys
from datetime import date
from pathlib import Path


def run(argv: list[str], stdin: Path | None) -> tuple[bytes, int]:
    """The process's standard output and its peak resident set in KiB."""
    with open(stdin or os.devnull, "rb") as source:
        child = subprocess.Popen(argv, stdin=source, stdout=subprocess.PIPE)
        out = child.stdout.read()
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
    if child.returncode != 0:
        sys.exit(f"{' '.join(argv)} exited {child.returncode}")
    return out, usage.ru_maxrss


def main(binary: str, keys: str) -> int:
    path = Path(keys)
    lines = sum(1 for _ in path.open("rb"))
    commit = subprocess.run(
        ["git", "rev-parse", "--short", "HEAD"], capture_output=True, text=True, check=True
    ).stdout.strip()
    version = subprocess.run([binary, "--help"], capture_output=True, text=True).stdout
    streamed, streamed_kib = run([binary, "plan", str(path)], None)
    held, held_kib = run([binary, "plan", "-"], path)
    print(f"date: {date.today()}")
    print(f"host: {platform.node()}, {platform.system()} {platform.release()}")
    print(f"commit: {commit}")
    print(f"binary: {version.splitlines()[0]}")
    print(f"keys: {path.name}, {lines} lines, {path.stat().st_size} bytes")
    print(f"streamed (plan_file): peak resident {streamed_kib} KiB")
    print(f"held (plan): peak resident {held_kib} KiB")
    print(f"ladders identical: {'yes' if streamed == held else 'no'}")
    print()
    sys.stdout.write(streamed.decode())
    return 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
