//! Minimal-perfect-hash dictionary.
//!
//! For a fixed set of `n` distinct strings, a minimal perfect hash maps each to a distinct slot in
//! `[0, n)` with no gaps and near-`O(1)` lookup in tiny space. [`crate::mphf::Mphf`] builds the MPH;
//! we key it on a deterministic 64-bit hash of each string (so queries take `&str` without
//! allocating) and keep a [`StringArena`] from slot → key. The arena doubles as a **membership
//! check**: an MPH maps *any* input to some slot, so a query is only a hit if the stored key at that
//! slot equals the query.
//!
//! Two distinct keys colliding in the 64-bit hash cannot fail the build (the hash is deterministic
//! and unseeded — that is what makes the serialised MPH reloadable — so a retry could never help).
//! Instead the MPH is built over one representative per distinct hash value and the colliding
//! leftovers get tail ids served from a tiny **side table**, consulted only after the arena
//! comparison has already missed. The expected number of colliding pairs is `n(n-1)/2^65`:
//! negligible below ~10 M keys (2.7e-6 at 10 M), 2.7e-4 at 100 M, ~2.7% at 1 G — so the side table
//! is almost always empty and costs nothing on the hot path.

use crate::IndexError;
use crate::arena::StringArena;
use crate::blob::SharedBytes;
use crate::hash::{hash_key, hash_key_bytes, hash_pair, hash_pair_bytes};
use crate::mphf::Mphf;

/// Every format before this one embedded `ptr_hash`'s `epserde` image, whose private fields no
/// loader could validate. 1.0 replaced the backend precisely so that a blob could be checked, and
/// the old images cannot be read without the crate that is now gone — so they are refused by name
/// rather than half-supported.
const LEGACY_MAGICS: [&[u8; 4]; 6] = [b"BMP2", b"BMP3", b"BMP4", b"BMP5", b"BMP6", b"BMP7"];
/// `[magic 4][n u64][mph_len u64][side_len u32][payload u64][check u32]`, the framing `BMP5`
/// introduced. `BMP6` marked 1.1's blocked arena; `BMP7` marked 2.0's key hash, `BMP8` 4.0's, and
/// `BMP9` marks 5.0's, under which every slot of an older blob would answer wrong, so `BMP5` to
/// `BMP8` are refused by name too.
const MAGIC_V9: &[u8; 4] = b"BMP9";
/// 4.x's. Its keys are still in it, and its own `lexindex dump` reads them.
const MAGIC_V8: &[u8; 4] = b"BMP8";
const HEADER_V5: usize = 36;
const CHECKED_V5: usize = 32;
const SIDE_ENTRY: usize = 12; // hash u64 + id u32
/// "No key assigned to this slot yet" while a build fills its slot → key-index table. Never a real
/// index: `build` rejects `n > u32::MAX`, so the largest index a key can have is `u32::MAX - 1`.
const NO_KEY: u32 = u32::MAX;

/// The v5 header, from the four values that vary. Shared by [`PerfectHashIndex::to_bytes`] and the
/// streaming [`build_to_file`](PerfectHashIndex::build_to_file), which assembles the same blob
/// without ever holding the index — one writer of this layout, so the two cannot drift.
fn header_bytes(n: usize, mph_len: usize, side_len: usize, payload: u64) -> [u8; HEADER_V5] {
    let mut header = [0u8; HEADER_V5];
    header[0..4].copy_from_slice(MAGIC_V9);
    header[4..12].copy_from_slice(&(n as u64).to_le_bytes());
    header[12..20].copy_from_slice(&(mph_len as u64).to_le_bytes());
    header[20..24].copy_from_slice(&(side_len as u32).to_le_bytes());
    header[24..32].copy_from_slice(&payload.to_le_bytes());
    let check = crate::blob::hash_bytes(&header[..CHECKED_V5]) as u32;
    header[CHECKED_V5..].copy_from_slice(&check.to_le_bytes());
    header
}

/// Header + owned sections (MPH buffer, side buffer) of a serialised blob.
type SerialisedParts = ([u8; HEADER_V5], Vec<u8>, Vec<u8>);

/// The largest slice of the arena that may be dirty at once during a streamed build.
///
/// The streamed build writes each key at its perfect-hash slot, which is random with respect to
/// file offset, so a direct fill dirties 4 KB pages across the whole mapping for the whole pass. A
/// page holds ~178 keys at typical lengths, so once writeback starts cleaning pages the pass keeps
/// re-dirtying them and the build writes its own file dozens of times over — measured 55-91x the
/// output size and 2.7x the wall time from 5 M keys up, and at 100 M it did not finish in fifty
/// minutes. Confining the dirty set to one window fixes it. 32 MB is the largest window that held
/// 1.0x reproducibly on a real filesystem; 64 MB measured 1.4-2.3x and 128 MB 2.9-23x.
#[cfg(feature = "mmap")]
const SPILL_WINDOW: usize = 32 << 20;

/// How much a window accumulates before its buffer is written out. Buffers grow on demand, so this
/// is an upper bound per window rather than an up-front cost — 4.7 MB for a 2.3 GB arena. It is
/// also why the spill is one file written at computed offsets rather than one file per window: a
/// file per window would be a file descriptor per window.
#[cfg(feature = "mmap")]
const SPILL_BUF: usize = 64 << 10;

/// Bytes of slot tag in front of each spilled key. The key's *length* is not stored: the arena
/// prefix already knows it, so the spill costs four bytes per key and nothing else.
#[cfg(feature = "mmap")]
const SLOT_TAG: usize = 4;

/// Process-wide counter for spill names, so two threads building to the same directory cannot
/// collide on one.
#[cfg(feature = "mmap")]
static SPILL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Where the arena sits in the output being written and how its offsets are encoded.
///
/// Grouped rather than passed as four positional arguments, and it owns `span` so the arena fill
/// and the duplicate check cannot disagree about where a slot lives.
#[cfg(feature = "mmap")]
struct ArenaLayout<'a> {
    prefix: &'a [u8],
    tail: &'a [u8],
    tag: u8,
    data_start: usize,
    data_len: usize,
    /// [`SPILL_WINDOW`] in every build; a handful of bytes in the tests, so the windowed fill is
    /// exercised by the same code path rather than by a `cfg(test)` copy of it.
    window: usize,
}

#[cfg(feature = "mmap")]
impl ArenaLayout<'_> {
    /// The byte range slot `slot` occupies in the file.
    fn span(&self, slot: usize) -> std::ops::Range<usize> {
        let (lo, hi) = StringArena::span_at(self.prefix, self.tail, self.tag, slot);
        self.data_start + lo as usize..self.data_start + hi as usize
    }

    /// Which window slot `slot` is filled in. Clamped because a zero-length key at the very end of
    /// the arena starts exactly at `data_len`, one past the last window.
    fn window_of(&self, slot: usize, windows: usize) -> usize {
        let off = StringArena::span_at(self.prefix, self.tail, self.tag, slot).0 as usize;
        (off / self.window).min(windows - 1)
    }
}

/// What both replay passes say when pass two disagrees with pass one.
#[cfg(feature = "mmap")]
const REPLAY_MISMATCH: &str =
    "perfect-hash: the source did not replay the same keys in the same order";

/// One key's second hash folded into a pass's digest, in order. Both passes compute it and must
/// agree before the rename: the per-key checks in [`replay_span`] cannot tell apart two keys that
/// share the slot hash at equal length — `hash::COLLIDING_PAIR` is such a pair — and the digest
/// can, because the second hash is independent of the first.
#[cfg(feature = "mmap")]
#[inline]
fn fold_digest(digest: u64, fingerprint: u64) -> u64 {
    (digest.rotate_left(5) ^ fingerprint).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Where pass two may write the key at `slot`, once it has shown itself to be the key pass one put
/// there.
///
/// The hash answers "same key" only probabilistically — two strings can share a 64-bit hash — so
/// the slot's own length is checked as well. It is free: pass one sized the slot from that key's
/// length. Without it an equal-hash key of a different length reaches `copy_from_slice` with
/// mismatched lengths, which panics, or writes a short record into the spill, whose framing is read
/// back by the arena's lengths and would silently desynchronise from there on. An equal-hash key
/// of the *same* length passes both, so the key's second hash goes into `digest` as well, and the
/// caller compares the digests of the two passes before publishing.
#[cfg(feature = "mmap")]
fn replay_span(
    layout: &ArenaLayout<'_>,
    expected_hash: u64,
    slot: u32,
    key: &str,
    digest: &mut u64,
) -> Result<std::ops::Range<usize>, IndexError> {
    let (hash, fingerprint) = hash_pair(key);
    if hash != expected_hash {
        return Err(IndexError::Build(REPLAY_MISMATCH));
    }
    *digest = fold_digest(*digest, fingerprint);
    let span = layout.span(slot as usize);
    if key.len() != span.len() {
        return Err(IndexError::Build(REPLAY_MISMATCH));
    }
    Ok(span)
}

/// A sibling temporary holding pass two's records until each window can be scattered.
///
/// Opened `O_CREAT|O_EXCL` under a pid-and-counter name for the same reason the output temporary
/// is — the name is predictable, and a planted symlink at it must not be followed — and removed on
/// every exit path, error paths included, by `Drop`. A hard kill leaks it, exactly as it leaks the
/// output temporary.
#[cfg(feature = "mmap")]
struct Spill {
    path: std::path::PathBuf,
    file: std::fs::File,
}

#[cfg(feature = "mmap")]
impl Spill {
    fn create(target: &std::path::Path) -> Result<Self, IndexError> {
        let dir = target.parent().unwrap_or_else(|| std::path::Path::new("."));
        let stem = target
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("index"));
        for _ in 0..128 {
            let seq = SPILL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut path = dir.join(stem);
            path.as_mut_os_string()
                .push(format!(".{}.{seq}.spill", std::process::id()));
            match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => return Ok(Self { path, file }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(IndexError::Io(std::io::Error::from(
            std::io::ErrorKind::AlreadyExists,
        )))
    }

    fn write_at(&mut self, at: usize, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::{Seek, Write};
        self.file.seek(std::io::SeekFrom::Start(at as u64))?;
        self.file.write_all(bytes)
    }

    fn reader_at(&mut self, at: usize) -> std::io::Result<std::io::BufReader<&std::fs::File>> {
        use std::io::Seek;
        self.file.seek(std::io::SeekFrom::Start(at as u64))?;
        Ok(std::io::BufReader::with_capacity(SPILL_BUF, &self.file))
    }
}

#[cfg(feature = "mmap")]
impl Drop for Spill {
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).ok();
    }
}

/// Fill the arena from a second pass over `source`, never leaving more than one [`SPILL_WINDOW`]
/// dirty.
///
/// Pass two appends each key to the spill region of the window its slot falls in — all sequential
/// writes — and each window is then read back sequentially and scattered inside itself, small
/// enough to stay dirty until it is flushed. The extra disk traffic is one arena-sized write plus
/// one read; the alternative of re-reading the source once per window was measured and rejected,
/// because one pass over a 100 M source costs 33 s and the windows number in the dozens.
///
/// Returns how many keys the source produced, so the caller reports a short replay the same way it
/// does for the direct fill.
#[cfg(feature = "mmap")]
fn fill_arena_windowed<F, I, S>(
    map: &mut memmap2::MmapMut,
    layout: &ArenaLayout<'_>,
    hashes: &[u64],
    slot_of: &[u32],
    source: &mut F,
    target: &std::path::Path,
    digest: &mut u64,
) -> Result<usize, IndexError>
where
    F: FnMut() -> I,
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    use std::io::Read;

    let n = hashes.len();
    let windows = layout.data_len.div_ceil(layout.window);
    // Every region's size is known before a single key is read back: the arena prefix already says
    // where each slot lands and how long it is, so the spill can be one file at computed offsets
    // instead of a file per window.
    let mut region_len = vec![0usize; windows];
    for slot in 0..n {
        region_len[layout.window_of(slot, windows)] += SLOT_TAG + layout.span(slot).len();
    }
    let mut region_at = Vec::with_capacity(windows);
    let mut acc = 0usize;
    for &len in &region_len {
        region_at.push(acc);
        acc += len;
    }

    let mut spill = Spill::create(target)?;
    let mut buf: Vec<Vec<u8>> = vec![Vec::new(); windows];
    let mut cursor = vec![0usize; windows];
    let mut i = 0usize;
    for item in source() {
        let key = item.as_ref();
        if i >= n {
            return Err(IndexError::Build(REPLAY_MISMATCH));
        }
        let slot = slot_of[i];
        replay_span(layout, hashes[i], slot, key, digest)?;
        let w = layout.window_of(slot as usize, windows);
        let out = &mut buf[w];
        out.extend_from_slice(&slot.to_le_bytes());
        out.extend_from_slice(key.as_bytes());
        if out.len() >= SPILL_BUF {
            spill.write_at(region_at[w] + cursor[w], out)?;
            cursor[w] += out.len();
            out.clear();
        }
        i += 1;
    }
    if i != n {
        return Ok(i);
    }
    for (w, out) in buf.iter().enumerate() {
        if !out.is_empty() {
            spill.write_at(region_at[w] + cursor[w], out)?;
        }
    }
    drop(buf);

    for w in 0..windows {
        let mut left = region_len[w];
        let mut reader = spill.reader_at(region_at[w])?;
        let mut tag = [0u8; SLOT_TAG];
        while left > 0 {
            reader.read_exact(&mut tag)?;
            let span = layout.span(u32::from_le_bytes(tag) as usize);
            left -= SLOT_TAG + span.len();
            reader.read_exact(&mut map[span])?;
        }
        let from = layout.data_start + w * layout.window;
        let len = layout.data_len.min((w + 1) * layout.window) - w * layout.window;
        map.flush_range(from, len)?;
    }
    Ok(n)
}

