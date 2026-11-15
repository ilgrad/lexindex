//! lexindex: compact, immutable string↔id indexes for huge catalogs.
//!
//! Seven complementary, build-once / query-many indexes over a set of strings (entity names, cluster
//! labels, document keys, vocabulary terms):
//!
//! - [`StringIndex`] — an **ordered** index backed by a finite-state transducer ([`fst`]). Exact
//!   `string → id` and `id → string` (the reverse reconstructed from the FST by a rank-walk, no stored
//!   map), plus **prefix**, **range**, **fuzzy** (Levenshtein), and **subsequence** iteration
//!   (automaton-driven; no separate key list to scan). Use it for autocomplete / fuzzy search /
//!   ordered scans.
//! - [`CompactHashIndex`] — the **smallest** `string → dense id` map that can reject a non-member:
//!   a minimal perfect hash (in-crate, the `mph` feature) plus a small fingerprint per key, storing
//!   no keys. 1.24 B/key at the default 8-bit fingerprint (0.74 at 4 bits), at the cost of probabilistic membership and
//!   no reverse lookup. Use it when footprint is paramount.
//! - [`ClosedHashIndex`] — the perfect hash **and nothing else**: `id(key) -> u32`, no
//!   `Option`, for a vocabulary known to be closed. A member's id, and for anything else some id
//!   in `[0, n)`. 0.24 B/key, a fifth of `CompactHashIndex`, as a token → id map where every
//!   query is a member by construction.
//! - [`PerfectHashIndex`] — a **minimal-perfect-hash** dictionary with **verified** membership and
//!   reverse lookup (keys stored); no ordering. `id` costs about what a `std::HashMap` lookup does,
//!   at 9.25 B/key; `id_unchecked`, which skips the membership comparison, is the fastest lookup
//!   in the crate for a vocabulary known to be closed. Use it as a token↔id map on a hot path.
//! - [`DictIndex`] — an **ordered** dictionary with the key stored for every id: exact
//!   `string ↔ rank` both ways, plus `lower_bound`, `prefix`, `range` and in-order iteration — no
//!   automata, so no fuzzy queries. The sorted keys are front-coded in blocks, the suffixes coded
//!   per shard under a symbol table or a packed alphabet, over a phrase dictionary mined from the
//!   whole blob: 2.62 B/key on real words, 56 % below `StringIndex`. Use it
//!   where the queries are exact and the index has to be small.
//! - [`HashedDictIndex`] — a [`DictIndex`] with a hash sidecar: the dictionary's ranks and ordered
//!   queries, with `id` answered by a minimal perfect hash and a table of ranks rather than a
//!   search. The sidecar costs `⌈log2 n⌉` bits a key and about two for the perfect hash — 2.62
//!   B/key on real words — and `fingerprint_bits / 8` more for `id` to reject a non-member at
//!   `2^-fingerprint_bits`; at zero bits `id` is the dictionary's exact search and `id_unchecked`
//!   the closed-vocabulary path, 3.7–9.1× faster than XCDAT's lookup — the fastest trie measured —
//!   in a free loop and 1.7–3.8× when each lookup waits on the last, at 1.4–3.2× less space. Use
//!   it where a `DictIndex` is wanted and `id` is the hot path.
//! - [`DoubleArrayIndex`] — a character-wise **double-array trie** for dictionary matching over
//!   running text: every key that is a prefix of a text, the longest one, and every key occurring
//!   anywhere in it, at one load a character. A label is a character rather than a byte, so a
//!   Chinese word of three characters is three steps. 15.62 B/key on jieba's Chinese lexicon, the
//!   smallest double array measured there (darts-clone 17.75). The ids are `StringIndex`'s for the
//!   same keys; no reverse lookup, no prefix enumeration. Use it to segment or tag text against a
//!   lexicon.
//!
//! All seven assign dense ids in `[0, n)`. None is mutable after building — they are immutable
//! summaries, like the clustering features in the companion `betula-cluster` crate.
//!
//! The minimal perfect hash under the three hash indexes and `HashedDictIndex` implements
//! [PHast]'s map-or-bump construction, the successor of [PTHash]; the crate depended on
//! [`ptr_hash`] for the latter until 1.0, and the README says why that changed.
//!
//! ```
//! use lexindex::StringIndex;
//! let idx = StringIndex::build(["apple", "apricot", "banana"]).unwrap();
//! assert_eq!(idx.id("banana"), Some(2));
//! assert_eq!(idx.key(0).as_deref(), Some("apple"));
//! assert_eq!(idx.prefix("ap").len(), 2);
//! ```
//!
//! [PTHash]: https://arxiv.org/abs/2104.10402
//! [PHast]: https://arxiv.org/abs/2504.17918
//! [`ptr_hash`]: https://arxiv.org/abs/2502.15539

