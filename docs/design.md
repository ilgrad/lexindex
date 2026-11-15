# Design

lexindex is seven build-once / query-many indexes over a set of strings, each a flat, relocatable blob.

## Keys are bytes

**No Unicode normalisation, case folding, collation or grapheme segmentation.** Keys and queries
are compared as UTF-8 byte strings, and "character" means a Unicode scalar value: `é` and
`e\u{301}` are two different keys, an emoji ZWJ sequence is several characters to `fuzzy` and
`subsequence`, and ordering is byte order, not any locale's. Normalise (NFC/NFKC, casefold) before
building *and* before querying if the application needs it.

**Keys that are not UTF-8 go to the two indexes that store no key.** `CompactHashIndex` and
`ClosedHashIndex` take keys of any bytes — `build_bits_bytes` and `build_bytes`, the `_bytes`
lookups, `bytes` in Python — since the key hash reads bytes and nothing else ever sees the key. A
`&str` key hashes as its UTF-8, so a key built one way answers the other and the blob is the same;
no format changed, as their loaders never read a key. The five kinds that store keys take `str`
only, and each would need more than a signature to take bytes:

- `StringIndex`. The transducer is over bytes already, but `key`, `prefix`, `range` and the
  iterators hand out `String`, and `from_untrusted_bytes` refuses a transducer whose paths do not
  spell UTF-8, which is what lets them. `fuzzy` and `subsequence` count characters.
- `DictIndex` and `HashedDictIndex`. The blocks are front-coded bytes, but the character code of a
  `BDX4` blob respells keys by character, and `key` hands out `String`.
- `PerfectHashIndex`. The arena holds bytes, and each entry is checked to be UTF-8 before it is
  handed out as a `&str`.
- `DoubleArrayIndex`. A label is a character numbered through a code table; bytes would be an
  alphabet of 256 labels, another layout rather than a flag.
- `Overlay` keeps its additions as strings and checks them as UTF-8 on load.

