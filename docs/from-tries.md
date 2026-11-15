# Coming from marisa-trie, datrie or DAWG

These three Python packages and lexindex answer the same questions about a fixed set of strings:
is this key in the set, which keys start with this prefix, which keys are prefixes of this query.
This page maps their calls to lexindex's, shows how to keep the values they stored, and says where
each one installs. Sizes and the one lookup timing below come from committed artifacts; the rows
still to be timed are marked.

## What changes

- **The index is built once, from the whole key list, and never edited in place.** datrie inserts
  key by key; marisa-trie and DAWG build from a list, as lexindex does. To add keys after a build,
  rebuild, or put an [`Overlay`](usage.md) over a `StringIndex`.
- **An id is the key's rank.** `DictIndex` and `StringIndex` number the sorted keys `0..n`, so the
  same keys give the same ids in every process and on every machine, and a range of keys is a range
  of ids. marisa-trie's ids are the trie's own order: over `a`, `ab`, `b`, `c` it gives
  `a` 0, `ab` 3, `b` 1, `c` 2, where lexindex gives 0, 1, 2, 3.
- **Values live beside the index, not inside it.** `BytesTrie`, `RecordTrie`, `IntDAWG`,
  `BytesDAWG`, `RecordDAWG` and datrie's values become an array indexed by the id:
  [the payload recipe](#the-payload-recipe) below.
- **Keys are bytes.** No case folding or normalisation happens inside; apply the same `casefold()`
  or NFC to the keys and to every query.

## Which index replaces which

| you use | use | why |
|---|---|---|
| `marisa_trie.Trie` | `DictIndex` | ordered, every id back to its key, smaller than marisa-trie on these words ([sizes](#sizes)) |
| `marisa_trie.BytesTrie`, `RecordTrie` | `DictIndex` and an array | [the payload recipe](#the-payload-recipe) |
| `datrie.Trie` | `DictIndex`, or `StringIndex` for fuzzy queries | both prefix and longest-prefix; datrie's values go to an array |
| `dawg.DAWG`, `CompletionDAWG` | `DictIndex` | `CompletionDAWG.keys(prefix)` is `prefix` |
| `dawg.IntDAWG`, `IntCompletionDAWG` | `DictIndex` and an integer array | the recipe, with integers |
| `dawg.BytesDAWG`, `RecordDAWG` | `DictIndex` and an array | the recipe |
| any of them, where only `key -> id` is asked | `HashedDictIndex` over the `DictIndex` | the same ids from a hash: 87 ns against 292 for `DictIndex` on these words ([sizes](#sizes)) |

## Calls

`idx` is a `DictIndex`; `StringIndex` has every call below as well. "Not offered" means lexindex
has no such call.

| operation | marisa-trie | datrie | DAWG | lexindex |
|---|---|---|---|---|
| build | `Trie(keys)` | `Trie(alphabet)`, then `t[key] = value` | `DAWG(keys)` | `DictIndex(keys)` |
| membership | `key in t` | `key in t` | `key in d` | `key in idx` |
| key to id | `t[key]`, `t.key_id(key)`: `KeyError` if absent | not offered (values only) | `IntDAWG`: `d[key]` | `idx.id(key)`: `None` if absent; `idx[key]`: `KeyError`; `idx.get(key, default)` |
| id to key | `t.restore_key(id)` | not offered | not offered | `idx.key(id)`: `None` past `n` |
| many keys at once | not offered | not offered | not offered | `idx.ids_of(keys)`, and into a NumPy or Arrow buffer: [usage](usage.md) |
| keys with a prefix | `t.keys(prefix)`, `t.items(prefix)` | `t.keys(prefix)`, `t.items(prefix)` | `CompletionDAWG.keys(prefix)` | `idx.prefix(prefix)`: `[(key, id)]`, in key order |
| how many keys have a prefix | `len(t.keys(prefix))` | `len(t.keys(prefix))` | `len(CompletionDAWG.keys(prefix))` | `idx.prefix_count(prefix)`, no enumeration; `idx.prefix_id_range(prefix)` |
| any key with a prefix | `t.has_keys_with_prefix(p)` | `t.has_keys_with_prefix(p)` | `CompletionDAWG.has_keys_with_prefix(p)` | `idx.prefix_count(p) > 0` |
| keys that are prefixes of a query | `t.prefixes(query)` | `t.prefixes(query)` | `d.prefixes(query)` | `idx.common_prefix(query)`: `[(key, id)]`, shortest first |
| the longest of those | the last of `t.prefixes(query)` | `t.longest_prefix(query)` | the last of `d.prefixes(query)` | `idx.longest_prefix(query)`: `(key, id)` or `None` |
| keys between two keys | not offered | not offered | not offered | `idx.range(lo, hi)`, `idx.range_count(lo, hi)`, `idx.lower_bound(key)` |
| next key at or after a query | not offered | not offered | not offered | `idx.successor(query)`, `idx.predecessor(query)` |
| every key in order | `t.keys()` | `t.keys()` | `CompletionDAWG.keys()` | `for key, id in idx` |
| near matches | not offered | not offered | `d.similar_keys(key, replaces)`: a table of character substitutions | `StringIndex.fuzzy(query, distance)`: Levenshtein distance; not offered on `DictIndex` |
| insert after the build | not offered | `t[key] = value` | not offered | not offered on `DictIndex`; `Overlay(StringIndex(...)).add(key)` |
| save, load | `t.save(path)`, `Trie().load(path)` | `t.save(path)`, `Trie.load(path)` | `d.save(path)`, `DAWG().load(path)` | `idx.save(path)`, `DictIndex.load(path)` |
| map a file without reading it | `Trie().mmap(path)` | not offered | not offered | `DictIndex.load_mmap(path)` |
| bytes in memory | `t.tobytes()`, `Trie().frombytes(b)` | not offered | `d.tobytes()`, `DAWG().frombytes(b)` | `idx.to_bytes()`, `DictIndex.from_bytes(b)` |
| weights, top-k completion | not offered | not offered | not offered | not offered |

A file that may come from someone else goes through `load`, which checks every section and
answers a crafted file with wrong ids, never out-of-range ones; `load_mmap` borrows the file and
needs it to stay unchanged while the index lives ([`SECURITY.md`](https://github.com/ilgrad/lexindex/blob/main/SECURITY.md)).

## The payload recipe

Store what the old trie held per key in an array whose row is the key's id. The ids are ranks, so
iterating the index gives the keys in id order, and both files map from disk in any process.

```python
import tempfile
from pathlib import Path

import numpy as np
from lexindex import DictIndex

prices = {"cherry": 6.00, "apple": 1.25, "banana": 0.55, "apricot": 3.10}

idx = DictIndex(prices)  # sorted and deduplicated; a key's id is its rank
values = np.array([prices[key] for key, _ in idx], dtype=np.float64)  # row i is id i

with tempfile.TemporaryDirectory() as d:
    idx.save(Path(d, "fruit.bdx"))
    np.save(Path(d, "fruit-prices.npy"), values)

    # Any later process: both files mapped, nothing rebuilt.
    idx = DictIndex.load_mmap(Path(d, "fruit.bdx"))
    values = np.load(Path(d, "fruit-prices.npy"), mmap_mode="r")
    assert values[idx["banana"]] == 0.55

    ids = np.frombuffer(idx.ids_of_bytes(["cherry", "kiwi"]), dtype=idx.ID_DTYPE)
    found = ids != idx.MISSING_ID  # [True, False]
    assert values[ids[found]].tolist() == [6.00]
    del idx, values, ids, found  # the mappings end before the directory goes
```

A `RecordTrie("<HH", ...)` becomes a NumPy structured array, `np.zeros(len(idx),
dtype=[("a", "<u2"), ("b", "<u2")])`, filled the same way. `BytesTrie` allows a key more than one
value; that is two arrays, offsets and values, the values of id `i` at `offsets[i]:offsets[i + 1]`:

```python
import numpy as np
from lexindex import DictIndex

pairs = [("apple", b"red"), ("banana", b"yellow"), ("apple", b"green")]

idx = DictIndex(key for key, _ in pairs)
by_id = sorted(range(len(pairs)), key=lambda p: idx[pairs[p][0]])  # stable: insertion order kept
offsets = np.zeros(len(idx) + 1, dtype=np.int64)
np.add.at(offsets, [idx[key] + 1 for key, _ in pairs], 1)
offsets = np.cumsum(offsets)
values = [pairs[p][1] for p in by_id]

i = idx["apple"]
assert values[offsets[i] : offsets[i + 1]] == [b"red", b"green"]
```

## Sizes

On the 479 823 words of `/usr/share/dict/words`, `bench/compare.py`, one exact lookup through
Python over 100 000 shuffled probes, half of them near-misses
([`compare-2026-11-05-arz-ea82db8.json`](https://github.com/ilgrad/lexindex/blob/main/bench/results/compare-2026-11-05-arz-ea82db8.json),
marisa-trie 1.4.1, dawg2 0.13.3, datrie 0.8.3):

| structure | bytes a key | ns a lookup | build ms |
|---|---:|---:|---:|
| lexindex `DictIndex`, block 512 | 2.51 | 318 | 66 |
| lexindex `DictIndex`, block 256 (default) | 2.62 | 292 | 66 |
| marisa-trie, 4 tries, tiny cache (its smallest here) | 2.96 | 455 | 233 |
| marisa-trie, default | 2.98 | 439 | 235 |
| marisa-trie, huge cache | 3.07 | 413 | 236 |
| lexindex `StringIndex` | 5.95 | 182 | 241 |
| lexindex `HashedDictIndex`, 8-bit fingerprint | 6.24 | 87 | 103 |
| DAWG (`dawg2`) | 23.96 | 219 | 866 |
| datrie | 30.91 | 525 | 9 774 |

Each time is the minimum of its repeats in that run; every row pays the same Python call. Over
thirteen more corpora at a million keys, `DictIndex` is set against MARISA at its smallest in
[the benchmarks](benchmarks.md#marisa-at-its-smallest), with the one corpus where the plain build
is larger. On jieba's Chinese lexicon, datrie 0.8.3 died building it: libdatrie maps its alphabet
onto 255 trie characters and the lexicon has 12 045
([`cjk-sizes-2026-09-23-arz-d6a4b27.json`](https://github.com/ilgrad/lexindex/blob/main/bench/results/cjk-sizes-2026-09-23-arz-d6a4b27.json)).

Still to be timed, in the 5.1 measurement window: `prefix` against marisa-trie's `keys(prefix)` from
Python, and the time to open a file (`load_mmap` against marisa-trie's `mmap`, `load` against the
others' `load`).

## Installing

What PyPI held on 2026-11-15, the latest release of each
([`pypi-wheels-2026-11-15.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/pypi-wheels-2026-11-15.txt)):

| package | release | wheels for | otherwise |
|---|---|---|---|
| lexindex | 5.0.0, 2026-11-06 | one `cp311-abi3` wheel for every CPython from 3.11 on; free-threaded 3.14t and 3.15t; Linux (glibc and musl) x86_64 and aarch64, macOS arm64 (and x86_64 for the `abi3` wheel), Windows x64 | the sdist, with a Rust toolchain |
| marisa-trie | 1.4.1, 2026-04-08 | CPython 3.9–3.14 and 3.13t, 3.14t, one wheel each; Linux, macOS, Windows x64, x86 and arm64 | the sdist, with a C++ compiler |
| dawg2 | 0.13.4.1, 2026-11-12 | CPython 3.10–3.15, one wheel each; Linux x86_64 and i686 (no aarch64), macOS, Windows x64 and x86 | the sdist, with a C++ compiler |
| DAWG | 0.8.0, 2020-02-19 | CPython 3.5–3.8 on macOS x86_64 only | the sdist, with a C++ compiler |
| datrie | 0.8.3, 2025-08-28 | none | the sdist, with a C compiler |

lexindex's `abi3` wheel is one file for every CPython from 3.11, so a new CPython release installs
it on its first day. There is no lexindex wheel for 32-bit Windows, Windows on arm64 or 32-bit Linux;
on those the sdist builds with a Rust toolchain.
