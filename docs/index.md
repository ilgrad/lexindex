# lexindex

**Compact, immutable string↔id indexes for huge catalogs** — a Rust core built on
[`fst`](https://crates.io/crates/fst) (finite-state transducer) and an in-crate minimal perfect hash,
with typed Python bindings and no Python runtime dependencies.

Build once over a set of strings (entity names, cluster labels, vocabulary terms, document keys),
then query many times: exact `string ↔ id` both ways, plus **prefix**, **range**, **fuzzy**
(Levenshtein) and **subsequence** iteration — all automaton-driven over the FST (exact, prefix and
range seek directly; a broad fuzzy or subsequence pattern may still traverse most of the automaton).
The blobs are tiny — on real dictionary words, **`CompactHashIndex` reaches 1.24 bytes/key, 2.4× below
`marisa-trie`**, and `StringIndex` 5.95 — and all but `ClosedHashIndex` can be **memory-mapped and
borrowed** rather than read, `DictIndex` materialising only its per-block samples and a few
tables, so a multi-gigabyte index is ready instantly and its pages are shared across processes.

[![lexindex against the smallest trie anyone else built, on thirteen corpora at a million keys: smaller on all thirteen](assets/frontier-1m.svg)](benchmarks.md#the-research-frontier-measured)

<sub>Thirteen corpora at a million keys against MARISA, XCDAT, CoCo-trie, PDT and the C² benchmark's
structures at the configurations the campaign times, and MARISA at its smallest — 1 to 32 tries
under the tiny cache, untimed. The protocol,
the ten-million-key table and every other structure are in
[the benchmarks](benchmarks.md#the-research-frontier-measured). The figure is the size axis:
lexindex's smallest index wins it on <!-- count: marisa-floor bench/results/marisa-floor-1m-2026-11-05-arz-4cb6401.json by=file -->all thirteen<!-- /count --> by file,
by <!-- count: marisa-floor bench/results/marisa-floor-1m-2026-11-05-arz-4cb6401.json by=file show=margin -->3.5 % on `paths`<!-- /count -->, where the opt-in `labels=True` build takes it,
and on <!-- count: marisa-floor bench/results/marisa-floor-1m-2026-11-05-arz-4cb6401.json by=mapped -->all thirteen<!-- /count --> once both are mapped, by <!-- count: marisa-floor bench/results/marisa-floor-1m-2026-11-05-arz-4cb6401.json by=mapped show=margin -->2.9 % on `paths`<!-- /count -->; a mapped
`DictIndex` also holds the 0.02–0.29 bytes a key of tables it derives at load,
[counted beside MARISA's](benchmarks.md#marisa-at-its-smallest). On an exact lookup XCDAT is still ahead on <!-- count: scoreboard bench/results/frontier-1m-2026-11-05-arz-ea82db8.json column=exact verdict=lost -->six<!-- /count --> of the thirteen at a million keys: lexindex's fastest exact search there — `DictIndex` at `DictProfile::Fast` after `route_microblocks()`, which holds a byte a key more in memory, `StringIndex`, or `DoubleArrayIndex` where its trie is small — beats XCDAT 15 on <!-- count: scoreboard bench/results/frontier-1m-2026-11-05-arz-ea82db8.json column=exact verdict=won show=names -->`dna`, `numeric` and `urls`<!-- /count -->, is level on <!-- count: scoreboard bench/results/frontier-1m-2026-11-05-arz-ea82db8.json column=exact verdict=level show=names -->`words`, `paths`, `titles-ru` and `uuid`<!-- /count -->, within 3 %, and trails it by <!-- count: scoreboard bench/results/frontier-1m-2026-11-05-arz-ea82db8.json column=exact verdict=lost show=range -->1.20× to 1.41×<!-- /count --> on the other <!-- count: scoreboard bench/results/frontier-1m-2026-11-05-arz-ea82db8.json column=exact verdict=lost -->six<!-- /count -->.
At ten million keys it is ahead on <!-- count: scoreboard bench/results/frontier-10m-2026-11-05-arz-7b65814.json column=exact verdict=won -->five<!-- /count -->, <!-- count: scoreboard bench/results/frontier-10m-2026-11-05-arz-7b65814.json column=exact verdict=won show=range -->0.32× to 0.93×<!-- /count -->, and <!-- count: scoreboard bench/results/frontier-10m-2026-11-05-arz-7b65814.json column=exact verdict=lost show=range -->1.35×<!-- /count --> behind on <!-- count: scoreboard bench/results/frontier-10m-2026-11-05-arz-7b65814.json column=exact verdict=lost show=names -->`opaque`<!-- /count -->. **`HashedDictIndex` (4.1) wins the latency axis outright:** the same
dictionary with its `id` answered by a perfect hash is 4.0× to 8.6× faster than XCDAT 15 in a free
loop, 1.7× to 3.7× when each lookup waits on the last, and 1.4× to 3.2× smaller, on all thirteen
corpora at a million keys and all six at ten million — and 2.9× to 7.0× faster (1.6× to 3.6×
chained) and 1.2× to 2.8× smaller with an 8-bit fingerprint that turns away all but one stranger in
256; an exact answer for a stranger is the dictionary's search above. Every column is in
[the benchmarks](benchmarks.md#hasheddictindex-against-xcdat), and none is quoted here without the
others.</sub>

```bash
pip install lexindex
```

```python
import lexindex

idx = lexindex.StringIndex(["apple", "apricot", "banana"])
idx.id("banana")          # 2   — string → id (sorted rank)
idx.key(0)                # "apple"  — id → string
idx.prefix("ap")          # [("apple", 0), ("apricot", 1)]
idx.fuzzy("aple", 1)      # [("apple", 0)]  — typo-tolerant

idx.save("catalog.bix")
idx = lexindex.StringIndex.load_mmap("catalog.bix")   # zero-copy: no read into RAM
```

## Seven indexes

- **`StringIndex`** — an **ordered** index backed by a finite-state transducer. Exact `string ↔ id`
  plus prefix / range / fuzzy / subsequence iteration. The only one that answers typo-tolerant
  queries. Use it for autocomplete, fuzzy search and ordered browse. For an exact `string ↔ id`
  and nothing else, `HashedDictIndex` is faster and `DictIndex` smaller; for matching a lexicon
  against text, `DoubleArrayIndex` is faster.
- **`DictIndex`** — an **ordered** dictionary with the key stored for every id: exact `string ↔ rank`
  both ways, `lower_bound`, `prefix`, `range`, in-order iteration, no automata so no fuzzy. The
  sorted keys are front-coded in blocks, the suffixes coded per shard under a symbol table or a
  packed alphabet, over a phrase dictionary mined from the whole blob:
  2.62 bytes/key, 56 % below `StringIndex`. Use it where the queries are exact and every id has
  to map back to its key.
- **`HashedDictIndex`** — a `DictIndex` with a hash sidecar: the dictionary's ranks and ordered
  queries, with `id` answered by a minimal perfect hash and a table of ranks instead of a search.
  2.62 bytes/key on top of the dictionary, one more per eight fingerprint bits for `id` to reject a
  non-member at `2^-bits`; at zero bits `id` is the dictionary's exact search and `id_unchecked`
  the closed-vocabulary path — 4.0–8.6× faster than XCDAT, the fastest trie measured, in a free
  loop and 1.7–3.7× when each lookup waits on the last, at 1.4–3.2× less space. Use it where a
  `DictIndex` is wanted and `id` is the hot path.
- **`CompactHashIndex`** — the **smallest** `string → dense id` map that can reject a non-member (a
  minimal perfect hash plus a fingerprint per key, no keys stored). 1.24 bytes/key, at the cost of
  probabilistic membership and no reverse lookup.
  Use it when a fixed vocabulary's footprint is paramount.
- **`ClosedHashIndex`** — the perfect hash **and nothing else**: `id(key) -> u32`, no `Option`, for
  a vocabulary known to be closed. A member's id, and for anything else some id in `[0, n)`.
  0.24 bytes/key, a fifth of `CompactHashIndex`. Use it as a token → id map where every query is a
  member by construction.
- **`PerfectHashIndex`** — a **minimal-perfect-hash** dictionary with verified membership and reverse
  lookup; exact `string → dense id`, and `id_unchecked` is the fastest lookup here for a vocabulary
  known to be closed. Use it as a fixed-vocabulary token↔id map on a hot path when you need exact
  membership and `id → key`. Built with `fingerprints=True`, one more byte per key lets a lookup of an
  absent key stop after one cache miss instead of two.
- **`DoubleArrayIndex`** — a **character-wise double-array trie** for matching a lexicon against
  running text: the keys a text starts with, the longest of them, and every key occurring anywhere
  in it, one load a character: the fastest walk measured over Chinese text, at 15.62 bytes a word on
  jieba's lexicon, below every double array measured there. The ids are `StringIndex`'s ranks, and
  there is no reverse lookup. Use it for dictionary segmentation, gazetteer tagging and a
  tokenizer's longest match.

All seven assign dense ids in `[0, n)` and serialise to a flat, relocatable blob
(`save` / `load`, and `load_mmap` where there is more than the perfect hash to map). None is mutable after building — they are immutable summaries, like
the clustering features in the companion [`betula-cluster`](https://github.com/ilgrad/betula-cluster)
crate.

## What's here

- **[Usage guide](usage.md)** — every interface with runnable Python, Rust and C snippets.
- **[Design](design.md)** — how the FST rank-walk, the fingerprint and minimal-perfect-hash
  dictionaries, and zero-copy memory-mapping work, and the serialised blob layout.
- **[API reference](api.md)** — the typed public surface.
- **[Upgrading to 4.0](migration-4.md)** — which 3.x blobs still load, which have to be
  rebuilt, how to get the keys back out of one, and whose ids survive the rebuild.
- **[Changelog](changelog.md)**.
- **[Sponsor](https://github.com/sponsors/ilgrad)** — if lexindex saves memory or latency in a system
  you run; corporate sponsorship funds compatibility, benchmarking, security hardening and
  large-scale performance work.