Each would be a blob revision — a header bit the loader reads, so that a byte-key blob is never
read as a string one — with `_bytes` forms of every query that returns a key, and a Python `key()`
whose return type depends on the blob. A new revision ships its reader a release before any writer
(see [Versioning](#versioning)). None of it is built: it waits for a use that needs it.

## `StringIndex`

Keys are sorted and deduplicated on build, and each key's id is its **rank in sorted order**, so ids
are stable for the same key set. It is backed by a single structure — a **finite-state transducer**
([`fst`](https://crates.io/crates/fst)) — that serves *both* directions:

- **`key → id`.** The FST stores the sorted keys as a minimised automaton, sharing common prefixes
  *and* suffixes, mapping each key to its rank (an output value). It drives prefix, range, fuzzy
  (Levenshtein) and subsequence iteration by walking the automaton — there is no separate
  materialised key list to scan. Prefix and range queries seek directly; a broad fuzzy or
  subsequence pattern can still visit most of the automaton's nodes, so those are linear in the
  index in the worst case, just with no second copy of the keys.
- **`id → key`: a rank-walk, with no stored reverse map.** Because a key's id equals the sum of the
  output values along its accepting path, `key(id)` reconstructs the key directly from the FST: start at
  the root with an accumulator of 0, and at each node take the **last** transition whose
  `accumulator + transition output ≤ id` (transitions are ordered, so their output prefix-sums are
  monotone); append that transition's byte, add its output, and descend. When a final state is reached
  with `accumulator + final output == id`, the accumulated bytes are the key. This is `O(key length)`
  and needs no auxiliary structure.

Dropping the separate reverse dictionary (a front-coded map in 0.2.0) roughly halves the real-world
blob — `/usr/share/dict/words` goes from **12.6 to 5.95 bytes/key** — because that map only reached its
advertised size on structured keys that share long prefixes, not on a natural vocabulary. The
serialised blob is now simply `[magic "BIX4"][fst bytes]`.

**The prefix walks start from a table of first characters.** `common_prefix`, `longest_prefix` and
`occurrences` are one walk: the query is the path, read down the FST a byte at a time, and every
final state on it is a match. Each step reads a node's header afresh, and the first character's
steps are the dearest — they cross the root and, for a character of two or three bytes, nodes of
tens of transitions; over Chinese text against jieba's lexicon they were 649 of a walk's 1 025
instructions a character. The first walk of an index therefore derives, once, the state past every
first character in the Basic Multilingual Plane: a bitmap over 64-code-point pages up to the
highest such character, where each page's states begin, and a node address and output sum, two
`u32`s, for each character that begins a key — 12 bytes a page and 8 a character. A walk looks its
first character up there and goes on from that state; one that begins no key ends the walk once the
empty key, if the index holds it, is reported. A character outside the plane is walked as before,
and an index whose addresses or sums outgrow 32 bits gets no table. It is held in memory only, so
the blob is unchanged and no load builds it: 0.29 bytes a key on jieba's lexicon, 0.085 on a million
Chinese titles, 0.03 on English or Russian ones, and nothing in an index that only answers `id`.

## `CompactHashIndex`

The smallest `string → dense id` map that can reject a non-member, and smaller than any installable
trie. (`ClosedHashIndex` is a fifth of it at 0.24 bytes a key, and answers for a stranger as though
it were a member — that is the whole difference.) It pairs a minimal perfect hash with **one small
fingerprint per key and no stored keys at all**:

- **`key → id`.** The MPH (in-crate, `src/mphf.rs`) maps the key's
  version-stable 64-bit hash to a slot in `[0, n)`. That slot *is* the id — but an MPH returns a slot
  for any input, so a membership check is needed.
- **membership: a `b`-bit fingerprint.** Each slot stores a `fingerprint_bits`-wide fingerprint
  computed from a **second** 64-bit hash of the key — the same 128-bit state merged under other
  constants, one multiply over the slot hash. `id(key)` accepts the slot only if the query's
  fingerprint matches the stored one. The two hashes are uncorrelated for well-distributed keys, which makes the chance a non-member both lands on a used slot and matches its
  fingerprint about `2^-fingerprint_bits` — the tunable false-positive rate — ≈`2^-8k` by design:
  0.390 625 % at 1 byte, 0.001 526 % at 2.
  That is a *design* rate, not a guarantee against an adversary: both hashes are deterministic and
  unseeded, so anyone who can choose the queries can search for a false positive offline. Verified
  statistically on the 0.5.0 code, dictionary members with two non-member populations: 2 M random
  strings measured 0.384 % (z = −1.5 against theory) and 33/2 M at 2 bytes (z = +0.5); 50 000
  held-out *real words* measured 0.310 % (z = −2.9) — at or slightly below theory in every case,
  so the advertised rate is a ceiling in practice, not an average that can be exceeded. The
  sub-byte widths hold to theory the same way: on the 0.6.0 code, 2 M random non-member probes
  measured 6.253 % at 4 bits (z = +0.18 against 2⁻⁴) and 1.555 % at 6 bits (z = −0.83).

Because the keys themselves are never stored, size is just the MPH (0.24 B/key — 1.915 bits/key at
10 M, measured, and flat in `n`: `8/λ` bits of seed plus what the 1.3 % of bumped keys cost)
plus the fingerprints, bit-packed at exactly `fingerprint_bits/8` B/key: **0.74 B/key at 4 bits
(6.25% false positives), 1.24 at the 8-bit default (0.39%), 2.24 at 16 (0.0015%)** on real words — below `marisa-trie`'s 2.98. The trade for that footprint is the false-positive rate and the absence of any
`id → key`. The serialised blob is `[magic "BCH9"][n][fp_bits][mph length][side_len]
[payload][check][MPH blob][bit-packed fingerprints][side]` (`ceil(m·b/8)` bytes, fingerprint
*i* at bits `[i·b, (i+1)·b)`, little-endian, where `m` = `n` minus the side-table entries), with a
32-bit check over the lexindex header — it frames every section, so it is
not taken on trust from a blob that lost bytes in transit — and a 64-bit streaming hash of the whole
payload, verified on owned loads. The build **streams**: one pass keeps a `(hash, second hash)` pair
— 16 bytes — per key and never the strings, so build memory does not grow with key length. The pairs
are the peak, all but the perfect hash's own construction — fed the representatives straight from
the sorted pairs, a chunk at a time, exactly as the file build feeds it from its merged file, so
the two give the same table — and one chunk buffer per thread, a few megabytes each, which is a
fixed cost. Measured on real-word bigrams (`cargo run --release --example peak -- compact-listed
10000000`), the high-water mark on top of whatever holds the keys is **21.5 bytes per key** at 10 M
with the 8-bit default; at 2 M, where the buffers still show, 25.7, and 25.4 at 16 bits, 29.9 at
32 — the width shows up because the fingerprint table is allocated before the pairs go.
(`peak.rs` resets `VmHWM` after the key list is built; without that reset the transient of loading
the corpus stays in the mark and the build appears 11 MB cheaper than it is, which is how the
0.10.0 figures were taken.)
Keys that collide in the 64-bit hash get tail ids in a side table (see
`PerfectHashIndex` below) holding the **full 64-bit second hash** — not the table's truncated width —
so the fingerprint setting never decides whether two colliding keys stay distinct, and the side probe
runs *before* the fingerprint table (a side key's truncated bits may tie its representative's). The
one silent case left is a pair colliding in *both* 64-bit hashes at once, which is indistinguishable
from a duplicate key by construction and collapses into one entry. Both hashes merge one 128-bit
state, two products unfolded up to 16 bytes and two per 32-byte block above. For keys independent in
all their words that is `≈ 2^-127` a pair: an expected 2.9·10⁻²¹ merges among 10⁹ keys
(`n(n-1)/2 · 2^-127`, Maxima and PARI/GP agreeing). Keys that differ in one half of a block, a shared
head and a short id, reach one product only, which collides more often than a random function:
counting every pair of factors at 8, 10, 12, 14 and 16-bit words gives 1.80, 2.18, 2.53, 2.87 and 3.21
times its rate, rising linearly to about 11 at 64 bits. That last step is an extrapolation. It gives
`≈ 2^-124` a pair, 1.8·10⁻²⁰ merges among 10⁹ such keys. A cheaper round folding each half to 64 bits
was rejected on this: `https://example/c8a26416ff6d49be` and `https://example/d1af3e50091a8a11`
are equal in both of its hashes, and its rate on such keys is `2^-64`, 0.027 merges among 10⁹.
Up to 16 bytes no search for a chosen pair is known below the 2^64 steps of a birthday. Above 16 bytes
a change to one product can be paid for by the other, so a chosen pair must be assumed cheap, though
none has been built. A third product over every word prices it higher and costs up to 68 % of a
lookup on long keys, against 4.x on the same machine, where this round's worst is 37 %
([`bench/results/hash-forms-2026-11-04-arz-8ca5a3c.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/hash-forms-2026-11-04-arz-8ca5a3c.txt)).
Over that file's 32 cells a member lookup is about 7 % slower at the median, and its 37 % is
`PerfectHashIndex` on `uuid`. The recount of the 5.0 candidate against 4.5.3 reads that index up to
28.7 % slower, on `uuid`, and 19.2 % on `urls`
([`bench/results/rel-1m-2026-11-05-arz-ea82db8.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/rel-1m-2026-11-05-arz-ea82db8.txt));
`ClosedHashIndex` 23.0 % on `urls`, `HashedDictIndex` up to 8.8 % and `CompactHashIndex` up to 5.3 %
([`bench/results/rel-sentinels-2026-11-05-arz-ea82db8.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/rel-sentinels-2026-11-05-arz-ea82db8.txt)).
Through 4.x it was cheaper at every length: up to 16 bytes both hashes were functions of one 64-bit
product and the length, `≈ 2^-64` a pair of one length, and a birthday search found two 16-byte
keys equal in both in 3.7·10⁹ steps on one core; from 97 bytes a block that started with the lane
state zeroed a product, so the next eight bytes reached neither hash.
`HashedDictIndex` knows its keys are distinct and refuses such a pair at build;
`PerfectHashIndex` stores its keys and serves both. The `2^-127` rate also
holds only if no *structured* difference collides in both, and the hash through 1.1 did not manage
it: its per-word round, a 64-bit multiply and a rotate, kept a difference in the top bits of one
word confined to the top bits of the product and dropped it into byte 3 of the next word, where
that word's own difference XORed it away — in both hashes, whatever their constants. Keys differing
at bytes 8i+7 and 8i+11 alone (`d`↔`t` with `e`↔`o`; a case flip with `e`↔`i`) collided with
13–100 % probability and merged into one id. 2.0's round folds the full 128-bit product, whose high
half depends on every input bit through the carries, so no difference keeps a fixed shape: a
single-bit scan over every position pair of a 24-byte key finds no weak pair where the old round had
35 (`local/collide.rs`). Every blob written before 2.0 (`BCH1`–`BCH6`) is refused; see below. On
load, side-table ids are structurally required to be exactly the tail range `[m, n)` — the
checksums vouch for transport, not construction.

**How far the default is from any structure's floor.** A map that sends the `n` members to distinct
ids in `[0, n)` and lets through a share `ε` of other keys needs, for almost every member set, at
least `log₂e + log₂(1/ε)` bits a key, less `O(log n)` bits in all. Such a structure accepts at most
`n + ε·u` of the `u` possible keys, and among them it can pick out at most `((n + ε·u)/n)ⁿ` member
sets — one accepted key for each id — of the `C(u, n)` it has to tell apart. At `ε = 2⁻⁸` that is
9.443 bits a key (9.4427 at 10 M keys and `u = 2⁶⁴`). The 8-bit default stores 9.915, the perfect
hash's 1.915 and the fingerprint's 8: 0.472 bits, 5.0 %, above the floor, and all of it is the
perfect hash's. Given the slots, the fingerprints already sit at `log₂(1/ε)`, so moving them into
any other structure, a retrieval table or a ribbon, cannot save a bit; only a smaller perfect hash
can, down to `log₂e` = 1.443.

**Construction is deterministic, so a blob *is* a reproducible artefact.** Two `build` calls over
the same key set produce the same bytes, on any thread count and any machine: the seed sequence is
fixed and every part is placed independently of the others. Two nodes building the same corpus agree
on ids, and a blob can be checksummed against a rebuild. `build_to_file` writes the same bytes as `build` + `save`
for the same key set, and is tested that way: both derive the arena's encoding from the same key
lengths in the same slot order. The one exception is a `PerfectHashIndex` whose `build` merges its
keys into one superstring (see [below](#perfecthashindex)): the file build holds no key set to
merge and writes the blocked arena — the same ids, a larger blob.

**The MPH's parameters are not exposed, and that is a measurement, not an omission.** `λ`, the
keys per bucket, sets `8/λ` bits of seed against the fraction of keys bumped to a further level,
and the surface measured on 2026-09-17 at 10 M real-word bigram hashes is flat around the shipped 4.5: 1.925
bits/key at 4.4, 1.917 at 4.5, 1.914 at 4.6, within a few nanoseconds per key of each other to
build, and the bumped share — the lookup's cost — rises through it, 1.0 % to 1.7 %. The table
has no load factor at all — every level's range is exactly its key count, and the
slack that lets the last buckets place is the bumping. The tail, the last 256 keys or fewer, is the
exception: it cannot bump, so it has 4 % slack, two-byte seeds searched exhaustively, and 64 hash
seeds to try before the build fails — and only duplicate hashes exhaust them, since over 10 000
random 256-key tails 9.05 % needed a second hash seed and 8.1 % of those a third, the geometric law
of independent attempts under which 64 failures are about 10⁻⁶⁷ (`mphf::spike::tail_attempt_histogram`).
A knob whose settings differ by two percent
one way and nothing the other is not worth the API surface; `fingerprint_bits` is the knob that
*does* have a monotone trade, and it is public.

**Every read the MPH makes is bounded by a length in its own header.** That is the whole reason it is
in-crate. `index` touches a seed table per level, the tail's, and the remap — an Elias–Fano stream of
the lower levels' values' high parts with a sample per 64 of them, and a packed array of their
low bits — and each of those lengths is *derived* on load from the seven scalars and the per-level rows of the `MPH3` header
(and of `MPH2`'s, the same header under the seed geometry 1.1 to 3.0 wrote) rather than read beside them, so a loader that recomputes them cannot be handed a length that
disagrees with the table it describes. The remap is the one table whose *contents* can leave the
image, so it is the one checked by value: the stream must hold one set bit per value, each sample
must sit on its block's first one, and every value it decodes must lie below `n`. What that buys is a `from_bytes` that is a safe fn on arbitrary bytes — a
crafted blob answers wrong ids, never out-of-range ones. The `MPH1` tables 1.0 wrote are read by
the same rule over their own eight scalars.

**Its tables ask for huge pages.** A first level of 9 M keys or more is a seed table past 2 MiB,
and read at random on 4 KiB pages it misses the TLB on most lookups. Every table of the MPH of a
huge page or more is allocated on a 2 MiB boundary and advised `MADV_HUGEPAGE` before its first
write, so a Linux kernel with transparent huge pages at `madvise` — the common default — or
`always` backs it with 2 MiB pages from the first touch. Before the advice the range's whole huge
pages are given back (`MADV_DONTNEED`): an allocator hands out memory it was handed back, populated
on small pages by whatever wrote it, and over such a range the advice alone takes only when
khugepaged gets to it — a 7.7 MB `DictIndex` built after another had been freed landed with none of
its four huge pages, a 12 MB `CompactHashIndex` at 10 M keys with one of six, where a fresh process
gets every one. Nothing has been written yet, so nothing is lost. The advice is best effort: where it is
refused the table sits on small pages and reads the same, a table below 2 MiB is an ordinary
allocation, and the file-backed tables of `load_mmap` are outside its reach. The byte arrays an
index owns around it — a `PerfectHashIndex`'s arena, a `CompactHashIndex`'s fingerprints, a
`DictIndex`'s blocks — are allocated the same way, built or loaded from bytes: at 10 M keys a
`PerfectHashIndex::id` reads its arena 8–11 % faster for it, and a `key` 10–16 %.

**Blobs from before 2.0 are refused, by name.** Every slot in a `BMP5`, `BMP6` or `BCH6` blob is
keyed on the 1.0 hash, a value this version does not compute — loaded under the new hash it would
answer wrong ids, silently — and every `BMP*`/`BCH*` format before 1.0 embedded a `ptr_hash` image
on top, from a crate no longer linked. So the refusal names the version that wrote the file and
says to rebuild, rather than reporting a bad magic on an intact one. There is no conversion path
for either index: `PerfectHashIndex`'s arena is readable but its slots came from the old hash, and
`CompactHashIndex` stores no keys at all. Rebuilding from the key list is the migration, and it is
the only one a keyless index could ever have had. Soundness outranks compatibility: 1.0 paid that
debt for the perfect hash, 2.0 for the key hash.

`build_to_file` is that streaming build carried past memory: the pairs go to runs of 256 MiB,
sorted and spilled beside the output, the runs are merged into one sorted file, and the perfect
hash is built from it one first-level chunk at a time — the level's chunks are pulled from a
feed, a slice in memory or a sequential reader cutting at bucket boundaries, so `build` runs
the same placement over its slice and the file is byte for byte what `build` and `save` write.
The fingerprints are then written at their slots, into memory while the table is under 256 MiB
and past that through range files of 16 M slots each, read back one at a time, so that no byte
of the output is written at a random offset — the lesson the perfect-hash arena taught. Measured
on 2026-09-10 at 100 M real-word pairs: 302 MB peak against 8 834 MB for the list, the run buffer and the
perfect hash's construction plus the table within 5 MB of each other; at 10⁹, 0.94 GB, which is
the perfect hash's construction alone at 0.9 bytes per key — 0.6 of it the table and the keys its
first level bumped, since a level's pieces go into the table as they finish rather than being kept
for a merge, so what a first level holds beyond that is the chunks in flight.

**Partitioning the table was measured and not done.** Cutting the keys by their top bits into 32–128
parts, each its own `MPH2` over a remixed hash with a prefix offset per part, would bound the build's
peak memory by the part rather than by `n` — the one thing the monolith cannot offer past 10⁹ keys.
Measured on the 10 M bigram hashes (`mphf::spike::partitioned` under `bench-mphf`,
[`bench/results/mphf-partition-2026-09-13-arz-2a19584.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/mphf-partition-2026-09-13-arz-2a19584.txt)):
+1.0–1.6 % size, one-thread build +12–37 %, eight-thread build −8 % at 32 parts, and lookup
**25 → 39 ns**, because a monolith's pointer chain stays in L1 while a part's differs per query. A
flat layout — one seeds array and one slot space with per-part offsets — would win most of the
lookup back at the price of a new format for all three hash indexes, and the memory it saves is not
the binding constraint at the scale that would need it: at 10⁹ keys the MPHF's construction peak was
0.94 GB on 2026-09-10, the harness now reads 2.60 GB on eight threads
([`bench/results/mphf-vs-1b-2026-11-05-arz-7b65814.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/mphf-vs-1b-2026-11-05-arz-7b65814.txt)),
and the sort scratch was 44 GB of disk.

## `ClosedHashIndex`

`CompactHashIndex` with the fingerprint table removed, and the `Option` with it. The minimal
perfect hash alone maps a key's 64-bit hash to a slot in `[0, n)`; nothing stored can say whether
the key was one of the build's, so `id` returns a `u32` and the contract is exactly what a perfect
hash offers: a member's id, and for any other string some id below `n`. It is a separate type
rather than `fingerprint_bits = 0` because a membership check that always says yes would be a
signature that lies, and because the hot path is then one call with no compare behind it — the
`id_unchecked` of the other two hash indexes as the only method. Size is the perfect hash and a
36-byte header: **0.24 B/key** on real words, a fifth of the smallest fingerprinted index and a
tenth of any trie, flat in `n`. The serialised blob is `[magic "BCL3"][n][mph length][side_len]
[payload][check][MPH blob][side]`, the `CompactHashIndex` layout without its fingerprint section,
under the same 64-bit hash collision rule: keys sharing a hash resolve through the side table on
their full second hash, exact for members. There is no `load_mmap`: the blob is the perfect hash,
which every loader reads into memory whichever way it is opened, so there is nothing to borrow.

## `DictIndex`

The sorted keys front-coded in blocks, so that an id is a rank and a rank is a place. A block of
`block` keys (256 by default, `1..=1024`) stores its first key whole and every other as the length
of the prefix it shares with its predecessor and the suffix after it.

**The headers are one stream a shard wide, not a byte an entry.** `BDX2` spent a byte on each
`(lcp, len)` pair, four bits each, and two varints on every pair that did not fit; the distribution
inside a single shard is far narrower than that byte. A run is coded either as a frame of reference
— `min lcp`, `min len` and a width for each, all-ones escaping to the varints at the head of that
entry's suffix — or against a learned table of the `2^w - 1` costliest pairs at one to ten bits
each. Which of the two wins is a property of the shard, not of the format, so one byte a group
picks it from every run of that shard at once. That is why a shard is collected before any of it is
written: the code cannot be chosen from a block. At block 1024 the A-B that justified it read paths
14.34 → 12.46 bytes a key, urls 11.11 → 9.28 and dna 7.62 → 7.27 — the codec's own share, measured
when it landed, not the format's current size; the sweep in `docs/benchmarks.md` has that.

The suffix goes under a static symbol table in the manner of FSST (Boncz, Neumann and Leis, VLDB
2020): up to 255 symbols of one to eight bytes, one-byte codes, an escape for what no symbol covers, trained in four rounds of
parse-and-count over a sample of the index's own suffixes and stored in the blob, about a
kilobyte. **One table covers a shard of 65 536 keys**, not the whole index: a shard is a whole
number of blocks, each table is trained on 10 000 pieces sampled inside its own shard, the tables
train in parallel, and a lookup divides the block number by the shard to pick one. The suffixes of
a million paths under `/usr/share` and of a million under `/home` are different languages, and one
table over both is a compromise — a table a shard is worth 1.25 bytes a key on a path list, 0.23 on
ten million article titles and 0.01 on the dictionary, against 0.015 for the tables themselves. The codec is the crate's own — 300 lines, the reference's encoder shape with two long symbols a hash slot, decode at
parity with `fsst-rs`, which would have raised the MSRV — its serialised table is its own as well,
so a `BDX3` neither reads nor writes a reference FSST table — and the training is deterministic, so a
blob is a function of its keys like every other.

**A shard whose alphabet is narrow skips the symbols.** A symbol table spends eight bits on a code
and earns them back by naming runs of bytes; on a shard drawn from four characters, or sixteen, or
sixty-four, that is the wrong trade twice over — two bits already meet the order-0 bound, and no run
of bases is frequent enough to pay for a symbol. Each shard prices a fixed-width code of its own
alphabet, one to eight bits, against its table on its own bytes — the suffixes and the headers they
imply, since a packed `len` counts codes where a symbol-coded one counts bytes — and takes the
winner, so a blob holding both shapes gets both. The codes of a run are continuous: an entry's
suffix starts where the one before it ended, mid-byte, and padding each to a byte instead costs 0.32
bytes a key on DNA, which is the whole margin. When it landed, at block 256: dna 7.36 → 4.34 bytes a key, opaque
13.24 → 10.36, numeric 1.39 → 0.98. `uuid` keeps its tables — seventeen characters do not fit a
nibble — and is unchanged.

**What the whole blob repeats is named once.** Front coding takes the head a key shares with the key
before it; what is left still repeats across blocks — `/index.html`, `.example.com/`, ` - Wikipedia`
— and no symbol reaches past eight bytes. A dictionary of such spans is mined over the blob's own
suffixes and stored once, and a shard that buys it gives up symbols for phrase codes: a split at `s`
symbols leaves `255 - s` byte codes, each naming 256 phrases in one further byte or 65 536 in two,
with 255 still the escape. A suffix is parsed by dynamic programming in one backward pass over the
cheapest coding in bits — a symbol eight, an escaped byte sixteen, a phrase eight times the bytes
its id takes — and the miner is three rounds of that parse and a count of windows of up to three
adjacent tokens covering three to thirty-two bytes, keeping only candidates whose gain clears six
times what they cost to store. Mining stops after the first round unless one of three sampled
shards would take a split by 3 % on its own bytes: what the miner ranks is what coding a span once
would save, and what decides the format is whether a shard would rather spend those byte codes on
symbols — on a million opaque keys 40 000 spans clear the first bar and no shard takes one. Each
shard then decides for itself and has its table retrained on the spans its phrases did not cover,
and a blob no shard bought stores no dictionary. When it landed, at block 1024 over a million keys: urls 9.26 →
7.27 bytes a key, English titles 9.08 → 7.21, paths 12.48 → 9.32; dna, opaque and numeric buy
nothing.

**A block is not what a lookup scans.** It is cut into microblocks of `micro` keys — the smallest
divisor of `block` from its square root up, kept between 16 and 32, so 16 at the default and at
every power of two from 32 to 256, and 32 at 512 and 1024 — and
the first key of every microblock after the block's own head is a **restart**: front-coded against
the restart before it, not against the key before it. A block's data is its restart run, one header byte a restart and then
their suffixes, followed by each microblock's run in the same shape. A lookup walks the restarts to
the one microblock that can hold the probe and scans only that — `block / micro + micro − 2`
entries, 30 at the default where one level scanned 255. The square root of the block minimises
that count. `BDX2` took the largest divisor at or below 32 instead: a restart entry costs about four
ordinary ones, its suffix being coded against a key a microblock away, and with a header a nibble
32 measured level with 16 on `id` and 0.08 B/key smaller. A coded header is not a nibble, and when
the rule changed (`a03a167`) 16 was faster than 32 at block 256 on all twelve corpora measured, `id`
by 1–10 % and `key` by 2–19 %, for 1–4 % more bytes. The floor of 16 keeps a block of 32 below
`BDX2`'s size, which the square root's 8 would have taken it past. What the block sets is how many keys share a stored head, a sample and two offsets, which is the per-key
metadata; it is now free to grow without the scan growing with it, and that is the whole point,
because the two were one number before. A divisor keeps every microblock of a block full but the
last, which is what makes a restart's rank `j · micro` rather than a running sum. A block of 16 or
fewer, or a prime one, is a single microblock — the layout of one level, and such a blob stores no
microblock starts, since the one microblock starts where the block does.

Beside the blocks sit four flat arrays: an eight-byte sample of each head in byte order (`u64`),
taken at `g` — the bytes every head in the blob shares, two bytes of header and none per block —
because a million URLs all begin `https://example.com/` and the sample would otherwise be the same
word for 3 899 of 3 907 blocks, leaving the binary search that opens every lookup with nothing to
say. Measured there: 165 samples duplicate their neighbour against 3 899, a probe's run of candidate
blocks is 2.02 against 3 271, and an `id` compares 1.13 heads against 11.54. Sorting is unchanged,
since every head shares those bytes; a probe that does not share them cannot be placed by the
samples at all and does not need to be — it is below every head or above every one, and the routing
answers with that boundary rather than a search. Then come the arrays saying where each head ends,
where each block's restart run starts, and where each microblock's entries start. The last three are not one word an entry. The two block-level ones only ever grow, so each keeps
one `u64` base every 64 entries and a delta of the width the corpus asks for — ten and sixteen bits
on the dictionary at the default block, 3.5 bytes a block against the eight the sample spends. The
microblock starts keep **no base at all**: each is an offset inside its own block, and the block's
start is a word the lookup reads before it needs them, so a base of their own would be a load and a
bit an entry for nothing. Eleven bits there, 1.375 bytes a microblock. The three together are
**0.0997 bytes a key and 3.8 % of the blob**, where the block the default used to be spent 0.348
and 11 %; and it is also why none of the three has a four-gigabyte ceiling — the two bases are full
words, and a microblock start is measured from one of them. A head, a restart run or a microblock is
read as the span between two entries, and neighbours share the word their deltas are cut from, and a
base where there is one, so the pair costs what one entry costs.

**A run's headers come first and its suffixes after**, rather than each header before its own
suffix — and since `BDX3` the headers of a whole shard are one stream of their own, ahead of every
suffix in it. The split is worth its bookkeeping because a scan rules most entries out by the
shared-prefix length alone, which lives in the header: 127 headers are two cache lines here and were
spread over the seven of a 128-key block before. Measured on the dictionary when the split landed —
then still a byte an entry, so the file was byte for byte the same length — `id` fell 9 % at 128
keys a block and 15 % at 256, with `key_into` unchanged.

`id` is a binary search over the samples — a flat array, eight bytes a block, built at load — then over the
heads of the few blocks whose sample equals the probe's, if any does, then the block's restarts and one of its
microblocks, neither decoding anything: an entry's stored suffix is compared against the probe
symbol by symbol, eight bytes at a time, and the shared-prefix length alone decides most entries —
shorter than what the probe has matched so far means the entry is past the probe, longer means it is
still below with nothing new matched. A restart run and a microblock are the same walk under the
same rule, which is why one function scans both. `key(id)` is two climbs from the head of block
`id / block`: over the restarts to the microblock the rank falls in, then over that microblock's
entries to the rank. A climb takes the entries whose shared-prefix length strictly increases — an
entry whose prefix is at least a later entry's writes nothing that survives, so a monotonic stack
over the headers finds the few that do — and decodes only those, one eight-byte store per code, into
a string the caller can keep (`key_into`). Past a staircase 32 deep a climb stops tracking it and
decodes every entry, which is slower and not wrong. On the dictionary at `block = 256`:
**2.62 B/key** (`StringIndex` 5.95), `id` 280–293 ns against 168–181, `key_into` 194–195 against
`key`'s 263–265; 128 and 512 give 2.65 and 2.51 B/key at 260–273 and 313–320 ns, and 1024 gives
2.50 at 342–355. Against one level at the same size, measured on 2026-09-12, the reverse lookup halves and `id` does not move:
244–246 ns and 392–399 for 2.819 B/key, where one level at 128 keys a block stored 2.827 for
460–464 and 393. The one-level format still reaches further down — 2.701 at 1024 keys a block —
but pays 3 190 ns of `key_into` and 984 of `id` for it, which is the trade the second level
removes.

**Restart words, when asked for (4.4).** Past its block, a lookup spends most of its time walking
the restart run, and `route_microblocks()` swaps that walk for a comparison of words. For each
block it derives `o`, the bytes every restart shares with the block's head — the least
shared-prefix length among the restart headers — and each restart's eight bytes past `o`,
big-endian and zero-padded, the way a sample is taken past `g`. A probe that shares fewer than `o`
bytes with the head is above every restart, so it falls in the last microblock. Otherwise the words
below the probe's own eight bytes at `o` count its microblock, without a branch, and the bytes it
shares with the word below give the prefix that microblock's scan starts from. Two cases go back to
the walk: a word equal to the probe's, which eight bytes do not order, and a probe that shares the
trailing zero bytes of the word below, which may be padding past a short restart rather than bytes
of it. At a million keys and block 256 the words settle 77–94 % of lookups on twelve corpora and
16 % on `paths`, whose restarts tie in the eight bytes past `o`. A routed lookup runs 21–34 % fewer
instructions than an unrouted one, and 1 % fewer on `paths`. Timed against the same index unrouted,
in one process and in two builds of the harness
([`bench/results/id-ab-2026-09-24-arz-0216b39.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/id-ab-2026-09-24-arz-0216b39.txt)),
`id` takes 19–31 % less time on the twelve at a million keys and 13–22 % on six corpora at ten
million; `paths` does not move. At 32 keys a block the restart run is a single restart, and the
words saved at most 15 % — and cost `numeric` at ten million 3–10 %. The frontier's separate passes
on 2026-11-05 read 15–32 % on the twelve, 4 % on `paths` and 12–22 % at ten million; at 32 keys a
block, from 15 % saved on `numeric` to none on `opaque` at ten million.

It is a method rather than the default because it is paid for twice. The words take `8 / micro`
bytes a key — 0.5 at the default block, 0.25 at 1024 — in memory and in no blob. The size in every
table here is the blob's, which is what a load holds. Routed, the default block would give up the
size lead over MARISA at its smallest on seven of the thirteen corpora at a million keys: `words`,
`domains`, `idents`, `pypi`, `titles-en`, `titles-zh` and `urls`, where its margin is 0.08–0.39 B/key;
it does not hold that lead on `paths` even unrouted. Block 1024 would give it up on `idents`, by
0.006 B/key, and holds it on `paths` only with labels. And
deriving the words decodes the start of every restart run, some fifteen instructions a key.
`load_mmap` touches a page only when a query needs it; after routing, the whole file has been read.

Where the lookup spends that time was measured two ways in one process on an idle machine
([`bench/results/dict-routing-2026-09-13-arz-dab25e3.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/dict-routing-2026-09-13-arz-dab25e3.txt)):
by timing the routing itself — the sample search and the head boundary, on the code `locate` runs —
and by timing an `id` handed the block it must search. On the dictionary at `block = 256` the two
agree, 45.1 ns directly against 44.2 by difference, of a 273 ns lookup; on ten million titles the
routing is 85.1 ns of 615 directly and 137 by difference, the gap being the cache the two halves
take from each other once the index is past the last level of it. **So the routing is a sixth of a
lookup and the in-block scan is the rest** — 37.1 ns of it the two binary searches over the
samples, 48 the head boundary. A sparser probe stream moves the second and not the first: at 20 000
probes rather than two million the head boundary nearly doubles, the heads and the block starts no
longer staying resident between lookups, while the sample search does not move.

Since 4.3.3 a lookup pays the head boundary only where the samples leave it open. A block whose
sample is below the probe's has its head below the probe, and one whose sample is above has its head
above, so only a run of blocks sharing the probe's sample leaves heads to compare; every lookup had
also compared the head of the block before that run — one more dependent load and a `memcmp`, for a
block the samples had already chosen. Few probes land in a run: from 0.4 % on numeric keys, opaque
ids and UUIDs, where only a probe that is itself a block's head does, to 12.4 % on URLs. Paths are
the exception, and the gap `g` leaves open: every path shares one byte, past which the samples tie
3 899 blocks of 3 907, as the URLs' did before `g` — so every path lands in a run and is routed by
the heads alone. Against 4.3.2 in one process, in two builds of the harness
([`bench/results/id-ab-2026-09-24-arz-af19cb7.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/id-ab-2026-09-24-arz-af19cb7.txt)),
`id` is 2.7–5.5 % faster on eight of the eleven corpora that take no code, 0.9–4.3 % on identifiers
and UUIDs, and level on paths.

Since 4.4.1 a run of tied samples has a trie of its own (`src/ties.rs`), derived at load and held in
no blob. Its root splits the run's heads by their eight-byte word past the prefix they all share; a
sub-run that ties again becomes a node split the same way past its own, longer prefix, down to one
block an edge or 32 levels. One more sample level would not have done it: paths nest a directory at
a time, and a second word past the run's prefix still leaves 3 784 of the 3 907 blocks tied. On
paths at the default block the trie is 1 136 nodes and 5 035 edges, nine levels at the deepest and
4.7 on the average probe. The descent reads only the probe and the trie, taking at each node the
probe's word at the node's prefix without asking whether the probe shares that prefix — it is asked
once, against the one head the descent arrives at. A probe that shares the deepest prefix on its
path shares every prefix above it, and the edges placed it; one that does not left the trie at the
first node whose prefix it does not share, and lies below or above every block under that node, as
it lies below or above the head it was compared with. So a lookup compares one head where it
compared eleven, and hands that compare to the block's scan: 16.3 % fewer instructions a member `id`
at the default block and 10.8 % at 1024, and 8 % less time at both, against 4.4.0 in one process
([`bench/results/id-ab-2026-09-24-arz-b362f43.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/id-ab-2026-09-24-arz-b362f43.txt)).
The rest of a paths lookup is the scan — 62 % of its instructions — which the trie does not touch.
What the trie costs is a load's: a mapped load of paths takes 175 µs at the default block
([`docnums-2026-11-05-arz-ea82db8.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/docnums-2026-11-05-arz-ea82db8.txt), on `performance`),
where the A/B above, on `powersave`, read 238 against 130 without the trie, and holds 0.10 bytes a
key more.

That split is the other half of the block ladder: a larger block spends less on the search and more
on the scan, one for one, so past a million keys `id` barely moves across the ladder while on the
dictionary it rises steadily. Neither half of the routing is collected by a better structure over
the samples. A summary level removes no cold miss — 312 KB of samples at ten million is L2-resident,
so what it removes are hits — and an A-B of exactly that landed inside the control's own drift. A
cache-line-wide tree of eight-`u64` nodes, five levels where the binary search takes fifteen steps,
is **43 % slower** than the two `partition_point`s it replaces, and 16 % slower with AVX2 nodes:
the first eight steps of a binary search re-read the same 2 KB for every probe, `partition_point`
selects branchlessly, and its two searches are independent chains where a descent is strictly
serial.

The serialised blob is a 72-byte header — `[magic "BDX3"][n][block][head bytes][data bytes]
[codec bytes][payload][offset widths][micro][shard][header-code bytes][g][dictionary bytes]
[character-code bytes][check]` — then the heads, the packed head ends, the block data, the suffix
codecs, the header codes, the phrase dictionary, the packed block starts, the packed microblock
starts and, in a `BDX4` blob, the character code (below); the loader
checks every length, both checksums, the codecs, the dictionary and the arrays' order before
anything is trusted, and the block data — bounded on every read rather than validated up front — is
what the fuzz target queries after loading. Everything from the codecs on comes after the data
because nothing decides it until the data is encoded: which codec each shard settled on, which code
its headers took, whether any shard bought the dictionary, and how wide the two start arrays are.
That is what lets a streamed build write every section once and in order. One delta width serves a
whole array, and a width per superblock was measured rather than assumed: over thirteen corpora at three
blocks each it is worth at best **0.10 % of the blob** (`pypi` at 32 keys a block), and it is
*negative* on six of the thirteen, the table of widths costing about what the narrowing saves. A
third of the arrays clear the obvious gate — 5 % of their superblocks could drop two bits or more —
and they are the block-level arrays, which have between two and fifty superblocks in the first
place; `micro_offsets`, thirty times as many entries, cleared it twice in twenty-six, microblock
spans being uniform by construction, and it has no superblocks left to narrow. The distribution says
yes and the bytes say no. `load_mmap` borrows
every section; the per-block samples that two binary searches read on every lookup (below) are not
a section at all — a sample is eight bytes of a head, and the load reads them out of the heads
rather than out of a copy the blob carried, which is eight bytes a block off every blob for a load
and a lookup that did not move (2.666 bytes a key to 2.635 on words at the default block, 1.131 to
1.068 on a million numeric keys at 128);
there are no automata, so a fuzzy question is `StringIndex`'s — but prefix and range are not
automaton questions here, they are two `lower_bound`s and a walk, and this index answers them
itself: `prefix_id_range` costs two order lookups whatever the number of matches.

**Keys mostly outside ASCII are respelled before any of that.** UTF-8 spends three bytes on a
Chinese character and two on a Cyrillic letter, and a symbol table wins back only part of it: a
Chinese key of three characters still reaches it as nine bytes, and a Russian title spends a byte on
every letter that says only which half of the Cyrillic block the letter is in. A build counts the
characters its keys hold and may respell every key in a code fitted to them: the most frequent
characters a byte each, the rest two, a lead byte naming a page of them and a second byte the
character's place in it. The codewords ascend with the characters, and a lead says on its own
whether a second byte follows, so coded keys sort exactly as the keys do: ids stay ranks, a prefix
of a key is a prefix of its code, and a probe spelled the same way is compared byte for byte by a
codec that did not change. A query holding a character the code does not spell is no key and still
has a place in the order, which the first codeword above the missing character marks. Every byte of
the code stays below `0x80` wherever the alphabet fits 128 pages of 128, and that is half of what it
buys: a shard whose suffixes use no high byte is stored at seven bits a byte by the packed codec,
which on jieba's lexicon is 6 of the 17 points the code takes off. Past that, ASCII stays itself and
up to 32 768 other characters take leads from `0x80`.

The code is kept where it pays, decided on counts rather than on a trial build. The keys have to come
out a tenth smaller, table included, which no corpus mostly in ASCII comes near. And a twentieth of
what the code saves has to cover its table, because the dictionary's own codec takes out much of the
same redundancy: of what the code saved on jieba's lexicon, Chinese titles and Russian ones, 22, 11
and 5 % was still saved in the blob. Characters with a byte of their own are kept only where together
they are a tenth of what is written. Below that a single saves little and costs the headers their
regularity — a Chinese key under pages alone is two bytes a character, so every shared prefix and
suffix length is even, and the twenty singles jieba's lexicon could afford took it from 16.8 %
smaller to 15.3 — while Russian titles, whose letters are 96 % of what they write, are 10.5 %
smaller with them and 2.2 % *larger* without. At the default block the lexicon goes from 3.653 to
3.040 bytes a key, a million Chinese titles from 6.270 to 5.851 and a million Russian ones from
7.664 to 6.862; English titles, words, paths, PyPI names, URLs, identifiers and domains keep their
blob byte for byte. The second bar is conservative where the table is a large share of the keys:
three thousand random keys over two thousand ideographs would have come out 4.1 % smaller coded, and
are kept in UTF-8. What the code costs is time where it is taken — a query is spelled before the
search, a key decoded after it is read. Spelling is one read a character below U+0800 and two above
it. Decoding is two reads and a four-byte store a codeword, out of a table of the 256 values a
codeword's first byte can take and one of every character's UTF-8, and what it writes is whole
characters, which need no second check. Measured against 4.2.0 in one process, in two builds of the
harness, `key_into` reads as fast as it did — 2.5–3.3 % faster on the Russian titles, within 2 % on
the Chinese ones, level on the lexicon. 4.3.0, whose decoder found each codeword's lead among the
leads and checked the key again, was up to 23 % slower on `key_into` and 13 % on `id`. A blob that
takes no code reads within 2 % of 4.2.

`id` hides the spelling where it can. Counted per query on the Chinese titles, the search in code
costs fewer cycles than 4.2's search in UTF-8; what `id` paid over 4.2 was the spelling — 342
instructions, some 130 cycles — run before the first step of the search could issue. The code keeps
order, so the blocks a query falls between are the same whether the samples are taken from the
heads as coded or as decoded, and a coded blob's loader takes both. Where the decoded samples tie no
more blocks than the coded ones — on the Chinese titles 51 of 3 907 against 70, on the lexicon none
either way — `id` searches them with the query's own UTF-8 and spells it while that search waits on
its loads. The Russian titles tie 659 decoded against 161 coded, eight bytes of UTF-8 being four
letters, and keep the coded route. Against 4.2.0 in one process, in two builds of the harness
([`bench/results/id-ab-2026-09-24-arz-af19cb7.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/id-ab-2026-09-24-arz-af19cb7.txt)),
`id` is level on the Chinese titles (−0.5 and +0.3 %, where 4.3.2 was 6 % slower), 0.8–2.7 % slower
on the Russian ones and 7–8 % faster on the lexicon. The batch does not hide it: `ids_of` is
2.8–4.5 % slower than 4.2.0 on the Chinese titles and 1.2–2.4 % on the Russian ones. On all three
corpora a batch is slower than a loop of `id` in every version measured — the index is in the
last-level cache and there is little wait to overlap — so the spelling has nothing to run beside.

A blob in a code is `BDX4`: `BDX3`'s layout with the code appended last and its length in four header
bytes `BDX3` reserved. A magic of its own rather than a flag in those bytes, because 4.2 did not read
them and would have compared an uncoded query against coded keys; a magic it does not know, it
refuses. The code is validated whole on load — its mode, its page widths, ascending scalar values and
nothing left over — and a stored key that does not decode ends a walk and fails `key`, as the
corrupted blob it is.

**Trie labels, where they pay (`BDX5`, read from 5.0).** What front coding leaves of a path is a run
of patricia-trie edge labels — directory and file names that recur under different parents — and
on a million paths the second and later occurrences of repeated labels are 49 % of every byte front
coding stores. A phrase reaches 32 bytes and only the spans the sampled miner sees often enough; a
label used two to nine times, or longer, is spelled by symbols at every occurrence. A labelled
build counts the edges of the keys' patricia trie (an edge ends where the next key leaves the path
of the key before it, so one stack of depths and that one key are all the walk holds), admits those
that pay — `count · (0.58 len − 2.5) > 0.6 len + 3`, five to 255 bytes, none a phrase already — and
names them past the phrases: an id from the phrase count on is a label, a shard names it with the
two- or three-byte reference a phrase takes, and the dynamic-programming parse takes a label
wherever it is cheapest, not only where the trie cuts. Since it does not cut where the trie does,
the count only admits a label: one parse of every entry counts what the coding really takes, and a
label is kept on the same inequality over that count. On a million paths a quarter of the admitted
labels fail it and 18 % are never taken, and dropping them takes 0.066 bytes a key off the file. The labels are stored once, as a nested
`BDX3` blob at 16 keys a block over each label reversed behind a tier byte: reversal makes labels
that end alike share the prefix the nested front coding takes out, and the tier puts the 16 384
most used first, so that they take the two-byte references (−0.099 B/key on paths against one
tier). A byte a label keeps its first byte beside the nested blob: an entry's suffix starts where
its key branches, so half the label compares a lookup makes on paths differ at the first byte, and
those need no decode. The dictionary section is the phrases behind their own `u32` length, then
`[nested bytes u32][nested blob][first bytes]`; the nested blob is read by the same loader as any
other, borrowed from a mapping, and must itself be `BDX3` — no code, no labels of its own.

A label is decoded through the nested index, so it costs what a nested `key` does, about a thousand
instructions. The labels a lookup reads most therefore do not stay there: they become phrases, flat
bytes and a direct offset, with no change to the format. What a label costs
to read is not what it is used. A token at depth `a` of an entry is read by the keys of the entry's
scope that share more than `a` bytes with it (a microblock's entry by that microblock, a restart by
its block), so a directory high in a block is read by every key below it: in a million lookups on a
million paths `/mutants.out/`, used 71 times, is read about 35 000 times, and `tests/`, used 5 627
times, about 1 900. The same parse sums those reads, and a label of up to 32 bytes goes flat where
they reach 16 for each byte it adds, `len + 2` against `0.6 len + 3`. That is 2 851 of the 39 703
labels on those paths; the 2 851 most read take 59 % of the reads, the 2 851 most used 19 %.

At block 1024 on a million paths, counted: a member `id` takes 5 847 instructions against `BDX3`'s
4 728 (+24 %) and `key_into` 6 628 against 4 699 (+41 %); on the suite's shorter paths +10 % and
+19 %, and on URLs, titles, identifiers, domains and package names +6–10 % and +9–16 %. Timed in
[the frontier](benchmarks.md#the-research-frontier-measured) at blocks 256 and 1024, `id` takes 15 %
longer on paths and 5–18 % longer on the other corpora that keep the labels, and the build takes
2.9–4.5× as long. Nested blocks
of 8 and 4, or labels stored unreversed, buy the same instructions for more bytes than a flat label
does; a table of decoded labels derived at load holds labels past 32 bytes too and reads about 6 %
cheaper, for four to five times the load instructions. So the labels are an opt-in of the build, and
a choice of the blob: the build that tries them runs beside the plain one and keeps the smaller,
byte for byte the plain blob where the labels lose. At block 1024: own paths 9.277 → 8.501 bytes a
key (MARISA's floor is 8.81), the suite's paths 6.511 → 6.111 when the labels landed, URLs 7.243 →
6.977, English titles 7.178 → 6.906 (10 M: 5.366 → 5.153), identifiers 5.055 → 4.877, domains 4.345 →
4.216, PyPI names 3.998 → 3.881; `words`, `dna`, `numeric`, `opaque` and `uuid` keep their blob, and a corpus spelled
in a character code takes no labels.

## `HashedDictIndex`

A `DictIndex` answers `id` by searching — the block samples, a walk of one block's restarts, a scan
of one microblock — and that is 2 500 to 3 300 instructions a lookup on the corpora it was counted
on, most of them the scan. A perfect hash answers the same question in about a hundred, but its
slot is not the rank, and the rank is what makes a dictionary's id worth having: the ids are the
order, so a range of keys is a range of ids. `HashedDictIndex` stores the rank at the slot. The
dictionary is kept whole; beside it sit a minimal perfect hash over the keys' 64-bit hashes and a
table of one value a slot, `⌈log2 n⌉ + fingerprint_bits` bits wide and bit-packed: the rank of the
slot's key above `fingerprint_bits` of its second hash. `id` is one hash, one perfect-hash lookup
and one read of the table, and does not touch the dictionary; the ordered queries go to the
dictionary, whose ids are the ranks the table holds.

The width is chosen at build, and it decides the contract. From one bit up the stored fingerprint is
compared and a non-member reads as present at `2^-fingerprint_bits` — `CompactHashIndex`'s rate,
for the same compare. At zero bits nothing is stored to compare, so `id` does not pretend: it is the
dictionary's own search, exact, and the hash path is `id_unchecked` alone, a member's rank and some
rank below `n` for anything else. Zero bits is also the smallest sidecar: 2.62 bytes a key on the
480 k-word dictionary — 19 bits of rank and two of perfect hash — 2.74 at a million keys and 3.24
at ten million, where a rank takes 24 bits; each eight fingerprint bits add a byte. A rank and its
fingerprint must fit the one 64-bit read a lookup makes, which is what caps `fingerprint_bits` at
32: with at most `u32::MAX` keys a rank takes at most 32.

The build walks the dictionary once in rank order, hashing every key, and holds 24 bytes a key while
it builds the perfect hash over the distinct hashes and writes each rank at its slot. Keys sharing a
64-bit hash follow the other hash indexes' rule: the lowest-ranked keeps the slot, the rest go to a
side table matched on the full second hash before the rank table is read, exact for members at any
width. The same dictionary and width give the same blob, byte for byte.

The serialised blob is a 48-byte header — `[magic "BHD2"][n][fingerprint_bits][dictionary bytes]
[mph bytes][side_len][payload][check]` — then the dictionary's `BDX3`, `BDX4` or `BDX5` blob unchanged, the MPH blob,
the rank table and the side table. Embedding the dictionary verbatim keeps one loader for it: the
region goes to `DictIndex`'s own, which checks it as it checks a standalone blob, and the pair is
refused if the dictionary's key count and the header's disagree. `load_mmap` borrows the
dictionary's sections and the rank table and reads the perfect hash and the side table into memory,
as the other hash indexes do. A crafted rank table can make `id` answer wrong, never past the end:
a rank at or above `n` is refused by `id` and clamped by `id_unchecked`.

## `DoubleArrayIndex`

A segmenter asks, at every character of a text, which keys start there. A transducer answers by
walking its automaton, and each step reads a node's header afresh — its state, the widths its
fields are packed in, a target and an output: `StringIndex` spends 581 instructions a character on
Chinese text, after 4.4.2's first-character table. A double array answers with one indexed load a
step: the child of the node at base `b` along label `x` is slot `b + x`, and the label the slot
holds says whether that child exists.

**A label is a character.** A byte-wise double array — darts-clone, cedar, yada — walks a Chinese
word of three characters in nine steps, each a load that can miss. Here the lexicon's characters are
numbered by frequency, 1 for the most frequent and ties by code point, so that the same keys always
number the same way. The label comes from a table of two bytes a code point, up to the largest the
lexicon uses in the Basic Multilingual Plane — 82 KB on jieba's lexicon — and for the rare
characters past it from a sorted side table, searched only when a text holds one. A character the
lexicon lacks has label 0, which no slot holds. Frequency order is what packs the rows: the common
characters are the low labels, so the rows under common prefixes crowd the low end and interlock.

**A slot is eight bytes, and a step reads nothing else:** the label (16 bits), whether a key ends
there, whether anything continues, the child row's base (23 bits) and the id of the key ending there
(23). Storing the id in the slot, rather than in an end slot at `base + 0` as darts-clone does,
saves a load a match: the prototype that had end slots spent 10 % more cycles in text order and
17 % more shuffled. A leaf needs no row. Bases are unique — no two rows share one — so a slot whose
label matches belongs to the row being walked, and the check is exact without storing the parent.

**Placement is the lowest fit, the widest rows first, inside a window once the holes are spoken
for.** The root sits at base 0; every other row goes to the lowest base that no row has and whose
slots are all free, rows with more children before rows with fewer. A row of several children
searched the whole occupied array for that base, and on a large alphabet the holes there suit
single children only: on 2^21 Chinese titles a row scanned 0.5–1 M slots before it fit, four times
as far as at 2^19, and the build's instructions a key grew 4.5× from 2^16 to 2^21. Such a row now
starts no lower than 2^16 slots — or four alphabets, if wider — under the highest slot taken, while
the free slots below the top are fewer than half the single-child rows still to place: those come
last and fill holes from the bottom, so a hole the window skips is filled anyway. Over 2^16 to 2^21
Chinese titles the build now holds 5 500–7 000 instructions a key; on a million of them it takes 69 %
fewer instructions, on package names 39 %, English words 11 %, and every other array measured
is 0.05–0.25 % smaller. An exact search that runs 2^20 slots past its start jumps to the window too,
which bounds what a row costs on chosen keys. jieba's lexicon, a small array over 12 045
characters, has more holes than single children for most of its build and keeps its size to the
byte, if not every base.

The search keeps the used slots and the taken bases as bitmaps, with a summary bit a word, and tests
64 candidate bases a word at once against each child, 32 words together as vector code. Relaxing the
fit everywhere — a start that only moves up, darts-clone's window of open blocks, or the window
above applied without the hole count — cost 9–70 % of the size on jieba's lexicon. What keeps the
search fast is a floor: a row fits at base `b` when `b` is untaken and every slot `b + c` is free,
and slots and bases are only ever taken, so the lowest slot the first child of a given set of labels
could take never moves down. Each search leaves that slot for its first label, its first two and all
of them, and the next row sharing one starts there. A small alphabet needs it: the free slots left
low in the array suit no label, and without floors every row rescanned them — a build over 480 k
English words took 16.6 s, and 0.5 with them, every row placed where it was before. 74 % of the
slots are used on jieba's lexicon, 98 % on English words
([`da-slots-2026-11-15-arz-a1d7cc9.json`](https://github.com/ilgrad/lexindex/blob/main/bench/results/da-slots-2026-11-15-arz-a1d7cc9.json)).

**The walks.** `for_each_common_prefix` decodes a character, reads its label and reads a slot, and
stops at the first mismatch or leaf. `for_each_occurrence` decodes the text once into labels — on the
stack up to 256 bytes of text — with a 0 at the end that stops every walk, then walks from each
position: 78 instructions a position against 113 for the prefix walk restarted at each. The empty
key has no slot, since it ends at the root; its id lives in the header, and the prefix walks report
it first. It is never an occurrence. `for_each_match` decodes the text the same way and walks only
from the starts it reaches: it keeps the last key on the walk whose end the boundary admits, and the
next start is that key's end, or the next character when there is none. A text that keeps almost
matching a long key walks the key's length from every character, so the worst case is the text's
length times the longest key's. The array has no failure links, so it is not an Aho-Corasick
automaton and does not carry that bound.

**The blob, and what a load checks.** A 64-byte header — `[magic "BDA1"][n][empty][slots][table]
[supp][max_label][payload][12 reserved bytes, zero][check]` — then the slots, the code table and the
supplementary characters. Sixty-four rather than the 52 the fields need, so that a slot never
straddles a cache line — a blob here starts on 16 bytes or better, a page when mapped — since a slot
split across two lines is two misses on a cold step. Every loader walks every slot. An empty slot
must be all zero; a key's id must be below `n`, and a slot where no key ends must carry no id; a
leaf must hold a key and base 0; every other row must fit, `base + max_label` inside the array. The
code table's labels must not pass `max_label`, and the supplementary characters must be ascending,
past the BMP and labelled `1..=max_label`. With that settled once, the walks read slots without a
bounds check, and a crafted blob answers wrong ids, never out-of-range ones. `from_bytes` and `load`
also check the payload hash, and `load_mmap` skips only that. On jieba's lexicon, 5.45 MB,
`load_mmap` takes 0.70 ms and `load` 2.03; darts-clone's `open`, which reads its file and checks
nothing, 0.81 ([the benchmarks](benchmarks.md#on-chinese-running-text-from-rust-and-from-python)).

It stores no key, so there is no `key(id)`, and no prefix enumeration or range: the ids are the
keys' ranks, so a `StringIndex` or `DictIndex` over the same keys spells them. A build is refused past
2²³ keys, 65 535 distinct characters or 2²³ slots — about four million Chinese words; a million
`word.word` pairs of English take 2.2 M. `plan` does not price it — its `Kind` gains variants only
at 5.0 — `Overlay` does not take it, its ids being ranks, and the C ABI leaves it out.

## `PerfectHashIndex`

A minimal perfect hash maps a *fixed* set of `n` distinct strings to distinct slots `[0, n)` with no
gaps and near-`O(1)` lookup in tiny space. lexindex builds the MPH itself (`src/mphf.rs`), keyed on
a **version-stable** 64-bit hash of each string (branch-free over three length
classes — four overlapping 4-byte loads to 16 bytes, the first and last sixteen to 32, 32-byte
blocks beyond — read into a 128-bit state by 64×64→128 multiplies left unfolded, and merged with the
length; 3.9 ns a dictionary word read in order in 4.0, against 7.3 for the hash 2.0–3.x shipped,
whose word loop and tail switch mispredicted on every length change, and not yet re-timed alone for
5.0's state, whose cost per lookup is [with the collisions it closes](#compacthashindex) — not
`std`'s `DefaultHasher`, which is not guaranteed stable and so cannot back a *serialised* MPH). A flat `slot → key` arena doubles as the membership check: an
MPH returns a slot for *any* input, so a query is a hit only if the stored key at that slot equals the
query. Two distinct keys colliding in the 64-bit hash cannot fail the build. The hash is
deterministic and unseeded (that is what makes the serialised MPH reloadable), so a retry could never
help — instead the MPH is built over one representative per distinct hash value and the colliding
leftovers get tail ids `[m, n)` served from a **side table** (`(hash, id)` pairs, sorted), consulted
only after the stored-key comparison has already missed. Members are still answered exactly — the
side probe compares stored keys — and an index without collisions skips the probe with one
predictable branch, so the hot path pays nothing. The birthday bound `n(n-1)/2^65` says how often the
table is even non-empty (computed exactly, Maxima and PARI/GP agreeing): **6.2×10⁻⁹** for the
479 823-word dictionary, **2.7×10⁻⁸** at 1 M keys, **2.7×10⁻⁶** at 10 M, **2.7×10⁻⁴** (1 in ~3 700)
at 100 M, and **~2.7%** at 1 G — almost always empty, and no longer a failure mode at any scale.
`CompactHashIndex` resolves collisions the same way, with the fingerprint standing in for the stored
key in the side probe.

`id_unchecked` skips the stored-key comparison — the fastest possible lookup, for a closed vocabulary
where membership is already guaranteed. The serialised blob is `[magic "BMP9"][n][mph length]
[side_len][payload][check][MPH blob][arena bytes][side]` — the payload hash covers everything after
the header and is verified on owned loads. The arena is `[n+1][tag][offsets][data]`, and the tag
names one of five encodings.

Addressing the keys was for a long time the largest part of this index. Before 0.5.0 every offset was
a `u64`: 8.0 of 17.6 bytes per key on the dictionary, to address a 4.9 MB arena. Choosing 4 or 8
bytes per arena took the whole structure to 13.62. Since 1.1 the offsets are **blocked**: 16 slots
share a `u32` base and carry one-byte *cumulative* offsets after it (tag `0x11`, 21 bytes per block),
so a key is `data[base + off[k] .. base + off[k + 1]]` — 1.31 bytes per key instead of 4, and the
whole index is **10.88 B/key**. A corpus whose 16-key runs do not fit in 255 bytes gets 256-slot
blocks with two-byte offsets (`0x12`, 2.02 B/key) — but a few long keys among short ones do not
decide the layout: since 2.0 a block whose keys outgrow its offsets keeps its place and stride,
stores all ones in its first offset (zero in every other block) with an index after it, and its
real offsets sit in an *overflow table* behind the data (tag bit `0x40`, 68 bytes per such block
plus an 8-byte trailer), so one 10 kB key among a million costs 76 bytes where it used to cost 0.7
bytes per key. Past 4 GiB of data the blocks keep their offsets and widen their bases to `u64`
(`0x31` / `0x32`, 1.56 / 2.04 B/key — the flat `u64` table that size took before 2.0 cost 8), and
only a handful of keys none of which any block holds keeps the flat table. The encoding is chosen
once at build time and recorded in the tag, so reading it is a branch that never changes for the
life of the index.

**Since 5.0 the keys can be stored overlapped** (tag `0x13`). `build` also prices a greedy shortest
common superstring of the keys: a key that occurs inside another costs no bytes, and two keys where
one ends as the other begins share the overlap. Each slot is then one packed entry —
`[fingerprint][length − min][start]`, least significant first, at most 57 bits so one unaligned
`u64` read holds it — and a length too long for its field escapes to an overflow table of
`(slot, length)` pairs behind the data (bit `0x40` again). `build` keeps whichever layout is
smaller, a tie going to the blocked one, so no key set grows; from 2¹⁹ keys it first asks whether
the merge can win at all, below. On the dictionary the index goes
10.88 → **9.25 B/key** (the arena 10.64 → 9.01). Over sixteen benchmark corpora the arena shrinks
by 46 % on numbers, 33 % on DNA, 13–15 % on words, Chinese words, identifiers and package names,
11 % on Russian titles, 9–10 % on hex keys and UUIDs, and 0.1–5 % on other titles; at a million keys
it would grow on URLs, domains and paths, which keep the blocked layout. That is a statement about
the scale: URLs at ten million merge, the arena 3.2 % smaller, since the keys that are a prefix of
another alone pay for it there. An entry is 23–32 bits where a blocked
layout spends 10.5 (`0x11`) or 16.2 (`0x12`), so it pays only where the keys overlap. A key is
still one slice of the data, so `key(id)` stays a zero-copy `&str` and membership one comparison.

The merge runs on an Aho–Corasick automaton over the sorted keys, built level by level with each
node's children a sorted run: `O(N log σ)` for `N` key bytes. A key inside another ends at a node
some failure link points to, or is a prefix of the next key in order. The rest are chained by decreasing overlap — Ukkonen's
greedy, each depth's keys in slot order taking the smallest free key in byte order under their
node — and the chains are written in their heads' slot order: `O(N + n log n)` in all, and
deterministic, so the blob is reproducible like every other. The nodes are laid down in one pass
over the keys, cut into runs that each number their own range of every level; the failure links,
reads that miss the cache once the automaton outgrows it, read only the levels above their own, so
each level is linked on every thread; the keys inside others are found on every thread, the lowest
node any thread sees for a key winning; and the chains are walked and written on every thread, cut
by their bytes. Serving the overlaps, in the order the ties fix, runs on one thread, and so does
building the lists it serves from — all to the same bytes on any number of threads. The automaton
is 9 bytes a node, at most one node a key byte (0.26–0.55 measured), plus a few dozen bytes a key,
all freed before the arena is laid out; past 2³² nodes the merge is not attempted. Walking a failure
link is a bisection at every node on the way down, and most walks end near the root, so the top levels
hold one row of 256 steps a node, at most 4 MiB and a byte a node, gone once the links are. Keys all of
one length have none inside another to look for. Together that took 3–16 % of a build's instructions on
fourteen of eighteen corpora and 23 % on UUIDs, and moved the three of short keys under 2 %
(`bench/results/step-table-counts-2026-11-01-arz-64e5419.txt`), counted and not yet timed.

The merge lets go of what it no longer reads as it goes. Only a link reads a label; the chains read
links and child runs no deeper than the deepest overlap a key starts at, which on most corpora leaves
a small part of the trie; and writing reads none of it, with the superstring moving back inside its
own allocation to make room for the entries. Peak fell 0.2–24.2 % on fifteen corpora, and what is
left of it is the three arrays while the links are found, 9 bytes a node.

The merge is 55–89 % of a build's instructions and its peak memory, and on URLs, domains and paths
it is then thrown away. So from 2¹⁹ keys it has to earn its place first. The saving comes in two
parts. Keys that are a proper prefix of the next are counted exactly, in one sorted pass. The rest,
keys inside others and overlaps, is read from merges of every 32nd, 16th and 8th slot, which the
perfect hash makes uniform draws, each a fraction of the merge's cost. That rest grows per key with
the draw, and the shape of the growth is the whole estimate: a saving between one pair of keys is
seen only when both are drawn, so linearly in the rate `r`, and one any of many keys can give — the
`.com` a thousand domains share — is there at any `r`. A line `A + B r` through the draws at 1/8 and
1/16 is on the mark for a mix of the two, and a saving that saturates with `r` keeps the true curve
below it. The estimate at `r = 1` is `R₈ + 14 (R₈ − R₁₆)`, with an eighth on top for a draw's noise.
If a merged arena that much smaller still does not beat the blocked one, the merge is left out. If a
draw alone reaches `5/9` of what the merge needs, it runs at once, so a corpus that wins usually pays
only for the 1/32 draw.

The wrong answers are not symmetric. A needless merge costs time and changes no byte. A merge left
out keeps the blocked arena where the merged one would be smaller: the arena 4.5 wrote, so nothing
grows, but the blob is larger than it had to be. On the eighteen corpora and their hash-uniform
subsets at 1/2 and 1/3, the estimate over what the merge needs reads at most 0.91 where the merge
loses and at least 2.12 where it wins, against a truth of 0.62 and 1.04 on the same runs. No blob
changes on any of them, plain or with fingerprints, nor on 90 key sets planted around the tie
(`bench/results/preflight-counts-2026-11-01-arz-fb09edc.txt`). What can fool it is a saving the draws
do not hold: of those planted sets, one would have left out a merge worth 0.5 %, its saving in a few
pairs of 2 KB keys that hold over a sixteenth of the bytes. So a set whose keys over 16 times the mean
length hold more than a sixteenth of its bytes is not asked about, nor is one under 2¹⁹ keys, where
the merge costs little and the draws read thin. That is a measured margin and not a bound: a key set
built knowing the slots can still hide a saving from the draws, and pay for it in its own blob.

No worst-case ratio is claimed for greedy here, but on these keys it can be bracketed: a
minimum-weight cycle cover of the keys' overlap graph is never longer than the shortest superstring
(Blum, Jiang, Li, Tromp and Yannakakis, 1994), and on the same sixteen corpora the merge comes
within 0.12 % of that cover — at most 0.11 % on Russian titles and 0.07 % on Chinese words, under
0.015 % on the rest — and equals it, so is the shortest, on eight.

The overlap would cost the loader its shortcut, and does not. A blocked arena's load checks that
its first and last offsets span the data and leaves the rest to the access that reads them. Merged
entries can point anywhere in the data, so their ends say nothing; the header names the data's
length instead, which the load checks against the section — what refuses a truncated file — and
each entry is checked where it is read, as under the blocked layouts: inside the data, and
validated as UTF-8 before it is handed out as a `&str`. So `load_mmap` stays `O(1)`, and a crafted
entry answers no key rather than being refused at load. The magic did not change for it: a reader
that knows no merged arena refuses one as an unknown offset encoding. `build_to_file` and an overlay's
`compact_to_file` hold no key set to merge and write the blocked layout. `plan` prices the arena
apart from the rest of the index, whose size is a line in `n`: the overlap grows with `n`, so it
reads the saving a key at the sample and at its bottom half and quarter by hash and carries it to
`n`, and lays the entries out as `MergedShape` would. On fourteen corpora its worst error against
the built blob is 2.9 %; the two-point line it replaced read a million identifiers 11.4 % high and
the dictionary at 9.67 B/key against 9.25 built (9.27 now).

`build_with_fingerprints` sets bit `0x80` of the tag and stores one byte per slot behind the offsets —
a fingerprint from the second hash, the one `CompactHashIndex` keeps — so a probe whose fingerprint
does not match stops at the block and never reads the key. A lookup of an absent key is then one cache
miss instead of two: on the dictionary, then in this layout, 166 → 74 ns, a member 163 → 171, the
index 10.90 → 11.90 B/key, the ids unchanged because the perfect hash is. The dictionary now takes
the overlapped layout, with its fingerprints in a row of their own, and reads 39 → 30 ns, a member
46 → 50, 9.25 → 10.25 B/key
([measured](benchmarks.md#a-fingerprinted-perfecthashindex-on-mostly-absent-keys)). The bytes follow the offsets rather than interleave with
them: an interleaved row pushed the offset pair up to 36 bytes from the base instead of 20, and the
extra line splits cost a member probe 6 ns against 3 for this layout. The tag alone would
already stop a reader from before 2.0, as an unknown arena encoding.

**Sorted ids and an own hash: `BMPA` (5.2).** A build with `PerfectHashOptions` writes a second
revision beside `BMP9`, whose 40-byte header adds a flags byte and a rank width to `BMP9`'s: flag 1
keys the index on its own hash, flag 2 numbers the keys by rank, flag 4 keeps the table from rank to
slot after the arena, `[MPH][arena][table][side]`. A blob sets flag 1 or 2, sets 4 only with 2, and
names the rank width the key count needs; anything else is refused at load. With sorted ids a
blocked arena stores each key's rank in the fewest whole bytes that hold `n − 1`, in front of the
key's bytes, and its offsets count the key bytes alone, so slot `i`'s key starts `w · (i + 1)` past
its span and a one-byte block still fits; a merged entry gains a `⌈log₂ n⌉`-bit field beside its
start and length. `id` compares the key it lands on, as it always has, and reads the rank beside it:
in the merged entry it has already loaded, or in the bytes just in front of the key it has just
compared. At a million keys that is 2.5 bytes a key in a merged arena and 3 in a blocked one, and
the table `⌈log₂ n⌉` bits a key, 2.5 bytes (counted, ten corpora). Neither is checked at load, which
would read every rank and every entry and so every page `load_mmap` leaves unread: a rank of `n`
or more is no answer, and a table entry reaches a key only through the arena's own check that its
slot is below `n`, so a crafted blob answers wrong ids, never ids out of range. The file build
cannot rank keys it never holds, so it takes a source in strictly increasing order, writes each
rank as the key arrives, and fills the table in that order.

The own hash is 5.0's round up to 16 bytes and 4.x's folded products above, 167.7 / 176.0
instructions a hit on UUIDs / URLs against 182.9 / 191.4 for the shared one (counted). Above 96
bytes a key can be chosen to share all 128 bits of it with any number of others. The index does not
need those bits to tell keys apart, since it compares the key: keys of one hash become a run in the
side table sorted by key, which a lookup bisects in at most `⌈log₂ run⌉ + 1` compares, and the
loader sorts a `BMPA` side table again so that the bisection holds on any blob. A test builds over
10⁴ such keys and answers every id within that bound.

`PerfectHashIndex` stores full keys (exact membership + `id → key`) where `CompactHashIndex` stores only
a fingerprint (probabilistic, no reverse); the two share the same version-stable slot hash, so choosing
between them is purely a size-vs-exactness trade, not a different lookup path.

**Ids are reproducible across builds.** The key hash is version-stable and construction is
deterministic, so the same key set gives the same ids and the same bytes. They remain *arbitrary* —
nothing about a key predicts its id, and any change to the key set reshuffles all of them — so an id
written down outside the index must still be paired with the blob that produced it, not with a
promise that a rebuild will agree. `StringIndex` ids are the sorted rank and survive an unchanged
key set trivially, and so are the ids of a `PerfectHashIndex` built with sorted ids.

**Blob portability.** Every field of every blob is written little-endian and read byte-wise, so a
blob moves between machines of any endianness or pointer width — and since 1.0 that includes 32-bit
ones, `wasm32` among them. What made `mph` 64-bit-only was first `ptr_hash`'s `sucds`, which refuses
any other width, and then the MPH's own `u64 → usize` narrowings: the dependency left with the
backend, and every length a blob supplies is now converted with `try_from`, so a fabricated one fails
identically at either width instead of truncating at one of them. `StringIndex`'s blob is the `fst`,
whose encoding is little-endian by specification.

## `Overlay`

The indexes are build-once summaries: a transducer, front-coded blocks and a minimal perfect hash all
have to be rebuilt to admit one new key. An overlay keeps the base as it is, holds the keys added
after it in a map, and marks the ids retired from it in a bitset — so a catalog that mostly grows at
the edges is not rebuilt on every change. Removal is **by id, not by key**, which is what makes it
well defined over a probabilistic base: a tombstone is tested only after the base has already said
yes, so a `CompactHashIndex` false positive that lands on a tombstoned id reads as absent, which is
the contract that index already has.

The serialised blob is `[magic "OVL2"][base tag][base blob len][addition count][addition bytes]
[tombstone words][payload][check][base blob][additions][tombstone words]`. Every section length is in
the header, which is what lets the loader bound each region before reading a byte of it — and what
makes the payload hash checkable *before* any of the contents are trusted. Neither the live count nor
the live/dead split is stored; both are derived, so a blob cannot disagree with itself about how many
keys it holds. The base is embedded verbatim and validated by its own loader, so the overlay inherits
exactly its base's guarantees over that region and adds its own over the rest.

`OVL1`, which `0.12` wrote, is the one pre-1.0 format this version still reads. Nothing about it was
undecodable — it is the same three sections with the tombstone count in the body instead of the
header — so refusing it would have cost users a rebuild for nothing. What it cannot have is either
checksum: a flipped bit in an addition that stayed valid UTF-8 loaded as a different key, and one in
a tombstone word revived a removed id, silently. Saving a loaded `OVL1` writes `OVL2` and it gains
them; that is the whole migration.

## Zero-copy `load_mmap`

Every index but `ClosedHashIndex`, whose blob is the perfect hash and nothing to map, loads two ways. `load` reads the whole blob into memory; `load_mmap` memory-maps the
file and **borrows** the index from the mapped pages — no read, no copy — so load time is independent of
the index size and the OS shares the pages across processes. A merged `PerfectHashIndex` arena is
the exception: its load reads the entry table once to check it ([above](#perfecthashindex)).
Two shades of the mapping exist for files that were not carried by their author: `load_mmap_verified` is the same mapping with the
payload checksum `load` makes, one pass at load; `load_mmap_untrusted` (`StringIndex`) runs
`from_untrusted_bytes`'s validation over the mapping.

The mechanism is a single `SharedBytes` byte source: an owned `Arc<[u8]>` **or** an `Arc<memmap2::Mmap>`,
exposed as `AsRef<[u8]>` and `'static`. It backs the FST (`Map<SharedBytes>`), the fingerprint table and
the key arena, so `from_bytes` (owned) and `load_mmap` (mapped) share one code path with no
self-referential borrow and no `unsafe` beyond the single `Mmap::map`. Every field is read byte-wise
(`u64::from_le_bytes`, varints), so there is no alignment requirement — for `PerfectHashIndex` and
`CompactHashIndex`, `load_mmap` borrows the arena / fingerprint table (the bulk of the blob) zero-copy
and reads only the small MPH structure into memory. `DictIndex` is the same shape: the keys, the block
data and the three offset arrays are read where they lie, an array entry decoded where it is read, and
what the load reads is the header, the symbol tables and the heads, out of which it builds the
per-block samples — eight bytes a block, one byte per thirty-two keys at the default block, and not
a section of the blob. The samples are held rather than borrowed because two
binary searches over them open every lookup, and the only form of that search that keeps its steps
out of the branch predictor is the standard library's, which selects with `hint::select_unpredictable`
over a `u64` slice; a section of a blob is not aligned, and searching the bytes measured 110 ns against
26 for the pair. In place of the walk over the arrays that `load` makes, every access bounds what they
say, so a crafted file answers wrong, never out of bounds.

The samples are not all a load builds. A blob in a character code gets the code's tables and,
where they route better, the samples of its decoded heads; a run of blocks whose samples tie gets a
trie of their words ([described with the search](#dictindex)); and the symbol tables are decoded
rather than borrowed. Everything a mapped `DictIndex` holds on the heap came to 0.07–0.39 bytes a
key over nine corpora and blocks at 4.4.1
([`bench/results/resident-2026-09-24-arz-b362f43.txt`](https://github.com/ilgrad/lexindex/blob/main/bench/results/resident-2026-09-24-arz-b362f43.txt)):
0.07 on words and UUIDs, 0.16 on English titles and URLs, 0.32 on paths — of which the trie is 0.10
— and 0.28–0.39 on the three that take a code, 0.12–0.27 of it the code's tables. Those tables were
twice that at 4.4.0, when a load of jieba's lexicon held 3.69 bytes a key against marisa-trie's
3.58; it holds 3.39 now.

The one caveat is the usual mmap contract: the mapped file must not be mutated while an index
borrows it. That obligation is the caller's, so the `load_mmap` family are **`unsafe fn`s** on every
index that has them — `memmap2::Mmap::map` is `unsafe` for precisely this reason, and wrapping it in a
safe function would hide a precondition that a perfectly ordinary safe program (another handle
writing to the same path) can violate.

The load-time trust boundary is worth stating precisely. Against **accidental** corruption — a
truncated download, a flipped byte, a lost header field — every owned `load`/`from_bytes` fails
cleanly: `StringIndex` verifies the FST's stored checksum and spot-checks that its values are the
sorted ranks (first value 0, rank-walk to `n - 1`), and the perfect-hash indexes and `DictIndex` verify a
streaming hash of their whole payload plus a check over the header's framing fields, so a corrupted
blob of any of them is rejected rather than read. Against a **deliberately crafted** blob every
checksum involved is public and deterministic, so an attacker can recompute them — and since 1.0 that
no longer matters for soundness. The perfect-hash indexes validate structure, not just transport:
every array length is derived from the header and checked against the bytes present, side-table ids
are structurally required to be exactly the tail range `[m, n)`, and the MPH's own remap is checked
by value so it cannot point outside `[0, n)`. A crafted blob therefore answers *wrong*, never out of
bounds. `StringIndex` sits differently and worse: the FST checksum catches accidental corruption, and
`fst` documents that even invalid input cannot violate memory safety — but a crafted, re-checksummed
FST can panic. That is measured, not assumed: a libFuzzer target over `from_bytes` produced such
bytes in minutes, and the 111-byte specimen it could not shrink further is committed under
`tests/data/` with a test that it still panics. The `from_bytes` docstring used to promise the
checksum ruled that out; it no longer does. `from_untrusted_bytes` is the answer for a blob from a
stranger: it checks the transducer as a graph, in two sweeps over the nodes reachable from the root
— each transition must point strictly below the node that holds it, which is how `fst` lays nodes
out and what makes the sweeps terminate on bytes that were not laid out that way; every accepted
path must spell valid UTF-8, tracked as the set of decoder states each node is reachable in; and
the outputs must be ranks by construction, a final node carrying none and each transition carrying
the count of keys its node spells before it, with the root's count equal to the footer's length —
all inside a `catch_unwind` that turns the decoder's panic into an `IndexError`. Nothing streams
the keys, so the cost is the graph's and not the language's: `fst` can spell a billion strings in
896 bytes. The catch is load-bearing, not a backstop: a node cannot be checked without decoding
it, and the specimen above is rejected by the catch, not by the address check. It costs
36× the owned load (23.1 ms against 0.6 ms on 479 823 words), which
is the right price once and the wrong price every time. `load_mmap`
skips the payload checksum scan by design, trusting the mapped file outright to keep mapping time
independent of blob size — the structural checks still run.

That is what decides the signatures. `from_bytes` and `load` are **safe fns on every index**,
because none of them is unsound on any input. `load_mmap` stays an `unsafe fn` everywhere, for the
mapping obligation alone: the index borrows the pages, so a concurrent write to the file is undefined
behaviour and nothing in the library can check for it. Until 1.0 the two perfect-hash loaders were
`unsafe` as well, and that was not a gap waiting for more validation — `ptr_hash` read its pilot
table unchecked and the fields that would have bounded that read were private, so a downstream crate
could not check them at any price. Upstream agreed: `epserde` 0.13 made `deserialize_full` an
`unsafe fn`, and PtrHash declined a checked `try_index()` for the same reason. The fix was not more
checking but a different MPH.

## Choosing an index: `plan`

Seven structures with corpus-specific size curves is a table nobody can read an answer out of.
The spread between them on one corpus is larger than the spread of any one of them across corpora,
so the only honest recommendation is one computed on the keys in hand. `plan` does that, and the
question it had to answer first was how much of the answer can be *derived* rather than built.

Most of it. One walk over the sorted keys gives the count, the mean length, the mean shared prefix
with the previous key and the same for the keys 32 apart — which is exactly what a front-coded
block is paid in — and the trie-node count an fst is paid in. Both come out of the same identity:
with the keys sorted, the number of adjacent pairs sharing at least `d` bytes is `n − D(d)`, where
`D(d)` counts the distinct `d`-byte prefixes, so summing `1 − D(d)/n` over the depths gives the mean
adjacent prefix, and `Σ (len − lcp)` gives the nodes a trie needs. Nothing there is a sample.

The sort is not an extra cost: a plan is followed by a build, and the build needs the keys sorted
anyway, so the same copy serves both. That is what makes measuring the exact statistics affordable
and it is why the sketching route was dropped. A HyperLogLog per depth estimates `D(d)` without
sorting — 2^16 registers a depth hold `lcp₁` to ±1.3 % — but it never became cheaper than the sort it
replaced, and it has a sharp edge the sort does not: `d lcp₁ / d ln n = maxdepth − lcp₁`, which is 39
on the 480 k-word dictionary, so an approximate `n` moves the answer far more than an approximate
`D`. A second finding survived the experiment even though the route did not: the mean prefix shared
by keys `k` apart is linear in `ln k`, and a random 1-in-`step` sample reads that curve at
`k = step·e^{−γ}` rather than at `step` — the offset is the Euler–Mascheroni constant, and for pairs
`j` apart in the sample it is `ln step + ψ(j)`.

What no statistic gives is what a *compressor* will do: the ratio the FSST symbol table squeezes a
suffix into, the bytes an fst actually spends a key once it has merged what it can, and the
bits the perfect hash spends per key. Those are read off builds of two 100 000-key draws — one
uniform over the corpus, one of runs of consecutive keys — and below that size there is nothing to
model: the candidates are built and reported at what they weigh. Scored on 2026-11-02 against the built blob on
23 corpora of half a million to ten million keys, at the blocks then priced, 32, 256 and 1024, the
`DictIndex` estimate lands within **1.6 % median, 5.3 % at the 90th percentile and 8.3 % at worst**.

The two draws answer two different questions, and one draw answering both was the estimate's largest
error. What a suffix compresses to is a property of the whole key set, so the uniform draw reads it;
what a stored `(lcp, len)` pair costs is a property of the neighbours a key is coded against, and a
uniform draw puts those `n / 100 000` positions apart — it read a million decimal ids 0.51 bytes a
header where the blob spends 0.34. Both draws are decided by hash, so `plan_file` makes them over a
merged stream exactly as `plan` makes them over the sorted keys.

**The sample is built with the corpus's economics, not its own.** The miner admits a phrase on what
it saves over the whole blob against what storing it costs once, so a hundred thousand keys afford a
tenth of the dictionary a million do: built as an index of its own the sample read the suffix ratio
0.71 where the million-key blob spends 0.53 on article titles, and no slope fitted below the sample
reaches the corpus — the vocabulary is flat below a hundred thousand keys and falls convexly above
them. So the sample is mined at the corpus's key count and over every suffix it holds, which took a
million urls from 14 % high to 0.9 % low. That vocabulary is bought **once for the plan**, not once a
block and not once a draw: over eleven corpora the three priced blocks read the ratio within 0.4 % of
each other, mining at each of them was two thirds of what a plan spends, and it was also *less*
accurate — the smallest block's own draw reads the ratio 21 % high on decimal ids. What the whole
channel costs is a fixed 0.35 s and 44 MB a plan, whatever the corpus, so the ratio is worst on the
cheapest plan and disappears on the largest: 1.30× the wall time and 1.39× the peak on a million
urls, 1.22× and 1.62× on a million Chinese titles, 1.06× and 1.12× on ten million English ones, and
**no change either way** on the streamed 7 343 721-line path list, where the sort's own run budget
is already higher than the miner ever reaches.

The two places it does not hold are reported rather than papered over. `StringIndex` is looser —
3.0 % median, 7.6 % at the 90th percentile, 32 % on a corpus of file paths — because an fst merges
equal suffixes and how much it merges is a property of the whole key set, not of a sample of it: the
sample sees fewer sharable tails than the corpus has, so the estimate runs high exactly where the
corpus is most repetitive. And a corpus whose mean suffix is under two bytes — ten million decimal
numbers, the worst cell in the `DictIndex` score at 4.1 % high — is flagged, not quoted. So is a pair of
candidates within 1.3× of each other, which is inside what an estimate can separate. In both cases
the plan says to build both and measure, which is the same advice this document gives everywhere
else.

The score above predates the character code a build may spell a corpus in. A plan chooses the code
off both draws as a build chooses it off the corpus, spells the draws in it, and scales the corpus's
lengths and shared prefixes by what the spelling did to the draws; on jieba's lexicon, a million
Chinese titles and a million Russian ones the estimate then lands at +1.6 to +3.1 %, −3.2 to −3.9 %
and −0.3 to −0.6 % across the three priced blocks, where an estimate priced in UTF-8 would carry
what the code saves as its error.

## Versioning

Semantic versioning, with one qualification that matters more here than the API does: **a blob format
is part of the contract**. A version that refuses a format an earlier one wrote is a major release,
even when every public signature is unchanged — which is exactly what 1.0 is. `cargo semver-checks`
runs in CI and passed clean across that release, because nothing in the API shrank; it catches the
half of compatibility that lives in signatures, and the CHANGELOG's "Changed — breaking" section
catches the half that lives in bytes.

**A new format ships beside a reader for the old one.** 1.0 and 3.0 each refused what the previous
major wrote, and each cost every user of that format a rebuild. The rule from 3.0 on: a writer
change lands as a *minor* release whose loader still reads the format the previous one wrote, so
upgrading never fails on a file; dropping a reader is reserved for a major, and only once the
old blob can be turned back into the key list that rebuilds it. `BDX3` is the first format written
under it: it is a third smaller than `BDX2` on the corpora the dictionary is aimed at and shares no
section layout with it, so 4.0 refuses `BDX2` by name rather than carry a second reader. The way
back is that `BDX2` stores every key: 3.x answers `key(id)` over the whole blob, so a loop on the
installed 3.x writes the key list and 4.0 builds from it. `BDX4` (4.3) is the rule working as
meant: a new writer for the corpora a character code pays on, `BDX3` still written for every other
and read from every version that wrote one, and a reader older than 4.3 refusing the new magic
rather than misreading it. `lexindex dump` makes that loop a
subcommand, but it is 4.0's — 3.0.0 shipped `plan`, `build` and `inspect` only — so the rule buys
the *next* format change a one-liner, not this one. [Upgrading to 4.0](migration-4.md) is the
worked path.

**The key hash moved in 4.0 as well, and that is where the rule stops.** `BMP7`, `BCH7` and `BCL1`
are keyed on a hash this version no longer computes, so every id they would answer is wrong; all
three are refused by name. For `BMP7` the way back is the rule's — it stores its keys, so 3.x can
write them out and 4.0 can read them back — but `BCH7` and `BCL1` store no keys in any version, so
nothing can dump them and the way back is the corpus they were built from. The ids move either way:
a perfect hash's id is a slot, and both the hash and the seed geometry changed. A hash
change is a heavier break than a format change for exactly that reason, which is why it waits for a
major rather than riding one.

**The key hash moved again in 5.0, for the same reason a major is the only place it could.** `BMP8`,
`BCH8`, `BCL2` and `BHD1` are keyed on a hash up to 16 bytes one 64-bit product wide, and `5.0`
refuses all four by name; a blob read under the new hash would answer wrong ids. The rule holds
for the two with keys in them: **4.x's** `lexindex dump old.blob`, piped into 5.0's
`lexindex build - new.blob --index perfect` (or `--index hashed`, whose ranks stay; a perfect hash's
ids are slots, and move). 5.0's own `dump` refuses them with that sentence, since it would have to
read a format it refuses. `CompactHashIndex` and `ClosedHashIndex` store no keys in any version, so
**nothing converts them**: their users need the corpus they built from. Without it, the
only option left is to keep that blob on 4.x, with the double collisions 4.x allows. `MPH3` keeps
its number, as a table is keyed on the hashes it was handed, and `OVL2` keeps its own, as an overlay
over a 4.x base is refused with the base.

The minimum supported Rust version is the `rust-version` field in `Cargo.toml`, currently **1.85**,
and a CI job derives its toolchain from that field so the two cannot drift. Raising it is a minor
release, not a patch.

The C ABI has a number of its own, `LEXINDEX_ABI_VERSION`, because nothing like `cargo semver-checks`
watches a C header. Within a number the ABI is append-only, in its symbols and in the
`LexindexKind` values: a newer library serves an older header, whose caller meets a kind it does not
name only for a blob its own library refused. Removing or changing either bumps the number, which
is a major release of the crate. The header is generated from `src/capi.rs` by `cbindgen` and CI
regenerates it to compare, so the two cannot drift.

## Security

What is validated on load and what is merely trusted is spelled out per format above; the threat
model that ties it together — soundness versus correctness, why the checksums are integrity and not
authentication, and where the crate's `unsafe` lives — is [`SECURITY.md`](https://github.com/ilgrad/lexindex/blob/main/SECURITY.md).

## Blob compatibility

Every blob starts with a four-byte magic whose last character is the format version. A format change
bumps it, and the loader decides one of three things about the old one: read it, refuse it by name,
or — never — read it wrong.

| Magic | Written by | Structure | Older formats |
|---|---|---|---|
| `BIX4` | 1.0 | `StringIndex` | unchanged since 0.5; every published `BIX4` loads |
| `BMP9` | 5.0 | `PerfectHashIndex` | `BMP1`–`BMP8` **refused by name**; `BMP8` (4.x) names `lexindex dump \| lexindex build` |
| `BMPA` | 5.2 (written only by a build with options) | `PerfectHashIndex` with sorted ids or its own hash | none: `BMP9` plus a flags byte and a rank width; the 5.0 constructors keep writing `BMP9` |
| `BCH9` | 5.0 | `CompactHashIndex` | `BCH1`–`BCH8` **refused by name**; `BCH8` (4.x) stores no keys, so it names its corpus |
| `BCL3` | 5.0 | `ClosedHashIndex` | `BCL1` (2.0–3.x) and `BCL2` (4.x) **refused by name**; `BCL2` stores no keys, so it names its corpus |
| `BDX3` | 4.0 | `DictIndex` | `BDX1` (2.0) and `BDX2` (2.2–3.x) **refused by name** — `BDX1` had no microblocks and unpacked per-block arrays, `BDX2` a header byte an entry, one codec and no phrase dictionary |
| `BDX4` | 4.3 | `DictIndex` over keys spelled in a character code | none: `BDX3` plus the code; a build that takes no code writes `BDX3`, which 4.3 reads |
| `BDX5` | 5.0 (read; written only by the opt-in labelled build) | `DictIndex` whose dictionary names trie labels | none: `BDX3` plus a nested `BDX3` of labels; a build that keeps no nested labels writes `BDX3` |
| `BHD2` | 5.0 | `HashedDictIndex` | `BHD1` (4.1–4.x) **refused by name**, naming `lexindex dump \| lexindex build`; the dictionary inside it is a `BDX3`, `BDX4` or `BDX5` blob, read by `DictIndex`'s loader |
| `BDA1` | 4.5 | `DoubleArrayIndex` | none: the first |
| `OVL2` | 1.0 | `Overlay` | `OVL1` **read**; saving again writes `OVL2` |
| `MPH3` | 4.0 | the minimal perfect hash, inside `BMP9`, `BMPA`, `BCH9`, `BCL3` and `BHD2` | `MPH2` (1.1–3.0) **read**, inside those containers and standalone, under its own seed geometry; `MPH1` (1.0) **read** as a standalone blob |

**The policy is that a refusal must say which version wrote the file.** A blob refused on a bare "bad
magic" sends someone hunting for disk corruption when the file is intact and merely old, so all three
hash-index loaders carry the list of magics they used to write and answer with a sentence naming
`lexindex < 4.0` and the fix. That is worth more than a conversion path would have been, because for
these formats there is no conversion path to offer: every hash blob before 4.0 is keyed on a hash
this version does not compute — 2.0 replaced the round, 4.0 the shape (and the pre-1.0 ones embed a `ptr_hash` image it no longer links),
`PerfectHashIndex`'s arena survives but its slots came from that hash, and `CompactHashIndex`
stores no keys at all. **Rebuilding from the key list is the migration.**

`OVL1` is the exception that proves the rule: it is decodable — the same three sections with the
tombstone count in a different place — so it is read rather than refused. Compatibility is broken
where it cannot be kept, not where keeping it is merely inconvenient.

**Blobs move forward, not backward — upgrade the reader first.** 1.1 read every `BMP5` and
every `BCH6` that 1.0 wrote; 2.0 refuses all three by name, and what it writes — `BMP7`, `BCH7` —
is a magic neither has heard of, so they refuse it as malformed rather than as a version mismatch.
`BIX4` is byte-for-byte what 1.0 wrote, so a `StringIndex` file crosses the versions in either
direction, and so does an `OVL2` over a `StringIndex` base. An overlay embeds its base verbatim,
so an `OVL2` over a `BMP5`, `BMP6` or `BCH6` base is refused by 2.0 with that base, and the
migration is the base's: list its live keys on the old version, rebuild on 2.0, and put a fresh
overlay over it. 5.0's merged `PerfectHashIndex` arena keeps the magic and adds an arena tag, `0x13`:
4.0–4.5 refuse such a blob as an unknown offset encoding, and one whose `build` kept a blocked arena
loads on every 4.x.

What a blob does *not* promise is that it will load into the same **ids** across a format change.
Since 1.0 construction is deterministic, so the same keys rebuilt on the same version give the same
blob byte for byte; across versions that changed the key hash or the MPH, they do not. An id written
down outside the index belongs with the blob that produced it.

## Cargo features

- `mph` (default) — `PerfectHashIndex`, `CompactHashIndex`, `ClosedHashIndex`, `HashedDictIndex` and
  the in-crate MPH behind them. No dependency, any pointer width.
- `mmap` (default) — the zero-copy `load_mmap` path (pulls `memmap2`). The one feature with a target
  it cannot serve: there is nothing to map on `wasm32`.
- `python` — the PyO3 abi3 extension module.
- `capi` — the C ABI: one opaque handle over six of the seven indexes — not `DoubleArrayIndex` — and
  fourteen `lexindex_*` functions, declared in `include/lexindex.h`. Pulls `mph`, no dependency.
  `cargo build --release --features capi` exports it from the `cdylib`; `cargo rustc --release
  --features capi --crate-type staticlib` gives the archive.
- `--no-default-features` — an `fst`-only build: `StringIndex` with prefix/range/fuzzy/subsequence and
  owned `save`/`load`, and `DictIndex` and `DoubleArrayIndex`, which need no feature, depending on
  nothing but `fst`. The full default build depends on `fst` and
  `memmap2` and nothing else, and `cargo audit` reports nothing on either. CI cross-checks `i686`
  and `wasm32` on both.
