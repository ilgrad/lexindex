"""How much of a ``load_mmap``-ed blob the kernel maps 2 MiB at a time, per filesystem.

Counts only, no clock: every number is a field of ``/proc/self/smaps`` for one mapping of the
blob. For each directory given, a ``PerfectHashIndex`` over the keys is saved there and the file
is seen in four states:

1. ``load_mmap`` in a fresh process, every key looked up;
2. a mapping of the file at a 2 MiB-aligned address, advised ``MADV_HUGEPAGE`` before its first
   touch, the file's cached pages dropped first where the filesystem can drop them;
3. the recipe of ``docs/usage.md``: the file mapped by Python's ``mmap`` wherever the kernel
   puts it, advised ``MADV_COLLAPSE``, with what the call returned, and then touched;
4. ``load_mmap`` in a fresh process again, every key looked up.

State 2 chooses an aligned address itself, so a 0 there says the page cache holds no 2 MiB
folios, not that the address was off; the other states take the address the kernel gave, which
is what a caller gets. The ceiling is the blob's whole 2 MiB ranges: the tail past the last one
is never mapped by PMD.

Run: ``uv run --no-sync python bench/thp_mmap.py <keys file> <dir> [<dir> ...]``, after
``uv run --with maturin maturin develop --release``.
"""

from __future__ import annotations

import ctypes
import mmap
import os
import platform
import subprocess
import sys
from pathlib import Path

import lexindex

HUGE = 2 << 20
MADV_HUGEPAGE = 14
MADV_COLLAPSE = 25  # Linux 6.1+; Python's mmap module does not name it
PROT_NONE, PROT_READ = 0, 1
MAP_SHARED, MAP_PRIVATE, MAP_FIXED, MAP_ANONYMOUS = 0x01, 0x02, 0x10, 0x20
MAP_FAILED = ctypes.c_void_p(-1).value
FIELDS = ("Rss", "FilePmdMapped", "ShmemPmdMapped")
THP = Path("/sys/kernel/mm/transparent_hugepage")

libc = ctypes.CDLL(None, use_errno=True)
libc.mmap.restype = ctypes.c_void_p
libc.mmap.argtypes = (
    ctypes.c_void_p,
    ctypes.c_size_t,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_int,
    ctypes.c_long,
)
libc.munmap.argtypes = (ctypes.c_void_p, ctypes.c_size_t)
libc.madvise.argtypes = (ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int)


def mapping(*, path: str | None = None, start: int | None = None) -> str:
    """The counted fields of this process's one mapping of `path`, or the one at `start`."""
    rows: list[tuple[int, dict[str, str]]] = []
    inside = False
    with open("/proc/self/smaps") as f:
        for line in f:
            head = line.split()
            if not head[0].endswith(":"):
                lo = int(head[0].split("-")[0], 16)
                inside = (path is not None and " ".join(head[5:]) == path) or lo == start
                if inside:
                    rows.append((lo, {}))
            elif inside and head[0][:-1] in FIELDS:
                rows[-1][1][head[0][:-1]] = head[1]
    if len(rows) != 1:
        raise RuntimeError(f"{len(rows)} mappings of {path or hex(start or 0)} in smaps")
    lo, fields = rows[0]
    return f"addr%2MiB={lo % HUGE:#08x} " + " ".join(f"{k}={fields[k]} kB" for k in FIELDS)


def load(blob: str, keys: str) -> None:
    """State 1 or 4, run in the child process."""
    idx = lexindex.PerfectHashIndex.load_mmap(blob)
    ids = idx.ids_of(read_keys(keys))
    if None in ids:
        raise RuntimeError("a key of the index answered None")
    print(mapping(path=blob))


def read_keys(path: str) -> list[str]:
    return [k for k in Path(path).read_text().split("\n") if k]