// The crate docs above link `PerfectHashIndex` / `CompactHashIndex`, which exist only under
// the default `mph` feature. docs.rs builds with default features, where the links resolve; on an
// `fst`-only build they can't, so silence the broken-link lint just there rather than downgrade the
// links to plain code spans.
#![cfg_attr(not(feature = "mph"), allow(rustdoc::broken_intra_doc_links))]
// Edition 2024 already warns; deny so an `unsafe` operation inside an `unsafe fn` must name its
// own justification in an `unsafe {}` block rather than ride on the signature.
#![deny(unsafe_op_in_unsafe_fn)]
// And each `unsafe` block or impl names it in a `// SAFETY:` comment directly above. The crate's
// own tests are left out: their `unsafe` exercises the library's, and SECURITY.md does not count it.
#![cfg_attr(not(test), deny(clippy::undocumented_unsafe_blocks))]
// Feature badges on docs.rs. `doc_cfg` is nightly-only and docs.rs builds on nightly with the
// `--cfg docsrs` its metadata in `Cargo.toml` asks for; no other build ever sees the cfg, so the
// attribute costs a stable compiler nothing.
#![cfg_attr(docsrs, feature(doc_cfg))]

mod blob;
mod charcode;
#[cfg(feature = "mph")]
mod mphf;
mod pages;
/// The key hash the hash indexes feed it, for the same harness to hash string keys the way
/// `ClosedHashIndex` does: the slot hash of `CompactHashIndex`, `ClosedHashIndex`,
/// `HashedDictIndex`, and of a `PerfectHashIndex` on `HashRevision::Shared`, not of one on
/// `HashRevision::Own`. A measurement export on the same terms.
#[cfg(feature = "bench-mphf")]
#[doc(hidden)]
pub use hash::hash_key_bytes;
/// The key hash and the fingerprint from one pass over the key, as `CompactHashIndex::id`
/// computes them. A measurement export on the same terms.
#[cfg(feature = "bench-mphf")]
#[doc(hidden)]
pub use hash::hash_pair_bytes;
/// The perfect hash on its own, for a harness that compares it with other MPHFs over the same
/// hashes. A measurement export, not API: it exists only under `bench-mphf` and is hidden.
#[cfg(feature = "bench-mphf")]
#[doc(hidden)]
pub use mphf::Mphf;
mod dict_index;
#[cfg(all(feature = "fuzzing", feature = "mph"))]
mod differential;
mod double_array;
mod estimate;
mod extsort;
mod fsst;
mod fst_bounds;
mod fst_walk;
mod inspect;
mod labels;
mod matching;
mod offsets;
mod overlay;
mod packed;
mod paircode;
mod phrase;
mod room;
mod string_index;
mod subsequence;
mod ties;

pub use dict_index::{DictIndex, DictLayout, DictProfile, DictSections};
pub use double_array::DoubleArrayIndex;
pub use estimate::{Estimate, Kind, Needs, Objective, Plan, Workload, plan, plan_file, plan_for};
pub use inspect::{BlobInfo, BlobKind, OverlayInfo, inspect, inspect_file};
pub use matching::MatchBoundary;
pub use overlay::{Overlay, OverlayBase, OverlayExact, OverlayKeys};
pub use string_index::StringIndex;

