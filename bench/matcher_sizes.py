"""What a lexicon matched against running text weighs, in lexindex and in the two Python matchers
most code that does this today imports.

pyahocorasick and flashtext answer "which lexicon entries occur in this text": the first an
Aho-Corasick automaton in C, the second a trie of nested Python dicts. lexindex answers it with
`DoubleArrayIndex` and `StringIndex`. This prices the lexicon in each, over two: the English words
`bench/compare.py` reads and the words of jieba's `dict.txt`, from the download `bench/corpora.py`
pins by SHA-256. Every entry maps to an integer, its rank, as a lexindex id does.

lexindex's bytes are its serialised blob, what a file holds and a mapping reads. pyahocorasick's are
its own count of its trie (`get_stats()["total_size"]`), and its pickle beside it, which is how it
saves one. flashtext lives in the Python heap only: its bytes are what `tracemalloc` sees the build
take, which moves by a few dozen bytes between runs. Nothing is timed, so no quiet machine is
needed.

Run:
  LEXINDEX_CORPORA=<dir holding downloads/> uv run --no-sync --with pyahocorasick \\
      --with flashtext python bench/matcher_sizes.py
"""

from __future__ import annotations

import gc
import hashlib
import json
import pickle
import sys
import tracemalloc
from collections.abc import Callable
from pathlib import Path

import _results
import ahocorasick
import corpora
import flashtext
import lexindex

WORDS = Path("/usr/share/dict/words")
JIEBA = f"jieba-{corpora.JIEBA_TAG}-dict.txt"


def _jieba() -> list[str]:
    """The pinned download's words, refused unless it hashes to what the manifest recorded."""
    want = json.loads(corpora.MANIFEST.read_text(encoding="utf-8"))["downloads"][JIEBA]
    path = corpora.DOWNLOADS / JIEBA
    if not path.exists():
        sys.exit(f"{path} missing: `uv run --no-sync python bench/corpora.py build jieba-dict`")
    got = hashlib.sha256(path.read_bytes()).hexdigest()
    if got != want["sha256"]:
        sys.exit(f"{path}: sha256 {got}, the manifest pins {want['sha256']}")
    lines = path.read_text(encoding="utf-8").splitlines()
    return sorted({line.split(" ")[0] for line in lines if line})


def _words() -> list[str]:
    with WORDS.open(encoding="utf-8", errors="ignore") as f:
        return sorted({line.strip() for line in f if line.strip()})


def _heap(build: Callable[[], object]) -> int:
    gc.collect()
    tracemalloc.start()
    before = tracemalloc.get_traced_memory()[0]
    kept = build()
    gc.collect()
    after = tracemalloc.get_traced_memory()[0]
    tracemalloc.stop()
    del kept
    return after - before


def _automaton(words: list[str]) -> ahocorasick.Automaton:
    a = ahocorasick.Automaton(ahocorasick.STORE_INTS)
    for i, w in enumerate(words):
        a.add_word(w, i)
    a.make_automaton()
    return a


def _keyword_processor(words: list[str]) -> flashtext.KeywordProcessor:
    kp = flashtext.KeywordProcessor(case_sensitive=True)
    for w in words:
        kp.add_keyword(w)
    return kp


def _cells(lexicon: str, words: list[str]) -> list[dict[str, object]]:
    n = len(words)
    cells: list[dict[str, object]] = []

    def cell(structure: str, size: int, measure: str) -> None:
        cells.append(
            {
                "lexicon": lexicon,
                "words": n,
                "structure": structure,
                "bytes": size,
                "bytes_per_word": round(size / n, 2),
                "measure": measure,
            }
        )

    cell(
        "lexindex DoubleArrayIndex",
        lexindex.DoubleArrayIndex(words).serialized_len(),
        "serialised blob",
    )
    cell("lexindex StringIndex", lexindex.StringIndex(words).serialized_len(), "serialised blob")
    a = _automaton(words)
    cell("pyahocorasick Automaton", a.get_stats()["total_size"], "get_stats total_size")
    cell("pyahocorasick Automaton, pickled", len(pickle.dumps(a)), "pickle")
    del a
    cell("pyahocorasick Automaton", _heap(lambda: _automaton(words)), "Python heap, tracemalloc")
    cell(
        "flashtext KeywordProcessor",
        _heap(lambda: _keyword_processor(words)),
        "Python heap, tracemalloc",
    )
    return cells


def main() -> int:
    cells = _cells("English words, /usr/share/dict/words", _words())
    cells += _cells(f"jieba {corpora.JIEBA_TAG} dict.txt", _jieba())
    print(f"{'lexicon':<38} {'structure':<34} {'bytes':>12} {'B/word':>8}  measure")
    for c in cells:
        print(
            f"{c['lexicon']:<38} {c['structure']:<34} {c['bytes']:>12,} "
            f"{c['bytes_per_word']:>8.2f}  {c['measure']}"
        )
    out = _results.write(
        "matcher-sizes",
        cells,
        competitors=_results.versions("pyahocorasick", "flashtext", "lexindex"),
    )
    print(f"results → {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
