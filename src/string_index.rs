//! Ordered string↔id index backed by a finite-state transducer ([`fst::Map`]).
//!
//! Keys are stored in lexicographic order and assigned dense ids `0..n` by that order. The FST gives
//! compressed `key → id` with prefix / range / fuzzy iteration; `id → key` is reconstructed by walking
//! the same transducer by rank (the ids *are* the FST outputs), so **no separate reverse map is
//! stored** — the whole index is a single FST, which roughly halves the serialised size. It
//! serialises to a flat, relocatable blob.

use crate::IndexError;
use crate::blob::SharedBytes;
use crate::extsort::{RUN_BYTES, Run, Runs};
use crate::fst_bounds;
use crate::fst_walk::{FirstChars, Layout};
use crate::matching::{self, MatchBoundary, PrefixWalk};
use fst::automaton::{Automaton, Levenshtein, Str};
use fst::{IntoStreamer, Map, MapBuilder, Streamer};
use std::sync::OnceLock;

const MAGIC: &[u8; 4] = b"BIX4";

/// An immutable, ordered string↔id index — a single finite-state transducer.
pub struct StringIndex {
    map: Map<SharedBytes>,
    /// Where the walks that follow one path start, read from the footer once: see
    /// [`fst_walk`](crate::fst_walk).
    layout: Layout,
    /// The prefix walks' state past a query's first character, derived by the first walk rather
    /// than at load, so an index that never walks never holds it: see [`FirstChars`].
    first: OnceLock<Option<Box<FirstChars>>>,
}