// The minimal-perfect-hash indexes (`PerfectHashIndex`, `CompactHashIndex`) and their shared key hash
// and arena live behind the `mph` feature; `StringIndex` reconstructs `id → key` from the FST itself
// and needs none of them.
//
// They were 64-bit-only until 1.0, for two reasons that both went away: `ptr_hash` pulled in `sucds`,
// which refuses any other width, and the MPH's own `u64 → usize` narrowings had not been audited.
// The dependency left with the backend, and the audit is done — every length a blob supplies is
// converted with `try_from` and every build-path narrowing is bounded by the address space it would
// have to exhaust first. `cargo check` on `i686` and `wasm32` is a CI job, so it stays that way.
#[cfg(feature = "mph")]
mod arena;
#[cfg(feature = "mph")]
mod closed_hash;
#[cfg(feature = "mph")]
mod compact_hash;
#[cfg(feature = "mph")]
mod hash;
#[cfg(feature = "mph")]
mod hashed_dict;
#[cfg(feature = "mph")]
mod perfect_hash;
#[cfg(feature = "mph")]
mod superstring;
#[cfg(feature = "mph")]
#[cfg_attr(docsrs, doc(cfg(feature = "mph")))]
pub use closed_hash::ClosedHashIndex;
#[cfg(feature = "mph")]
#[cfg_attr(docsrs, doc(cfg(feature = "mph")))]
pub use compact_hash::CompactHashIndex;
#[cfg(feature = "mph")]
#[cfg_attr(docsrs, doc(cfg(feature = "mph")))]
pub use hashed_dict::HashedDictIndex;
#[cfg(feature = "mph")]
#[cfg_attr(docsrs, doc(cfg(feature = "mph")))]
pub use perfect_hash::{HashRevision, PerfectHashIndex, PerfectHashOptions};

#[cfg(feature = "python")]
mod python;
// The command line is `src/cli.rs`, compiled into the `lexindex` binary and, here, into the Python
// extension for the wheel's `lexindex` command. It is written against the public API as
// `lexindex::…`, the way the binary sees this crate, and this alias makes the same paths resolve
// inside it.
#[cfg(feature = "python")]
extern crate self as lexindex;
#[cfg(feature = "python")]
mod cli;

// The `cfg` sits inside the file, on the module itself: cbindgen reads the attribute on a `mod`
// item as a condition on every symbol and would wrap the whole header in an `#if`.
mod capi;
/// The C ABI's own types and functions, for `tests/capi.rs` under Miri alone. Miri holds a call's
/// types to the callee's by name, and the test's copies of the header's `#[repr(C)]` enums are the
/// same layout under another name, which it reports as undefined behaviour at the first call.
#[cfg(all(miri, feature = "capi", not(test)))]
#[doc(hidden)]
pub mod capi_miri {
    pub use crate::capi::*;
}

/// Entry points for the fuzz targets in `fuzz/`, and **not public API**: the `fuzzing` feature is
/// off by default and this module may change or vanish in any release.
///
/// What it exposes is the framing half of the blob loaders — the parsers that validate magic,
/// lengths, checksums, the side table and the fingerprint range before the MPH region is read.
/// Those carry the branches arbitrary bytes actually reach, and they are `pub(crate)`; a libFuzzer
/// target lives in its own crate and cannot see them.
#[cfg(all(feature = "fuzzing", feature = "mph"))]
#[doc(hidden)]
pub mod fuzzing {
    /// [`inspect`](crate::inspect) on any bytes; `true` if the header parsed. The contract under
    /// test is that module's own — total on any input: an `Err`, never a panic, a wrap or an
    /// unbounded recursion — and no loader's target reaches it, since no loader calls it.
    pub fn inspect(bytes: &[u8]) -> bool {
        crate::inspect(bytes).is_ok()
    }

    /// Parse the framing of a `CompactHashIndex` blob; `true` if it was accepted. The verdict is
    /// not the point — not panicking, hanging or reading out of bounds is.
    pub fn parse_compact_frame(bytes: &[u8], verify: bool) -> bool {
        crate::CompactHashIndex::fuzz_parse_frame(bytes, verify)
    }

    /// [`parse_compact_frame`] for a `ClosedHashIndex` blob, the framing with the fewest fields:
    /// no fingerprint table, and the payload checksum always verified.
    pub fn parse_closed_frame(bytes: &[u8]) -> bool {
        crate::ClosedHashIndex::fuzz_parse_frame(bytes)
    }

