# Usage guide

Runnable snippets for every interface, in Python and Rust.

## `plan` — which index, before you build one

Seven indexes with their own size curves is a choice nobody should have to make from a README table: the
sizes are corpus-specific, and the spread between them on one corpus is larger than the spread of
any one of them across corpora. `plan` sorts the keys once, measures what the formats are actually
paid in, and prices every index that answers the questions you say you need answered.

```python
import lexindex

keys = ["apple", "apricot", "banana", "blackberry", "blueberry", "cherry"]

p = lexindex.plan(keys, prefix=True)   # prefix and range queries; nothing else required
print(p["best"]["kind"])               # the cheapest index that answers them
print(p["text"])                       # the whole ladder, and why the winner won

# An index that cannot answer what was asked is left out of the ranking rather than ranked last.
assert {e["kind"] for e in p["estimates"]} == {"DictIndex", "HashedDictIndex", "StringIndex"}
```

Which index wins is a property of your keys and not of this library — six fruit names are not a
corpus, and neither is a range of numbers, which an fst folds into almost nothing. Run it on the
keys you actually have. The keywords are `reverse` (`key(id)` as well as `id(key)`), `ordered`,
`prefix`, `common_prefix`, `fuzzy` and `closed_vocabulary`. `HashedDictIndex` is priced at zero fingerprint bits: exact at its dictionary's search,
and under a closed vocabulary at `id_unchecked`. `DoubleArrayIndex` leaves the ranking on a corpus
past what its 23-bit slots hold. **The default is an open vocabulary**, in Python, in Rust's
`Needs::default()` and on the command line alike: a key the index never held has to be answered as
one, so a bare `plan(keys)` prices the five exact indexes. `closed_vocabulary=True` puts the two
probabilistic indexes back, which is where their size comes from, and is the promise that every key
you will ask about is in `keys`: one of them answers a stranger with some member's id.

Past 100 000 keys the three numbers no statistic gives — what the codec squeezes a suffix into, the
bytes an fst spends a key, the bits the perfect hash spends per key — come from two draws of
that size, and each estimate says so in `measured`. Scored on 2026-11-02 against the built blob on 23 corpora of
half a million to ten million keys, at the blocks then priced, 32, 256 and 1024, `DictIndex` lands within
**1.6 % median, 5.3 % at the 90th percentile and 8.3 % at worst**; `StringIndex` within
**1.1 / 6.7 / 11.7** over 19 corpora, because an fst merges equal right-languages and how much it
merges is a property of the *density* of the whole key set rather than of any statistic of it. A
dense id space is where that still breaks: ten million decimal ids merge to 356 bytes whole, which
no draw of a hundred thousand of them can see, and the estimate reads about a hundredfold high —
the ranking survives, the byte count does not, and `thin` says so. Below the sample size nothing is modelled: the candidates are built
and reported at what they weigh.

That error is not random in `n`. Holding a corpus's content fixed and moving only its size — stride
samples of one file, so the difference is scale and nothing else — the estimate reads about 3 %
low at a million keys and about 2 % high at ten million on urls and article titles. On a **deep
directory tree** it climbs further: a path list reads level at a million and 8.2 % high at seven.
Most of that is the suffix rate. The plan reads it under a vocabulary mined from a draw of 100 000
keys, which stops near 300 KB; seven million paths buy 600 KB and code their suffixes 8 % tighter
(0.357 against 0.388). Plan a large path index expecting the blob to come in under the number; a
sample of the real keys cannot narrow it, since a sample buys the smaller vocabulary too.

**What a sample cannot see by itself is how good the vocabulary gets.** A shard's symbol table and
the blob-wide phrase dictionary are trained on the keys the blob holds, and the miner buys a phrase
against what it saves over the whole blob — so a hundred thousand keys afford a tenth of the
dictionary a million do, and a sample built as an index of its own reads the suffix ratio 0.71 where
the million-key blob spends 0.53 on article titles. The sample is therefore built **with the
corpus's economics**: its phrases mined at the corpus's key count, over every suffix it holds, once
for the plan and not once a block. That takes a million urls from 14 % high to 0.9 % low and three
million article titles from 24 % to 1.4 %.

There are two draws because the blob is paid in two currencies. What a suffix compresses to is a
property of the whole key set, so it is read off a **uniform** draw: a key is kept while its hash is
under a cutoff, and the cutoff falls as the draw fills — the same sample on every run over the same
keys, needing neither the corpus's size in advance nor the corpus in memory, which is what lets
`plan_file` answer as `plan` does. It is also the more accurate draw for an fst: a stride over sorted
keys takes one key from every prefix group whatever the group's size, and a `StringIndex` estimate
read off such a sample runs 5 % low on a corpus of shared prefixes where this one lands within
0.4 %. But what a stored `(lcp, len)` pair and a block's arrays cost is a property of the
*neighbours* a key is coded against, which a uniform draw destroys — it read a million decimal ids
0.51 bytes a header where that blob spends 0.34, a third of it. So those come off a second draw, of
**runs of 4 096 consecutive keys** each started by the hash of its first, coded under the same
dictionary.

Two flags say when not to trust the ranking. `close` means the two cheapest are within 1.3× of each
other, which is inside what an estimate can separate; `thin` means the mean suffix is under two
bytes, where a compression ratio read from a sample carries least well — ten million decimal numbers
are the worst cell in the score, at 4.1 % high. Either one means build both and measure.

`plan_file(path, needs, objective)` prices a keys file the same way **without ever holding it**.
The file is sorted externally — runs in memory, spilled beside it, merged back — and the merge is
where the key count, the mean length and both shared-prefix distances are counted, exactly rather
than sampled; only the three unmeasurable constants still come from a sample, and that sample is
the hash draw above, which does not depend on the corpus being in hand. So it is not an
approximation of `plan`: on a 925 MB, 7 343 721-line path list the two print the **same ladder to
the byte**, at a peak of 277 MiB resident against 1 387 MiB
([`plan-file-rss-2026-11-15-arz-7e28003.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/plan-file-rss-2026-11-15-arz-7e28003.txt)). The runs go in a
directory beside the file and are removed however the call ends, so that directory must be
writable.

## `StringIndex` — ordered, FST-backed

<!-- fence setup: open("sorted-keys.txt", "w").write("apple\nbanana\n"); unsorted = ["banana", "apple"] -->
```python
import lexindex

# Duplicates are removed and keys sorted; the id of a key is its rank in sorted order.
idx = lexindex.StringIndex(["banana", "apple", "apricot", "cherry", "apple"])

# Keys already in ascending byte order build without ever being materialised: the constructor
# has to hold the whole corpus to sort it, these consume the iterable lazily. Measured at 10 M
# keys, the streamed build peaks at 11.6 MB against the list build's 1053.4 -- 91x.
keys = (line.rstrip("\n") for line in open("sorted-keys.txt"))   # any lazy iterable
n = lexindex.StringIndex.build_sorted_to_file(keys, "keys.bix")  # -> number of keys written
n = lexindex.StringIndex.build_to_file(unsorted, "keys.bix")     # any order: sorted in runs on disk
idx2 = lexindex.StringIndex.from_sorted(["apple", "apricot", "banana"])  # or straight to memory

len(idx)                 # 4  (duplicate "apple" deduped)
idx.id("apple")          # 0
idx.id("missing")        # None
"cherry" in idx          # True
idx.key(2)               # "banana"  (id → string)

# the dict spelling of the same lookup, on all four classes: KeyError on a miss, or a default
idx["apple"]             # 0
idx.get("missing", -1)   # -1

# ordered iteration — automaton-driven: prefix/range seek directly; a broad fuzzy or
# subsequence pattern may still walk most of the FST
idx.prefix("ap")         # [("apple", 0), ("apricot", 1)]
idx.common_prefix("applesauce")  # [("apple", 0)]  — the keys that are prefixes OF the query
idx.longest_prefix("applesauce") # ("apple", 0)    — what a longest-match tokeniser takes
idx.occurrences("cherry-apple")  # [(0, 6, 3), (7, 12, 0)]  — every key in a text, as (start, end,
                                 # id) in characters: common_prefix at every position, in one call
idx.matches("cherry-apple")      # [(0, 6, 3), (7, 12, 0)]  — leftmost-longest, no overlaps;
idx.matches("cherry-apple", word_boundary=True)  # whole words only: see DoubleArrayIndex below
idx.range("apricot", "cherry")   # [("apricot", 1), ("banana", 2)]  — [lo, hi)
idx.successor("ba")      # ("banana", 2)   — smallest key ≥ query
idx.predecessor("ba")    # ("apricot", 1)  — largest key ≤ query
idx.fuzzy("aple", 1)     # [("apple", 0)]  — Levenshtein edit distance ≤ 1
idx.subsequence("ae")    # [("apple", 0)]  — "a…e" in order, not necessarily contiguous
# "character" above means a Unicode scalar value: no normalisation, case folding or grapheme
# segmentation is applied — normalise before building and querying if you need it

# order statistics — answers about the id space without decoding any key, so the cost does not
# grow with the number of matches
idx.lower_bound("ba")            # 2  — how many keys sort below "ba"; an insertion point in 0..=len
idx.prefix_id_range("ap")        # (0, 2)  — a prefix is a contiguous *slice* of the id space
idx.prefix_count("ap")           # 2
idx.range_count("apricot", "cherry")  # 2  — what range() would return, uncounted

# lazy iteration in sorted (= id) order — streams the transducer a chunk at a time, so it never
# builds a giant list and never decodes a key twice
list(idx)                # [("apple", 0), ("apricot", 1), ("banana", 2), ("cherry", 3)]
dict(idx)                # {"apple": 0, "apricot": 1, "banana": 2, "cherry": 3}
list(idx.iter_after("apricot"))  # [("banana", 2), ("cherry", 3)] -- resumed after a cursor, which
                                 # need not be a key

# every query takes a limit: stop after that many matches, walking no further
idx.prefix("ap", limit=1)        # [("apple", 0)]
idx.fuzzy("aple", 1, limit=1)    # [("apple", 0)]

# batched lookups — one Rust↔Python crossing instead of one per key (named ids_of / keys_of so the
# class is never mistaken for a mapping)
idx.ids_of(["banana", "x"])   # [2, None]
idx.keys_of([0, 2])           # ["apple", "banana"]
```

### What `limit` buys — and what it cannot

`limit` is not a faster walk; it is **not doing work whose result would be thrown away**. Without it,
`prefix("s")` on the 479 823-word system dictionary walks the whole `s` subtree of the FST and
materialises every match — 45 064 `(str, int)` tuples — even if the caller wanted ten. With it, the
walk stops at the tenth match. The saving is therefore proportional to how much of the result you
*discard*, and it varies enormously by query (same dictionary, min of 9 runs,
[`limit-2026-11-05-arz-ea82db8.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/limit-2026-11-05-arz-ea82db8.txt)):

| query | matches | full | `limit` | speedup |
|---|---:|---:|---:|---:|
| `prefix("s", limit=10)` | 45 064 | 10.38 ms | 0.003 ms | ~3 000× |
| `prefix("a", limit=10)` | 25 192 | 4.31 ms | 0.003 ms | ~1 500× |
| `prefix("un", limit=10)` | 20 358 | 3.59 ms | 0.004 ms | ~900× |
| `subsequence("abc", limit=10)` | 1 910 | 36.99 ms | 0.47 ms | ~80× |
| `fuzzy("hello", 2, limit=5)` | 242 | 1.27 ms | 0.20 ms | ~6× |

Three regimes hide in that column, and they tell you when to reach for `limit`:

- **Prefix / range: the walk is cheap, the discarded results were the cost.** Speedup tracks
  `matches ÷ limit` almost linearly. This is the autocomplete case, and it is why the numbers are
  in the thousands.
- **Subsequence: the walk itself is expensive.** The `.*a.*b.*c.*` automaton visits many FST nodes
  per match produced, so stopping early saves *traversal*, not just tuples — 80× despite discarding
  far fewer results than `prefix("un")`.
