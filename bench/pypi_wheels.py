"""Which wheels each package has on PyPI today: the install story of the migration pages.

A package without a wheel for an interpreter is a C compiler and a build away from installing on
it, and a pure-Python one installs anywhere. This reads PyPI's JSON API for the latest release of
each package named and prints, per interpreter tag, the platforms it ships a wheel for. Nothing is
installed or run. The migration pages cite the dated output in `bench/results/`.

Run:
  uv run --no-project python bench/pypi_wheels.py lexindex marisa-trie ... > \\
      bench/results/pypi-wheels-<date>.txt
"""

from __future__ import annotations

import json
import re
import sys
import urllib.request
from collections import defaultdict
from datetime import date

PLATFORM = (
    (re.compile(r"manylinux_\d+_\d+|manylinux\d+"), "manylinux"),
    (re.compile(r"musllinux_\d+_\d+"), "musllinux"),
    (re.compile(r"macosx_\d+_\d+"), "macosx"),
)


def release(name: str) -> dict:
    request = urllib.request.Request(
        f"https://pypi.org/pypi/{name}/json", headers={"User-Agent": "lexindex-bench"}
    )
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)


def platform(tag: str) -> str:
    for pattern, family in PLATFORM:
        tag = pattern.sub(family, tag)
    return tag


def main(names: list[str]) -> int:
    print(f"PyPI JSON API, latest release of each package, read {date.today()}")
    for name in names:
        data = release(name)
        info, files = data["info"], data["urls"]
        uploaded = max((f["upload_time"][:10] for f in files), default="none")
        wheels: dict[str, set[str]] = defaultdict(set)
        sdist = False
        for f in files:
            filename = f["filename"]
            if not filename.endswith(".whl"):
                sdist = True
                continue
            python, abi, platforms = filename[: -len(".whl")].split("-")[-3:]
            wheels[f"{python}-{abi}"].update(platform(p) for p in platforms.split("."))
        print()
        print(
            f"{info['name']} {info['version']}, uploaded {uploaded}, "
            f"requires-python {info.get('requires_python') or 'unstated'}, "
            f"sdist {'yes' if sdist else 'no'}"
        )
        if not wheels:
            print("  no wheel")
        for tag in sorted(wheels):
            print(f"  {tag}: {' '.join(sorted(wheels[tag]))}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