    /// Load a `CompactHashIndex` blob both ways and query what loaded; `true` if the checked way
    /// did. The framing stops before the perfect hash and the fingerprint table, and a query reads
    /// both -- so this target asks: ids inside `[0, n)` from `id`, `id_unchecked` and `ids_of`.
    pub fn load_compact(bytes: &[u8]) -> bool {
        crate::CompactHashIndex::fuzz_load_and_query(bytes)
    }

    /// [`load_compact`] for a `ClosedHashIndex` blob, whose one loader verifies the payload
    /// checksum: the bytes are loaded as they are and resealed, both checksums recomputed, so a
    /// mutation reaches the perfect hash and the side table.
    pub fn load_closed(bytes: &[u8]) -> bool {
        crate::ClosedHashIndex::fuzz_load_and_query(bytes)
    }

    /// [`load_compact`] for a `PerfectHashIndex` blob, with every stored key read back by `key`
    /// and asked for beside the strangers. A `BMPA` blob's ranks and its rank → slot table are
    /// bounded where a query reads them, not at load, so the queries are what hold them: `ids_of`
    /// agreeing with `id`, and the keys of a keyless one read from its slots.
    pub fn load_perfect(bytes: &[u8]) -> bool {
        crate::PerfectHashIndex::fuzz_load_and_query(bytes)
    }
    /// The three hash indexes with each remap entry at a boundary value in turn, and with a `u32`
    /// boundary value written at every byte of a small blob: every copy loaded both ways and
    /// queried as [`load_perfect`] queries. How many copies of each kind ran, perfect, compact,
    /// closed.
    pub fn hash_boundaries(remapped: &[String], small: &[String]) -> [(usize, usize); 3] {
        [
            crate::PerfectHashIndex::fuzz_boundaries(remapped, small),
            crate::CompactHashIndex::fuzz_boundaries(remapped, small),
            crate::ClosedHashIndex::fuzz_boundaries(remapped, small),
        ]
    }

    /// Load a `DictIndex` blob both ways and query what loaded; `true` if the checked way did.
    /// `from_bytes` walks the four per-block arrays and the mapping's loader takes them as they
    /// are, and the front-coded block data is read as the queries reach it either way, each
    /// access bounded — so this target queries: ids inside `[0, n)`, `lower_bound` at most `n`,
    /// `key` `None` past the end, a walk that ends.
    pub fn load_dict(bytes: &[u8]) -> bool {
        crate::DictIndex::fuzz_load_and_query(bytes)
    }

    /// [`load_dict`] for a `HashedDictIndex` blob: both loaders, then ranks inside `[0, n)` from
    /// `id`, `id_unchecked` and `ids_of` over whatever sidecar and dictionary loaded.
    pub fn load_hashed_dict(bytes: &[u8]) -> bool {
        crate::HashedDictIndex::fuzz_load_and_query(bytes)
    }

    /// Load a `DoubleArrayIndex` blob both ways and query what loaded; `true` if the checked way
    /// did. Both loaders walk every slot before a query can read one, which is what lets the walks
    /// read without a bounds check — so this target queries, with probes spelled from the blob's
    /// own characters: ids inside `[0, n)`, matches in order on character boundaries, the
    /// occurrence walk agreeing with the prefix walk from every character, and the
    /// leftmost-longest walk with the prefix walk from each start it reaches.
    pub fn load_double_array(bytes: &[u8]) -> bool {
        crate::DoubleArrayIndex::fuzz_load_and_query(bytes)
    }

    /// Build indexes over the keys `data` spells and hold each to one oracle, the distinct keys in
    /// byte order; then write each out, load it back and hold it again. Returns the distinct keys.
    ///
    /// The other targets start from a blob, so nothing but proptest's key sets of a few dozen
    /// short keys ever reached a builder. Here the keys are the input -- UTF-8, lossily, one a
    /// line, after a byte that picks the family built beside the double array, the dictionary's
    /// block and a fingerprint width -- and a placement or a numbering that answers one key wrong
    /// fails as a wrong id. Every ordered index answers ranks, the double array's walks report
    /// the keys the query starts with, and sorted input builds the same bytes; the hash indexes
    /// answer each key's own id and number the keys densely, the keyless ones counting two keys
    /// equal in both hashes as one, as documented.
    pub fn build_differential(data: &[u8]) -> usize {
        crate::differential::build_and_compare(data)
    }