/// The validated framing of a blob — every field a query will trust — with the MPH region located
/// but not parsed. Produced by `parse_frame` and consumed by `from_shared`; both are safe, because
/// the MPH region validates itself (see [`Mphf::from_bytes`]).
struct Frame {
    n: usize,
    mph: std::ops::Range<usize>, // the MPH region; ignored when `n == 0`
    arena: StringArena,
    side: Vec<(u64, u32)>,
}

/// An immutable minimal-perfect-hash dictionary: exact `string → dense id` with reverse lookup.
pub struct PerfectHashIndex {
    mph: Option<Mphf>,  // over one hash per distinct hash value; None iff empty
    arena: StringArena, // id → key (also verifies membership); ids [m, n) are the side keys
    n: usize,
    // (hash, id) for every key whose hash collides with another key's, sorted; almost always empty.
    side: Vec<(u64, u32)>,
}

impl PerfectHashIndex {
    /// The perfect hash's bytes, which a mapped load copies out of the file rather than borrows.
    pub(crate) fn mphf_len(&self) -> usize {
        self.mph.as_ref().map_or(0, Mphf::byte_len)
    }

    /// Build from a collection of strings. Duplicates are removed; ids are arbitrary slots in `[0, n)`
    /// (no defined order — use [`crate::StringIndex`] when order matters).
    ///
    /// Ids are **reproducible**: the same key set always produces the same blob, byte for byte,
    /// on any thread count. They are still arbitrary — nothing about a key predicts its id — and
    /// they change whenever the key set does, so persist the blob rather than re-deriving it if an
    /// id is stored outside the index.
    pub fn build<I, S>(items: I) -> Result<Self, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::build_with(items, false)
    }

    /// [`build`](Self::build), storing one more byte per key: a fingerprint from a second hash,
    /// kept next to the key's offset in the arena. A lookup of an **absent** key then stops after
    /// one cache miss instead of two — the offset line says no key with that fingerprint is in
    /// the slot, so the key itself is never read — 255 times in 256. Members cost what they cost
    /// under `build`, the fingerprint sharing the line their offsets are read from, and get the
    /// same ids: the perfect hash is the same, only the arena's layout differs.
    ///
    /// For a workload that is mostly misses — a stop list, a block list, a "seen before" check.
    /// Under mostly hits the byte buys nothing, which is why it is opt-in. The blob it writes
    /// loads in this version and later; a reader from before 2.0 refuses it as an unknown arena
    /// encoding rather than misread it.
    ///
    /// Measured on the 480 k-word dictionary, each index alone in its process: an absent probe
    /// 38 → 29 ns, a member 45 → 50, the index 9.25 → 10.25 bytes per key.
    pub fn build_with_fingerprints<I, S>(items: I) -> Result<Self, IndexError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::build_with(items, true)
    }

    fn build_with<I, S>(items: I, fingerprints: bool) -> Result<Self, IndexError>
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
        let n = keys.len();
        if n > u32::MAX as usize {
            return Err(IndexError::Build(
                "perfect-hash: more than u32::MAX keys; ids are u32",
            ));
        }
        if keys.iter().any(|k| k.as_ref().len() > u32::MAX as usize) {
            return Err(IndexError::Build(
                "perfect-hash: a key is longer than u32::MAX bytes",
            ));
        }
        if n == 0 {
            return Ok(Self {
                mph: None,
                // A valid arena of no keys, in the layout asked for.
                arena: StringArena::build_exact(
                    Vec::<&str>::new(),
                    0,
                    0,
                    fingerprints.then_some(&[][..]),
                ),
                n: 0,
                side: Vec::new(),
            });
        }
        // The arena holds every key exactly once, so the sum of the key lengths *is* its data
        // length — free here, because this pass already has each key in hand, and it saves the
        // arena a walk in slot order that would otherwise cost a cache miss per key.
        let mut data_len = 0usize;
        let mut fps: Option<Vec<u8>> = fingerprints.then(|| Vec::with_capacity(n));
        let hashes: Vec<u64> = keys
            .iter()
            .map(|k| {
                let key = k.as_ref();
                data_len += key.len();
                match &mut fps {
                    Some(fps) => {
                        let (h, fp) = hash_pair(key);
                        fps.push(fp as u8);
                        h
                    }
                    None => hash_key(key),
                }
            })
            .collect();
        // A sorted copy answers whether *any* two keys share a hash, and — when none does — is
        // also what the MPH is built from. Feeding it rather than `hashes` is free (it exists
        // either way) and keeps the MPH's input in the same order the pre-0.10 code gave it, so
        // nothing about construction changes. The alternative it replaces — always partitioning
        // `(hash, index)` pairs — allocated 16 bytes per key more, and held them across the MPH
        // build, to describe a situation that essentially never arises: a 64-bit collision among n
        // keys needs n ≈ 10^8 to reach probability 1e-4.
        let mut sorted = hashes.clone();
        sorted.sort_unstable();
        if sorted.windows(2).any(|w| w[0] == w[1]) {
            return Self::build_with_collisions(keys, hashes, fps, data_len);
        }
        // No collision: every key is its own representative, and `hashes` — still in key order —
        // maps each slot back to its key with no further indirection.
        let mph = Mphf::build(&sorted)?;
        let mut by_slot: Vec<u32> = vec![NO_KEY; n];
        for (i, h) in hashes.iter().enumerate() {
            let slot = mph.index(*h) as usize;
            if slot >= n || by_slot[slot] != NO_KEY {
                return Err(IndexError::Build(
                    "perfect-hash: construction was not minimal/perfect",
                ));
            }
            by_slot[slot] = i as u32;
        }
        let fps_by_slot: Option<Vec<u8>> =
            fps.map(|fps| by_slot.iter().map(|&i| fps[i as usize]).collect());
        // Before the arena allocates: neither hash vector is needed alongside it.
        drop(sorted);
        drop(hashes);
        let arena = StringArena::build_cheapest(&keys, &by_slot, data_len, fps_by_slot.as_deref());
        Ok(Self {
            mph: Some(mph),
            arena,
            n,
            side: Vec::new(),
        })
    }

    /// The build path for a key set in which at least two distinct keys share a [`hash_key`]
    /// value. One representative per distinct hash value builds the MPH; the colliding leftovers
    /// get tail ids `[m, n)` and are found through the side table instead. Split out of
    /// [`build`](Self::build) because it costs memory — the `(hash, index)` partition — that the
    /// overwhelmingly common case must not pay.
    #[cold]
    fn build_with_collisions<S: AsRef<str>>(
        keys: Vec<S>,
        hashes: Vec<u64>,
        fps: Option<Vec<u8>>,
        data_len: usize,
    ) -> Result<Self, IndexError> {
        let n = keys.len();
        let (mph_hashes, extras) = crate::hash::split_collisions(&hashes);
        let m = mph_hashes.len();
        let mph = Mphf::build(&mph_hashes)?;
        let mut is_extra = vec![false; n];
        for &(_, i) in &extras {
            is_extra[i as usize] = true;
        }
        // Slots hold key indices, not the keys: the arena copies the bytes anyway, and 4 bytes a
        // slot rather than a 16-byte `Option<&str>` is 12 bytes per key off the build's peak.
        let mut by_slot: Vec<u32> = vec![NO_KEY; m];
        for (i, h) in hashes.iter().enumerate() {
            if is_extra[i] {
                continue;
            }
            let slot = mph.index(*h) as usize;
            if slot >= m || by_slot[slot] != NO_KEY {
                return Err(IndexError::Build(
                    "perfect-hash: construction was not minimal/perfect",
                ));
            }
            by_slot[slot] = i as u32;
        }
        let fps_by_slot: Option<Vec<u8>> = fps.map(|fps| {
            by_slot
                .iter()
                .chain(extras.iter().map(|(_, i)| i))
                .map(|&i| fps[i as usize])
                .collect()
        });
        drop(hashes);
        drop(mph_hashes);
        let order: Vec<u32> = by_slot
            .iter()
            .copied()
            .chain(extras.iter().map(|&(_, i)| i))
            .collect();
        drop(by_slot);
        let arena = StringArena::build_cheapest(&keys, &order, data_len, fps_by_slot.as_deref());
        let mut side: Vec<(u64, u32)> = extras
            .iter()
            .enumerate()
            .map(|(j, &(h, _))| (h, (m + j) as u32))
            .collect();
        side.sort_unstable(); // by hash, for the binary search in `side_lookup`
        Ok(Self {
            mph: Some(mph),
            arena,
            n,
            side,
        })
    }

    /// Ids of keys whose 64-bit hash collides with another key's live here, off the hot path: the
    /// probe runs only after the arena comparison has already missed (or, for `id_unchecked`, only
    /// when the table is non-empty — i.e. for indexes that actually contain a collision).
    #[cold]
    fn side_lookup(&self, h: u64, key: &[u8]) -> Option<u32> {
        let start = self.side.partition_point(|e| e.0 < h);
        self.side[start..]
            .iter()
            .take_while(|e| e.0 == h)
            .find(|e| self.arena.holds(e.1 as usize, key))
            .map(|e| e.1)
    }

    /// Slot for a key hash; `None` only for an empty index. The MPH's remap covers every slot it
    /// can produce, so the answer is always a valid arena row and membership is decided by the
    /// stored key alone.
    #[inline(always)]
    fn slot_for(&self, h: u64) -> Option<usize> {
        Some(self.mph.as_ref()?.index(h) as usize)
    }

    /// Number of distinct keys.
    pub fn len(&self) -> usize {
        self.n
    }

    /// Whether the dictionary has no keys.
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Whether the index stores fingerprints — see
    /// [`build_with_fingerprints`](Self::build_with_fingerprints).
    pub fn has_fingerprints(&self) -> bool {
        self.arena.has_fingerprints()
    }

    /// Dense id of `key`, or `None` if absent (membership is verified against the stored key).
    #[inline]
    pub fn id(&self, key: &str) -> Option<u32> {
        self.id_bytes(key.as_bytes())
    }

    /// [`id`](Self::id) over the key's bytes.
    #[inline(always)]
    pub(crate) fn id_bytes(&self, key: &[u8]) -> Option<u32> {
        if self.arena.has_fingerprints() {
            return self.id_fingerprinted(key);
        }
        let slot = self.slot_for(hash_key_bytes(key))?;
        if self.arena.holds(slot, key) {
            return Some(slot as u32);
        }
        self.absent_or_collided(key)
    }

    #[inline(always)]
    fn id_fingerprinted(&self, key: &[u8]) -> Option<u32> {
        let (h, fp) = hash_pair_bytes(key);
        let slot = self.slot_for(h)?;
        if self.arena.holds_matching(slot, key, fp as u8) {
            return Some(slot as u32);
        }
        self.absent_or_collided(key)
    }

    /// Only after the compare, so that a hit does not ask and the hash need not stay live for a
    /// probe that next to no index can make.
    #[inline(always)]
    fn absent_or_collided(&self, key: &[u8]) -> Option<u32> {
        if self.side.is_empty() {
            return None;
        }
        self.side_lookup(hash_key_bytes(key), key)
    }

    /// Batched [`id`](Self::id): one call for many keys, aligned with the input (`None` where
    /// absent). Not just a loop — the key bytes are prefetched ahead of the hashing pass, slot
    /// resolution streams through the MPH with 16 queries' worth of prefetch in flight, and the
    /// arena's offset and data lines are prefetched ahead of the key comparison, so the cache
    /// misses a one-at-a-time loop pays per key overlap instead of serialising.
    ///
    /// Real-word bigrams at 10 M, against the per-key loop: **3.6×** when the batch's strings are
    /// scattered in memory (3.3× at 1 M, 3.2× at 5 M). Keys allocated in probe order are already
    /// visible to the hardware prefetcher, and there the win is the single FFI crossing rather
    /// than the prefetching. See [`crate::CompactHashIndex::ids_of`] for the same measurement in more
    /// detail — this index pays for the stored keys it compares against, which is why it is the
    /// slower of the two either way.
    pub fn ids_of<S: AsRef<str>>(&self, keys: &[S]) -> Vec<Option<u32>> {
        self.ids_of_with(keys.len(), |i| keys[i].as_ref().as_bytes())
    }

    /// [`ids_of`](Self::ids_of) over `n` keys given as bytes by position, for a caller whose keys
    /// are not `str`s — a lookup reading an Arrow buffer.
    pub(crate) fn ids_of_with<'a, F: Fn(usize) -> &'a [u8]>(
        &self,
        n: usize,
        key: F,
    ) -> Vec<Option<u32>> {
        let Some(mph) = &self.mph else {
            return vec![None; n];
        };
        // The slice holds the `String`/`&str` headers contiguously, but their bytes are wherever
        // they were allocated, so hashing a batch is one dependent cache miss per key. Pulling a
        // later key's first line in now is the prefetch the per-key `id` cannot make — it has no
        // next key to look at — and the compare pass below does the same for its own second touch.
        const AHEAD: usize = 16;
        let fingerprints = self.arena.has_fingerprints();
        let mut hashes: Vec<u64> = Vec::with_capacity(n);
        let mut fps: Vec<u8> = Vec::with_capacity(if fingerprints { n } else { 0 });
        for i in 0..n {
            if i + AHEAD < n {
                crate::blob::prefetch_key(key(i + AHEAD));
            }
            if fingerprints {
                let (h, fp) = hash_pair_bytes(key(i));
                hashes.push(h);
                fps.push(fp as u8);
            } else {
                hashes.push(hash_key_bytes(key(i)));
            }
        }
        // Every slot is a real arena row — the MPH's remap covers its whole slot range — so the
        // three passes are just a pipeline: pilots prefetched inside `index_all`, then the arena's
        // offset lines prefetched ahead of the span pass, then its data lines ahead of the compare.
        let slots = mph.index_all(&hashes);
        let spans = self.arena.spans_of(&slots, &fps, AHEAD);
        spans
            .iter()
            .zip(&slots)
            .enumerate()
            .map(|(i, (span, &slot))| {
                if let Some(Some(sp)) = spans.get(i + AHEAD / 2) {
                    self.arena.prefetch_span(*sp);
                }
                if i + AHEAD / 2 < n {
                    crate::blob::prefetch_key(key(i + AHEAD / 2));
                }
                let hit = span.and_then(|sp| {
                    (self.arena.bytes_at(sp) == Some(key(i))).then_some(slot as u32)
                });
                if hit.is_none() && !self.side.is_empty() {
                    return self.side_lookup(hashes[i], key(i));
                }
                hit
            })
            .collect()
    }

    /// Dense id of `key` **without** verifying membership: `key` MUST be one of the built keys, or the
    /// result is an arbitrary (but valid) slot in `[0, n)`. Skips the stored-key comparison that [`id`]
    /// does, so it is the fastest possible lookup — use it for a **fixed/closed vocabulary** (the
    /// canonical hot-path use of a perfect hash), where membership is already guaranteed. Returns `0`
    /// for an empty dictionary, and for a non-member whose slot falls past the MPH's remap (which is
    /// bounded rather than read unchecked — being unsafe on a wrong key is not one of the trade-offs
    /// this method makes). In the rare index that contains a 64-bit hash collision, keys sharing the
    /// collided hash resolve through the side table (which does compare stored keys — correctness for
    /// members is kept even there); every other index skips that with one predictable branch.
    ///
    /// [`id`]: PerfectHashIndex::id
    #[inline]
    pub fn id_unchecked(&self, key: &str) -> u32 {
        let h = hash_key(key);
        if !self.side.is_empty() {
            if let Some(id) = self.side_lookup(h, key.as_bytes()) {
                return id;
            }
        }
        self.slot_for(h).unwrap_or(0) as u32
    }

    /// Whether `key` is present.
    pub fn contains(&self, key: &str) -> bool {
        self.id(key).is_some()
    }

    /// Key for `id`, or `None` if out of range.
    pub fn key(&self, id: u32) -> Option<&str> {
        self.arena.get(id as usize)
    }

    /// Serialised header + owned sections (the arena is borrowed separately): shared by
    /// [`to_bytes`](Self::to_bytes) and the streaming [`save`](Self::save) so the two emit
    /// byte-identical blobs.
    fn serialised_parts(&self) -> Result<SerialisedParts, IndexError> {
        let mph_buf = match &self.mph {
            Some(mph) => mph.to_bytes(),
            None => Vec::new(),
        };
        let mut side_buf = Vec::with_capacity(self.side.len() * SIDE_ENTRY);
        for &(h, id) in &self.side {
            side_buf.extend_from_slice(&h.to_le_bytes());
            side_buf.extend_from_slice(&id.to_le_bytes());
        }
        let mut payload = crate::blob::BlockHasher::new();
        payload.update(&mph_buf);
        payload.update(self.arena.as_bytes());
        payload.update(&side_buf);
        let header = header_bytes(self.n, mph_buf.len(), self.side.len(), payload.finish());
        Ok((header, mph_buf, side_buf))
    }

    /// Serialise to a self-describing blob: `[magic "BMP5"][n u64][mph_len u64][side_len u32]
    /// [payload u64][check u32][MPH blob][arena bytes][side entries]`. Reloading queries correctly
    /// because the key hash is version-stable. `check` is a hash of the preceding header bytes and
    /// `payload` a streaming hash of everything after the header, so a blob that lost bytes in
    /// transit fails cleanly at load; the MPH region carries its own header and validates its own
    /// lengths, which is what makes [`from_bytes`](Self::from_bytes) a safe fn.
    pub fn to_bytes(&self) -> Result<Vec<u8>, IndexError> {
        let (header, mph_buf, side_buf) = self.serialised_parts()?;
        let arena = self.arena.as_bytes();
        let mut out = Vec::with_capacity(HEADER_V5 + mph_buf.len() + arena.len() + side_buf.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&mph_buf);
        out.extend_from_slice(arena);
        out.extend_from_slice(&side_buf);
        Ok(out)
    }

    /// Length of the [`to_bytes`](Self::to_bytes) blob in bytes, without producing it — for sizing
    /// a buffer or reporting bytes/key; [`save`](Self::save) writes exactly this many.
    pub fn serialized_len(&self) -> Result<usize, IndexError> {
        let mph = match &self.mph {
            Some(mph) => mph.byte_len(),
            None => 0,
        };
        Ok(HEADER_V5 + mph + self.arena.as_bytes().len() + self.side.len() * SIDE_ENTRY)
    }

    /// The key arena's bytes in the blob, in whichever layout the build chose: what the estimator
    /// takes out of a sample's blob to fit the rest.
    pub(crate) fn arena_len(&self) -> usize {
        self.arena.as_bytes().len()
    }

    /// Reconstruct from [`PerfectHashIndex::to_bytes`] output.
    ///
    /// Safe on arbitrary bytes. Every array the index will read is bounded by a length this crate
    /// wrote and checks here — the framing (magic, lengths, arena offsets, side ids) and the MPH's
    /// own header alike — so a crafted blob is at worst *wrong*, never unsound. Owned loads also
    /// verify a streaming checksum of the whole payload, which is what turns accidental corruption
    /// into a clean error rather than a wrong answer.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, IndexError> {
        Self::from_shared(SharedBytes::copy_of(bytes), true)
    }

    /// The lexindex framing of `blob`, parsed and bounds-validated — magic, header checksum, the
    /// payload checksum when `verify` (owned loads; off for mmap so mapping stays proportional to
    /// the MPH alone), lengths, the side table and the arena — with the MPH region located but
    /// **not** deserialised. Safe on arbitrary bytes: this is the half a property test fuzzes, and
    /// everything `from_shared` trusts comes out of here.
    /// Whether the framing of `bytes` parses. Exists for the libFuzzer target in `fuzz/`, which
    /// lives in its own crate and so cannot reach `parse_frame` (private, and returning a private
    /// type). See the `lexindex::fuzzing` module.
    #[cfg(feature = "fuzzing")]
    pub(crate) fn fuzz_parse_frame(bytes: &[u8], verify: bool) -> bool {
        let Ok(frame) = Self::parse_frame(&SharedBytes::copy_of(bytes), verify) else {
            return false;
        };
        // `holds` reads without the checks the load has proved: a crafted arena must prove them
        // too. It says what the checked read says, whatever that is.
        let arena = &frame.arena;
        for i in [0, frame.n / 2, frame.n.saturating_sub(1), frame.n] {
            let stored = arena.span(i).and_then(|span| arena.bytes_at(span));
            let key = stored.unwrap_or(b"");
            assert_eq!(arena.holds(i, key), stored.is_some());
            let matching = arena
                .span_matching(i, 0)
                .and_then(|span| arena.bytes_at(span));
            assert_eq!(arena.holds_matching(i, key, 0), matching == Some(key));
        }
        true
    }

    /// Load `bytes` both ways -- checked, and without the payload checksum as `load_mmap` loads --
    /// and query what loaded; `true` if the checked way did. The perfect hash, its remap and the
    /// side table are read past the framing, and a crafted blob may answer wrong ids, never ids
    /// outside `[0, n)`: every stored key is read back and asked for, beside a fixed set of
    /// strangers, through `id`, `id_unchecked` and `ids_of`.
    #[cfg(feature = "fuzzing")]
    pub(crate) fn fuzz_load_and_query(bytes: &[u8]) -> bool {
        let checked = Self::from_bytes(bytes).ok();
        let framed = Self::from_shared(SharedBytes::copy_of(bytes), false).ok();
        assert!(
            checked.is_none() || framed.is_some(),
            "the framing is the checked path's"
        );
        for idx in checked.iter().chain(&framed) {
            let n = idx.len();
            let mut probes = crate::blob::fuzz_probes();
            probes.extend((0..n.min(4096)).filter_map(|i| idx.key(i as u32).map(str::to_owned)));
            assert_eq!(idx.key(n as u32), None, "key({n})");
            for q in &probes {
                assert!(idx.id(q).is_none_or(|id| (id as usize) < n), "id({q:?})");
                assert!(
                    (idx.id_unchecked(q) as usize) < n.max(1),
                    "id_unchecked({q:?})"
                );
            }
            assert!(
                idx.ids_of(&probes)
                    .iter()
                    .flatten()
                    .all(|&id| (id as usize) < n)
            );
        }
        checked.is_some()
    }

    /// Every remap entry of a build over `remapped` at each boundary value in turn
    /// ([`Mphf::with_remap_boundaries`]), written out, and every byte position of a build over
    /// `small` overwritten with each ([`crate::blob::fuzz_overwrites`]): each copy loaded and
    /// queried by [`fuzz_load_and_query`](Self::fuzz_load_and_query). How many of each ran.
    #[cfg(feature = "fuzzing")]
    pub(crate) fn fuzz_boundaries(remapped: &[String], small: &[String]) -> (usize, usize) {
        let mut idx = Self::build(remapped).expect("a build");
        let variants = idx
            .mph
            .as_ref()
            .map_or_else(Vec::new, Mphf::with_remap_boundaries);
        let remaps = variants.len();
        for mph in variants {
            let kept = idx.mph.replace(mph);
            Self::fuzz_load_and_query(&idx.to_bytes().expect("a blob"));
            idx.mph = kept;
        }
        let blob = Self::build(small)
            .expect("a build")
            .to_bytes()
            .expect("a blob");
        let overwrites =
            crate::blob::fuzz_overwrites(&blob, small.len(), Self::fuzz_load_and_query);
        (remaps, overwrites)
    }

    fn parse_frame(blob: &SharedBytes, verify: bool) -> Result<Frame, IndexError> {
        let bytes = blob.as_ref();
        if bytes.len() < 4 {
            return Err(IndexError::Format("bad magic or truncated header"));
        }
        if LEGACY_MAGICS.contains(&<&[u8; 4]>::try_from(&bytes[0..4]).expect("4 bytes")) {
            return Err(IndexError::Format(
                "perfect-hash: blob written by lexindex < 4.0, keyed on a hash this version no \
                 longer computes; rebuild the index from its keys",
            ));
        }
        let magic = &bytes[0..4];
        if magic == MAGIC_V8 {
            return Err(IndexError::Format(crate::blob::REFUSED_BMP8));
        }
        if magic != MAGIC_V9 || bytes.len() < HEADER_V5 {
            return Err(IndexError::Format("bad magic or truncated header"));
        }
        let check = u32::from_le_bytes(bytes[CHECKED_V5..HEADER_V5].try_into().unwrap());
        if check != crate::blob::hash_bytes(&bytes[..CHECKED_V5]) as u32 {
            return Err(IndexError::Format("header checksum mismatch"));
        }
        let side_len = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
        // Owned loads verify the whole payload — one streaming pass over everything after the
        // header — so a flipped byte in the MPH region, the arena or the side table is rejected
        // here rather than surfacing as a wrong answer later.
        if verify {
            let stored = u64::from_le_bytes(bytes[24..32].try_into().unwrap());
            if stored != crate::blob::hash_block(&bytes[HEADER_V5..]) {
                return Err(IndexError::Format("payload checksum mismatch"));
            }
        }
        let (header, len_at) = (HEADER_V5, 12);
        let n64 = u64::from_le_bytes(bytes[4..12].try_into().unwrap());
        if n64 > u32::MAX as u64 {
            return Err(IndexError::Format(
                "perfect-hash: header claims more than u32::MAX keys",
            ));
        }
        let n = n64 as usize;
        if side_len > n || (side_len == n && n > 0) {
            return Err(IndexError::Format("side table length out of range"));
        }
        let m = n - side_len;
        // `mph_len` and the side-byte count are header-supplied; convert and multiply checked so a
        // fabricated length fails cleanly on every target width instead of truncating or wrapping
        // on a 32-bit one.
        let mph_len = usize::try_from(u64::from_le_bytes(
            bytes[len_at..len_at + 8].try_into().unwrap(),
        ))
        .map_err(|_| IndexError::Format("mph length out of range"))?;
        let side_bytes = side_len
            .checked_mul(SIDE_ENTRY)
            .ok_or(IndexError::Format("side table length out of range"))?;
        let side_start = bytes
            .len()
            .checked_sub(side_bytes)
            .ok_or(IndexError::Format("side table length out of range"))?;
        let mph_end = header
            .checked_add(mph_len)
            .filter(|&e| e <= side_start)
            .ok_or(IndexError::Format("mph length out of range"))?;
        let mut side: Vec<(u64, u32)> = bytes[side_start..]
            .chunks_exact(SIDE_ENTRY)
            .map(|e| {
                (
                    u64::from_le_bytes(e[0..8].try_into().unwrap()),
                    u32::from_le_bytes(e[8..12].try_into().unwrap()),
                )
            })
            .collect();
        side.sort_unstable(); // restore the binary-search invariant regardless of the blob
        // Side ids must be exactly the tail range [m, n) — the arena rows the MPH does not cover.
        // Checked structurally, not via the checksums: those only vouch for transport, and a wrong
        // id here would alias two keys onto one row or dangle past the arena.
        let mut ids: Vec<u32> = side.iter().map(|e| e.1).collect();
        ids.sort_unstable();
        if !ids.iter().copied().eq(m as u32..n as u32) {
            return Err(IndexError::Format(
                "perfect-hash: side-table ids are not the tail id range",
            ));
        }
        let arena = StringArena::from_shared(
            blob.subslice(mph_end, side_start)
                .ok_or(IndexError::Format("arena range out of range"))?,
        )?;
        if arena.len() != n {
            return Err(IndexError::Format("mph / arena length mismatch"));
        }
        Ok(Frame {
            n,
            mph: header..mph_end,
            arena,
            side,
        })
    }

    /// Reconstruct from a shared byte source: the validated framing from
    /// [`parse_frame`](Self::parse_frame), then the MPH structure (a few bytes/key) copied into
    /// owned memory; the key arena — the bulk of the blob — is borrowed zero-copy, so a
    /// memory-mapped load never copies it. Backs `from_bytes`, `load` and `load_mmap`.
    fn from_shared(blob: SharedBytes, verify: bool) -> Result<Self, IndexError> {
        let Frame {
            n,
            mph,
            arena,
            side,
        } = Self::parse_frame(&blob, verify)?;
        let m = n - side.len();
        let mph = if n == 0 {
            None
        } else {
            let mph = Mphf::from_bytes(&blob.as_ref()[mph])?;
            if mph.n() != m as u64 {
                return Err(IndexError::Format("mph / header length mismatch"));
            }
            Some(mph)
        };
        Ok(Self {
            mph,
            arena,
            n,
            side,
        })
    }

    /// Write the dictionary to `path` — the same bytes as [`to_bytes`](Self::to_bytes), streamed
    /// section by section, so saving peaks at the index's own memory plus the small MPH buffer
    /// rather than a full serialised copy.
    pub fn save(&self, path: impl AsRef<std::path::Path>) -> Result<(), IndexError> {
        crate::blob::write_atomically_with(path.as_ref(), |w| self.write_to(w))
    }

    /// The [`to_bytes`](Self::to_bytes) blob streamed into `w`: the header, the hash and the side
    /// table from their serialised parts, the arena from where it is.
    pub(crate) fn write_to(&self, w: &mut dyn std::io::Write) -> Result<(), IndexError> {
        let (header, mph_buf, side_buf) = self.serialised_parts()?;
        w.write_all(&header)?;
        w.write_all(&mph_buf)?;
        w.write_all(self.arena.as_bytes())?;
        w.write_all(&side_buf)?;
        Ok(())
    }

    /// Build straight to `path` **without ever holding the keys**, for a corpus that does not fit
    /// in memory. Returns the number of keys written.
    ///
    /// The file is a blob that answers exactly as [`build`](Self::build) + [`save`](Self::save)
    /// would have for the same key set — every key a member, every `key(id)` round trip intact,
    /// the same ids — and, short of two keys sharing a 64-bit hash, **the same bytes** whenever
    /// `build` keeps a blocked arena, which a test holds it to: the arena's offset encoding is
    /// chosen from the key lengths, which pass one records, and the MPH is deterministic. Where
    /// `build` merges the keys into one superstring instead, this file keeps the blocked arena and
    /// is that much larger — merging needs every key at once, which is what this build exists not
    /// to hold. With a collision the colliding keys' tail ids follow the source's order instead of
    /// sorted order; every other id still agrees.
    ///
    /// `source` is a *factory*, not an iterator, and it is called **twice**. That is the shape the
    /// problem has, not an inconvenience: the arena stores keys in slot order, slot order is only
    /// known once the perfect hash is built, and the perfect hash needs every key's hash first.
    /// Pass one hashes the corpus and records lengths (12 bytes per key, nothing else); the offset
    /// table follows from the lengths alone; pass two replays the corpus and places each key. A
    /// one-shot iterator cannot be passed by construction, which is the point — the signature
    /// states the requirement instead of documenting it.
    ///
    /// Pass two must replay **the same keys in the same order**, and is held to it: every key is
    /// checked against the slot hash and length pass one recorded, and both passes fold a second,
    /// independent 64-bit hash of every key into an ordered digest that must agree before the
    /// file is published — a 64-bit check, so probabilistic: a substitution passes it with
    /// probability 2⁻⁶⁴, and what it certifies is a repeat of pass one, nothing about the keys
    /// themselves. A source that drops, adds, reorders or substitutes a key — two keys
    /// sharing the slot hash at equal length included — is refused with [`IndexError::Build`]
    /// and the target is left untouched.
    ///
    /// **Keys must be distinct.** [`build`](Self::build) sorts and deduplicates, which this cannot
    /// do: a repeated hash in pass one is either a duplicate key or a genuine 64-bit collision, and
    /// which one it is changes `n`, the tail ids and therefore every offset already computed — a
    /// third pass. With distinct keys required, a repeat is by definition a collision, and a
    /// duplicate is caught (by comparing the two written entries) before the file is published.
    ///
    /// Measured on the same key set both ways (`examples/peak.rs`, real-word pairs): the whole
    /// process peaks at **471 MB at 10 M keys against 1 272 MB** for `build` handed a list of the
    /// same keys, and 87 against 146 at 1 M. Of the streamed build's 44.1 bytes per key, 23.5 are
    /// the output file itself — the arena is written through a mapping, so its pages are resident
    /// until the kernel writes them back (reclaimable page cache, not anonymous memory). The
    /// anonymous part is 20.6 bytes per key, flat in `n`, which is what the design predicts: eight
    /// for the hash, four for the length, eight for the sorted copy that looks for collisions.
    ///
    /// **Transient disk space**: an output whose key arena exceeds 32 MB is filled through a spill
    /// file alongside it, so the build needs roughly 2.2x the output size free in the target
    /// directory until it finishes. Filling the arena directly instead is what made the build write
    /// its file dozens of times over — the arena is filled in perfect-hash slot order, which is
    /// random with respect to file offset, so the whole mapping stays dirty for the whole pass and
    /// the kernel writes it back over and over. The spill is written sequentially,
    /// removed on every exit path, and on a machine with memory to spare it never reaches the disk
    /// at all.
    #[cfg(feature = "mmap")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mmap")))]
    pub fn build_to_file<F, I, S>(
        path: impl AsRef<std::path::Path>,
        source: F,
    ) -> Result<usize, IndexError>
    where
        F: FnMut() -> I,
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::build_to_file_checked(path, source, || Ok(()), false)
    }

    /// [`build_to_file`](Self::build_to_file) with the fingerprints of
    /// [`build_with_fingerprints`](Self::build_with_fingerprints): the file
    /// `build_with_fingerprints` and [`save`](Self::save) would have written, without holding
    /// the keys. As for `build_to_file`, that is the same ids and, where the in-memory build keeps a
    /// blocked arena, the same bytes; where it merges its arena, this file keeps the blocked one
    /// and is larger.
    #[cfg(feature = "mmap")]
    pub fn build_to_file_with_fingerprints<F, I, S>(
        path: impl AsRef<std::path::Path>,
        source: F,
    ) -> Result<usize, IndexError>
    where
        F: FnMut() -> I,
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::build_to_file_checked(path, source, || Ok(()), true)
    }

    /// [`build_to_file`](Self::build_to_file) with a last word from the caller, asked after each
    /// pass over the source — the second time **inside** the atomic write, before the rename that
    /// publishes the file.
    ///
    /// It exists for a source that cannot report failure through its iterator: the Python binding
    /// adapts an arbitrary iterable, and one that raises halfway simply stops. Without this hook a
    /// deterministic failure would stop both passes at the same key, the two passes would agree,
    /// and a truncated index would be renamed over whatever was at `path`. Returning `Err` after
    /// pass one abandons the build before the perfect hash is even built; after pass two it aborts
    /// the write with the temporary removed and the target untouched.
    #[cfg(feature = "mmap")]
    pub(crate) fn build_to_file_checked<F, I, S, C>(
        path: impl AsRef<std::path::Path>,
        source: F,
        check: C,
        fingerprints: bool,
    ) -> Result<usize, IndexError>
    where
        F: FnMut() -> I,
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        C: FnMut() -> Result<(), IndexError>,
    {
        Self::build_to_file_windowed(path, source, check, SPILL_WINDOW, fingerprints)
    }

    /// [`build_to_file_checked`](Self::build_to_file_checked) with the arena window size exposed.
    ///
    /// Only the tests pass anything but [`SPILL_WINDOW`]: an arena large enough to need more than
    /// one 32 MB window is far too large to build in a unit test, and a windowing bug that only
    /// appears past 32 MB of keys is exactly the kind this has to catch.
    #[cfg(feature = "mmap")]
    fn build_to_file_windowed<F, I, S, C>(
        path: impl AsRef<std::path::Path>,
        mut source: F,
        mut check: C,
        window: usize,
        fingerprints: bool,
    ) -> Result<usize, IndexError>
    where
        F: FnMut() -> I,
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
        C: FnMut() -> Result<(), IndexError>,
    {
        let mut hashes: Vec<u64> = Vec::new();
        let mut lens: Vec<u32> = Vec::new();
        let mut fps: Option<Vec<u8>> = fingerprints.then(Vec::new);
        let mut digest = 0u64;
        for item in source() {
            let key = item.as_ref();
            lens.push(u32::try_from(key.len()).map_err(|_| {
                IndexError::Build("perfect-hash: a key is longer than u32::MAX bytes")
            })?);
            let (hash, fingerprint) = hash_pair(key);
            hashes.push(hash);
            if let Some(fps) = &mut fps {
                fps.push(fingerprint as u8);
            }
            digest = fold_digest(digest, fingerprint);
        }
        check()?;
        let n = hashes.len();
        if n > u32::MAX as usize {
            return Err(IndexError::Build(
                "perfect-hash: more than u32::MAX keys; ids are u32",
            ));
        }
        if n == 0 {
            return Self::build_with(Vec::<&str>::new(), fingerprints)?
                .save(path)
                .map(|()| 0);
        }
        // Same shape as `build`: a sorted copy answers whether any two keys share a hash and, when
        // none does, is what the MPH is built from. The `(hash, index)` partition is 16 bytes per
        // key and is only paid for when a collision actually exists.
        let mut sorted = hashes.clone();
        sorted.sort_unstable();
        let collided = sorted.windows(2).any(|w| w[0] == w[1]);
        let (mph_hashes, extras) = if collided {
            drop(sorted);
            crate::hash::split_collisions(&hashes)
        } else {
            (sorted, Vec::new())
        };
        let m = mph_hashes.len();
        let mph = Mphf::build(&mph_hashes)?;

        // Where each *input* key goes: its MPH slot, or a tail id for the rare extra. Both
        // side tables below are allocated only when a collision actually exists, which needs
        // n ≈ 10^8 to reach a probability of 1e-4.
        let mut is_extra = Vec::new();
        let mut collided_hashes = std::collections::HashSet::new();
        if collided {
            is_extra = vec![false; n];
            for &(h, i) in &extras {
                is_extra[i as usize] = true;
                collided_hashes.insert(h);
            }
        }
        let mut slot_of: Vec<u32> = vec![NO_KEY; n];
        let mut taken = vec![false; m];
        let mut rep_of: std::collections::HashMap<u64, u32> = std::collections::HashMap::new();
        for (i, h) in hashes.iter().enumerate() {
            if collided && is_extra[i] {
                continue;
            }
            let slot = mph.index(*h) as usize;
            if slot >= m || taken[slot] {
                return Err(IndexError::Build(
                    "perfect-hash: construction was not minimal/perfect",
                ));
            }
            taken[slot] = true;
            slot_of[i] = slot as u32;
            if collided_hashes.contains(h) {
                rep_of.insert(*h, i as u32);
            }
        }
        for (j, &(_, i)) in extras.iter().enumerate() {
            slot_of[i as usize] = (m + j) as u32;
        }
        drop(taken);
        drop(is_extra);
        drop(mph_hashes);

        let mut len_by_slot = vec![0u32; n];
        let mut fp_by_slot: Option<Vec<u8>> = fps.as_ref().map(|_| vec![0u8; n]);
        for (i, &slot) in slot_of.iter().enumerate() {
            len_by_slot[slot as usize] = lens[i];
            if let (Some(by_slot), Some(fps)) = (&mut fp_by_slot, &fps) {
                by_slot[slot as usize] = fps[i];
            }
        }
        drop(lens);
        drop(fps);
        let (arena_prefix, data_len, tag, arena_tail) =
            StringArena::prefix_for_lengths(&len_by_slot, fp_by_slot.as_deref());
        drop(len_by_slot);
        drop(fp_by_slot);

        let mut side: Vec<(u64, u32)> = extras
            .iter()
            .enumerate()
            .map(|(j, &(h, _))| (h, (m + j) as u32))
            .collect();
        side.sort_unstable();
        let mut side_buf = Vec::with_capacity(side.len() * SIDE_ENTRY);
        for &(h, id) in &side {
            side_buf.extend_from_slice(&h.to_le_bytes());
            side_buf.extend_from_slice(&id.to_le_bytes());
        }
        let mph_buf = mph.to_bytes();
        drop(mph);

        let arena_start = HEADER_V5 + mph_buf.len();
        let data_start = arena_start + arena_prefix.len();
        let arena_end = data_start + data_len + arena_tail.len();
        let total = arena_end + side_buf.len();
        crate::blob::write_atomically_with(path.as_ref(), |w| {
            let file: &mut std::fs::File = w.get_mut();
            file.set_len(total as u64)?;
            // SAFETY: the file was created exclusively by `write_atomically_with` under a name no
            // other process knows yet, and nothing else touches it until the rename below.
            let mut map = unsafe { memmap2::MmapMut::map_mut(&*file)? };
            map[HEADER_V5..arena_start].copy_from_slice(&mph_buf);
            map[arena_start..data_start].copy_from_slice(&arena_prefix);
            map[data_start + data_len..arena_end].copy_from_slice(&arena_tail);
            map[arena_end..].copy_from_slice(&side_buf);

            let layout = ArenaLayout {
                prefix: &arena_prefix,
                tail: &arena_tail,
                tag,
                data_start,
                data_len,
                window,
            };
            // An arena that fits in one window is already confined, so it is filled straight
            // through the mapping and no temporary is created; past that the fill goes through a
            // spill so the dirty set stays one window wide. See [`SPILL_WINDOW`] for the
            // measurements behind the threshold.
            let mut replayed = 0u64;
            let i = if data_len <= window {
                let mut i = 0usize;
                for item in source() {
                    let key = item.as_ref();
                    if i >= n {
                        return Err(IndexError::Build(REPLAY_MISMATCH));
                    }
                    let span = replay_span(&layout, hashes[i], slot_of[i], key, &mut replayed)?;
                    map[span].copy_from_slice(key.as_bytes());
                    i += 1;
                }
                i
            } else {
                fill_arena_windowed(
                    &mut map,
                    &layout,
                    &hashes,
                    &slot_of,
                    &mut source,
                    path.as_ref(),
                    &mut replayed,
                )?
            };
            if i != n || replayed != digest {
                return Err(IndexError::Build(REPLAY_MISMATCH));
            }
            // Every extra shares a hash with its representative. Distinct keys make that a genuine
            // 64-bit collision, which the side table handles; equal keys mean the caller broke the
            // one precondition this build has, and the file must not be published.
            for &(h, i) in &extras {
                let rep = rep_of[&h] as usize;
                if map[layout.span(slot_of[i as usize] as usize)]
                    == map[layout.span(slot_of[rep] as usize)]
                {
                    return Err(IndexError::Build(
                        "perfect-hash: build_to_file needs distinct keys and the source repeated one",
                    ));
                }
            }

            check()?;

            let mut payload = crate::blob::BlockHasher::new();
            payload.update(&map[HEADER_V5..]);
            let header = header_bytes(n, mph_buf.len(), side.len(), payload.finish());
            map[..HEADER_V5].copy_from_slice(&header);
            map.flush()?;
            Ok(())
        })?;
        Ok(n)
    }

    /// Load a dictionary previously written with [`PerfectHashIndex::save`] (reads the whole file
    /// and verifies the payload checksum). Safe on any file — see
    /// [`from_bytes`](Self::from_bytes).
    pub fn load(path: impl AsRef<std::path::Path>) -> Result<Self, IndexError> {
        Self::from_shared(SharedBytes::from_owned(std::fs::read(path)?), true)
    }

    /// Memory-map the file and borrow the key arena (the bulk of the blob) zero-copy; only the small
    /// MPH structure is read into memory. Skips the payload-checksum scan `load` performs — the
    /// mapped file is trusted intact.
    ///
    /// # Safety
    /// One obligation, and it is not about the bytes: the file must not be modified or truncated by
    /// any process while the returned index is alive, because the index borrows the mapping. A
    /// crafted file is *not* undefined behaviour here — the same validation
    /// [`from_bytes`](Self::from_bytes) performs runs on the mapping — it is merely wrong. See
    /// [`StringIndex::load_mmap`](crate::StringIndex::load_mmap) for the full contract.
    #[cfg(feature = "mmap")]
    #[cfg_attr(docsrs, doc(cfg(feature = "mmap")))]
    pub unsafe fn load_mmap(path: impl AsRef<std::path::Path>) -> Result<Self, IndexError> {
        let file = std::fs::File::open(path)?;
        // SAFETY: forwarded from this function's own contract.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        Self::from_shared(SharedBytes::from_mmap(std::sync::Arc::new(mmap)), false)
    }

    /// [`load_mmap`](Self::load_mmap) plus the payload checksum [`load`](Self::load) makes: one
    /// pass over the mapping at load, pages still shared and the bulk still borrowed. For a file
    /// you wrote but did not carry yourself.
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
        // SAFETY: forwarded from this function's own contract.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        Self::from_shared(SharedBytes::from_mmap(std::sync::Arc::new(mmap)), true)
    }
}