impl StringIndex {
    /// Build an index from a collection of strings. Duplicates are removed and the keys are sorted;
    /// the id of a key is its rank in sorted order, so ids are stable for the same key set.
    pub fn build<I, S>(items: I) -> Result<Self, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        // Sorted and deduplicated in place, comparing through `AsRef` rather than collecting owned
        // `String`s: the keys are copied once more into the structure below, so an intermediate
        // copy of the whole corpus bought nothing.
        let mut keys: Vec<S> = items.into_iter().collect();
        keys.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));
        keys.dedup_by(|a, b| a.as_ref() == b.as_ref());
        let mut builder = MapBuilder::memory();
        for (i, k) in keys.iter().enumerate() {
            builder.insert(k.as_ref().as_bytes(), i as u64)?;
        }
        let map = Map::new(SharedBytes::from_owned(builder.into_inner()?))?;
        Self::from_map(map)
    }

    /// Build from keys that are **already in ascending order**, without materialising them.
    ///
    /// [`build`](Self::build) has to collect its input into a `Vec` before it can sort it, so a
    /// caller who already has the keys ordered — a sorted file, a database cursor, the output of an
    /// external sort — pays for a second copy of the corpus it does not need. This one streams
    /// straight into the transducer. Adjacent duplicates are dropped exactly as `build` drops them
    /// after sorting, so for the same key set the two produce **byte-identical** blobs.
    ///
    /// The ordering is the caller's precondition and is checked anyway: the transducer builder
    /// refuses a key that does not exceed its predecessor, so an unsorted input returns an error
    /// naming the pair rather than building an index that answers wrongly. Ordering is by *bytes*,
    /// which for UTF-8 is the same as `str`'s `Ord` — a list sorted by a locale collation is not
    /// sorted for this purpose.
    ///
    /// One trap is worth naming because it is the natural use of this method: **keys composed from
    /// sorted parts are not themselves sorted** unless the separator is below every byte that can
    /// follow a part. Joining a sorted word list to itself with `.` produces `'tween-decks.&c`
    /// before `'tween.ARU`, because `-` (0x2D) is below `.` (0x2E) — walking the pairs in
    /// component order then hands this method a descending pair. A separator below every byte in
    /// the components (`\0` always qualifies) makes the composition order-preserving.
    ///
    /// ```
    /// use lexindex::StringIndex;
    /// let idx = StringIndex::build_sorted(["apple", "apricot", "apricot", "banana"]).unwrap();
    /// assert_eq!(idx.len(), 3);
    /// assert_eq!(idx.id("banana"), Some(2));
    /// ```
    pub fn build_sorted<I, S>(items: I) -> Result<Self, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut builder = MapBuilder::memory();
        Self::insert_sorted(&mut builder, items)?;
        let map = Map::new(SharedBytes::from_owned(builder.into_inner()?))?;
        Self::from_map(map)
    }

    /// [`build_sorted`](Self::build_sorted) writing the blob straight to `path`, so the finished
    /// index never has to fit in memory either. Returns the number of distinct keys written.
    ///
    /// The bytes are exactly what [`to_bytes`](Self::to_bytes) would produce, written through the
    /// same atomic replace [`save`](Self::save) uses — a crash leaves either the previous file or
    /// nothing, never a half-written index. What is *not* held is the corpus and the transducer:
    /// `fst`'s builder keeps a bounded node registry and the rest goes to the writer, so peak memory
    /// is independent of the key count.
    ///
    /// The count is returned rather than left to a subsequent [`load`](Self::load) because a caller
    /// streaming keys it does not retain has no other way to learn how many were distinct.
    pub fn build_sorted_to_file<I, S>(
        items: I,
        path: impl AsRef<std::path::Path>,
    ) -> Result<usize, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::build_sorted_to_file_checked(items, path, || Ok(()))
    }

    /// [`build_sorted_to_file`](Self::build_sorted_to_file) with a last word from the caller,
    /// asked **inside** the atomic write and before the rename that publishes the file.
    ///
    /// It exists for a source that cannot report failure through its `Iterator`: the Python binding
    /// adapts an arbitrary iterable, and an iterable that raises halfway simply stops. Without this
    /// hook the builder would see a stream that ended, finish a truncated index and rename it over
    /// whatever was at `path`, and the error would arrive after the damage. Returning `Err` here
    /// aborts the write with the temporary file removed and the target untouched.
    pub(crate) fn build_sorted_to_file_checked<I, S, C>(
        items: I,
        path: impl AsRef<std::path::Path>,
        check: C,
    ) -> Result<usize, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        C: FnOnce() -> Result<(), IndexError>,
    {
        let mut n = 0;
        crate::blob::write_atomically_with(path.as_ref(), |w| {
            use std::io::Write;
            w.write_all(MAGIC)?;
            let mut builder = MapBuilder::new(&mut *w)?;
            n = Self::insert_sorted(&mut builder, items)?;
            check()?;
            builder.finish()?;
            Ok(())
        })?;
        Ok(n)
    }

    /// [`build`](Self::build) for a corpus that does not fit in memory, written straight to
    /// `path`. Returns the number of distinct keys written.
    ///
    /// The keys are taken in one pass, in any order, and never held together: every
    /// `RUN_BYTES` of them is sorted and deduplicated in memory and spilled as one run to a
    /// temporary directory beside `path`, and the runs are then merged — a `k`-way merge over one
    /// buffered reader each, a duplicate across runs dropped like one within — into
    /// [`build_sorted_to_file`](Self::build_sorted_to_file). The blob is exactly what `build`
    /// followed by [`save`](Self::save) would have written, since `build` sorts, deduplicates and
    /// inserts and this does the same in pieces; a corpus that fits in one run is sorted and fed
    /// straight in without touching the disk. Peak memory is one run — the key bytes plus eight
    /// per key, up to `RUN_BYTES` each — and a 1 MiB read buffer per run in the merge, whatever
    /// the key count. Transient disk is the distinct keys once, next to the output, removed on
    /// every exit path.
    ///
    /// ```
    /// use lexindex::StringIndex;
    /// let path = std::env::temp_dir().join("lexindex-doc-build_to_file.bix");
    /// let n = StringIndex::build_to_file(["banana", "apple", "banana", "cherry"], &path)?;
    /// let idx = StringIndex::load(&path)?;
    /// assert_eq!((n, idx.id("banana")), (3, Some(1)));
    /// # std::fs::remove_file(&path).ok();
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    pub fn build_to_file<I, S>(
        items: I,
        path: impl AsRef<std::path::Path>,
    ) -> Result<usize, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::build_to_file_checked(items, path, || Ok(()))
    }

    /// [`build_to_file`](Self::build_to_file) with a last word from the caller, asked once the
    /// input has ended — before the merge, so a source that failed does not pay for one — and
    /// again **inside** the atomic write, before the rename that publishes the file. It exists
    /// for the reason [`build_sorted_to_file_checked`](Self::build_sorted_to_file_checked) does.
    pub(crate) fn build_to_file_checked<I, S, C>(
        items: I,
        path: impl AsRef<std::path::Path>,
        check: C,
    ) -> Result<usize, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        C: FnMut() -> Result<(), IndexError>,
    {
        Self::build_to_file_runs(items, path.as_ref(), check, RUN_BYTES)
    }

    /// [`build_to_file_checked`](Self::build_to_file_checked) with the run size exposed.
    ///
    /// Only the tests pass anything but [`RUN_BYTES`]: a corpus that needs more than one 256 MiB
    /// run is far too large for a unit test, and a merge bug that only appears with several runs
    /// is exactly the kind this has to catch.
    fn build_to_file_runs<I, S, C>(
        items: I,
        path: &std::path::Path,
        mut check: C,
        run_bytes: usize,
    ) -> Result<usize, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        C: FnMut() -> Result<(), IndexError>,
    {
        let mut run = Run::with_budget(run_bytes);
        let mut runs = Runs::beside(path);
        for key in items {
            let key = key.as_ref();
            if !run.fits(key) {
                if run.is_empty() {
                    return Err(IndexError::Build(
                        "string-index: a key longer than the run budget",
                    ));
                }
                runs.spill(run.sorted())?;
                run.clear();
            }
            run.push(key);
        }
        check()?;
        if runs.is_empty() {
            return Self::build_sorted_to_file_checked(run.sorted(), path, check);
        }
        if !run.is_empty() {
            runs.spill(run.sorted())?;
        }
        // A read error in the merge cannot travel through `Iterator::next`; it is parked here, the
        // stream ends, and the check inside the atomic write reports it before anything is
        // published.
        let failed = std::cell::RefCell::new(None);
        let merged = runs.merge(&failed)?;
        Self::build_sorted_to_file_checked(merged, path, || {
            if let Some(e) = failed.borrow_mut().take() {
                return Err(IndexError::Io(e));
            }
            check()
        })
    }

    /// Feed an ascending key stream into `builder`, dropping adjacent duplicates and numbering what
    /// survives from 0. Returns how many keys were inserted.
    ///
    /// `prev` is a reused buffer rather than a clone per key: the duplicate test needs the previous
    /// key to outlive the item that produced it, and this is a streaming builder whose whole point
    /// is not allocating per key.
    fn insert_sorted<W, I, S>(builder: &mut MapBuilder<W>, items: I) -> Result<usize, IndexError>
    where
        W: std::io::Write,
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut n = 0usize;
        let mut prev = String::new();
        for key in items {
            let key = key.as_ref();
            if n > 0 && key == prev {
                continue;
            }
            builder.insert(key.as_bytes(), n as u64)?;
            prev.clear();
            prev.push_str(key);
            n += 1;
        }
        Ok(n)
    }

    /// Number of distinct keys.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the index has no keys.
    pub fn is_empty(&self) -> bool {
        self.map.len() == 0
    }

    /// Id of `key`, or `None` if absent.
    pub fn id(&self, key: &str) -> Option<u64> {
        self.layout
            .get(self.map.as_fst().as_bytes(), key.as_bytes())
    }

    /// [`id`](Self::id) over `n` keys given as bytes by position, for a caller whose keys are
    /// not `str`s — a lookup reading an Arrow buffer.
    #[cfg(feature = "python")]
    pub(crate) fn ids_of_with<'a, F: Fn(usize) -> &'a [u8]>(
        &self,
        n: usize,
        key: F,
    ) -> Vec<Option<u64>> {
        let bytes = self.map.as_fst().as_bytes();
        (0..n).map(|i| self.layout.get(bytes, key(i))).collect()
    }

    /// Whether `key` is present.
    pub fn contains(&self, key: &str) -> bool {
        self.id(key).is_some()
    }

    /// Key for `id`, or `None` if out of range.
    ///
    /// The id is the key's sorted rank, and the FST stores each key's rank as its transducer output,
    /// so the key is reconstructed by walking the FST from the root: at each node take the last
    /// transition whose accumulated output is `<= id` (that subtree's minimum rank), stopping when a
    /// final state's total output equals `id`. This is `O(key length)` and needs no separate reverse
    /// map — the returned `String` is decoded on the fly (forward lookups borrow; this one rebuilds).
    /// The outputs are read from the blob, so the rank sums are checked: a value that would
    /// overflow answers `None` rather than wrapping into a wrong key.
    pub fn key(&self, id: u64) -> Option<String> {
        rank_walk(self.map.as_fst(), id)
    }

    /// All `(key, id)` pairs whose key starts with `prefix`, in lexicographic order.
    pub fn prefix(&self, prefix: &str) -> Vec<(String, u64)> {
        self.prefix_iter(prefix).collect()
    }

    /// Like [`prefix`](Self::prefix) but **lazy**: one key is decoded per step, so an autocomplete
    /// wanting the first handful never pays for the rest — `idx.prefix_iter("a").take(10)` walks ten
    /// keys, where `prefix("a")` materialises every match.
    pub fn prefix_iter<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = (String, u64)> + 'a {
        let mut stream = self
            .map
            .search(Str::new(prefix).starts_with())
            .into_stream();
        // `fst` streams are `Streamer`, not `Iterator`; adapt by moving the stream into the closure
        // and decoding to owned data, so no borrow of the stream escapes.
        std::iter::from_fn(move || {
            stream
                .next()
                .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), v))
        })
    }

    /// Every key that is a **prefix of `query`**, shortest first, with its id — the reverse of
    /// [`prefix`](Self::prefix), which returns the keys `query` is a prefix of.
    ///
    /// This is the dictionary-matching query: given a vocabulary and a position in a sentence, it
    /// returns the entries that start there, and [`longest_prefix`](Self::longest_prefix) picks the
    /// one a longest-match tokeniser takes. The empty key, if the index holds it, is a prefix of
    /// everything and comes first.
    ///
    /// One walk down the transducer, `O(query bytes)` whatever the index holds — the query is the
    /// path, and every final state on it is a match.
    ///
    /// ```
    /// use lexindex::StringIndex;
    /// let idx = StringIndex::build(["a", "ap", "apple", "b"])?;
    /// assert_eq!(idx.common_prefix("apples"), [("a".to_string(), 0), ("ap".to_string(), 1), ("apple".to_string(), 2)]);
    /// assert_eq!(idx.longest_prefix("apples"), Some(("apple".to_string(), 2)));
    /// assert_eq!(idx.longest_prefix("zebra"), None);
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    pub fn common_prefix(&self, query: &str) -> Vec<(String, u64)> {
        let mut found = Vec::new();
        self.for_each_common_prefix(query, |end, id| found.push((query[..end].to_owned(), id)));
        found
    }

    /// The longest key that is a prefix of `query`, or `None` if no key is — the match a
    /// longest-match tokeniser takes. See [`common_prefix`](Self::common_prefix).
    ///
    /// The same single walk, keeping only the last final state it passed, so nothing is built for
    /// the shorter matches.
    pub fn longest_prefix(&self, query: &str) -> Option<(String, u64)> {
        let mut last = None;
        self.for_each_common_prefix(query, |end, id| last = Some((end, id)));
        last.map(|(end, id)| (query[..end].to_owned(), id))
    }

    /// [`common_prefix`](Self::common_prefix) with nothing allocated: `f(end, id)` for every key
    /// that is a prefix of `query`, shortest first, where the key is `&query[..end]`.
    ///
    /// The form a dictionary segmenter runs at every character of a text, where building a `String`
    /// a match costs more than finding it. The walk ends where no key continues, so the query can
    /// be the whole rest of the text.
    ///
    /// ```
    /// use lexindex::StringIndex;
    /// let idx = StringIndex::build(["a", "ap", "apple", "b"])?;
    /// let mut found = Vec::new();
    /// idx.for_each_common_prefix("apples", |end, id| found.push((end, id)));
    /// assert_eq!(found, [(1, 0), (2, 1), (5, 2)]);
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    pub fn for_each_common_prefix(&self, query: &str, f: impl FnMut(usize, u64)) {
        let first = self
            .first
            .get_or_init(|| FirstChars::derive(self.map.as_fst()).map(Box::new));
        self.layout
            .common_prefixes(self.map.as_fst().as_bytes(), first.as_deref(), query, f);
    }

    /// [`for_each_common_prefix`](Self::for_each_common_prefix) through `fst`'s own node decoder:
    /// the reference the lazy walk is checked against, by the tests and the fuzz target.
    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn for_each_common_prefix_by_nodes(
        &self,
        query: &str,
        mut f: impl FnMut(usize, u64),
    ) {
        let fst = self.map.as_fst();
        let mut node = fst.root();
        let mut acc: u64 = 0;
        if node.is_final() {
            if let Some(id) = acc.checked_add(node.final_output().value()) {
                f(0, id);
            }
        }
        for (i, &b) in query.as_bytes().iter().enumerate() {
            let Some(at) = node.find_input(b) else { return };
            let t = node.transition(at);
            // The outputs are read from the blob, so the rank sums are checked, exactly as the
            // rank walk checks them: a value that would overflow ends the walk rather than
            // wrapping into a wrong id.
            let Some(next) = acc.checked_add(t.out.value()) else {
                return;
            };
            acc = next;
            node = fst.node(t.addr);
            // A final state at a byte that cuts a character cannot be a key this index built, since
            // keys come from `&str` — but `from_bytes` will load any transducer, and slicing there
            // would panic.
            if node.is_final() && query.is_char_boundary(i + 1) {
                if let Some(id) = acc.checked_add(node.final_output().value()) {
                    f(i + 1, id);
                }
            }
        }
    }

    /// The keys found in `text` by a leftmost-longest scan, as `f(start, end, id)` with the key
    /// `&text[start..end]`: at each start the longest key wins, the scan goes on after its end,
    /// and a start where no key begins moves one character on. The matches do not overlap and come
    /// in text order; the empty key is never one. Under [`MatchBoundary::Word`] a match must also
    /// begin and end beside a non-word character or an edge of the text, and the longest key that
    /// does both wins. A word character is alphanumeric in Unicode, or `_`: a run of Chinese or
    /// Japanese is one word, so for a script written without spaces the boundary is
    /// [`MatchBoundary::Any`].
    ///
    /// This is a prefix walk from each start, not an Aho-Corasick automaton: the worst case is the
    /// text's length times the longest key's, reached by a text that keeps almost matching a long key.
    ///
    /// ```
    /// use lexindex::{MatchBoundary, StringIndex};
    /// let idx = StringIndex::build(["new", "new york", "york", "or"])?;
    /// let mut found = Vec::new();
    /// idx.for_each_match("new york or newark", MatchBoundary::Any, |s, e, id| found.push((s, e, id)));
    /// assert_eq!(found, [(0, 8, 1), (9, 11, 2), (12, 15, 0)]);
    /// found.clear();
    /// idx.for_each_match("new york or newark", MatchBoundary::Word, |s, e, id| found.push((s, e, id)));
    /// assert_eq!(found, [(0, 8, 1), (9, 11, 2)]);
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    pub fn for_each_match(
        &self,
        text: &str,
        boundary: MatchBoundary,
        f: impl FnMut(usize, usize, u64),
    ) {
        matching::leftmost_longest(self, text, boundary, f);
    }

    /// All `(key, id)` pairs with `lo ≤ key < hi`, in lexicographic order.
    pub fn range(&self, lo: &str, hi: &str) -> Vec<(String, u64)> {
        self.range_iter(lo, hi).collect()
    }

    /// Like [`range`](Self::range) but **lazy** — see [`prefix_iter`](Self::prefix_iter).
    pub fn range_iter<'a>(
        &'a self,
        lo: &'a str,
        hi: &'a str,
    ) -> impl Iterator<Item = (String, u64)> + 'a {
        let mut stream = self.map.range().ge(lo).lt(hi).into_stream();
        std::iter::from_fn(move || {
            stream
                .next()
                .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), v))
        })
    }

    /// All `(key, id)` pairs within Levenshtein edit distance `max_distance` of `query`, in
    /// lexicographic order — typo-tolerant lookup / fuzzy autocomplete. The whole FST is walked by the
    /// edit-distance automaton (no full scan of the key set). Returns [`IndexError::Automaton`] if the
    /// automaton for this `query` and `max_distance` would be too large (lower `max_distance`).
    pub fn fuzzy(&self, query: &str, max_distance: u32) -> Result<Vec<(String, u64)>, IndexError> {
        Ok(self.fuzzy_iter(query, max_distance)?.collect())
    }

    /// Like [`fuzzy`](Self::fuzzy) but **lazy** — see [`prefix_iter`](Self::prefix_iter). The
    /// automaton is built eagerly (so a too-large one still errors up front); only the walk is lazy.
    pub fn fuzzy_iter(
        &self,
        query: &str,
        max_distance: u32,
    ) -> Result<impl Iterator<Item = (String, u64)> + '_, IndexError> {
        let lev = Levenshtein::new(query, max_distance)
            .map_err(|e| IndexError::Automaton(e.to_string()))?;
        // Pass the automaton by value so the stream owns it — a `&lev` would borrow a local.
        let mut stream = self.map.search(lev).into_stream();
        Ok(std::iter::from_fn(move || {
            stream
                .next()
                .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), v))
        }))
    }

    /// All `(key, id)` pairs whose key contains `query` as a subsequence — its characters appear in
    /// order but not necessarily contiguously (e.g. `"ace"` matches `"abcde"`) — in lexicographic
    /// order. Useful for fuzzy/abbreviation matching. Matching is by **character**, so a multi-byte
    /// character matches only as a whole (`"é"` does not match `"àΩ"`, whose bytes contain both of
    /// its own).
    ///
    /// Cost is not the `O(query length)` of the seeking queries: the automaton has no prefix to seek
    /// on, so the traversal visits the FST's nodes and is linear in the index, not in the answer.
    pub fn subsequence(&self, query: &str) -> Vec<(String, u64)> {
        self.subsequence_iter(query).collect()
    }

    /// Like [`subsequence`](Self::subsequence) but **lazy** — see
    /// [`prefix_iter`](Self::prefix_iter).
    pub fn subsequence_iter<'a>(
        &'a self,
        query: &'a str,
    ) -> impl Iterator<Item = (String, u64)> + 'a {
        let mut stream = self
            .map
            .search(crate::subsequence::UnicodeSubsequence::new(query))
            .into_stream();
        std::iter::from_fn(move || {
            stream
                .next()
                .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), v))
        })
    }

    /// The smallest `(key, id)` with `key >= query` (the *successor*), or `None` if every key is
    /// smaller. `O(query length)` — it seeks the FST, never scans the key set.
    pub fn successor(&self, query: &str) -> Option<(String, u64)> {
        let mut stream = self.map.range().ge(query).into_stream();
        stream
            .next()
            .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), v))
    }

    /// The largest `(key, id)` with `key <= query` (the *predecessor*), or `None` if every key is
    /// larger. `O(query length)`: if `query` is present it is its own predecessor; otherwise the answer
    /// sits one rank below the smallest key greater than `query` (ids are the sorted rank).
    pub fn predecessor(&self, query: &str) -> Option<(String, u64)> {
        if let Some(id) = self.id(query) {
            return Some((query.to_owned(), id));
        }
        // Rank of the smallest key strictly greater than `query` == number of keys below `query`.
        let mut stream = self.map.range().gt(query).into_stream();
        let rank_above = stream.next().map_or(self.len() as u64, |(_, v)| v);
        rank_above
            .checked_sub(1)
            .and_then(|r| self.key(r).map(|k| (k, r)))
    }

    /// The id the first key **not less than** `query` has — equivalently, how many keys sort below
    /// it. `id` answers only for keys that are present; this answers for any string, which is what
    /// a caller paginating, bucketing or binary-searching an id space actually needs.
    ///
    /// Returns [`len`](Self::len) when every key sorts below `query`, so the result is always a
    /// valid insertion point in `0..=len`. Comparison is on UTF-8 bytes, which is the order the ids
    /// were assigned in.
    ///
    /// Costs 479 ns against 238 ns for [`id`](Self::id) on the same key, measured on the
    /// 479 823-word `/usr/share/dict/words`. The factor of two is a seek that has to be able to
    /// stop between keys where `id` can stop at one.
    ///
    /// ```
    /// use lexindex::StringIndex;
    /// let idx = StringIndex::build(["apple", "banana", "cherry"])?;
    /// assert_eq!(idx.lower_bound("banana"), 1); // present: its own id
    /// assert_eq!(idx.lower_bound("bb"), 2);     // absent: where it would go
    /// assert_eq!(idx.lower_bound("zzz"), 3);    // past the end: len
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    pub fn lower_bound(&self, query: &str) -> u64 {
        self.rank_of_first_ge(query.as_bytes())
    }

    /// How many keys satisfy `lo ≤ key < hi` — the count [`range`](Self::range) would return,
    /// without decoding a single key. Two order lookups rather than a walk over the matches, so it
    /// costs the same on a range of three keys as on one of three million.
    ///
    /// Zero when `hi ≤ lo`.
    pub fn range_count(&self, lo: &str, hi: &str) -> u64 {
        self.lower_bound(hi).saturating_sub(self.lower_bound(lo))
    }

    /// The **contiguous** id range of the keys starting with `prefix`.
    ///
    /// Ids are assigned in lexicographic order and keys sharing a prefix are adjacent in that
    /// order, so every match is an id in one half-open interval — which makes a prefix a slice of
    /// the id space, usable as an array range or a bitset window rather than a set of ids to test
    /// one at a time. Empty (`start == end`) when nothing matches; `0..len` for an empty prefix.
    ///
    /// Two order lookups, 420 ns on a three-byte prefix of a real word against 238 ns for
    /// [`id`](Self::id) on the whole word -- so a prefix costs less than twice a point lookup no
    /// matter how many keys carry it.
    ///
    /// ```
    /// use lexindex::StringIndex;
    /// let idx = StringIndex::build(["apple", "apricot", "banana"])?;
    /// assert_eq!(idx.prefix_id_range("ap"), 0..2);
    /// assert_eq!(idx.prefix_id_range("z"), 3..3);
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    pub fn prefix_id_range(&self, prefix: &str) -> std::ops::Range<u64> {
        let start = self.rank_of_first_ge(prefix.as_bytes());
        // The exclusive end of a prefix range is the first key that does not carry the prefix:
        // the same bytes with the last one incremented. A trailing `0xff` cannot appear in UTF-8,
        // so the carry loop is unreachable for a `&str` -- it is here because the invariant that
        // makes it unreachable belongs to the caller's type, not to this function.
        let mut upper = prefix.as_bytes().to_vec();
        let end = loop {
            match upper.pop() {
                Some(0xff) => continue,
                Some(b) => {
                    upper.push(b + 1);
                    break self.rank_of_first_ge(&upper);
                }
                None => break self.len() as u64,
            }
        };
        start..end.max(start)
    }

    /// How many keys start with `prefix` — [`prefix_id_range`](Self::prefix_id_range)'s width.
    pub fn prefix_count(&self, prefix: &str) -> u64 {
        let r = self.prefix_id_range(prefix);
        r.end - r.start
    }

    /// The value stored for the first key `≥ query`, which is that key's rank, or `len` if there is
    /// none. Every order statistic above is this function.
    fn rank_of_first_ge(&self, query: &[u8]) -> u64 {
        self.map
            .range()
            .ge(query)
            .into_stream()
            .next()
            .map_or(self.len() as u64, |(_, v)| v)
    }

    /// All `(key, id)` pairs in lexicographic (= id) order, **lazily**: the transducer is streamed
    /// once, so nothing is materialised up front and no key is decoded twice. Prefer this to
    /// `prefix("")` when the index is large.
    pub fn iter(&self) -> impl Iterator<Item = (String, u64)> + '_ {
        // `fst` streams are `Streamer`, not `Iterator`; adapt one via `from_fn`, decoding to owned data
        // so no borrow of the stream escapes.
        let mut stream = self.map.stream();
        std::iter::from_fn(move || {
            stream
                .next()
                .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), v))
        })
    }

    /// [`iter`](Self::iter) resumed **after** `after`, which is excluded even when it is in the
    /// index — the cursor form: hand back the last key you processed and get the rest.
    /// [`range_iter`](Self::range_iter) covers a bounded range; this is the one that runs to the
    /// end. Seeking is `O(after.len())` and the stream then runs at full speed, so a scan split
    /// into chunks pays one seek per chunk instead of a walk per key, which is what the Python
    /// `__iter__` does (a `#[pyclass]` cannot hold a stream borrowing the index across `__next__`).
    ///
    /// ```
    /// use lexindex::StringIndex;
    /// let idx = StringIndex::build(["apple", "apricot", "banana"]).unwrap();
    /// let rest: Vec<_> = idx.iter_after("apricot").collect();
    /// assert_eq!(rest, [("banana".to_string(), 2)]);
    /// ```
    pub fn iter_after<'a>(&'a self, after: &'a str) -> impl Iterator<Item = (String, u64)> + 'a {
        let mut stream = self.map.range().gt(after).into_stream();
        std::iter::from_fn(move || {
            stream
                .next()
                .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), v))
        })
    }

    /// Serialise to a self-describing blob: `[magic 4][fst bytes]` — the FST *is* the whole index.
    pub fn to_bytes(&self) -> Vec<u8> {
        let map_bytes = self.map.as_fst().as_bytes();
        let mut out = Vec::with_capacity(4 + map_bytes.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(map_bytes);
        out
    }

    /// Length of the [`to_bytes`](Self::to_bytes) blob in bytes, without producing it;
    /// [`save`](Self::save) writes exactly this many.
    pub fn serialized_len(&self) -> usize {
        MAGIC.len() + self.map.as_fst().as_bytes().len()
    }

    /// Reconstruct an index from [`StringIndex::to_bytes`] output (copies the blob into owned memory).
    ///
    /// The whole FST is checksum-verified, which costs one `O(blob)` pass — the same order as the
    /// copy this method already makes; [`load_mmap`](Self::load_mmap) skips it to stay instant (see
    /// its caveat). That pass rejects **accidental** corruption: `fst`'s own reader validates only
    /// the framing and warns that a structurally-plausible but corrupt body "will probably panic"
    /// on traversal, and a flipped or truncated byte fails the checksum long before any traversal.
    ///
    /// It is not a defence against a **crafted** blob, and this method does not promise one. The
    /// checksum is public and deterministic, so bytes chosen to carry a matching one reach `fst`'s
    /// node decoder with an invalid body: a 44-byte input found by the fuzz target that used to
    /// live in `fuzz/` panics inside this crate's own rank spot-check, before the caller ever runs
    /// a query. `fst` is safe Rust throughout, so the worst case stays a panic or a wrong answer,
    /// never an out-of-bounds read — which is why this is a safe `fn`, as every loader in the crate
    /// has been since 1.0. What it is not is *total*: the perfect-hash loaders answer a crafted blob
    /// with an `Err`, and this one may panic instead. Blobs from an untrusted source go through
    /// [`from_untrusted_bytes`](Self::from_untrusted_bytes), which makes that check.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, IndexError> {
        Self::from_shared(SharedBytes::copy_of(bytes), true)
    }

    /// Reconstruct from bytes **someone else wrote**, validating the transducer before any query
    /// can reach it. Slower than [`from_bytes`](Self::from_bytes) and total where that one is not.
    ///
    /// [`from_bytes`](Self::from_bytes) documents what it does not defend against: `fst`'s node
    /// decoder is safe Rust but not total, the checksum in front of it is public and recomputable,
    /// and a blob crafted to carry a matching one can panic instead of returning. This method
    /// closes that gap in the only two ways available from outside `fst`.
    ///
    /// It **checks the transducer as a graph** rather than spot-checking it, in time proportional
    /// to its nodes and transitions and never to the keys they spell — `fst` documents a billion
    /// strings in 896 bytes, and a loader that streamed them would be the denial of service it
    /// exists to prevent. Every node reachable from the root is decoded once and every transition
    /// read, so a node that would panic a query panics here instead, where it is caught. Every
    /// transition must point strictly *below* the node holding it, which is how `fst` lays nodes
    /// out and what makes the walk terminate on bytes that were not laid out that way at all.
    /// Every accepted path must spell valid UTF-8, so [`key`](Self::key) is total on what loads:
    /// `fst` stores byte strings, and a blob with a non-UTF-8 key passes every check `fst` makes.
    /// And the outputs must be ranks by construction — a final node carries none of its own and
    /// each transition carries exactly the number of keys its node spells before it, which is what
    /// the builder writes and what makes value `i` mean "the `i`-th key in byte order" — so a blob
    /// whose values are a *permutation* of the ranks, or whose footer claims a length its graph
    /// does not spell, is refused here and accepted by [`from_bytes`](Self::from_bytes), which
    /// only samples both ends.
    ///
    /// And it **measures every node before `fst` decodes it**. The root address the footer names,
    /// and every transition target the walk reaches, are checked against the blob first — from the
    /// fields that decide how many bytes a node occupies, so a node claiming more than sit below
    /// it, or a transition whose delta would be subtracted past the blob's start, is refused
    /// before `fst` is handed the address. The refusal is therefore an [`IndexError::Format`] and
    /// not a caught panic, and it stays one under `panic = "abort"`, where there is nothing to
    /// catch with. A [`catch_unwind`](std::panic::catch_unwind) remains around the walk as a
    /// backstop for a decode this crate has not modelled; should it ever fire the caller still
    /// gets an `Err`, but the process-wide panic hook runs on the way out and prints to stderr.
    /// Nothing is suppressed, because the hook is global and another thread's panic is not this
    /// loader's to silence.
    ///
    /// What it costs is two decodes of every node and the checksum: 22.9 ms against
    /// 0.7 ms for the owned load, on the 479 823-word `/usr/share/dict/words`, or
    /// 48 ns per key and 32× the load it replaces. That ratio is the whole
    /// design — it is a price worth paying
    /// once for a blob from a stranger and not worth paying at all for one of your own, so use
    /// [`from_bytes`](Self::from_bytes) for the latter.
    ///
    /// ```
    /// use lexindex::StringIndex;
    /// let blob = StringIndex::build(["apple", "banana"])?.to_bytes();
    /// assert_eq!(StringIndex::from_untrusted_bytes(&blob)?.id("banana"), Some(1));
    /// assert!(StringIndex::from_untrusted_bytes(b"BIX4 and nonsense").is_err());
    /// # Ok::<(), lexindex::IndexError>(())
    /// ```
    pub fn from_untrusted_bytes(bytes: &[u8]) -> Result<Self, IndexError> {
        Self::from_shared_untrusted(SharedBytes::copy_of(bytes))
    }

    /// [`from_untrusted_bytes`](Self::from_untrusted_bytes) over any byte source: the owned copy
    /// that method makes, the file [`load_untrusted`](Self::load_untrusted) reads, or the mapping
    /// [`load_mmap_untrusted`](Self::load_mmap_untrusted) borrows.
    fn from_shared_untrusted(blob: SharedBytes) -> Result<Self, IndexError> {
        // `AssertUnwindSafe` because nothing crosses the boundary on the panic path: the half-built
        // index is dropped inside, and the caller gets an `Err` that borrows nothing from it.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            // Structure before content, so a malformed transducer is *diagnosed* rather than
            // survived: `from_shared`'s own rank spot-check walks the very nodes that can panic, so
            // running it first would leave `catch_unwind` as the only thing standing between a
            // crafted blob and an abort. The checksum runs after the walk for the same reason --
            // it reads the whole blob, and is worth doing only once the layout is known good.
            let idx = Self::from_shared(blob, false)?;
            idx.validate()?;
            idx.map.as_fst().verify()?;
            Ok(idx)
        }))
        .map_err(|_| IndexError::Format("fst node decoder panicked on this blob"))?
    }

    /// Check the transducer as a graph — layout, UTF-8, ranks, length — in time proportional to
    /// its nodes and transitions, never to the keys they spell.
    ///
    /// Two sweeps over the addresses reachable from the root. `fst` writes a node after its
    /// targets, so a transition must point strictly below the node holding it: parents have the
    /// larger addresses and children the smaller, which is what lets each sweep visit every node
    /// after the ones it depends on, and what rules out a cycle.
    ///
    /// **Downwards**, parents first: reachability, the layout rule, and UTF-8. Two paths can reach
    /// one node at a character boundary and inside a character, so what is propagated is the *set*
    /// of decoder states a node is reachable in, a bit per state; every transition byte must be
    /// legal from every state in the set, and a final node — a key ends here — must be reachable
    /// at the boundary only.
    ///
    /// **Upwards**, children first: the outputs. The builder puts the whole of a key's rank on the
    /// transitions leading to it: a final node carries no output of its own, and the `i`-th
    /// transition out of a node carries exactly the number of keys the node spells before it — one
    /// if the node is final, plus the size of each earlier subtree. Sizes are summed here from the
    /// leaves up, and the root's must be the length in the footer.
    ///
    /// Together these say that streaming the transducer yields keys in byte order with values
    /// `0, 1, 2, …`, every key decodes as a `str`, and `len` is honest — without streaming it.
    fn validate(&self) -> Result<(), IndexError> {
        let fst = self.map.as_fst();
        // Before `fst` decodes anything: the root address it will decode *from*. `Fst::new` reads
        // the same footer bytes and then checks them only when the address is zero -- its
        // `(root == EMPTY && len != 36) && root + 21 != len` short-circuits on the first conjunct
        // -- so a blob naming a root past its own end is accepted there, and `Fst::root` indexes
        // the blob with it. That is the panic `panicking-1.0.0-string.bix` carries: address 881
        // into 107 bytes, raised by `fst.root()` itself, which is why the bound cannot be read off
        // the node.
        let bytes = fst.as_bytes();
        let version = fst_bounds::version(bytes);
        let root = fst_bounds::root_addr(bytes)
            .ok_or(IndexError::Format("fst node address is outside the blob"))?;
        // One byte per blob byte up to the root: the UTF-8 states a node is reachable in, zero
        // where no node is reachable. State 0 is a character boundary, so bit 0 alone is "at a
        // boundary, only".
        let mut states = vec![0u8; root + 1];
        states[root] = 1;
        for addr in (0..=root).rev() {
            let reached = states[addr];
            if reached == 0 {
                continue;
            }
            // Every address `fst` is handed is checked first: the root above, and each
            // transition's target where the walk reaches it.
            if !fst_bounds::node_fits(bytes, version, addr) {
                return Err(IndexError::Format("fst node does not fit the blob"));
            }
            let node = fst.node(addr);
            if node.is_final() && reached != 1 {
                return Err(IndexError::Format("fst key ends inside a UTF-8 character"));
            }
            for t in node.transitions() {
                if t.addr >= addr {
                    return Err(IndexError::Format(
                        "fst transition does not point below its own node",
                    ));
                }
                let mut from = reached;
                while from != 0 {
                    let state = from.trailing_zeros() as u8;
                    from &= from - 1;
                    let next = utf8_step(state, t.inp)
                        .ok_or(IndexError::Format("fst key is not UTF-8"))?;
                    states[t.addr] |= 1 << next;
                }
            }
        }
        // A dense index over the reachable addresses — a bitset with prefix popcounts — keeps the
        // subtree sizes at one word per node rather than one per blob byte.
        let words = root / 64 + 1;
        let mut bits = vec![0u64; words];
        let mut below = vec![0u64; words + 1];
        for (w, chunk) in states.chunks(64).enumerate() {
            let mut word = 0u64;
            for (i, &s) in chunk.iter().enumerate() {
                if s != 0 {
                    word |= 1 << i;
                }
            }
            bits[w] = word;
            below[w + 1] = below[w] + u64::from(word.count_ones());
        }
        drop(states);
        let index = |addr: usize| {
            let seen_in_word = bits[addr / 64] & ((1u64 << (addr % 64)) - 1);
            (below[addr / 64] + u64::from(seen_in_word.count_ones())) as usize
        };
        let mut size = vec![0u64; below[words] as usize];
        for (w, &reachable) in bits.iter().enumerate() {
            let mut word = reachable;
            while word != 0 {
                let addr = w * 64 + word.trailing_zeros() as usize;
                word &= word - 1;
                debug_assert!(fst_bounds::node_fits(bytes, version, addr), "checked above");
                let node = fst.node(addr);
                if node.is_final() && node.final_output().value() != 0 {
                    return Err(IndexError::Format("fst value is not the key's rank"));
                }
                let mut keys = u64::from(node.is_final());
                let mut prev: Option<u8> = None;
                for t in node.transitions() {
                    if prev.is_some_and(|p| t.inp <= p) {
                        return Err(IndexError::Format(
                            "fst transitions are not in increasing byte order",
                        ));
                    }
                    prev = Some(t.inp);
                    if t.out.value() != keys {
                        return Err(IndexError::Format("fst value is not the key's rank"));
                    }
                    keys = keys
                        .checked_add(size[index(t.addr)])
                        .ok_or(IndexError::Format("fst key count overflows"))?;
                }
                size[index(addr)] = keys;
            }
        }
        if size[index(root)] != self.map.len() as u64 {
            return Err(IndexError::Format(
                "fst holds a different number of keys than its header says",
            ));
        }
        Ok(())
    }

    /// Reconstruct from a shared byte source, borrowing the FST from it without copying. Backs both the
    /// owned [`from_bytes`](StringIndex::from_bytes) and the zero-copy
    /// [`load_mmap`](StringIndex::load_mmap). `verify` runs the FST's `O(blob)` checksum pass — on
    /// for owned loads, off for mmap so it stays instant.
    fn from_shared(blob: SharedBytes, verify: bool) -> Result<Self, IndexError> {
        let bytes = blob.as_ref();
        if bytes.len() < 4 || &bytes[0..4] != MAGIC {
            return Err(IndexError::Format("bad magic or truncated header"));
        }
        let map = Map::new(
            blob.subslice(4, blob.len())
                .ok_or(IndexError::Format("fst range out of range"))?,
        )?;
        if verify {
            map.as_fst().verify()?;
            Self::verify_ranks(&map)?;
        }
        Self::from_map(map)
    }

    /// The index over `map`, with the walks' layout read from its footer -- refused when the footer
    /// names a root outside the blob, which `Fst::new` lets through.
    fn from_map(map: Map<SharedBytes>) -> Result<Self, IndexError> {
        let layout = Layout::of(map.as_fst().as_bytes())
            .ok_or(IndexError::Format("fst node address is outside the blob"))?;
        Ok(Self {
            map,
            layout,
            first: OnceLock::new(),
        })
    }

    /// The lexindex invariant on top of a valid FST: the value stored for the `i`-th key in sorted
    /// order is exactly `i`. `fst` guarantees memory safety for any structurally valid map, but a
    /// map with other values would answer wrong ids and defeat the rank-walk. A full walk costs
    /// ~80 ns/key (measured: 0.7 → 40 ms on the 479 823-word dictionary, 58× the owned load), so
    /// this is a spot check at both ends instead: the first key's value must be 0 and the rank-walk
    /// to `len - 1` must succeed, which pins the range of the outputs. A map whose values are a
    /// *permutation* of the ranks still passes — and still cannot violate memory safety; it answers
    /// wrong ids, and [`key`](Self::key) checks its arithmetic rather than trusting it.
    fn verify_ranks(map: &Map<SharedBytes>) -> Result<(), IndexError> {
        let len = map.len() as u64;
        if len == 0 {
            return Ok(());
        }
        let first = map.stream().next().map(|(_, v)| v);
        if first != Some(0) || rank_walk(map.as_fst(), len - 1).is_none() {
            return Err(IndexError::Format(
                "string-index: FST values are not the sorted ranks",
            ));
        }
        Ok(())
    }

    /// Write the index to `path` — the same bytes as [`to_bytes`](Self::to_bytes), streamed
    /// straight from the FST's own buffer, so saving never assembles a serialised copy.
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), IndexError> {
        crate::blob::write_atomically_with(path.as_ref(), |w| Ok(self.write_to(w)?))
    }

    /// The [`to_bytes`](Self::to_bytes) blob streamed into `w`, from the FST's own bytes.
    pub(crate) fn write_to(&self, w: &mut dyn std::io::Write) -> std::io::Result<()> {
        w.write_all(MAGIC)?;
        w.write_all(self.map.as_fst().as_bytes())
    }

    /// Load an index previously written with [`StringIndex::save`] (reads the whole file into memory).
    pub fn load(path: impl AsRef<std::path::Path>) -> Result<Self, IndexError> {
        Self::from_shared(SharedBytes::from_owned(std::fs::read(path)?), true)
    }

    /// [`load`](Self::load) for a file **someone else wrote**: the bytes go through
    /// [`from_untrusted_bytes`](Self::from_untrusted_bytes), whose validation and cost this
    /// inherits. For a file too large to read into memory there is
    /// [`load_mmap_untrusted`](Self::load_mmap_untrusted), under `load_mmap`'s obligation.
    pub fn load_untrusted(path: impl AsRef<std::path::Path>) -> Result<Self, IndexError> {
        Self::from_shared_untrusted(SharedBytes::from_owned(std::fs::read(path)?))
    }

    /// **Zero-copy load**: memory-map the file and borrow the index directly from the mapped pages —
    /// no read into RAM, so a multi-gigabyte index is ready instantly and its pages are shared across
    /// processes by the OS page cache. `key(id)` still returns an owned `String`; all other queries
    /// borrow the map.
    ///
    /// # Safety
    /// The mapped bytes are borrowed, not copied, so the file **must not be modified or truncated
    /// by anyone — this process or another — for as long as the returned index (or anything derived
    /// from it) is alive**. A concurrent write through any handle changes memory Rust believes is
    /// immutable, and a truncation makes the mapping fault; neither is something this function can
    /// check, which is why it is `unsafe` (`memmap2::Mmap::map` is `unsafe` for exactly this
    /// reason). lexindex blobs are written once and never updated in place, so a normal
    /// `save` → `load_mmap` workflow satisfies this; publishing new versions under new paths, or
    /// [`load`](Self::load), keeps it safe without the obligation.
    #[cfg(feature = "mmap")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mmap")))]
    pub unsafe fn load_mmap(path: impl AsRef<std::path::Path>) -> Result<Self, IndexError> {
        let file = std::fs::File::open(path)?;
        // SAFETY: forwarded to this function's own contract — the caller guarantees the file is
        // not mutated while the mapping lives.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        Self::from_shared(SharedBytes::from_mmap(std::sync::Arc::new(mmap)), false)
    }

    /// [`load_mmap`](Self::load_mmap) plus the checksum [`load`](Self::load) makes: one pass over
    /// the mapping at load, so the load costs a read of the file — but the pages stay shared and
    /// nothing is copied, which is what separates it from `load` on a multi-gigabyte blob. For a
    /// file you wrote but did not carry yourself.
    ///
    /// # Safety
    /// The same obligation as [`load_mmap`](Self::load_mmap): the file must not change while the
    /// index is alive. The checksum is computed once, at load, and says nothing about later.
    #[cfg(feature = "mmap")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mmap")))]
    pub unsafe fn load_mmap_verified(
        path: impl AsRef<std::path::Path>,
    ) -> Result<Self, IndexError> {
        let file = std::fs::File::open(path)?;
        // SAFETY: forwarded to this function's own contract.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        Self::from_shared(SharedBytes::from_mmap(std::sync::Arc::new(mmap)), true)
    }

    /// [`load_mmap`](Self::load_mmap) for a file **someone else wrote** and you cannot afford to
    /// copy: the validation of [`from_untrusted_bytes`](Self::from_untrusted_bytes) over the
    /// mapping, pages shared, nothing copied.
    ///
    /// # Safety
    /// The same obligation as [`load_mmap`](Self::load_mmap), and it weighs more here: the
    /// validation reads the mapping once and trusts what it saw, so a file that changes afterwards
    /// — the stranger's, if they can still write it — is exactly what the obligation forbids. Map
    /// a copy you own.
    #[cfg(feature = "mmap")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mmap")))]
    pub unsafe fn load_mmap_untrusted(
        path: impl AsRef<std::path::Path>,
    ) -> Result<Self, IndexError> {
        let file = std::fs::File::open(path)?;
        // SAFETY: forwarded to this function's own contract.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        Self::from_shared_untrusted(SharedBytes::from_mmap(std::sync::Arc::new(mmap)))
    }
}

