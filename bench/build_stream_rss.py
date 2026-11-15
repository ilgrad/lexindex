"""The peak resident memory of `lexindex build` over a keys file, streamed and held.

For each kind, `--stream always` builds straight from the file and `--stream never` holds the
corpus first. Each build runs in a process of its own, and the kernel's count of the process's peak
resident set is read when it exits. The two blobs are compared byte for byte. Nothing is timed. A
streamed build spills its runs beside the file, so the file must sit in a writable directory.

Run:
  uv run --no-project python bench/build_stream_rss.py target/release/lexindex <keys.txt> > \\
      bench/results/build-stream-rss-<date>-<host>-<commit>.txt
"""

from __future__ import annotations

import filecmp
import platform
import subprocess
import sys
from datetime import date
from pathlib import Path

from plan_file_rss import run

KINDS = ["string", "dict", "compact", "closed", "perfect"]


def main(binary: str, keys: str) -> int:
    path = Path(keys)
    lines = sum(1 for _ in path.open("rb"))
    commit = subprocess.run(
        ["git", "rev-parse", "--short", "HEAD"], capture_output=True, text=True, check=True
    ).stdout.strip()
    version = subprocess.run([binary, "--help"], capture_output=True, text=True).stdout
    print(f"date: {date.today()}")
    print(f"host: {platform.node()}, {platform.system()} {platform.release()}")
    print(f"commit: {commit}")
    print(f"binary: {version.splitlines()[0]}")
    print(f"keys: {path.name}, {lines} lines, {path.stat().st_size} bytes")
    print()
    print(f"{'kind':<8} {'held KiB':>10} {'streamed KiB':>13} {'blob bytes':>11}  identical")
    for kind in KINDS:
        peaks = {}
        for mode in ("never", "always"):
            blob = path.with_name(f"{path.stem}.{kind}.{mode}")
            _, peaks[mode] = run(
                [binary, "build", str(path), str(blob), "--index", kind, "--stream", mode], None
            )
        held = path.with_name(f"{path.stem}.{kind}.never")
        streamed = path.with_name(f"{path.stem}.{kind}.always")
        same = filecmp.cmp(held, streamed, shallow=False)
        print(
            f"{kind:<8} {peaks['never']:>10} {peaks['always']:>13} {held.stat().st_size:>11}"
            f"  {'yes' if same else 'no'}",
            flush=True,
        )
        held.unlink()
        streamed.unlink()
    return 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