    /// [`parse_compact_frame`] for a `PerfectHashIndex` blob, whose framing also has to validate an
    /// arena of offsets.
    pub fn parse_perfect_frame(bytes: &[u8], verify: bool) -> bool {
        crate::PerfectHashIndex::fuzz_parse_frame(bytes, verify)
    }

    /// Load a standalone `MPH3` blob (or an `MPH2` one, or 1.0's `MPH1`) and query the table it
    /// produced.
    ///
    /// The other targets reach this format only through a `BMP9`/`BCH9` header, which means a
    /// mutation has to keep two checksums and a length identity intact before the MPH region is
    /// read at all — so in practice they fuzz the framing and never the body. This one starts
    /// inside it.
    ///
    /// Loading is only half of what is asserted. `from_bytes` is a safe fn because every read the
    /// table makes is bounded by a length derived from its own header, and the claim that follows
    /// is that a crafted blob answers *wrong* ids rather than out-of-range ones. So the queries
    /// below are the actual property under test: an answer outside `[0, n)` fails here as a wrong
    /// number, which is a far easier signal to act on than the crash it would eventually become.
    pub fn parse_mphf(bytes: &[u8]) -> bool {
        let Ok(mph) = crate::mphf::Mphf::from_bytes(bytes) else {
            return false;
        };
        let n = mph.n();
        if n == 0 {
            return true;
        }
        for h in [
            0,
            1,
            u64::MAX,
            0x9e37_79b9_7f4a_7c15,
            0xdead_beef_dead_beef,
            0x0123_4567_89ab_cdef,
        ] {
            assert!(mph.index(h) < n, "id {} is outside [0, {n})", mph.index(h));
        }
        assert!(mph.index_all(&[0, 1, u64::MAX]).iter().all(|&i| i < n));
        true
    }

    /// Parse the framing of an `Overlay` blob: the magic, the header checksum, the base tag, the
    /// four header lengths, the payload checksum, the length-prefixed additions with their UTF-8
    /// and duplicate checks, and the tombstone words. Both formats reach this — `OVL2`, and the
    /// `OVL1` a `0.12` file carries, whose framing is the one without the checksums.
    ///
    /// **The embedded base blob is deliberately not parsed.** The loader closure ignores it and
    /// returns a fixed two-key index, so this target exercises the overlay's own framing and does
    /// not re-fuzz `StringIndex::from_bytes` — which was a target of its own, and was removed
    /// because it re-finds a panic in `fst`'s node decoder that this crate cannot fix (see
    /// `fuzz/Cargo.toml`). Everything the overlay validates about the base region — that its length
    /// is in range, and that the tag matches before the loader is called at all — still runs.
    pub fn parse_overlay_frame(bytes: &[u8]) -> bool {
        static BASE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        let blob = BASE.get_or_init(|| {
            crate::StringIndex::build(["a", "b"])
                .expect("a two-key index builds")
                .to_bytes()
        });
        crate::Overlay::<crate::StringIndex>::from_bytes_with(bytes, |_| {
            crate::StringIndex::from_bytes(blob)
        })
        .is_ok()
    }

    /// [`parse_overlay_frame`] with the embedded base parsed too, by the loader a caller who does
    /// not trust the blob has to use.
    ///
    /// The seam is the one neither other target reaches: the overlay derives the base region's
    /// bounds from its own header and hands that slice to a closure, so a blob can be framed
    /// perfectly and still deliver a *mis-sized* or hostile base. `OVL1` is what makes this
    /// fuzzable at all — it carries no checksums, so a mutation reaches the framing instead of
    /// dying at a hash it cannot recompute.
    ///
    /// Same claim as [`parse_string`]: **no input may panic out of this function**. The
    /// contained panic `from_untrusted_bytes` catches is why this target, like that one, has to
    /// replace libfuzzer-sys's aborting hook.
    pub fn parse_overlay_untrusted(bytes: &[u8]) -> bool {
        crate::Overlay::<crate::StringIndex>::from_bytes_with(
            bytes,
            crate::StringIndex::from_untrusted_bytes,
        )
        .is_ok()
    }