/// The arena's layout byte without its fingerprint and overflow bits.
#[cfg(test)]
fn split_tag(idx: &PerfectHashIndex) -> u8 {
    idx.arena.tag() & !0xC0
}

/// `idx`'s blob with its arena laid out blocked, from its own keys in slot order — what the
/// streamed build writes, never holding the keys it would need to merge them, and what `build`
/// wrote before it could.
#[cfg(test)]
fn blocked_blob(mut idx: PerfectHashIndex) -> Vec<u8> {
    let keys: Vec<String> = (0..idx.n as u32)
        .map(|id| idx.key(id).unwrap().to_owned())
        .collect();
    let data_len = keys.iter().map(String::len).sum();
    let fps: Option<Vec<u8>> = idx
        .has_fingerprints()
        .then(|| keys.iter().map(|k| hash_pair(k).1 as u8).collect());
    idx.arena = StringArena::build_exact(&keys, keys.len(), data_len, fps.as_deref());
    idx.to_bytes().unwrap()
}

#[cfg(all(test, feature = "mmap"))]
mod stream_build_tests {
    use super::*;

    /// A directory of this test's own. Shared temp names would be enough for the files themselves,
    /// but one test below asserts that *no* `.tmp` is left behind, and the tests run in parallel:
    /// scanning a shared directory would see a sibling's temporary and fail at random.
    fn tmp(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lexindex_bmpstream_{}_{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("index.bmp")
    }

    /// `build_to_file_with_fingerprints` writes the bytes `build_with_fingerprints` and `save`
    /// would, through the direct fill and through the spill, and the file maps with its
    /// fingerprints.
    #[test]
    fn build_to_file_with_fingerprints_writes_the_in_memory_blob() {
        let keys: Vec<String> = (0..500).map(|i| format!("w{i}")).collect();
        let mem = PerfectHashIndex::build_with_fingerprints(&keys).unwrap();
        let want = mem.to_bytes().unwrap();
        let direct = tmp("fp-direct.bmp");
        assert_eq!(
            PerfectHashIndex::build_to_file_with_fingerprints(&direct, || keys.iter()).unwrap(),
            keys.len()
        );
        assert_eq!(std::fs::read(&direct).unwrap(), want);
        let spilled = tmp("fp-spilled.bmp");
        PerfectHashIndex::build_to_file_windowed(&spilled, || keys.iter(), || Ok(()), 64, true)
            .unwrap();
        assert_eq!(std::fs::read(&spilled).unwrap(), want);
        // SAFETY: a file this test just wrote, and nothing else touches it.
        let mapped = unsafe { PerfectHashIndex::load_mmap(&direct) }.unwrap();
        assert!(mapped.has_fingerprints());
        assert_eq!(mapped.id("w42"), mem.id("w42"));
        assert_eq!(mapped.id("w42x"), None);
        drop(mapped);
        std::fs::remove_file(&direct).ok();
        std::fs::remove_file(&spilled).ok();
    }

    /// One long key among short ones keeps the arena on one-byte blocks with an overflow entry,
    /// and the file build writes that entry behind the data — through the direct fill and through
    /// the spill — byte for byte as the in-memory build does.
    #[test]
    fn build_to_file_writes_an_overflow_entry_behind_the_data() {
        let mut keys: Vec<String> = (0..500).map(|i| format!("w{i}")).collect();
        keys[250] = "x".repeat(5_000);
        let mem = PerfectHashIndex::build(&keys).unwrap();
        assert_eq!(
            mem.arena.tag(),
            0x51,
            "one-byte blocks with an overflow table"
        );
        let want = mem.to_bytes().unwrap();
        let direct = tmp("overflow-direct.bmp");
        assert_eq!(
            PerfectHashIndex::build_to_file(&direct, || keys.iter()).unwrap(),
            keys.len()
        );
        assert_eq!(std::fs::read(&direct).unwrap(), want);
        let spilled = tmp("overflow-spilled.bmp");
        PerfectHashIndex::build_to_file_windowed(&spilled, || keys.iter(), || Ok(()), 64, false)
            .unwrap();
        assert_eq!(std::fs::read(&spilled).unwrap(), want);
        // SAFETY: a file this test just wrote, and nothing else touches it.
        let mapped = unsafe { PerfectHashIndex::load_mmap(&direct) }.unwrap();
        let id = mapped.id(&keys[250]).unwrap();
        assert_eq!(mapped.key(id), Some(keys[250].as_str()));
        assert_eq!(mapped.id("w250"), None);
        drop(mapped);
        std::fs::remove_file(&direct).ok();
        std::fs::remove_file(&spilled).ok();
    }

    #[test]
    fn build_to_file_builds_an_index_indistinguishable_from_the_in_memory_one() {
        // Keys deliberately of different lengths and not in sorted order: the streaming build has
        // to place them by slot, which is neither input nor sorted order.
        let keys: Vec<String> = (0..2_000)
            .map(|i| format!("key-{i}-{}", "x".repeat(i % 17)))
            .collect();
        let path = tmp("same.bmp");
        let n = PerfectHashIndex::build_to_file(&path, || keys.iter()).unwrap();
        assert_eq!(n, keys.len());

        // Byte for byte against `build` + `save`, which is stronger than "answers the same": both
        // derive the arena's encoding from the same key lengths in the same slot order, and the MPH
        // is deterministic, so the only way the files can differ is a bug in one of the two writers.
        let in_memory = PerfectHashIndex::build(&keys).unwrap().to_bytes().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), in_memory, "streamed blob");