- **Fuzzy: a fixed cost dominates that `limit` cannot skip.** The Levenshtein automaton is built
  eagerly before the walk starts (deliberately, so a too-large distance raises up front rather than
  on first use). `limit` only trims the walk after that, hence single-digit gains.

There is also a floor under every query: one call costs ~2 µs of FFI plus stream construction, so
per-match cost at `limit=1` reads ~2 000 ns against a steady ~200 ns from `limit≈100` up. Asking
for one match costs about the same as asking for ten — batch your UI accordingly.

If you will consume **all** matches, `limit` (or omitting it) changes nothing: the eager form *is*
the lazy walk collected, measured within noise of each other. In Rust, prefer the `*_iter` forms
(`prefix_iter` / `range_iter` / `fuzzy_iter` / `subsequence_iter`) and `.take(n)` — same machinery,
no intermediate `Vec` at all.

### Persistence and zero-copy loading

<!-- fence setup: idx.save("theirs.bix") -->
```python
idx.save("catalog.bix")                            # write a flat, relocatable blob
idx = lexindex.StringIndex.load("catalog.bix")     # read it back into RAM
idx = lexindex.StringIndex.load_mmap("catalog.bix") # …or memory-map it: no read, borrowed zero-copy
idx = lexindex.StringIndex.load_mmap_verified("catalog.bix")  # …mapped, with the payload checksum
idx = lexindex.StringIndex.load_untrusted("theirs.bix")       # a file someone else wrote, see below

data = idx.to_bytes()                              # or go through bytes directly
idx = lexindex.StringIndex.from_bytes(data)

import pickle                                      # every class pickles, including Overlay
idx = pickle.loads(pickle.dumps(idx))              # …so one can be sent to a spawned worker
```

**Pickling copies the blob.** An index goes onto the wire as its `to_bytes()` and comes back through
`from_bytes`, which is what makes it work across a `multiprocessing` `spawn` — a path would not
survive a worker that cannot see the same filesystem, and a memory-mapped index would not survive
the file changing. So a mapped index pickles by value like any other, and a large one costs its
serialised size in the pickle: when both ends can see the same file, `save` plus `load_mmap` shares
the pages instead of copying them.

`load_mmap` maps the file and borrows the index from the mapped pages, so load time is independent of
the index size and the pages are shared across processes. The mapped file must stay immutable while an
index borrows it.

**A mapped index is on huge pages only where the filesystem gives it 2 MiB folios.** `load` copies a
table of 2 MiB or more into memory that asks for transparent huge pages. A `load_mmap` table stays in
the page cache, and Linux maps a 2 MiB range of it with one page-table entry only when that range of
the file is cached as one 2 MiB folio and the mapping starts on a 2 MiB boundary. On btrfs it does
not: a 63.6 MB `DoubleArrayIndex` over a million domains had 63.5 MB on huge pages through `load` and
none through `load_mmap`. The price is page walks, and only a table past the TLB's reach pays it: at
10 M keys a `PerfectHashIndex::id` reads its arena 8–11 % faster on huge pages, while a 5.5 MB double
array walked over running text pays under a nanosecond. Where lookups matter more than load time or
shared pages, use `load`, or keep the file on a tmpfs that gives it huge pages.

What `load_mmap` got, in a fresh process after every key was looked up, on Linux 7.3.3
(`7.3.3-200.fc44`) with transparent huge pages set to `enabled=madvise` and `shmem_enabled=never`.
The file is a 15.5 MB `PerfectHashIndex` over a million domains, whose 7 whole 2 MiB ranges,
14 336 kB, are the most that can be mapped this way; the tail past them stays on 4 KiB pages
([`thp-mmap-2026-11-15-arz-bfcc658.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/thp-mmap-2026-11-15-arz-bfcc658.txt)):

| where the file is | as `save` wrote it | after one `MADV_COLLAPSE` |
|---|---:|---:|
| tmpfs mounted `huge=always` | 14 336 kB | 14 336 kB |
| tmpfs mounted `huge=within_size` | 12 288 kB | 14 336 kB |
| tmpfs mounted `huge=never` (`/dev/shm` here) | 0 kB | refused (`EINVAL`), 0 kB |
| btrfs | 0 kB | refused (`EINVAL`), 0 kB |

On both `huge=` mounts the kernel placed every mapping on a 2 MiB boundary; on `/dev/shm` it placed
none there, in four runs. `MADV_HUGEPAGE` on a mapping before its first touch changed nothing on any
of the four. ext4, xfs and every other filesystem are untested.

So the recipe is a tmpfs mounted with `huge=within_size` (or `huge=always`, which needed no
collapse), the blob saved onto it, and one `MADV_COLLAPSE` over the file after each write. The
collapse went through a mapping of its own, as below, and a process that mapped the file afterwards
got the 2 MiB pages:

```bash
sudo mount -t tmpfs -o huge=within_size tmpfs /srv/lexindex
```

<!-- not run: it writes to the tmpfs mount above, which needs root -->
```python
import mmap

path = "/srv/lexindex/catalog.bix"
lexindex.PerfectHashIndex(keys).save(path)
with open(path, "rb") as f, mmap.mmap(f.fileno(), 0, prot=mmap.PROT_READ) as m:
    m.madvise(25)  # MADV_COLLAPSE (Linux 6.1+); Python's mmap module does not name it
idx = lexindex.PerfectHashIndex.load_mmap(path)
```

The collapse is best effort. One run of this snippet in ten raised `OSError` (`ENOMEM`) at the
`madvise`, with about 1 GB of memory free, and the next run went through.

To check a running process, read its mapping of the file in `/proc/<pid>/smaps`: `ShmemPmdMapped`
counts what is mapped 2 MiB at a time from a tmpfs file, `FilePmdMapped` the same from a disk
filesystem's, and `Rss` the whole mapping.

```bash
grep -A 25 catalog.bix /proc/<pid>/smaps | grep -E '^(Rss|FilePmdMapped|ShmemPmdMapped):'
```

The loaders, on two axes — whether the bytes are copied and how far they are checked:

| Loader | Copies | Checks | For |
|---|---|---|---|
| `from_bytes` / `load` | yes | header, payload checksum, rank spot check | your own blob |
| `from_untrusted_bytes` / `load_untrusted` | yes | the above plus the full validation of the transducer (`StringIndex`; the hash indexes and `DictIndex` need none, their loaders are total) | a stranger's blob |
| `load_mmap` | no | header only — the payload checksum is skipped by design, since reading every page is what a mapping avoids; `DictIndex` skips the walk over its per-block arrays for the same reason and bounds every access instead | your own file, unchanged while mapped |
| `load_mmap_verified` | no | header and payload checksum, one pass over the mapping at load | your own file, carried by someone else |
| `load_mmap_untrusted` (`StringIndex`) | no | the full validation, over the mapping | a stranger's file too large to copy — map a copy you own, since the check trusts what it saw once |

A truncated or corrupt blob is refused with `ValueError`, and no load can produce undefined
behaviour. `StringIndex` has one documented exception, and it is the reason `SECURITY.md` states a
threat model rather than a promise: its blob is an `fst` transducer whose node decoder is safe Rust
but not *total*, and the checksum in front of that decoder is public, so bytes crafted to carry a
matching one can **panic** instead of returning. In Python that surfaces as
`pyo3_runtime.PanicException`, which derives from `BaseException` and so slips past
`except ValueError`.

<!-- not run: two alternatives, each over a blob of its own kind -->
```python
idx = lexindex.StringIndex.from_untrusted_bytes(data)          # a blob someone else wrote
ov = lexindex.Overlay.from_untrusted_bytes(data, lexindex.StringIndex)   # …or one wrapping it
```

That loader checks the transducer as a graph — every reachable node once, in time proportional to
nodes and transitions rather than to the keys they spell, so a tiny blob spelling a billion keys is
refused or accepted in microseconds — requires its values to be ranks and its keys to be UTF-8,
and catches the panic at the load boundary, so a crafted blob raises `ValueError` like any other
bad input. It costs 36× `from_bytes` (23.1 ms against 0.6 ms on
479 823 words, [`docnums-2026-11-05-arz-ea82db8.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/docnums-2026-11-05-arz-ea82db8.txt)), which is the trade: pay it once for a stranger's blob, never for your
own. The overlay form exists for the same reason — an overlay's own framing is checksummed and
validated either way, but the base region inside it is handed to a base loader, and over a
`StringIndex` base that is exactly the choice above. The hash indexes need no such call: their
loaders are total, so `Overlay.from_untrusted_bytes` over a hash base does the same work as
`from_bytes`.

One thing neither loader can promise: the contained panic still runs the process-wide hook on its
way out, so a rejection normally prints a panic message to stderr before the `ValueError` arrives.

Before loading a blob, or instead of it, `inspect` says what it is from its header alone:

```python
info = lexindex.inspect("catalog.bix")       # a path or bytes; only the header and footer are read
info["kind"], info["format"], info["keys"]   # 'StringIndex', 'BIX4', 479823
```

The dict carries the kind, the format, the key count, and the sizes a caller would otherwise have
to load the blob to learn: the perfect hash's region (`8 * mph_bytes / keys` is its bits per key),
the key arena or the fingerprint table, the side table, and for an overlay its additions and
retired ids with the base inspected in turn. Nothing is decoded or verified, so an index of
gigabytes inspects in microseconds — an overlay excepted, since counting its retired ids reads
its tombstone words, one byte per eight ids — and a blob that inspects cleanly may still fail to
load. A
blob from before 1.0 is a `ValueError` naming the type to rebuild.

## `PerfectHashIndex` — exact lookup with `id → key`

<!-- fence setup: open("keys.txt", "w").write("alpha\nbeta\n"); stop_words = ["a", "an", "the"]; urls = ["https://example.org/a/very/long/path"] -->
```python
from lexindex import PerfectHashIndex

dict_ = PerfectHashIndex(["GET", "POST", "PUT", "DELETE"])
i = dict_.id("POST")           # dense id in [0, n); membership is verified against the stored key
dict_.key(i)                   # "POST"
dict_.id("PATCH")              # None  — a verified miss, not a hash collision
dict_.id_unchecked("GET")      # fastest lookup; skips verification (closed-vocabulary hot path)

dict_.save("verbs.bmp")
dict_ = PerfectHashIndex.load_mmap("verbs.bmp")   # arena mapped zero-copy; tiny MPH read into RAM

# a corpus that does not fit in memory: hand it a factory — it is called twice — never the iterable
n = PerfectHashIndex.build_to_file(lambda: (line.rstrip("\n") for line in open("keys.txt")), "keys.bmp")

# a workload that is mostly misses (a stop list, a block list): one more byte per key, and an
# absent key stops after one cache miss instead of two — 39 → 30 ns on the 480 k-word dictionary,
# a member +4 ns, the same ids. build_to_file takes the same keyword.
stop = PerfectHashIndex(stop_words, fingerprints=True)
stop.has_fingerprints()        # True

# ids in sorted key order, as StringIndex gives them: the rank is stored beside each key, and
# key(id) reads a table from id to slot (key_lookup=False leaves it out; key then answers None).
# A blob lexindex 5.2 and later read; build_to_file takes the same keywords and a sorted source.
ranked = PerfectHashIndex(["PUT", "GET", "POST"], sorted_ids=True)
ranked.id("POST")              # 1
ranked.key(2)                  # "PUT"
ranked.has_sorted_ids()        # True
long_keys = PerfectHashIndex(urls, hash_revision="own")   # cheaper on keys past 16 bytes
```

Use `id_unchecked` only for a **fixed / closed vocabulary** where membership is already guaranteed —
it returns an arbitrary (but valid) slot for an unknown key. Use `id` everywhere else.

## `CompactHashIndex` — smallest footprint