    /// Load an ordered blob the way a caller who does not trust it would, and query what comes
    /// back.
    ///
    /// This is the target `fuzz/Cargo.toml` used to say could not exist. It could not while the
    /// only loader was `StringIndex::from_bytes`, which is allowed to panic on a crafted FST — a
    /// target over it re-found that every week and taught us to ignore a red job.
    /// `from_untrusted_bytes` makes the panic an `Err`, and that is a claim worth a fuzzer:
    /// **no input may panic out of this function**, and any index that does load must answer its
    /// own keys with their own ranks and decode each of them back, because the loader checked
    /// every node's outputs and bytes to say so. The walks that read the transducer lazily, a
    /// field at a time, must also agree with `fst`'s own decoder on every key and one past it, a
    /// scan resumed after each key must start at the next one, and the leftmost-longest scan must
    /// find each key in itself as one match, whole.
    pub fn parse_string(bytes: &[u8]) -> bool {
        let Ok(idx) = crate::StringIndex::from_untrusted_bytes(bytes) else {
            return false;
        };
        let mut n = 0u64;
        let mut cursor: Option<String> = None;
        for (rank, (key, id)) in idx.iter().enumerate() {
            assert_eq!(id, rank as u64, "loaded index answers {key:?} with {id}");
            if let Some(after) = cursor.replace(key.clone()) {
                assert_eq!(
                    idx.iter_after(&after).next(),
                    Some((key.clone(), id)),
                    "the scan resumed after {after:?} does not start at {key:?}"
                );
            }
            assert_eq!(
                idx.id(&key),
                Some(id),
                "point lookup disagrees with the scan"
            );
            assert_eq!(
                idx.key(id).as_deref(),
                Some(key.as_str()),
                "reverse lookup disagrees with the scan"
            );
            for q in [key.clone(), format!("{key}\u{10FFFF}")] {
                let (mut lazy, mut nodes) = (Vec::new(), Vec::new());
                idx.for_each_common_prefix(&q, |end, v| lazy.push((end, v)));
                idx.for_each_common_prefix_by_nodes(&q, |end, v| nodes.push((end, v)));
                assert_eq!(
                    lazy, nodes,
                    "the lazy walk disagrees with fst's decoder on {q:?}"
                );
                assert_eq!(
                    lazy.last(),
                    Some(&(key.len(), id)),
                    "{q:?} does not end at {key:?}"
                );
            }
            for boundary in [crate::MatchBoundary::Any, crate::MatchBoundary::Word] {
                let mut matches = Vec::new();
                idx.for_each_match(&key, boundary, |start, end, v| {
                    matches.push((start, end, v))
                });
                let whole: &[_] = if key.is_empty() {
                    &[]
                } else {
                    &[(0, key.len(), id)]
                };
                assert_eq!(
                    matches, whole,
                    "{key:?} is not its own one {boundary:?} match"
                );
            }
            n += 1;
        }
        assert_eq!(n, idx.len() as u64, "the scan and the length disagree");
        true
    }
}

// Compiles and runs the README's Rust snippets as doctests without pulling its prose into the API
// docs, so a signature change that invalidates an example fails the test suite rather than shipping.
#[cfg(all(doctest, feature = "mph", feature = "mmap"))]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

// Same for the usage guide, whose Rust block exercises every index and the unsafe loaders.
#[cfg(all(doctest, feature = "mph", feature = "mmap"))]
#[doc = include_str!("../docs/usage.md")]
struct UsageDoctests;

// And the migration guides: their 5.0 code runs, and a block that shows the old API beside the new
// is fenced `ignore`, which rustdoc skips and the docs site highlights as Rust (`mkdocs.yml`).
#[cfg(all(doctest, feature = "mph", feature = "mmap"))]
#[doc = include_str!("../docs/migration-4.md")]
struct Migration4Doctests;

#[cfg(all(doctest, feature = "mph", feature = "mmap"))]
#[doc = include_str!("../docs/migration-5.md")]
struct Migration5Doctests;

use std::fmt;

