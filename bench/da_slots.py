"""How many of a `DoubleArrayIndex`'s slots hold a node, on the two lexicons the docs quote.

A double array spends one slot a trie node and leaves the rest empty, so the share used is what its
placement achieved. It is read twice, independently: off the blob, as the slots whose label is not
0 (label 0 is no character) plus the root's, and off the keys, as one node a distinct character
prefix plus the root. Nothing is timed.

Run:
  LEXINDEX_CORPORA=<dir holding downloads/> uv run --no-sync python bench/da_slots.py
"""

from __future__ import annotations

import hashlib
import json
import struct
import sys
from pathlib import Path

import _results
import corpora
import lexindex

WORDS = Path("/usr/share/dict/words")
JIEBA = f"jieba-{corpora.JIEBA_TAG}-dict.txt"
HEADER = 64
SLOTS_AT = 20
LABEL_MASK = 0xFFFF


def _words() -> list[str]:
    with WORDS.open(encoding="utf-8", errors="ignore") as f:
        return sorted({line.strip() for line in f if line.strip()})


def _jieba() -> list[str]:
    want = json.loads(corpora.MANIFEST.read_text(encoding="utf-8"))["downloads"][JIEBA]
    path = corpora.DOWNLOADS / JIEBA
    if not path.exists():
        sys.exit(f"{path} missing: `uv run --no-sync python bench/corpora.py build jieba-dict`")
    got = hashlib.sha256(path.read_bytes()).hexdigest()
    if got != want["sha256"]:
        sys.exit(f"{path}: sha256 {got}, the manifest pins {want['sha256']}")
    lines = path.read_text(encoding="utf-8").splitlines()
    return sorted({line.split(" ")[0] for line in lines if line})


def _cell(lexicon: str, words: list[str]) -> dict[str, object]:
    blob = lexindex.DoubleArrayIndex(words).to_bytes()
    (slots,) = struct.unpack_from("<Q", blob, SLOTS_AT)
    labels = struct.unpack_from(f"<{slots}Q", blob, HEADER)
    used = 1 + sum(1 for slot in labels if slot & LABEL_MASK)
    nodes = 1 + len({w[:i] for w in words for i in range(1, len(w) + 1)})
    if used != nodes:
        sys.exit(f"{lexicon}: {used} slots hold a label, but the keys make {nodes} nodes")
    return {
        "lexicon": lexicon,
        "words": len(words),
        "slots": slots,
        "slots_used": used,
        "share_used": round(used / slots, 4),
    }


def main() -> int:
    cells = [
        _cell("English words, /usr/share/dict/words", _words()),
        _cell(f"jieba {corpora.JIEBA_TAG} dict.txt", _jieba()),
    ]
    for c in cells:
        print(
            f"{c['lexicon']:<38} {c['words']:>8,} words {c['slots']:>10,} slots "
            f"{c['slots_used']:>10,} used  {100 * c['share_used']:.2f} %"
        )
    out = _results.write("da-slots", cells)
    print(f"results → {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