impl PrefixWalk for StringIndex {
    #[inline(always)]
    fn prefixes(&self, query: &str, f: impl FnMut(usize, u64)) {
        self.for_each_common_prefix(query, f);
    }
}

/// The rank-walk behind [`StringIndex::key`], over the raw FST so the load-time rank check can run
/// it before an index exists.
fn rank_walk(fst: &fst::raw::Fst<SharedBytes>, id: u64) -> Option<String> {
    let mut node = fst.root();
    let mut acc: u64 = 0;
    let mut key: Vec<u8> = Vec::new();
    loop {
        if node.is_final() && acc.checked_add(node.final_output().value()) == Some(id) {
            return String::from_utf8(key).ok();
        }
        // Transitions are in increasing byte order — increasing subtree-minimum rank. The subtree
        // holding `id` is the last one whose minimum (`acc + out`) does not exceed it; outputs
        // are non-decreasing in transition order, so binary search finds it. Dictionary FSTs
        // fan out ~50 ways near the root, where this beats the linear scan most (measured
        // 1.77× on whole-dictionary `keys_of`).
        let n = node.len();
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if acc
                .checked_add(node.transition(mid).out.value())
                .is_some_and(|min| min <= id)
            {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            return None; // no transition qualifies ⇒ `id` is out of range
        }
        let t = node.transition(lo - 1);
        acc = acc.checked_add(t.out.value())?;
        key.push(t.inp);
        node = fst.node(t.addr);
    }
}