```python
from lexindex import CompactHashIndex

# fingerprint_bits ∈ 1..=64. 8 bits (the default) is 1.24 B/key with a ~0.4% membership
# false-positive rate; 16 → ~0.0015%; 32 → effectively exact. No keys are stored, so there is no
# id → key.
dict_ = CompactHashIndex(["GET", "POST", "PUT", "DELETE"], fingerprint_bits=8)
i = dict_.id("POST")           # dense id in [0, n); a non-member may rarely read as present
dict_.contains("GET")          # True
dict_.id_unchecked("GET")      # fastest lookup; no fingerprint check (closed-vocabulary hot path)

dict_.save("verbs.bch")
dict_ = CompactHashIndex.load_mmap("verbs.bch")   # fingerprint table mapped zero-copy

# A corpus that does not fit in memory: hashed as it streams, the pairs sorted in runs beside the
# output, the perfect hash built from them a chunk at a time -- the same file `save` writes.
n = CompactHashIndex.build_to_file((line.rstrip() for line in open("keys.txt")), "verbs.bch")

# Keys of any bytes, UTF-8 or not, wherever a str is taken: a str key is its UTF-8, so "中" and
# "中".encode() are one key. Byte-level tokens, digests, a legacy encoding.
tokens = CompactHashIndex([b" the", b"\xe4\xb8", b"\xff"], fingerprint_bits=32)
tokens.id(b"\xe4\xb8")         # the first two bytes of "中" -- no str can hold them
```

### Choosing the fingerprint width

Size is the minimal perfect hash (0.24 B/key, flat in `n`) plus exactly `fingerprint_bits/8` bytes
per key, and
the membership false-positive rate is about `2^-fingerprint_bits` — a design rate for
well-distributed keys, measured 6.2530 % at 4 bits and 1.5553 % at 6 over 2 M non-member probes on the 0.6.0 hash;
not a defence against an adversary who chooses the queries, since both hashes are deterministic and
unseeded — every width is a point on the
same trade-off (measured on `/usr/share/dict/words`, 479 823 keys):

| `fingerprint_bits` | bytes/key | false-positive rate | false hits per 1 M non-member probes |
|---:|---:|---:|---:|
| 4 | **0.74** | 6.25% | 62 500 |
| 6 | 0.99 | 1.56% | 15 625 |
| 8 (default) | 1.24 | 0.39% | 3 906 |
| 12 | 1.74 | 0.024% | 244 |
| 16 | 2.24 | 0.0015% | 15 |
| 32 | 4.24 | 2.3×10⁻⁸% | ~0 |

Pick by the probe mix, not the key count: the rate is per *non-member* lookup, so a workload that
only ever queries members never sees a false positive at any width, while a filter in front of a
network hop wants the rate priced against the cost of a wasted hop. For scale: marisa-trie's exact
index costs 2.98 B/key on this corpus — `CompactHashIndex` is below it at *every* width up to
21 bits (rate 2⁻²¹ ≈ 5×10⁻⁵%).

```python
tiny = CompactHashIndex(keys, fingerprint_bits=4)   # 0.74 B/key, 1-in-16 false positives
tiny.fingerprint_bits                               # -> 4
```

`CompactHashIndex` trades exactness for size: membership is correct except for a `2^-fingerprint_bits`
false-positive chance on a non-member, and it cannot map an id back to a string. Reach for it when a
fixed vocabulary's on-disk / mmap footprint dominates; use `PerfectHashIndex` when you need exact
membership or `id → key`, or `StringIndex` when you need order or fuzzy/prefix.