def fresh_load(blob: Path, keys: str) -> str:
    out = subprocess.run(
        [sys.executable, __file__, "--load", str(blob), keys],
        capture_output=True,
        text=True,
        check=True,
        timeout=600,
    )
    return out.stdout.strip()


class Aligned:
    """`size` bytes of `fd` mapped shared and read-only at a 2 MiB-aligned address."""

    def __init__(self, fd: int, size: int) -> None:
        self.span = size + HUGE
        self.base = libc.mmap(None, self.span, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0)
        if self.base == MAP_FAILED:
            raise OSError(ctypes.get_errno(), "reserving the span")
        self.addr = (self.base + HUGE - 1) & ~(HUGE - 1)
        self.size = size
        got = libc.mmap(self.addr, size, PROT_READ, MAP_SHARED | MAP_FIXED, fd, 0)
        if got != self.addr:
            raise OSError(ctypes.get_errno(), "mapping the file at the aligned address")

    def advise(self, advice: int) -> str:
        if libc.madvise(self.addr, self.size, advice) == 0:
            return "ok"
        return os.strerror(ctypes.get_errno())

    def touch(self) -> None:
        ctypes.string_at(self.addr, self.size)

    def close(self) -> None:
        libc.munmap(self.base, self.span)


def mount_of(directory: Path) -> str:
    best = ("", "?", "?")
    with open("/proc/self/mounts") as f:
        for line in f:
            _, point, fstype, options, *_ = line.split()
            inside = directory == Path(point) or Path(point) in directory.parents
            if inside and len(point) > len(best[0]):
                best = (point, fstype, options)
    return f"{best[1]} on {best[0]} ({best[2]})"


def setting(name: str) -> str:
    text = (THP / name).read_text()
    return text[text.index("[") + 1 : text.index("]")]


def run(directory: Path, keys: str, n: int) -> None:
    directory = directory.resolve()
    blob = directory / "thp-mmap.bix"
    lexindex.PerfectHashIndex(read_keys(keys)).save(blob)
    size = blob.stat().st_size
    print(f"== {mount_of(directory)}")
    print(f"   PerfectHashIndex over {n} keys: {size} bytes, {size // HUGE} whole 2 MiB ranges")
    print(f"   ceiling: {size // HUGE * 2048} kB")
    try:
        print(f"1. load_mmap, as saved          : {fresh_load(blob, keys)}")
        fd = os.open(blob, os.O_RDONLY)
        try:
            os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            m = Aligned(fd, size)
            said = m.advise(MADV_HUGEPAGE)
            m.touch()
            print(f"2. MADV_HUGEPAGE, first touch   : {mapping(start=m.addr)} (madvise: {said})")
            m.close()
        finally:
            os.close(fd)
        with open(blob, "rb") as f, mmap.mmap(f.fileno(), 0, prot=mmap.PROT_READ) as m:
            try:
                m.madvise(MADV_COLLAPSE)
                said = "ok"
            except OSError as e:
                said = e.strerror
            m.read()
            print(f"3. MADV_COLLAPSE, then touch    : {mapping(path=str(blob))} (madvise: {said})")
        print(f"4. load_mmap, after the collapse: {fresh_load(blob, keys)}")
    finally:
        blob.unlink()


def main() -> None:
    if sys.argv[1] == "--load":
        load(sys.argv[2], sys.argv[3])
        return
    keys, dirs = sys.argv[1], sys.argv[2:]
    n = len(read_keys(keys))
    print(f"lexindex {lexindex.__version__}, Python {platform.python_version()}")
    print(f"Linux {platform.release()}, transparent_hugepage:")
    names = (
        "enabled",
        "defrag",
        "shmem_enabled",
        "hugepages-2048kB/enabled",
        "hugepages-2048kB/shmem_enabled",
    )
    print("   " + ", ".join(f"{name}={setting(name)}" for name in names))
    print(f"keys: {Path(keys).name}, {n} keys")
    for d in dirs:
        run(Path(d), keys, n)


if __name__ == "__main__":
    main()