/// One byte of the UTF-8 decoder, over the states `core::str::from_utf8` recognises: `0` is a
/// character boundary; `1` wants one continuation byte; `2` wants one from `A0..=BF` (after `E0`,
/// no overlongs); `3` wants two; `4` wants one from `80..=9F` (after `ED`, no surrogates); `5`
/// wants two, the first from `90..=BF` (after `F0`, no overlongs); `6` wants three; `7` wants two,
/// the first from `80..=8F` (after `F4`, nothing past U+10FFFF). `None` is a byte the state does
/// not accept.
fn utf8_step(state: u8, byte: u8) -> Option<u8> {
    Some(match (state, byte) {
        (0, 0x00..=0x7f) | (1, 0x80..=0xbf) => 0,
        (0, 0xc2..=0xdf) | (2, 0xa0..=0xbf) | (3, 0x80..=0xbf) | (4, 0x80..=0x9f) => 1,
        (0, 0xe0) => 2,
        (0, 0xe1..=0xec | 0xee..=0xef) | (5, 0x90..=0xbf) | (6, 0x80..=0xbf) | (7, 0x80..=0x8f) => {
            3
        }
        (0, 0xed) => 4,
        (0, 0xf0) => 5,
        (0, 0xf1..=0xf3) => 6,
        (0, 0xf4) => 7,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> StringIndex {
        StringIndex::build(["banana", "apple", "apricot", "cherry", "apple"]).unwrap()
    }

    #[test]
    fn ids_are_sorted_rank_and_reversible() {
        let idx = sample();
        assert_eq!(idx.len(), 4); // duplicate "apple" deduped
        assert!(!idx.is_empty());
        // sorted: apple(0) apricot(1) banana(2) cherry(3)
        assert_eq!(idx.id("apple"), Some(0));
        assert_eq!(idx.id("banana"), Some(2));
        assert_eq!(idx.id("missing"), None);
        assert!(idx.contains("cherry") && !idx.contains("durian"));
        assert_eq!(idx.key(1).as_deref(), Some("apricot"));
        assert_eq!(idx.key(99), None);
    }

    #[test]
    fn the_prefixes_of_a_query_agree_with_a_linear_scan() {
        let mut keys: Vec<String> = [
            "", "a", "a\u{0}", "ap", "app", "apple", "apples", "b", "é", "éc", "école",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        keys.sort_unstable();
        let idx = StringIndex::build(&keys).unwrap();
        for q in [
            "",
            "a",
            "a\u{0}b",
            "app",
            "apples!",
            "éc",
            "école!",
            "z",
            "apple\u{10FFFF}",
        ] {
            // Prefixes of `q` sort by length, so the scan is already shortest first.
            let want: Vec<(String, u64)> = keys
                .iter()
                .zip(0u64..)
                .filter(|(k, _)| q.starts_with(k.as_str()))
                .map(|(k, id)| (k.clone(), id))
                .collect();
            assert_eq!(idx.common_prefix(q), want, "{q:?}");
            assert_eq!(idx.longest_prefix(q), want.last().cloned(), "{q:?}");
        }
    }

    #[test]
    fn prefix_and_range_queries() {
        let idx = sample();
        let ap: Vec<String> = idx.prefix("ap").into_iter().map(|(k, _)| k).collect();
        assert_eq!(ap, vec!["apple", "apricot"]);
        assert!(idx.prefix("z").is_empty());
        let r: Vec<String> = idx
            .range("apricot", "cherry")
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(r, vec!["apricot", "banana"]); // [lo, hi)
    }

    #[test]
    fn fuzzy_search_tolerates_typos() {
        let idx = sample(); // apple, apricot, banana, cherry
        // one insertion away from "apple"
        let near: Vec<String> = idx
            .fuzzy("aple", 1)
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(near, vec!["apple"]);
        // one deletion away from "apricot"
        assert!(
            idx.fuzzy("aprcot", 2)
                .unwrap()
                .iter()
                .any(|(k, _)| k == "apricot")
        );
        // distance 0 is exact: a non-key returns nothing, a key returns itself with its id
        assert!(idx.fuzzy("zzz", 0).unwrap().is_empty());
        assert_eq!(
            idx.fuzzy("banana", 0).unwrap(),
            vec![("banana".to_string(), 2)]
        );
    }

    #[test]
    fn subsequence_matches_non_contiguous() {
        let idx = sample();
        // "ap" is an (in-order) subsequence of apple and apricot only
        let ap: Vec<String> = idx.subsequence("ap").into_iter().map(|(k, _)| k).collect();
        assert_eq!(ap, vec!["apple", "apricot"]);
        // "ae" matches apple (a…e) but not apricot (no trailing e)
        let ae: Vec<String> = idx.subsequence("ae").into_iter().map(|(k, _)| k).collect();
        assert_eq!(ae, vec!["apple"]);
    }

    /// A multi-byte query character must match a whole haystack character, not its bytes scattered
    /// across two: `é` is `[C3 A9]` and `àΩ` is `[C3 A0 CE A9]`, which a byte-level subsequence
    /// automaton (fst's own) accepts.
    #[test]
    fn subsequence_is_character_aligned() {
        let idx = StringIndex::build(["àΩ", "café", "èé", "ĉ"]).unwrap();
        let hits: Vec<String> = idx.subsequence("é").into_iter().map(|(k, _)| k).collect();
        assert_eq!(hits, vec!["café".to_string(), "èé".to_string()]);
        assert!(idx.subsequence("Ω").iter().any(|(k, _)| k == "àΩ")); // whole characters still match
    }

    #[test]
    fn predecessor_successor_and_iter() {
        let idx = sample(); // apple(0) apricot(1) banana(2) cherry(3)
        // successor: smallest key >= query
        assert_eq!(idx.successor("apple"), Some(("apple".into(), 0))); // present -> itself
        assert_eq!(idx.successor("ba"), Some(("banana".into(), 2))); // between apricot and banana
        assert_eq!(idx.successor("a"), Some(("apple".into(), 0))); // before all -> first
        assert_eq!(idx.successor("zzz"), None); // after all
        // predecessor: largest key <= query
        assert_eq!(idx.predecessor("cherry"), Some(("cherry".into(), 3))); // present -> itself
        assert_eq!(idx.predecessor("ba"), Some(("apricot".into(), 1))); // between apricot and banana
        assert_eq!(idx.predecessor("zzz"), Some(("cherry".into(), 3))); // after all -> last
        assert_eq!(idx.predecessor("a"), None); // before all
        // iter yields every (key, id) in sorted order, lazily
        let all: Vec<(String, u64)> = idx.iter().collect();
        assert_eq!(
            all,
            vec![
                ("apple".into(), 0),
                ("apricot".into(), 1),
                ("banana".into(), 2),
                ("cherry".into(), 3),
            ]
        );
        // empty index has neither neighbour and an empty iterator
        let empty = StringIndex::build(Vec::<String>::new()).unwrap();
        assert_eq!(empty.successor("x"), None);
        assert_eq!(empty.predecessor("x"), None);
        assert_eq!(empty.iter().count(), 0);
    }

    #[test]
    fn lazy_iterators_match_their_eager_forms() {
        let keys: Vec<String> = (0..300).map(|i| format!("item-{i:04}")).collect();
        let idx = StringIndex::build(&keys).unwrap();

        // Each *_iter is the same sequence as the Vec-returning form...
        assert_eq!(
            idx.prefix_iter("item-01").collect::<Vec<_>>(),
            idx.prefix("item-01")
        );
        assert_eq!(
            idx.range_iter("item-0010", "item-0020").collect::<Vec<_>>(),
            idx.range("item-0010", "item-0020")
        );
        assert_eq!(
            idx.subsequence_iter("i0").collect::<Vec<_>>(),
            idx.subsequence("i0")
        );
        assert_eq!(
            idx.fuzzy_iter("item-0100", 1).unwrap().collect::<Vec<_>>(),
            idx.fuzzy("item-0100", 1).unwrap()
        );

        // ...and `.take(n)` is exactly its first n, which is what a bounded autocomplete needs.
        let full = idx.prefix("item-01");
        assert_eq!(full.len(), 100); // item-0100..item-0199
        for n in [0usize, 1, 7, 100, 500] {
            assert_eq!(
                idx.prefix_iter("item-01").take(n).collect::<Vec<_>>(),
                full[..n.min(full.len())]
            );
        }
    }

    #[test]
    fn iter_after_resumes_a_scan_without_repeating_the_cursor() {
        let keys: Vec<String> = (0..300).map(|i| format!("item-{i:04}")).collect();
        let idx = StringIndex::build(&keys).unwrap();
        let all = idx.iter().collect::<Vec<_>>();

        // Chunking a scan through the cursor reproduces the whole sequence exactly once, which is
        // the property the Python `__iter__` depends on: no key repeated at a chunk seam, none lost.
        for chunk in [1usize, 7, 299, 300, 1000] {
            let mut seen = Vec::new();
            let mut resume: Option<String> = None;
            loop {
                let batch: Vec<_> = match &resume {
                    Some(after) => idx.iter_after(after).take(chunk).collect(),
                    None => idx.iter().take(chunk).collect(),
                };
                if batch.is_empty() {
                    break;
                }
                resume = Some(batch[batch.len() - 1].0.clone());
                seen.extend(batch);
            }
            assert_eq!(seen, all, "chunk size {chunk}");
        }

        // The cursor is exclusive whether or not it is a key, and a cursor past the end is empty.
        assert_eq!(
            idx.iter_after("item-0000").next(),
            Some(("item-0001".into(), 1))
        );
        assert_eq!(
            idx.iter_after("item-0000!").next(),
            Some(("item-0001".into(), 1))
        );
        assert_eq!(idx.iter_after("").count(), 300);
        assert_eq!(idx.iter_after("zzz").count(), 0);
        assert_eq!(
            StringIndex::build([] as [&str; 0])
                .unwrap()
                .iter_after("")
                .count(),
            0
        );
    }

    #[test]
    fn fuzzy_iter_reports_a_too_large_automaton_up_front() {
        let idx = sample();
        // The automaton is built eagerly, so an impossible distance errors before any walking.
        assert!(idx.fuzzy_iter("abcdefghijklmnopqrstuvwxyz", 50).is_err());
    }

    #[test]
    fn roundtrips_through_bytes() {
        let idx = sample();
        let restored = StringIndex::from_bytes(&idx.to_bytes()).unwrap();
        assert_eq!(restored.len(), idx.len());
        for k in ["apple", "apricot", "banana", "cherry"] {
            assert_eq!(restored.id(k), idx.id(k));
        }
        assert_eq!(restored.key(3).as_deref(), Some("cherry"));
    }

    #[test]
    fn save_and_load_roundtrip() {
        let idx = sample();
        let path = std::env::temp_dir().join(format!("lexindex_{}.bix", std::process::id()));
        idx.save(&path).unwrap();
        let loaded = StringIndex::load(&path).unwrap();
        assert_eq!(loaded.id("banana"), Some(2));
        std::fs::remove_file(&path).ok();
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn load_mmap_matches_owned_load() {
        // A non-trivial catalog so the id->key rank-walk descends several FST levels.
        let keys: Vec<String> = (0..50).map(|i| format!("entity-{i:04}")).collect();
        let idx = StringIndex::build(&keys).unwrap();
        let path = std::env::temp_dir().join(format!("lexindex_mmap_{}.bix", std::process::id()));
        idx.save(&path).unwrap();
        // SAFETY: this test owns the file and does not touch it while the map is alive.
        let mapped = unsafe { StringIndex::load_mmap(&path) }.unwrap();
        assert_eq!(mapped.len(), idx.len());
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(mapped.id(k), Some(i as u64)); // forward borrows the mapped FST
            assert_eq!(mapped.key(i as u64).as_deref(), Some(k.as_str())); // reverse decodes from the map
        }
        assert_eq!(mapped.prefix("entity-001").len(), 10); // 0010..0019
        std::fs::remove_file(&path).ok();
    }

    /// The whole point of the untrusted loader: it refuses a blob the owned one accepts.
    ///
    /// A *permutation* of the ranks passes both ends of the spot check — the first key's value is
    /// 0 and some path accumulates `n - 1` — so `from_bytes` loads it and then answers wrong ids.
    /// Only the full stream catches it, and the full stream is what this loader pays for.
    #[test]
    fn the_untrusted_loader_refuses_a_permutation_the_owned_one_takes() {
        fn blob_with_values(values: &[u64]) -> Vec<u8> {
            let mut b = fst::MapBuilder::memory();
            for (i, &v) in values.iter().enumerate() {
                b.insert(format!("key-{i:03}"), v).unwrap();
            }
            let mut out = b"BIX4".to_vec();
            out.extend_from_slice(&b.into_inner().unwrap());
            out
        }
        let permuted = blob_with_values(&[0, 2, 1, 3]);
        let loose = StringIndex::from_bytes(&permuted).expect("the spot check passes");
        assert_eq!(loose.id("key-001"), Some(2), "and it answers a wrong id");
        assert!(StringIndex::from_untrusted_bytes(&permuted).is_err());

        // The same shape with the real ranks passes both, so what is refused is the values.
        let good = blob_with_values(&[0, 1, 2, 3]);
        assert!(StringIndex::from_bytes(&good).is_ok());
        assert_eq!(
            StringIndex::from_untrusted_bytes(&good)
                .unwrap()
                .id("key-001"),
            Some(1)
        );
    }

    /// The wide shapes a handful of keys never compile: a node of more than thirty-two
    /// transitions, which `fst` puts behind a 256-byte index from version 2 on, and addresses too
    /// large to pack in one byte. Both are branches of the bounds check that runs ahead of the
    /// decoder, and one too strict on either would refuse a blob this crate wrote.
    #[test]
    fn the_untrusted_loader_accepts_the_wide_shapes_too() {
        let mut keys: Vec<String> = (0x21u8..=0x7e)
            .map(|b| format!("{}root", b as char))
            .collect();
        keys.extend((0..20_000).map(|i| format!("body-{i:05}-{}", "z".repeat(i % 29))));
        keys.sort();
        let blob = StringIndex::build(&keys).unwrap().to_bytes();
        let back = StringIndex::from_untrusted_bytes(&blob).expect("refused its own blob");
        assert_eq!(back.len(), keys.len());
        for (rank, k) in keys.iter().enumerate() {
            assert_eq!(back.id(k), Some(rank as u64), "{k}");
        }
    }

    /// No false rejections: whatever `to_bytes` writes, the strict loader takes — including the
    /// empty index and a single key, which are the two shapes with special node addresses.
    #[test]
    fn the_untrusted_loader_accepts_every_blob_this_crate_writes() {
        for keys in [
            vec![],
            vec!["only"],
            vec!["a", "b"],
            vec!["", "a", "ab", "abc"],
            vec!["é中🎉", "über", "zebra"],
        ] {
            let idx = StringIndex::build(keys.iter()).unwrap();
            let blob = idx.to_bytes();
            let back = StringIndex::from_untrusted_bytes(&blob)
                .unwrap_or_else(|e| panic!("refused its own blob for {keys:?}: {e}"));
            assert_eq!(back.len(), keys.len());
            // By byte order, which is not the order they are written above: `zebra` starts 0x7a and
            // every non-ASCII key starts 0xc3.
            let mut sorted = keys.clone();
            sorted.sort_unstable();
            for (i, k) in sorted.iter().enumerate() {
                assert_eq!(back.id(k), Some(i as u64), "{k:?} in {sorted:?}");
            }
        }
    }

    /// Bytes that are not an FST at all stop at the magic or the checksum, before the walk.
    #[test]
    fn the_untrusted_loader_refuses_bytes_that_are_not_an_fst() {
        for bytes in [
            &b""[..],
            &b"BIX"[..],
            &b"NOPE0123456789"[..],
            &b"BIX4 and nonsense past the magic"[..],
            &[0xffu8; 64][..],
        ] {
            assert!(
                StringIndex::from_untrusted_bytes(bytes).is_err(),
                "accepted {bytes:?}"
            );
        }
    }

    /// The decoder table against the standard library's, over every one- and two-byte string,
    /// every three-byte string that starts with a lead byte, and the four-byte strings whose
    /// continuation bytes sit on the range edges.
    #[test]
    fn utf8_steps_agree_with_from_utf8() {
        fn accepts(bytes: &[u8]) -> bool {
            let mut state = 0u8;
            for &b in bytes {
                match utf8_step(state, b) {
                    Some(next) => state = next,
                    None => return false,
                }
            }
            state == 0
        }
        let check = |bytes: &[u8]| {
            assert_eq!(
                accepts(bytes),
                std::str::from_utf8(bytes).is_ok(),
                "{bytes:02x?}"
            );
        };
        check(b"");
        for a in 0..=255u8 {
            check(&[a]);
            for b in 0..=255u8 {
                check(&[a, b]);
                if a >= 0xe0 {
                    for c in 0..=255u8 {
                        check(&[a, b, c]);
                    }
                }
                if a >= 0xf0 {
                    let edges = [0x00, 0x7f, 0x80, 0x8f, 0x90, 0xbf, 0xc0, 0xff];
                    for c in edges {
                        for d in edges {
                            check(&[a, b, c, d]);
                        }
                    }
                }
            }
        }
    }

    /// A blob over byte strings that are not UTF-8 is a valid `fst` — its builder takes any bytes
    /// — and the owned loader takes it, then answers `None` for a live id. (Its spot check
    /// decodes the *last* key, so that one has to be UTF-8 for the blob to get in.) The strict
    /// loader refuses it, including the case a minimised transducer makes subtle: a node shared
    /// between a path at a character boundary and a path inside a character.
    #[test]
    fn the_untrusted_loader_refuses_a_key_that_is_not_utf8() {
        fn raw_blob(keys: &[&[u8]]) -> Vec<u8> {
            let mut b = fst::MapBuilder::memory();
            for (i, k) in keys.iter().enumerate() {
                b.insert(k, i as u64).unwrap();
            }
            let mut out = b"BIX4".to_vec();
            out.extend_from_slice(&b.into_inner().unwrap());
            out
        }
        let loose = StringIndex::from_bytes(&raw_blob(&[b"a\xff", b"b"])).unwrap();
        assert_eq!(loose.len(), 2);
        assert_eq!(loose.key(0), None, "a live id with no key is the bug");
        for keys in [
            &[&b"a\xff"[..], &b"b"[..]][..],
            &[&b"ab"[..], &b"a\xff"[..]][..],
            &[&b"\xc3"[..]][..], // ends inside a character
            // One shared `\xa9` node, legal after `\xc3` and not after `a`.
            &[&b"a\xa9"[..], &b"\xc3\xa9"[..]][..],
            &[&b"\xed\xa0\x80"[..]][..],     // a surrogate
            &[&b"\xf4\x90\x80\x80"[..]][..], // past U+10FFFF
            &[&b"\xc0\xaf"[..]][..],         // an overlong slash
        ] {
            assert!(
                StringIndex::from_untrusted_bytes(&raw_blob(keys)).is_err(),
                "accepted {keys:02x?}"
            );
        }
        let ok =
            StringIndex::from_untrusted_bytes(&raw_blob(&[b"a", b"\xc3\xa9", "中".as_bytes()]))
                .unwrap();
        assert_eq!(ok.key(1).as_deref(), Some("é"));
    }

    /// The footer's length is what `len` answers, and it is not derived from the graph. A blob
    /// whose graph spells fewer keys than the footer claims — re-sealed, so the checksum passes —
    /// is refused, however large the claim: the check counts nodes, not keys.
    #[test]
    fn the_untrusted_loader_refuses_a_length_the_graph_does_not_spell() {
        fn crc32c(data: &[u8]) -> u32 {
            let mut crc = !0u32;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if crc & 1 == 1 {
                        (crc >> 1) ^ 0x82f6_3b78
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        // `fst` v3: `[..nodes][len u64][root u64][masked crc32c u32]`, the mask being Snappy's.
        fn with_len(blob: &[u8], len: u64) -> Vec<u8> {
            let mut out = blob.to_vec();
            let end = out.len();
            out[end - 20..end - 12].copy_from_slice(&len.to_le_bytes());
            let sum = crc32c(&out[4..end - 4]);
            let masked = sum.rotate_right(15).wrapping_add(0xa282_ead8);
            out[end - 4..].copy_from_slice(&masked.to_le_bytes());
            out
        }
        let blob = StringIndex::build(["a", "b", "c"]).unwrap().to_bytes();
        assert_eq!(
            StringIndex::from_untrusted_bytes(&with_len(&blob, 3))
                .unwrap()
                .len(),
            3,
            "re-sealing alone changes nothing"
        );
        for claimed in [0, 2, 4, 1 << 40, u64::MAX] {
            assert!(
                StringIndex::from_untrusted_bytes(&with_len(&blob, claimed)).is_err(),
                "accepted a footer claiming {claimed} keys over three"
            );
        }
    }

    /// The cost is the graph's, not the language's: every 16-letter word over `{a, b}` is 65 536
    /// keys in a transducer of a few dozen nodes, and the check is exact on it.
    #[test]
    fn the_untrusted_loader_counts_nodes_not_keys() {
        let keys: Vec<String> = (0..1u32 << 16)
            .map(|i| {
                (0..16)
                    .rev()
                    .map(|b| if i >> b & 1 == 1 { 'b' } else { 'a' })
                    .collect()
            })
            .collect();
        let blob = StringIndex::build(keys.iter()).unwrap().to_bytes();
        assert!(blob.len() < 1024, "{} bytes for 65 536 keys", blob.len());
        let idx = StringIndex::from_untrusted_bytes(&blob).unwrap();
        assert_eq!(idx.len(), 1 << 16);
        assert_eq!(idx.id(&keys[0]), Some(0));
        assert_eq!(idx.id(&keys[65_535]), Some(65_535));
        assert_eq!(idx.key(40_000).as_deref(), Some(keys[40_000].as_str()));
    }

    /// The path loaders agree with the byte loaders and refuse in the same places:
    /// `load_untrusted` is `from_untrusted_bytes` over the file, `load_mmap_verified` is
    /// `load_mmap` plus the checksum `load` makes, `load_mmap_untrusted` is the full validation
    /// over the mapping.
    #[cfg(feature = "mmap")]
    #[test]
    fn the_path_loaders_agree_with_the_byte_loaders_and_refuse_alike() {
        let idx = StringIndex::build(["apple", "banana", "cherry"]).unwrap();
        let path =
            std::env::temp_dir().join(format!("lexindex_loaders_{}.bix", std::process::id()));
        idx.save(&path).unwrap();
        // SAFETY: this test owns the file and nothing writes to it while a map is alive.
        for back in [
            StringIndex::load_untrusted(&path).unwrap(),
            unsafe { StringIndex::load_mmap_verified(&path) }.unwrap(),
            unsafe { StringIndex::load_mmap_untrusted(&path) }.unwrap(),
        ] {
            assert_eq!(back.id("banana"), Some(1));
            assert_eq!(back.key(2).as_deref(), Some("cherry"));
        }
        // A flipped checksum byte: the plain mapping never looks at it, every other loader does.
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x55;
        std::fs::write(&path, &bytes).unwrap();
        assert!(StringIndex::load(&path).is_err());
        assert!(unsafe { StringIndex::load_mmap(&path) }.is_ok());
        assert!(unsafe { StringIndex::load_mmap_verified(&path) }.is_err());
        assert!(StringIndex::load_untrusted(&path).is_err());
        assert!(unsafe { StringIndex::load_mmap_untrusted(&path) }.is_err());
        // A permutation of the ranks, CRC-correct: the spot check passes, the full one does not.
        let mut b = fst::MapBuilder::memory();
        for (k, v) in [("a", 0u64), ("b", 2), ("c", 1), ("d", 3)] {
            b.insert(k, v).unwrap();
        }
        let mut permuted = b"BIX4".to_vec();
        permuted.extend_from_slice(&b.into_inner().unwrap());
        std::fs::write(&path, &permuted).unwrap();
        assert!(unsafe { StringIndex::load_mmap_verified(&path) }.is_ok());
        assert!(unsafe { StringIndex::load_mmap_untrusted(&path) }.is_err());
        assert!(StringIndex::load_untrusted(&path).is_err());
        std::fs::remove_file(&path).ok();
    }

    /// A blob whose FST is structurally valid — and CRC-correct, because it was built by `fst`
    /// itself — but whose values are not the sorted ranks must be refused by an owned load. Both
    /// cases the spot check covers: values shifted off zero, and values that never reach `n - 1`.
    #[test]
    fn owned_load_rejects_values_that_are_not_ranks() {
        fn blob_with_values(values: &[u64]) -> Vec<u8> {
            let mut b = fst::MapBuilder::memory();
            for (i, &v) in values.iter().enumerate() {
                b.insert(format!("key-{i:03}"), v).unwrap();
            }
            let mut out = b"BIX4".to_vec();
            out.extend_from_slice(&b.into_inner().unwrap());
            out
        }
        // Shifted by one: the first key's value is 1, not 0.
        let shifted = blob_with_values(&[1, 2, 3, 4]);
        assert!(StringIndex::from_bytes(&shifted).is_err());
        // All zeros: the first value is right, but no path accumulates `n - 1`.
        let flat = blob_with_values(&[0, 0, 0, 0]);
        assert!(StringIndex::from_bytes(&flat).is_err());
        // The same construction with the real ranks loads and answers correctly, so the check
        // rejects the values, not the hand-built framing.
        let good = blob_with_values(&[0, 1, 2, 3]);
        let idx = StringIndex::from_bytes(&good).unwrap();
        assert_eq!(idx.id("key-002"), Some(2));
        // `load_mmap` skips the scan by design, so the same bytes map without complaint.
        #[cfg(feature = "mmap")]
        {
            let path =
                std::env::temp_dir().join(format!("lexindex_ranks_{}.bix", std::process::id()));
            std::fs::write(&path, &shifted).unwrap();
            // SAFETY: this test owns the file and nothing writes to it while the map is alive.
            assert!(unsafe { StringIndex::load_mmap(&path) }.is_ok());
            std::fs::remove_file(&path).ok();
        }
    }

    /// The claim `build_sorted` makes is not "similar" but *byte-identical*, which is the only form
    /// of it that lets a caller switch between the two without republishing blobs: ids are ranks,
    /// so any disagreement about ordering or deduplication would renumber every key after the first
    /// difference.
    #[test]
    fn build_sorted_is_byte_identical_to_build() {
        let unsorted = [
            "banana",
            "apple",
            "apricot",
            "cherry",
            "apple",
            "",
            "é中🎉",
            "ap",
        ];
        let mut sorted: Vec<&str> = unsorted.to_vec();
        sorted.sort_unstable();
        let streamed = StringIndex::build_sorted(&sorted).unwrap();
        assert_eq!(
            streamed.to_bytes(),
            StringIndex::build(unsorted).unwrap().to_bytes()
        );
        // Duplicates were adjacent in the sorted input and had to be dropped, not inserted twice.
        assert_eq!(streamed.len(), 7);
        assert_eq!(streamed.id(""), Some(0));
        assert_eq!(streamed.key(6).as_deref(), Some("é中🎉"));
    }

    /// The precondition the caller cannot be trusted with: an unsorted stream must fail, not build
    /// an index whose ids are not ranks.
    #[test]
    fn build_sorted_refuses_input_that_is_not_ascending() {
        let Err(err) = StringIndex::build_sorted(["banana", "apple"]) else {
            panic!("a descending pair must not build");
        };
        assert!(matches!(err, IndexError::Fst(_)), "{err}");
        // A repeated key that is *not* adjacent is the same violation, not a duplicate to drop.
        assert!(StringIndex::build_sorted(["a", "b", "a"]).is_err());
    }

    #[test]
    fn build_sorted_to_file_writes_the_blob_build_would_have() {
        let keys = ["ant", "ant", "bee", "cicada"];
        let path = std::env::temp_dir().join(format!("lexindex_stream_{}.bix", std::process::id()));
        let n = StringIndex::build_sorted_to_file(keys, &path).unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            StringIndex::build(keys).unwrap().to_bytes()
        );
        let loaded = StringIndex::load(&path).unwrap();
        assert_eq!(loaded.id("cicada"), Some(2));
        std::fs::remove_file(&path).ok();
    }

    /// A directory of its own per test, so a leftover runs directory has nowhere to hide.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lexindex_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entries(dir: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn build_to_file_writes_the_blob_build_would_have_run_by_run() {
        // 200 keys in a scrambled order, every one twice, the second copies after the first: a
        // 64-byte run holds a handful, so the duplicates land in different runs.
        let keys: Vec<String> = (0..200)
            .map(|i| format!("k{:03}", (i * 7919) % 200))
            .collect();
        let twice: Vec<&str> = keys.iter().chain(keys.iter()).map(String::as_str).collect();
        let want = StringIndex::build(&keys).unwrap().to_bytes();
        let dir = scratch("runs");
        let path = dir.join("idx.bix");
        let n = StringIndex::build_to_file_runs(&twice, &path, || Ok(()), 64).unwrap();
        assert_eq!(n, 200);
        assert_eq!(std::fs::read(&path).unwrap(), want);
        assert_eq!(entries(&dir), ["idx.bix"], "the runs directory is gone");
        let loaded = StringIndex::load(&path).unwrap();
        assert_eq!(loaded.id("k199"), Some(199));

        // One run: sorted in memory, no directory at all.
        assert_eq!(StringIndex::build_to_file(&twice, &path).unwrap(), 200);
        assert_eq!(std::fs::read(&path).unwrap(), want);
        assert_eq!(entries(&dir), ["idx.bix"]);

        // Runs bounded by the span table rather than the arena: empty keys cost no bytes.
        let empties = ["", "a", "", "b", "", "", "c"];
        assert_eq!(
            StringIndex::build_to_file_runs(empties, &path, || Ok(()), 16).unwrap(),
            4
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            StringIndex::build(empties).unwrap().to_bytes()
        );

        assert_eq!(
            StringIndex::build_to_file(Vec::<String>::new(), &path).unwrap(),
            0
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            StringIndex::build(Vec::<String>::new()).unwrap().to_bytes()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_to_file_check_aborts_before_the_file_is_published() {
        let dir = scratch("runs_check");
        let path = dir.join("idx.bix");
        std::fs::write(&path, b"previous").unwrap();
        let keys: Vec<String> = (0..100)
            .map(|i| format!("k{:03}", (i * 37) % 100))
            .collect();

        // Refused once the input has ended: no merge, no file.
        let err = StringIndex::build_to_file_runs(
            &keys,
            &path,
            || Err(IndexError::Format("stopped")),
            64,
        )
        .unwrap_err();
        assert!(matches!(err, IndexError::Format("stopped")), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"previous");

        // Refused inside the atomic write, after the merge: the file is still the previous one.
        let calls = std::cell::Cell::new(0);
        let late = || {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                Err(IndexError::Format("late"))
            } else {
                Ok(())
            }
        };
        let err = StringIndex::build_to_file_runs(&keys, &path, late, 64).unwrap_err();
        assert!(matches!(err, IndexError::Format("late")), "{err}");
        assert_eq!(
            calls.get(),
            2,
            "once after the input, once inside the write"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"previous");
        assert_eq!(entries(&dir), ["idx.bix"], "the runs directory is gone");

        // A key no run can hold is an error, not an unbounded allocation.
        let long = "x".repeat(65);
        let err =
            StringIndex::build_to_file_runs([long.as_str()], &path, || Ok(()), 64).unwrap_err();
        assert!(err.to_string().contains("run budget"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"previous");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_sorted_accepts_an_empty_stream() {
        let idx = StringIndex::build_sorted(Vec::<String>::new()).unwrap();
        assert!(idx.is_empty());
        let path = std::env::temp_dir().join(format!("lexindex_empty_{}.bix", std::process::id()));
        assert_eq!(
            StringIndex::build_sorted_to_file(Vec::<String>::new(), &path).unwrap(),
            0
        );
        assert!(StringIndex::load(&path).unwrap().is_empty());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn rejects_corrupt_buffers() {
        assert!(StringIndex::from_bytes(b"nope").is_err());
        let mut good = sample().to_bytes();
        good[0] = b'X'; // break the magic
        assert!(StringIndex::from_bytes(&good).is_err());
    }

    #[test]
    fn empty_index() {
        let idx = StringIndex::build(Vec::<String>::new()).unwrap();
        assert!(idx.is_empty());
        assert_eq!(idx.id("x"), None);
        assert_eq!(idx.key(0), None);
        assert!(StringIndex::from_bytes(&idx.to_bytes()).unwrap().is_empty());
    }

    #[test]
    fn key_rank_walk_handles_prefixes_and_multibyte() {
        // The id->key rank-walk over the FST must reconstruct every key, including keys that are
        // prefixes of each other (the final-state case) and multibyte UTF-8 boundaries.
        let raw = [
            "a",
            "ab",
            "abc",
            "abcd",
            "b",
            "ba",
            "cat",
            "catalog",
            "cats",
            "entity-0000",
            "entity-0001",
            "entity-0010",
            "naïve",
            "naïveté",
            "zzz",
        ];
        let idx = StringIndex::build(raw).unwrap();
        let mut sorted: Vec<&str> = raw.to_vec();
        sorted.sort_unstable();
        for (i, k) in sorted.iter().enumerate() {
            assert_eq!(idx.id(k), Some(i as u64));
            assert_eq!(idx.key(i as u64).as_deref(), Some(*k)); // rank-walk round-trips
        }
        assert_eq!(idx.key(sorted.len() as u64), None); // out of range
    }

    /// Every query answered twice, by the lazy reader and by `fst`'s own node decoder, on the one
    /// transducer: the prefix walk and the point lookup must agree on every key and every string
    /// near one.
    fn assert_walks_agree(idx: &StringIndex, keys: impl IntoIterator<Item = String>) {
        for key in keys {
            for q in [format!("{key}中z"), format!("{key}x"), key] {
                let (mut lazy, mut nodes) = (Vec::new(), Vec::new());
                idx.for_each_common_prefix(&q, |end, v| lazy.push((end, v)));
                idx.for_each_common_prefix_by_nodes(&q, |end, v| nodes.push((end, v)));
                assert_eq!(lazy, nodes, "prefixes of {q:?}");
                assert_eq!(idx.id(&q), idx.map.get(&q), "id of {q:?}");
            }
        }
    }

    /// The lazy reader against `fst`'s decoder on transducers of every node shape. The alphabet
    /// mixes inputs `fst` stores in the state byte with ones it does not, and characters of one to
    /// four bytes, so nodes of one transition come with and without a common input, and nodes of
    /// many transitions below and above the 32 that bring a transition index. Half the maps hold
    /// values that are not ranks, so final nodes carry outputs of their own and edges up to eight
    /// bytes of one -- shapes this crate never builds, and `load_mmap` loads regardless.
    #[test]
    fn the_lazy_walk_answers_what_fsts_own_decoder_does() {
        use proptest::prelude::*;
        const ALPHABET: &[char] = &[
            't', 'e', '/', 'o', 'a', 's', 'r', 'i', 'p', 'c', 'n', 'w', '.', 'h', 'l', 'm', '-',
            'd', 'u', '0', '1', '2', 'g', '=', ':', 'b', 'f', '3', 'y', '5', '\0', '\u{7f}', ' ',
            '"', '#', '<', '>', '\\', '^', '`', '{', '|', '}', '~', 'é', 'ж', '中', '国', '人',
            '😀', '𝄞',
        ];
        let key = prop::collection::vec(prop::sample::select(ALPHABET), 0..6)
            .prop_map(|cs| cs.into_iter().collect::<String>());
        let entries = prop::collection::btree_map(key.clone(), any::<u64>(), 0..300);
        let strategy = (entries, prop::collection::vec(key, 0..40), any::<bool>());
        proptest::test_runner::TestRunner::default()
            .run(&strategy, |(entries, queries, ranks)| {
                let mut b = MapBuilder::memory();
                for (i, (k, v)) in entries.iter().enumerate() {
                    b.insert(k, if ranks { i as u64 } else { *v }).unwrap();
                }
                let map = Map::new(SharedBytes::from_owned(b.into_inner().unwrap())).unwrap();
                let idx = StringIndex::from_map(map).unwrap();
                assert_walks_agree(&idx, entries.into_keys().chain(queries));
                Ok(())
            })
            .unwrap();
    }

    /// Nodes of every transition count from 1 to 40 — one compare's window, two, and past the 32
    /// that bring a transition index — at the root, where the blob ends a few bytes past the inputs,
    /// and one level down: every input of each node found, and every byte that is none refused.
    #[test]
    fn nodes_of_every_width_answer_what_fsts_own_decoder_does() {
        let alphabet: Vec<char> = (b'!'..=b'~').map(char::from).collect();
        for width in 1..=40 {
            let keys: Vec<String> = alphabet[..width]
                .iter()
                .flat_map(|&c| [c.to_string(), format!("q{c}")])
                .collect();
            let idx = StringIndex::build(&keys).unwrap();
            let probes = (0u8..=127)
                .map(char::from)
                .flat_map(|c| [c.to_string(), format!("q{c}")]);
            assert_walks_agree(&idx, keys.iter().cloned().chain(probes));
        }
    }

    /// A load holds no first-character table; the first walk derives it, with a state for each
    /// character of the plane that begins a key — one, two and three bytes long — and the walks
    /// answer as `fst`'s decoder does past it: the empty key's match, a character no key begins
    /// with, and one outside the plane, which the table leaves to the walk.
    #[test]
    fn the_first_walk_derives_the_first_character_table() {
        let keys = [
            "", "a", "ab", "é", "éa", "ж", "中", "中国", "国人", "😀", "😀a",
        ];
        let idx = StringIndex::from_bytes(&StringIndex::build(keys).unwrap().to_bytes()).unwrap();
        assert!(idx.first.get().is_none(), "a load derives nothing");
        let queries = ["", "b", "北京", "😁", "𝄞x", "中国人", "éa!"];
        assert_walks_agree(&idx, keys.iter().chain(&queries).map(|q| q.to_string()));
        let table = idx
            .first
            .get()
            .unwrap()
            .as_deref()
            .expect("ranks fit the table");
        // a, é, ж, 中 and 国 begin keys; 国 is U+56FD, so pages 0..=347 at twelve bytes a page.
        assert_eq!(table.heap_len(), 348 * 12 + 5 * 8);
        // No key but the empty one: the root is final, and every walk ends past it.
        let empty = StringIndex::build([""]).unwrap();
        assert_walks_agree(&empty, queries.map(String::from));
    }

    /// A state whose sum does not fit the table's `u32` leaves every first character to the walk,
    /// which still answers as `fst`'s decoder does.
    #[test]
    fn sums_past_u32_leave_the_first_character_to_the_walk() {
        let mut b = MapBuilder::memory();
        b.insert("a", 1u64 << 40).unwrap();
        b.insert("中", 7).unwrap();
        let map = Map::new(SharedBytes::from_owned(b.into_inner().unwrap())).unwrap();
        let idx = StringIndex::from_map(map).unwrap();
        assert_walks_agree(&idx, ["a", "ab", "中", "中文", "b"].map(String::from));
        assert!(idx.first.get().unwrap().is_none());
    }

    /// Versions 1 and 2 of `fst`'s format keep no checksum, and version 1 no transition index: the
    /// lazy reader takes both from the header, as `fst` does. Written here by taking a version-3
    /// blob's checksum off and its version down, which is all that separates them.
    #[test]
    fn the_lazy_walk_reads_the_formats_before_version_3() {
        let wide: Vec<String> = (0..40u8)
            .map(|i| format!("k{}", char::from(b'0' + i)))
            .collect();
        let narrow: Vec<String> = ["apple", "apricot", "banana", "band", "中国", "中国人"]
            .map(String::from)
            .to_vec();
        for (keys, versions) in [(&wide, &[2u64][..]), (&narrow, &[1, 2])] {
            let fst = StringIndex::build(keys)
                .unwrap()
                .map
                .as_fst()
                .as_bytes()
                .to_vec();
            for &version in versions {
                let mut old = fst[..fst.len() - 4].to_vec();
                old[..8].copy_from_slice(&version.to_le_bytes());
                let map = Map::new(SharedBytes::from_owned(old)).unwrap();
                assert_eq!(fst_bounds::version(map.as_fst().as_bytes()), version);
                let idx = StringIndex::from_map(map).unwrap();
                assert_walks_agree(&idx, keys.iter().cloned());
                assert_eq!(idx.id(&keys[3]), Some(3), "version {version}");
            }
        }
    }
}