**Byte keys.** This index and `ClosedHashIndex` store no key, so they take `bytes` (in Rust `&[u8]`,
through the `_bytes` forms: `build_bits_bytes`, `build_bits_to_file_bytes`, `id_bytes`,
`id_unchecked_bytes`, `contains_bytes`, `ids_of_bytes`) as they take `str`. One name means two
things across the languages: Rust's `ids_of_bytes` takes byte keys, while Python's returns the
ids packed into `bytes` and, on these two indexes, takes keys of either kind.
[`examples/byte_vocab.py`](https://github.com/ilgrad/lexindex/blob/main/examples/byte_vocab.py)
maps a byte-level BPE vocabulary to its ranks, many of its tokens not UTF-8, and encodes with
it. Not offered: the five indexes that store keys (the [design notes](design.md#keys-are-bytes)
say what each would need), `Overlay`, an Arrow `binary` column in `ids_of_arrow`, the C ABI and
the command line, which take UTF-8, and the Polars plugin, which reads `String` columns.

## `ClosedHashIndex` — the perfect hash and nothing else

<!-- fence setup: open("vocab.txt", "w").write("the\nof\nand\nto\n") -->
```python
from lexindex import ClosedHashIndex

# For a vocabulary known to be closed: every query is a member by construction, so nothing is
# stored to say otherwise. `id` returns a member's id, and for any other string *some* id in
# [0, n) -- there is no `in`, no `[]`, no `contains`. About 0.24 B/key, a fifth of CompactHashIndex.
vocab = ClosedHashIndex(["the", "of", "and", "to"])
i = vocab.id("the")            # the id CompactHashIndex([...]).id_unchecked("the") gives
ids = vocab.ids_of(["to", "of"])   # list[int]; ids_of_bytes / ids_into as on the other indexes
vocab.id(b"\xff")              # bytes as well as str, as CompactHashIndex takes them
vocab.save("vocab.bcl")
vocab = ClosedHashIndex.load("vocab.bcl")   # no load_mmap: the whole blob is the perfect hash
# A corpus that does not fit in memory: hashed as it streams, the bytes save writes.
ClosedHashIndex.build_to_file((line.rstrip("\n") for line in open("vocab.txt")), "vocab.bcl")
```

The same perfect hash as `CompactHashIndex` over the same keys, so the ids agree with its
`id_unchecked`; what is missing is the fingerprint table, and with it the ability to say no.
Reach for it as a token → id map on a hot path where the caller controls the queries — a
tokenizer over its own vocabulary, a join on a key column the index was built from — and for
`CompactHashIndex` the moment a stranger can ask.

There is no `vocab[key]`, and that is the design rather than a gap. The dict spelling raises
`KeyError` for a key the index does not hold, and this index cannot tell such a key from a
member: it would return some member's id where the caller expects the error. `CompactHashIndex`
has `[]`, `in` and `get`, and its fingerprints are what let it raise.

## `DictIndex` — ordered, every key stored, 51 % below `StringIndex`

<!-- fence setup: words_list = ["apple", "banana", "cherry"]; sorted_words = sorted(words_list); path_list = ["/usr/lib", "/usr/share"]; open("words.txt", "w").write("apple\nbanana\n") -->
```python
from lexindex import DictIndex

# Exact string <-> rank both ways, about 2.62 B/key: the sorted keys front-coded in blocks of 256,
# each cut into microblocks of 16, with the suffixes under a symbol table trained on the index
# itself. Ordered, so ranges of keys
# are ranges of ids, and prefix and range fall out of that -- only fuzzy needs an automaton and
# stays with StringIndex.
words = DictIndex(["apple", "apricot", "banana", "cherry"])
words.id("banana")                 # 2 -- the sorted rank; None if absent
words.key(2)                       # "banana"
words.prefix("ap")                 # [("apple", 0), ("apricot", 1)] -- a range, not an automaton
words.common_prefix("bananas")     # [("banana", 2)] -- the keys that are prefixes OF the query
words.longest_prefix("bananas")    # ("banana", 2) -- what a longest-match tokeniser takes
words.prefix("ap", limit=1)        # [("apple", 0)] -- stops there, walks no further
lo, hi = words.prefix_id_range("ap")   # (0, 2) -- two order lookups, whatever the match count
words.prefix_count("ap")           # 2, without decoding a key
words.keys_of(range(lo, hi))       # ["apple", "apricot"] -- the keys alone, and the fastest
                                   # way to them: no id is decoded, and one walk stays open
                                   # across a block. 1.3x `prefix` on a 763-match prefix.
words.range("apricot", "cherry")   # [("apricot", 1), ("banana", 2)]
words.successor("az"), words.predecessor("az")   # ("banana", 2), ("apricot", 1)
list(words)                        # [("apple", 0), ...], lazily
list(words.iter_after("apricot"))  # [("banana", 2), ("cherry", 3)] -- after a cursor, lazily
faster = DictIndex(words_list, block=64)    # 2.71 B/key against 2.62; id 257–266 ns against 280–293
smaller = DictIndex(words_list, block="compact")  # a name for a point on that curve: "fast" is 128
                                                  # keys a block in microblocks of 8, "balanced"
                                                  # 256, "compact" 1024
fewer = DictIndex(words_list, micro=128)    # 2.44 B/key against 2.62: microblocks of 128, not 16 --
                                            # fewer restarts, a longer scan (its id cost unmeasured)
paths = DictIndex(path_list, block=1024, labels=True)  # also tries a dictionary of the trie labels
                                            # and keeps it where the blob is smaller: a million paths
                                            # 9.28 -> 8.50 B/key, URLs and titles 3-4 %; a lookup
                                            # then reads 1.5 labels (+24 % instructions and +15 %
                                            # time on paths). Elsewhere the plain blob, byte for byte
words = DictIndex.from_sorted(sorted_words, block=64)  # keys already in byte order: the same index,
                                            # and a key below its predecessor raises ValueError
words.save("words.bdx")
# A corpus that does not fit in memory: sorted in runs spilled beside the output, encoded into the
# file as it goes. Same bytes as the constructor plus save; returns the number of distinct keys.
# It takes the constructor's block, micro and labels.
DictIndex.build_to_file((line.rstrip("\n") for line in open("words.txt")), "words.bdx")
words = DictIndex.load("words.bdx")        # checked like the others
words = DictIndex.load_mmap("words.bdx")   # keys and block data borrowed; header, tables and 8 B/block read
words.route_microblocks()  # opt-in: 0.5 B/key more memory at this block, in no blob, for a faster
                           # search; returns those bytes
```

`id` finds the block by its head's first eight bytes, walks the block's restarts to one microblock
and compares the stored suffixes there against the query without decoding them; `key` climbs the
same two runs and decodes only the entries whose shared-prefix length strictly increases up to the
id, a handful rather than one per entry read. A lookup therefore scans `block / micro + micro - 2`
entries — 30 at the default, where a block of 256 keys holds 255. On the dictionary: 2.62 bytes
per key, `id` 280–293 ns and `key_into` 194–195, against 5.95 / 168–181 / 453–466 for
`StringIndex` — which keeps fuzzy and subsequence iteration, and `Overlay`.

`route_microblocks()` trades memory for that walk over the restarts. It derives eight bytes of every
microblock's first key — 0.5 bytes a key at the default block, 0.25 at 1024, held beside the index
and in no blob — and every lookup then picks its microblock off those words, walking the restarts
only where the query's eight bytes tie a restart's. Deriving them reads the start of every block, so
a `load_mmap` index is paged in whole by the call rather than as queries reach it. On the
dictionary, routed, `id` reads 216–230 ns at the default block, and 238–248 at `block="compact"`
for 2.75 bytes a key in memory — faster than block 32 unrouted, at fewer bytes.

At `block=512` the same index stores **2.51 bytes per key, well under `marisa-trie`'s 2.98 on this
corpus**, and answers prefix, range and `key(id)` — a marisa id is not the lexicographic rank, so
it has no `lower_bound` to build a range on. The price is a longer scan: `key_into` 255–257 ns
against 194–195 at the default, and `id` 313–320 against 280–293.

## `HashedDictIndex` — a `DictIndex` whose `id` is a hash

```python
from lexindex import DictIndex, HashedDictIndex

# A DictIndex with a sidecar: at each key's slot in a minimal perfect hash, the key's rank and
# `fingerprint_bits` of a second hash. `id` is one hash and a read of each table -- the dictionary
# is not searched -- and the ordered queries go to `.dict`, whose ids are the same ranks.
words = HashedDictIndex.from_dict(DictIndex(words_list), fingerprint_bits=8)
words.id("banana")                 # its rank; a non-member reads as present at 2^-8
words.id_unchecked("banana")       # a member's rank, and some rank below len() for anything else
"banana" in words                  # id's contract again, as are words["banana"] and words.get(...)
words.ids_of(["apple", "cherry"])  # batched: hashed in one pass, the tables' lines in flight
words.dict.key(2)                  # key, prefix, range, iteration: the dictionary's own
words.save("words.bhd")
words = HashedDictIndex.load("words.bhd")        # checked like the others
words = HashedDictIndex.load_mmap("words.bhd")   # dictionary and rank table borrowed

closed = HashedDictIndex.from_dict(DictIndex(words_list), fingerprint_bits=0)
closed.id_unchecked("banana")      # the smallest sidecar, for a vocabulary the caller controls
closed.id("durian")                # None, always: at zero bits `id` is the dictionary's own search
```

The membership contract is chosen once, at build. From one fingerprint bit up, `id` answers a
member with its rank and a non-member with `None` except at `2^-fingerprint_bits` —
`CompactHashIndex`'s contract. At zero bits `id` is `DictIndex.id`, exact and at the dictionary's
cost, and the hash path is `id_unchecked` alone. On the 480 k-word dictionary the sidecar is 2.62
bytes per key at zero bits and one more for every eight fingerprint bits, beside the dictionary's
2.62: 5.24 in all, 6.24 at eight bits. On the frontier protocol — every key looked up once, in a
shuffled order — `id_unchecked` answers in 13 to 103 ns and `id` at eight bits in 17 to 116 over
nineteen corpora of half a million to ten million keys, against 231 to 692 for the dictionary's own
`id` and 53 to 695 for XCDAT, the fastest trie measured. When each lookup waits on the last,
`id_unchecked` reads 28 to 203 ns against XCDAT's 56 to 755
([the numbers](benchmarks.md#hasheddictindex-against-xcdat)).

The blob holds the dictionary's own blob byte for byte, so a loaded index answers the ids its
dictionary answers. `Overlay` does not take it: its ids are ranks, as `DictIndex`'s are.

## `DoubleArrayIndex` — a lexicon against running text

```python
from lexindex import DoubleArrayIndex, StringIndex

# A character-wise double-array trie: a step is a character, one load each, so the queries that walk
# a text -- the keys it starts with, the longest one, every key anywhere in it -- cost a load a
# character. Duplicates are removed; the ids are the keys' ranks, the same StringIndex gives.
words = ["北京", "北京大学", "大学", "大学生"]
lexicon = DoubleArrayIndex(words)
lexicon.occurrences("北京大学生")  # every (start, end, id) in characters: starts ascending, shortest first
lexicon.matches("北京大学生")      # [(0, 4, 1)]: the longest key at each start, then on past it
lexicon.common_prefix("大学生活")  # the keys the text starts with, shortest first: [("大学", 2), ...]
lexicon.longest_prefix("大学生活")  # ("大学生", 3), or None
lexicon.id("大学")                 # the key's rank; "大学" in lexicon, lexicon["大学"] and .get(...) too
lexicon.ids_of(["大学", "x"])       # batched
StringIndex(words).key(lexicon.id("大学"))   # nothing comes back out of this one: StringIndex spells an id
lexicon.save("lexicon.bda")
lexicon = DoubleArrayIndex.load("lexicon.bda")        # every slot checked
lexicon = DoubleArrayIndex.load_mmap("lexicon.bda")   # the slots and the code table borrowed
```

`occurrences` is what a segmenter asks: jieba builds its DAG from every word starting at each
position of a sentence, and one call a sentence returns all of them. The empty key, if it was
built in, is a prefix of every query — `common_prefix` reports it first — but never an occurrence.

`matches` is what a tagger asks: the keys of a gazetteer found in a text, without overlaps. At each
start the longest key wins, the scan goes on after its end, and a start where no key begins moves
one character on; the empty key is never a match. With `word_boundary=True` a match must also begin
and end beside a non-word character or at an edge of the text, and the longest key that does both
wins: "new york" is found in "new york city" and not in "new yorker". A word character is one
Rust's `char::is_alphanumeric` admits — the Unicode properties Alphabetic and Numeric — or `_`;
Python's `str.isalnum` differs on a few combining marks. No case is folded: build over
`k.casefold()` and match `text.casefold()`, and where folding changes a text's length (`"ß"` →
`"ss"`) the offsets are the folded text's. Both indexes walk from each start rather than run an
Aho-Corasick automaton, so the worst case is the text's length times the longest key's, reached by
a text that keeps almost matching a long key; `StringIndex` and `DoubleArrayIndex` answer it
alike, the double array a load a character. In Rust it is `for_each_match(text,
MatchBoundary::Word, f)`, in byte offsets. Not offered: `DictIndex` (it has `longest_prefix`), the
C ABI, the Polars plugin and the command line.

It answers these queries and `id`, and nothing else: no `key(id)`, no `prefix`, no iteration — keep
the key list, or build a `StringIndex` or `DictIndex` over the same keys, whose ids are the same.
A build is refused past 8 388 608 keys, 65 535 distinct characters or a trie that needs more than
8 388 608 slots: about four million Chinese words, fewer long Latin ones — a million `word.word`
pairs of English take 2.2 M. Every load walks all the slots to check them, `load_mmap` included,
so a crafted file answers wrong ids and never reads out of bounds; `load_mmap` skips only the
checksum over the payload.

## What each index promises

Two questions decide whether an index fits keys you do not control, and they have different answers
across the seven:

| | two different keys | a key it does not hold | a blob from a stranger | C ABI | Polars plugin |
|---|---|---|---|---|---|
| `StringIndex` | two ids | `None`, exact | `from_untrusted_bytes`; `from_bytes` can panic | yes | yes |
| `DictIndex` | two ids | `None`, exact | any loader | yes | yes |
| `PerfectHashIndex` | two ids, from the stored keys if their hashes tie | `None`, exact | any loader | yes | yes |
| `PerfectHashIndex`, sorted ids | two ids, which are their ranks | `None`, exact | any loader | opens it; no build | not yet |
| `DoubleArrayIndex` | two ids | `None`, exact | any loader | no | yes |
| `HashedDictIndex` | two ids: the build refuses a pair equal in both hashes | `None`, or a rank at `2^-bits`; exact in `id` at zero bits | any loader | yes | yes |
| `CompactHashIndex` | two ids, **one** if equal in both hashes | `None`, or an id at `2^-bits` | any loader | yes | yes |
| `ClosedHashIndex` | two ids, **one** if equal in both hashes | some member's id | any loader | yes | yes |

"Any loader" means `from_bytes` and `load` return an error on any input; a crafted blob can still
answer wrong ids, never ids out of range ([`SECURITY.md`](https://github.com/ilgrad/lexindex/blob/main/SECURITY.md)).
The C ABI, the plugin and the `lexindex` command open files that may be anyone's, so they load a
`StringIndex` the untrusted way themselves.

**Equal in both hashes is why the last two rows differ.** `CompactHashIndex` and `ClosedHashIndex`
keep no keys, so at build a pair equal in both 64-bit hashes looks like one key given twice, and
they share an id. For ordinary keys of any length that is `≈ 2^-124` a pair at worst. Keys chosen to
collide are another matter: above 16 bytes assume such a pair is cheap to find. The hash is not
cryptographic and carries no proof ([the design notes](design.md#compacthashindex)), so if a stranger
chooses the keys you build over, use an index from the first five rows. `plan` and
the `lexindex` command leave the last two out unless told the vocabulary is closed.

## What each front end offers

Python offers what Rust does, index by index: the build, the streamed build to a file, `save`,
`load`, `load_mmap`, the untrusted load, `id`, many ids in one call, `key` and the prefix family,
wherever the Rust index has them. The other three front ends offer less, by design. Each cell
below names what it offers, and what a cell does not name is **not offered**:

| | C ABI | command line | Polars plugin |
|---|---|---|---|
| `StringIndex` | build, save, open, `id`, many ids, `key`; **not offered**: the streamed build, `load_mmap`, the prefix family | `build`, `dump` | `id`, `contains`, `key` |
| `DictIndex` | build at the default block, save, open, `id`, many ids, `key`; **not offered**: another block or layout, the streamed build, `load_mmap`, the prefix family | `build` (`--block`, `--labels`), `dump` | `id`, `contains`, `key` |
| `DoubleArrayIndex` | **not offered** | `build`; **not offered**: `dump` | `id`, `contains` |
| `PerfectHashIndex` | build without fingerprints, save, open, `id`, many ids, `key`; **not offered**: fingerprints at build, the streamed build, `load_mmap` | `build`, `dump` | `id`, `id_unchecked`, `contains`, `key` |
| `CompactHashIndex` | build at 8 fingerprint bits, save, open, `id`, many ids; **not offered**: another width, the streamed build, `load_mmap`, byte keys | `build`; it stores no key to `dump` | `id`, `id_unchecked`, `contains` |
| `ClosedHashIndex` | build, save, open, `id`, many ids; **not offered**: the streamed build, byte keys | `build`; it stores no key to `dump` | `id`, `id_unchecked` |
| `HashedDictIndex` | build at 8 fingerprint bits over the default block, save, open, `id`, many ids, `key`; **not offered**: `load_mmap` | `build`, `dump` | `id`, `id_unchecked`, `contains`, `key` |
| `Overlay` | **not offered** | `dump` over a `StringIndex` or `PerfectHashIndex` base | **not offered** |
| `plan`, `inspect` | the kind of an open index (`lexindex_index_kind`); **not offered**: `plan`, `inspect` | `plan`, `inspect` | **not offered** |

Across a whole column, **not offered**: a lookup on the command line, which plans, builds,
inspects and dumps; `load_mmap` in the C ABI and the plugin, which both read the whole file; and
a prefix, range or common-prefix expression in the plugin. Where the plugin does not offer an
expression for a kind — `key` on the three with no reverse lookup, `contains` on `ClosedHashIndex`,
`id_unchecked` on the three that search — it raises `ComputeError` and names the kind.

## `Overlay` — edits without a rebuild

Every index is built once from the whole key set, so adding a single key has always meant
rebuilding for the whole corpus. An overlay wraps one with the keys added since and the ids retired
from it. The base is shared, not copied: it stays usable, and several overlays can sit on one index.

<!-- fence setup: from lexindex import PerfectHashIndex; PerfectHashIndex(["typo", "word"]).save("vocab.bmp") -->
```python
from lexindex import Overlay, PerfectHashIndex

base = PerfectHashIndex.load_mmap("vocab.bmp")   # untouched by anything below
ov = Overlay(base)
new_id = ov.add("neologism")                     # ids continue above len(base)
ov.remove("typo")                                # the id is retired, nothing is renumbered
ov.save("vocab.ovl")

back = Overlay.load("vocab.ovl", PerfectHashIndex)   # pass the base class, not an instance
folded = back.compact()                              # rebuild the base; this renumbers
folded, remap = back.compact_with_remap()            # ...with old id -> new id, uint64 bytes
n = back.compact_to_file("vocab2.bmp")               # the same rebuilt base, streamed to a file
```

A table indexed by id has to move with the keys. `compact_with_remap` is what makes that one step
rather than a re-derivation from the keys:

<!-- fence setup: import numpy as np; payload = np.arange(2 * ov.id_space()).reshape(-1, 2) -->
```python
import numpy as np

folded, remap = ov.compact_with_remap()
remap = np.frombuffer(remap, dtype="uint64")
kept = remap != np.uint64(2**64 - 1)                 # a retired id maps to the all-ones value
rows = np.empty((len(folded), payload.shape[1]), dtype=payload.dtype)
rows[remap[kept].astype("int64")] = payload[kept]    # each row to its key's new id
```

Publish the two together. Readers that pair a new index with an old table get wrong rows and no
error, so write both into a new directory and swap one symlink to it (`os.replace` on a new link is
atomic); a reader opens the two through that link, once.

An id is never reissued and removal never renumbers, so an id held elsewhere keeps its meaning until
`compact()` — which is explicit for exactly that reason. `load` and `from_bytes` take the base class
because each index loads itself; the blob records which base wrote it, so passing the wrong class is
an error rather than an unchecked read of bytes meant for something else. `save` is atomic, like the
indexes' own — a crash or a full disk leaves the previous file whole rather than a truncated one —
and streams: an overlay over a mapped base of a gigabyte saves without a copy of the base.

**`Overlay.load` and `Overlay.from_bytes` are checksummed and validated throughout.** The header
carries a check of its own and a hash of everything after it, both verified before any of it is
read, so a flipped bit anywhere raises `ValueError` rather than loading as a different key or a
revived id. The framing is checked past the checksums too — the lengths, the additions and their
UTF-8, the tombstones against the id space — and the base region goes to the base class's loader,
which validates its own. A blob written by `0.12` still loads, without the two checksums that format
does not carry; saving it again writes the current one and it gains them.

`key`, `keys` and `compact` need the base to store its keys. `CompactHashIndex` does not, so an
overlay over it answers membership and raises `TypeError` for the rest — in Rust that same absence is
a compile error, since the methods live on a trait the keyless index cannot implement. `remove` by
key goes the same way, a `TypeError` naming the base and a compile error in Rust, since a key that
index never held can match a live id and take a real key with it. Remove by the id itself:

```python
ids = {key: ov.add(key) for key in ("neologism", "typo")}   # whatever the caller already stores
ov.retire_id(ids.pop("typo"))                               # the tombstone, with no key to be wrong
```

`retire_id` sets exactly the tombstone `remove` sets and asks the base nothing, so a false positive
cannot mislead it. An id at or above `id_space()`, or one already retired, is
`False` and changes nothing.

### Batched lookups into a buffer

`ids_of` returns a list, which means one Python `int` per key. When the ids are headed for `numpy`
or `array` rather than for a loop, `ids_of_bytes` skips that: it returns the same answers packed as
native-endian fixed-width items, and `np.frombuffer` shares the memory instead of copying it.

<!-- fence setup: probes = ["apple", "nope"] -->
```python
import numpy as np

buf = idx.ids_of_bytes(probes)              # 4 bytes/key here, 8 for StringIndex
ids = np.frombuffer(buf, dtype=idx.ID_DTYPE)
found = ids[ids != idx.MISSING_ID]          # absent keys come back as MISSING_ID
```

`ID_DTYPE` and `MISSING_ID` are class attributes because the width differs between the index types
(`StringIndex` ids are 64-bit, the hash indexes' are 32-bit) — read them from the class rather than
hardcoding one. A buffer cannot carry `None`, so `MISSING_ID` stands in for an absent key; it is the
largest value of the width, which is never a real id, and `ids_of_bytes` refuses outright on the one
index size where it would be.

When the same probe batch size comes round again and again, `ids_into` writes the ids into a buffer
you already own rather than handing back a fresh `bytes` each call. Anything with a writable
C-contiguous buffer of `ID_DTYPE` items will do; a read-only, strided or wrongly typed one raises
`BufferError`, and one shorter than `keys` raises `ValueError`. The first `len(keys)` items are
written and the rest are left as they were.

<!-- fence setup: batch, batches, consume = 2, [["apple", "nope"]], len -->
```python
out = np.empty(batch, dtype=idx.ID_DTYPE)    # allocate once
for probes in batches:                       # each of exactly `batch` keys
    idx.ids_into(probes, out)
    consume(out)
```

### Arrow columns, without a Python string per key

`ids_of_arrow` takes an Arrow `utf8`/`large_utf8` column — a pyarrow `Array` or `ChunkedArray`, a
pandas column of `ArrowDtype` (through its `__arrow_array__`), a polars `Series` (through
`to_arrow()`) — and reads the keys straight out of its offset and data buffers, so no Python `str`
is built or borrowed per key; that was half to two thirds of what the list forms cost. The answer
is packed like `ids_of_bytes`, with `MISSING_ID` for an absent key and for a null
(`ClosedHashIndex` raises on a null — a closed vocabulary has no id for it), and `ids_into_arrow`
writes it into a buffer you own, as `ids_into` does. The buffers are copied once per call, which
is the price of doing this through the buffer protocol rather than Arrow's C Data Interface: a
`memcpy` against a hash and a cache miss per key.

```python
import pyarrow as pa

col = pa.array(probes)                       # or table["word"], a polars Series, a pandas column
ids = np.frombuffer(idx.ids_of_arrow(col), dtype=idx.ID_DTYPE)
idx.ids_into_arrow(col, out)                 # into memory you own
```

On the shuffled dictionary (479 823 member probes, min of seven alternated rounds in one process,
`local/arrowbench.py`, [`arrow-2026-11-05-arz-ea82db8.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/arrow-2026-11-05-arz-ea82db8.txt)): `CompactHashIndex` 35 ns a key against 117 for `ids_of` and 80 for
`ids_of_bytes`; `PerfectHashIndex` 24 against 110 / 80; `ClosedHashIndex` 12 against 89 / 65;
`StringIndex` 128 against 285 / 258, where the transducer walk is most of the cost either way.

### Threads, including free-threaded CPython

The module tells CPython it does not need the GIL, and the guarantee behind that is:

- **The seven index types are immutable after building.** Share one across as many threads as you
  like and call `id`, `contains`, `key`, `ids_of` from all of them. Building, batch lookups and
  persistence release the GIL, so other threads keep running while a large index is built or queried.
- **The two types that hold mutable state — the `StringIndex` iterator and `Overlay` — serialise.**
  Sharing one of those between threads is safe: the calls take an internal lock and queue up rather
  than raising. A shared iterator hands each key to exactly one thread; concurrent `Overlay.add`
  calls each get their own id.

Verified on CPython 3.14t with eight threads. Without the lock, PyO3's borrow flag turns a shared
iterator or overlay into `RuntimeError: Already borrowed` on a free-threaded build — seven of eight
threads failed before the fix, which is what `tests/test_python.py` now pins.

The `abi3` wheel that serves every GIL interpreter cannot load on a free-threaded one, so the
free-threaded builds get wheels of their own, from the same source with the same guarantees. From
3.15 that is one wheel, `cp315-abi3.abi3t` — PEP 803's stable ABI for free-threaded CPython — which
3.15t and every later free-threaded release install, and which a GIL 3.15 or later prefers to the
`cp311-abi3` one. `3.14t` has no stable ABI and gets a version-specific `cp314-cp314t`. Older
free-threaded builds have no wheel: PyO3 supports `3.14t` and not `3.13t`.

### Token sequences as keys

Keys are strings, and a sequence of token ids is one without any conversion of note: GPT-2's
50 257 ids are all below U+D800, so every id *is* a Unicode scalar value, and an n-token context
is a string of n characters. A vocabulary that reaches the surrogate range (Llama 3's 128 256)
moves the ids from U+D800 up past it:

<!-- fence setup: ids = list(range(100)) -->
```python
def scalar(token: int) -> str:
    # ids below 0xD800 map to themselves, the rest to 0xE000 and up: 1 112 064 ids in all
    return chr(token + 0x800 if token >= 0xD800 else token)

def key(tokens) -> str:
    return "".join(map(scalar, tokens))

contexts = CompactHashIndex(key(ids[j : j + 6]) for j in range(len(ids) - 6))
```

The map is injective and increasing, and a key holds one character a token, so a key's prefix is
a prefix of its tokens and the ordered indexes rank keys in the lexicographic order of their id
sequences: `DictIndex` ids are those ranks, and `prefix` finds every stored context that starts
with given tokens. In UTF-8 an id below 128 takes one byte, below 2 048 two and the rest three,
so most GPT-2 contexts are about three bytes a token.

`examples/ngram_hints.py` builds the 6-, 10- and 20-token contexts of a modded-nanogpt token
shard into `CompactHashIndex`es with the next token, a count bucket and a purity bucket in arrays
beside them -- three bytes a context -- and asks a held-out slice for the longest context with a
hint. Most held-out contexts were never seen unless the training slice is very large, so the
false-positive rate is paid on most probes: at 8 fingerprint bits the false hits of three levels
outnumber the true ones on a 2 M-token slice, and the example uses 16.

## Rust

```rust
use lexindex::{
    ClosedHashIndex, CompactHashIndex, DictIndex, DoubleArrayIndex, HashedDictIndex,
    MatchBoundary, PerfectHashIndex, StringIndex,
};

fn main() -> Result<(), lexindex::IndexError> {
    let idx = StringIndex::build(["apple", "apricot", "banana"])?;
    assert_eq!(idx.id("banana"), Some(2));
    assert_eq!(idx.key(0).as_deref(), Some("apple")); // rank-walk over the FST → owned String
    assert_eq!(idx.prefix("ap").len(), 2);
    let near: Vec<_> = idx.fuzzy("aple", 1)?.into_iter().map(|(k, _)| k).collect();
    assert_eq!(near, ["apple"]);

    // `save`, `load`, `load_mmap` and their `_untrusted` / `_verified` forms take any `AsRef<Path>`.
    let path = std::env::temp_dir().join("lexindex-usage-catalog.bix");
    idx.save(&path)?;
    let info = lexindex::inspect_file(&path)?; // what the file is, from its header alone
    assert_eq!((info.kind, info.keys), (lexindex::BlobKind::StringIndex, Some(3)));
    {
        // SAFETY: nothing may modify the file while a mapped index borrows it (see `load_mmap`).
        let mapped = unsafe { StringIndex::load_mmap(&path) }?; // zero-copy; no read into RAM
        assert_eq!(mapped.id("banana"), Some(2)); // the same answers, off the mapped file
    } // the mapping ends with its scope, before the file goes
    std::fs::remove_file(&path)?;

    let dict = PerfectHashIndex::build(["GET", "POST", "PUT"])?; // requires the default `mph` feature
    assert_eq!(dict.key(dict.id("POST").unwrap()), Some("POST")); // exact reverse lookup

    let small = CompactHashIndex::build_bits(["GET", "POST", "PUT"], 8)?; // 1.24 B/key, no reverse
    let tiny = CompactHashIndex::build_bits(["GET", "POST", "PUT"], 4)?; // 0.74 B/key, 6.25% FP rate
    assert!(small.contains("POST"));

    let closed = ClosedHashIndex::build(["GET", "POST", "PUT"])?; // the perfect hash alone, ~0.24 B/key
    assert_eq!(closed.id("POST"), tiny.id_unchecked("POST")); // same hash, same ids; no membership
    let tokens = ClosedHashIndex::build_bytes([&b"\xe4\xb8"[..], b"\xff"])?; // any bytes: the keyless two
    assert_eq!(tokens.ids_of_bytes(&[b"\xff"]), [tokens.id_bytes(b"\xff")]);

    let words = DictIndex::build(["apple", "apricot", "banana"])?; // ordered, keys stored, ~2.62 B/key
    assert_eq!((words.id("banana"), words.key(0).as_deref()), (Some(2), Some("apple")));
    assert_eq!(words.lower_bound("ap")..words.lower_bound("aq"), 0..2); // the "ap" keys as an id range
    assert_eq!(words.longest_prefix("bananas"), Some(("banana".to_string(), 2))); // longest match
    words.route_microblocks(); // opt-in: ~0.5 B/key of memory, in no blob, for a faster search

    let hashed = HashedDictIndex::from_dict(words, 8)?; // the dictionary, and a hash sidecar beside it
    assert_eq!(hashed.id("banana"), Some(2)); // one hash and a read of each table, not a search
    assert_eq!(hashed.dict().key(2).as_deref(), Some("banana")); // ordered queries: the dictionary's

    let lexicon = DoubleArrayIndex::build(["北京", "北京大学", "大学", "大学生"])?; // a character a step
    assert_eq!(lexicon.longest_prefix("大学生活"), Some(("大学生".to_string(), 3)));
    let mut words = Vec::new(); // every key in the text: (start, end) in bytes, and the key's rank
    lexicon.for_each_occurrence("北京大学生", |start, end, id| words.push((start, end, id)));
    assert_eq!(words, [(0, 6, 0), (0, 12, 1), (6, 12, 2), (6, 15, 3)]);
    words.clear(); // the longest key at each start, then on past it: no overlaps
    lexicon.for_each_match("北京大学生", MatchBoundary::Any, |start, end, id| words.push((start, end, id)));
    assert_eq!(words, [(0, 12, 1)]);
    Ok(())
}
```

### Building a corpus that does not fit in memory

Every index but `DoubleArrayIndex` has a build that never holds the keys, and each takes the shape
its structure allows:

```rust
use lexindex::{CompactHashIndex, DictIndex, PerfectHashIndex, StringIndex};

fn main() -> Result<(), lexindex::IndexError> {
    let dir = std::env::temp_dir();
    let (bix, bmp) = (dir.join("lexindex-usage-stream.bix"), dir.join("lexindex-usage-stream.bmp"));
    let (bch, bdx) = (dir.join("lexindex-usage-stream.bch"), dir.join("lexindex-usage-stream.bdx"));

    // `CompactHashIndex` keeps a 16-byte pair per key and drops the string: any iterator will do...
    let small = CompactHashIndex::build_bits(["a", "b", "c"].iter(), 8)?;
    // ...and past memory the pairs are sorted in runs spilled beside the output, the perfect hash is
    // built from the merged runs a chunk at a time, and the file is what `build` + `save` would write.
    CompactHashIndex::build_bits_to_file(["c", "a", "b"], &bch, 8)?;

    // `StringIndex` needs the keys in ascending byte order and streams them into the transducer.
    StringIndex::build_sorted_to_file(["a", "b", "c"], &bix)?;
    // ...or takes them in any order through an external sort: runs spilled beside the output, merged.
    StringIndex::build_to_file(["c", "a", "b"], &bix)?;

    // `DictIndex` sorts the same way, then walks the sorted keys three times: the block heads and the
    // count, the symbol table's training sample -- whose stride depends on that count -- then the
    // encoding, which goes into the file as it is produced.
    DictIndex::build_to_file(["c", "a", "b"], &bdx)?;

    // `PerfectHashIndex` stores its keys in slot order, and slot order is only known once the perfect
    // hash is built -- so it takes a *factory* and reads the source twice. Keys must be distinct.
    PerfectHashIndex::build_to_file(&bmp, || ["c", "a", "b"])?;
    assert!(small.contains("a"));
    assert_eq!(std::fs::read(&bch)?, small.to_bytes()?);
    std::fs::remove_file(&bix)?;
    std::fs::remove_file(&bmp)?;
    std::fs::remove_file(&bch)?;
    std::fs::remove_file(&bdx)?;
    Ok(())
}
```

At 10 M real-word pairs the streamed `PerfectHashIndex` build peaks at 471 MB against 1 272 MB for
the same keys handed to `build` as a list; the streamed `StringIndex` build peaks at 49.6 MB against
721.9. The perfect hash's number includes the output file, which it fills through a mapping — its
anonymous memory is 20.6 bytes per key and does not grow with `n`.

The streamed `DictIndex` build peaks at 29.4 MB against 66.6 over 479 823 real words, for the same
bytes on disk. What it still holds is the block heads, the per-block arrays and one start a
microblock, about `(mean head length + 20) / block + 8 / micro` bytes per key — 0.36 at the
default on the dictionary — so a larger block holds less as well as storing less; the block data,
which is the bulk of the index, goes into the file as it is encoded. The rest is the symbol tables:
one trains per shard of 65 536 keys and they train in parallel, so a build holds one trainer per
training thread, about 2.9 MB each and **at most 64 MB between them**: past 21 trainers they queue
rather than multiply, which is what keeps the peak a property of the work and not of the core
count. It is never a function of `n` — on one
thread the same two builds peak at 17.2 MB and 34.3, against 12.7 and 32.1 when a single table
covered the whole index. It reads the sorted keys three times, and pays about 26 % in build time
for it.

Measured on 2026-09-10, the streamed `CompactHashIndex` build peaks at **302 MB at 100 M real-word pairs against 8 834 MB**
for the same keys handed to `build` as a list (254 against 903 at 10 M), and **0.94 GB at 10⁹**,
where the list would need about 90 GB. Under 256 MiB of fingerprint table the peak is the run
buffer itself or the perfect hash's construction plus the table, whichever is larger — at 100 M
they are within 5 MB of each other; past it the fingerprints go through range files and the peak
is the perfect hash's own construction, 0.9 bytes per key: 0.6 of it the table being built and
the keys its first level bumped, the rest the second level's grouping of those keys. Its
transient disk is the distinct pairs twice, 32 bytes per key, beside the output, plus twelve more
per key for the range files
past 268 M keys at the default width, so that no byte of the output is ever written at a random
offset. The 10⁹ build took seven and a quarter minutes here, six of them generating the keys.

The perfect hash also needs **transient disk space**: an output whose key arena exceeds 32 MB is
filled window by window through a spill file next to it, so about 2.2× the output size has to be
free in the target directory until the build finishes. Filling the arena in one pass instead is
what made the build rewrite its own file dozens of times over.

`StringIndex::build_to_file` is `build` for a corpus that does not fit: every 256 MiB of keys is
sorted and deduplicated in memory and spilled as one run to a temporary directory beside the
output, the runs are merged — one buffered reader each — into the transducer, and the file is byte
for byte what `build` then `save` would have written. Peak memory is one run plus a 1 MiB buffer
per run; the transient disk is the distinct keys once, removed on every exit path. A corpus that
fits in one run never touches the disk before the output. Measured at 100 M real-word pairs
(`w1.w2` over `/usr/share/dict/words`, a 1.30 GB blob), it peaks at 414 MB against 11 985 MB for
the same generator handed to `build`, and finishes in 150 s against 211: a run is an arena of key
bytes with a span per key, not a `String` each, so it also sorts faster. At 10 M pairs the corpus
fits in one run — 296 MB against 1 205, 19 s against 24 — and the blobs are identical either way.

Cargo features: `mph` (default) adds `PerfectHashIndex`, `CompactHashIndex`, `ClosedHashIndex` and
`HashedDictIndex`; `mmap` (default) adds `load_mmap`; `--no-default-features` is an `fst`-only build
(`StringIndex`, `DictIndex`, `DoubleArrayIndex` and `Overlay`, no extra dependencies). CI
type-checks the default features and the `fst`-only set for 32-bit x86, and the `fst`-only set and
`mph` alone for `wasm32-unknown-unknown` — leave `mmap` off there, since there is nothing to
memory-map. Nothing runs on either target in CI, and `python` and `capi` are not checked there.

### Editing without a rebuild — `Overlay`

Every index is built once from the whole key set, so adding a single key has always meant
rebuilding for the whole corpus. `Overlay<I>` wraps one with the keys added since and the ids retired
from it, making `add` and `remove` O(1) while the base stays untouched:

```rust
use lexindex::{Overlay, StringIndex};

fn main() -> Result<(), lexindex::IndexError> {
    let mut ov = Overlay::new(StringIndex::build(["apple", "banana"])?);
    let cherry = ov.add("cherry");            // ids continue above base.len()
    assert!(ov.remove("apple"));              // the id is retired, nothing is renumbered
    assert_eq!(ov.id("apple"), None);
    assert_eq!(ov.key(cherry).as_deref(), Some("cherry"));

    let blob = ov.to_bytes()?;                // base + additions + tombstones in one file
    let back = Overlay::from_bytes_with(&blob, StringIndex::from_bytes)?;
    assert_eq!(back.len(), 2);

    let (folded, remap) = back.compact_with_remap()?;   // rebuild the base — this renumbers…
    assert_eq!(folded.len(), 2);
    assert_eq!(folded.key(remap[cherry as usize]).as_deref(), Some("cherry")); // …and says how
    Ok(())
}
```

An id is never reissued and removal never renumbers, so an id held elsewhere keeps its meaning for
the overlay's lifetime; `compact()` is the one call that breaks that, and it is explicit for exactly
that reason. `compact_with_remap()` returns the old → new id table alongside, and
`compact_to_file(path)` writes the rebuilt base straight to a file, streaming the live keys from
where the base holds them, for a base too large to hold twice. Lookups cost one base lookup plus a
bitset probe, and a miss in the base costs a hash map probe on top.

The base may be shared: `OverlayBase` is implemented for `Arc<I>`, so `Overlay<Arc<StringIndex>>`
leaves the index usable and lets several overlays sit on one base. That is what the Python bindings
use.

`from_bytes_with` takes the base's loader rather than picking one, because `Overlay<I>` is generic
over the base and each base parses its own blob: `Overlay::from_bytes_with(&blob,
PerfectHashIndex::from_bytes)`. All three base loaders are safe fns, so the closure could now be a
trait method — it stays a closure because that is also how a base loaded some other way, or a stub
that skips the base entirely, gets in: the fuzz target and the framing property tests both need it,
and the wrong loader is already refused by the base tag rather than by the type.

`key`, `keys` and `compact` need the base to store its keys, which `CompactHashIndex` does not — an
overlay over it answers membership and nothing else, and the absence is a compile error rather than a
runtime one. `remove` needs exact membership (`OverlayExact`), which that base does not have either:
a key it never held can match a live id. Over it, `retire_id` removes by the id `add` handed back.

The blob records which base wrote it, so `from_bytes_with` refuses a mismatch before calling the
loader — handing perfect-hash bytes to the wrong deserialiser is not something a caller can do by
mistake.

### Compiler flags in your own build

A crate from crates.io compiles under the profile of the program that depends on it: Cargo reads
`[profile]` from the workspace root and ignores a dependency's, so nothing in lexindex's own
`Cargo.toml` reaches your build. The wheels on PyPI are built with the profile below; put it in
your workspace's `Cargo.toml` to compile lexindex the way they do. A `[profile.release]` in a cargo
config such as `~/.cargo/config.toml` outranks the manifest's, so look there too.

```toml
[profile.release]
opt-level = 3
lto = true          # fat LTO
codegen-units = 1
```

Below `opt-level = 3` the hash lookups lose the most. At `2`, evaluating the minimal perfect hash
inside the four hash indexes takes 31 % more instructions and `HashedDictIndex::id_unchecked` 3 %
more, and nothing else counted moves by more than 0.5 %; at `"s"`, 53 % and 10 % more, a
`DictIndex` build 5 % and a lookup 2 % more, and a `StringIndex` lookup 2 % less.

For a binary that runs only on the machine that built it, `RUSTFLAGS="-C target-cpu=native"` takes
3.6–3.9 % of the instructions off a `DictIndex` lookup (block 256 with `route_microblocks`, on a
million titles and on a million domains) and 1.7–1.8 % off a `DictIndex` build at block 32. The
other lookups counted — `StringIndex`, `HashedDictIndex` and the perfect hash alone — move by
1.3 % or less, either way. `-C target-cpu=x86-64-v3`, a level (AVX2, BMI2, FMA) rather than one
CPU, takes 3.3–3.5 % off the same lookup. These are instruction counts, not times, taken with
`znver3` — what `native` selects on the Zen 3 laptop that counted them
([`bench/results/codegen-counts-2026-10-30-arz-9a3a772.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/codegen-counts-2026-10-30-arz-9a3a772.txt)).

The x86-64 wheels stay on the baseline instruction set. A wheel's platform tag names an operating
system and an architecture, such as `manylinux_2_17_x86_64` (PEP 425, PEP 600), and no CPU level,
so pip would install a wheel built for x86-64-v3 on a CPU without AVX2, and the interpreter would
die at the first such instruction. Where a wider instruction pays, the crate asks the CPU at run
time and keeps a portable path beside it: AVX2 for the double array's placer and for its load
check, `popcnt` for the perfect
hash's remap of the keys its first level bumped. A build whose
`target-cpu` has the feature compiles that check to a constant.

The batch lookups prefetch the lines their next keys will read: `_mm_prefetch` on x86-64 and
`prfm` on aarch64, both part of the baseline. Every other architecture — 32-bit x86, wasm32, s390x
and the rest — prefetches nothing; its batches answer the same and wait on each miss in turn.

Profile-guided optimisation is yours to run, with `cargo-pgo` and a workload of the operations your
program serves. On lexindex's harness, a workload of twelve runs over five of the indexes took
1.3–2.9 % of the instructions off the `DictIndex` lookups and added 1.9–2.6 % to the `StringIndex`
and `HashedDictIndex` ones (same file). Those are counts as well: the branch layout PGO chooses
shows in time, which was not measured.

## C

The `capi` feature exports six of the seven indexes to C — all but `DoubleArrayIndex`: one opaque
`LexindexIndex` handle, fourteen `lexindex_*` functions, and the header `include/lexindex.h`,
generated from `src/capi.rs` by `cbindgen` and regenerated in CI so the two cannot drift.

```bash
cargo build --release --features capi                           # target/release/liblexindex.so
cargo rustc --release --features capi --crate-type staticlib    # liblexindex.a instead
cc -std=c11 examples/capi.c -Iinclude -Ltarget/release -llexindex -o capi
LD_LIBRARY_PATH=target/release ./capi
```

```c
#include "lexindex.h"

const char *keys[] = {"cherry", "apple", "banana", "apricot"};
size_t lens[] = {6, 5, 6, 7};
LexindexIndex *index = NULL;
if (lexindex_index_build(LEXINDEX_KIND_DICT, keys, lens, 4, &index) != LEXINDEX_STATUS_OK)
    fprintf(stderr, "%s\n", lexindex_last_error());

uint64_t id;
lexindex_index_id(index, "banana", 6, &id);             /* LEXINDEX_STATUS_OK, id 2 */
lexindex_index_id(index, "durian", 6, &id);             /* LEXINDEX_STATUS_NOT_FOUND */
uint64_t ids[4];
lexindex_index_ids(index, keys, lens, 4, ids);          /* 3 0 2 1; LEXINDEX_NO_ID for a miss */

char key[16]; size_t len;
lexindex_index_key(index, 0, key, sizeof key, &len);    /* "apple", NUL-terminated, len 5 */
lexindex_index_key(index, 3, NULL, 0, &len);            /* BUFFER_TOO_SMALL, len 6: the size first */

lexindex_index_save(index, "fruit.bdx");
LexindexIndex *again = NULL;
lexindex_index_open("fruit.bdx", &again);               /* whatever kind the file holds */
lexindex_index_free(again);
lexindex_index_free(index);
```

The rules, each of which the header states beside the function it binds:

- **Every fallible call returns a `LexindexStatus`**, `LEXINDEX_STATUS_OK` being zero. A failure
  leaves its message in `lexindex_last_error()`, one per thread, valid until the next failure on
  that thread; `NOT_FOUND` is an answer rather than a failure and leaves it alone. A null pointer
  where one is required is `INVALID_ARGUMENT` on every function that has a status to return it in.
- **One handle, six kinds.** A C caller opens a blob it may not have written, so the kind is a
  run-time fact: `lexindex_index_kind` says which, and what a kind cannot answer is `UNSUPPORTED`
  rather than a missing symbol — `key` on `LEXINDEX_KIND_COMPACT` and `LEXINDEX_KIND_CLOSED`, which
  store no keys; `contains` on `LEXINDEX_KIND_CLOSED`, the perfect hash alone. `id` means what the
  kind means: exact for string, dict and perfect; a miss answers as present one time in 256 for
  compact, and for hashed dict at the width it was built with — eight bits from
  `lexindex_index_build`, exact at zero; every key gets some id for closed.
- **Keys are `(pointer, length)` UTF-8**, not NUL-terminated, so `strlen` is the caller's; paths
  are NUL-terminated. `key` writes NUL-terminated and reports the length without the terminator;
  `buf = NULL, cap = 0` asks for the size, and `BUFFER_TOO_SMALL` reports it as well.
- **Ownership.** A handle is freed by `lexindex_index_free` and nothing else; keys and paths are
  borrowed for the call; `lexindex_index_from_bytes` copies. A handle is immutable, so any number of
  threads may query one at once.
- **Versioning.** `LEXINDEX_ABI_VERSION` is the ABI the header describes and `lexindex_abi_version()`
  the one the library was built with; within a number symbols are only added, and a change to one is
  a major release of the crate. `lexindex_version()` is the crate version.

Not in the ABI, each additive when someone asks: `Overlay`, the mmap loaders, the automata queries
(prefix, range, fuzzy, subsequence), and the fingerprint and block knobs of `build`.

## Command line

The crate ships a binary of the same name, so the choice of an index can be made without
writing any code: `cargo install lexindex`, or `cargo run --bin lexindex --` from a checkout. The
Python wheel carries the same program, so `pip install lexindex` installs the same `lexindex`
command with no Rust toolchain, and `python -m lexindex` runs it where the environment's scripts
are not on the path. It is a shell over `plan_file`, the builders, `inspect_file` and the indexes'
own key iterators, and computes nothing of its own.

```console
$ lexindex plan /usr/share/dict/words --reverse --prefix
479823 keys, mean length 9.3, mean shared prefix 6.3, ranked by size
* DictIndex              1186914 bytes   2.47 B/key    337 ns   2.52 B/key resident     40.2 ms build  estimated at block 1024
+ DictIndex              1248682 bytes   2.60 B/key    295 ns   2.68 B/key resident     40.2 ms build  estimated at block 256
+ DictIndex              1370762 bytes   2.86 B/key    283 ns   2.96 B/key resident     40.2 ms build  estimated at block 128 micro 8
  HashedDictIndex        2503686 bytes   5.22 B/key    320 ns   5.53 B/key resident     66.1 ms build  estimated at block 256
+ StringIndex            2882400 bytes   6.01 B/key    206 ns   6.01 B/key resident     94.8 ms build  estimated
the rows marked * and + are what no other row beats on both size and speed
the nanoseconds and the build times are a model of this crate's own machine, not a measurement of yours

$ lexindex build /usr/share/dict/words words.bin --reverse --prefix
479823 keys, mean length 9.3, mean shared prefix 6.3, ranked by size
* DictIndex              1186914 bytes   2.47 B/key    337 ns   2.52 B/key resident     40.2 ms build  estimated at block 1024
+ DictIndex              1248682 bytes   2.60 B/key    295 ns   2.68 B/key resident     40.2 ms build  estimated at block 256
+ DictIndex              1370762 bytes   2.86 B/key    283 ns   2.96 B/key resident     40.2 ms build  estimated at block 128 micro 8
  HashedDictIndex        2503686 bytes   5.22 B/key    320 ns   5.53 B/key resident     66.1 ms build  estimated at block 256
+ StringIndex            2882400 bytes   6.01 B/key    206 ns   6.01 B/key resident     94.8 ms build  estimated
the rows marked * and + are what no other row beats on both size and speed
the nanoseconds and the build times are a model of this crate's own machine, not a measurement of yours
wrote words.bin: DictIndex over 479823 keys, 1200371 bytes (2.50 B/key)

$ lexindex inspect words.bin
kind: DictIndex
format: BDX3
bytes: 1200371
keys: 479823
arena_bytes: 1168173

$ lexindex dump words.bin | head -3
&c
'd
'em
```

`inspect --json` prints the same fields as one JSON object on one line, for a script that would
otherwise parse the text. A field the kind does not have is left out, as it is from the text; an
overlay's own fields and its base nest under `overlay`, and with `--sections` the split is a
`sections` member. Here over a `--index dict` build of the same file:

```console
$ lexindex inspect words.bin --json
{"path":"words.bin","kind":"DictIndex","format":"BDX3","bytes":1258086,"keys":479823,"arena_bytes":1202131}
```

`inspect --sections` reads a `DictIndex` whole and says where its bytes went. The sections always
sum to the blob, so the output is an accounting rather than an estimate, and each is given per key
and as a share:

```console
$ lexindex inspect words.bin --sections
kind: DictIndex
format: BDX3
bytes: 1200371
keys: 479823
arena_bytes: 1168173
sections.header: 72 (0.0002 B/key, 0.01 %)
sections.tables: 7073 (0.0147 B/key, 0.59 %)
sections.header_codes: 761 (0.0016 B/key, 0.06 %)
sections.phrases: 4 (0.0000 B/key, 0.00 %)
sections.heads: 4282 (0.0089 B/key, 0.36 %)
sections.head_ends: 659 (0.0014 B/key, 0.05 %)
sections.block_offsets: 1128 (0.0024 B/key, 0.09 %)
sections.micro_offsets: 22501 (0.0469 B/key, 1.87 %)
sections.chars: 0 (0.0000 B/key, 0.00 %)
sections.restart_headers: 9824 (0.0205 B/key, 0.82 %)
sections.restart_wide: 784 (0.0016 B/key, 0.07 %)
sections.restart_codes: 46839 (0.0976 B/key, 3.90 %)
sections.entry_headers: 299889 (0.6250 B/key, 24.98 %)
sections.entry_wide: 45936 (0.0957 B/key, 3.83 %)
sections.entry_codes: 760619 (1.5852 B/key, 63.37 %)
sections.total: 1200371 (2.5017 B/key, 100.00 %)
sections.restarts: 14526
sections.entries: 464828
sections.wide: 23360
```

Read it as four groups. The **codes** are the front-coded suffixes under whichever codec the shard
settled on, which is what the index is for. The **headers** are the `(lcp, len)` stream and the
varints of the pairs no code could name — 0.74 bytes a key here against the flat 0.97 `BDX2` spent,
a quarter of the blob on this corpus and near half of it on dense decimal ids, since there is almost
nothing else to store. The **vocabulary** — the symbol tables, the code each shard's headers took,
the phrase dictionary and, in a `BDX4` blob, the character code its keys are spelled in — is
0.65 % here, and is the part that grows with the shards rather than with the keys. The
**directory** — the three packed offset arrays and the block heads — is 2.4 % at this block and
never more than a few per cent, which is worth knowing before optimising it. The
per-block samples the opening search reads are not in the list because they are not in the blob:
eight bytes of a head each, built from the heads at load. `--sections` is a `DictIndex`'s alone; on any other kind it says so.
The same numbers are on [`DictSections`](https://docs.rs/lexindex/latest/lexindex/struct.DictSections.html)
for a program that would rather not parse text.

`dump` writes the keys a blob holds, one per line, in id order — sorted order for the two ordered
indexes, construction order for `PerfectHashIndex`, and live keys only for an `Overlay`. It exists
for one reason: **`lexindex dump old.blob | lexindex build - new.blob` is the migration path** off a
format a later version stops reading, and it round-trips — rebuilding from a dump reproduces the
blob byte for byte. `CompactHashIndex` and `ClosedHashIndex` store no keys at all, so dumping one is
an error that says so rather than an empty file, and **the key list they were built from is the only
way across a format change: keep it.** `DoubleArrayIndex` answers no `id -> key`, and the same goes
for it. Off 4.x, whose hash blobs 5.0 refuses, the `dump` is 4.x's and the `build` 5.0's, with
`--index perfect` or `--index hashed` to keep the kind. A 4.x `CompactHashIndex` or
`ClosedHashIndex` converts to nothing: rebuild it from the corpus it came from. See
[Upgrading to 5.0](migration-5.md).

`plan` and `build` take the same six **needs**, which say what the index must be able to do and so
narrow what may be picked — with none of them the only question asked is an exact `id(key)`:

```text
--reverse    key(id) as well as id(key)
--ordered    ids in lexicographic order, and in-order iteration
--prefix     prefix and range queries (an ordered index)
--common-prefix  every key that is a prefix of a query, and the longest
--fuzzy      Levenshtein and subsequence queries      -- only StringIndex answers this
```

**The command line assumes an open vocabulary, as the library does.** Asked to rank with no needs at
all, the honest answer on size is `ClosedHashIndex` at 0.24 bytes a key — and it answers a
key it has never seen with some member's id, because it stores nothing to check against. That is the
right index for a fixed vocabulary and a trap for anything else, and a ranking is read by someone
who has not yet decided. So `plan` and `--index auto` leave the two probabilistic indexes out and
say on stderr that they did:

```console
$ lexindex plan words.txt
479823 keys, mean length 9.3, mean shared prefix 6.3, ranked by size
* DictIndex              1186914 bytes   2.47 B/key    337 ns   2.52 B/key resident     40.2 ms build  estimated at block 1024
+ DictIndex              1248682 bytes   2.60 B/key    295 ns   2.68 B/key resident     40.2 ms build  estimated at block 256
+ DictIndex              1370762 bytes   2.86 B/key    283 ns   2.96 B/key resident     40.2 ms build  estimated at block 128 micro 8
  HashedDictIndex        2503686 bytes   5.22 B/key    320 ns   5.53 B/key resident     66.1 ms build  estimated at block 256
+ StringIndex            2882400 bytes   6.01 B/key    206 ns   6.01 B/key resident     94.8 ms build  estimated
+ PerfectHashIndex       4448327 bytes   9.27 B/key    137 ns   9.51 B/key resident    127.2 ms build  estimated
  DoubleArrayIndex      11708630 bytes  24.40 B/key    220 ns  24.40 B/key resident    141.2 ms build  estimated
the rows marked * and + are what no other row beats on both size and speed
the nanoseconds and the build times are a model of this crate's own machine, not a measurement of yours
excluded: needs exact — CompactHashIndex (a bounded false-positive rate) and ClosedHashIndex (a stranger gets some member's id). Pass --closed-vocabulary if every key you will ask about is in this file, and they are ranked with the rest.
```

`--closed-vocabulary` is that promise, and puts both back in the ranking. The line is printed only
when the default is what excluded them: ask for `--prefix` and they were never candidates, so
nothing is explained. Naming an index with `--index closed` builds it whatever the needs say — the
needs narrow a *choice*, and naming one is not a choice to narrow. The same promise is
`Needs::default().closed_vocabulary()` in Rust and `closed_vocabulary=True` in Python.

`build` writes only the blob: the ladder and the one-line summary both go to **stderr**, so stdout
stays free. `--index auto` is the default and is what asks the planner;
`--index dict | string | compact | closed | perfect | hashed | double-array` names one instead and
skips the plan entirely. The last two have no streaming build, so they hold the corpus: `hashed` is
a `HashedDictIndex` with no fingerprint, so exact.
On the 479 823-word dictionary that is 529-533 ms against 86-89 over nine alternating runs --
`--index auto` pays for the planner's two 100 000-key draws, which build every candidate the needs
left, and the dictionary once per priced block. Below 100 000 keys the plan builds the real indexes
rather than modelling them, so an auto build there builds every candidate and then the winner again;
naming the index is how not to.

`--objective` is what the ladder ranks *for*. `memory` is the default and the smallest blob, which
is what `plan` has always answered; `latency` is the fastest `id(key)`; `balanced` is whichever
candidate gives up least on the axis it does worse on. The candidates and their sizes do not change
with it -- only the order, and so what `--index auto` builds. On the word list above, `memory`
answers `DictIndex` at block 1024 and 2.47 B/key, `latency` answers `PerfectHashIndex`, 3.7 times
the size and 40 % of the wait, and `balanced` answers `DictIndex` at block 128 in microblocks of 8 --
16 % faster for 1.16 times the space. The block is a candidate of its own, so an objective picks one
of those too.

`--objective` also takes a workload: `op=weight` pairs between commas, ranked by the workload's mean
operation. The ops are `hits` and `misses` (`id(key)` on a member and on a stranger), `reverse`
(`key(id)`), `prefix` (a prefix or range query, priced as a `prefix_count`), `common_prefix` and
`longest_prefix`; `batch=N` is the keys an `ids_of` call holds. The weights are relative, so counts
read off a log serve as they are. An op is also a question the index has to answer: `reverse` rules
out the two indexes that store no keys and a prefix query asks for an ordered one, whatever the
flags said. The ordered pair is where this decides something. On the same word list
`--objective common_prefix=9,hits=1` answers `StringIndex` at 293 ns against `DoubleArrayIndex`'s 383
and 1635 for the fastest dictionary, `prefix=9,hits=1` answers `DictIndex` at block 128 in microblocks
of 8 -- 243 ns against `StringIndex`'s 868 -- and `hits=9,misses=1,batch=1024` leaves
`PerfectHashIndex` first at 54 ns a key.

**Beside the winner, the front.** `pareto()` in Rust, `p["pareto"]` in Python and the `+` on the
ladder are the rows no other row beats on both size and speed, smallest first: the whole trade this
corpus offers under this objective, where `best` is one point on it. Each row also carries `micro`,
the keys a microblock holds at its block; `resident_bytes` (`B/key resident`), what a mapped load
holds once every page has been read, the blob and the tables a load derives; and `build_secs`.
On a modelled row the heap beside the blob reads up to 30 % high on Latin keys and 25 % low on
Chinese ones: a few per cent of `resident_bytes`, since that heap is a small share of it.

**The nanoseconds are modelled, and of one machine, as are the build times.** `a + b·s + c·len + d·s·len` per structure,
operation and `DictIndex` block, where `len` is the mean key length and `s` is `log2` of the blob
over 64 KiB -- what a lookup waits on is how far its bytes are from the CPU, which the key count
alone does not say. The constants are fitted to 235 cells timed on this crate's own hardware -- a
Ryzen 7 5800HS with 16 MB of L3 -- by `bench/latency_model.py`, whose `fit` re-derives the tables in
`src/estimate.rs` from the artifact under `bench/results/`, leaving out the blobs under 4 KiB, whose
lookups read nothing from memory. Mean absolute error is 6-15 % on `id(key)`, 24 % on a
`PerfectHashIndex` miss and 21-31 % on every `DoubleArrayIndex` lane; on `prefix_count` it is 39-41 %, because that operation's cost is dominated by how many
keys the prefix actually matches and the model has no term for it. Two things follow. It is an
*ordering*: fitted with a corpus left out, it names the fastest index on that corpus in 30 of 31
corpus-size cells for `id(key)`, for batches of 1 024 and for `key(id)`, in 29 for nine hits to a
miss and for a `common_prefix`-heavy workload; over ten workloads the mean pick costs 1.001-1.023×
the fastest. Against the published sweep, which it was not fitted to and whose block 128
has microblocks of 16 where the plan's has 8, it names the fastest of every lane in 30 of 31 cells,
never more than 1.13× slower, the faster of `DictIndex` and `StringIndex` in 27, never more than
1.10× slower, and the fastest `DictIndex` block in 21, never more than 1.19× slower. **What it gets wrong is a choice between ordered
indexes**, because there the candidates are close: the transducer is the faster at 100 000 keys on
eleven corpora of fourteen, and the blocks of one dictionary are often within a few per cent of each
other. Held out, it names the fastest ordered `id(key)` in 21 of 31 cells and one within 5 % of it
in 29, never one more than 1.16× slower -- and 5 % is about what placement in physical memory moves
a single-threaded probe on this machine. Nine prefix counts to a hit is the weakest workload: 22 and
27 of 31, and 1.42× slower on ten million `numeric` ids. And it is *high*: the cells were timed through the Python
binding, so every number carries that call, and the model reads 206 ns for `StringIndex` on the
word list where the Rust harness in `docs/benchmarks.md` measures 168-181. The overhead falls on
every candidate, so it moves the numbers and not the ranking -- but do not quote them as your own.

`--block` sets the `DictIndex` block -- `1..=1024`, or `fast` / `balanced` / `compact` for 128 in
microblocks of 8 / 256 / 1024 -- and requires `--index dict`. It is refused alongside `auto` on purpose: the plan prices all
three named blocks as candidates of their own and ranks them with the rest, so a block named beside
`auto` would ask the planner to choose one and then overrule its answer. `--index auto` builds the
block on the line it marked; to choose one yourself, read it off the ladder and name both.

`--labels`, with `--index dict` too, also tries a dictionary of the corpus's trie labels and keeps
it where the blob comes out smaller -- path lists, URLs, titles, whose directory and file names recur
under different parents -- and writes the plain blob, byte for byte, where it does not. A lookup
then reads 1.5 labels on average, +24 % instructions on paths and +6-10 % elsewhere, counted. Timed
in [the frontier](benchmarks.md#the-research-frontier-measured), `id` takes 15 % longer on paths and
5-18 % longer elsewhere, which is why no default builds them. Which labels pay is a count over every key, so
a streamed labelled build walks the keys five times rather than three and holds, while it chooses, a
filter of 2-4 bytes a key and each label seen twice; it holds no corpus. Its peak went 290 → 582 MB
on 7.3 million paths and 738 → 1 086 MB on 100 million bigrams, and the bytes are the held build's.

`--stream` decides whether the build holds the corpus. With a named `--index` and a keys file --
never standard input, which cannot be rewound -- `build` feeds the file straight into the streaming
builders, and what stays in memory is the index being made rather than the keys. `auto` (the
default) does it past a quarter of what `/proc/meminfo` says is available, `always` and `never`
force it either way, and a size (`1000`, `512M`, `4G`) sets the threshold. On a 925 MB, 7 343 721-line
path list the peak resident set falls from 1 374 to 293 MiB for `string`, 1 595 to 297 for `dict`,
1 324 to 163 for `compact`, 1 326 to 162 for `closed`, and 3 250 to 1 001 for `perfect` -- whose own
blob is 935 MB, so it is the one index that cannot end below the file it was built from
([`build-stream-rss-2026-11-15-arz-18f4103.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/build-stream-rss-2026-11-15-arz-18f4103.txt)).
**For the first four the blobs are byte for byte the ones the in-memory build writes**, so this is
a memory setting and never a format. A streamed `perfect` keeps the blocked key arena where the
in-memory build may merge it -- 849 MB here -- so it gives the same ids in other bytes.
`--index auto` streams too, since `plan_file` prices the file without holding it either: the
ladder is printed from the streamed plan and the winner is then built the same way. What is still
read in is standard input, and a kind with no streaming build in the current feature set — `build`
says which on stderr rather than pretending.

A keys file is one key per line, UTF-8, in any order; `-` reads standard input, and duplicates are
removed by the builders. **An empty line is skipped** -- a file that ends in a newline is the common
case and an empty key is not -- and the count is reported on stderr wherever the command reads the
file in. `plan` over a file does not read it in, so there it is skipped silently. **Invalid UTF-8 is an error**
naming the line rather than a replacement character, since the library takes `&str` and an index
built from lossy bytes would hold keys the file does not.

The exit code is `0`, `2` for a command line that does not parse (the usage text follows the
message), and `1` for work that fails -- a missing file, a blob that is not one, a build the library
refuses, a key with a line break in it that `dump` cannot write as a line. `lexindex --help` prints the whole surface; `compact`, `closed` and `perfect` need the `mph`
feature, and a build without it says so rather than pretending.

## Benchmark

`python bench/compare.py` measures **serialised size** on real dictionary words against `marisa-trie`,
DAWG and datrie (the double-crown table above). `python bench/scale.py` measures **build time, peak
memory, and lookup latency from 1 M to 100 M** real keys, each cell once with the keys handed over as
a list and once as a generator — the second is what `CompactHashIndex`'s streaming build exists for,
and the only way to see its own footprint rather than the corpus's. `cargo run --release --example
bench` measures **point-lookup latency** for the indexes against `std::HashMap` (SipHash and
FxHash) and `BTreeMap` on real dictionary-word bigrams (it refuses to run without a word list rather
than substitute synthetic keys); `cargo run --release --example peak` reports the **peak resident
memory and wall time of one build**, one index per process; `cargo run --release --example
mmap_zero_copy` times the owned `load` against the zero-copy `load_mmap`.