        let idx = PerfectHashIndex::load(&path).unwrap();
        assert_eq!(idx.len(), keys.len());
        let mut ids: Vec<u32> = Vec::with_capacity(keys.len());
        for k in &keys {
            let id = idx.id(k).expect("every key is a member");
            assert_eq!(idx.key(id), Some(k.as_str()));
            ids.push(id);
        }
        ids.sort_unstable();
        assert!(
            ids.iter().copied().eq(0..keys.len() as u32),
            "ids are exactly the dense range [0, n)"
        );
        assert_eq!(idx.id("not-a-key"), None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// `window_of` is asked for a slot whose offset is exactly `data_len`, which is what a
    /// zero-length key in the last arena position produces; without the clamp that indexes one
    /// past the last window. The public build cannot be steered into it — which slot the empty key
    /// lands in is the perfect hash's choice — so the invariant is pinned directly.
    #[test]
    fn window_of_clamps_a_zero_length_key_at_the_end_of_the_arena() {
        let (prefix, data_len, tag, tail) = StringArena::prefix_for_lengths(&[4, 4, 0], None);
        assert_eq!(data_len, 8);
        let layout = ArenaLayout {
            prefix: &prefix,
            tail: &tail,
            tag,
            data_start: 0,
            data_len,
            window: 4,
        };
        let windows = data_len.div_ceil(layout.window);
        assert_eq!(windows, 2);
        assert_eq!(layout.window_of(2, windows), windows - 1);
        assert!(layout.span(2).is_empty());
    }

    /// A 64-bit hash collision cannot be found in a test, so the collision is supplied instead:
    /// `replay_span` is handed the hash of the key it is about to see, which is exactly what a
    /// colliding second pass would produce, over a slot pass one sized for a longer key. Both fill
    /// paths go through this function, so this pins the invariant for both. Without the length
    /// check the direct path would panic inside `copy_from_slice` and the windowed path would write
    /// a short record and desynchronise the spill.
    #[test]
    fn a_replayed_key_of_the_wrong_length_is_refused_even_when_the_hash_matches() {
        let (prefix, data_len, tag, tail) = StringArena::prefix_for_lengths(&[3], None);
        let layout = ArenaLayout {
            prefix: &prefix,
            tail: &tail,
            tag,
            data_start: 0,
            data_len,
            window: 64,
        };
        assert_eq!(layout.span(0).len(), 3);

        // The hash matches by construction; only the length differs.
        let short = "b";
        match replay_span(&layout, hash_key(short), 0, short, &mut 0u64) {
            Err(IndexError::Build(msg)) => assert_eq!(msg, REPLAY_MISMATCH),
            other => panic!("expected a replay mismatch, got {other:?}"),
        }
        // The same length, the same hash: this is the ordinary path and it yields the slot.
        assert_eq!(
            replay_span(&layout, hash_key("abc"), 0, "abc", &mut 0u64).unwrap(),
            0..3
        );
        // A key whose hash does not match is refused before the length is ever consulted.
        assert!(replay_span(&layout, hash_key("zzz"), 0, "abc", &mut 0u64).is_err());
    }

    /// Nothing in a unit test can build a 32 MB arena, so the window is shrunk instead and the
    /// production path runs unchanged over hundreds of windows.
    #[test]
    fn build_to_file_windowed_answers_exactly_like_the_single_window_build() {
        let keys: Vec<String> = (0..2_000)
            .map(|i| format!("key-{i}-{}", "x".repeat(i % 17)))
            .collect();
        let wide = tmp("win_wide.bmp");
        let narrow = tmp("win_narrow.bmp");
        PerfectHashIndex::build_to_file(&wide, || keys.iter()).unwrap();
        let n =
            PerfectHashIndex::build_to_file_windowed(&narrow, || keys.iter(), || Ok(()), 64, false)
                .unwrap();
        assert_eq!(n, keys.len());

        let (a, b) = (
            PerfectHashIndex::load(&wide).unwrap(),
            PerfectHashIndex::load(&narrow).unwrap(),
        );
        assert_eq!(b.len(), keys.len());
        let mut ids: Vec<u32> = Vec::with_capacity(keys.len());
        for k in &keys {
            // Two builds over the same keys agree exactly, but this pair has different arena
            // widths, so assert only what the widths cannot change.
            assert!(a.contains(k) && b.contains(k), "{k}");
            let id = b.id(k).expect("every key is a member");
            assert_eq!(b.key(id), Some(k.as_str()));
            ids.push(id);
        }
        ids.sort_unstable();
        assert!(
            ids.iter().copied().eq(0..keys.len() as u32),
            "ids are exactly the dense range [0, n)"
        );
        assert_eq!(b.id("not-a-key"), None);
        std::fs::remove_dir_all(wide.parent().unwrap()).ok();
        std::fs::remove_dir_all(narrow.parent().unwrap()).ok();
    }

    /// Keys long enough that a 16-slot block cannot be described by one-byte offsets, so the arena
    /// is laid out with 256-slot blocks and two-byte ones. The streamed build reads its spans out
    /// of a prefix rather than a finished arena, so that second encoding has its own arithmetic in
    /// `span_at`, and this is the corpus that runs it — through the windowed path, where a wrong
    /// span would scatter a record into the wrong window rather than merely read the wrong bytes.
    ///
    /// These keys overlap, so the in-memory build merges them: the streamed blob is held to that
    /// index with its arena laid out blocked, the layout the stream writes.
    #[test]
    fn build_to_file_lays_out_two_byte_blocks_for_long_keys() {
        let keys: Vec<String> = (0..300).map(|i| format!("{i:040}")).collect();
        let path = tmp("wide_blocks.bmp");
        PerfectHashIndex::build_to_file_windowed(&path, || keys.iter(), || Ok(()), 512, false)
            .unwrap();

        let in_memory = PerfectHashIndex::build(&keys).unwrap();
        assert_eq!(split_tag(&in_memory), 0x13, "these keys merge in memory");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            blocked_blob(in_memory),
            "streamed blob"
        );

        let idx = PerfectHashIndex::load(&path).unwrap();
        assert_eq!(
            idx.arena.tag(),
            0x12,
            "these keys must not fit one-byte offsets"
        );
        for k in &keys {
            let id = idx.id(k).expect("every key is a member");
            assert_eq!(idx.key(id), Some(k.as_str()));
        }
        assert_eq!(idx.id("not-a-key"), None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// An empty key at the end of the arena starts exactly at `data_len`, one past the last
    /// window, which is why `window_of` clamps. Keys of length zero and one also make the windows
    /// land mid-key, so a record can straddle a boundary.
    #[test]
    fn build_to_file_windowed_handles_empty_and_boundary_keys() {
        let mut keys: Vec<String> = (0..200).map(|i| format!("{i:03}")).collect();
        keys.push(String::new());
        keys.push("z".to_string());
        let path = tmp("win_edge.bmp");
        for window in [1usize, 2, 3, 7, 64] {
            PerfectHashIndex::build_to_file_windowed(
                &path,
                || keys.iter(),
                || Ok(()),
                window,
                false,
            )
            .unwrap();
            // SAFETY: written by this crate a line above.
            let idx = PerfectHashIndex::load(&path).unwrap();
            for k in &keys {
                let id = idx
                    .id(k)
                    .unwrap_or_else(|| panic!("{k:?} at window {window}"));
                assert_eq!(idx.key(id), Some(k.as_str()), "window {window}");
            }
            assert_eq!(idx.id("nope"), None);
        }
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// The window buffers flush mid-pass once a window has accumulated `SPILL_BUF`, and that is
    /// the branch every real build spends its time in while the small-window tests above never
    /// reach it. Enough keys to overflow a window several times, and a window large enough that
    /// they land in only a few.
    #[test]
    fn build_to_file_windowed_flushes_buffers_mid_pass() {
        let keys: Vec<String> = (0..10_000)
            .map(|i| format!("key-{i:06}-{}", "y".repeat(i % 23)))
            .collect();
        let direct = tmp("win_flush_direct.bmp");
        let windowed = tmp("win_flush_windowed.bmp");
        PerfectHashIndex::build_to_file(&direct, || keys.iter()).unwrap();
        PerfectHashIndex::build_to_file_windowed(
            &windowed,
            || keys.iter(),
            || Ok(()),
            128 << 10,
            false,
        )
        .unwrap();
        let (a, b) = (
            PerfectHashIndex::load(&direct).unwrap(),
            PerfectHashIndex::load(&windowed).unwrap(),
        );
        for k in &keys {
            assert!(a.contains(k), "{k}");
            let id = b
                .id(k)
                .unwrap_or_else(|| panic!("{k} lost by the windowed fill"));
            assert_eq!(b.key(id), Some(k.as_str()));
        }
        std::fs::remove_dir_all(direct.parent().unwrap()).ok();
        std::fs::remove_dir_all(windowed.parent().unwrap()).ok();
    }

    /// A second pass that simply *stops early* is the failure the replay check cannot see key by
    /// key — every key it did produce matched — so the windowed fill reports the count back and
    /// the caller refuses on the total.
    #[test]
    fn build_to_file_windowed_refuses_a_source_that_replays_short() {
        let keys: Vec<String> = (0..300).map(|i| format!("k{i:04}")).collect();
        let path = tmp("win_short.bmp");
        let dir = path.parent().unwrap().to_path_buf();
        let mut pass = 0;
        let err = PerfectHashIndex::build_to_file_windowed(
            &path,
            || {
                pass += 1;
                let take = if pass > 1 { keys.len() - 5 } else { keys.len() };
                keys[..take].to_vec()
            },
            || Ok(()),
            16,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, IndexError::Build(_)), "{err}");
        assert!(!path.exists(), "a short replay must not publish a file");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".spill") || n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "left behind: {leftovers:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The spill is a second temporary next to the target, so it gets the same guarantee the
    /// output temporary already has: gone on success, and gone when the build refuses.
    #[test]
    fn build_to_file_windowed_leaves_no_spill_behind() {
        let keys: Vec<String> = (0..300).map(|i| format!("k{i:04}")).collect();
        let path = tmp("win_spill.bmp");
        let dir = path.parent().unwrap().to_path_buf();
        PerfectHashIndex::build_to_file_windowed(&path, || keys.iter(), || Ok(()), 16, false)
            .unwrap();

        // A source that replays a different key set: pass two fails after the spill exists.
        let mut pass = 0;
        let err = PerfectHashIndex::build_to_file_windowed(
            &path,
            || {
                pass += 1;
                let mut k = keys.clone();
                if pass > 1 {
                    k[7] = "different".to_string();
                }
                k
            },
            || Ok(()),
            16,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, IndexError::Build(_)), "{err}");

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".spill") || name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "left behind: {leftovers:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn build_to_file_matches_the_in_memory_index_key_for_key() {
        let keys: Vec<String> = (0..500).map(|i| format!("k{i:04}")).collect();
        let path = tmp("cross.bmp");
        PerfectHashIndex::build_to_file(&path, || keys.iter()).unwrap();
        // SAFETY: written by this crate a line above.
        let file = PerfectHashIndex::load(&path).unwrap();
        let mem = PerfectHashIndex::build(keys.iter()).unwrap();
        // The *ids* may differ (see above), but the round trip and the membership answers may not.
        for k in &keys {
            assert!(file.contains(k) && mem.contains(k));
            assert_eq!(file.key(file.id(k).unwrap()), Some(k.as_str()));
        }
        for miss in ["", "k9999", "K0000", "k0000 "] {
            assert_eq!(file.id(miss), None, "{miss}");
            assert_eq!(mem.id(miss), None, "{miss}");
        }
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn build_to_file_handles_an_empty_source() {
        let path = tmp("empty.bmp");
        assert_eq!(
            PerfectHashIndex::build_to_file(&path, Vec::<&str>::new).unwrap(),
            0
        );
        // SAFETY: written by this crate a line above.
        assert_eq!(PerfectHashIndex::load(&path).unwrap().len(), 0);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn build_to_file_refuses_a_duplicate_key_and_leaves_the_target_alone() {
        let path = tmp("dupe.bmp");
        PerfectHashIndex::build_to_file(&path, || ["a", "b"]).unwrap();
        let before = std::fs::read(&path).unwrap();

        let err = PerfectHashIndex::build_to_file(&path, || ["x", "y", "x"]).unwrap_err();
        assert!(
            format!("{err}").contains("distinct keys"),
            "unexpected error: {err}"
        );
        // The precondition is caught before the rename, so the previous index survives intact and
        // no temporary is left behind.
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .filter(|f| f.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporaries left behind: {leftovers:?}"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn build_to_file_refuses_a_source_that_does_not_replay() {
        let path = tmp("drift.bmp");
        let mut round = 0;
        let err = PerfectHashIndex::build_to_file(&path, || {
            round += 1;
            if round == 1 {
                vec!["a", "b", "c"]
            } else {
                vec!["a", "different", "c"]
            }
        })
        .unwrap_err();
        assert!(
            format!("{err}").contains("replay"),
            "unexpected error: {err}"
        );
        assert!(!path.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn build_to_file_refuses_a_source_that_replays_short() {
        let path = tmp("short.bmp");
        let mut round = 0;
        let err = PerfectHashIndex::build_to_file(&path, || {
            round += 1;
            if round == 1 {
                vec!["a", "b", "c"]
            } else {
                vec!["a", "b"]
            }
        })
        .unwrap_err();
        assert!(
            format!("{err}").contains("replay"),
            "unexpected error: {err}"
        );
        assert!(!path.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shorthand: the loader is safe now, and every blob below is either produced by this crate
    /// or a deliberate corruption of one.
    fn from_bytes(bytes: &[u8]) -> Result<PerfectHashIndex, IndexError> {
        PerfectHashIndex::from_bytes(bytes)
    }

    /// Arbitrary bytes must never panic — only `Ok`/`Err`. The whole loader has this property
    /// since 1.0; `parse_frame` is fuzzed separately because it is the half a libFuzzer target can
    /// reach without building an index first.
    #[test]
    fn parse_frame_never_panics() {
        use proptest::prelude::*;
        let mut runner = proptest::test_runner::TestRunner::default();
        runner
            .run(&prop::collection::vec(any::<u8>(), 0..256), |data| {
                let _ = PerfectHashIndex::parse_frame(&SharedBytes::from_owned(data), true);
                Ok(())
            })
            .unwrap();
    }

    /// Every truncation of a real blob is rejected by the framing alone, with or without the
    /// payload checksum — so the MPH region is never reached on a short read.
    #[test]
    fn parse_frame_rejects_every_truncation() {
        let idx = PerfectHashIndex::build(["alpha", "beta", "gamma"]).unwrap();
        let blob = idx.to_bytes().unwrap();
        for verify in [true, false] {
            for k in 0..blob.len() {
                let cut = SharedBytes::from_owned(blob[..k].to_vec());
                assert!(
                    PerfectHashIndex::parse_frame(&cut, verify).is_err(),
                    "truncated to {k} bytes (verify={verify}) parsed"
                );
            }
            assert!(
                PerfectHashIndex::parse_frame(&SharedBytes::from_owned(blob.clone()), verify)
                    .is_ok()
            );
        }
    }

    #[test]
    fn serialized_len_matches_to_bytes() {
        for keys in [vec![], vec!["alpha"], vec!["alpha", "beta", "gamma"]] {
            let idx = PerfectHashIndex::build(&keys).unwrap();
            assert_eq!(idx.serialized_len().unwrap(), idx.to_bytes().unwrap().len());
        }
    }

    #[test]
    fn forward_reverse_and_membership() {
        let words = ["alpha", "beta", "gamma", "delta", "alpha"];
        let idx = PerfectHashIndex::build(words).unwrap();
        assert_eq!(idx.len(), 4); // deduped
        assert!(!idx.is_empty());
        for w in ["alpha", "beta", "gamma", "delta"] {
            let id = idx.id(w).expect("present");
            assert!((id as usize) < idx.len());
            assert_eq!(idx.key(id), Some(w)); // round-trips through the slot
            assert!(idx.contains(w));
        }
        assert_eq!(idx.id("epsilon"), None); // absent → verified miss
        assert!(!idx.contains("epsilon"));
        assert_eq!(idx.key(99), None);
    }

    #[test]
    fn id_unchecked_matches_id_for_members() {
        let idx = PerfectHashIndex::build(["alpha", "beta", "gamma", "delta"]).unwrap();
        for w in ["alpha", "beta", "gamma", "delta"] {
            assert_eq!(idx.id_unchecked(w), idx.id(w).unwrap()); // same slot, no verification
        }
        let empty = PerfectHashIndex::build(Vec::<String>::new()).unwrap();
        assert_eq!(empty.id_unchecked("x"), 0); // empty dictionary → 0
    }

    #[test]
    fn ids_are_a_dense_permutation() {
        let words: Vec<String> = (0..500).map(|i| format!("key_{i:04}")).collect();
        let idx = PerfectHashIndex::build(&words).unwrap();
        let mut ids: Vec<u32> = words.iter().map(|w| idx.id(w).unwrap()).collect();
        ids.sort_unstable();
        assert_eq!(ids, (0..500).collect::<Vec<u32>>()); // exactly 0..n, no gaps or repeats
    }

    /// `[0, 0)` has no inhabitant, so the MPH has no table and `Mphf::index` would panic on one.
    /// Every query path has to notice that before it asks — including the batch, which is the one
    /// that allocates an answer per key.
    #[test]
    fn empty_dictionary() {
        let idx = PerfectHashIndex::build(Vec::<String>::new()).unwrap();
        assert!(idx.is_empty());
        assert_eq!(idx.id("x"), None);
        assert_eq!(idx.key(0), None);
        assert_eq!(idx.id_unchecked("x"), 0);
        assert!(!idx.contains("x"));
        assert_eq!(idx.ids_of(&["x", "y"]), vec![None, None]);
        assert_eq!(
            from_bytes(&idx.to_bytes().unwrap()).unwrap().ids_of(&["x"]),
            vec![None]
        );
    }

    #[test]
    fn round_trips_through_bytes() {
        let idx = PerfectHashIndex::build(["alpha", "beta", "gamma", "delta"]).unwrap();
        let restored = from_bytes(&idx.to_bytes().unwrap()).unwrap();
        assert_eq!(restored.len(), idx.len());
        for w in ["alpha", "beta", "gamma", "delta"] {
            // the serialised MPH yields the same slot, and reverse lookup matches
            assert_eq!(restored.id(w), idx.id(w));
            assert_eq!(restored.key(idx.id(w).unwrap()), Some(w));
        }
        assert_eq!(restored.id("zeta"), None); // verified membership survives the round-trip
    }

    #[test]
    fn save_and_load_roundtrip() {
        let idx = PerfectHashIndex::build(["GET", "POST", "PUT", "DELETE"]).unwrap();
        let path = std::env::temp_dir().join(format!("lexindex_mph_{}.bmp", std::process::id()));
        idx.save(&path).unwrap();
        let loaded = PerfectHashIndex::load(&path).unwrap();
        for w in ["GET", "POST", "PUT", "DELETE"] {
            assert_eq!(loaded.id(w), idx.id(w));
        }
        std::fs::remove_file(&path).ok();
    }

    #[cfg(feature = "mmap")]
    #[test]
    fn load_mmap_matches_owned_load() {
        let words: Vec<String> = (0..64).map(|i| format!("token_{i:03}")).collect();
        let idx = PerfectHashIndex::build(&words).unwrap();
        let path =
            std::env::temp_dir().join(format!("lexindex_mph_mmap_{}.bmp", std::process::id()));
        idx.save(&path).unwrap();
        let mapped = unsafe { PerfectHashIndex::load_mmap(&path) }.unwrap();
        assert_eq!(mapped.len(), idx.len());
        for w in &words {
            let id = mapped.id(w).expect("present"); // membership checks against the mapped arena
            assert_eq!(mapped.key(id), Some(w.as_str()));
        }
        assert!(!mapped.contains("token_999")); // verified miss survives the mmap load
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn empty_round_trips_and_rejects_corrupt() {
        let empty = PerfectHashIndex::build(Vec::<String>::new()).unwrap();
        let restored = from_bytes(&empty.to_bytes().unwrap()).unwrap();
        assert!(restored.is_empty());
        assert_eq!(restored.id("x"), None);

        assert!(from_bytes(b"nope").is_err());
        let mut good = PerfectHashIndex::build(["a", "b"])
            .unwrap()
            .to_bytes()
            .unwrap();
        good[0] = b'X'; // break the magic
        assert!(from_bytes(&good).is_err());
    }

    /// The streamed batch is the same function as the singular accessor, element for element —
    /// including misses, which exercise both the slot bound and the stored-key comparison.
    #[test]
    fn batch_matches_singular_including_misses() {
        let keys: Vec<String> = (0..3_000).map(|i| format!("k{i}")).collect();
        let idx = PerfectHashIndex::build(&keys).unwrap();
        let probes: Vec<String> = keys
            .iter()
            .cloned()
            .chain((0..500).map(|i| format!("miss{i}")))
            .collect();
        let batch = idx.ids_of(&probes);
        for (p, b) in probes.iter().zip(&batch) {
            assert_eq!(idx.id(p), *b);
        }
        assert!(batch[keys.len()..].iter().all(Option::is_none));
    }

    /// Every blob from before 2.0 is keyed on a hash this version does not compute (and the
    /// pre-1.0 ones embedded a `ptr_hash` image it cannot read either). The refusal has to *name*
    /// that — a bare "bad magic" would send someone hunting for a corrupt file when the file is
    /// intact and merely old.
    #[test]
    fn a_blob_from_before_1_2_is_refused_by_name() {
        let idx = PerfectHashIndex::build(["alpha", "beta", "gamma"]).unwrap();
        let good = idx.to_bytes().unwrap();
        for magic in LEGACY_MAGICS {
            let mut old = good.clone();
            old[0..4].copy_from_slice(magic);
            let err = match from_bytes(&old) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("{} was accepted", std::str::from_utf8(magic).unwrap()),
            };
            assert!(err.contains("lexindex < 4.0"), "{err}");
            assert!(err.contains("rebuild"), "{err}");
        }
    }

    /// 4.x's own format stays a blob with a way off, and the refusal names it.
    #[test]
    fn a_4x_blob_is_refused_with_the_way_off() {
        let idx = PerfectHashIndex::build(["alpha", "beta", "gamma"]).unwrap();
        let mut old = idx.to_bytes().unwrap();
        old[0..4].copy_from_slice(MAGIC_V8);
        let err = from_bytes(&old).err().expect("refused").to_string();
        assert!(
            err.contains("lexindex 4.x")
                && err.contains("lexindex dump")
                && err.contains("lexindex build"),
            "{err}"
        );
    }

    /// A header that lost bytes in transit must be refused rather than used to frame sections,
    /// and — new in v4 — so must a flipped byte anywhere in the payload (MPH region, arena or
    /// side table), caught by the whole-payload checksum on owned loads.
    #[test]
    fn corrupt_headers_and_payloads_are_refused() {
        let idx = PerfectHashIndex::build(["alpha", "beta", "gamma"]).unwrap();
        let good = idx.to_bytes().unwrap();
        assert!(from_bytes(&good).is_ok());
        for pos in [4, 12, 19, 20, 27, 31, 32, 35] {
            let mut bad = good.clone();
            bad[pos] ^= 0x40;
            assert!(from_bytes(&bad).is_err(), "header byte {pos} was accepted");
        }
        for pos in (HEADER_V5..good.len()).step_by(7) {
            let mut bad = good.clone();
            bad[pos] ^= 0x40;
            assert!(from_bytes(&bad).is_err(), "payload byte {pos} was accepted");
        }
    }

    /// A non-member is a valid input to a minimal perfect hash — it simply lands on some other
    /// key's slot. Every path must therefore stay inside the arena for a stranger, and the two
    /// membership-verifying paths must agree that it is absent.
    #[test]
    fn strangers_land_on_a_real_row_and_are_rejected() {
        let members: Vec<String> = (0..2_000).map(|i| format!("member-{i:05}")).collect();
        let idx = PerfectHashIndex::build(&members).unwrap();
        let strangers: Vec<String> = (0..20_000).map(|i| format!("stranger-{i:05}")).collect();
        for s in &strangers {
            assert!((idx.id_unchecked(s) as usize) < idx.len());
            assert_eq!(idx.id(s), None);
        }
        assert_eq!(idx.ids_of(&strangers), vec![None; strangers.len()]);
    }

    /// Pass two is held to pass one by more than the slot hash and the length: the pinned
    /// colliding pair shares both, so a source that replays the two in the other order — or one
    /// in place of the other — used to be accepted, and the file answered each key with the
    /// other's id.
    #[cfg(feature = "mmap")]
    #[test]
    fn build_to_file_refuses_a_replay_that_swaps_two_keys_sharing_a_hash() {
        let (a, b) = crate::hash::COLLIDING_PAIR;
        assert_eq!(a.len(), b.len());
        let path = std::env::temp_dir().join(format!("lexindex_swap_{}.bmp", std::process::id()));
        for (first, second) in [
            (vec![a], vec![b]),
            (vec![a, b], vec![b, a]),
            (vec!["filler", a, b], vec!["filler", b, a]),
        ] {
            let calls = std::cell::Cell::new(0);
            let err = PerfectHashIndex::build_to_file(&path, || {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    first.clone()
                } else {
                    second.clone()
                }
            })
            .unwrap_err();
            assert!(
                matches!(err, IndexError::Build(m) if m == REPLAY_MISMATCH),
                "{first:?} then {second:?}: {err}"
            );
            assert!(!path.exists(), "a refused build must not publish");
        }
        assert_eq!(
            PerfectHashIndex::build_to_file(&path, || [a, b]).unwrap(),
            2
        );
        std::fs::remove_file(&path).ok();
    }

    /// `load_mmap` skips the payload checksum by design; `load_mmap_verified` is the same mapping
    /// with it, so a flipped payload byte the plain mapping serves is refused.
    #[cfg(feature = "mmap")]
    #[test]
    fn load_mmap_verified_refuses_a_flipped_payload_byte_the_plain_mapping_takes() {
        let idx = PerfectHashIndex::build(["GET", "POST", "PUT", "DELETE"]).unwrap();
        let path = std::env::temp_dir().join(format!("lexindex_mmapv_{}.bmp", std::process::id()));
        idx.save(&path).unwrap();
        // SAFETY: this test owns the file and nothing writes to it while a map is alive.
        let mapped = unsafe { PerfectHashIndex::load_mmap_verified(&path) }.unwrap();
        assert_eq!(mapped.id("POST"), idx.id("POST"));
        drop(mapped);
        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x55;
        std::fs::write(&path, &bytes).unwrap();
        assert!(unsafe { PerfectHashIndex::load_mmap(&path) }.is_ok());
        assert!(unsafe { PerfectHashIndex::load_mmap_verified(&path) }.is_err());
        assert!(PerfectHashIndex::load(&path).is_err());
        std::fs::remove_file(&path).ok();
    }

    /// The pair every keyless hash index took for one key under 4.x, two keys here under any hash:
    /// the stored keys decide.
    #[test]
    fn the_pair_equal_in_both_4x_hashes_keeps_its_own_ids() {
        let (a, b) = crate::hash::DOUBLE_COLLIDING_PAIR;
        let mut keys: Vec<String> = (0..500).map(|i| format!("filler-{i:03}")).collect();
        keys.extend([a.to_string(), b.to_string()]);
        let idx = PerfectHashIndex::build(&keys).unwrap();
        assert_eq!(idx.len(), 502);
        let (ia, ib) = (idx.id(a).unwrap(), idx.id(b).unwrap());
        assert_ne!(ia, ib);
        assert_eq!((idx.key(ia), idx.key(ib)), (Some(a), Some(b)));
        assert_eq!((idx.id_unchecked(a), idx.id_unchecked(b)), (ia, ib));
    }

    /// A real 64-bit hash collision (the pinned pair from `crate::hash`) must build, keep ids a
    /// bijection, answer exactly for both keys on every query path, and survive serde — the whole
    /// point of the side table.
    #[test]
    fn colliding_keys_build_and_resolve_exactly() {
        let (a, b) = crate::hash::COLLIDING_PAIR;
        let mut keys: Vec<String> = (0..500).map(|i| format!("filler-{i:03}")).collect();
        keys.push(a.to_string());
        keys.push(b.to_string());
        let idx = PerfectHashIndex::build(&keys).unwrap();
        assert_eq!(idx.len(), 502);
        assert_eq!(idx.side.len(), 1);
        let (ia, ib) = (idx.id(a).unwrap(), idx.id(b).unwrap());
        assert_ne!(ia, ib);
        assert_eq!(idx.key(ia), Some(a)); // exact reverse for both, tail id included
        assert_eq!(idx.key(ib), Some(b));
        assert_eq!(idx.id_unchecked(a), ia); // members stay correct even for the collided hash
        assert_eq!(idx.id_unchecked(b), ib);
        assert_eq!(
            idx.ids_of(&[a, b, "not-there"]),
            vec![Some(ia), Some(ib), None]
        );
        let mut ids: Vec<u32> = keys.iter().map(|k| idx.id(k).unwrap()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(
            ids.len(),
            keys.len(),
            "ids must stay a bijection onto [0, n)"
        );
        // The blob carries the side section and reloads identically — owned and mapped.
        let restored = from_bytes(&idx.to_bytes().unwrap()).unwrap();
        assert_eq!(restored.side, idx.side);
        assert_eq!(restored.id(a), Some(ia));
        assert_eq!(restored.id(b), Some(ib));
        assert_eq!(restored.key(ib), Some(b));
        #[cfg(feature = "mmap")]
        {
            let path =
                std::env::temp_dir().join(format!("lexindex_side_{}.bmp", std::process::id()));
            idx.save(&path).unwrap();
            let mapped = unsafe { PerfectHashIndex::load_mmap(&path) }.unwrap();
            assert_eq!(mapped.id(a), Some(ia));
            assert_eq!(mapped.id(b), Some(ib));
            std::fs::remove_file(&path).ok();
        }
    }

    /// Side ids index the arena's tail rows, so the loader pins them to exactly [m, n)
    /// structurally — the checksums vouch for transport, not for what was written. A blob with a
    /// re-checksummed out-of-range or duplicate id is refused, never served.
    #[test]
    fn tampered_side_ids_are_refused_even_with_valid_checksums() {
        let (a, b) = crate::hash::COLLIDING_PAIR;
        let idx = PerfectHashIndex::build([a, b, "filler"]).unwrap();
        assert_eq!(idx.side.len(), 1);
        let good = idx.to_bytes().unwrap();
        // The lone side entry's id lives in the blob's last 4 bytes.
        for bad_id in [0u32, 1, 3, u32::MAX] {
            let mut bad = good.clone();
            let at = bad.len() - 4;
            bad[at..].copy_from_slice(&bad_id.to_le_bytes());
            let payload = crate::blob::hash_block(&bad[HEADER_V5..]);
            bad[24..32].copy_from_slice(&payload.to_le_bytes());
            let check = crate::blob::hash_bytes(&bad[..CHECKED_V5]) as u32;
            bad[CHECKED_V5..HEADER_V5].copy_from_slice(&check.to_le_bytes());
            let err = match from_bytes(&bad) {
                Err(e) => e.to_string(),
                Ok(_) => panic!("side id {bad_id} was accepted"),
            };
            assert!(err.contains("side-table ids"), "{err}");
        }
    }

    /// An arena whose blocks carry `u64` bases — the layout past 4 GiB — reads through the index
    /// like any other: the same blob with its arena re-laid under an injected limit, checksums
    /// recomputed, answers every key with the same id and every id with the same key.
    #[test]
    fn a_wide_base_arena_reads_like_a_narrow_one() {
        let keys: Vec<String> = (0..300).map(|i| format!("key-{i}")).collect();
        let idx = PerfectHashIndex::build(&keys).unwrap();
        assert!(idx.side.is_empty());
        let n = idx.len();
        let data_len: usize = keys.iter().map(String::len).sum();
        let wide = StringArena::build_exact_limited(
            (0..n).map(|i| idx.key(i as u32).unwrap()),
            n,
            data_len,
            None,
            16,
        );
        assert_eq!(wide.tag(), 0x31); // one-byte blocks off `u64` bases
        let mut blob = idx.to_bytes().unwrap();
        let mph_len = u64::from_le_bytes(blob[12..20].try_into().unwrap()) as usize;
        blob.truncate(HEADER_V5 + mph_len);
        blob.extend_from_slice(wide.as_bytes());
        let payload = crate::blob::hash_block(&blob[HEADER_V5..]);
        blob[24..32].copy_from_slice(&payload.to_le_bytes());
        let check = crate::blob::hash_bytes(&blob[..CHECKED_V5]) as u32;
        blob[CHECKED_V5..HEADER_V5].copy_from_slice(&check.to_le_bytes());
        let restored = from_bytes(&blob).unwrap();
        assert_eq!(restored.serialized_len().unwrap(), blob.len());
        for key in &keys {
            let id = idx.id(key).unwrap();
            assert_eq!(restored.id(key), Some(id));
            assert_eq!(restored.key(id), Some(key.as_str()));
        }
        assert_eq!(restored.id("key-300"), None);
    }

    /// `save` streams sections instead of assembling one buffer; the file must still be
    /// byte-identical to `to_bytes`.
    #[test]
    fn save_streams_the_same_bytes_as_to_bytes() {
        let words: Vec<String> = (0..500).map(|i| format!("w{i}")).collect();
        let idx = PerfectHashIndex::build(&words).unwrap();
        let path = std::env::temp_dir().join(format!("lexindex_stream_{}.bmp", std::process::id()));
        idx.save(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), idx.to_bytes().unwrap());
        std::fs::remove_file(&path).ok();
    }

    /// Construction is deterministic, and that is a promise `build`'s docstring now makes: the
    /// same keys must produce the same blob, byte for byte, however many threads the machine has.
    #[test]
    fn the_same_keys_always_produce_the_same_blob() {
        let words: Vec<String> = (0..50_000).map(|i| format!("word-{i:05}")).collect();
        let first = PerfectHashIndex::build(&words).unwrap().to_bytes().unwrap();
        let again = PerfectHashIndex::build(&words).unwrap().to_bytes().unwrap();
        assert_eq!(first, again);
    }

    /// The merged arena is a function of the key set and the slot order, and the merge runs on
    /// the calling thread with nothing shared: builds one after another and four at once give the
    /// same bytes, with fingerprints and without. The perfect hash's own thread count is held to
    /// the same promise in `mphf`.
    #[test]
    fn a_merged_arena_is_the_same_on_every_build() {
        let keys: Vec<String> = (0..20_000).map(|i| (i * 7).to_string()).collect();
        for fingerprints in [false, true] {
            let first = PerfectHashIndex::build_with(&keys, fingerprints).unwrap();
            assert_eq!(split_tag(&first), 0x13, "numbers merge");
            let blob = first.to_bytes().unwrap();
            let again = PerfectHashIndex::build_with(&keys, fingerprints).unwrap();
            assert!(again.to_bytes().unwrap() == blob);
            std::thread::scope(|scope| {
                let builds: Vec<_> = (0..4)
                    .map(|_| scope.spawn(|| PerfectHashIndex::build_with(&keys, fingerprints)))
                    .collect();
                for build in builds {
                    assert!(build.join().unwrap().unwrap().to_bytes().unwrap() == blob);
                }
            });
        }
    }

    /// No key set grows: the merged arena is taken only when it is smaller than the blocked one,
    /// over sets that merge and sets that do not, of one to four bytes a character.
    #[test]
    fn merging_never_grows_the_blob() {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let alphabets: [&[char]; 3] = [
            &['a', 'b'],
            &['a', 'é', '中', '🎉', 'z'],
            &['<', 'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p'],
        ];
        let (mut merged, mut kept) = (0, 0);
        for round in 0..80 {
            let n = 1 + (next() % 3000) as usize;
            let keys: Vec<String> = if round % 4 == 3 {
                // Bracketed numbers overlap nowhere and hold no other: past a few hundred, an
                // entry per slot costs more than a block's share.
                (0..n.max(300))
                    .map(|_| format!("<{}>", next() % 100_000_000))
                    .collect()
            } else {
                let alphabet = alphabets[round % 4];
                (0..n)
                    .map(|_| {
                        let len = (next() % 12) as usize;
                        (0..len)
                            .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                            .collect()
                    })
                    .collect()
            };
            for fingerprints in [false, true] {
                let idx = PerfectHashIndex::build_with(&keys, fingerprints).unwrap();
                let is_merged = split_tag(&idx) == 0x13;
                let got = idx.to_bytes().unwrap().len();
                let blocked = blocked_blob(idx).len();
                assert!(got <= blocked, "round {round}: {got} > {blocked}");
                if is_merged {
                    assert!(
                        got < blocked,
                        "round {round}: a tie must keep the blocked layout"
                    );
                    merged += 1;
                } else {
                    assert_eq!(got, blocked, "round {round}");
                    kept += 1;
                }
            }
        }
        assert!(merged > 0 && kept > 0, "{merged} merged, {kept} kept");
    }

    #[test]
    fn rejects_a_pre_0_5_blob() {
        let mut old = PerfectHashIndex::build(["a", "b"])
            .unwrap()
            .to_bytes()
            .unwrap();
        old[0..4].copy_from_slice(b"BMP1");
        assert!(from_bytes(&old).is_err());
    }

    /// The fingerprinted build is the same perfect hash over the same keys — same ids, same
    /// answers for members — one byte per slot larger, refusing a stranger from the offset line,
    /// and every persistence path carries the layout.
    #[test]
    fn fingerprints_keep_the_ids_and_refuse_strangers() {
        let keys: Vec<String> = (0..2000).map(|i| format!("key-{i}")).collect();
        let plain = PerfectHashIndex::build(&keys).unwrap();
        let fp = PerfectHashIndex::build_with_fingerprints(&keys).unwrap();
        assert!(fp.has_fingerprints() && !plain.has_fingerprints());
        let strangers: Vec<String> = keys.iter().map(|k| format!("{k}x")).collect();
        for (key, stranger) in keys.iter().zip(&strangers) {
            assert_eq!(fp.id(key), plain.id(key));
            assert_eq!(fp.key(fp.id(key).unwrap()), Some(key.as_str()));
            assert_eq!(fp.id_unchecked(key), plain.id_unchecked(key));
            assert!(fp.contains(key) && !fp.contains(stranger));
        }
        assert_eq!(fp.ids_of(&keys), plain.ids_of(&keys));
        assert!(fp.ids_of(&strangers).iter().all(Option::is_none));
        let (a, b) = (plain.to_bytes().unwrap(), fp.to_bytes().unwrap());
        assert_eq!(b.len(), a.len() + keys.len().div_ceil(16) * 16);
        let restored = PerfectHashIndex::from_bytes(&b).unwrap();
        assert!(restored.has_fingerprints());
        assert_eq!(restored.id("key-7"), fp.id("key-7"));
        assert_eq!(restored.id("key-7x"), None);
        assert_eq!(fp.serialized_len().unwrap(), b.len());
        // An empty fingerprinted index is still a fingerprinted one, so a compaction of it stays so.
        let empty = PerfectHashIndex::build_with_fingerprints(Vec::<&str>::new()).unwrap();
        assert!(empty.has_fingerprints() && empty.is_empty());
        let empty = PerfectHashIndex::from_bytes(&empty.to_bytes().unwrap()).unwrap();
        assert!(empty.has_fingerprints());
        assert_eq!(empty.id("key-7"), None);
    }
}