/// Errors from building, querying, or (de)serialising an index.
#[derive(Debug)]
#[non_exhaustive]
pub enum IndexError {
    /// An error from the underlying finite-state transducer.
    Fst(fst::Error),
    /// An I/O error from [`StringIndex::save`] / [`StringIndex::load`].
    Io(std::io::Error),
    /// A malformed serialised buffer (bad magic, version, length, or offsets). Only reading a blob
    /// answers this: a build that cannot go ahead answers [`Build`](Self::Build).
    Format(&'static str),
    /// A fuzzy/automaton query could not be compiled (e.g. the Levenshtein automaton for the given
    /// query and edit distance would be too large).
    Automaton(String),
    /// An index could not be built from these keys and these arguments: a block or a fingerprint
    /// width out of range, more keys than the index numbers, a double array past its slots, a
    /// source that failed part way through, or — extremely rarely — a minimal perfect hash that
    /// exhausted its retry seeds, where a different key set is the only recourse.
    Build(&'static str),
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IndexError::Fst(e) => write!(f, "fst error: {e}"),
            IndexError::Io(e) => write!(f, "io error: {e}"),
            IndexError::Format(m) => write!(f, "format error: {m}"),
            IndexError::Automaton(m) => write!(f, "automaton error: {m}"),
            IndexError::Build(m) => write!(f, "build error: {m}"),
        }
    }
}

impl std::error::Error for IndexError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            IndexError::Fst(e) => Some(e),
            IndexError::Io(e) => Some(e),
            IndexError::Format(_) | IndexError::Automaton(_) | IndexError::Build(_) => None,
        }
    }
}

impl From<fst::Error> for IndexError {
    fn from(e: fst::Error) -> Self {
        IndexError::Fst(e)
    }
}

impl From<std::io::Error> for IndexError {
    fn from(e: std::io::Error) -> Self {
        IndexError::Io(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    /// A build that cannot go ahead and a blob that cannot be read are different errors: a caller
    /// retries neither the same way, and neither is the other's fault.
    #[test]
    fn a_build_refusal_is_not_a_format_error() {
        let refused = |r: Result<DictIndex, IndexError>| matches!(r, Err(IndexError::Build(_)));
        assert!(refused(DictIndex::build_with_block(["a"], 0)));
        assert!(refused(DictIndex::build_with_block(["a"], 1 << 20)));
        assert!(refused(DictIndex::build_sorted_with_block(["b", "a"], 32)));
        assert!(matches!(
            DictIndex::from_bytes(b"not a blob"),
            Err(IndexError::Format(_))
        ));
        assert!(IndexError::Build("x").to_string().contains("build error"));
        assert!(IndexError::Build("x").source().is_none());
    }

    #[cfg(feature = "mph")]
    #[test]
    fn a_hash_build_refuses_with_a_build_error_and_its_blob_with_a_format_error() {
        assert!(matches!(
            CompactHashIndex::build_bits(["a", "b"], 65),
            Err(IndexError::Build(_))
        ));
        let dict = || DictIndex::build(["a", "b"]).unwrap();
        assert!(matches!(
            HashedDictIndex::from_dict(dict(), 33),
            Err(IndexError::Build(_))
        ));
        let blob = HashedDictIndex::from_dict(dict(), 0).unwrap().to_bytes();
        assert!(matches!(
            HashedDictIndex::from_bytes(&blob[..blob.len() / 2]),
            Err(IndexError::Format(_))
        ));
    }

    #[test]
    fn index_error_display_and_source() {
        // Format / Automaton carry a message and have no underlying source.
        let fmt = IndexError::Format("bad blob");
        assert!(fmt.to_string().contains("bad blob"));
        assert!(fmt.source().is_none());
        let auto = IndexError::Automaton("automaton too large".into());
        assert!(auto.to_string().contains("automaton too large"));
        assert!(auto.source().is_none());

        // Io wraps a std::io::Error (with a source), reachable through the `From` impl.
        let io: IndexError = std::io::Error::new(std::io::ErrorKind::NotFound, "nope").into();
        assert!(io.to_string().contains("io error"));
        assert!(io.source().is_some());

        // Fst wraps an fst::Error (with a source): an out-of-order insert triggers one.
        let mut b = fst::MapBuilder::memory();
        b.insert("b", 1).unwrap();
        let fst_err: IndexError = b.insert("a", 0).unwrap_err().into();
        assert!(fst_err.to_string().contains("fst error"));
        assert!(fst_err.source().is_some());
    }
}
